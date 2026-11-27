use crate::{
    error::{AppError, AppResult},
    model::{AppConfig, TITLE_CELLS},
};
use directories::ProjectDirs;
use std::{fs, io::ErrorKind, path::PathBuf, time::SystemTime};

const MIN_WRITE_STEP_MS: u64 = 20;
const MIN_SCROLL_INTERVAL_MS: u64 = 100;
const MIN_FULL_REFRESH_SECONDS: u64 = 5;
const MAX_TITLE_GAP: usize = 32;

pub struct ConfigFile {
    directory: PathBuf,
}

impl ConfigFile {
    pub fn locate() -> AppResult<Self> {
        let directories =
            ProjectDirs::from("com", "acacia", "acacia_mp3").ok_or_else(|| {
                AppError::Message("Could not resolve the configuration directory.".to_owned())
            })?;
        Ok(Self::in_directory(directories.config_dir().to_owned()))
    }

    pub fn in_directory(directory: PathBuf) -> Self {
        Self { directory }
    }

    fn path(&self) -> PathBuf {
        self.directory.join("config.json")
    }

    pub fn load(&self) -> AppResult<AppConfig> {
        match fs::read_to_string(self.path()) {
            Ok(text) => Ok(Self::normalize(serde_json::from_str(&text)?)),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let config = Self::normalize(AppConfig::default());
                self.save(&config)?;
                Ok(config)
            }
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, config: &AppConfig) -> AppResult<()> {
        fs::create_dir_all(&self.directory)?;
        let temporary = self
            .directory
            .join(format!("config.{}.tmp", std::process::id()));
        let text = serde_json::to_string_pretty(&Self::normalize(config.clone()))?;
        fs::write(&temporary, text)?;
        fs::rename(temporary, self.path())?;
        Ok(())
    }

    pub fn modified_time(&self) -> AppResult<Option<SystemTime>> {
        match fs::metadata(self.path()) {
            Ok(stat) => Ok(Some(stat.modified()?)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn normalize(mut config: AppConfig) -> AppConfig {
        config.text.width = TITLE_CELLS;
        config.text.write_step_ms = config.text.write_step_ms.max(MIN_WRITE_STEP_MS);
        config.text.scroll_interval_ms = config.text.scroll_interval_ms.max(MIN_SCROLL_INTERVAL_MS);
        config.text.full_refresh_seconds = config
            .text
            .full_refresh_seconds
            .max(MIN_FULL_REFRESH_SECONDS);
        config.text.title_gap = config.text.title_gap.clamp(1, MAX_TITLE_GAP);
        if config.text.separator.chars().count() > 8 {
            config.text.separator = config.text.separator.chars().take(8).collect();
        }
        config
    }
}
