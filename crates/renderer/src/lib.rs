//! Renders Deadlock demo clips to video with the real game client.
//!
//! A [`VideoSpec`] says what to render: the demo, the moment, the cameras, graphics and encoding.
//! Build one in code or read it from YAML ([`spec::parse`]). [`Renderer`] runs the game and turns
//! specs into video files, one after another, reusing the running game.
//!
//! ```no_run
//! use deadlock_renderer::spec::{Camera, Clip, DemoSource, Role, Shot, Target};
//! use deadlock_renderer::{Config, Renderer, VideoSpec};
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let killer = Target::Role(Role::Killer);
//! let video = VideoSpec {
//!     shots: vec![Shot::new(Camera::sky(killer.clone())).lasting(2.0), Shot::new(Camera::player(killer))],
//!     ..VideoSpec::new(DemoSource::Location("/demos/match.dem".into()), Clip::kill(0, 4.0, 2.0))
//! };
//! let mut renderer = Renderer::new(Config::from_env()?);
//! let rendered = renderer.render(&video, "first-kill").await?;
//! println!("{} ({} frames)", rendered.path.display(), rendered.frames);
//! renderer.shutdown().await;
//! # Ok(())
//! # }
//! ```
//!
//! # Layers
//!
//! - [`camera`] (crate `deadlock-camera`): camera rigs; pure math, usable without the game.
//! - [`demo_info`] (crate `deadlock-demo-info`): players, kills, match clock and positions of a demo.
//! - [`plan`]: a video and its demo → capture segments with one camera pose per frame.
//! - [`render`]: runs plans; [`game`] and [`capture`] are the parts it is made of.
//!
//! # Environment
//!
//! Rendering needs Linux with Proton, a Steam account that owns Deadlock, Xvfb, `PulseAudio`, ffmpeg
//! and the Vulkan capture layer; the repository's Dockerfile (target `runtime`) sets all of that
//! up. It **changes the game directory** (`gameinfo.gi`, `citadel/addons/pak01_dir.vpk`), the Steam
//! account's crosshair and its video settings: give it its own game copy, not the one you play on.
//! Planning ([`plan::plan`]) and demo parsing work anywhere.

pub mod capture;
pub mod config;
pub mod demo;
pub mod game;
pub mod jobs;
pub mod plan;
pub mod render;
pub mod spec;
pub mod util;

pub use deadlock_camera as camera;
pub use deadlock_demo_info as demo_info;

pub use self::config::Config;
pub use self::render::{RenderError, Rendered, Renderer};
pub use self::spec::VideoSpec;

/// Frame rate of every video. Audio sync is validated at exactly this rate (the game's sound
/// pipeline timing differs at other rates).
pub const FPS: u32 = 60;

/// Deadlock's Steam app id.
pub const DEADLOCK_APP_ID: &str = "1422450";
