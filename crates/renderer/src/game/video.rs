//! In-game graphics settings: a preset plus optional per-setting overrides, written to the game's
//! `cfg/video.txt` before launch.

use std::fmt::Write as _;

use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("graphics.{name} must be between 0 and {max}")]
pub struct VideoError {
    name: &'static str,
    max: u8,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    Low,
    Medium,
    #[default]
    High,
    Ultra,
}

/// Anti-aliasing / upscaling. Clips always render at native resolution.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Upscaling {
    /// No temporal upscaler; post-process anti-aliasing only (`antialiasing`).
    None,
    /// The game's default: DLSS (DLAA at native resolution) where available, otherwise FSR3 TAA.
    /// Not supported on software rasterizers.
    Auto,
}

/// Per-setting overrides on top of the preset; every field is optional.
#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GraphicsOverrides {
    /// 0..=3
    pub shadow_quality: Option<u8>,
    /// 0..=3
    pub ssao_quality: Option<u8>,
    /// 0..=2
    pub fog_quality: Option<u8>,
    /// 0..=1
    pub shader_quality: Option<u8>,
    /// 0 = none, 1 = FXAA, 2 = CMAA (used when `upscaling` is `none`)
    pub antialiasing: Option<u8>,
    pub upscaling: Option<Upscaling>,
    pub bloom: Option<bool>,
    pub depth_of_field: Option<bool>,
    pub area_lights: Option<bool>,
    pub particle_feathering: Option<bool>,
    pub motion_blur: Option<bool>,
}

/// Fully resolved settings; the running game is restarted when these change.
#[expect(clippy::struct_excessive_bools, reason = "mirrors the game's boolean settings")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoSettings {
    pub gpu_level: u8,
    pub shadow_quality: u8,
    pub ssao_quality: u8,
    pub fog_quality: u8,
    pub shader_quality: u8,
    pub antialiasing: u8,
    pub upscaling: Upscaling,
    pub bloom: bool,
    pub depth_of_field: bool,
    pub area_lights: bool,
    pub particle_feathering: bool,
    pub motion_blur: bool,
}

impl VideoSettings {
    pub fn resolve(quality: Quality, o: &GraphicsOverrides) -> Result<Self, VideoError> {
        let (gpu_level, shader, shadow, ssao, fog, fx) = match quality {
            Quality::Low => (0, 0, 0, 0, 0, false),
            Quality::Medium => (1, 0, 1, 1, 1, true),
            Quality::High => (2, 1, 2, 2, 1, true),
            Quality::Ultra => (3, 1, 3, 3, 2, true),
        };
        let check = |name: &'static str, v: Option<u8>, max: u8, default: u8| match v {
            Some(v) if v <= max => Ok(v),
            Some(_) => Err(VideoError { name, max }),
            None => Ok(default),
        };
        Ok(Self {
            gpu_level,
            shadow_quality: check("shadow_quality", o.shadow_quality, 3, shadow)?,
            ssao_quality: check("ssao_quality", o.ssao_quality, 3, ssao)?,
            fog_quality: check("fog_quality", o.fog_quality, 2, fog)?,
            shader_quality: check("shader_quality", o.shader_quality, 1, shader)?,
            antialiasing: check("antialiasing", o.antialiasing, 2, 1)?,
            // FSR3 crashes on software rasterizers, so the low preset avoids it
            upscaling: o.upscaling.unwrap_or(if quality == Quality::Low { Upscaling::None } else { Upscaling::Auto }),
            bloom: o.bloom.unwrap_or(fx),
            depth_of_field: o.depth_of_field.unwrap_or(fx),
            area_lights: o.area_lights.unwrap_or(fx),
            particle_feathering: o.particle_feathering.unwrap_or(fx),
            motion_blur: o.motion_blur.unwrap_or(false),
        })
    }

    /// `video.txt` contents. `gpu` must match the adapter the game runs on (DXGI-style 16-bit
    /// vendor/device id), otherwise the game discards the file and applies its defaults.
    pub fn video_txt(&self, width: u32, height: u32, gpu: (u32, u32)) -> String {
        // r_citadel_upscaling is an UPSCALER_* value: 0 = none, 4 = DLSS (falls back to FSR3)
        let upscaling = match self.upscaling {
            Upscaling::None => 0,
            Upscaling::Auto => 4,
        };
        let entries: [(&str, String); 26] = [
            ("Version", "20".into()),
            ("VendorID", gpu.0.to_string()),
            ("DeviceID", gpu.1.to_string()),
            ("setting.cpu_level", self.gpu_level.min(2).to_string()),
            ("setting.mem_level", "2".into()),
            ("setting.gpu_mem_level", "3".into()),
            ("setting.gpu_level", self.gpu_level.to_string()),
            ("setting.defaultres", width.to_string()),
            ("setting.defaultresheight", height.to_string()),
            ("setting.fullscreen", "0".into()),
            ("setting.coop_fullscreen", "0".into()),
            ("setting.nowindowborder", "1".into()),
            ("setting.mat_vsync", "0".into()),
            ("setting.fullscreen_min_on_focus_loss", "0".into()),
            ("setting.r_citadel_ssao_quality", self.ssao_quality.to_string()),
            ("setting.r_effects_bloom", self.bloom.to_string()),
            ("setting.r_post_bloom", self.bloom.to_string()),
            ("setting.r_citadel_antialiasing", self.antialiasing.to_string()),
            ("setting.r_citadel_upscaling", upscaling.to_string()),
            ("setting.r_depth_of_field", self.depth_of_field.to_string()),
            ("setting.r_arealights", self.area_lights.to_string()),
            ("setting.r_particle_depth_feathering", self.particle_feathering.to_string()),
            ("setting.shaderquality", self.shader_quality.to_string()),
            ("setting.r_citadel_fog_quality", self.fog_quality.to_string()),
            ("setting.r_citadel_motion_blur", u8::from(self.motion_blur).to_string()),
            ("setting.r_citadel_shadow_quality", self.shadow_quality.to_string()),
        ];
        let mut out = String::from("\"video.cfg\"\n{\n");
        for (k, v) in entries {
            let _ = writeln!(out, "\t\"{k}\"\t\t\"{v}\"");
        }
        out.push_str("\t\"setting.mat_viewportscale\"\t\t\"1.000000\"\n}\n");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_and_overrides() {
        let low = VideoSettings::resolve(Quality::Low, &GraphicsOverrides::default()).unwrap();
        assert_eq!((low.shadow_quality, low.upscaling, low.bloom), (0, Upscaling::None, false));
        let o = GraphicsOverrides { shadow_quality: Some(3), motion_blur: Some(true), ..Default::default() };
        let s = VideoSettings::resolve(Quality::Low, &o).unwrap();
        assert_eq!((s.shadow_quality, s.motion_blur), (3, true));
        let bad = GraphicsOverrides { fog_quality: Some(3), ..Default::default() };
        assert_eq!(VideoSettings::resolve(Quality::High, &bad), Err(VideoError { name: "fog_quality", max: 2 }));
        assert_eq!(serde_yaml_ng::from_str::<Quality>("ultra").unwrap(), Quality::Ultra);
    }

    #[test]
    fn video_txt_names_the_gpu() {
        let s = VideoSettings::resolve(Quality::High, &GraphicsOverrides::default()).unwrap();
        let txt = s.video_txt(1920, 1080, (0x10de, 0x2204));
        assert!(txt.contains("\"VendorID\"\t\t\"4318\""));
        assert!(txt.contains("\"setting.r_citadel_upscaling\"\t\t\"4\""));
        assert!(txt.trim_end().ends_with('}'));
    }
}
