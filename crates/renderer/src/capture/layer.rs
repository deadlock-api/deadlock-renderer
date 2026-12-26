//! Files shared with the `VK_LAYER_DLR_capture` Vulkan layer (see `capture-layer/`).

use std::path::Path;
use std::time::Duration;

use strum::IntoStaticStr;

use super::CaptureError;

/// `<width> <height> <vkformat>`, written on swapchain creation.
pub const SWAPCHAIN: &str = "swapchain";
/// `<vendor id> <device id> <name>`, written on device creation.
pub const DEVICE: &str = "device";
/// Capture request: `<fifo> <frames> <skip_frames> <lockstep>`.
pub const ARM: &str = "arm";
/// `ARM` after the layer picked it up.
pub const ARMED: &str = "armed";
/// Number of frames written, when a capture finished.
pub const DONE: &str = "done";
/// Raw frames from the layer to ffmpeg.
pub const FIFO: &str = "frames.fifo";
/// Per-present handshake in lockstep mode.
pub const LOCK_SOCKET: &str = "lock.sock";
/// The game's stderr (layer messages, Proton/Wine output).
pub const GAME_LOG: &str = "game.log";

pub const ARM_TIMEOUT: Duration = Duration::from_secs(20);

/// Raw pixel layouts of swapchain images, named as ffmpeg pixel formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq, IntoStaticStr)]
#[strum(serialize_all = "lowercase")]
pub enum PixelFormat {
    Bgra,
    Rgba,
    X2bgr10le,
    X2rgb10le,
}

impl PixelFormat {
    fn from_vk(format: i32) -> Option<Self> {
        match format {
            44 | 50 => Some(Self::Bgra), // VK_FORMAT_B8G8R8A8_{UNORM,SRGB}
            37 | 43 => Some(Self::Rgba), // VK_FORMAT_R8G8B8A8_{UNORM,SRGB}
            64 => Some(Self::X2bgr10le), // VK_FORMAT_A2B10G10R10_UNORM_PACK32
            58 => Some(Self::X2rgb10le), // VK_FORMAT_A2R10G10B10_UNORM_PACK32
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Swapchain {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
}

impl std::str::FromStr for Swapchain {
    type Err = CaptureError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || CaptureError::BadSwapchain(s.to_owned());
        let mut it = s.split_whitespace();
        let width = it.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
        let height = it.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
        let vk: i32 = it.next().and_then(|v| v.parse().ok()).ok_or_else(bad)?;
        let format = PixelFormat::from_vk(vk).ok_or(CaptureError::UnsupportedFormat(vk))?;
        Ok(Self { width, height, format })
    }
}

pub async fn read_swapchain(capture_dir: &Path) -> Result<Swapchain, CaptureError> {
    tokio::fs::read_to_string(capture_dir.join(SWAPCHAIN)).await.map_err(CaptureError::NoSwapchain)?.parse()
}

/// Asks the layer to capture `frames` frames into `fifo` (picked up on its next present).
pub async fn arm(capture_dir: &Path, fifo: &Path, frames: u64, skip_frames: u64, lockstep: bool) -> std::io::Result<()> {
    let request = format!("{} {frames} {skip_frames} {}\n", fifo.display(), u8::from(lockstep));
    crate::util::write_atomic(&capture_dir.join(ARM), request).await
}

/// Waits until the layer picked up the capture request.
pub async fn wait_armed(capture_dir: &Path) -> Result<(), CaptureError> {
    let armed = capture_dir.join(ARMED);
    crate::util::poll_until(ARM_TIMEOUT, Duration::from_millis(5), || tokio::fs::try_exists(&armed)).await?.then_some(()).ok_or(CaptureError::NotArmed)
}

/// Frames the layer wrote in the last capture.
pub async fn frames_written(capture_dir: &Path) -> u64 {
    tokio::fs::read_to_string(capture_dir.join(DONE)).await.ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}

/// One lockstep handshake from the layer: 40 bytes, little endian.
pub struct Present {
    /// Presents since arming.
    pub index: u64,
    /// Present index of the first frame showing the demo in motion.
    pub moving_start: Option<u64>,
    /// Latest read-back frame: present index and 4x4 luma thumbnail.
    pub drained: Option<(u64, [u8; 16])>,
}

impl Present {
    pub const SIZE: usize = 40;

    pub fn parse(msg: &[u8; Self::SIZE]) -> Self {
        let word = |at: usize| msg.get(at..at + 8).and_then(|b| <[u8; 8]>::try_from(b).ok()).map_or(0, i64::from_le_bytes);
        let thumb = msg.get(24..40).and_then(|b| <[u8; 16]>::try_from(b).ok()).unwrap_or_default();
        Self {
            index: u64::try_from(word(0)).unwrap_or(0),
            moving_start: u64::try_from(word(8)).ok(),
            drained: u64::try_from(word(16)).ok().map(|i| (i, thumb)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_swapchain_info() {
        let sc: Swapchain = "1920 1080 50\n".parse().unwrap();
        assert_eq!(sc, Swapchain { width: 1920, height: 1080, format: PixelFormat::Bgra });
        assert!(matches!("1920 1080 123".parse::<Swapchain>(), Err(CaptureError::UnsupportedFormat(123))));
        assert!(matches!("1920".parse::<Swapchain>(), Err(CaptureError::BadSwapchain(_))));
        let name: &str = PixelFormat::X2bgr10le.into();
        assert_eq!(name, "x2bgr10le");
    }
}
