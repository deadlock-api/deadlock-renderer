//! Renders videos one after another on a single, reused game instance.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt;

use crate::capture::{self, AudioOut, CaptureError, CaptureSpec, Drive, EncodeSpec, Encoder, Feed, Lockstep, audio};
use crate::config::Config;
use crate::demo::{DemoError, DemoStore};
use crate::demo_info::DemoInfo;
use crate::game::desktop::{Desktop, DesktopError};
use crate::game::video::VideoSettings;
use crate::game::{self, GameError, GameSession, LaunchSpec};
use crate::plan::{self, CameraPlan, Plan, PlanError, ValidationError};
use crate::spec::{Codec, DemoSource, EncoderChoice, OutputSettings, VideoSpec};

#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error(transparent)]
    Validation(#[from] ValidationError),
    #[error(transparent)]
    Plan(#[from] PlanError),
    #[error("demo")]
    Demo(#[from] DemoError),
    #[error("desktop (display, sound server, Steam)")]
    Desktop(#[from] DesktopError),
    #[error("game")]
    Game(#[from] GameError),
    #[error("capture")]
    Capture(#[from] CaptureError),
    #[error("I/O error")]
    Io(#[from] std::io::Error),
    #[error("hardware encoder {0} is not available (use `encoder: auto` or `software`)")]
    EncoderUnavailable(Encoder),
}

/// A finished video, and which part of the demo it shows (frame `i` shows demo tick
/// `start_tick + i * tick_rate / fps`).
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Rendered {
    pub path: PathBuf,
    pub start_tick: u32,
    pub end_tick: u32,
    pub tick_rate: f32,
    pub frames: u64,
    pub fps: u32,
}

/// Renders videos on one game instance, which starts with the first video and is reused as long
/// as resolution, graphics and hidden HUD components stay the same.
#[derive(Debug)]
pub struct Renderer {
    cfg: Config,
    demos: DemoStore,
    desktop: Option<Desktop>,
    game: Option<GameSession>,
    /// Hardware encoders probed so far.
    encoders: HashMap<Encoder, bool>,
}

/// Everything a video needs before the game is touched.
struct Prepared<'a> {
    video: &'a VideoSpec,
    settings: VideoSettings,
    out: OutputSettings,
    output: PathBuf,
    encoder: Encoder,
    demo: PathBuf,
    plan: Plan,
    tick_rate: f32,
}

impl Renderer {
    pub fn new(cfg: Config) -> Self {
        let demos = DemoStore::new(cfg.demos_dir.clone());
        Self { cfg, demos, desktop: None, game: None, encoders: HashMap::new() }
    }

    /// Players, kills, match clock and positions of a demo (downloaded if needed), e.g. to decide
    /// what to render. Does not start the game.
    pub async fn demo_info(&self, demo: &DemoSource) -> Result<Arc<DemoInfo>, DemoError> {
        let path = self.demos.resolve(&demo.location()).await?;
        self.demos.info(&path).await
    }

    /// Quits the game and Steam.
    pub async fn shutdown(mut self) {
        if let Some(g) = self.game.take() {
            g.shutdown().await;
        }
    }

    /// Renders one video. `name` is used for log messages and the default output file name.
    pub async fn render(&mut self, video: &VideoSpec, name: &str) -> Result<Rendered, RenderError> {
        // Steam takes a while to log on: start it while the demo downloads and parses
        let (cfg, desktop) = (&self.cfg, &mut self.desktop);
        let start_desktop = async {
            if desktop.is_none() {
                *desktop = Some(Desktop::start(cfg).await?);
            }
            Ok::<_, RenderError>(())
        };
        let (prepared, started) = tokio::join!(prepare(cfg, &self.demos, &mut self.encoders, video, name), start_desktop);
        let prepared = prepared?;
        started?;
        let result = self.execute(&prepared, name).await;
        if result.is_err()
            && let Some(g) = self.game.take()
        {
            // the game may be in any state (mid-capture, wrong camera): start fresh next time
            g.shutdown().await;
        }
        result
    }

    async fn execute(&mut self, p: &Prepared<'_>, name: &str) -> Result<Rendered, RenderError> {
        let segments = &p.plan.segments;
        let fps = crate::FPS;
        // a single silent segment is encoded straight into the output; everything else is joined
        let direct = segments.len() == 1 && !p.video.audio;
        let audio_path = hidden_sibling(&p.output, "audio.f32");
        let mut audio_file = if p.video.audio { Some(tokio::fs::File::create(&audio_path).await?) } else { None };
        let mut done_frames = 0u64;
        let mut parts = Vec::with_capacity(segments.len());
        for (i, segment) in segments.iter().enumerate() {
            let launch = LaunchSpec { width: p.video.resolution.width, height: p.video.resolution.height, video: p.settings, hud: segment.hud.styles.clone() };
            let game = ensure_game(&self.cfg, &mut self.desktop, &mut self.game, launch).await?;
            game.load_demo(&p.demo).await?;
            let part = if direct { p.output.clone() } else { hidden_sibling(&p.output, &format!("part{i}.mp4")) };
            let started = Instant::now();
            game.prepare_shot(segment.seek_tick, &segment.camera, &segment.hud, &segment.console, fps).await?;
            let spec = CaptureSpec {
                capture_dir: &self.cfg.capture_dir,
                frames: segment.frames,
                skip_frames: segment.skip_frames,
                encode: EncodeSpec {
                    output: &part,
                    fps,
                    encoder: p.encoder,
                    crf: p.out.crf,
                    preset: p.out.preset.as_deref(),
                    ffmpeg_args: &p.out.ffmpeg_args,
                    faststart: direct,
                },
            };
            let restore = game::camera_commands(&segment.camera);
            let feed = match &segment.camera {
                CameraPlan::Computed(poses) => Some(Feed::Poses(poses)),
                CameraPlan::Auto | CameraPlan::Player(..) if p.video.audio => Some(Feed::Game(&restore)),
                CameraPlan::Auto | CameraPlan::Player(..) => None,
            };
            let drive = match feed {
                Some(feed) => Drive::Lockstep(Lockstep {
                    feed,
                    delay: self.cfg.lockstep_delay,
                    pace: p.video.audio.then(|| Duration::from_secs_f64(1.0 / f64::from(fps))),
                    audio_markers: p.video.audio.then_some(fps),
                    test_commands: &self.cfg.test_commands,
                }),
                None => Drive::FreeRun,
            };
            // sample counts from the running total, so fractional samples per frame never drift
            let samples = audio::sample_frames(done_frames + segment.frames, fps) - audio::sample_frames(done_frames, fps);
            done_frames += segment.frames;
            let pulse_server = game.pulse_server();
            let audio = audio_file.as_mut().map(|out| AudioOut { pulse_server, out, samples });
            let swapchain = capture::layer::read_swapchain(&self.cfg.capture_dir).await?;
            let mut captured = capture::capture(&spec, swapchain, &game.vcon, drive, audio).await;
            game.finish_shot().await?;
            if let Err(CaptureError::AudioSync(why)) = &captured {
                // the markers can be inconclusive (e.g. silence at the wrong moment)
                // once more, with a longer preroll where the camera allows it: more room for the markers
                let (seek_tick, skip_frames) = segment.retry.unwrap_or((segment.seek_tick, segment.skip_frames));
                tracing::warn!("{name}: shot {}: {why}; capturing it again ({} preroll frames)", i + 1, skip_frames);
                game.prepare_shot(seek_tick, &segment.camera, &segment.hud, &segment.console, fps).await?;
                let audio = audio_file.as_mut().map(|out| AudioOut { pulse_server, out, samples });
                let spec = CaptureSpec { skip_frames, ..spec };
                captured = capture::capture(&spec, swapchain, &game.vcon, drive, audio).await;
                game.finish_shot().await?;
            }
            captured?;
            tracing::info!("{name}: shot {}/{} ({} frames) in {:.1?}", i + 1, segments.len(), segment.frames, started.elapsed());
            parts.push(part);
        }
        if !direct {
            if let Some(mut f) = audio_file.take() {
                f.flush().await?;
            }
            let audio = p.video.audio.then_some(audio_path.as_path());
            capture::ffmpeg::finish(&parts, audio, &p.output).await?;
            for part in parts.iter().map(PathBuf::as_path).chain(audio) {
                let _ = tokio::fs::remove_file(part).await;
            }
        }
        Ok(Rendered { path: p.output.clone(), start_tick: p.plan.start_tick, end_tick: p.plan.end_tick, tick_rate: p.tick_rate, frames: done_frames, fps })
    }
}

/// The running game if it matches `spec`, otherwise a freshly launched one.
async fn ensure_game<'g>(
    cfg: &Config,
    desktop: &mut Option<Desktop>,
    game: &'g mut Option<GameSession>,
    spec: LaunchSpec,
) -> Result<&'g mut GameSession, RenderError> {
    let reusable = game.as_mut().is_some_and(|g| g.reusable_for(&spec));
    let session = match game.take() {
        Some(g) if reusable => g,
        old => {
            match old {
                Some(g) => g.shutdown().await,
                // leftovers of a crashed run
                None => game::kill_wine(cfg).await,
            }
            let desktop = match desktop.take() {
                Some(d) => desktop.insert(d),
                None => desktop.insert(Desktop::start(cfg).await?),
            };
            GameSession::launch(cfg, desktop, spec).await?
        }
    };
    Ok(game.insert(session))
}

/// Validates, resolves the demo and plans the video; nothing here touches the game.
async fn prepare<'a>(
    cfg: &Config,
    demos: &DemoStore,
    encoders: &mut HashMap<Encoder, bool>,
    video: &'a VideoSpec,
    name: &str,
) -> Result<Prepared<'a>, RenderError> {
    let settings = plan::validate(video, cfg.max_width, cfg.max_height)?;
    let out = video.output.settings();
    let output = out.path.clone().unwrap_or_else(|| cfg.output_dir.join(format!("{name}.mp4")));
    if let Some(parent) = output.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let encoder = choose_encoder(encoders, out.encoder, out.codec).await?;
    let demo = demos.resolve(&video.demo.location()).await?;
    let info = demos.info(&demo).await?;
    let plan = plan::plan(&info, video)?;
    tracing::info!(
        "{name}: ticks {}..{}, {} shot(s), {} frames at {} fps, {encoder}",
        plan.start_tick,
        plan.end_tick,
        plan.segments.len(),
        plan.segments.iter().map(|s| s.frames).sum::<u64>(),
        crate::FPS
    );
    Ok(Prepared { video, settings, out, output, encoder, demo, plan, tick_rate: info.tick_rate })
}

async fn choose_encoder(probed: &mut HashMap<Encoder, bool>, choice: EncoderChoice, codec: Codec) -> Result<Encoder, RenderError> {
    if choice == EncoderChoice::Software {
        return Ok(Encoder::software(codec));
    }
    let hardware = Encoder::hardware(codec);
    let available = match probed.get(&hardware) {
        Some(known) => *known,
        None => *probed.entry(hardware).or_insert(hardware.available().await),
    };
    match choice {
        _ if available => Ok(hardware),
        EncoderChoice::Hardware => Err(RenderError::EncoderUnavailable(hardware)),
        EncoderChoice::Auto | EncoderChoice::Software => Ok(Encoder::software(codec)),
    }
}

/// A temporary file next to the output: `.<stem>.<suffix>`.
fn hidden_sibling(output: &Path, suffix: &str) -> PathBuf {
    let stem = output.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    output.with_file_name(format!(".{stem}.{suffix}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendering_can_be_spawned() {
        fn send<T: Send>(_: &T) {}
        let mut renderer = Renderer::new(Config::from_env().unwrap());
        let video = crate::spec::parse("demo: x\nclip: {kill: 0}").unwrap().remove(0);
        send(&renderer.render(&video, "x"));
    }
}
