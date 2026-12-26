//! Camera rigs for Deadlock demos.
//!
//! A [`CameraRig`] turns the players' positions into a camera position and a [`View`] for a
//! [`Frame`]; [`poses`] evaluates one over a shot and returns a smoothed [`Pose`] per rendered
//! frame. [`Rig`] has the built-in rigs (sky, chase, orbit, fixed, POV, keyframed path, given
//! poses); implement [`CameraRig`], or use a closure, for your own.
//!
//! Nothing here needs the game: positions come from anything that implements [`Positions`], such
//! as a parsed demo (`demo` feature) or a closure, and poses can drive any renderer.
//! [`Pose::command`] formats one for the game's console.
//!
//! ```
//! use deadlock_camera::{Animated, Rig, Timing, poses};
//!
//! // one player running along +x
//! let positions = |_slot: i32, tick: f64| Some([tick as f32 * 5.0, 0.0, 0.0]);
//! let rig = Rig::Orbit {
//!     slot: 0,
//!     radius: Animated::smooth(600.0, 250.0),
//!     height: Animated::fixed(150.0),
//!     speed: 60.0,
//!     angle: Animated::fixed(0.0),
//! };
//! // two seconds at 60 fps from tick 1000 of a 64 tick demo
//! let timing = Timing::new(1000.0, 64.0, 60.0, 120);
//! let path = poses(&rig, &positions, timing, 120, 0.3)?;
//! assert_eq!(path.len(), 120);
//! # Ok::<(), deadlock_camera::CameraError>(())
//! ```

mod animated;
pub mod math;

pub use self::animated::{Animated, Ease};
use self::math::{Vec3, add, as_f32, as_f64, flat_dir, lerp, scale, smoothstep, sub, yaw_delta};

/// Look-at height above a hero's feet.
pub const BODY_HEIGHT: f32 = 50.0;
/// Window for estimating a hero's direction of travel, in seconds.
const HEADING_WINDOW: f64 = 0.5;

/// Where the players are: hero positions (at the feet) by player slot and fractional demo tick.
pub trait Positions {
    fn position(&self, slot: i32, tick: f64) -> Option<Vec3>;
}

impl<F: Fn(i32, f64) -> Option<Vec3>> Positions for F {
    fn position(&self, slot: i32, tick: f64) -> Option<Vec3> {
        self(slot, tick)
    }
}

#[cfg(feature = "demo")]
impl Positions for deadlock_demo_info::DemoInfo {
    fn position(&self, slot: i32, tick: f64) -> Option<Vec3> {
        self.track(slot).and_then(|t| t.position_at(tick))
    }
}

/// A camera: where it is and where it looks in a frame.
///
/// Frames are asked for in order, including the preroll before the shot (negative
/// [`Frame::seconds`]) and a few frames after its end. Closures
/// `Fn(&Scene, &Frame) -> Result<(Vec3, View), CameraError>` are rigs as well.
pub trait CameraRig {
    fn frame(&self, scene: &Scene<'_>, frame: &Frame) -> Result<(Vec3, View), CameraError>;
}

impl<F: Fn(&Scene<'_>, &Frame) -> Result<(Vec3, View), CameraError>> CameraRig for F {
    fn frame(&self, scene: &Scene<'_>, frame: &Frame) -> Result<(Vec3, View), CameraError> {
        self(scene, frame)
    }
}

/// One frame of a shot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    /// Frames since the shot start; negative during the preroll.
    pub index: i64,
    /// Demo tick the frame shows.
    pub tick: f64,
    /// Seconds since the shot start; negative during the preroll.
    pub seconds: f64,
    /// 0 at the shot start, 1 at its end (outside of that during preroll and tail).
    pub progress: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    pub position: [f32; 3],
    /// Degrees, positive looks down.
    pub pitch: f32,
    /// Degrees, 0 = +x, 90 = +y.
    pub yaw: f32,
}

impl Pose {
    pub fn command(&self) -> String {
        let [x, y, z] = self.position;
        format!("spec_goto {x:.1} {y:.1} {z:.1} {:.3} {:.3}", self.pitch, self.yaw)
    }
}

/// A position source with players resolved to slots.
#[derive(Clone, Debug, PartialEq)]
pub enum Anchor {
    World([f32; 3]),
    Player { slot: i32, offset: [f32; 3] },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Aim {
    At(Anchor),
    Angles { pitch: f32, yaw: f32 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Key {
    /// Seconds from the shot start.
    pub time: f64,
    pub position: Anchor,
    pub aim: Aim,
}

/// The built-in rigs, with players given by slot.
#[derive(Clone, Debug, PartialEq)]
pub enum Rig {
    Sky {
        slot: i32,
        height: Animated,
        pitch: Animated,
        yaw: Option<Animated>,
    },
    Chase {
        slot: i32,
        distance: Animated,
        height: Animated,
    },
    Orbit {
        slot: i32,
        radius: Animated,
        height: Animated,
        speed: f32,
        angle: Animated,
    },
    Fixed {
        position: Anchor,
        aim: Aim,
    },
    Pov {
        from: i32,
        look_at: i32,
        eye_height: Animated,
        forward: Animated,
    },
    Path {
        keys: Vec<Key>,
        smooth: bool,
    },
    /// One given pose per frame of the shot; the first and last are held before and after it.
    Poses(Vec<Pose>),
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CameraError {
    #[error("no position data for player slot {0}")]
    NoTrack(i32),
    #[error("a camera path needs at least one keyframe")]
    EmptyPath,
    /// For custom rigs.
    #[error("{0}")]
    Custom(String),
}

/// Frame timing of one shot: frame `j` shows demo tick `first_tick + j * ticks_per_frame`; the
/// shot covers frames `shot_start_frame..shot_start_frame + shot_frames`, earlier ones are preroll.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub first_tick: f64,
    pub ticks_per_frame: f64,
    pub fps: f64,
    pub shot_start_frame: usize,
    pub shot_frames: usize,
}

impl Timing {
    /// A shot of `shot_frames` frames without preroll, starting at demo tick `first_tick`.
    pub fn new(first_tick: f64, tick_rate: f64, fps: f64, shot_frames: usize) -> Self {
        Self { first_tick, ticks_per_frame: tick_rate / fps, fps, shot_start_frame: 0, shot_frames }
    }

    fn frame(&self, frame: usize) -> Frame {
        let signed = |v: usize| i64::try_from(v).unwrap_or(i64::MAX);
        Frame { index: signed(frame) - signed(self.shot_start_frame), tick: self.tick(frame), seconds: self.shot_time(frame), progress: self.progress(frame) }
    }

    fn tick(&self, frame: usize) -> f64 {
        self.first_tick + as_f64(frame) * self.ticks_per_frame
    }

    /// Seconds since the shot start (negative during preroll).
    fn shot_time(&self, frame: usize) -> f64 {
        (as_f64(frame) - as_f64(self.shot_start_frame)) / self.fps
    }

    /// 0 at the shot start, 1 at its end (for animated parameters).
    fn progress(&self, frame: usize) -> f32 {
        let len = as_f64(self.shot_frames.saturating_sub(1).max(1));
        as_f32((as_f64(frame) - as_f64(self.shot_start_frame)) / len)
    }
}

/// Computes `frames` poses. `smoothing` is the time constant of an exponential filter on the
/// camera position and the look-at point (0 = none).
pub fn poses(rig: &(impl CameraRig + ?Sized), positions: &dyn Positions, timing: Timing, frames: usize, smoothing: f64) -> Result<Vec<Pose>, CameraError> {
    let scene = Scene { positions, timing };
    let mut raw = Vec::with_capacity(frames);
    for frame in 0..frames {
        raw.push(rig.frame(&scene, &timing.frame(frame))?);
    }
    let alpha = if smoothing > 0.0 { as_f32(1.0 - (-1.0 / (timing.fps * smoothing)).exp()) } else { 1.0 };
    let mut out = Vec::with_capacity(frames);
    let mut state: Option<(Vec3, View)> = None;
    for (position, view) in raw {
        let (position, view) = match state {
            None => (position, view),
            Some((p, v)) => (lerp(p, position, alpha), v.blend(view, alpha)),
        };
        state = Some((position, view));
        out.push(view.pose(position));
    }
    Ok(out)
}

/// Blends two poses (`t` = 0 → `a`, 1 → `b`, eased); yaw takes the short way round.
pub fn blend(a: Pose, b: Pose, t: f32) -> Pose {
    let t = smoothstep(t.clamp(0.0, 1.0));
    let yaw = (a.yaw + yaw_delta(a.yaw, b.yaw) * t).rem_euclid(360.0);
    Pose { position: lerp(a.position, b.position, t), pitch: a.pitch + (b.pitch - a.pitch) * t, yaw }
}

/// Where the camera looks: at a point, or in a fixed direction.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum View {
    Point(Vec3),
    Angles { pitch: f32, yaw: f32 },
}

impl View {
    fn blend(self, next: Self, t: f32) -> Self {
        match (self, next) {
            (Self::Point(a), Self::Point(b)) => Self::Point(lerp(a, b, t)),
            (_, next) => next,
        }
    }

    /// The camera pose at `position` with this view.
    pub fn pose(self, position: Vec3) -> Pose {
        match self {
            Self::Angles { pitch, yaw } => Pose { position, pitch, yaw },
            Self::Point(target) => {
                let [dx, dy, dz] = sub(target, position);
                let flat = dx.hypot(dy);
                let yaw = if flat > f32::EPSILON { dy.atan2(dx).to_degrees() } else { 0.0 };
                Pose { position, pitch: -dz.atan2(flat).to_degrees(), yaw }
            }
        }
    }
}

/// The players' positions as a rig sees them.
pub struct Scene<'a> {
    positions: &'a dyn Positions,
    timing: Timing,
}

impl Scene<'_> {
    /// Where a hero stands.
    pub fn feet(&self, slot: i32, tick: f64) -> Result<Vec3, CameraError> {
        self.positions.position(slot, tick).ok_or(CameraError::NoTrack(slot))
    }

    /// A hero's body, [`BODY_HEIGHT`] above the feet: what to look at.
    pub fn body(&self, slot: i32, tick: f64) -> Result<Vec3, CameraError> {
        Ok(add(self.feet(slot, tick)?, [0.0, 0.0, BODY_HEIGHT]))
    }

    pub fn anchor(&self, anchor: &Anchor, tick: f64) -> Result<Vec3, CameraError> {
        match anchor {
            Anchor::World(p) => Ok(*p),
            Anchor::Player { slot, offset } => Ok(add(self.feet(*slot, tick)?, *offset)),
        }
    }

    pub fn aim(&self, aim: &Aim, tick: f64) -> Result<View, CameraError> {
        match aim {
            Aim::At(anchor) => Ok(View::Point(self.anchor(anchor, tick)?)),
            Aim::Angles { pitch, yaw } => Ok(View::Angles { pitch: *pitch, yaw: *yaw }),
        }
    }

    /// Direction of travel (yaw in degrees) over the last `HEADING_WINDOW`, if moving.
    fn heading(&self, slot: i32, tick: f64) -> Result<Option<f32>, CameraError> {
        let window = HEADING_WINDOW * self.timing.ticks_per_frame * self.timing.fps;
        let [dx, dy, _] = sub(self.feet(slot, tick)?, self.feet(slot, tick - window)?);
        Ok((dx.hypot(dy) > 20.0).then(|| dy.atan2(dx).to_degrees()))
    }

    /// Heading, or the last known one while standing still (scanning back up to 10 s).
    pub fn travel_yaw(&self, slot: i32, tick: f64) -> Result<f32, CameraError> {
        let step = HEADING_WINDOW * self.timing.ticks_per_frame * self.timing.fps;
        for i in 0..20u8 {
            if let Some(yaw) = self.heading(slot, tick - f64::from(i) * step)? {
                return Ok(yaw);
            }
        }
        Ok(0.0)
    }
}

impl CameraRig for Rig {
    fn frame(&self, scene: &Scene<'_>, frame: &Frame) -> Result<(Vec3, View), CameraError> {
        let (tick, p) = (frame.tick, frame.progress);
        match self {
            Rig::Sky { slot, height, pitch, yaw } => {
                let look = scene.body(*slot, tick)?;
                let yaw = match yaw {
                    Some(y) => y.at(p),
                    None => scene.travel_yaw(*slot, tick)?,
                };
                let (height, pitch) = (height.at(p), pitch.at(p).clamp(1.0, 89.9));
                let back = height / pitch.to_radians().tan();
                Ok((add(sub(look, scale(flat_dir(yaw), back)), [0.0, 0.0, height]), View::Point(look)))
            }
            Rig::Chase { slot, distance, height } => {
                let body = scene.body(*slot, tick)?;
                let dir = flat_dir(scene.travel_yaw(*slot, tick)?);
                let camera = add(sub(body, scale(dir, distance.at(p))), [0.0, 0.0, height.at(p)]);
                Ok((camera, View::Point(add(body, scale(dir, 150.0)))))
            }
            Rig::Orbit { slot, radius, height, speed, angle } => {
                let body = scene.body(*slot, tick)?;
                let a = angle.at(p) + speed * as_f32(frame.seconds);
                Ok((add(add(body, scale(flat_dir(a), radius.at(p))), [0.0, 0.0, height.at(p)]), View::Point(body)))
            }
            Rig::Fixed { position, aim } => Ok((scene.anchor(position, tick)?, scene.aim(aim, tick)?)),
            Rig::Pov { from, look_at, eye_height, forward } => {
                let eye = add(scene.feet(*from, tick)?, [0.0, 0.0, eye_height.at(p)]);
                let target = scene.body(*look_at, tick)?;
                let [dx, dy, _] = sub(target, eye);
                let flat = dx.hypot(dy);
                let step = if flat > f32::EPSILON { scale([dx / flat, dy / flat, 0.0], forward.at(p).min(flat * 0.5)) } else { [0.0; 3] };
                Ok((add(eye, step), View::Point(target)))
            }
            Rig::Path { keys, smooth } => path(scene, keys, *smooth, frame),
            Rig::Poses(poses) => {
                let index = usize::try_from(frame.index.max(0)).unwrap_or(usize::MAX);
                let pose = poses.get(index).or_else(|| poses.last()).ok_or(CameraError::EmptyPath)?;
                Ok((pose.position, View::Angles { pitch: pose.pitch, yaw: pose.yaw }))
            }
        }
    }
}

fn path(scene: &Scene<'_>, keys: &[Key], smooth: bool, frame: &Frame) -> Result<(Vec3, View), CameraError> {
    let (time, tick) = (frame.seconds, frame.tick);
    let next = keys.partition_point(|k| k.time <= time);
    let (from, to) = match (next.checked_sub(1).and_then(|i| keys.get(i)), keys.get(next)) {
        (Some(from), Some(to)) => (from, to),
        (Some(only), None) | (None, Some(only)) => (only, only),
        (None, None) => return Err(CameraError::EmptyPath),
    };
    let mut progress = if to.time > from.time { as_f32((time - from.time) / (to.time - from.time)) } else { 0.0 };
    if smooth {
        progress = smoothstep(progress);
    }
    let position = lerp(scene.anchor(&from.position, tick)?, scene.anchor(&to.position, tick)?, progress);
    let view = match (scene.aim(&from.aim, tick)?, scene.aim(&to.aim, tick)?) {
        (View::Point(start), View::Point(end)) => View::Point(lerp(start, end, progress)),
        (View::Angles { pitch: pitch0, yaw: yaw0 }, View::Angles { pitch: pitch1, yaw: yaw1 }) => {
            View::Angles { pitch: pitch0 + (pitch1 - pitch0) * progress, yaw: yaw0 + yaw_delta(yaw0, yaw1) * progress }
        }
        (first, second) => {
            if progress < 0.5 {
                first
            } else {
                second
            }
        }
    };
    Ok((position, view))
}

#[cfg(test)]
#[allow(clippy::float_cmp, reason = "exact, hand-computed values")]
mod tests {
    use super::*;

    fn info(slot: i32, tick: f64) -> Option<Vec3> {
        // slot 0 runs along +x at 10 units per tick; slot 1 stands at (1000, 1000, 0)
        match slot {
            0 => Some([as_f32(tick) * 10.0, 0.0, 0.0]),
            1 => Some([1000.0, 1000.0, 0.0]),
            _ => None,
        }
    }

    const TIMING: Timing = Timing { first_tick: 100.0, ticks_per_frame: 1.0, fps: 64.0, shot_start_frame: 10, shot_frames: 65 };

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    #[test]
    fn sky_looks_down_at_the_target_from_behind() {
        let rig = Rig::Sky { slot: 0, height: Animated::fixed(1000.0), pitch: Animated::fixed(45.0), yaw: None };
        let p = poses(&rig, &info, TIMING, 1, 0.0).unwrap()[0];
        // target at x=1000, travelling +x: camera 1000 behind and 1000 above the body
        assert!(close(p.position[0], 0.0) && close(p.position[2], 1050.0), "{p:?}");
        assert!(close(p.pitch, 45.0) && close(p.yaw, 0.0), "{p:?}");
    }

    #[test]
    fn pov_aims_at_the_other_player() {
        let rig = Rig::Pov { from: 1, look_at: 0, eye_height: Animated::fixed(50.0), forward: Animated::fixed(0.0) };
        let p = poses(&rig, &info, TIMING, 1, 0.0).unwrap()[0];
        assert_eq!(p.position, [1000.0, 1000.0, 50.0]);
        assert!(close(p.yaw, -90.0) && close(p.pitch, 0.0), "{p:?}");
    }

    #[test]
    fn orbit_turns_with_time_and_smoothing_lags() {
        let rig = Rig::Orbit { slot: 1, radius: Animated::fixed(100.0), height: Animated::fixed(0.0), speed: 90.0, angle: Animated::fixed(0.0) };
        let ps = poses(&rig, &info, TIMING, 75, 0.0).unwrap();
        // at the shot start (frame 10) the angle is 0, one second later 90 degrees
        assert!(close(ps[10].position[0], 1100.0) && close(ps[10].position[1], 1000.0));
        assert!(close(ps[74].position[0], 1000.0) && close(ps[74].position[1], 1100.0));
        let smoothed = poses(&rig, &info, TIMING, 75, 0.5).unwrap();
        assert!(smoothed[74].position[1] < ps[74].position[1]);
        assert_eq!(smoothed[0], ps[0]);
    }

    #[test]
    fn path_interpolates_keyframes() {
        let rig = Rig::Path {
            keys: vec![
                Key { time: 0.0, position: Anchor::World([0.0, 0.0, 0.0]), aim: Aim::Angles { pitch: 0.0, yaw: 350.0 } },
                Key { time: 1.0, position: Anchor::World([64.0, 0.0, 0.0]), aim: Aim::Angles { pitch: 10.0, yaw: 10.0 } },
            ],
            smooth: false,
        };
        let ps = poses(&rig, &info, TIMING, 80, 0.0).unwrap();
        assert_eq!(ps[0].position, [0.0, 0.0, 0.0]); // preroll clamps to the first key
        let mid = ps[10 + 32];
        assert!(close(mid.position[0], 32.0) && close(mid.pitch, 5.0) && close(mid.yaw, 360.0), "{mid:?}");
        assert_eq!(ps[79].position, [64.0, 0.0, 0.0]);
    }

    #[test]
    fn animated_sky_zooms_in() {
        let height = Animated::linear(2000.0, 500.0);
        let rig = Rig::Sky { slot: 1, height, pitch: Animated::fixed(90.0), yaw: Some(Animated::fixed(0.0)) };
        let ps = poses(&rig, &info, TIMING, 75, 0.0).unwrap();
        assert!(close(ps[10].position[2], 2050.0) && close(ps[74].position[2], 550.0), "{:?} {:?}", ps[10], ps[74]);
    }

    #[test]
    fn blend_takes_the_short_way() {
        let a = Pose { position: [0.0; 3], pitch: 0.0, yaw: 350.0 };
        let b = Pose { position: [10.0, 0.0, 0.0], pitch: 10.0, yaw: 10.0 };
        let m = blend(a, b, 0.5);
        assert!(close(m.position[0], 5.0) && close(m.pitch, 5.0) && close(m.yaw, 0.0), "{m:?}");
        assert_eq!(blend(a, b, 1.0), b);
    }

    #[test]
    fn missing_track_is_an_error() {
        let rig = Rig::Chase { slot: 7, distance: Animated::fixed(1.0), height: Animated::fixed(1.0) };
        assert_eq!(poses(&rig, &info, TIMING, 1, 0.0), Err(CameraError::NoTrack(7)));
    }

    #[test]
    fn given_poses_are_indexed_by_shot_frame_and_held() {
        let pose = |x: f32| Pose { position: [x, 0.0, 0.0], pitch: 1.0, yaw: 2.0 };
        let ps = poses(&Rig::Poses(vec![pose(0.0), pose(1.0), pose(2.0)]), &info, TIMING, 20, 0.0).unwrap();
        // the shot starts at frame 10
        assert_eq!([ps[0], ps[10], ps[11], ps[19]], [pose(0.0), pose(0.0), pose(1.0), pose(2.0)]);
        assert_eq!(poses(&Rig::Poses(vec![]), &info, TIMING, 1, 0.0), Err(CameraError::EmptyPath));
    }

    #[test]
    fn closures_are_rigs() {
        let rig = |scene: &Scene<'_>, frame: &Frame| {
            let body = scene.body(1, frame.tick)?;
            Ok((add(body, [0.0, 0.0, as_f32(frame.seconds) * 100.0]), View::Point(body)))
        };
        let ps = poses(&rig, &info, TIMING, 75, 0.0).unwrap();
        assert!(close(ps[74].position[2], 150.0) && close(ps[74].pitch, 90.0), "{:?}", ps[74]);
    }
}
