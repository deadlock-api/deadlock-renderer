//! The YAML job format.
//!
//! A YAML document is either a single video, or `{defaults: …, videos: [...]}` where every video
//! is deep-merged over `defaults`. A file may contain several documents (`---`). Most values
//! accept a short and a long form (e.g. `camera: killer` or `camera: {type: sky, target: killer}`).

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use serde_yaml_ng::Value;

use crate::camera::{Animated, CameraRig, Pose};
use crate::game::hud::HudSpec;
use crate::game::video::{GraphicsOverrides, Quality};

#[derive(Debug, thiserror::Error)]
pub enum SpecError {
    #[error("invalid YAML")]
    Yaml(#[from] serde_yaml_ng::Error),
    #[error("{0}")]
    Invalid(String),
}

/// One video to render.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VideoSpec {
    /// Used for log messages and the default output file name.
    pub name: Option<String>,
    pub demo: DemoSource,
    /// Output file (default `<output dir>/<name>.mp4`) or encoder settings.
    #[serde(default)]
    pub output: Output,
    #[serde(default)]
    pub resolution: Resolution,
    /// In-game graphics: a preset name or `{preset, <setting>: value, …}`.
    #[serde(default)]
    pub graphics: Graphics,
    /// Game HUD: `false` (default, clean frames), `true`, or `{hide: [minimap, …], only, css}`.
    #[serde(default)]
    pub hud: HudSpec,
    /// Record the game's sound (default `true`). Videos with audio render in real time;
    /// `false` renders silent videos about 2-3x faster.
    #[serde(default = "defaults::audio")]
    pub audio: bool,
    /// Rendered before each shot and dropped, so cameras and effects settle.
    #[serde(default = "defaults::preroll")]
    pub preroll: Seconds,
    pub clip: Clip,
    /// Camera for the whole clip, or the default for shots without a camera.
    #[serde(default)]
    pub camera: CameraSpec,
    /// Split the clip into consecutive shots with their own cameras.
    #[serde(default)]
    pub shots: Vec<Shot>,
    /// Extra console commands run before every shot (advanced).
    #[serde(default)]
    pub console: Vec<String>,
}

impl VideoSpec {
    /// A video with the default settings (1080p, high graphics, no HUD, with sound).
    pub fn new(demo: DemoSource, clip: Clip) -> Self {
        Self {
            name: None,
            demo,
            output: Output::default(),
            resolution: Resolution::default(),
            graphics: Graphics::default(),
            hud: HudSpec::default(),
            audio: defaults::audio(),
            preroll: defaults::preroll(),
            clip,
            camera: CameraSpec::default(),
            shots: Vec::new(),
            console: Vec::new(),
        }
    }
}

mod defaults {
    use super::{Animated, Seconds};

    pub const fn audio() -> bool {
        true
    }
    pub const fn preroll() -> Seconds {
        Seconds(1.0)
    }
    pub const fn before() -> Seconds {
        Seconds(5.0)
    }
    pub const fn after() -> Seconds {
        Seconds(2.0)
    }
    pub const fn sky_height() -> Animated {
        Animated::fixed(1500.0)
    }
    pub const fn sky_pitch() -> Animated {
        Animated::fixed(75.0)
    }
    pub const fn chase_distance() -> Animated {
        Animated::fixed(350.0)
    }
    pub const fn chase_height() -> Animated {
        Animated::fixed(220.0)
    }
    pub const fn orbit_radius() -> Animated {
        Animated::fixed(450.0)
    }
    pub const fn orbit_height() -> Animated {
        Animated::fixed(200.0)
    }
    pub const fn orbit_speed() -> f32 {
        30.0
    }
    pub const fn smoothing() -> Seconds {
        Seconds(0.3)
    }
    pub const fn pov_forward() -> Animated {
        Animated::fixed(45.0)
    }
    pub const fn eye_height() -> Animated {
        Animated::fixed(70.0)
    }
}

// ------------------------------------------------------------------------------------------------
// demo / output / format

/// `http(s)://…` or a path inside the container, or the replay CDN coordinates.
#[derive(Clone, Debug, JsonSchema, PartialEq, Eq)]
#[serde(untagged)]
pub enum DemoSource {
    Location(String),
    Url { url: String },
    Path { path: String },
    Replay { match_id: u64, cluster: u32, salt: u64 },
}

impl DemoSource {
    /// URL or path understood by the demo store.
    pub fn location(&self) -> String {
        match self {
            Self::Location(s) | Self::Url { url: s } | Self::Path { path: s } => s.clone(),
            Self::Replay { match_id, cluster, salt } => format!("http://replay{cluster}.valve.net/{}/{match_id}_{salt}.dem.bz2", crate::DEADLOCK_APP_ID),
        }
    }
}

#[derive(Clone, Debug, Default, JsonSchema)]
#[serde(untagged)]
pub enum Output {
    #[default]
    Default,
    Path(PathBuf),
    Detailed(OutputSettings),
}

#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OutputSettings {
    pub path: Option<PathBuf>,
    #[serde(default)]
    pub codec: Codec,
    /// `auto` uses NVENC when available.
    #[serde(default)]
    pub encoder: EncoderChoice,
    /// Constant quality (0-51, lower is better).
    pub crf: Option<u8>,
    /// Encoder preset (e.g. `p5` for NVENC, `veryfast` for x264).
    pub preset: Option<String>,
    /// Extra ffmpeg output arguments, appended before the file name.
    #[serde(default)]
    pub ffmpeg_args: Vec<String>,
}

impl Output {
    pub fn settings(&self) -> OutputSettings {
        match self {
            Self::Default => OutputSettings::default(),
            Self::Path(p) => OutputSettings { path: Some(p.clone()), ..OutputSettings::default() },
            Self::Detailed(s) => s.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Eq, strum::Display)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum Codec {
    #[default]
    H264,
    Hevc,
    Av1,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EncoderChoice {
    #[default]
    Auto,
    Hardware,
    Software,
}

/// `1920x1080`, `1080p`, `720p`, … or `{width, height}`.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(try_from = "ResolutionRepr")]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}

impl Default for Resolution {
    fn default() -> Self {
        Self { width: 1920, height: 1080 }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
enum ResolutionRepr {
    Text(String),
    Size { width: u32, height: u32 },
}

impl TryFrom<ResolutionRepr> for Resolution {
    type Error = String;

    fn try_from(r: ResolutionRepr) -> Result<Self, String> {
        match r {
            ResolutionRepr::Size { width, height } => Ok(Self { width, height }),
            ResolutionRepr::Text(s) => {
                let lower = s.trim().to_ascii_lowercase();
                let named = match lower.as_str() {
                    "480p" => Some((854, 480)),
                    "720p" => Some((1280, 720)),
                    "1080p" => Some((1920, 1080)),
                    "1440p" => Some((2560, 1440)),
                    "2160p" | "4k" => Some((3840, 2160)),
                    _ => None,
                };
                let (width, height) = match named {
                    Some(wh) => wh,
                    None => lower
                        .split_once('x')
                        .and_then(|(w, h)| Some((w.trim().parse().ok()?, h.trim().parse().ok()?)))
                        .ok_or_else(|| format!("invalid resolution {s:?} (use e.g. 1920x1080 or 1080p)"))?,
                };
                Ok(Self { width, height })
            }
        }
    }
}

/// A preset name, or `{preset, shadow_quality, motion_blur, …}`.
#[derive(Clone, Copy, Debug, Default, JsonSchema, PartialEq, Eq)]
#[serde(untagged)]
pub enum Graphics {
    #[default]
    #[serde(skip)]
    Default,
    Preset(Quality),
    Custom {
        #[serde(default)]
        preset: Quality,
        #[serde(flatten)]
        overrides: GraphicsOverrides,
    },
}

impl Graphics {
    pub fn resolve(self) -> (Quality, GraphicsOverrides) {
        match self {
            Self::Default => (Quality::default(), GraphicsOverrides::default()),
            Self::Preset(q) => (q, GraphicsOverrides::default()),
            Self::Custom { preset, overrides } => (preset, overrides),
        }
    }
}

// ------------------------------------------------------------------------------------------------
// time values

/// A duration: seconds as a number, or a string like `2.5s`, `500ms`, `1m30s`.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, PartialOrd)]
#[serde(try_from = "NumberOrText")]
pub struct Seconds(pub f64);

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
enum NumberOrText {
    Number(f64),
    Text(String),
}

impl TryFrom<NumberOrText> for Seconds {
    type Error = String;

    fn try_from(v: NumberOrText) -> Result<Self, String> {
        let secs = match v {
            NumberOrText::Number(n) => n,
            NumberOrText::Text(s) => parse_duration(&s).ok_or_else(|| format!("invalid duration {s:?} (use e.g. 2.5, \"2.5s\", \"500ms\")"))?,
        };
        if secs.is_finite() && secs >= 0.0 { Ok(Self(secs)) } else { Err(format!("invalid duration {secs}")) }
    }
}

fn parse_duration(s: &str) -> Option<f64> {
    let s = s.trim();
    if let Ok(v) = s.parse() {
        return Some(v);
    }
    let mut total = 0.0;
    let mut rest = s;
    while !rest.is_empty() {
        let num_len = rest.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
        let (num, tail) = rest.split_at(num_len);
        let value: f64 = num.parse().ok()?;
        let unit_len = tail.find(|c: char| c.is_ascii_digit() || c == '.').unwrap_or(tail.len());
        let (unit, next) = tail.split_at(unit_len);
        total += value
            * match unit.trim() {
                "ms" => 0.001,
                "s" => 1.0,
                "m" | "min" => 60.0,
                "h" => 3600.0,
                _ => return None,
            };
        rest = next;
    }
    Some(total)
}

/// A point in the demo: match-clock seconds (number), `"mm:ss[.f]"` / `"h:mm:ss"` on the
/// in-game clock, or a demo tick (`"6837t"`).
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq)]
#[serde(try_from = "NumberOrText")]
pub enum TimeSpec {
    Clock(f64),
    Tick(u32),
}

impl TryFrom<NumberOrText> for TimeSpec {
    type Error = String;

    fn try_from(v: NumberOrText) -> Result<Self, String> {
        let text = match v {
            NumberOrText::Number(n) if n.is_finite() => return Ok(Self::Clock(n)),
            NumberOrText::Number(n) => return Err(format!("invalid time {n}")),
            NumberOrText::Text(s) => s,
        };
        let t = text.trim();
        if let Some(tick) = t.strip_suffix('t').or_else(|| t.strip_prefix("tick:")) {
            return tick.trim().parse().map(Self::Tick).map_err(|_| format!("invalid tick {text:?}"));
        }
        let mut secs = 0.0;
        for part in t.split(':') {
            let v: f64 = part.trim().parse().map_err(|_| format!("invalid time {text:?} (use e.g. 845.2, \"14:05.2\" or \"6837t\")"))?;
            secs = secs * 60.0 + v;
        }
        Ok(Self::Clock(secs))
    }
}

impl fmt::Display for TimeSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Clock(s) => write!(f, "{s:.2}s"),
            Self::Tick(t) => write!(f, "tick {t}"),
        }
    }
}

// ------------------------------------------------------------------------------------------------
// clip

/// Which part of the demo to render. Exactly one of `kill`, `at`, or `start`+`end`.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Clip {
    /// Index into the demo's kill list (see `--info`).
    pub kill: Option<usize>,
    /// A moment, e.g. a kill timestamp.
    pub at: Option<TimeSpec>,
    pub start: Option<TimeSpec>,
    pub end: Option<TimeSpec>,
    /// Context before `kill`/`at`.
    #[serde(default = "defaults::before")]
    pub before: Seconds,
    /// Context after `kill`/`at`.
    #[serde(default = "defaults::after")]
    pub after: Seconds,
}

impl Clip {
    /// Around the kill with this index in the demo's kill list (seconds before and after it).
    pub fn kill(index: usize, before: f64, after: f64) -> Self {
        Self { kill: Some(index), at: None, start: None, end: None, before: Seconds(before), after: Seconds(after) }
    }

    /// Around a moment (seconds before and after it).
    pub fn around(at: TimeSpec, before: f64, after: f64) -> Self {
        Self { kill: None, at: Some(at), start: None, end: None, before: Seconds(before), after: Seconds(after) }
    }

    pub fn range(start: TimeSpec, end: TimeSpec) -> Self {
        Self { kill: None, at: None, start: Some(start), end: Some(end), before: defaults::before(), after: defaults::after() }
    }
}

/// One part of the clip with its own camera.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Shot {
    /// Length of the shot; the last shot may omit it and runs to the end of the clip.
    pub duration: Option<Seconds>,
    /// Alternatively: the shot ends at this point in the demo.
    pub until: Option<TimeSpec>,
    pub camera: Option<CameraSpec>,
    /// Glide from the previous shot's camera into this one over this time instead of cutting
    /// (both cameras must be computed ones, not `auto`/player views).
    pub transition: Option<Seconds>,
    /// HUD for this shot (same forms as the video's `hud`). Hiding different components than the
    /// neighbouring shots restarts the game in between.
    pub hud: Option<HudSpec>,
    #[serde(default)]
    pub console: Vec<String>,
}

impl Shot {
    /// A shot that runs to the end of the clip.
    pub fn new(camera: Camera) -> Self {
        Self { camera: Some(CameraSpec::Full(camera)), ..Self::default() }
    }

    /// Ends the shot after `seconds`.
    #[must_use]
    pub fn lasting(self, seconds: f64) -> Self {
        Self { duration: Some(Seconds(seconds)), ..self }
    }

    /// Glides from the previous shot's camera over `seconds` instead of cutting.
    #[must_use]
    pub fn gliding(self, seconds: f64) -> Self {
        Self { transition: Some(Seconds(seconds)), ..self }
    }
}

// ------------------------------------------------------------------------------------------------
// camera

/// A player, by any of these keys, or `killer` / `victim` for kill clips.
#[derive(Clone, Debug, JsonSchema, PartialEq, Eq)]
#[serde(untagged)]
pub enum Target {
    Role(Role),
    Name(String),
    Account { account_id: u32 },
    Steam { steam_id: u64 },
    Hero { hero_id: u32 },
    Slot { slot: i32 },
    PlayerName { name: String },
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq, strum::Display)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum Role {
    Killer,
    Victim,
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Role(r) => write!(f, "{r}"),
            Self::Name(n) | Self::PlayerName { name: n } => write!(f, "player {n:?}"),
            Self::Account { account_id } => write!(f, "account {account_id}"),
            Self::Steam { steam_id } => write!(f, "steam id {steam_id}"),
            Self::Hero { hero_id } => write!(f, "hero {hero_id}"),
            Self::Slot { slot } => write!(f, "slot {slot}"),
        }
    }
}

/// A world position: `[x, y, z]`, a player (`killer`, a name, `{account_id}`, …), or
/// `{player, offset: [x, y, z]}`.
#[derive(Clone, Debug, JsonSchema, PartialEq)]
#[serde(untagged)]
pub enum Point {
    World([f32; 3]),
    Player {
        player: Target,
        #[serde(default)]
        offset: [f32; 3],
    },
}

/// Camera: `auto`, `killer`, `victim`, a player name, or a full camera definition.
#[derive(Clone, Debug, Default, JsonSchema, PartialEq)]
#[serde(untagged)]
pub enum CameraSpec {
    #[default]
    #[serde(skip)]
    Default,
    Short(String),
    Full(Camera),
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Camera {
    /// The game's auto-director.
    Auto,
    /// The player's own over-the-shoulder view. `distance` (game units behind the pivot; the
    /// game's default is about 135) and `fov` (degrees, 50–150; default 90) pull the camera back
    /// or widen it, e.g. for portrait renders. Without them the hero's own camera data is used.
    Player {
        target: Target,
        #[serde(default)]
        distance: Option<f32>,
        #[serde(default)]
        fov: Option<f32>,
    },
    /// Above the target, following it.
    Sky {
        target: Target,
        #[serde(default = "defaults::sky_height")]
        height: Animated,
        /// Degrees below the horizon (90 = straight down).
        #[serde(default = "defaults::sky_pitch")]
        pitch: Animated,
        /// Fixed compass direction to look towards (degrees); default: the target's direction of travel.
        yaw: Option<Animated>,
        #[serde(default = "defaults::smoothing")]
        smoothing: Seconds,
    },
    /// Behind the target, along its direction of travel.
    Chase {
        target: Target,
        #[serde(default = "defaults::chase_distance")]
        distance: Animated,
        #[serde(default = "defaults::chase_height")]
        height: Animated,
        #[serde(default = "defaults::smoothing")]
        smoothing: Seconds,
    },
    /// Circling the target.
    Orbit {
        target: Target,
        #[serde(default = "defaults::orbit_radius")]
        radius: Animated,
        #[serde(default = "defaults::orbit_height")]
        height: Animated,
        /// Degrees per second (negative = clockwise).
        #[serde(default = "defaults::orbit_speed")]
        speed: f32,
        /// Starting angle in degrees.
        #[serde(default)]
        angle: Animated,
        #[serde(default = "defaults::smoothing")]
        smoothing: Seconds,
    },
    /// A camera at a position (fixed, or attached to another player), looking at a target or in a
    /// fixed direction.
    Fixed {
        position: Point,
        look_at: Option<Point>,
        /// `[pitch, yaw]` when not looking at something.
        angles: Option<[f32; 2]>,
        #[serde(default = "defaults::smoothing")]
        smoothing: Seconds,
    },
    /// From another player's eyes, looking at the target.
    Pov {
        from: Target,
        look_at: Target,
        #[serde(default = "defaults::eye_height")]
        eye_height: Animated,
        /// Moves the eye towards the target so the viewer's own model does not block the view.
        #[serde(default = "defaults::pov_forward")]
        forward: Animated,
        #[serde(default = "defaults::smoothing")]
        smoothing: Seconds,
    },
    /// Keyframed camera path; times are relative to the shot start.
    Path {
        keyframes: Vec<Keyframe>,
        #[serde(default)]
        smooth: bool,
    },
    /// One given `[x, y, z, pitch, yaw]` per frame (60 per second) from the shot start, e.g.
    /// computed by another program. The first and last are held before and after them.
    Poses {
        #[serde(deserialize_with = "deserialize_poses")]
        #[schemars(with = "Vec<[f32; 5]>")]
        poses: Vec<Pose>,
    },
    /// Your own rig (only from code).
    #[serde(skip)]
    Custom { rig: CustomRig, smoothing: Seconds },
}

fn deserialize_poses<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Pose>, D::Error> {
    let rows = Vec::<[f32; 5]>::deserialize(d)?;
    if rows.iter().flatten().any(|v| !v.is_finite()) {
        return Err(D::Error::custom("poses must be finite numbers"));
    }
    Ok(rows.into_iter().map(|[x, y, z, pitch, yaw]| Pose { position: [x, y, z], pitch, yaw }).collect())
}

/// A shared [`CameraRig`]; equal only to its own clones.
#[derive(Clone)]
pub struct CustomRig(pub Arc<dyn CameraRig + Send + Sync>);

impl fmt::Debug for CustomRig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CustomRig(..)")
    }
}

impl PartialEq for CustomRig {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Cameras with their default parameters.
impl Camera {
    pub fn player(target: Target) -> Self {
        Self::Player { target, distance: None, fov: None }
    }

    pub fn sky(target: Target) -> Self {
        Self::Sky { target, height: defaults::sky_height(), pitch: defaults::sky_pitch(), yaw: None, smoothing: defaults::smoothing() }
    }

    pub fn chase(target: Target) -> Self {
        Self::Chase { target, distance: defaults::chase_distance(), height: defaults::chase_height(), smoothing: defaults::smoothing() }
    }

    pub fn orbit(target: Target) -> Self {
        Self::Orbit {
            target,
            radius: defaults::orbit_radius(),
            height: defaults::orbit_height(),
            speed: defaults::orbit_speed(),
            angle: Animated::fixed(0.0),
            smoothing: defaults::smoothing(),
        }
    }

    pub fn pov(from: Target, look_at: Target) -> Self {
        Self::Pov { from, look_at, eye_height: defaults::eye_height(), forward: defaults::pov_forward(), smoothing: defaults::smoothing() }
    }

    /// Your own [`CameraRig`], or a closure `Fn(&Scene, &Frame) -> Result<(Vec3, View), CameraError>`.
    pub fn custom(rig: impl CameraRig + Send + Sync + 'static) -> Self {
        Self::Custom { rig: CustomRig(Arc::new(rig)), smoothing: defaults::smoothing() }
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Keyframe {
    pub time: Seconds,
    pub position: Point,
    pub look_at: Option<Point>,
    pub angles: Option<[f32; 2]>,
}

impl CameraSpec {
    /// Expands shorthands: `auto`, `killer`, `victim`, `sky:killer`, or a player name.
    pub fn resolve(&self) -> Camera {
        match self {
            Self::Default => Camera::Auto,
            Self::Full(c) => c.clone(),
            Self::Short(s) => {
                let (kind, target) = s.split_once(':').map_or(("player", s.as_str()), |(k, t)| (k.trim(), t.trim()));
                let target = match target {
                    "killer" => Target::Role(Role::Killer),
                    "victim" => Target::Role(Role::Victim),
                    name => Target::Name(name.to_owned()),
                };
                match (s.trim(), kind) {
                    ("auto", _) => Camera::Auto,
                    (_, "sky") => Camera::sky(target),
                    (_, "chase") => Camera::chase(target),
                    (_, "orbit") => Camera::orbit(target),
                    _ => Camera::player(target),
                }
            }
        }
    }
}

// ------------------------------------------------------------------------------------------------
// flexible values: dispatch on the YAML shape for precise error messages

pub(crate) fn from_value<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, String> {
    serde_yaml_ng::from_value(v).map_err(|e| e.to_string())
}

fn deserialize_shape<'de, D: Deserializer<'de>, T>(d: D, f: impl FnOnce(Value) -> Result<T, String>) -> Result<T, D::Error> {
    f(Value::deserialize(d)?).map_err(D::Error::custom)
}

fn shape(v: &Value) -> &'static str {
    match v {
        Value::Null => "nothing",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Sequence(_) => "a list",
        Value::Mapping(_) => "a mapping",
        Value::Tagged(_) => "a tagged value",
    }
}

impl<'de> Deserialize<'de> for DemoSource {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Map {
            url: Option<String>,
            path: Option<String>,
            match_id: Option<u64>,
            cluster: Option<u32>,
            salt: Option<u64>,
        }
        deserialize_shape(d, |v| match v {
            Value::String(s) => Ok(Self::Location(s)),
            v @ Value::Mapping(_) => match from_value::<Map>(v)? {
                Map { url: Some(url), path: None, match_id: None, .. } => Ok(Self::Url { url }),
                Map { path: Some(path), url: None, match_id: None, .. } => Ok(Self::Path { path }),
                Map { match_id: Some(match_id), cluster: Some(cluster), salt: Some(salt), url: None, path: None } => {
                    Ok(Self::Replay { match_id, cluster, salt })
                }
                _ => Err("demo: use a URL/path string, `{url}`, `{path}` or `{match_id, cluster, salt}`".into()),
            },
            other => Err(format!("demo: expected a string or a mapping, found {}", shape(&other))),
        })
    }
}

impl<'de> Deserialize<'de> for Output {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        deserialize_shape(d, |v| match v {
            Value::Null => Ok(Self::Default),
            Value::String(s) => Ok(Self::Path(PathBuf::from(s))),
            v @ Value::Mapping(_) => from_value(v).map(Self::Detailed).map_err(|e| format!("output: {e}")),
            other => Err(format!("output: expected a path or a mapping, found {}", shape(&other))),
        })
    }
}

impl<'de> Deserialize<'de> for Graphics {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        deserialize_shape(d, |v| match v {
            Value::Null => Ok(Self::Default),
            v @ Value::String(_) => from_value(v).map(Self::Preset).map_err(|e| format!("graphics: {e}")),
            Value::Mapping(mut map) => {
                // not `#[serde(flatten)]`: it would silently accept unknown settings
                let preset = map.remove("preset").map(from_value).transpose().map_err(|e| format!("graphics.preset: {e}"))?.unwrap_or_default();
                let overrides = from_value(Value::Mapping(map)).map_err(|e| format!("graphics: {e}"))?;
                Ok(Self::Custom { preset, overrides })
            }
            other => Err(format!("graphics: expected a preset name or a mapping, found {}", shape(&other))),
        })
    }
}

impl<'de> Deserialize<'de> for Target {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Map {
            account_id: Option<u32>,
            steam_id: Option<u64>,
            hero_id: Option<u32>,
            slot: Option<i32>,
            name: Option<String>,
        }
        deserialize_shape(d, |v| match v {
            Value::String(s) => Ok(match s.as_str() {
                "killer" => Self::Role(Role::Killer),
                "victim" => Self::Role(Role::Victim),
                _ => Self::Name(s),
            }),
            v @ Value::Mapping(_) => match from_value::<Map>(v).map_err(|e| format!("player: {e}"))? {
                Map { account_id: Some(account_id), steam_id: None, hero_id: None, slot: None, name: None } => Ok(Self::Account { account_id }),
                Map { steam_id: Some(steam_id), account_id: None, hero_id: None, slot: None, name: None } => Ok(Self::Steam { steam_id }),
                Map { hero_id: Some(hero_id), account_id: None, steam_id: None, slot: None, name: None } => Ok(Self::Hero { hero_id }),
                Map { slot: Some(slot), account_id: None, steam_id: None, hero_id: None, name: None } => Ok(Self::Slot { slot }),
                Map { name: Some(name), account_id: None, steam_id: None, hero_id: None, slot: None } => Ok(Self::PlayerName { name }),
                _ => Err("player: give exactly one of account_id, steam_id, hero_id, slot, name".into()),
            },
            other => Err(format!("player: expected killer/victim/a name or a mapping, found {}", shape(&other))),
        })
    }
}

impl<'de> Deserialize<'de> for Point {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Map {
            player: Target,
            #[serde(default)]
            offset: [f32; 3],
        }
        deserialize_shape(d, |v| match v {
            v @ Value::Sequence(_) => from_value(v).map(Self::World).map_err(|e| format!("position: expected [x, y, z]: {e}")),
            v @ Value::String(_) => Ok(Self::Player { player: from_value(v)?, offset: [0.0; 3] }),
            v @ Value::Mapping(_) => {
                let Map { player, offset } = from_value(v).map_err(|e| format!("position: {e}"))?;
                Ok(Self::Player { player, offset })
            }
            other => Err(format!("position: expected [x, y, z], a player or {{player, offset}}, found {}", shape(&other))),
        })
    }
}

impl<'de> Deserialize<'de> for CameraSpec {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        deserialize_shape(d, |v| match v {
            Value::Null => Ok(Self::Default),
            Value::String(s) => Ok(Self::Short(s)),
            v @ Value::Mapping(_) => from_value(v).map(Self::Full).map_err(|e| format!("camera: {e}")),
            other => Err(format!("camera: expected a name (auto, killer, sky:victim, …) or a mapping, found {}", shape(&other))),
        })
    }
}

// ------------------------------------------------------------------------------------------------
// loading

/// Schema of one YAML document (for `--schema`).
#[derive(JsonSchema)]
#[serde(untagged)]
#[expect(dead_code, reason = "only used to generate the JSON schema")]
enum Document {
    Batch {
        /// Merged into every video (any video key).
        defaults: Option<serde_json::Value>,
        videos: Vec<VideoSpec>,
    },
    Single(Box<VideoSpec>),
}

/// The JSON schema of a YAML document (`--schema`).
///
/// In a batch, `defaults` and each entry of `videos` are partial videos: keys missing in an entry
/// come from `defaults`, so neither has required keys (the merged video is checked by [`parse`]).
pub fn json_schema() -> serde_json::Value {
    let mut schema = serde_json::to_value(schemars::schema_for!(Document)).unwrap_or_default();
    let partial = schema.pointer("/$defs/VideoSpec").cloned().map(|mut video| {
        if let Some(fields) = video.as_object_mut() {
            fields.remove("required");
            fields.insert("description".into(), "Video keys; in `videos`, keys missing here come from `defaults`.".into());
        }
        video
    });
    if let (Some(partial), Some(defs)) = (partial, schema.pointer_mut("/$defs").and_then(serde_json::Value::as_object_mut)) {
        defs.insert("VideoFields".into(), partial);
    }
    if let Some(batch) = schema.pointer_mut("/anyOf/0").and_then(serde_json::Value::as_object_mut) {
        batch.insert("additionalProperties".into(), false.into());
        batch.insert(
            "properties".into(),
            serde_json::json!({
                "defaults": {"$ref": "#/$defs/VideoFields", "description": "Merged into every video."},
                "videos": {"type": "array", "items": {"$ref": "#/$defs/VideoFields"}},
            }),
        );
    }
    schema
}

/// Parses all documents of a YAML text into videos.
pub fn parse(text: &str) -> Result<Vec<VideoSpec>, SpecError> {
    let mut videos = Vec::new();
    for doc in serde_yaml_ng::Deserializer::from_str(text) {
        let value = Value::deserialize(doc)?;
        if value.is_null() {
            continue;
        }
        let Value::Mapping(mut map) = value else {
            return Err(SpecError::Invalid("a document must be a mapping (one video, or `videos:` with optional `defaults:`)".into()));
        };
        match map.remove("videos") {
            Some(Value::Sequence(list)) => {
                let defaults = map.remove("defaults").unwrap_or(Value::Null);
                if let Some(key) = map.keys().next() {
                    return Err(SpecError::Invalid(format!("unexpected key {key:?} next to `videos` (put shared values in `defaults`)")));
                }
                for (i, video) in list.into_iter().enumerate() {
                    let merged = merge(defaults.clone(), video);
                    let spec = serde_yaml_ng::from_value(merged).map_err(|e| SpecError::Invalid(format!("videos[{i}]: {e}")))?;
                    videos.push(spec);
                }
            }
            Some(_) => return Err(SpecError::Invalid("`videos` must be a list".into())),
            None => videos.push(serde_yaml_ng::from_value(Value::Mapping(map))?),
        }
    }
    Ok(videos)
}

/// Deep merge: mappings are merged key by key, everything else is replaced by `over`.
fn merge(base: Value, over: Value) -> Value {
    match (base, over) {
        (Value::Mapping(mut base), Value::Mapping(over)) => {
            for (k, v) in over {
                let merged = match base.remove(&k) {
                    Some(b) => merge(b, v),
                    None => v,
                };
                base.insert(k, merged);
            }
            Value::Mapping(base)
        }
        (base, Value::Null) => base,
        (_, over) => over,
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp, reason = "exact, hand-computed values")]
mod tests {
    use super::*;

    #[test]
    fn durations_and_times() {
        assert_eq!(parse_duration("2.5s"), Some(2.5));
        assert_eq!(parse_duration("1m30s"), Some(90.0));
        assert_eq!(parse_duration("500ms"), Some(0.5));
        assert_eq!(parse_duration("3"), Some(3.0));
        assert_eq!(parse_duration("3 parsecs"), None);
        let t = |s: &str| TimeSpec::try_from(NumberOrText::Text(s.into()));
        assert_eq!(t("14:05.5"), Ok(TimeSpec::Clock(845.5)));
        assert_eq!(t("1:00:00"), Ok(TimeSpec::Clock(3600.0)));
        assert_eq!(t("6837t"), Ok(TimeSpec::Tick(6837)));
        assert!(t("soon").is_err());
    }

    #[test]
    fn single_video_with_shorthands() {
        let v = parse(
            "
demo: http://replay181.valve.net/1422450/113347457_1793946351.dem.bz2
clip: {kill: 3}
camera: sky:killer
resolution: 720p
graphics: low
output: /out/a.mp4
",
        )
        .unwrap();
        assert_eq!(v.len(), 1);
        let v = &v[0];
        assert_eq!(v.resolution, Resolution { width: 1280, height: 720 });
        assert_eq!(v.graphics, Graphics::Preset(Quality::Low));
        assert!(matches!(v.camera.resolve(), Camera::Sky { target: Target::Role(Role::Killer), .. }));
        assert_eq!(v.output.settings().path, Some(PathBuf::from("/out/a.mp4")));
    }

    #[test]
    fn batch_with_defaults_and_shots() {
        let v = parse(
            r#"
defaults:
  demo: {match_id: 113347457, cluster: 181, salt: 1793946351}
  graphics: {preset: ultra, motion_blur: true}
videos:
  - name: one
    clip: {at: "1:46.8", before: 3s}
  - name: two
    clip: {start: 600, end: 610}
    shots:
      - {duration: 4, camera: {type: orbit, target: {account_id: 5}, speed: -45}}
      - camera: {type: pov, from: killer, look_at: victim}
---
demo: /demos/x.dem
clip: {start: 100t, end: 200t}
"#,
        )
        .unwrap();
        assert_eq!(v.len(), 3);
        assert_eq!(v[1].name.as_deref(), Some("two"));
        assert_eq!(v[0].demo.location(), "http://replay181.valve.net/1422450/113347457_1793946351.dem.bz2");
        assert_eq!(v[0].clip.at, Some(TimeSpec::Clock(106.8)));
        assert_eq!(v[0].clip.before, Seconds(3.0));
        let (preset, overrides) = v[1].graphics.resolve();
        assert_eq!((preset, overrides.motion_blur), (Quality::Ultra, Some(true)));
        assert_eq!(v[1].shots.len(), 2);
        assert_eq!(v[2].clip.start, Some(TimeSpec::Tick(100)));
    }

    #[test]
    fn animated_values() {
        let v = parse("demo: x\nclip: {kill: 1}\ncamera: {type: sky, target: killer, height: {from: 2000, to: 500, ease: linear}, pitch: 80}\n").unwrap();
        let Camera::Sky { height, pitch, .. } = v[0].camera.resolve() else { panic!("sky camera expected") };
        assert_eq!((height.at(0.0), height.at(0.5), height.at(2.0)), (2000.0, 1250.0, 500.0));
        assert_eq!(pitch, Animated::fixed(80.0));
        assert_eq!(Animated::smooth(0.0, 1.0).at(0.25), 0.15625);
    }

    #[test]
    fn given_poses() {
        let camera = |poses: &str| parse(&format!("demo: x\nclip: {{kill: 1}}\ncamera: {{type: poses, poses: {poses}}}\n"));
        let v = camera("[[1, 2, 3, 4, 5]]").unwrap();
        assert_eq!(v[0].camera.resolve(), Camera::Poses { poses: vec![Pose { position: [1.0, 2.0, 3.0], pitch: 4.0, yaw: 5.0 }] });
        assert!(camera("[[1, 2, 3]]").is_err());
        assert!(camera("[[1, 2, 3, 4, .nan]]").is_err());
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(parse("demo: x\nclip: {kill: 1}\ncolour: red\n").is_err());
        assert!(parse("demo: x\nclip: {kill: 1}\ngraphics: {preset: low, shadows: 3}\n").is_err());
        assert!(parse("demo: x\nclip: {kill: 1}\ncamera: {type: sky}\n").is_err());
        assert!(parse("videos: []\nextra: 1\n").is_err());
    }

    fn schema_validator() -> jsonschema::Validator {
        jsonschema::validator_for(&json_schema()).unwrap()
    }

    fn yaml_documents(text: &str) -> Vec<serde_json::Value> {
        serde_yaml_ng::Deserializer::from_str(text).map(|doc| serde_json::to_value(Value::deserialize(doc).unwrap()).unwrap()).collect()
    }

    #[test]
    fn examples_follow_the_schema() {
        let validator = schema_validator();
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../jobs/examples");
        let mut files = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            for doc in yaml_documents(&text) {
                let errors: Vec<String> = validator.iter_errors(&doc).map(|e| format!("{e} at {}", e.instance_path())).collect();
                assert!(errors.is_empty(), "{}: {errors:?}", path.display());
            }
            assert!(!parse(&text).unwrap().is_empty());
            files += 1;
        }
        assert!(files >= 3);
    }

    #[test]
    fn schema_rejects_what_the_parser_rejects() {
        let validator = schema_validator();
        let invalid = |yaml: &str| yaml_documents(yaml).iter().all(|doc| !validator.is_valid(doc));
        assert!(invalid("videos: []\nextra: 1"));
        assert!(invalid("demo: x\nclip: {kill: 1}\ncolour: red"));
        assert!(invalid("clip: {kill: 1}"));
        assert!(!invalid("defaults: {demo: x}\nvideos: [{clip: {kill: 1}}]"));
    }

    #[test]
    fn committed_schema_is_up_to_date() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../jobs/schema.json");
        let committed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(committed, json_schema(), "regenerate with `deadlock-renderer --schema > jobs/schema.json`");
    }
}
