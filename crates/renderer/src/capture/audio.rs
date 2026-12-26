//! Game audio: recorded from the sound server's null sink while a capture runs in real time, then
//! cut to the captured frames using an audio marker (see [`super::lockstep`]).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};

use super::CaptureError;
use crate::game::desktop::{AUDIO_RATE, PULSE_SINK};

pub const CHANNELS: u32 = 2;
/// Bytes per sample frame: interleaved little-endian `f32` samples.
const FRAME_BYTES: usize = 8;
/// Mutes the game until the marker; `snd_gain 0` produces exact digital silence.
pub const MUTE: &str = "snd_gain 0";
/// The audio marker: unmuting takes effect within one mix block.
pub const UNMUTE: &str = "snd_gain 1";
/// Audio still in flight after muting (mixer and server buffers) drains within this time.
pub const MUTE_SETTLE: Duration = Duration::from_millis(300);
/// Samples quieter than this count as silence.
const SILENCE: f32 = 1e-4;
/// Silence before the marker onset, so leftovers from before muting are not taken for it.
const MIN_SILENCE: Duration = Duration::from_millis(50);
/// How long to wait for the recording to contain the end of the clip.
const TAIL_TIMEOUT: Duration = Duration::from_secs(10);

/// Audio sample frames in the first `video_frames` frames (rounded; exact integer math, so
/// differences of running totals never drift).
pub fn sample_frames(video_frames: u64, fps: u32) -> u64 {
    let fps = u64::from(fps.max(1));
    (video_frames * u64::from(AUDIO_RATE) + fps / 2) / fps
}

/// Sample frames in `d` of audio.
pub fn duration_frames(d: Duration) -> u64 {
    u64::try_from(d.as_nanos() * u128::from(AUDIO_RATE) / 1_000_000_000).unwrap_or(u64::MAX)
}

fn bytes(frames: u64) -> usize {
    usize::try_from(frames).unwrap_or(usize::MAX).saturating_mul(FRAME_BYTES)
}

/// A running recording of the null sink's monitor into a raw file.
#[derive(Debug)]
pub struct Recorder {
    child: Child,
    path: PathBuf,
    started: tokio::time::Instant,
}

impl Recorder {
    pub fn start(pulse_server: &str, path: &Path) -> Result<Self, CaptureError> {
        let file = std::fs::File::create(path)?;
        let child = Command::new("parec")
            .arg(format!("--device={PULSE_SINK}.monitor"))
            .args(["--format=float32le", &format!("--rate={AUDIO_RATE}"), &format!("--channels={CHANNELS}"), "--latency-msec=10"])
            .env("PULSE_SERVER", pulse_server)
            .stdin(Stdio::null())
            .stdout(Stdio::from(file))
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(CaptureError::Spawn)?;
        Ok(Self { child, path: path.to_owned(), started: tokio::time::Instant::now() })
    }

    pub fn started(&self) -> tokio::time::Instant {
        self.started
    }

    /// Recorded sample frames so far.
    async fn frames(&self) -> u64 {
        tokio::fs::metadata(&self.path).await.map_or(0, |m| m.len() / FRAME_BYTES as u64)
    }

    /// The recording so far.
    pub async fn snapshot(&self) -> std::io::Result<Vec<u8>> {
        tokio::fs::read(&self.path).await
    }

    /// Waits until at least `frames` sample frames are recorded, stops the recording and returns
    /// it.
    pub async fn finish(mut self, frames: u64) -> Result<Vec<u8>, CaptureError> {
        let complete =
            crate::util::poll_until(TAIL_TIMEOUT, Duration::from_millis(20), || async { Ok::<_, std::io::Error>(self.frames().await >= frames) }).await?;
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        if !complete {
            return Err(CaptureError::AudioShort { recorded: self.frames().await, needed: frames });
        }
        let raw = tokio::fs::read(&self.path).await?;
        let _ = tokio::fs::remove_file(&self.path).await;
        Ok(raw)
    }
}

/// Decodes interleaved `f32` frames.
fn samples(raw: &[u8]) -> impl Iterator<Item = f32> + '_ {
    raw.chunks_exact(4).map(|b| <[u8; 4]>::try_from(b).map_or(0.0, f32::from_le_bytes))
}

/// The first sound after at least `MIN_SILENCE` of silence, as a sample frame index (from
/// `from` on).
pub fn find_onset(raw: &[u8], from: u64) -> Option<u64> {
    let min_silent = duration_frames(MIN_SILENCE);
    let mut silent = 0u64;
    let frames = raw.chunks_exact(FRAME_BYTES);
    for (i, frame) in frames.enumerate().skip(usize::try_from(from).unwrap_or(usize::MAX)) {
        if samples(frame).all(|s| s.abs() < SILENCE) {
            silent += 1;
        } else if silent >= min_silent {
            return Some(i as u64);
        } else {
            silent = 0;
        }
    }
    None
}

/// The game mixes in blocks of 512 sample frames at 44.1 kHz (11.6 ms; measured, independent of
/// the device rate). Every sound, and every unmute, starts on a block boundary.
pub const MIX_BLOCK_FRAMES: u64 = 512;
pub const MIX_RATE: u64 = 44_100;

/// The output start from the markers' estimates. Each estimate is the true start delayed to the
/// next mix block boundary, so the true start lies in `(estimate - block, estimate]` for every
/// marker; the result is the middle of the intersection. Placed this way, every sound starts
/// exactly where the game itself starts it: on the first block boundary at or after its frame.
/// A marker that unmuted the game during a quiet moment shows up blocks late; the largest group of
/// estimates within one block is used, and it has to be a majority. `None` otherwise.
pub fn grid_start(estimates: &[u64]) -> Option<u64> {
    // all in units of 1 / (AUDIO_RATE * MIX_RATE) seconds
    let block = u128::from(MIX_BLOCK_FRAMES) * u128::from(AUDIO_RATE);
    let scale = u128::from(MIX_RATE);
    let mut sorted: Vec<u128> = estimates.iter().map(|&e| u128::from(e) * scale).collect();
    sorted.sort_unstable();
    // the largest window [lo, lo + block] (a little tolerance for the resampler)
    let tolerance = block / 16;
    let (lo, count) = sorted
        .iter()
        .map(|&lo| (lo, sorted.iter().filter(|&&v| v >= lo && v - lo <= block + tolerance).count()))
        .max_by_key(|&(lo, count)| (count, std::cmp::Reverse(lo)))?;
    if count * 2 <= sorted.len() {
        return None;
    }
    let hi = sorted.iter().copied().filter(|&v| v >= lo && v - lo <= block + tolerance).max()?;
    // middle of (hi - block, lo], rounded to a sample frame
    let start = (hi + lo).checked_sub(block)?;
    u64::try_from((start + scale) / (2 * scale)).ok()
}

/// Appends `count` sample frames of `raw` starting at `start` to `out` (zero-padded if the
/// recording is shorter).
pub async fn append(out: &mut tokio::fs::File, raw: &[u8], start: u64, count: u64) -> std::io::Result<()> {
    let begin = bytes(start).min(raw.len());
    let end = bytes(start + count).min(raw.len());
    let slice = raw.get(begin..end).unwrap_or_default();
    out.write_all(slice).await?;
    let missing = bytes(count).saturating_sub(slice.len());
    if missing > 0 {
        out.write_all(&vec![0u8; missing]).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(samples: &[f32]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn sample_counts_do_not_drift() {
        assert_eq!(sample_frames(60, 60), 48_000);
        assert_eq!(sample_frames(1, 144), 333);
        let total: u64 = (0..144).map(|f| sample_frames(f + 1, 144) - sample_frames(f, 144)).sum();
        assert_eq!(total, 48_000);
        assert_eq!(duration_frames(Duration::from_millis(50)), 2400);
    }

    #[test]
    fn onset_after_silence() {
        // leftover sound, 50 ms of silence, then the marker
        let mut s = vec![0.5f32; 20];
        s.extend(std::iter::repeat_n(0.0, 2 * 2400));
        s.extend([0.0, 0.3, 0.2, 0.1]);
        assert_eq!(find_onset(&raw(&s), 0), Some(10 + 2400));
        assert_eq!(find_onset(&raw(&[0.5; 100]), 0), None);
    }

    #[test]
    fn grid_start_intersects_the_block_intervals() {
        // block = 557.3 frames at 48 kHz; true start 1000 with delays 0, 100, 300, 500
        assert_eq!(grid_start(&[1000, 1100, 1300, 1500]), Some(971));
        // a single marker: the middle of its block
        assert_eq!(grid_start(&[2000]), Some(1721));
        // one marker off by blocks is dropped
        assert_eq!(grid_start(&[1000, 1100, 1300, 9000]), grid_start(&[1000, 1100, 1300]));
        assert_eq!(grid_start(&[1000, 2000]), None);
        assert_eq!(grid_start(&[]), None);
    }

    #[tokio::test]
    async fn append_pads_short_recordings() {
        let dir = std::env::temp_dir().join(format!("dlr-audio-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.f32");
        let mut f = tokio::fs::File::create(&path).await.unwrap();
        append(&mut f, &raw(&[1.0, 2.0, 3.0, 4.0]), 1, 3).await.unwrap();
        f.flush().await.unwrap();
        drop(f);
        assert_eq!(std::fs::read(&path).unwrap(), raw(&[3.0, 4.0, 0.0, 0.0, 0.0, 0.0]));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
