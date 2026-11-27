use crate::{
    error::AppResult,
    model::{AppConfig, MediaState, TextConfig},
    osc::{FrameMode, OscSender},
    text::TextComposer,
};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Owns the display state. Only `tick` sends packets, one protocol step per call.
pub struct DisplayWriter {
    media: watch::Receiver<MediaState>,
    state: MediaState,
    composer: TextComposer,
    osc: OscSender,
    // None until a full frame for the current track/target has finished.
    last_full: Option<Instant>,
}

impl DisplayWriter {
    pub fn new(config: &AppConfig, mut media: watch::Receiver<MediaState>) -> AppResult<Self> {
        let text = &config.text;
        let composer = TextComposer::new(text.width, text.scroll_interval_ms, text.title_gap);
        let osc = OscSender::new(&config.osc, &config.parameters, composer.buffer_length())?;
        let state = media.borrow_and_update().clone();
        Ok(Self {
            media,
            state,
            composer,
            osc,
            last_full: None,
        })
    }

    pub fn set_target(&mut self, host: &str, port: u16) -> AppResult<()> {
        if self.osc.set_target(host, port)? {
            self.last_full = None;
            tracing::info!(host, port, "OSC display target changed");
        }
        Ok(())
    }

    pub fn reconfigure(&mut self, old: &AppConfig, new: &AppConfig) {
        if old.parameters != new.parameters {
            self.osc.set_parameters(&new.parameters);
            self.last_full = None;
        }
        let (old, new) = (&old.text, &new.text);
        if old.width != new.width
            || old.scroll_interval_ms != new.scroll_interval_ms
            || old.title_gap != new.title_gap
        {
            self.composer
                .reconfigure(new.width, new.scroll_interval_ms, new.title_gap);
        }
        // Separator and refresh period are sampled by tick. Neither invalidates
        // the pointer/character handshake of a frame already on the wire.
    }

    pub fn tick(&mut self, text: &TextConfig, now: Instant) -> AppResult<()> {
        // Sample even mid-frame. Only a track change preempts an in-flight frame;
        // ordinary progress updates are retained for the next composition.
        if self.media.has_changed().unwrap_or(false) {
            let latest = self.media.borrow_and_update().clone();
            if latest.info.title != self.state.info.title
                || latest.info.artist != self.state.info.artist
            {
                self.osc.reset_sync();
                self.last_full = None;
                tracing::info!(title = %latest.info.title, artist = %latest.info.artist,
                    "Display track changed; starting fresh OSC sync");
            }
            self.state = latest;
        }
        if self.osc.is_idle() {
            let full_due = self.last_full.is_none_or(|last| {
                now.duration_since(last) >= Duration::from_secs(text.full_refresh_seconds)
            });
            let mode = if full_due {
                FrameMode::Full
            } else {
                FrameMode::Delta
            };
            let frame = self.composer.compose(&self.state, &text.separator, now);
            if self.osc.begin_frame(&frame.characters, mode)? {
                tracing::trace!(
                    ?mode,
                    title_offset = frame.title_offset,
                    "Frozen display frame started"
                );
            }
        }
        if self.osc.tick()? == Some(FrameMode::Full) {
            self.last_full = Some(now);
            tracing::debug!("Full display refresh completed");
        }
        Ok(())
    }
}
