//! ffmpeg encoders and invocations.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use strum::{Display, IntoStaticStr};
use tokio::process::{Child, Command};

use super::CaptureError;
use super::layer::Swapchain;
use crate::spec::Codec;

/// ffmpeg video encoders the renderer knows how to configure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Display, IntoStaticStr)]
pub enum Encoder {
    #[strum(serialize = "h264_nvenc")]
    H264Nvenc,
    #[strum(serialize = "hevc_nvenc")]
    HevcNvenc,
    #[strum(serialize = "av1_nvenc")]
    Av1Nvenc,
    #[strum(serialize = "libx264")]
    Libx264,
    #[strum(serialize = "libx265")]
    Libx265,
    #[strum(serialize = "libsvtav1")]
    LibSvtAv1,
}

impl Encoder {
    pub fn hardware(codec: Codec) -> Self {
        match codec {
            Codec::H264 => Self::H264Nvenc,
            Codec::Hevc => Self::HevcNvenc,
            Codec::Av1 => Self::Av1Nvenc,
        }
    }

    pub fn software(codec: Codec) -> Self {
        match codec {
            Codec::H264 => Self::Libx264,
            Codec::Hevc => Self::Libx265,
            Codec::Av1 => Self::LibSvtAv1,
        }
    }

    fn default_crf(self) -> u8 {
        match self {
            Self::H264Nvenc | Self::Libx264 => 20,
            Self::HevcNvenc | Self::Libx265 => 24,
            Self::Av1Nvenc | Self::LibSvtAv1 => 30,
        }
    }

    fn default_preset(self) -> &'static str {
        match self {
            Self::H264Nvenc | Self::HevcNvenc | Self::Av1Nvenc => "p5",
            Self::Libx264 => "veryfast",
            Self::Libx265 => "fast",
            Self::LibSvtAv1 => "8",
        }
    }

    /// Whether this ffmpeg build can encode with it on this machine.
    pub async fn available(self) -> bool {
        let name: &str = self.into();
        ffmpeg()
            .args(["-f", "lavfi", "-i", "color=black:s=256x256:d=0.1", "-c:v", name, "-f", "null", "-"])
            .stderr(Stdio::null())
            .status()
            .await
            .is_ok_and(|s| s.success())
    }
}

/// How to encode one capture.
#[derive(Debug)]
pub struct EncodeSpec<'a> {
    pub output: &'a Path,
    pub fps: u32,
    pub encoder: Encoder,
    pub crf: Option<u8>,
    pub preset: Option<&'a str>,
    pub ffmpeg_args: &'a [String],
    /// Move the index to the front (for files that are not concatenated afterwards).
    pub faststart: bool,
}

impl EncodeSpec<'_> {
    pub fn log(&self) -> PathBuf {
        self.output.with_extension("ffmpeg.log")
    }
}

/// `ffmpeg` with quiet logging, overwriting outputs and no stdin/stdout.
fn ffmpeg() -> Command {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostats", "-y"]).stdin(Stdio::null()).stdout(Stdio::null()).kill_on_drop(true);
    cmd
}

/// Starts ffmpeg encoding raw frames of `sc` from `fifo`; it logs to `spec.log()`.
pub fn spawn(spec: &EncodeSpec<'_>, sc: Swapchain, fifo: &Path) -> Result<Child, CaptureError> {
    let pix_fmt: &str = sc.format.into();
    let encoder: &str = spec.encoder.into();
    let crf = spec.crf.unwrap_or_else(|| spec.encoder.default_crf()).to_string();
    let preset = spec.preset.unwrap_or_else(|| spec.encoder.default_preset());
    let mut cmd = ffmpeg();
    cmd.args(["-f", "rawvideo", "-pix_fmt", pix_fmt, "-video_size", &format!("{}x{}", sc.width, sc.height)])
        .args(["-framerate", &spec.fps.to_string(), "-i"])
        .arg(fifo)
        .args(["-c:v", encoder, "-pix_fmt", "yuv420p", "-preset", preset]);
    match spec.encoder {
        Encoder::H264Nvenc | Encoder::Av1Nvenc => cmd.args(["-tune", "hq", "-rc", "vbr", "-cq", &crf, "-b:v", "0"]),
        Encoder::HevcNvenc => cmd.args(["-tune", "hq", "-rc", "vbr", "-cq", &crf, "-b:v", "0", "-tag:v", "hvc1"]),
        Encoder::Libx264 | Encoder::LibSvtAv1 => cmd.args(["-crf", &crf]),
        Encoder::Libx265 => cmd.args(["-crf", &crf, "-tag:v", "hvc1"]),
    };
    cmd.args(spec.ffmpeg_args);
    if spec.faststart {
        cmd.args(["-movflags", "+faststart"]);
    }
    cmd.arg(spec.output).stderr(Stdio::from(std::fs::File::create(spec.log())?));
    cmd.spawn().map_err(CaptureError::Spawn)
}

/// The last lines of an ffmpeg log, for error messages.
pub fn log_tail(log: &str) -> String {
    let mut lines: Vec<&str> = log.lines().rev().take(5).collect();
    lines.reverse();
    lines.join(" | ")
}

/// Joins segment files without re-encoding the video, and adds the audio track (raw `f32`
/// samples, see [`super::audio`]) if there is one.
pub async fn finish(parts: &[PathBuf], audio: Option<&Path>, output: &Path) -> Result<(), CaptureError> {
    let list = output.with_extension("parts.txt");
    let content = parts.iter().fold(String::new(), |mut out, p| {
        let _ = writeln!(out, "file '{}'", p.display().to_string().replace('\'', "'\\''"));
        out
    });
    tokio::fs::write(&list, content).await?;
    let mut cmd = ffmpeg();
    cmd.args(["-f", "concat", "-safe", "0", "-i"]).arg(&list);
    if let Some(audio) = audio {
        let (rate, channels) = (crate::game::desktop::AUDIO_RATE.to_string(), super::audio::CHANNELS.to_string());
        cmd.args(["-f", "f32le", "-ar", &rate, "-ac", &channels, "-i"]).arg(audio).args(["-map", "0:v", "-map", "1:a", "-c:a", "aac", "-b:a", "192k"]);
    }
    let out = cmd.args(["-c:v", "copy", "-movflags", "+faststart"]).arg(output).stderr(Stdio::piped()).output().await.map_err(CaptureError::Spawn)?;
    let _ = tokio::fs::remove_file(&list).await;
    if !out.status.success() {
        return Err(CaptureError::Ffmpeg { status: out.status, log: log_tail(&String::from_utf8_lossy(&out.stderr)) });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoder_names() {
        let name: &str = Encoder::software(Codec::Av1).into();
        assert_eq!(name, "libsvtav1");
        assert_eq!(Encoder::hardware(Codec::Hevc).to_string(), "hevc_nvenc");
    }

    #[test]
    fn log_tail_keeps_the_last_lines_in_order() {
        assert_eq!(log_tail("a\nb\nc\nd\ne\nf\ng"), "c | d | e | f | g");
    }
}
