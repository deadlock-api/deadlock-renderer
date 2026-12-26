//! Extract basic metadata from a Deadlock `.dem` file: tick rate, length, match-clock origin,
//! players and hero kills.
//!
//! # Time bases
//!
//! - **demo tick**: the tick stored in each demo command header (`0..=total_ticks`). This is what
//!   `demo_gototick` / the demo UI use. All `tick` fields in this crate are demo ticks.
//! - **net (server) tick**: the server's own tick counter (`CNETMsg_Tick.tick`). Server times such
//!   as `m_pGameRules.m_flGameStartTime` are `net_tick * tick_interval`. In recorded match demos
//!   the net tick is offset from the demo tick (e.g. `net = demo + 4269` for the test demo), so
//!   the offset is measured from `CNETMsg_Tick` messages.
//! - **match clock**: `(net_tick - m_nTotalPausedTicks) * tick_interval - m_flGameStartTime`,
//!   i.e. seconds since the in-game clock showed 0:00, excluding pauses. Verified against the
//!   official match metadata (`death_details[].game_time_s`).
//!
//! # Player slot
//!
//! [`PlayerInfo::slot`] is the engine *client slot* (`CPlayerSlot`): `controller entity index - 1`.
//! Player controllers always occupy entity indices `1..=MAX_PLAYERS`, and the `userinfo` string
//! table (keyed by client slot) has e.g. `SourceTV` at entry 13 while its controller is entity 14.
//! Note that this is *not* Deadlock's lobby slot (`m_unLobbyPlayerSlot`, also reported as
//! `player_slot` by the match-metadata API); that one is exposed as
//! [`PlayerInfo::lobby_player_slot`].

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::{Path, PathBuf};

use haste::demofile::{DemoFile, DemoHeaderError};
use haste::entities::{DeltaHeader, Entity, ehandle_to_index, fkey_from_path, is_ehandle_valid};
use haste::fieldvalue::FieldValue;
use haste::fxhash;
use haste::parser::{Context, Parser, ParserError, Visitor};
use haste::valveprotos::common::{CnetMsgTick, NetMessages};
use haste::valveprotos::deadlock::{CCitadelUserMsgHeroKilled, CitadelUserMessageIds};
use prost::Message;
use serde::Serialize;

#[derive(Debug, thiserror::Error)]
pub enum DemoInfoError {
    #[error("cannot open {path}")]
    Open { path: PathBuf, source: std::io::Error },
    #[error("invalid demo header")]
    Header(#[from] DemoHeaderError),
    #[error("demo parsing failed: {0:#}")]
    Parse(ParserError<core::convert::Infallible>),
    #[error("demo has no tick interval (no CSVCMsg_ServerInfo)")]
    NoTickInterval,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DemoInfo {
    /// Ticks per second (`1 / tick_interval` from `CSVCMsg_ServerInfo`; 64 for Deadlock).
    pub tick_rate: f32,
    /// Demo length in demo ticks (`CDemoFileInfo.playback_ticks`, falls back to the last tick).
    pub total_ticks: u32,
    /// `net_tick - demo_tick`.
    pub net_tick_offset: i32,
    /// `m_pGameRules.m_flGameStartTime` (server time in seconds).
    pub game_start_time: Option<f32>,
    /// `(demo_tick, m_nTotalPausedTicks)` whenever the paused tick total changed.
    pub paused_ticks: Vec<(u32, i32)>,
    pub players: Vec<PlayerInfo>,
    pub kills: Vec<KillInfo>,
    /// Hero positions over time, one track per player. Large; not serialized.
    #[serde(skip)]
    pub tracks: Vec<Track>,
}

/// World positions (hero pawn origin, at the feet) of one player, sampled whenever they changed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Track {
    pub slot: i32,
    /// `(demo_tick, [x, y, z])`, ordered by tick.
    pub samples: Vec<(u32, [f32; 3])>,
    /// `(died, respawned)` demo ticks; `respawned` is `u32::MAX` if the player stayed dead.
    pub deaths: Vec<(u32, u32)>,
}

impl Track {
    /// Position at a (fractional) demo tick, linearly interpolated between samples. While the
    /// player is dead this is where they died (the corpse ragdolls and the pawn is moved away).
    #[must_use]
    pub fn position_at(&self, tick: f64) -> Option<[f32; 3]> {
        let death = self.deaths.iter().find(|&&(died, respawned)| f64::from(died) <= tick && tick < f64::from(respawned));
        match death {
            Some(&(died, _)) => self.raw_position_at(f64::from(died)),
            None => self.raw_position_at(tick),
        }
    }

    fn raw_position_at(&self, tick: f64) -> Option<[f32; 3]> {
        let i = self.samples.partition_point(|&(t, _)| f64::from(t) <= tick);
        let after = self.samples.get(i);
        let before = i.checked_sub(1).and_then(|i| self.samples.get(i));
        match (before, after) {
            (Some(&(t0, p0)), Some(&(t1, p1))) if t1 > t0 => {
                #[expect(clippy::cast_possible_truncation, reason = "interpolation factor in 0..=1")]
                let f = ((tick - f64::from(t0)) / f64::from(t1 - t0)) as f32;
                Some([p0[0] + (p1[0] - p0[0]) * f, p0[1] + (p1[1] - p0[1]) * f, p0[2] + (p1[2] - p0[2]) * f])
            }
            (Some(&(_, p)), _) | (None, Some(&(_, p))) => Some(p),
            (None, None) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlayerInfo {
    /// Engine client slot (`CPlayerSlot`) = `controller_entity_index - 1`. Note that the console
    /// command `spec_player` takes the controller entity index, not this slot.
    pub slot: i32,
    pub controller_entity_index: i32,
    /// Entity index of the player's hero pawn (`CCitadelPlayerController.m_hHeroPawn`), last
    /// valid value seen.
    pub pawn_entity_index: Option<i32>,
    pub name: String,
    pub steam_id64: u64,
    /// `SteamID3` account id (`steam_id64 - 76561197960265728`).
    pub account_id: u32,
    pub hero_id: u32,
    /// 2 = Amber (Hidden King), 3 = Sapphire (Archmother).
    pub team: u8,
    /// Deadlock lobby slot (`m_unLobbyPlayerSlot`); matches `player_slot` in match metadata.
    pub lobby_player_slot: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KillInfo {
    /// Demo tick of the `CCitadelUserMsg_HeroKilled` message.
    pub tick: u32,
    /// Match clock in seconds at the kill.
    pub game_time_s: f32,
    pub victim_slot: i32,
    /// Slot of the credited hero: the attacker if it is a hero pawn, otherwise the message's
    /// "scorer" (e.g. a trooper/tower got the last hit, the scorer is the hero who gets credit).
    /// `None` if no hero gets credit (pure neutral/objective death).
    pub attacker_slot: Option<i32>,
}

const STEAM_ID64_BASE: u64 = 76_561_197_960_265_728;
const TEAM_AMBER: u8 = 2;
const TEAM_SAPPHIRE: u8 = 3;

const CLASS_CONTROLLER: u64 = fxhash::hash_bytes(b"CCitadelPlayerController");
const CLASS_GAME_RULES: u64 = fxhash::hash_bytes(b"CCitadelGameRulesProxy");
const CLASS_PAWN: u64 = fxhash::hash_bytes(b"CCitadelPlayerPawn");

const F_CELL_X: u64 = fkey_from_path(&["CBodyComponent", "m_cellX"]);
const F_CELL_Y: u64 = fkey_from_path(&["CBodyComponent", "m_cellY"]);
const F_CELL_Z: u64 = fkey_from_path(&["CBodyComponent", "m_cellZ"]);
const F_VEC_X: u64 = fkey_from_path(&["CBodyComponent", "m_vecX"]);
const F_VEC_Y: u64 = fkey_from_path(&["CBodyComponent", "m_vecY"]);
const F_VEC_Z: u64 = fkey_from_path(&["CBodyComponent", "m_vecZ"]);
const F_LIFE_STATE: u64 = fxhash::hash_bytes(b"m_lifeState");
/// `m_lifeState` value of a living entity.
const LIFE_ALIVE: u8 = 0;

const F_PLAYER_NAME: u64 = fxhash::hash_bytes(b"m_iszPlayerName");
const F_STEAM_ID: u64 = fxhash::hash_bytes(b"m_steamID");
const F_TEAM: u64 = fxhash::hash_bytes(b"m_iTeamNum");
const F_HERO_PAWN: u64 = fxhash::hash_bytes(b"m_hHeroPawn");
const F_LOBBY_SLOT: u64 = fxhash::hash_bytes(b"m_unLobbyPlayerSlot");
const F_HERO_ID: u64 = fkey_from_path(&["m_PlayerDataGlobal", "m_nHeroID"]);

const F_GAME_START_TIME: u64 = fkey_from_path(&["m_pGameRules", "m_flGameStartTime"]);
const F_TOTAL_PAUSED_TICKS: u64 = fkey_from_path(&["m_pGameRules", "m_nTotalPausedTicks"]);

/// Demo ticks are never negative once the first real packet arrived.
fn demo_tick(ctx: &Context) -> u32 {
    u32::try_from(ctx.tick()).unwrap_or(0)
}

#[derive(Default)]
struct DemoInfoVisitor {
    tick_interval: f32,
    last_tick: u32,
    /// `net_tick - demo_tick`, from the latest `CNETMsg_Tick`.
    net_tick_offset: Option<i32>,
    game_start_time: Option<f32>,
    total_paused_ticks: i32,
    paused_ticks: Vec<(u32, i32)>,
    /// keyed by controller entity index; kept after the controller is deleted.
    players: BTreeMap<i32, PlayerInfo>,
    kills: Vec<KillInfo>,
    /// keyed by player slot
    tracks: BTreeMap<i32, Track>,
}

impl DemoInfoVisitor {
    fn update_controller(&mut self, entity: &Entity) {
        let index = entity.index();
        let player = self.players.entry(index).or_insert_with(|| PlayerInfo {
            slot: index - 1,
            controller_entity_index: index,
            pawn_entity_index: None,
            name: String::new(),
            steam_id64: 0,
            account_id: 0,
            hero_id: 0,
            team: 0,
            lobby_player_slot: None,
        });

        if let Some(FieldValue::String(bytes)) = entity.get_field_value(&F_PLAYER_NAME)
            && player.name.as_bytes() != &bytes[..]
        {
            player.name = String::from_utf8_lossy(bytes).into_owned();
        }
        if let Some(steam_id) = entity.get_value::<u64>(&F_STEAM_ID)
            && steam_id != 0
        {
            player.steam_id64 = steam_id;
            player.account_id = u32::try_from(steam_id.saturating_sub(STEAM_ID64_BASE)).unwrap_or(0);
        }
        if let Some(team) = entity.get_value::<u8>(&F_TEAM) {
            player.team = team;
        }
        if let Some(hero_id) = entity.get_value::<u32>(&F_HERO_ID)
            && hero_id != 0
        {
            player.hero_id = hero_id;
        }
        if let Some(handle) = entity.get_value::<u32>(&F_HERO_PAWN)
            && is_ehandle_valid(handle)
        {
            player.pawn_entity_index = Some(ehandle_to_index(handle));
        }
        if let Some(slot) = entity.get_value::<u32>(&F_LOBBY_SLOT) {
            player.lobby_player_slot = Some(slot);
        }
    }

    /// Resolve a hero pawn entity index to the owning player's slot via the controllers' current
    /// `m_hHeroPawn`.
    fn slot_for_pawn(&self, pawn_index: i32) -> Option<i32> {
        if pawn_index < 0 {
            return None;
        }
        self.players.values().find(|p| p.pawn_entity_index == Some(pawn_index)).map(|p| p.slot)
    }

    fn record_position(&mut self, ctx: &Context, pawn: &Entity) {
        let Some(slot) = self.slot_for_pawn(pawn.index()) else { return };
        let coord = |cell: &u64, vec: &u64| Some(ctx.deadlock_coord_from_cell(pawn.get_value(cell)?, pawn.get_value(vec)?));
        let (Some(px), Some(py), Some(pz)) = (coord(&F_CELL_X, &F_VEC_X), coord(&F_CELL_Y, &F_VEC_Y), coord(&F_CELL_Z, &F_VEC_Z)) else {
            return;
        };
        let pos = [px, py, pz];
        let tick = demo_tick(ctx);
        let track = self.tracks.entry(slot).or_insert_with(|| Track { slot, samples: Vec::new(), deaths: Vec::new() });
        if let Some(state) = pawn.get_value::<u8>(&F_LIFE_STATE) {
            let dead = state != LIFE_ALIVE;
            match track.deaths.last_mut() {
                Some((_, respawned)) if *respawned == u32::MAX && !dead => *respawned = tick,
                Some((_, respawned)) if *respawned == u32::MAX => {}
                _ if dead => track.deaths.push((tick, u32::MAX)),
                _ => {}
            }
        }
        match track.samples.last_mut() {
            Some((last_tick, last)) if *last_tick == tick => *last = pos,
            Some((_, last)) if unchanged(last, &pos) => {}
            _ => track.samples.push((tick, pos)),
        }
    }
}

/// Positions are copied from the network state; exact equality means "not updated".
#[expect(clippy::float_cmp, reason = "exact comparison of unmodified network values")]
fn unchanged(a: &[f32; 3], b: &[f32; 3]) -> bool {
    a == b
}

#[expect(clippy::cast_precision_loss, reason = "tick counts are far below f32's exact integer range")]
fn ticks_to_seconds(ticks: i64, tick_interval: f32) -> f32 {
    ticks as f32 * tick_interval
}

impl Visitor for DemoInfoVisitor {
    type Error = core::convert::Infallible;

    // only materialize the two classes we read; everything else is skip-decoded.
    fn should_track_entity(&self, serializer_name_hash: u64) -> bool {
        matches!(serializer_name_hash, CLASS_CONTROLLER | CLASS_GAME_RULES | CLASS_PAWN)
    }

    fn on_entity(&mut self, ctx: &Context, delta_header: DeltaHeader, entity: &Entity) -> Result<(), Self::Error> {
        if delta_header == DeltaHeader::DELETE || delta_header == DeltaHeader::LEAVE {
            return Ok(());
        }
        if entity.serializer_name_heq(CLASS_CONTROLLER) {
            self.update_controller(entity);
        } else if entity.serializer_name_heq(CLASS_PAWN) {
            self.record_position(ctx, entity);
        } else if entity.serializer_name_heq(CLASS_GAME_RULES) {
            if let Some(start) = entity.get_value::<f32>(&F_GAME_START_TIME)
                && start > 0.0
            {
                self.game_start_time = Some(start);
            }
            if let Some(paused) = entity.get_value::<i32>(&F_TOTAL_PAUSED_TICKS)
                && paused != self.total_paused_ticks
            {
                self.total_paused_ticks = paused;
                self.paused_ticks.push((demo_tick(ctx), paused));
            }
        }
        Ok(())
    }

    fn on_packet(&mut self, ctx: &Context, packet_type: u32, data: &[u8]) -> Result<(), Self::Error> {
        if packet_type == NetMessages::NetTick as u32 {
            if ctx.tick() >= 0
                && let Ok(msg) = CnetMsgTick::decode(data)
                && let Some(net_tick) = msg.tick
                && let Ok(net_tick) = i32::try_from(net_tick)
            {
                self.net_tick_offset = Some(net_tick - ctx.tick());
            }
        } else if packet_type == CitadelUserMessageIds::KEUserMsgHeroKilled as u32
            && let Ok(msg) = CCitadelUserMsgHeroKilled::decode(data)
        {
            // entindex_* refer to CCitadelPlayerPawn entities (or other entities for
            // non-hero attackers such as troopers / towers).
            let Some(victim_slot) = self.slot_for_pawn(msg.entindex_victim()) else {
                return Ok(());
            };
            let attacker_slot = self.slot_for_pawn(msg.entindex_attacker()).or_else(|| self.slot_for_pawn(msg.entindex_scorer()));
            let tick = demo_tick(ctx);
            // the match clock is filled in once the clock's parameters are known
            self.kills.push(KillInfo { tick, game_time_s: 0.0, victim_slot, attacker_slot });
        }
        Ok(())
    }

    fn on_tick_end(&mut self, ctx: &Context) -> Result<(), Self::Error> {
        self.tick_interval = ctx.tick_interval();
        self.last_tick = self.last_tick.max(demo_tick(ctx));
        Ok(())
    }
}

/// Parse a Deadlock demo file and extract [`DemoInfo`].
pub fn parse_demo_info(path: &Path) -> Result<DemoInfo, DemoInfoError> {
    let file = File::open(path).map_err(|source| DemoInfoError::Open { path: path.to_owned(), source })?;
    parse_demo_info_from(BufReader::with_capacity(1 << 20, file))
}

/// [`parse_demo_info`] for an uncompressed demo from any seekable reader (e.g. one in memory).
pub fn parse_demo_info_from<R: Read + Seek>(reader: R) -> Result<DemoInfo, DemoInfoError> {
    let mut demo_file = DemoFile::start_reading(reader)?;
    let playback_ticks = demo_file.file_info().ok().and_then(|fi| fi.playback_ticks).and_then(|t| u32::try_from(t).ok()).filter(|&t| t > 0);

    let mut parser = Parser::from_stream_with_visitor(demo_file, DemoInfoVisitor::default())?;
    parser.run_to_end().map_err(DemoInfoError::Parse)?;
    let v = parser.into_visitor();
    if v.tick_interval <= 0.0 {
        return Err(DemoInfoError::NoTickInterval);
    }

    let players = v.players.into_values().filter(|p| matches!(p.team, TEAM_AMBER | TEAM_SAPPHIRE)).collect();

    let mut info = DemoInfo {
        tick_rate: 1.0 / v.tick_interval,
        total_ticks: playback_ticks.unwrap_or(v.last_tick),
        net_tick_offset: v.net_tick_offset.unwrap_or(0),
        game_start_time: v.game_start_time,
        paused_ticks: v.paused_ticks,
        players,
        kills: v.kills,
        tracks: v.tracks.into_values().collect(),
    };
    let clock: Vec<f32> = info.kills.iter().map(|k| info.game_time_at(k.tick).unwrap_or(0.0)).collect();
    for (kill, game_time_s) in info.kills.iter_mut().zip(clock) {
        kill.game_time_s = game_time_s;
    }
    Ok(info)
}

impl DemoInfo {
    fn paused_at(&self, demo_tick: u32) -> i32 {
        let i = self.paused_ticks.partition_point(|&(t, _)| t <= demo_tick);
        i.checked_sub(1).and_then(|i| self.paused_ticks.get(i)).map_or(0, |&(_, paused)| paused)
    }

    /// Match clock (seconds) at a demo tick; frozen while the game is paused.
    #[must_use]
    pub fn game_time_at(&self, demo_tick: u32) -> Option<f32> {
        let start = self.game_start_time?;
        let net = i64::from(demo_tick) + i64::from(self.net_tick_offset) - i64::from(self.paused_at(demo_tick));
        Some(ticks_to_seconds(net, 1.0 / self.tick_rate) - start)
    }

    /// First demo tick at which the match clock reaches `game_time_s`.
    #[must_use]
    pub fn tick_at_game_time(&self, game_time_s: f32) -> Option<u32> {
        self.game_time_at(0)?;
        let (mut lo, mut hi) = (0u32, self.total_ticks);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.game_time_at(mid)? < game_time_s {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Some(lo)
    }

    /// Position track of the player with the given engine slot.
    #[must_use]
    pub fn track(&self, slot: i32) -> Option<&Track> {
        self.tracks.iter().find(|t| t.slot == slot)
    }

    /// The player with the given engine slot.
    #[must_use]
    pub fn player(&self, slot: i32) -> Option<&PlayerInfo> {
        self.players.iter().find(|p| p.slot == slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(paused_ticks: Vec<(u32, i32)>) -> DemoInfo {
        DemoInfo {
            tick_rate: 64.0,
            total_ticks: 100_000,
            net_tick_offset: 4269,
            game_start_time: Some(66.734_375),
            paused_ticks,
            players: vec![],
            kills: vec![],
            tracks: vec![],
        }
    }

    #[test]
    fn track_interpolates() {
        let t = Track { slot: 0, samples: vec![(10, [0.0, 0.0, 0.0]), (20, [10.0, -10.0, 4.0])], deaths: vec![] };
        assert_eq!(t.position_at(15.0), Some([5.0, -5.0, 2.0]));
        assert_eq!(t.position_at(0.0), Some([0.0, 0.0, 0.0]));
        assert_eq!(t.position_at(99.0), Some([10.0, -10.0, 4.0]));
        assert_eq!(Track::default().position_at(1.0), None);
        let dead = Track { deaths: vec![(12, 18)], ..t };
        assert_eq!(dead.position_at(15.0), Some([2.0, -2.0, 0.8]));
        assert_eq!(dead.position_at(19.0), Some([9.0, -9.0, 3.6]));
    }

    #[test]
    fn clock_round_trips() {
        let i = info(vec![]);
        let tick = i.tick_at_game_time(106.8).unwrap();
        assert_eq!(tick, 6838);
        assert!((i.game_time_at(tick).unwrap() - 106.8).abs() < 1.0 / 64.0);
    }

    #[test]
    fn clock_freezes_during_pauses() {
        // 640 ticks (10 s) paused, recorded at demo tick 10_000
        let i = info(vec![(10_000, 640)]);
        let before = i.game_time_at(9_999).unwrap();
        let after = i.game_time_at(10_000).unwrap();
        assert!(after < before);
        let t = i.tick_at_game_time(200.0).unwrap();
        assert_eq!(t, info(vec![]).tick_at_game_time(200.0).unwrap() + 640);
    }
}
