//! Cross-platform application paths, configuration (`config.toml`), and atomic file persistence.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{LibraryError, Result};

/// Standard application directory layout resolved via `directories::ProjectDirs`
/// (or a custom root directory for tests / portable mode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub clips_dir: PathBuf,
    pub config_file: PathBuf,
    pub library_file: PathBuf,
}

impl AppPaths {
    /// Resolve OS-appropriate configuration and data directories for **DidacPanel**
    /// using `directories 6.0.0`.
    pub fn resolve_default() -> Result<Self> {
        let proj = ProjectDirs::from("com", "DidacPanel", "DidacPanel")
            .ok_or(LibraryError::DirectoriesUnavailable)?;
        let config_dir = proj.config_dir().to_path_buf();
        let data_dir = proj.data_dir().to_path_buf();
        Ok(Self {
            clips_dir: data_dir.join("clips"),
            config_file: config_dir.join("config.toml"),
            library_file: data_dir.join("library.json"),
            config_dir,
            data_dir,
        })
    }

    /// Construct an isolated directory layout rooted at `root` (ideal for tests or portable runs).
    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let config_dir = root.clone();
        let data_dir = root;
        Self {
            clips_dir: data_dir.join("clips"),
            config_file: config_dir.join("config.toml"),
            library_file: data_dir.join("library.json"),
            config_dir,
            data_dir,
        }
    }

    /// Create `config_dir`, `data_dir`, and `clips_dir` if they do not already exist.
    pub fn ensure_dirs(&self) -> Result<()> {
        fs::create_dir_all(&self.config_dir)?;
        fs::create_dir_all(&self.data_dir)?;
        fs::create_dir_all(&self.clips_dir)?;
        Ok(())
    }
}

/// Which audio track(s) are included when freezing/exporting Instant Replay clips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReplayTrackMode {
    /// Mix desktop loopback reference + clean processed microphone.
    #[default]
    Mix,
    /// Desktop / game audio loopback only.
    DesktopOnly,
    /// Clean processed microphone only.
    MicOnly,
}

/// Persistent application settings saved as `config.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    // Selected audio device names/IDs
    pub mic_device: Option<String>,
    pub loopback_device: Option<String>,
    pub virtual_mic_device: Option<String>,
    pub monitor_device: Option<String>,

    // DSP pipeline settings
    pub aec3_enabled: bool,
    pub aec3_intensity: f32,
    pub rnnoise_enabled: bool,
    pub noise_gate_enabled: bool,
    pub noise_gate_threshold_db: f32,
    pub input_gain_db: f32,
    pub output_gain_db: f32,
    pub monitor_enabled: bool,
    pub monitor_volume: f32,

    // Global hotkeys
    pub stop_all_hotkey: Option<String>,
    pub instant_replay_hotkey: Option<String>,
    pub quick_mute_hotkey: Option<String>,

    // Instant Replay & general behavior
    pub replay_track_mode: ReplayTrackMode,
    pub minimize_to_tray: bool,
    pub soundboard_master_volume: f32,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            mic_device: None,
            loopback_device: None,
            virtual_mic_device: None,
            monitor_device: None,
            aec3_enabled: true,
            aec3_intensity: 1.0,
            rnnoise_enabled: true,
            noise_gate_enabled: false,
            noise_gate_threshold_db: -45.0,
            input_gain_db: 0.0,
            output_gain_db: 0.0,
            monitor_enabled: true,
            monitor_volume: 0.8,
            stop_all_hotkey: None,
            instant_replay_hotkey: None,
            quick_mute_hotkey: None,
            replay_track_mode: ReplayTrackMode::Mix,
            minimize_to_tray: true,
            soundboard_master_volume: 1.0,
        }
    }
}

impl AppConfig {
    /// Load configuration from `path`. Returns [`AppConfig::default()`] if the file does not exist.
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)?;
        let config: Self = toml::from_str(&raw)?;
        Ok(config)
    }

    /// Save configuration atomically as pretty-printed TOML to `path`.
    pub fn save(&self, path: &Path) -> Result<()> {
        let serialized = toml::to_string_pretty(self)?;
        atomic_write(path, serialized.as_bytes())
    }

    /// Load configuration using an [`AppPaths`] layout.
    pub fn load_from_paths(paths: &AppPaths) -> Result<Self> {
        Self::load(&paths.config_file)
    }

    /// Save configuration using an [`AppPaths`] layout.
    pub fn save_to_paths(&self, paths: &AppPaths) -> Result<()> {
        paths.ensure_dirs()?;
        self.save(&paths.config_file)
    }

    /// Load configuration from the default OS config directory.
    pub fn load_default() -> Result<Self> {
        let paths = AppPaths::resolve_default()?;
        Self::load_from_paths(&paths)
    }

    /// Save configuration to the default OS config directory.
    pub fn save_default(&self) -> Result<()> {
        let paths = AppPaths::resolve_default()?;
        self.save_to_paths(&paths)
    }
}

/// Atomically write `contents` to `path` by writing to a sibling temp file, syncing it to disk,
/// and renaming it into place. Prevents truncated or corrupted files on crash/power loss.
pub fn atomic_write(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| LibraryError::InvalidPath(path.to_path_buf()))?;

    fs::create_dir_all(parent)?;

    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(contents)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(LibraryError::Io(err));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(LibraryError::Io(err));
    }

    Ok(())
}
