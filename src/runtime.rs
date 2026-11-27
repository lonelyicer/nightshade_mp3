use crate::{
    command::RuntimeCommand,
    config::ConfigFile,
    display::DisplayWriter,
    error::AppResult,
    media::MediaWatcher,
    model::{AppConfig, MediaState},
    oscquery::{OscEndpoint, OscQueryClient},
};
use std::time::{Duration, Instant, SystemTime};
use tokio::{
    sync::{mpsc::UnboundedReceiver, watch},
    task::JoinSet,
    time::{Instant as TokioInstant, Interval, MissedTickBehavior, interval_at},
};

const CONFIG_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const DISCOVERY_INTERVAL: Duration = Duration::from_secs(30);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

struct Backend {
    file: ConfigFile,
    modified: Option<SystemTime>,
    config: AppConfig,
    display: DisplayWriter,
    write_timer: Interval,
    discovery: JoinSet<AppResult<Option<OscEndpoint>>>,
}

impl Backend {
    fn new(file: ConfigFile, media: watch::Receiver<MediaState>) -> AppResult<Self> {
        let modified = file.modified_time()?;
        let config = file.load()?;
        let display = DisplayWriter::new(&config, media)?;
        let write_timer = write_timer(config.text.write_step_ms);
        Ok(Self {
            file,
            modified,
            config,
            display,
            write_timer,
            discovery: JoinSet::new(),
        })
    }

    fn reload_config(&mut self, force: bool) -> AppResult<()> {
        let modified = self.file.modified_time()?;
        if !force && (modified.is_none() || modified == self.modified) {
            return Ok(());
        }
        let next = self.file.load()?;
        self.apply_config(next)?;
        self.modified = modified;
        tracing::info!("Configuration reloaded");
        Ok(())
    }

    fn apply_config(&mut self, next: AppConfig) -> AppResult<()> {
        let current = &self.config;
        let target_changed = current.osc.host != next.osc.host || current.osc.port != next.osc.port;
        let discovery_changed = current.discovery_enabled() != next.discovery_enabled();
        if target_changed || (discovery_changed && !next.discovery_enabled()) {
            self.display.set_target(&next.osc.host, next.osc.port)?;
        }
        self.display.reconfigure(current, &next);
        if current.text.write_step_ms != next.text.write_step_ms {
            self.write_timer = write_timer(next.text.write_step_ms);
        }
        self.config = next;
        if discovery_changed || target_changed {
            self.restart_discovery();
        }
        Ok(())
    }

    fn restart_discovery(&mut self) {
        self.discovery.detach_all();
        if self.config.discovery_enabled() {
            self.discovery
                .spawn(async { OscQueryClient::new()?.discover(DISCOVERY_TIMEOUT).await });
        }
    }
}

pub async fn run(mut commands: UnboundedReceiver<RuntimeCommand>) -> AppResult<()> {
    let mut backend = Backend::new(ConfigFile::locate()?, MediaWatcher::start())?;
    let mut config_timer = timer(CONFIG_CHECK_INTERVAL, MissedTickBehavior::Skip);
    let mut discovery_timer = timer(DISCOVERY_INTERVAL, MissedTickBehavior::Skip);
    backend.restart_discovery();
    tracing::info!(
        write_step_ms = backend.config.text.write_step_ms,
        full_refresh_seconds = backend.config.text.full_refresh_seconds,
        "Backend runtime started"
    );

    loop {
        let force_reload = tokio::select! {
            biased;
            command = commands.recv() => match command {
                Some(RuntimeCommand::ReloadConfig) => true,
                Some(RuntimeCommand::Shutdown) | None => break,
            },
            _ = config_timer.tick() => false,
            Some(result) = backend.discovery.join_next(), if !backend.discovery.is_empty() => {
                match result {
                    Ok(Ok(Some(endpoint))) => {
                        if let Err(error) = backend.display.set_target(&endpoint.host, endpoint.port) {
                            tracing::warn!(%error, host = %endpoint.host, port = endpoint.port, "Could not apply discovered OSC target");
                        }
                    }
                    Ok(Ok(None)) => tracing::debug!("VRChat was not discovered through OSCQuery"),
                    Ok(Err(error)) => tracing::debug!(%error, "OSCQuery discovery failed"),
                    Err(error) => tracing::warn!(%error, "OSCQuery discovery task stopped"),
                }
                continue;
            }
            _ = discovery_timer.tick() => {
                if backend.discovery.is_empty() { backend.restart_discovery(); }
                continue;
            }
            _ = backend.write_timer.tick() => {
                if let Err(error) = backend.display.tick(&backend.config.text, Instant::now()) {
                    tracing::warn!(%error, "Could not advance the display writer");
                }
                continue;
            }
        };
        if let Err(error) = backend.reload_config(force_reload) {
            config_timer.reset();
            tracing::warn!(%error, "Could not reload configuration");
        }
    }
    tracing::info!("Backend runtime stopped");
    Ok(())
}

fn write_timer(milliseconds: u64) -> Interval {
    timer(
        Duration::from_millis(milliseconds),
        MissedTickBehavior::Delay,
    )
}

fn timer(period: Duration, behavior: MissedTickBehavior) -> Interval {
    let mut timer = interval_at(TokioInstant::now() + period, period);
    timer.set_missed_tick_behavior(behavior);
    timer
}
