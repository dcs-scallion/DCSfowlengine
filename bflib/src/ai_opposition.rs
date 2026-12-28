/*
AI opposition: ambient BARCAP (rare offense) + reactive scramble vs players.
AI never counts as threat — no cascade that drains warehouses.
Persisted with the campaign so waves / budgets survive round restart.
*/

use crate::{
    Context,
    db::{Db, ai_air, group::DeployKind},
    spawnctx::SpawnCtx,
};
use anyhow::Result;
use bfprotocols::{
    cfg::{
        AiOppositionCfg, AiPlaneKind, AmbientAiSkill, AmbientHubKind, AmbientMissionCfg,
        AmbientMissionKind, UnitTag,
    },
    db::{group::GroupId, objective::ObjectiveId},
    perf::PerfInner,
};
use chrono::{DateTime, Duration, Utc};
use compact_str::format_compact;
use dcso3::{MizLua, Vector2, coalition::Side};
use log::{debug, info, warn};
use rand::Rng;
use serde_derive::{Deserialize, Serialize};
use smallvec::SmallVec;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum WaveKind {
    Ambient,
    Reactive,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Wave {
    gid: GroupId,
    side: Side,
    kind: WaveKind,
    offense: bool,
    rotary: bool,
    launched_at: DateTime<Utc>,
    hub: Option<ObjectiveId>,
    /// Last reactive mark retarget (player centroid chase).
    #[serde(default)]
    last_mark_retarget: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AiOppositionState {
    waves: Vec<Wave>,
    last_ambient_check: Option<DateTime<Utc>>,
    /// Side → last ambient offense launch.
    last_offense_at: Vec<(Side, DateTime<Utc>)>,
    /// (side, rotary, hold_until) — deferred reactive answer.
    reactive_hold_until: Vec<(Side, bool, DateTime<Utc>)>,
    /// Side → reactive respawn cooldown end.
    reactive_cooldown_until: Vec<(Side, DateTime<Utc>)>,
    /// Recent launches for sortie budgets: (side, ambient, offense, when).
    sortie_log: Vec<(Side, bool, bool, DateTime<Utc>)>,
}

fn cfg_on(db: &Db) -> Option<&AiOppositionCfg> {
    db.ephemeral
        .cfg
        .ai_opposition
        .as_ref()
        .filter(|c| c.enabled)
}

fn enemy_of(side: Side) -> Option<Side> {
    match side {
        Side::Blue => Some(Side::Red),
        Side::Red => Some(Side::Blue),
        Side::Neutral => None,
    }
}

fn prune_sorties(state: &mut AiOppositionState, now: DateTime<Utc>) {
    let hour_ago = now - Duration::hours(1);
    state.sortie_log.retain(|(_, _, _, t)| *t > hour_ago);
}

fn count_sorties(
    state: &AiOppositionState,
    side: Side,
    ambient: bool,
    offense_only: bool,
) -> u32 {
    state
        .sortie_log
        .iter()
        .filter(|(s, a, off, _)| {
            *s == side && *a == ambient && (!offense_only || *off)
        })
        .count() as u32
}

fn count_active(state: &AiOppositionState, side: Side, kind: WaveKind) -> u32 {
    state
        .waves
        .iter()
        .filter(|w| w.side == side && w.kind == kind)
        .count() as u32
}

fn last_offense(state: &AiOppositionState, side: Side) -> Option<DateTime<Utc>> {
    state
        .last_offense_at
        .iter()
        .find(|(s, _)| *s == side)
        .map(|(_, t)| *t)
}

fn set_last_offense(state: &mut AiOppositionState, side: Side, when: DateTime<Utc>) {
    if let Some((_, t)) = state.last_offense_at.iter_mut().find(|(s, _)| *s == side) {
        *t = when;
    } else {
        state.last_offense_at.push((side, when));
    }
}

fn reactive_cooldown(state: &AiOppositionState, side: Side) -> Option<DateTime<Utc>> {
    state
        .reactive_cooldown_until
        .iter()
        .find(|(s, _)| *s == side)
        .map(|(_, t)| *t)
}

fn set_reactive_cooldown(state: &mut AiOppositionState, side: Side, until: DateTime<Utc>) {
    if let Some((_, t)) = state
        .reactive_cooldown_until
        .iter_mut()
        .find(|(s, _)| *s == side)
    {
        *t = until;
    } else {
        state.reactive_cooldown_until.push((side, until));
    }
}

fn reactive_hold(state: &AiOppositionState, side: Side, rotary: bool) -> Option<DateTime<Utc>> {
    state
        .reactive_hold_until
        .iter()
        .find(|(s, r, _)| *s == side && *r == rotary)
        .map(|(_, _, t)| *t)
}

fn set_reactive_hold(state: &mut AiOppositionState, side: Side, rotary: bool, until: DateTime<Utc>) {
    if let Some((_, _, t)) = state
        .reactive_hold_until
        .iter_mut()
        .find(|(s, r, _)| *s == side && *r == rotary)
    {
        *t = until;
    } else {
        state.reactive_hold_until.push((side, rotary, until));
    }
}

fn clear_reactive_hold(state: &mut AiOppositionState, side: Side, rotary: bool) {
    state
        .reactive_hold_until
        .retain(|(s, r, _)| !(*s == side && *r == rotary));
}

fn sweep_dead_waves(db: &mut Db, now: DateTime<Utc>) -> bool {
    let status: SmallVec<[(GroupId, bool, WaveKind, Side); 16]> = db
        .persisted
        .ai_opposition
        .waves
        .iter()
        .map(|w| {
            let alive = db
                .group_health(&w.gid)
                .map(|(alive, _)| alive > 0)
                .unwrap_or(false);
            let still_action = db.persisted.groups.get(&w.gid).is_some_and(|g| {
                matches!(&g.origin, DeployKind::Action { .. })
            });
            (w.gid, alive && still_action, w.kind, w.side)
        })
        .collect();
    let mut ended: SmallVec<[Side; 4]> = SmallVec::new();
    let before = db.persisted.ai_opposition.waves.len();
    db.persisted.ai_opposition.waves.retain(|w| {
        let keep = status
            .iter()
            .find(|(gid, _, _, _)| *gid == w.gid)
            .map(|(_, keep, _, _)| *keep)
            .unwrap_or(false);
        if !keep && w.kind == WaveKind::Reactive {
            ended.push(w.side);
        }
        keep
    });
    let mut dirty = db.persisted.ai_opposition.waves.len() != before;
    let cooldown = cfg_on(db).map(|c| c.reactive.respawn_cooldown_secs);
    if let Some(secs) = cooldown {
        for side in ended {
            let until = now + Duration::seconds(secs as i64);
            set_reactive_cooldown(&mut db.persisted.ai_opposition, side, until);
            dirty = true;
        }
    }
    dirty
}

/// Airborne players of `side` in fixed-wing or helicopter class.
fn players_airborne(db: &Db, side: Side, rotary: bool) -> (usize, Vec<Vector2>) {
    let mut n = 0usize;
    let mut pos = Vec::new();
    for (_, p, inst) in db.instanced_players() {
        if p.side != side || !inst.in_air {
            continue;
        }
        let ok = db
            .ephemeral
            .cfg
            .unit_classification
            .get(&inst.typ)
            .map(|t| {
                if rotary {
                    t.contains(UnitTag::Helicopter)
                } else {
                    t.contains(UnitTag::Aircraft) && !t.contains(UnitTag::Helicopter)
                }
            })
            .unwrap_or(!rotary);
        if ok {
            n += 1;
            pos.push(Vector2::new(inst.position.p.x, inst.position.p.z));
        }
    }
    (n, pos)
}

fn centroid(pts: &[Vector2]) -> Option<Vector2> {
    if pts.is_empty() {
        return None;
    }
    let mut x = 0.;
    let mut y = 0.;
    for p in pts {
        x += p.x;
        y += p.y;
    }
    let n = pts.len() as f64;
    Some(Vector2::new(x / n, y / n))
}

/// Friendly OAB / OLO / OFO zone centers (opposition-suitable ground hubs).
fn hub_positions(db: &Db, side: Side) -> Vec<Vector2> {
    let mut pts = Vec::new();
    for (_, obj) in db.persisted.objectives.into_iter() {
        if obj.owner != side {
            continue;
        }
        if obj.is_airbase()
            || obj.is_logistics()
            || matches!(obj.kind(), bfprotocols::db::objective::ObjectiveKind::Fob)
        {
            pts.push(obj.zone().pos());
        }
    }
    pts
}

const WP_OFFSET_MIN_M: f64 = 5_000.;
const WP_OFFSET_MAX_M: f64 = 20_000.;

/// Offense (CAS / strike / SEAD): enemy hubs only this close to nearest friendly hub.
const OFFENSE_MAX_HUB_DIST_FROM_FRIENDLY_M: f64 = 90_000.;

/// Ambient BARCAP marks (land + navy) must stay this far apart (same side).
const BARCAP_MARK_MIN_SEP_M: f64 = 100_000.;
const BARCAP_MARK_PICK_TRIES: usize = 12;

/// Reactive chase: refresh attack/orbit mark toward live enemy players.
const REACTIVE_RETARGET_INTERVAL_SECS: i64 = 300;
/// Skip re-push unless the threat centroid moved at least this far (m).
const REACTIVE_RETARGET_MIN_MOVE_M: f64 = 6_000.;

fn min_dist_to_any(from: Vector2, others: &[Vector2]) -> f64 {
    others
        .iter()
        .map(|p| (from - p).magnitude())
        .min_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
        .unwrap_or(f64::INFINITY)
}

/// CAP marks of live ambient BARCAP / NavyBarcap waves (same side).
fn active_ambient_barcap_marks(db: &Db, side: Side) -> Vec<Vector2> {
    let mut out = Vec::new();
    for w in &db.persisted.ai_opposition.waves {
        if w.side != side || w.kind != WaveKind::Ambient || w.offense {
            continue;
        }
        let Some(group) = db.persisted.groups.get(&w.gid) else {
            continue;
        };
        let DeployKind::Action { ai_air, .. } = &group.origin else {
            continue;
        };
        let pos = ai_air.active_mission.pos;
        if pos != Vector2::default() {
            out.push(pos);
        }
    }
    out
}

fn barcap_mark_separated(pos: Vector2, marks: &[Vector2]) -> bool {
    marks
        .iter()
        .all(|m| (pos - m).magnitude() >= BARCAP_MARK_MIN_SEP_M)
}

fn nearest_hub(from: Vector2, hubs: &[Vector2]) -> Option<Vector2> {
    hubs.iter()
        .copied()
        .min_by(|a, b| {
            let da = (a - from).magnitude_squared();
            let db = (b - from).magnitude_squared();
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        })
}

/// From `from` toward `toward`, random 5–20 km (not over the origin zone).
fn offset_toward(from: Vector2, toward: Vector2) -> Vector2 {
    let mut rng = rand::thread_rng();
    let delta = toward - from;
    let dir = if delta.magnitude_squared() > 1. {
        delta.normalize()
    } else {
        let a = rng.gen_range(0.0..(std::f64::consts::TAU));
        Vector2::new(a.cos(), a.sin())
    };
    let dist = rng.gen_range(WP_OFFSET_MIN_M..=WP_OFFSET_MAX_M);
    from + dir * dist
}

/// Friendly OAB/OLO/OFO within the front belt (same 90 km gate as offense).
fn friendly_hubs_near_front(db: &Db, side: Side) -> Vec<Vector2> {
    let friend = hub_positions(db, side);
    let enemy = enemy_of(side)
        .map(|e| hub_positions(db, e))
        .unwrap_or_default();
    if friend.is_empty() || enemy.is_empty() {
        return Vec::new();
    }
    friend
        .into_iter()
        .filter(|fh| min_dist_to_any(*fh, &enemy) <= OFFENSE_MAX_HUB_DIST_FROM_FRIENDLY_M)
        .collect()
}

/// Random friendly front-belt hub, then 5–20 km toward the nearest enemy base.
/// Retries until ≥100 km from other ambient BARCAP marks (same side).
fn pick_barcap_pos(db: &Db, side: Side) -> Option<Vector2> {
    let hubs = friendly_hubs_near_front(db, side);
    if hubs.is_empty() {
        debug!(
            "ai_opposition barcap: {side:?} no friendly hubs within {:.0} km of enemy front",
            OFFENSE_MAX_HUB_DIST_FROM_FRIENDLY_M / 1_000.
        );
        return None;
    }
    let marks = active_ambient_barcap_marks(db, side);
    let enemy_hubs = enemy_of(side)
        .map(|e| hub_positions(db, e))
        .unwrap_or_default();
    let mut rng = rand::thread_rng();
    for _ in 0..BARCAP_MARK_PICK_TRIES {
        let hub = hubs[rng.gen_range(0..hubs.len())];
        let toward = nearest_hub(hub, &enemy_hubs).unwrap_or(hub);
        let pos = offset_toward(hub, toward);
        if barcap_mark_separated(pos, &marks) {
            return Some(pos);
        }
    }
    debug!(
        "ai_opposition barcap: {side:?} no mark ≥{:.0} km from {} active CAP(s)",
        BARCAP_MARK_MIN_SEP_M / 1_000.,
        marks.len()
    );
    None
}

const CARRIER_BARCAP_STANDOFF_M: f64 = 20_000.;

fn enemy_oab_positions(db: &Db, side: Side) -> Vec<Vector2> {
    let mut pts = Vec::new();
    for (_, obj) in db.persisted.objectives.into_iter() {
        if obj.owner != side {
            continue;
        }
        if obj.is_airbase() {
            pts.push(obj.zone().pos());
        }
    }
    pts
}

fn carrier_barcap_dir(carrier_pos: Vector2, toward: Vector2, random_azimuth: bool) -> Vector2 {
    let mut rng = rand::thread_rng();
    if random_azimuth {
        let a = rng.gen_range(0.0..(std::f64::consts::TAU));
        return Vector2::new(a.cos(), a.sin());
    }
    let delta = toward - carrier_pos;
    if delta.magnitude_squared() > 1. {
        delta.normalize()
    } else {
        let a = rng.gen_range(0.0..(std::f64::consts::TAU));
        Vector2::new(a.cos(), a.sin())
    }
}

/// Carrier BARCAP: spawn carrier + 20 km CAP mark; retry azimuths/carriers for 100 km CAP spacing.
fn pick_carrier_barcap(
    lua: MizLua,
    db: &Db,
    side: Side,
) -> Option<(ObjectiveId, Vector2)> {
    let carriers =
        ai_air::list_carrier_hubs_for_opposition(lua, db, side, AiPlaneKind::FixedWing);
    if carriers.is_empty() {
        return None;
    }
    let marks = active_ambient_barcap_marks(db, side);
    let enemy_oabs = enemy_of(side)
        .map(|e| enemy_oab_positions(db, e))
        .unwrap_or_default();
    let mut rng = rand::thread_rng();
    for attempt in 0..BARCAP_MARK_PICK_TRIES {
        let (oid, carrier_pos) = carriers[rng.gen_range(0..carriers.len())];
        let toward = nearest_hub(carrier_pos, &enemy_oabs).unwrap_or(carrier_pos);
        // First try: toward enemy OAB; later: random azimuth around the ship.
        let dir = carrier_barcap_dir(carrier_pos, toward, attempt > 0);
        let mark = carrier_pos + dir * CARRIER_BARCAP_STANDOFF_M;
        if barcap_mark_separated(mark, &marks) {
            return Some((oid, mark));
        }
    }
    debug!(
        "ai_opposition navy barcap: {side:?} no mark ≥{:.0} km from {} active CAP(s)",
        BARCAP_MARK_MIN_SEP_M / 1_000.,
        marks.len()
    );
    None
}

/// Enemy hub near the front (not deep rear), then 5–20 km stand-off toward friendly lines.
fn enemy_hubs_near_front(db: &Db, side: Side) -> Vec<Vector2> {
    let Some(enemy) = enemy_of(side) else {
        return Vec::new();
    };
    let enemy_hubs = hub_positions(db, enemy);
    let friend_hubs = hub_positions(db, side);
    if enemy_hubs.is_empty() || friend_hubs.is_empty() {
        return Vec::new();
    }
    enemy_hubs
        .into_iter()
        .filter(|eh| {
            min_dist_to_any(*eh, &friend_hubs) <= OFFENSE_MAX_HUB_DIST_FROM_FRIENDLY_M
        })
        .collect()
}

fn pick_offense_pos(db: &Db, side: Side) -> Option<Vector2> {
    let hubs = enemy_hubs_near_front(db, side);
    if hubs.is_empty() {
        debug!(
            "ai_opposition offense: {side:?} no enemy hubs within {:.0} km of friendly front belt",
            OFFENSE_MAX_HUB_DIST_FROM_FRIENDLY_M / 1_000.
        );
        return None;
    }
    let mut rng = rand::thread_rng();
    let hub = hubs[rng.gen_range(0..hubs.len())];
    let friend = hub_positions(db, side);
    let toward = nearest_hub(hub, &friend).unwrap_or(hub);
    Some(offset_toward(hub, toward))
}

fn weighted_pick(missions: &[AmbientMissionCfg]) -> Option<&AmbientMissionCfg> {
    let total: u32 = missions.iter().map(|m| m.weight.max(1)).sum();
    if total == 0 || missions.is_empty() {
        return None;
    }
    let mut rng = rand::thread_rng();
    let mut roll = rng.gen_range(0..total);
    for m in missions {
        let w = m.weight.max(1);
        if roll < w {
            return Some(m);
        }
        roll -= w;
    }
    missions.last()
}

fn launch(
    ctx: &mut Context,
    lua: MizLua,
    perf: &mut PerfInner,
    side: Side,
    action: &str,
    pos: Vector2,
    duration: u32,
    kind: WaveKind,
    offense: bool,
    rotary: bool,
    now: DateTime<Utc>,
    hub_mode: ai_air::HubSelectMode,
    prefer_hub: Option<ObjectiveId>,
    ai_skill: AmbientAiSkill,
) -> Result<()> {
    let spctx = SpawnCtx::new(lua)?;
    let gid = ctx.db.start_opposition_action(
        perf,
        &spctx,
        &ctx.idx,
        side,
        action,
        pos,
        duration,
        hub_mode,
        prefer_hub,
        Some(ai_skill.as_dcs()),
    )?;
    let hub = ctx.db.persisted.groups.get(&gid).and_then(|g| match &g.origin {
        DeployKind::Action { origin, .. } => *origin,
        _ => None,
    });
    let state = &mut ctx.db.persisted.ai_opposition;
    state.waves.push(Wave {
        gid,
        side,
        kind,
        offense,
        rotary,
        launched_at: now,
        hub,
        last_mark_retarget: None,
    });
    state.sortie_log.push((
        side,
        kind == WaveKind::Ambient,
        offense,
        now,
    ));
    ctx.db.ephemeral.dirty();
    Ok(())
}

fn tick_ambient(ctx: &mut Context, lua: MizLua, perf: &mut PerfInner, now: DateTime<Utc>) {
    let Some(cfg) = cfg_on(&ctx.db).map(|c| c.clone()) else {
        return;
    };
    if !cfg.ambient.enabled || cfg.ambient.missions.is_empty() {
        return;
    }
    let interval = Duration::seconds(cfg.ambient.check_interval_secs.max(30) as i64);
    {
        let state = &ctx.db.persisted.ai_opposition;
        if state
            .last_ambient_check
            .is_some_and(|t| now - t < interval)
        {
            return;
        }
    }
    {
        let state = &mut ctx.db.persisted.ai_opposition;
        state.last_ambient_check = Some(now);
        prune_sorties(state, now);
        ctx.db.ephemeral.dirty();
    }

    for side in [Side::Blue, Side::Red] {
        {
            let state = &ctx.db.persisted.ai_opposition;
            if count_active(state, side, WaveKind::Ambient) >= cfg.ambient.max_concurrent_per_side
            {
                continue;
            }
            if count_sorties(state, side, true, false) >= cfg.ambient.max_sorties_per_hour_per_side
            {
                debug!("ai_opposition ambient: {side:?} sortie budget spent");
                continue;
            }
        }
        let Some(mission) = weighted_pick(&cfg.ambient.missions) else {
            continue;
        };
        let offense = mission.kind.is_offense();
        if offense {
            let state = &ctx.db.persisted.ai_opposition;
            if count_sorties(state, side, true, true) >= cfg.ambient.max_offense_per_hour_per_side
            {
                continue;
            }
            if last_offense(state, side).is_some_and(|t| {
                now - t < Duration::seconds(cfg.ambient.offense_cooldown_secs as i64)
            }) {
                continue;
            }
        }
        let carrier_barcap = mission.kind.is_carrier_barcap()
            || (!offense
                && matches!(mission.kind, AmbientMissionKind::Barcap)
                && matches!(mission.hub, AmbientHubKind::Carrier));
        let (pos, prefer_hub, hub_mode) = if carrier_barcap {
            match pick_carrier_barcap(lua, &ctx.db, side) {
                Some((oid, mark)) => (
                    mark,
                    Some(oid),
                    ai_air::HubSelectMode::OppositionCarrierSpawn,
                ),
                None => {
                    debug!(
                        "ai_opposition ambient: {side:?} no carrier hub for {:?}",
                        mission.kind
                    );
                    continue;
                }
            }
        } else {
            let pos = if offense {
                pick_offense_pos(&ctx.db, side)
            } else {
                pick_barcap_pos(&ctx.db, side)
            };
            let Some(pos) = pos else {
                debug!(
                    "ai_opposition ambient: {side:?} no target pos for {:?}",
                    mission.kind
                );
                continue;
            };
            (pos, None, ai_air::HubSelectMode::OppositionSpawn)
        };
        match launch(
            ctx,
            lua,
            perf,
            side,
            mission.action.as_str(),
            pos,
            cfg.ambient.wave_duration_secs,
            WaveKind::Ambient,
            offense,
            matches!(mission.kind, AmbientMissionKind::HeliAttack),
            now,
            hub_mode,
            prefer_hub,
            mission.skill,
        ) {
            Ok(()) => {
                info!(
                    "ai_opposition ambient: {side:?} {:?} via {} ({:?})",
                    mission.kind, mission.action, mission.hub
                );
                if offense {
                    set_last_offense(&mut ctx.db.persisted.ai_opposition, side, now);
                    ctx.db.ephemeral.dirty();
                }
            }
            Err(e) => warn!(
                "ai_opposition ambient: {side:?} {} failed: {e:#}",
                mission.action
            ),
        }
    }
}

fn tick_reactive(ctx: &mut Context, lua: MizLua, perf: &mut PerfInner, now: DateTime<Utc>, rotary: bool) {
    let Some(cfg) = cfg_on(&ctx.db).map(|c| c.clone()) else {
        return;
    };
    if !cfg.reactive.enabled {
        return;
    }
    if rotary && !cfg.reactive.helo_enabled {
        return;
    }
    if !rotary && !cfg.reactive.cap_enabled {
        return;
    }
    let action = if rotary {
        cfg.reactive.helo_action.as_str()
    } else {
        cfg.reactive.cap_action.as_str()
    };
    if action.is_empty() {
        return;
    }
    {
        let state = &mut ctx.db.persisted.ai_opposition;
        prune_sorties(state, now);
    }

    for defending in [Side::Blue, Side::Red] {
        let Some(attacking) = enemy_of(defending) else {
            continue;
        };
        {
            let state = &ctx.db.persisted.ai_opposition;
            if count_active(state, defending, WaveKind::Reactive)
                >= cfg.reactive.max_concurrent_per_side
            {
                continue;
            }
            if reactive_cooldown(state, defending).is_some_and(|t| now < t) {
                continue;
            }
            if count_sorties(state, defending, false, false)
                >= cfg.reactive.max_sorties_per_hour_per_side
            {
                continue;
            }
        }
        // Players only — AI never triggers reactive.
        let (their, their_pos) = players_airborne(&ctx.db, attacking, rotary);
        let (mine, _) = players_airborne(&ctx.db, defending, rotary);
        let threat_ok = their >= cfg.reactive.min_threat as usize;
        let balance_ok = cfg.reactive.balance_gap > 0
            && their >= mine + cfg.reactive.balance_gap as usize;
        if !threat_ok && !balance_ok {
            continue;
        }
        {
            let state = &mut ctx.db.persisted.ai_opposition;
            if let Some(until) = reactive_hold(state, defending, rotary) {
                if now < until {
                    continue;
                }
                clear_reactive_hold(state, defending, rotary);
                ctx.db.ephemeral.dirty();
            } else if cfg.reactive.probability < 1.0 {
                let mut rng = rand::thread_rng();
                if !rng.gen_bool(cfg.reactive.probability.clamp(0., 1.)) {
                    let wait = rng.gen_range(120..=480);
                    set_reactive_hold(
                        state,
                        defending,
                        rotary,
                        now + Duration::seconds(wait),
                    );
                    ctx.db.ephemeral.dirty();
                    info!(
                        "ai_opposition reactive: {defending:?} answers in {wait}s ({})",
                        if rotary { "helo" } else { "cap" }
                    );
                    continue;
                }
            }
        }
        let pos = centroid(&their_pos)
            .or_else(|| pick_barcap_pos(&ctx.db, defending))
            .unwrap_or(Vector2::new(0., 0.));
        match launch(
            ctx,
            lua,
            perf,
            defending,
            action,
            pos,
            cfg.reactive.wave_duration_secs,
            WaveKind::Reactive,
            false,
            rotary,
            now,
            ai_air::HubSelectMode::OppositionSpawn,
            None,
            if rotary {
                cfg.reactive.helo_skill
            } else {
                cfg.reactive.cap_skill
            },
        ) {
            Ok(()) => {
                let reason = if threat_ok { "threat" } else { "balance" };
                info!(
                    "ai_opposition reactive: {defending:?} {action} ({reason}, {}v{} players)",
                    mine, their
                );
                let enemy = attacking;
                ctx.db.ephemeral.msgs().panel_to_side(
                    20,
                    false,
                    enemy,
                    if rotary {
                        format_compact!("THREAT: Enemy attack helicopters scrambled!")
                    } else {
                        format_compact!("THREAT: Enemy CAP scrambled!")
                    },
                );
            }
            Err(e) => warn!("ai_opposition reactive: {defending:?} {action} failed: {e:#}"),
        }
    }
}

/// Chase mobile player threats: refresh mark every 5 min if they moved ≥6 km.
fn tick_reactive_retarget(ctx: &mut Context, lua: MizLua, now: DateTime<Utc>) {
    let Ok(spctx) = SpawnCtx::new(lua) else {
        return;
    };
    let waves: SmallVec<
        [(
            GroupId,
            Side,
            bool,
            DateTime<Utc>,
            Option<DateTime<Utc>>,
            Option<Vector2>,
        ); 8],
    > = ctx
        .db
        .persisted
        .ai_opposition
        .waves
        .iter()
        .filter(|w| w.kind == WaveKind::Reactive)
        .map(|w| {
            let mark = ctx.db.persisted.groups.get(&w.gid).and_then(|g| match &g.origin {
                DeployKind::Action { ai_air, .. } => Some(ai_air.active_mission.pos),
                _ => None,
            });
            (
                w.gid,
                w.side,
                w.rotary,
                w.launched_at,
                w.last_mark_retarget,
                mark,
            )
        })
        .collect();

    for (gid, side, rotary, launched_at, last, old_mark) in waves {
        let since = last.unwrap_or(launched_at);
        if now - since < Duration::seconds(REACTIVE_RETARGET_INTERVAL_SECS) {
            continue;
        }
        let Some(attacking) = enemy_of(side) else {
            continue;
        };
        let (_, their_pos) = players_airborne(&ctx.db, attacking, rotary);
        let Some(new_mark) = centroid(&their_pos) else {
            if let Some(w) = ctx
                .db
                .persisted
                .ai_opposition
                .waves
                .iter_mut()
                .find(|w| w.gid == gid)
            {
                w.last_mark_retarget = Some(now);
            }
            continue;
        };
        let moved = old_mark
            .filter(|o| *o != Vector2::default())
            .map(|o| (o - new_mark).magnitude() >= REACTIVE_RETARGET_MIN_MOVE_M)
            .unwrap_or(true);
        if !moved {
            if let Some(w) = ctx
                .db
                .persisted
                .ai_opposition
                .waves
                .iter_mut()
                .find(|w| w.gid == gid)
            {
                w.last_mark_retarget = Some(now);
            }
            continue;
        }
        match ctx.db.retarget_opposition_air_mark(&spctx, gid, new_mark) {
            Ok(()) => {
                info!(
                    "ai_opposition reactive: {side:?} {gid:?} retarget mark [{:.0},{:.0}]",
                    new_mark.x, new_mark.y
                );
                if let Some(w) = ctx
                    .db
                    .persisted
                    .ai_opposition
                    .waves
                    .iter_mut()
                    .find(|w| w.gid == gid)
                {
                    w.last_mark_retarget = Some(now);
                }
                ctx.db.ephemeral.dirty();
            }
            Err(e) => debug!("ai_opposition reactive retarget {gid:?}: {e:#}"),
        }
    }
}

/// Slow-tick entry: ambient then reactive (jets + helos).
pub fn tick(lua: MizLua, ctx: &mut Context, perf: &mut PerfInner, now: DateTime<Utc>) {
    if cfg_on(&ctx.db).is_none() {
        return;
    }
    if sweep_dead_waves(&mut ctx.db, now) {
        ctx.db.ephemeral.dirty();
    }
    tick_ambient(ctx, lua, perf, now);
    tick_reactive(ctx, lua, perf, now, false);
    tick_reactive(ctx, lua, perf, now, true);
    tick_reactive_retarget(ctx, lua, now);
}
