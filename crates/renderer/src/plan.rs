//! Validation and planning: turns a [`VideoSpec`] and a parsed demo into capture segments.

use std::sync::Arc;

use crate::camera::math::{as_f32, as_f64};
use crate::camera::{self, Aim, Anchor, CameraError, CameraRig, Key, Pose, Rig, Timing};
use crate::capture::lockstep::{MIN_PREROLL_FRAMES, POSE_TAIL_FRAMES};
use crate::demo_info::{DemoInfo, PlayerInfo};
use crate::game::hud::Hud;
use crate::game::video::{VideoError, VideoSettings};
use crate::spec::{Camera, CameraSpec, Clip, Point, Role, Target, TimeSpec, VideoSpec};

const MAX_CLIP_SECONDS: f64 = 600.0;

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ValidationError {
    #[error("resolution must be between 320x240 and {max_width}x{max_height}, with even dimensions")]
    Resolution { max_width: u32, max_height: u32 },
    #[error("preroll must be at most 10 seconds")]
    Preroll,
    #[error("crf must be between 0 and 51")]
    Crf,
    #[error(transparent)]
    Graphics(#[from] VideoError),
    #[error("clip: use exactly one of `kill`, `at`, or `start` + `end`")]
    ClipForm,
    #[error("shot {0}: only one of `duration` and `until`")]
    ShotForm(usize),
    #[error("shot {0}: a camera path needs keyframes")]
    EmptyPath(usize),
    #[error("hud: {0}")]
    Hud(String),
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum PlanError {
    #[error("the demo has no match clock; use demo ticks (e.g. \"6837t\")")]
    NoMatchClock,
    #[error("kill {index} not found ({count} kills in the demo)")]
    KillNotFound { index: usize, count: usize },
    #[error("the clip end must be after its start")]
    EmptyRange,
    #[error("the clip ends at tick {end}, the demo only has {total} ticks")]
    PastEnd { end: u32, total: u32 },
    #[error("clips are limited to {MAX_CLIP_SECONDS} seconds")]
    TooLong,
    #[error("{0} is not a player in this demo")]
    PlayerNotFound(String),
    #[error("`{0}` only works for `clip: {{kill: …}}`")]
    NoKill(Role),
    #[error("shot {shot} ends at frame {end}, after the clip's {total} frames")]
    ShotPastEnd { shot: usize, end: usize, total: usize },
    #[error("shot {0} is empty")]
    EmptyShot(usize),
    #[error("camera: {0}")]
    Camera(#[from] CameraError),
    #[error("hud: {0}")]
    Hud(String),
    #[error(
        "shot {shot}: computed cameras and audio need at least {MIN_PREROLL_FRAMES} preroll frames, got {frames} (increase `preroll`, or start later in the demo)"
    )]
    PrerollTooShort { shot: usize, frames: u64 },
    #[error("shot {0}: transitions need computed cameras (not `auto` or a player view) on both sides and the same `hud`")]
    Transition(usize),
}

/// Checks everything that does not need the demo; returns the graphics settings.
pub fn validate(v: &VideoSpec, max_width: u32, max_height: u32) -> Result<VideoSettings, ValidationError> {
    let r = v.resolution;
    if !((320..=max_width).contains(&r.width) && (240..=max_height).contains(&r.height) && r.width.is_multiple_of(2) && r.height.is_multiple_of(2)) {
        return Err(ValidationError::Resolution { max_width, max_height });
    }
    if v.preroll.0 > 10.0 {
        return Err(ValidationError::Preroll);
    }
    if v.output.settings().crf.is_some_and(|c| c > 51) {
        return Err(ValidationError::Crf);
    }
    let c = &v.clip;
    let forms = [c.kill.is_some(), c.at.is_some(), c.start.is_some() || c.end.is_some()];
    if forms.iter().filter(|f| **f).count() != 1 || (forms[2] && (c.start.is_none() || c.end.is_none())) {
        return Err(ValidationError::ClipForm);
    }
    for (i, shot) in v.shots.iter().enumerate() {
        if shot.duration.is_some() && shot.until.is_some() {
            return Err(ValidationError::ShotForm(i));
        }
        if let Some(CameraSpec::Full(Camera::Path { keyframes, .. })) = &shot.camera
            && keyframes.is_empty()
        {
            return Err(ValidationError::EmptyPath(i));
        }
    }
    v.hud.resolve().map_err(|e| ValidationError::Hud(e.to_string()))?;
    for shot in &v.shots {
        if let Some(hud) = &shot.hud {
            v.hud.merged(hud).resolve().map_err(|e| ValidationError::Hud(e.to_string()))?;
        }
    }
    let (preset, overrides) = v.graphics.resolve();
    Ok(VideoSettings::resolve(preset, &overrides)?)
}

/// How the game camera is driven during a segment.
#[derive(Clone, Debug, PartialEq)]
pub enum CameraPlan {
    Auto,
    /// `spec_player <controller entity index>`, with the camera pulled back/widened by `PlayerView`.
    Player(PlayerInfo, PlayerView),
    /// One free-camera pose per frame from the seek point on (lockstep capture).
    Computed(Vec<Pose>),
}

/// Camera distance and field of view of the player camera (`None`: the game's default).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlayerView {
    pub distance: Option<f32>,
    pub fov: Option<f32>,
}

/// One capture: seek to `seek_tick`, render `skip_frames` of preroll, then capture `frames`.
#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub seek_tick: u32,
    pub skip_frames: u64,
    /// `(seek_tick, skip_frames)` with [`RETRY_EXTRA_PREROLL_S`] more preroll, for a capture that
    /// has to be repeated because its calibration markers were not found. `None` for computed
    /// cameras (their poses are planned for the normal preroll) and at the start of the demo.
    pub retry: Option<(u32, u64)>,
    pub frames: u64,
    pub camera: CameraPlan,
    pub hud: Hud,
    /// Extra console commands (video and shot `console`).
    pub console: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub start_tick: u32,
    pub end_tick: u32,
    pub segments: Vec<Segment>,
}

/// A rig and its smoothing time constant.
type SmoothedRig = (Arc<dyn CameraRig>, f64);

struct Ctx<'a> {
    info: &'a DemoInfo,
    killer: Option<i32>,
    victim: Option<i32>,
}

impl Ctx<'_> {
    fn tick(&self, t: TimeSpec) -> Result<u32, PlanError> {
        match t {
            TimeSpec::Tick(t) => Ok(t),
            #[expect(clippy::cast_possible_truncation, reason = "match clock seconds fit f32")]
            TimeSpec::Clock(s) => self.info.tick_at_game_time(s as f32).ok_or(PlanError::NoMatchClock),
        }
    }

    fn player(&self, target: &Target) -> Result<&PlayerInfo, PlanError> {
        let players = &self.info.players;
        let found = match target {
            Target::Role(role) => {
                let slot = match role {
                    Role::Killer => self.killer,
                    Role::Victim => self.victim,
                }
                .ok_or(PlanError::NoKill(*role))?;
                self.info.player(slot)
            }
            Target::Name(n) | Target::PlayerName { name: n } => players.iter().find(|p| p.name.eq_ignore_ascii_case(n)),
            Target::Account { account_id } => players.iter().find(|p| p.account_id == *account_id),
            Target::Steam { steam_id } => players.iter().find(|p| p.steam_id64 == *steam_id),
            Target::Hero { hero_id } => players.iter().find(|p| p.hero_id == *hero_id),
            Target::Slot { slot } => self.info.player(*slot),
        };
        found.ok_or_else(|| PlanError::PlayerNotFound(target.to_string()))
    }

    fn slot(&self, target: &Target) -> Result<i32, PlanError> {
        Ok(self.player(target)?.slot)
    }

    fn anchor(&self, point: &Point) -> Result<Anchor, PlanError> {
        Ok(match point {
            Point::World(p) => Anchor::World(*p),
            Point::Player { player, offset } => Anchor::Player { slot: self.slot(player)?, offset: *offset },
        })
    }

    fn aim(&self, look_at: Option<&Point>, angles: Option<[f32; 2]>) -> Result<Aim, PlanError> {
        Ok(match (look_at, angles) {
            (Some(p), _) => Aim::At(self.anchor(p)?),
            (None, Some([pitch, yaw])) => Aim::Angles { pitch, yaw },
            (None, None) => Aim::Angles { pitch: 0.0, yaw: 0.0 },
        })
    }

    /// Rig and smoothing time constant for computed cameras; `None` for game-driven ones.
    fn rig(&self, camera: &Camera) -> Result<Option<SmoothedRig>, PlanError> {
        let (rig, smoothing) = match camera {
            Camera::Auto | Camera::Player { .. } => return Ok(None),
            Camera::Sky { target, height, pitch, yaw, smoothing } => {
                (Rig::Sky { slot: self.slot(target)?, height: *height, pitch: *pitch, yaw: *yaw }, smoothing.0)
            }
            Camera::Chase { target, distance, height, smoothing } => {
                (Rig::Chase { slot: self.slot(target)?, distance: *distance, height: *height }, smoothing.0)
            }
            Camera::Orbit { target, radius, height, speed, angle, smoothing } => {
                (Rig::Orbit { slot: self.slot(target)?, radius: *radius, height: *height, speed: *speed, angle: *angle }, smoothing.0)
            }
            Camera::Fixed { position, look_at, angles, smoothing } => {
                (Rig::Fixed { position: self.anchor(position)?, aim: self.aim(look_at.as_ref(), *angles)? }, smoothing.0)
            }
            Camera::Pov { from, look_at, eye_height, forward, smoothing } => {
                (Rig::Pov { from: self.slot(from)?, look_at: self.slot(look_at)?, eye_height: *eye_height, forward: *forward }, smoothing.0)
            }
            Camera::Path { keyframes, smooth } => {
                let keys = keyframes
                    .iter()
                    .map(|k| Ok(Key { time: k.time.0, position: self.anchor(&k.position)?, aim: self.aim(k.look_at.as_ref(), k.angles)? }))
                    .collect::<Result<Vec<_>, PlanError>>()?;
                (Rig::Path { keys, smooth: *smooth }, 0.0)
            }
            Camera::Poses { poses } => (Rig::Poses(poses.clone()), 0.0),
            Camera::Custom { rig, smoothing } => return Ok(Some((Arc::clone(&rig.0) as Arc<dyn CameraRig>, smoothing.0))),
        };
        Ok(Some((Arc::new(rig), smoothing)))
    }
}

/// Seconds × rate → whole count (rounded); `None` for negative or huge values.
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "range-checked before the cast")]
fn count(seconds: f64, rate: f64) -> Option<u64> {
    let v = (seconds * rate).round();
    (v.is_finite() && (0.0..1e12).contains(&v)).then_some(v as u64)
}

fn to_usize(v: u64) -> usize {
    usize::try_from(v).unwrap_or(usize::MAX)
}

/// Resolves players, times and cameras of `v` against its demo. Needs neither the game nor Steam.
pub fn plan(info: &DemoInfo, v: &VideoSpec) -> Result<Plan, PlanError> {
    let hud = v.hud.resolve().map_err(|e| PlanError::Hud(e.to_string()))?;
    let shot_huds = v
        .shots
        .iter()
        .map(|s| s.hud.as_ref().map(|h| v.hud.merged(h).resolve()).transpose())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| PlanError::Hud(e.to_string()))?;
    let rate = f64::from(info.tick_rate);
    let fps = f64::from(crate::FPS);
    let clip: &Clip = &v.clip;
    let mut ctx = Ctx { info, killer: None, victim: None };
    let ticks = |s: f64| u32::try_from(count(s, rate).unwrap_or(0)).unwrap_or(u32::MAX);

    let (start_tick, end_tick) = if let Some(index) = clip.kill {
        let k = info.kills.get(index).ok_or(PlanError::KillNotFound { index, count: info.kills.len() })?;
        ctx.killer = Some(k.attacker_slot.unwrap_or(k.victim_slot));
        ctx.victim = Some(k.victim_slot);
        (k.tick.saturating_sub(ticks(clip.before.0)), k.tick.saturating_add(ticks(clip.after.0)))
    } else if let Some(at) = clip.at {
        let at = ctx.tick(at)?;
        (at.saturating_sub(ticks(clip.before.0)), at.saturating_add(ticks(clip.after.0)))
    } else {
        let (Some(s), Some(e)) = (clip.start, clip.end) else { return Err(PlanError::EmptyRange) };
        (ctx.tick(s)?, ctx.tick(e)?)
    };
    if end_tick <= start_tick {
        return Err(PlanError::EmptyRange);
    }
    if end_tick > info.total_ticks {
        return Err(PlanError::PastEnd { end: end_tick, total: info.total_ticks });
    }
    let seconds = f64::from(end_tick - start_tick) / rate;
    if seconds > MAX_CLIP_SECONDS {
        return Err(PlanError::TooLong);
    }
    let total_frames = to_usize(count(seconds, fps).unwrap_or(0).max(1));

    // shots as frame ranges [begin, end) of the clip
    let mut ranges = Vec::new();
    let mut cursor = 0usize;
    for (i, shot) in v.shots.iter().enumerate() {
        let end = match (shot.duration, shot.until) {
            (Some(d), _) => cursor.saturating_add(to_usize(count(d.0, fps).unwrap_or(0))),
            (None, Some(t)) => to_usize(count(f64::from(ctx.tick(t)?.saturating_sub(start_tick)) / rate, fps).unwrap_or(0)),
            (None, None) => total_frames,
        };
        if end <= cursor {
            return Err(PlanError::EmptyShot(i));
        }
        if end > total_frames {
            return Err(PlanError::ShotPastEnd { shot: i, end, total: total_frames });
        }
        ranges.push(Range {
            index: i,
            begin: cursor,
            end,
            camera: shot.camera.as_ref().unwrap_or(&v.camera).resolve(),
            hud: shot_huds.get(i).cloned().flatten().unwrap_or_else(|| hud.clone()),
            console: shot.console.as_slice(),
            transition: shot.transition.map_or(0, |t| to_usize(count(t.0, fps).unwrap_or(0))),
        });
        cursor = end;
    }
    if cursor < total_frames {
        let index = ranges.len();
        ranges.push(Range { index, begin: cursor, end: total_frames, camera: v.camera.resolve(), hud: hud.clone(), console: &[], transition: 0 });
    }

    let groups = group(&ctx, ranges)?;
    let ticks_per_frame = rate / fps;
    let preroll_ticks = v.preroll.0 * rate;
    let mut segments = Vec::with_capacity(groups.len());
    for group in groups {
        let (Some(first), Some(last)) = (group.first(), group.last()) else { continue };
        let (begin, end) = (first.range.begin, last.range.end);
        let shot_start = f64::from(start_tick) + as_f64(begin) * ticks_per_frame;
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to the u32 tick range")]
        let seek_tick = (shot_start - preroll_ticks).floor().clamp(0.0, f64::from(u32::MAX)) as u32;
        let skip_frames = count((shot_start - f64::from(seek_tick)) / rate, fps).unwrap_or(0);
        let frames = (end - begin) as u64;
        let camera = match &first.drive {
            Drive::Game(camera) => camera.clone(),
            Drive::Computed { .. } => {
                let timing = Timing { first_tick: f64::from(seek_tick) + ticks_per_frame, ticks_per_frame, fps, shot_start_frame: 0, shot_frames: 0 };
                let n = to_usize(skip_frames + frames).saturating_add(POSE_TAIL_FRAMES);
                CameraPlan::Computed(group_poses(info, &group, timing, to_usize(skip_frames), begin, n)?)
            }
        };
        // lockstep captures calibrate during the preroll
        if (v.audio || matches!(camera, CameraPlan::Computed(_))) && skip_frames < MIN_PREROLL_FRAMES {
            return Err(PlanError::PrerollTooShort { shot: first.range.index, frames: skip_frames });
        }
        let retry = if matches!(camera, CameraPlan::Computed(_)) { None } else { longer_preroll(shot_start, preroll_ticks, rate, fps, seek_tick) };
        let console = v.console.iter().chain(first.range.console).cloned().collect();
        segments.push(Segment { seek_tick, skip_frames, retry, frames, camera, hud: first.range.hud.clone(), console });
    }
    Ok(Plan { start_tick, end_tick, segments })
}

/// Extra preroll (seconds) for a capture repeated because its calibration markers were not found.
pub const RETRY_EXTRA_PREROLL_S: f64 = 1.0;

/// Seek tick and preroll frames with [`RETRY_EXTRA_PREROLL_S`] more preroll than `seek_tick`, unless
/// the demo starts too early for any.
fn longer_preroll(shot_start: f64, preroll_ticks: f64, rate: f64, fps: f64, seek_tick: u32) -> Option<(u32, u64)> {
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to the u32 tick range")]
    let seek = (shot_start - preroll_ticks - RETRY_EXTRA_PREROLL_S * rate).floor().clamp(0.0, f64::from(u32::MAX)) as u32;
    if seek >= seek_tick {
        return None;
    }
    count((shot_start - f64::from(seek)) / rate, fps).map(|skip| (seek, skip))
}

/// A shot as a frame range of the clip.
struct Range<'a> {
    index: usize,
    begin: usize,
    end: usize,
    camera: Camera,
    hud: Hud,
    console: &'a [String],
    /// Blend frames from the previous shot's camera.
    transition: usize,
}

enum Drive {
    Game(CameraPlan),
    Computed { rig: Arc<dyn CameraRig>, smoothing: f64 },
}

struct Planned<'a> {
    range: Range<'a>,
    drive: Drive,
}

/// Resolves cameras and merges shots that glide into each other (`transition`) into one capture
/// segment. Hard cuts start a new segment: the engine interpolates the spectator camera between
/// ticks, so a cut inside one capture would show one blended frame.
fn group<'a>(ctx: &Ctx<'_>, ranges: Vec<Range<'a>>) -> Result<Vec<Vec<Planned<'a>>>, PlanError> {
    let mut groups: Vec<Vec<Planned<'a>>> = Vec::new();
    for range in ranges {
        let drive = match ctx.rig(&range.camera)? {
            Some((rig, smoothing)) => Drive::Computed { rig, smoothing },
            None => Drive::Game(match &range.camera {
                Camera::Player { target, distance, fov } => CameraPlan::Player(ctx.player(target)?.clone(), PlayerView { distance: *distance, fov: *fov }),
                _ => CameraPlan::Auto,
            }),
        };
        let joins = matches!(drive, Drive::Computed { .. })
            && range.transition > 0
            && range.console.is_empty()
            && groups.last().and_then(|g| g.last()).is_some_and(|prev| matches!(prev.drive, Drive::Computed { .. }) && prev.range.hud == range.hud);
        if range.transition > 0 && !joins {
            return Err(PlanError::Transition(range.index));
        }
        let planned = Planned { range, drive };
        match groups.last_mut() {
            Some(g) if joins => g.push(planned),
            _ => groups.push(vec![planned]),
        }
    }
    Ok(groups)
}

/// Poses of a merged group: every shot's rig evaluated over the whole segment, each frame taken
/// from the shot it belongs to and blended with the previous shot during its transition.
fn group_poses(info: &DemoInfo, group: &[Planned<'_>], base: Timing, skip: usize, clip_begin: usize, n: usize) -> Result<Vec<Pose>, PlanError> {
    let mut tracks = Vec::with_capacity(group.len());
    for p in group {
        let Drive::Computed { rig, smoothing } = &p.drive else { continue };
        let start = skip + (p.range.begin - clip_begin);
        let timing = Timing { shot_start_frame: start, shot_frames: p.range.end - p.range.begin, ..base };
        tracks.push((start, p.range.transition, camera::poses(rig.as_ref(), info, timing, n, *smoothing)?));
    }
    let mut out = Vec::with_capacity(n);
    for frame in 0..n {
        let owner = tracks.iter().rposition(|(start, _, _)| *start <= frame).unwrap_or(0);
        let Some((start, transition, poses)) = tracks.get(owner) else { break };
        let Some(&pose) = poses.get(frame) else { break };
        let pose = match owner.checked_sub(1).and_then(|prev| tracks.get(prev)) {
            Some((_, _, prev)) if frame - start < *transition => {
                let t = as_f32(as_f64(frame - start) / as_f64(*transition));
                prev.get(frame).map_or(pose, |&from| camera::blend(from, pose, t))
            }
            _ => pose,
        };
        out.push(pose);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use crate::demo_info::{KillInfo, Track};

    use super::*;
    use crate::spec;

    fn player(slot: i32, account_id: u32) -> PlayerInfo {
        PlayerInfo {
            slot,
            controller_entity_index: slot + 1,
            pawn_entity_index: None,
            name: format!("p{slot}"),
            steam_id64: 0,
            account_id,
            hero_id: 10 + u32::try_from(slot).unwrap(),
            team: 2,
            lobby_player_slot: None,
        }
    }

    fn info() -> DemoInfo {
        DemoInfo {
            tick_rate: 64.0,
            total_ticks: 88_478,
            net_tick_offset: 4269,
            game_start_time: Some(66.734_375),
            paused_ticks: vec![],
            players: vec![player(0, 100), player(11, 111)],
            kills: vec![KillInfo { tick: 6837, game_time_s: 106.8, victim_slot: 11, attacker_slot: Some(0) }],
            tracks: vec![
                Track { slot: 0, samples: vec![(0, [0.0, 0.0, 0.0]), (88_000, [8800.0, 0.0, 0.0])], deaths: vec![] },
                Track { slot: 11, samples: vec![(0, [500.0, 500.0, 0.0])], deaths: vec![] },
            ],
        }
    }

    fn video(yaml: &str) -> VideoSpec {
        spec::parse(&format!("demo: x.dem\n{yaml}")).unwrap().remove(0)
    }

    #[test]
    fn longer_preroll_adds_a_second_unless_at_the_demo_start() {
        // shot at tick 1000, 1 s preroll (64 ticks): normally seek 936 with 60 preroll frames
        assert_eq!(longer_preroll(1000.0, 64.0, 64.0, 60.0, 936), Some((872, 120)));
        assert_eq!(longer_preroll(64.0, 64.0, 64.0, 60.0, 0), None);
    }

    #[test]
    fn kill_clip_with_preroll_follows_killer() {
        let p = plan(&info(), &video("clip: {kill: 0, before: 4, after: 2}\ncamera: killer")).unwrap();
        assert_eq!((p.start_tick, p.end_tick), (6837 - 256, 6837 + 128));
        let [s] = p.segments.as_slice() else { panic!("one segment expected") };
        assert_eq!((s.seek_tick, s.skip_frames, s.frames), (6837 - 256 - 64, 60, 360));
        assert!(matches!(&s.camera, CameraPlan::Player(p, _) if p.slot == 0));
    }

    #[test]
    fn shots_split_the_clip() {
        let v = video(
            "clip: {kill: 0, before: 4, after: 2}\nshots:\n  - {duration: 2s, camera: victim}\n  - {duration: 1s, camera: {type: sky, target: killer}}\n  - camera: auto",
        );
        let p = plan(&info(), &v).unwrap();
        let frames: Vec<_> = p.segments.iter().map(|s| s.frames).collect();
        assert_eq!(frames, [120, 60, 180]);
        assert!(matches!(&p.segments[0].camera, CameraPlan::Player(p, _) if p.slot == 11));
        let CameraPlan::Computed(poses) = &p.segments[1].camera else { panic!("computed camera expected") };
        assert_eq!(poses.len(), 60 + 60 + POSE_TAIL_FRAMES);
        assert_eq!(p.segments[2].camera, CameraPlan::Auto);
        // the second shot starts 2 s (128 ticks) after the clip start, after 1 s of preroll
        assert_eq!((p.segments[1].seek_tick, p.segments[1].skip_frames), (p.start_tick + 128 - 64, 60));
    }

    #[test]
    fn computed_shots_merge_and_glide() {
        let v = video(
            "clip: {kill: 0, before: 4, after: 2}\nshots:\n  - {duration: 2s, camera: {type: sky, target: killer, smoothing: 0}}\n  - {duration: 2s, transition: 1s, camera: {type: pov, from: victim, look_at: killer, smoothing: 0}}\n  - camera: killer",
        );
        let p = plan(&info(), &v).unwrap();
        assert_eq!(p.segments.len(), 2);
        assert_eq!(p.segments[0].frames, 240);
        let CameraPlan::Computed(poses) = &p.segments[0].camera else { panic!("computed camera expected") };
        let skip = usize::try_from(p.segments[0].skip_frames).unwrap();
        // during the glide the camera is between the sky (high) and the victim's eyes (z = 70)
        let sky_z = poses[skip + 119].position[2];
        let mid_z = poses[skip + 150].position[2];
        let pov_z = poses[skip + 200].position[2];
        assert!(sky_z > 1000.0 && pov_z < 100.0 && mid_z < sky_z && mid_z > pov_z, "{sky_z} {mid_z} {pov_z}");
    }

    #[test]
    fn custom_rigs_see_the_demo_and_glide() {
        use crate::camera::{Frame, Scene, View};
        use crate::spec::{Clip, DemoSource, Shot};

        let above = |scene: &Scene<'_>, frame: &Frame| {
            let [x, y, z] = scene.feet(11, frame.tick)?;
            Ok(([x, y, z + 700.0], View::Point([x, y, z])))
        };
        let v = VideoSpec {
            shots: vec![Shot::new(Camera::sky(Target::Role(Role::Killer))).lasting(2.0), Shot::new(Camera::custom(above)).gliding(1.0)],
            ..VideoSpec::new(DemoSource::Location("x.dem".into()), Clip::kill(0, 4.0, 2.0))
        };
        assert!(validate(&v, 2560, 1440).is_ok());
        let p = plan(&info(), &v).unwrap();
        let [s] = p.segments.as_slice() else { panic!("one segment expected") };
        let CameraPlan::Computed(poses) = &s.camera else { panic!("computed camera expected") };
        assert_eq!(poses.last().map(|p| p.position), Some([500.0, 500.0, 700.0]));
    }

    #[test]
    fn transitions_need_computed_cameras() {
        let v = video("clip: {kill: 0}\nshots: [{duration: 1s, camera: killer}, {transition: 1s, camera: sky:killer}]");
        assert_eq!(plan(&info(), &v), Err(PlanError::Transition(1)));
    }

    #[test]
    fn remaining_time_uses_the_video_camera() {
        let p = plan(&info(), &video("clip: {kill: 0}\ncamera: victim\nshots: [{duration: 1s, camera: killer}]")).unwrap();
        assert_eq!(p.segments.len(), 2);
        assert!(matches!(&p.segments[1].camera, CameraPlan::Player(p, _) if p.slot == 11));
    }

    #[test]
    fn plan_errors() {
        let i = info();
        let err = |yaml: &str| plan(&i, &video(yaml)).unwrap_err();
        assert_eq!(err("clip: {start: 10t, end: 10t}"), PlanError::EmptyRange);
        assert_eq!(err("clip: {start: 10t, end: 99999t}"), PlanError::PastEnd { end: 99_999, total: 88_478 });
        assert_eq!(err("clip: {kill: 7}"), PlanError::KillNotFound { index: 7, count: 1 });
        assert_eq!(err("clip: {start: 0t, end: 80000t}"), PlanError::TooLong);
        assert_eq!(err("clip: {start: 0t, end: 640t}\ncamera: killer"), PlanError::NoKill(Role::Killer));
        assert_eq!(err("clip: {kill: 0}\ncamera: {type: player, target: {account_id: 5}}"), PlanError::PlayerNotFound("account 5".into()));
        assert!(matches!(err("clip: {kill: 0}\nshots: [{duration: 60s}]"), PlanError::ShotPastEnd { .. }));
        assert_eq!(err("clip: {kill: 0}\npreroll: 0.1s\ncamera: sky:killer"), PlanError::PrerollTooShort { shot: 0, frames: 7 });
    }

    #[test]
    fn validation() {
        assert!(validate(&video("clip: {kill: 0}"), 2560, 1440).is_ok());
        assert_eq!(validate(&video("clip: {kill: 0, at: 5}"), 2560, 1440), Err(ValidationError::ClipForm));
        assert_eq!(validate(&video("clip: {start: 5}"), 2560, 1440), Err(ValidationError::ClipForm));
        assert!(matches!(validate(&video("clip: {kill: 0}\nresolution: 1921x1080"), 2560, 1440), Err(ValidationError::Resolution { .. })));
        // every video is 60 fps
        assert!(spec::parse("demo: x\nclip: {kill: 0}\nfps: 30").is_err());
        assert!(matches!(validate(&video("clip: {kill: 0}\ngraphics: {shadow_quality: 9}"), 2560, 1440), Err(ValidationError::Graphics(_))));
    }
}
