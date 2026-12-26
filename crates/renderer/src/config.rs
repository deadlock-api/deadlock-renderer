//! Runtime configuration from environment variables (`DLR_*`, Steam credentials).

use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("environment variable {0} is required for rendering")]
    Missing(&'static str),
    #[error("environment variable {name}={value:?} is invalid")]
    Invalid { name: &'static str, value: String },
}

/// A string that does not show up in debug output.
#[derive(Clone)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// Paths, limits and credentials. [`Config::from_env`] reads them from the environment, with the
/// paths of the repository's Docker image as defaults; every field can be changed afterwards.
#[derive(Clone, Debug)]
pub struct Config {
    /// Default input when nothing is given and stdin is a terminal.
    pub jobs_dir: PathBuf,
    /// Steam library folder that contains `game/bin/win64/deadlock.exe`.
    pub game_dir: PathBuf,
    /// Downloaded and decompressed demos (cache).
    pub demos_dir: PathBuf,
    /// Default directory for videos without an explicit output path.
    pub output_dir: PathBuf,
    pub home: PathBuf,
    pub proton: PathBuf,
    pub steam_bootstrap: PathBuf,
    pub steam_login: Option<String>,
    pub steam_password: Option<Secret>,
    pub steam_settle: Duration,
    pub display: String,
    pub vcon_port: u16,
    pub capture_dir: PathBuf,
    /// Runtime directory of the sound server.
    pub pulse_dir: PathBuf,
    pub max_width: u32,
    pub max_height: u32,
    /// Keep the game's console.log (useful for debugging, costs disk IO).
    pub game_console_log: bool,
    /// Development: console commands sent at given presents of lockstep captures
    /// (`DLR_TEST_COMMANDS="<present>:<command>;…"`), e.g. for checking audio/video sync.
    pub test_commands: Vec<(u64, String)>,
    /// Per-frame wait for computed cameras (see `capture::lockstep`).
    pub lockstep_delay: Duration,
}

fn var(name: &'static str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

fn parsed<T: FromStr>(name: &'static str, default: &str) -> Result<T, ConfigError> {
    let value = var(name, default);
    value.parse().map_err(|_| ConfigError::Invalid { name, value })
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Ok(Self {
            jobs_dir: var("DLR_JOBS_DIR", "/jobs").into(),
            game_dir: var("DLR_GAME_DIR", "/game").into(),
            demos_dir: var("DLR_DEMOS_DIR", "/cache/demos").into(),
            output_dir: var("DLR_OUTPUT_DIR", "/output").into(),
            home: var("HOME", "/home/render").into(),
            proton: var("DLR_PROTON", "/opt/proton/proton").into(),
            steam_bootstrap: var("DLR_STEAM_BOOTSTRAP", "/opt/steam-bootstrap/bootstraplinux_ubuntu12_32.tar.xz").into(),
            steam_login: std::env::var("STEAM_LOGIN").ok(),
            steam_password: std::env::var("STEAM_PASSWORD").ok().map(Secret),
            steam_settle: Duration::from_secs(parsed("DLR_STEAM_SETTLE_SECS", "15")?),
            display: var("DISPLAY", ":99"),
            vcon_port: parsed("DLR_VCON_PORT", "29000")?,
            capture_dir: var("DLR_CAPTURE_DIR", "/tmp/dlr-capture").into(),
            pulse_dir: var("DLR_PULSE_DIR", "/tmp/dlr-pulse").into(),
            max_width: parsed("DLR_MAX_WIDTH", "3840")?,
            max_height: parsed("DLR_MAX_HEIGHT", "2160")?,
            game_console_log: var("DLR_GAME_CONSOLE_LOG", "0") == "1",
            test_commands: std::env::var("DLR_TEST_COMMANDS")
                .unwrap_or_default()
                .split(';')
                .filter_map(|e| e.split_once(':'))
                .filter_map(|(at, cmd)| Some((at.trim().parse().ok()?, cmd.trim().to_owned())))
                .collect(),
            lockstep_delay: Duration::from_millis(parsed("DLR_LOCKSTEP_DELAY_MS", "8")?),
        })
    }

    pub fn steam_credentials(&self) -> Result<(&str, &str), ConfigError> {
        let login = self.steam_login.as_deref().ok_or(ConfigError::Missing("STEAM_LOGIN"))?;
        let password = self.steam_password.as_ref().map(|s| s.0.as_str()).ok_or(ConfigError::Missing("STEAM_PASSWORD"))?;
        Ok((login, password))
    }

    pub fn steam_root(&self) -> PathBuf {
        self.home.join(".local/share/Steam")
    }

    pub fn compat_dir(&self) -> PathBuf {
        self.home.join("compat")
    }
}
