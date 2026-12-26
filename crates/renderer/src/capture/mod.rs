//! Frame capture through the `VK_LAYER_DLR_capture` Vulkan layer, encoded by ffmpeg.
//!
//! The layer is armed through files in the capture directory (see [`layer`]); it then streams raw
//! swapchain images into a FIFO, which ffmpeg reads. In lockstep mode the layer reports every
//! present on a UNIX socket and waits for a reply, which gives the controller a window to send
//! that frame's camera pose (see [`lockstep`]).

pub mod audio;
pub mod ffmpeg;
pub mod layer;
pub mod lockstep;

use std::path::Path;
use std::process::ExitStatus;
use std::time::Duration;

use tokio::net::UnixListener;
use tokio::process::Child;

pub use self::ffmpeg::{EncodeSpec, Encoder};
pub use self::layer::Swapchain;
pub use self::lockstep::{Feed, Lockstep};
use crate::game::vconsole::{VConsole, VConsoleError};

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("swapchain info not written by the capture layer (is the layer loaded?)")]
    NoSwapchain(#[source] std::io::Error),
    #[error("malformed swapchain info {0:?}")]
    BadSwapchain(String),
    #[error("unsupported swapchain format {0}")]
    UnsupportedFormat(i32),
    #[error("cannot create the frame FIFO")]
    Fifo(#[source] nix::Error),
    #[error("cannot start ffmpeg")]
    Spawn(#[source] std::io::Error),
    #[error("the capture layer did not pick up the capture request (no frames presented?)")]
    NotArmed,
    #[error("capture timed out after {0:?}")]
    Timeout(Duration),
    #[error("ffmpeg failed ({status}): {log}")]
    Ffmpeg { status: ExitStatus, log: String },
    #[error("the capture layer wrote {written} of {expected} frames")]
    FrameCount { written: u64, expected: u64 },
    #[error("lockstep connection to the capture layer failed")]
    Lockstep(#[source] std::io::Error),
    #[error("the audio recording has {recorded} of {needed} sample frames")]
    AudioShort { recorded: u64, needed: u64 },
    #[error("cannot align the audio: {0}")]
    AudioSync(&'static str),
    #[error("game console")]
    Console(#[from] VConsoleError),
    #[error("I/O error")]
    Io(#[from] std::io::Error),
}

/// How the demo advances during a capture.
#[derive(Debug, Clone, Copy)]
pub enum Drive<'a> {
    /// Resume and let the game run freely.
    FreeRun,
    /// The layer waits at every present until that frame's commands are sent.
    Lockstep(Lockstep<'a>),
}

/// Where the audio of a capture goes: `samples` sample frames, matching the captured frames,
/// are appended to `out` (raw interleaved `f32`, see [`audio`]). Needs a real-time paced
/// lockstep capture with the audio marker.
#[derive(Debug)]
pub struct AudioOut<'a> {
    pub pulse_server: &'a str,
    pub out: &'a mut tokio::fs::File,
    pub samples: u64,
}

#[derive(Debug)]
pub struct CaptureSpec<'a> {
    pub capture_dir: &'a Path,
    pub frames: u64,
    /// Moving frames dropped before the first output frame (preroll).
    pub skip_frames: u64,
    pub encode: EncodeSpec<'a>,
}

/// The audio marker shows up at most this long after it was sent (mixer and server latency).
const MARKER_SLACK: Duration = Duration::from_secs(1);

/// Runs one capture: starts ffmpeg (and the audio recording), arms the layer, resumes the demo
/// and waits until all frames are encoded.
pub async fn capture(spec: &CaptureSpec<'_>, swapchain: Swapchain, vcon: &VConsole, drive: Drive<'_>, audio: Option<AudioOut<'_>>) -> Result<(), CaptureError> {
    let dir = spec.capture_dir;
    let (fifo, socket) = (dir.join(layer::FIFO), dir.join(layer::LOCK_SOCKET));
    for f in [layer::ARM, layer::ARMED, layer::DONE, layer::FIFO, layer::LOCK_SOCKET] {
        // stale files from an earlier capture; missing is fine
        let _ = tokio::fs::remove_file(dir.join(f)).await;
    }
    let recorder = match &audio {
        Some(a) => {
            vcon.send(audio::MUTE).await?;
            vcon.sync(Duration::from_secs(30)).await?;
            tokio::time::sleep(audio::MUTE_SETTLE).await;
            Some(audio::Recorder::start(a.pulse_server, &dir.join("audio.raw"))?)
        }
        None => None,
    };
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR).map_err(CaptureError::Fifo)?;
    let mut ffmpeg = ffmpeg::spawn(&spec.encode, swapchain, &fifo)?;
    let result = run(spec, &fifo, &socket, &mut ffmpeg, vcon, drive).await;
    if result.is_err() {
        let _ = ffmpeg.kill().await;
    }
    for f in [fifo, socket] {
        let _ = tokio::fs::remove_file(f).await;
    }
    let report = result?;
    if let (Some(recorder), Some(out)) = (recorder, audio) {
        let aligned = align_audio(spec, recorder, report, out).await;
        vcon.send(audio::UNMUTE).await?;
        aligned?;
    }
    Ok(())
}

/// Cuts the recording to the captured frames.
///
/// The game state shown at present `x` was simulated right after present `x - latency` was
/// released, and that is when its sounds started (at the next mix block). Each audio marker
/// unmuted the game right after a known present, so its onset ties the recording to the release
/// times; frames are released at real-time intervals, except for stalls, which the recording
/// contains as extra time and which are cut out again.
async fn align_audio(spec: &CaptureSpec<'_>, recorder: audio::Recorder, report: Option<lockstep::Report>, out: AudioOut<'_>) -> Result<(), CaptureError> {
    let report = report.ok_or(CaptureError::AudioSync("audio needs a lockstep capture"))?;
    let (Some(moving_start), Some(latency), Some(marker_sent)) = (report.moving_start, report.latency, report.marker_sent) else {
        return Err(CaptureError::AudioSync("the calibration marker was not detected (increase `preroll`)"));
    };
    let fps = spec.encode.fps;
    let first_output = moving_start + spec.skip_frames;
    if report.unmuted.is_empty() || report.unmuted.iter().any(|&(_, frame)| frame.is_some_and(|f| f >= first_output)) {
        return Err(CaptureError::AudioSync("the audio markers reach into the output (increase `preroll`)"));
    }
    let stall = |present: u64| audio::duration_frames(report.stalled_until(present));
    // the markers were recorded long ago (during the preroll); the clip's end may still be in flight
    let raw = recorder.snapshot().await?;
    let mut onsets = Vec::with_capacity(report.unmuted.len());
    let mut from = 0;
    for _ in &report.unmuted {
        let onset = audio::find_onset(&raw, from).ok_or(CaptureError::AudioSync("no sound after an audio marker"))?;
        onsets.push(onset);
        from = onset + 1;
    }
    // where the first onset should roughly be by the wall clock (it comes later by the latency)
    let expected = audio::duration_frames(marker_sent - recorder.started());
    let (early, slack) = (audio::duration_frames(Duration::from_millis(50)), audio::duration_frames(MARKER_SLACK));
    let first_onset = onsets.first().copied().unwrap_or_default();
    if first_onset + early < expected || first_onset > expected + slack {
        return Err(CaptureError::AudioSync("the marker onset is far from where it should be (sound before the marker?)"));
    }
    // each marker's estimate of the sample frame where the output starts: its onset belongs to
    // the first frame that shows its sky shot
    let estimates: Vec<u64> = report
        .unmuted
        .iter()
        .zip(&onsets)
        .filter_map(|(&(_, frame), &onset)| {
            let frame = frame?;
            Some(onset + audio::sample_frames(first_output - frame, fps) + stall(first_output) - stall(frame))
        })
        .collect();
    tracing::debug!("audio markers {:?} (latency {latency}), onsets {onsets:?}, start estimates {estimates:?}", report.unmuted);
    let start = audio::grid_start(&estimates).ok_or(CaptureError::AudioSync("the audio markers disagree"))?;
    let base = first_output;

    // runs of output frames between stalls: (first output frame, extra recorded sample frames)
    let mut runs = vec![(0u64, 0u64)];
    runs.extend(report.stalls.iter().filter(|(at, _)| *at > base && *at < base + spec.frames).map(|&(at, _)| (at - base, stall(at) - stall(base))));
    if runs.len() > 1 {
        let total = report.stalled_until(base + spec.frames).saturating_sub(report.stalled_until(base));
        tracing::info!("{} frame(s) rendered slower than real time ({total:.1?} in total); the audio is cut to match", runs.len() - 1);
    }
    let end_extra = runs.last().map_or(0, |r| r.1);
    let raw = recorder.finish(start + end_extra + out.samples).await?;
    let mut written = 0;
    for (i, &(frame, extra)) in runs.iter().enumerate() {
        let len = match runs.get(i + 1) {
            Some(&(next, _)) => audio::sample_frames(next, fps) - audio::sample_frames(frame, fps),
            None => out.samples.saturating_sub(written),
        };
        audio::append(out.out, &raw, start + extra + audio::sample_frames(frame, fps), len).await?;
        written += len;
    }
    Ok(())
}

async fn run(
    spec: &CaptureSpec<'_>,
    fifo: &Path,
    socket: &Path,
    ffmpeg: &mut Child,
    vcon: &VConsole,
    drive: Drive<'_>,
) -> Result<Option<lockstep::Report>, CaptureError> {
    let dir = spec.capture_dir;
    // generous upper bound: even software rendering manages a frame per second
    let per_frame = match drive {
        Drive::FreeRun => Duration::from_secs(2),
        Drive::Lockstep(ls) => Duration::from_secs(2) + ls.delay + ls.pace.unwrap_or_default(),
    };
    let timeout = Duration::from_secs(60) + per_frame * u32::try_from(spec.frames + spec.skip_frames).unwrap_or(u32::MAX);
    let deadline = tokio::time::Instant::now() + timeout;
    let report = match drive {
        Drive::Lockstep(ls) => {
            let listener = UnixListener::bind(socket).map_err(CaptureError::Lockstep)?;
            layer::arm(dir, fifo, spec.frames, spec.skip_frames, true).await?;
            let first_output_present = spec.skip_frames + lockstep::RESUME_PRESENTS;
            let report = tokio::time::timeout_at(deadline, lockstep::run(&listener, vcon, ls, first_output_present))
                .await
                .map_err(|_| CaptureError::Timeout(timeout))??;
            Some(report)
        }
        Drive::FreeRun => {
            layer::arm(dir, fifo, spec.frames, spec.skip_frames, false).await?;
            layer::wait_armed(dir).await?;
            vcon.send("demo_resume").await?;
            None
        }
    };

    let status = tokio::time::timeout_at(deadline, ffmpeg.wait()).await.map_err(|_| CaptureError::Timeout(timeout))??;
    let log = spec.encode.log();
    if !status.success() {
        let text = tokio::fs::read_to_string(&log).await.unwrap_or_default();
        return Err(CaptureError::Ffmpeg { status, log: ffmpeg::log_tail(&text) });
    }
    let written = layer::frames_written(dir).await;
    if written != spec.frames {
        return Err(CaptureError::FrameCount { written, expected: spec.frames });
    }
    let _ = tokio::fs::remove_file(log).await;
    Ok(report)
}
