//! Lockstep capture: the layer pauses at every present until that frame's camera command is sent.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

use super::CaptureError;
use super::layer::{ARM_TIMEOUT, Present};
use crate::camera::Pose;
use crate::game::vconsole::VConsole;

/// Camera commands take effect a few frames after they are sent, and that delay differs from the
/// delay of `demo_resume` (and between runs). It is measured in every capture: at
/// `MARKER_AT` the camera briefly looks straight up into the sky; the frame where that shows up in
/// the read-back thumbnails gives the delay. Both happen during the (discarded) preroll.
pub const MARKER_AT: u64 = 10;
const MARKER_FRAMES: u64 = 2;
const MARKER_POSE: Pose = Pose { position: [0.0, 0.0, 30000.0], pitch: -89.0, yaw: 0.0 };
/// Moving frames before the first output frame that lockstep captures need, so the latency is
/// calibrated (marker plus a generous latency) before frames are kept.
pub const MIN_PREROLL_FRAMES: u64 = MARKER_AT + MARKER_FRAMES + 12;
/// Poses needed beyond the last output frame: frames are read back a few presents late, and
/// console commands take effect a few frames after they are sent.
pub const POSE_TAIL_FRAMES: usize = 16;
/// The demo starts moving about this many presents after the capture was armed.
pub const RESUME_PRESENTS: u64 = 3;
/// Audio markers: the game is muted from the start of a capture; each marker unmutes it for at
/// least `MARKER_UNMUTED` and mutes it again for at least `MARKER_MUTED` (the last one stays
/// unmuted). Every unmute shows up at the next mix block boundary; markers at different phases of
/// the block grid narrow down where the grid lies relative to the frames (see
/// [`super::audio::grid_start`]).
const MAX_AUDIO_MARKERS: u64 = 6;
const MARKER_UNMUTED: Duration = Duration::from_millis(60);
const MARKER_MUTED: Duration = Duration::from_millis(100);
/// Presents between the last unmute and the first output frame (command latency plus margin).
const AUDIO_MARKER_MARGIN: u64 = 8;

/// Presents at which the audio markers unmute the game, and how long each stays unmuted. The
/// spacing is chosen so the markers' phases within a mix block are spread evenly.
fn audio_markers(fps: u32, first_output_present: u64) -> (Vec<u64>, u64) {
    let frames = |d: Duration| u64::try_from((d.as_nanos() * u128::from(fps)).div_ceil(1_000_000_000).max(1)).unwrap_or(1);
    let unmuted = frames(MARKER_UNMUTED);
    let min_cycle = unmuted + frames(MARKER_MUTED);
    let room = first_output_present.saturating_sub(MARKER_AT + AUDIO_MARKER_MARGIN);
    let markers = |cycle: u64| -> Vec<u64> { (0..(room / cycle + 1).min(MAX_AUDIO_MARKERS)).map(|i| MARKER_AT + i * cycle).collect() };
    let best = (min_cycle..min_cycle * 2).min_by_key(|&cycle| expected_window(&markers(cycle), fps)).unwrap_or(min_cycle);
    (markers(best), unmuted)
}

/// Expected width of the window the markers leave for the block grid (in units of
/// 1 / (fps * 44100) s): the gaps between their phases, weighted by the chance of containing it.
fn expected_window(markers: &[u64], fps: u32) -> u128 {
    use super::audio::{MIX_BLOCK_FRAMES, MIX_RATE};
    let block = u128::from(MIX_BLOCK_FRAMES) * u128::from(fps);
    let mut phases: Vec<u128> = markers.iter().map(|&m| u128::from(m) * u128::from(MIX_RATE) % block).collect();
    phases.sort_unstable();
    let gaps = phases.windows(2).filter_map(|w| Some(w.get(1)? - w.first()?));
    let wrap = phases.first().zip(phases.last()).map_or(block, |(first, last)| first + block - last);
    gaps.chain(std::iter::once(wrap)).map(|g| g * g).sum::<u128>() / block
}

/// Mean absolute thumbnail difference (0-255) that counts as the marker cut.
const MARKER_THRESHOLD: u32 = 24;

fn thumb_diff(a: &[u8; 16], b: &[u8; 16]) -> u32 {
    a.iter().zip(b).map(|(x, y)| u32::from(x.abs_diff(*y))).sum::<u32>() / 16
}

/// Maps presents to camera poses, calibrating the command latency on the fly, and finds the
/// frames where markers show up.
///
/// The game simulates a frame ahead while the previous one is presented, so whether a command
/// lands one or two frames after the present it was sent at is a race; every marker that has to
/// be tied to a frame exactly (the audio markers) is therefore found in the frames themselves.
#[derive(Default)]
struct Calibration {
    moving_start: Option<u64>,
    latency: Option<u64>,
    /// Presents at which a marker (sky shot) starts.
    markers: Vec<u64>,
    /// Read-back thumbnails by present index.
    thumbs: Vec<(u64, [u8; 16])>,
}

impl Calibration {
    fn new(markers: Vec<u64>) -> Self {
        Self { markers, ..Self::default() }
    }

    fn observe(&mut self, p: &Present) {
        if self.moving_start.is_none() {
            self.moving_start = p.moving_start;
        }
        let Some((index, thumb)) = p.drained else { return };
        self.thumbs.push((index, thumb));
        if self.latency.is_none()
            && let Some(frame) = self.marker_frame(MARKER_AT)
        {
            self.latency = Some(frame - MARKER_AT);
            tracing::debug!("camera command latency: {} frames (motion from present {:?})", frame - MARKER_AT, self.moving_start);
        }
    }

    /// The first frame showing the marker sent at present `sent` (a cut in the thumbnails).
    fn marker_frame(&self, sent: u64) -> Option<u64> {
        self.thumbs.windows(2).find_map(|w| {
            let (&(prev_index, prev), &(index, thumb)) = (w.first()?, w.get(1)?);
            (index > sent && index <= sent + MARKER_FRAMES + 3 && prev_index + 1 == index && thumb_diff(&prev, &thumb) > MARKER_THRESHOLD).then_some(index)
        })
    }

    fn in_marker(&self, index: u64) -> bool {
        self.markers.iter().any(|&m| (m..m + MARKER_FRAMES).contains(&index))
    }

    /// Index of the pose to send with present `index` (poses are indexed by moving frame).
    fn pose_for(&self, index: u64) -> Option<usize> {
        if self.in_marker(index) {
            return None;
        }
        let frame = match (self.latency, self.moving_start) {
            (Some(latency), Some(start)) => (index + latency).saturating_sub(start),
            _ => index,
        };
        Some(usize::try_from(frame).unwrap_or(usize::MAX))
    }
}

/// A frame released this much later than its real-time slot counts as a stall.
const STALL_THRESHOLD: Duration = Duration::from_millis(2);

/// What the camera does in a lockstep capture.
#[derive(Debug, Clone, Copy)]
pub enum Feed<'a> {
    /// One computed pose per moving frame.
    Poses(&'a [Pose]),
    /// A game-driven camera: these commands restore it after the calibration marker.
    Game(&'a [String]),
}

#[derive(Debug, Clone, Copy)]
pub struct Lockstep<'a> {
    pub feed: Feed<'a>,
    /// Minimum time between sending a frame's commands and releasing the frame: the game's
    /// console thread polls its socket every few milliseconds, and a command that arrives late
    /// lands one frame late (visible camera judder).
    pub delay: Duration,
    /// Release frames at this interval of wall-clock time (real time, for audio).
    pub pace: Option<Duration>,
    /// Audio markers (the game must be muted when the capture starts) at this frame rate.
    pub audio_markers: Option<u32>,
    /// Extra commands at given presents (development: `DLR_TEST_COMMANDS`, see the README).
    pub test_commands: &'a [(u64, String)],
}

/// Timing facts of a finished lockstep capture.
#[derive(Debug, Clone)]
pub struct Report {
    /// Presents between sending a command and the first frame showing its effect.
    pub latency: Option<u64>,
    /// Present index of the first frame showing the demo in motion.
    pub moving_start: Option<u64>,
    /// When the camera marker (and the first audio marker) was sent.
    pub marker_sent: Option<tokio::time::Instant>,
    /// Audio markers: the present at which each unmuted the game, and the first frame showing
    /// its sky shot (`None` if no cut was found).
    pub unmuted: Vec<(u64, Option<u64>)>,
    /// Frames released later than their real-time slot, and by how much: the game stood still
    /// while the sound clock went on, so later frames are this much later in the recording.
    pub stalls: Vec<(u64, Duration)>,
}

impl Report {
    /// Stall time up to and including present `index`.
    pub fn stalled_until(&self, index: u64) -> Duration {
        self.stalls.iter().filter(|(at, _)| *at <= index).map(|(_, d)| *d).sum()
    }
}

/// Answers the layer's per-present handshakes: resumes the demo with the first present and sends
/// each frame's commands, until the layer closes the connection (all frames written).
/// `first_output_present` is the first present that ends up in the video.
pub async fn run(listener: &UnixListener, vcon: &VConsole, ls: Lockstep<'_>, first_output_present: u64) -> Result<Report, CaptureError> {
    let (mut stream, _) = tokio::time::timeout(ARM_TIMEOUT, listener.accept()).await.map_err(|_| CaptureError::NotArmed)?.map_err(CaptureError::Lockstep)?;
    let (unmutes, unmuted_for) = ls.audio_markers.map_or_else(|| (Vec::new(), 0), |fps| audio_markers(fps, first_output_present));
    let mut calibration = Calibration::new(std::iter::once(MARKER_AT).chain(unmutes.iter().copied()).collect());
    let mut report = Report { latency: None, moving_start: None, marker_sent: None, unmuted: Vec::new(), stalls: Vec::new() };
    let mut shift = Duration::ZERO;
    let last_unmute = unmutes.last().copied();
    let mut warned = false;
    let mut start = tokio::time::Instant::now();
    let mut msg = [0u8; Present::SIZE];
    while stream.read_exact(&mut msg).await.is_ok() {
        let present = Present::parse(&msg);
        calibration.observe(&present);
        let mut commands: Vec<String> = Vec::new();
        if present.index == 0 {
            start = tokio::time::Instant::now();
            commands.push("demo_resume".into());
        }
        commands.extend(ls.test_commands.iter().filter(|(at, _)| *at == present.index).map(|(_, c)| c.clone()));
        if unmutes.contains(&present.index) {
            commands.push(super::audio::UNMUTE.into());
        } else if Some(present.index) < last_unmute && unmutes.iter().any(|u| present.index == u + unmuted_for) {
            commands.push(super::audio::MUTE.into());
        }
        if present.index == MARKER_AT {
            report.marker_sent = Some(tokio::time::Instant::now());
        }
        match (calibration.pose_for(present.index), ls.feed) {
            (None, _) => commands.push(MARKER_POSE.command()),
            (Some(frame), Feed::Poses(poses)) => commands.extend(poses.get(frame).or_else(|| poses.last()).map(Pose::command)),
            (Some(_), Feed::Game(restore)) if calibration.in_marker(present.index.saturating_sub(MARKER_FRAMES)) && !calibration.in_marker(present.index) => {
                commands.extend(restore.iter().cloned());
            }
            (Some(_), Feed::Game(_)) => {}
        }
        for c in &commands {
            vcon.send(c).await?;
        }
        let mut ready = tokio::time::Instant::now();
        if !commands.is_empty() {
            ready += ls.delay;
        }
        if let Some(frame) = ls.pace {
            let slot = start + shift + frame * u32::try_from(present.index).unwrap_or(u32::MAX);
            tokio::time::sleep_until(ready.max(slot)).await;
            // a late frame moves the rest of the schedule; the audio is cut to match
            let late = tokio::time::Instant::now().saturating_duration_since(slot);
            if late > STALL_THRESHOLD {
                shift += late;
                report.stalls.push((present.index, late));
            }
        } else {
            tokio::time::sleep_until(ready).await;
        }
        if !warned && calibration.latency.is_none() && present.index >= first_output_present {
            tracing::warn!("camera latency not calibrated before the first output frame (increase `preroll`); timing may be off by a few frames");
            warned = true;
        }
        stream.write_all(b"g").await.map_err(CaptureError::Lockstep)?;
    }
    report.latency = calibration.latency;
    report.moving_start = calibration.moving_start;
    report.unmuted = unmutes.iter().map(|&u| (u, calibration.marker_frame(u))).collect();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn present(index: u64, moving: i64, drained: i64, level: u8) -> Present {
        let mut msg = [0u8; 40];
        msg[..8].copy_from_slice(&index.to_le_bytes());
        msg[8..16].copy_from_slice(&moving.to_le_bytes());
        msg[16..24].copy_from_slice(&drained.to_le_bytes());
        msg[24..].fill(level);
        Present::parse(&msg)
    }

    #[test]
    fn calibration_finds_the_marker() {
        let mut c = Calibration::new(vec![MARKER_AT]);
        // motion starts at present 2; the marker (sent at 10) shows up at 13 -> latency 3
        for i in 0..20u64 {
            let drained = i64::try_from(i).unwrap() - 3;
            let level = if (13..15).contains(&(i.wrapping_sub(3))) { 250 } else { 40 };
            c.observe(&present(i, if i >= 5 { 2 } else { -1 }, drained, level));
        }
        assert_eq!((c.moving_start, c.latency), (Some(2), Some(3)));
        assert_eq!(c.pose_for(MARKER_AT), None);
        // present 30 shows up at 33 = moving frame 31
        assert_eq!(c.pose_for(30), Some(31));
        assert_eq!(Calibration::new(vec![MARKER_AT]).pose_for(30), Some(30));
        assert_eq!(c.marker_frame(MARKER_AT), Some(13));
    }

    #[test]
    fn audio_markers_fit_the_preroll_and_spread_phases() {
        let (markers, unmuted) = audio_markers(60, 63);
        assert_eq!(unmuted, 4);
        assert!(markers.len() >= 4 && markers.first() == Some(&MARKER_AT), "{markers:?}");
        assert!(markers.last().is_some_and(|&m| m + AUDIO_MARKER_MARGIN <= 63), "{markers:?}");
        // evenly spread phases leave at most about a quarter block (512 * 60 units)
        assert!(expected_window(&markers, 60) * 4 <= 512 * 60 * 5 / 4, "{markers:?}");
        assert_eq!(audio_markers(60, 12).0, vec![10]);
        assert_eq!(expected_window(&[10], 60), 512 * 60);
    }

    #[test]
    fn marker_pose_looks_up() {
        assert_eq!(MARKER_POSE.command(), "spec_goto 0.0 0.0 30000.0 -89.000 0.000");
    }
}
