//! The environment the game runs in: a virtual display, a session bus, a sound server and a
//! headless, logged-in Steam client.
//!
//! The Deadlock client verifies app ownership through Steam before it can play a demo, so a real
//! Steam client (logged into an account that owns the game) has to run next to it. Steam's web UI
//! never gets a window; only the client's IPC is needed by the game.
//!
//! Steam's runtime requires unprivileged user namespaces, which inside the container work when it
//! runs under the `steam` `AppArmor` profile (`--security-opt apparmor=steam`).

use std::io::SeekFrom;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, BufReader};
use tokio::process::{Child, Command};
use tokio::time::Instant;

use crate::config::Config;

const LOGON_TIMEOUT: Duration = Duration::from_secs(600);
/// Name of the null sink the game plays into.
pub const PULSE_SINK: &str = "dlr";
/// Sample rate of the sound server and the recorded audio.
pub const AUDIO_RATE: u32 = 48_000;

#[derive(Debug, thiserror::Error)]
pub enum DesktopError {
    #[error("cannot start {what}")]
    Spawn { what: &'static str, source: std::io::Error },
    #[error("extracting the Steam bootstrap failed")]
    Bootstrap,
    #[error("I/O error")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),
    #[error("the PulseAudio server did not start")]
    PulseNotReady,
    #[error("Steam did not log on within {timeout:?} (the first start downloads the client); last response: {last}")]
    LogonTimeout { timeout: Duration, last: String },
}

#[derive(Debug)]
pub struct Desktop {
    _xvfb: Child,
    _pulse: Child,
    _dbus: Child,
    steam: Child,
    pub dbus_address: String,
    /// `PULSE_SERVER` of the sound server (a null sink the game plays into).
    pub pulse_server: String,
}

fn spawn(what: &'static str, cmd: &mut Command) -> Result<Child, DesktopError> {
    cmd.stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).spawn().map_err(|source| DesktopError::Spawn { what, source })
}

impl Desktop {
    pub async fn start(cfg: &Config) -> Result<Self, DesktopError> {
        let resolution = format!("{}x{}x24", cfg.max_width, cfg.max_height);
        let xvfb = spawn("Xvfb", Command::new("Xvfb").args([cfg.display.as_str(), "-screen", "0", &resolution, "-nolisten", "tcp"]))?;

        let (dbus, dbus_address) = start_dbus().await?;
        let (pulse, pulse_server) = start_pulse(cfg).await?;

        let root = cfg.steam_root();
        if !root.join("steam.sh").exists() {
            tracing::info!("bootstrapping Steam client into {}", root.display());
            tokio::fs::create_dir_all(&root).await?;
            let status = Command::new("tar").arg("xJf").arg(&cfg.steam_bootstrap).arg("-C").arg(&root).status().await?;
            if !status.success() {
                return Err(DesktopError::Bootstrap);
            }
        }
        let log = root.join("logs/connection_log.txt");
        let log_offset = tokio::fs::metadata(&log).await.map_or(0, |m| m.len());

        let (login, password) = cfg.steam_credentials()?;
        tracing::info!("starting the Steam client");
        let steam = spawn(
            "Steam",
            Command::new(root.join("steam.sh"))
                .args(["-silent", "-noreactlogin", "-login", login, password])
                .current_dir(&root)
                .env("DISPLAY", &cfg.display)
                .env("DBUS_SESSION_BUS_ADDRESS", &dbus_address)
                // its own group, so that the client goes with the start script (see `Drop`)
                .process_group(0),
        )?;

        wait_logged_on(&log, log_offset).await?;
        // Steam keeps initialising (cloud config, app ownership) for a moment after logon; a game
        // that connects too early fails its ownership check.
        tokio::time::sleep(cfg.steam_settle).await;
        tracing::info!("Steam client ready");
        Ok(Self { _xvfb: xvfb, _pulse: pulse, _dbus: dbus, steam, dbus_address, pulse_server })
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        // `steam.sh` starts the client and its web helpers as children
        if let Some(pid) = self.steam.id().and_then(|id| i32::try_from(id).ok()) {
            let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid), nix::sys::signal::Signal::SIGKILL);
        }
    }
}

/// A session bus and its address.
async fn start_dbus() -> Result<(Child, String), DesktopError> {
    let error = |source| DesktopError::Spawn { what: "dbus-daemon", source };
    let mut child = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(error)?;
    let mut address = String::new();
    if let Some(stdout) = child.stdout.take() {
        BufReader::new(stdout).read_line(&mut address).await?;
    }
    Ok((child, address.trim().to_owned()))
}

/// A `PulseAudio` server with a single null sink: Wine's audio driver needs a server, and the sink's
/// monitor source is where the game's sound is recorded.
async fn start_pulse(cfg: &Config) -> Result<(Child, String), DesktopError> {
    let dir = &cfg.pulse_dir;
    tokio::fs::create_dir_all(dir).await?;
    let socket = dir.join("native");
    let _ = tokio::fs::remove_file(&socket).await;
    // the game mixes at the server's default rate; 48 kHz avoids resampling the recording
    tokio::fs::write(dir.join("daemon.conf"), format!("default-sample-rate = {AUDIO_RATE}\n")).await?;
    let child = spawn(
        "PulseAudio",
        Command::new("pulseaudio")
            .args(["-n", "--daemonize=no", "--exit-idle-time=-1", "--use-pid-file=no", "--log-target=stderr"])
            .arg(format!("--load=module-native-protocol-unix socket={} auth-anonymous=1", socket.display()))
            .arg(format!("--load=module-null-sink sink_name={PULSE_SINK} rate={AUDIO_RATE} channels=2"))
            .env("PULSE_RUNTIME_PATH", dir)
            .env("PULSE_CONFIG_PATH", dir)
            .env("PULSE_STATE_PATH", dir),
    )?;
    let ready = crate::util::poll_until(Duration::from_secs(10), Duration::from_millis(50), || tokio::fs::try_exists(&socket)).await?;
    if !ready {
        return Err(DesktopError::PulseNotReady);
    }
    Ok((child, format!("unix:{}", socket.display())))
}

/// Follows Steam's connection log from `offset` until a successful logon shows up.
async fn wait_logged_on(log: &Path, mut offset: u64) -> Result<(), DesktopError> {
    let until = Instant::now() + LOGON_TIMEOUT;
    let mut last = String::from("none");
    let mut pending = String::new();
    loop {
        if let Ok(mut file) = tokio::fs::File::open(log).await {
            let mut data = Vec::new();
            file.seek(SeekFrom::Start(offset)).await?;
            file.read_to_end(&mut data).await?;
            offset += data.len() as u64;
            pending.push_str(&String::from_utf8_lossy(&data));
            // keep an incomplete last line for the next round
            let complete = pending.rfind('\n').map_or(0, |i| i + 1);
            let lines: String = pending.drain(..complete).collect();
            for line in lines.lines().filter(|l| l.contains("RecvMsgClientLogOnResponse()")) {
                if line.contains("'OK'") {
                    return Ok(());
                }
                if !line.contains("processing complete") {
                    line.trim().clone_into(&mut last);
                }
            }
        }
        if Instant::now() > until {
            return Err(DesktopError::LogonTimeout { timeout: LOGON_TIMEOUT, last });
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}
