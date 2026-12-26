//! The game side: a virtual desktop with a headless Steam client, the Deadlock client driven over
//! its console, and the files it is configured with (graphics settings, HUD modifications).

pub mod desktop;
pub mod hud;
mod session;
pub mod vconsole;
pub mod video;

pub use self::session::{GameError, GameSession, LaunchSpec, camera_commands, kill_wine};
