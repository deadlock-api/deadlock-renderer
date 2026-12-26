//! One running Deadlock client (via Proton) that is driven over `VConsole`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::{Child, Command};

use super::desktop::Desktop;
use super::hud::{self, Hud, HudStyles};
use super::vconsole::{self, VConsole, VConsoleError};
use super::video::VideoSettings;
use crate::DEADLOCK_APP_ID;
use crate::camera::Pose;
use crate::capture::layer;
use crate::config::Config;
use crate::plan::{CameraPlan, PlayerView};

/// Where demos are linked inside the game's content directory; `playdemo` paths are relative to
/// `game/citadel`.
const REPLAY_SUBDIR: &str = "replays/dlr";
/// The GPU the game ran on last time (`<vendor> <device>`), relative to `$HOME`.
const KNOWN_GPU_FILE: &str = ".dlr-gpu";
const CONSOLE_READY_TIMEOUT: Duration = Duration::from_secs(180);
const DEMO_LOAD_TIMEOUT: Duration = Duration::from_secs(300);
const SEEK_TIMEOUT: Duration = Duration::from_secs(180);
const SYNC_TIMEOUT: Duration = Duration::from_secs(30);
/// Lets the spectator camera finish its transition while the demo is paused.
const CAMERA_SETTLE: Duration = Duration::from_millis(750);
/// Console output after which the game cannot continue with the current demo.
const FATAL_LINES: [&str; 5] = ["FATAL ERROR", "Steam needs to be running", "App not owned", "Demo playback finished", "Failed to initialize the game client"];

fn is_fatal(line: &str) -> bool {
    FATAL_LINES.iter().any(|e| line.contains(e))
}

#[derive(Debug, thiserror::Error)]
pub enum GameError {
    #[error("deadlock.exe not found below {0}")]
    MissingExecutable(PathBuf),
    #[error("cannot start the game through Proton")]
    Spawn(#[source] std::io::Error),
    #[error("Steam has no user data directory (is the account logged in?)")]
    NoSteamUser(#[source] std::io::Error),
    #[error("game console")]
    Console(#[from] VConsoleError),
    #[error("loading the demo failed: {0}")]
    DemoLoad(String),
    #[error("seeking to tick {tick} failed: {line}")]
    Seek { tick: u32, line: String },
    #[error("installing the HUD modifications failed")]
    Hud(#[from] hud::HudError),
    #[error("I/O error")]
    Io(#[from] std::io::Error),
    #[error("background task failed")]
    Task(#[from] tokio::task::JoinError),
}

/// What a running game is configured with; a different spec requires a restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchSpec {
    pub width: u32,
    pub height: u32,
    pub video: VideoSettings,
    pub hud: HudStyles,
}

/// The GPU the game runs on, as the game stores it in `video.txt` (DXGI-style 16-bit ids).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct GpuId {
    vendor: u32,
    device: u32,
}

impl std::str::FromStr for GpuId {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        let mut it = s.split_whitespace().map(|v| v.parse::<u32>().map(|v| v & 0xffff));
        match (it.next(), it.next()) {
            (Some(Ok(vendor)), Some(Ok(device))) => Ok(Self { vendor, device }),
            _ => Err(()),
        }
    }
}

#[derive(Debug)]
pub struct GameSession {
    child: Child,
    pub vcon: VConsole,
    spec: LaunchSpec,
    loaded_demo: Option<PathBuf>,
    /// A demo was started in this game session (and may still be playing or loading).
    demo_started: bool,
    cfg: Config,
    pulse_server: String,
}

impl GameSession {
    /// Launches the game. The video settings only stick when `video.txt` names the GPU the game
    /// runs on, so on a GPU we have not seen yet the game is started once more after it reported
    /// its device.
    pub async fn launch(cfg: &Config, desktop: &Desktop, spec: LaunchSpec) -> Result<Self, GameError> {
        let known = read_gpu(&cfg.home.join(KNOWN_GPU_FILE)).await;
        let session = Self::launch_once(cfg, desktop, spec.clone(), known).await?;
        let actual = read_gpu(&cfg.capture_dir.join(layer::DEVICE)).await;
        match actual {
            Some(gpu) if actual != known => {
                tracing::info!("new GPU {:04x}:{:04x}, restarting the game to apply video settings", gpu.vendor, gpu.device);
                tokio::fs::write(cfg.home.join(KNOWN_GPU_FILE), format!("{} {}\n", gpu.vendor, gpu.device)).await?;
                session.shutdown().await;
                Self::launch_once(cfg, desktop, spec, actual).await
            }
            _ => Ok(session),
        }
    }

    async fn launch_once(cfg: &Config, desktop: &Desktop, spec: LaunchSpec, gpu: Option<GpuId>) -> Result<Self, GameError> {
        let win64 = cfg.game_dir.join("game/bin/win64");
        if !tokio::fs::try_exists(win64.join("deadlock.exe")).await? {
            return Err(GameError::MissingExecutable(cfg.game_dir.clone()));
        }
        tokio::fs::create_dir_all(cfg.compat_dir()).await?;
        tokio::fs::create_dir_all(&cfg.capture_dir).await?;
        for stale in [layer::SWAPCHAIN, layer::DEVICE] {
            let _ = tokio::fs::remove_file(cfg.capture_dir.join(stale)).await;
        }
        let gpu = gpu.unwrap_or_default();
        write_video_config(cfg, &spec.video.video_txt(spec.width, spec.height, (gpu.vendor, gpu.device))).await?;
        reset_crosshair(cfg).await?;
        let (citadel, styles) = (cfg.game_dir.join("game/citadel"), spec.hud.clone());
        tokio::task::spawn_blocking(move || hud::install(&citadel, &styles)).await??;

        let (width, height, port) = (spec.width.to_string(), spec.height.to_string(), cfg.vcon_port.to_string());
        let mut args = vec![
            "run",
            "./deadlock.exe",
            "-vulkan",
            "-novid",
            "-insecure",
            "-windowed",
            "-noborder",
            "-nojoy",
            "-console",
            "-vconsole",
            "-vconport",
            &port,
            "-w",
            &width,
            "-h",
            &height,
            "+deadlock_early_development_warning_disabled",
            "1",
            "+fps_max",
            "0",
            "+engine_no_focus_sleep",
            "0",
            "+snd_mute_losefocus",
            "0",
            // archived settings: a value saved by an earlier session must not mute recordings
            "+snd_gain",
            "1",
            "+snd_gamevolume",
            "1",
            // the 2026-10-30 update shows frame time / FPS and "slow server frame" warnings top right
            "+cl_hud_telemetry_frametime_show",
            "0",
            "+cl_hud_telemetry_ping_show",
            "0",
            "+cl_hud_telemetry_net_misdelivery_show",
            "0",
            "+cl_hud_telemetry_net_quality_graph_show",
            "0",
            "+cl_hud_telemetry_serverrecvmargin_graph_show",
            "0",
        ];
        if cfg.game_console_log {
            args.push("-condebug");
        }
        tracing::info!("launching Deadlock {width}x{height}");
        let log = std::fs::File::create(cfg.capture_dir.join(layer::GAME_LOG))?;
        let child = Command::new(&cfg.proton)
            .args(&args)
            .current_dir(&win64)
            .env("DISPLAY", &cfg.display)
            .env("DBUS_SESSION_BUS_ADDRESS", &desktop.dbus_address)
            .env("PULSE_SERVER", &desktop.pulse_server)
            .env("STEAM_COMPAT_DATA_PATH", cfg.compat_dir())
            .env("STEAM_COMPAT_CLIENT_INSTALL_PATH", cfg.steam_root())
            .env("SteamAppId", DEADLOCK_APP_ID)
            .env("SteamGameId", DEADLOCK_APP_ID)
            .env("DLR_CAPTURE", "1")
            .env("DLR_CAPTURE_DIR", &cfg.capture_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .map_err(GameError::Spawn)?;

        // Connect immediately: the console replays its history before accepting commands.
        let ready = async {
            let vcon = VConsole::connect(cfg.vcon_port, CONSOLE_READY_TIMEOUT).await?;
            vcon.sync(CONSOLE_READY_TIMEOUT).await?;
            Ok::<_, VConsoleError>(vcon)
        };
        match ready.await {
            Ok(vcon) => {
                tracing::info!("game console ready");
                Ok(Self { child, vcon, spec, loaded_demo: None, demo_started: false, cfg: cfg.clone(), pulse_server: desktop.pulse_server.clone() })
            }
            Err(e) => {
                drop(child);
                kill_wine(cfg).await;
                Err(e.into())
            }
        }
    }

    /// The sound server the game plays into.
    pub fn pulse_server(&self) -> &str {
        &self.pulse_server
    }

    /// Whether the game still runs with `spec`.
    pub fn reusable_for(&mut self, spec: &LaunchSpec) -> bool {
        self.spec == *spec && matches!(self.child.try_wait(), Ok(None))
    }

    pub async fn shutdown(mut self) {
        let _ = self.vcon.send("quit").await;
        if tokio::time::timeout(Duration::from_secs(10), self.child.wait()).await.is_err() {
            let _ = self.child.kill().await;
        }
        kill_wine(&self.cfg).await;
    }

    /// Loads `demo` (unless it is already loaded) and waits until playback started.
    pub async fn load_demo(&mut self, demo: &Path) -> Result<(), GameError> {
        if self.loaded_demo.as_deref() == Some(demo) {
            return Ok(());
        }
        let name = demo.file_stem().ok_or_else(|| GameError::DemoLoad(format!("invalid demo path {}", demo.display())))?.to_string_lossy().into_owned();
        let link_dir = self.cfg.game_dir.join("game/citadel").join(REPLAY_SUBDIR);
        tokio::fs::create_dir_all(&link_dir).await?;
        let link = link_dir.join(format!("{name}.dem"));
        let _ = tokio::fs::remove_file(&link).await;
        tokio::fs::symlink(demo, &link).await?;

        tracing::info!("loading demo {name}");
        self.loaded_demo = None;
        // `playdemo` ends the demo that is playing, which then reports "Demo playback finished"
        // while the new one loads: that one line is not a failure of the new demo.
        let mut previous_ends = self.demo_started;
        self.demo_started = true;
        self.vcon
            .request(&format!("playdemo {REPLAY_SUBDIR}/{name}"), DEMO_LOAD_TIMEOUT, |line| {
                if line.contains("Host activate: Playing Demo") {
                    Some(Ok(()))
                } else if previous_ends && line.contains("Demo playback finished") {
                    previous_ends = false;
                    None
                } else if is_fatal(line) {
                    Some(Err(GameError::DemoLoad(line.to_owned())))
                } else {
                    None
                }
            })
            .await??;
        self.loaded_demo = Some(demo.to_path_buf());
        Ok(())
    }

    /// Seeks to `tick` (demo tick) and pauses there.
    async fn seek_paused(&self, tick: u32) -> Result<(), GameError> {
        self.vcon.send("host_framerate 0").await?;
        self.vcon.send("demo_pause").await?;
        let rx = self.vcon.subscribe();
        self.vcon.send(&format!("demo_goto {tick} 0 1")).await?;
        vconsole::wait_for(rx, SEEK_TIMEOUT, |line| {
            if line.contains("Demo Skipping finished") {
                Some(Ok(()))
            } else if is_fatal(line) {
                Some(Err(GameError::Seek { tick, line: line.to_owned() }))
            } else {
                None
            }
        })
        .await??;
        self.vcon.send("demo_pause").await?;
        Ok(self.vcon.sync(SYNC_TIMEOUT).await?)
    }

    /// Seeks to `tick` and sets up camera, HUD and frame timing for a capture, which then only
    /// has to resume the demo. Computed cameras start at `first_pose`.
    pub async fn prepare_shot(&self, tick: u32, camera: &CameraPlan, hud: &Hud, console: &[String], fps: u32) -> Result<(), GameError> {
        self.seek_paused(tick).await?;
        let v = &self.vcon;
        for c in camera_commands(camera) {
            v.send(&c).await?;
        }
        let visible = u8::from(hud.visible);
        v.send(&format!("citadel_hud_visible {visible}")).await?;
        // also hides the remaining Panorama overlays (match id watermark, overhead bars)
        v.send(&format!("r_drawpanorama {visible}")).await?;
        v.send("citadel_hide_replay_hud 1").await?;
        for c in hud.console.iter().chain(console) {
            v.send(c).await?;
        }
        // every rendered frame advances exactly 1/fps of demo time
        v.send(&format!("host_framerate {fps}")).await?;
        v.sync(SYNC_TIMEOUT).await?;
        tokio::time::sleep(CAMERA_SETTLE).await;
        Ok(())
    }

    /// Leaves the game paused at normal speed after a capture.
    pub async fn finish_shot(&self) -> Result<(), GameError> {
        self.vcon.send("demo_pause").await?;
        Ok(self.vcon.send("host_framerate 0").await?)
    }
}

/// Console commands that put the spectator camera into `camera`'s mode (computed cameras: at
/// their first pose).
pub fn camera_commands(camera: &CameraPlan) -> Vec<String> {
    let default_view = PlayerView::default();
    let view = match camera {
        CameraPlan::Player(_, view) => view,
        _ => &default_view,
    };
    let mut commands = view_commands(view);
    match camera {
        CameraPlan::Auto => commands.push("spec_autodirector 1".into()),
        // spec_player takes the controller entity index (verified in-game)
        CameraPlan::Player(p, _) => commands.extend(["spec_autodirector 0".into(), format!("spec_player {}", p.controller_entity_index)]),
        CameraPlan::Computed(poses) => commands.extend(std::iter::once("spec_autodirector 0".into()).chain(poses.first().map(Pose::command))),
    }
    commands
}

/// The player camera's distance and FOV. The `citadel_camera_override_*` convars are archived in
/// the game's config, so every shot sets them (defaults included) instead of inheriting the last
/// render's. They take effect on the next `spec_player`, so they come before it. Overrides replace
/// the hero's own camera offsets with the game's generic ones (verified in-game).
fn view_commands(view: &PlayerView) -> Vec<String> {
    if view.distance.is_none() && view.fov.is_none() {
        return vec!["citadel_camera_overrides_enabled 0".into(), format!("citadel_camera_override_fov {DEFAULT_FOV}")];
    }
    vec![
        "citadel_camera_overrides_enabled 1".into(),
        format!("citadel_camera_override_x_offset {:.1}", -view.distance.unwrap_or(DEFAULT_CAMERA_DISTANCE)),
        format!("citadel_camera_override_fov {:.1}", view.fov.unwrap_or(DEFAULT_FOV).clamp(50.0, 150.0)),
    ]
}

/// The game's defaults for `citadel_camera_override_x_offset` (negated) and `_fov`.
const DEFAULT_CAMERA_DISTANCE: f32 = 135.0;
const DEFAULT_FOV: f32 = 90.0;

/// Each Steam user's Deadlock directory (`userdata/<id>/1422450`).
async fn steam_users(cfg: &Config) -> Result<Vec<PathBuf>, GameError> {
    let userdata = cfg.steam_root().join("userdata");
    let mut dirs = tokio::fs::read_dir(&userdata).await.map_err(GameError::NoSteamUser)?;
    let mut users = Vec::new();
    while let Some(entry) = dirs.next_entry().await? {
        if entry.file_name().to_string_lossy().chars().all(|c| c.is_ascii_digit()) {
            users.push(entry.path().join(DEADLOCK_APP_ID));
        }
    }
    Ok(users)
}

/// Writes the game's video settings (`cfg/video.txt` in each Steam user's local config).
async fn write_video_config(cfg: &Config, video: &str) -> Result<(), GameError> {
    for user in steam_users(cfg).await? {
        let dir = user.join("local/cfg");
        tokio::fs::create_dir_all(&dir).await?;
        tokio::fs::write(dir.join("video.txt"), video).await?;
    }
    Ok(())
}

/// The account's hero settings: Steam Cloud keeps them in `remote/cfg`, the game copies them to
/// `game/citadel/cfg` at launch.
const HERO_SETTINGS: &str = "cfg/citadel_hero_settings.lst";

/// Drops the account's crosshair (the `crosshair_*` hero settings), so the game draws its default
/// one: spectators see their own crosshair on every hero without a hero-specific reticle, and the
/// crosshair has no console variables. The game writes its defaults back on exit.
async fn reset_crosshair(cfg: &Config) -> Result<(), GameError> {
    let mut files = vec![cfg.game_dir.join("game/citadel").join(HERO_SETTINGS)];
    files.extend(steam_users(cfg).await?.into_iter().map(|user| user.join("remote").join(HERO_SETTINGS)));
    for path in files {
        let Ok(text) = tokio::fs::read_to_string(&path).await else { continue };
        let kept = without_crosshair(&text);
        if kept != text {
            tokio::fs::write(&path, kept).await?;
        }
    }
    Ok(())
}

fn without_crosshair(settings: &str) -> String {
    settings.split_inclusive('\n').filter(|line| !line.trim_start().starts_with("crosshair_")).collect()
}

async fn read_gpu(path: &Path) -> Option<GpuId> {
    tokio::fs::read_to_string(path).await.ok()?.parse().ok()
}

/// Kills every process of the game's Wine prefix, and nothing else running under Wine.
pub async fn kill_wine(cfg: &Config) {
    if let Some(dir) = cfg.proton.parent() {
        // missing on the first start
        let _ = Command::new(dir.join("files/bin/wineserver")).arg("-k").env("WINEPREFIX", cfg.compat_dir().join("pfx")).status().await;
    }
    for pid in processes_with_env("STEAM_COMPAT_DATA_PATH", &cfg.compat_dir()) {
        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), nix::sys::signal::Signal::SIGKILL);
    }
}

/// Our own processes that were started with `name=value` in their environment, except this one.
fn processes_with_env(name: &str, value: &Path) -> Vec<i32> {
    let mut entry = format!("{name}=").into_bytes();
    entry.extend_from_slice(value.as_os_str().as_encoded_bytes());
    let own = std::process::id().to_string();
    let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
    dir.filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy() != own)
        .filter_map(|e| Some((e.file_name().to_str()?.parse().ok()?, std::fs::read(e.path().join("environ")).ok()?)))
        .filter(|(_, environ)| environ.split(|b| *b == 0).any(|v| v == entry))
        .map(|(pid, _)| pid)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_ids_are_truncated_like_dxgi() {
        assert_eq!("65541 0 llvmpipe".parse(), Ok(GpuId { vendor: 5, device: 0 }));
        assert_eq!("4318 8708 NVIDIA GeForce RTX 3090".parse(), Ok(GpuId { vendor: 0x10de, device: 0x2204 }));
        assert_eq!("garbage".parse::<GpuId>(), Err(()));
    }

    #[test]
    fn crosshair_settings_are_dropped() {
        let settings = "{\n\tbase = \n\t{\n\t\tcrosshair_pip_width = \"35\"\n\t\tmouse_sensitivity = \"1.7\"\n\t\tcrosshair_color_b = \"255\"\n\t}\n}";
        assert_eq!(without_crosshair(settings), "{\n\tbase = \n\t{\n\t\tmouse_sensitivity = \"1.7\"\n\t}\n}");
    }

    #[test]
    fn player_view_is_set_before_spec_player_and_reset_otherwise() {
        let wide = PlayerView { distance: Some(200.0), fov: Some(100.0) };
        assert_eq!(
            view_commands(&wide),
            ["citadel_camera_overrides_enabled 1", "citadel_camera_override_x_offset -200.0", "citadel_camera_override_fov 100.0"]
        );
        let fov_only = view_commands(&PlayerView { distance: None, fov: Some(200.0) });
        assert_eq!(fov_only.get(1).map(String::as_str), Some("citadel_camera_override_x_offset -135.0"));
        assert_eq!(fov_only.get(2).map(String::as_str), Some("citadel_camera_override_fov 150.0"));
        let auto = camera_commands(&CameraPlan::Auto);
        assert_eq!(auto, ["citadel_camera_overrides_enabled 0", "citadel_camera_override_fov 90", "spec_autodirector 1"]);
    }

    #[test]
    fn finds_only_processes_with_the_variable() {
        let start = |dir: &str| std::process::Command::new("sleep").arg("30").env("DLR_TEST_PREFIX", dir).spawn().unwrap();
        let (mut ours, mut other) = (start("/a/compat"), start("/a/compat2"));
        // the environment is the new program's only once `exec` is done
        let until = std::time::Instant::now() + Duration::from_secs(5);
        let mut found = Vec::new();
        while found.is_empty() && std::time::Instant::now() < until {
            found = processes_with_env("DLR_TEST_PREFIX", Path::new("/a/compat"));
        }
        let expected = i32::try_from(ours.id()).unwrap();
        for child in [&mut ours, &mut other] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert_eq!(found, [expected]);
    }
}
