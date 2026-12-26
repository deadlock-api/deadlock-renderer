//! Numbers that change over a shot.

use crate::math::smoothstep;

/// A number, or `{from, to, ease}` animated over the shot (`ease`: `linear` or `smooth`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, schemars::JsonSchema), serde(try_from = "repr::Animated"))]
pub struct Animated {
    pub from: f32,
    pub to: f32,
    pub ease: Ease,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, schemars::JsonSchema), serde(rename_all = "snake_case"))]
pub enum Ease {
    Linear,
    #[default]
    Smooth,
}

impl Animated {
    pub const fn fixed(v: f32) -> Self {
        Self { from: v, to: v, ease: Ease::Linear }
    }

    /// Eases smoothly from `from` to `to` over the shot.
    pub const fn smooth(from: f32, to: f32) -> Self {
        Self { from, to, ease: Ease::Smooth }
    }

    /// Changes from `from` to `to` at a constant rate over the shot.
    pub const fn linear(from: f32, to: f32) -> Self {
        Self { from, to, ease: Ease::Linear }
    }

    /// Value at `progress` (0 = shot start, 1 = shot end; clamped).
    pub fn at(&self, progress: f32) -> f32 {
        let t = progress.clamp(0.0, 1.0);
        let t = match self.ease {
            Ease::Linear => t,
            Ease::Smooth => smoothstep(t),
        };
        self.from + (self.to - self.from) * t
    }
}

impl From<f32> for Animated {
    fn from(v: f32) -> Self {
        Self::fixed(v)
    }
}

#[cfg(feature = "serde")]
mod repr {
    use super::Ease;

    #[derive(serde::Deserialize, schemars::JsonSchema)]
    #[serde(untagged)]
    #[schemars(rename = "AnimatedRepr")]
    pub enum Animated {
        Value(f32),
        Range {
            from: f32,
            to: f32,
            #[serde(default)]
            ease: Ease,
        },
    }

    impl TryFrom<Animated> for super::Animated {
        type Error = String;

        fn try_from(r: Animated) -> Result<Self, String> {
            let a = match r {
                Animated::Value(v) => Self::fixed(v),
                Animated::Range { from, to, ease } => Self { from, to, ease },
            };
            if a.from.is_finite() && a.to.is_finite() { Ok(a) } else { Err("animated value must be finite".into()) }
        }
    }
}
