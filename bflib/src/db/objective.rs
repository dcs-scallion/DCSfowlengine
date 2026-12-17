/*
Copyright 2024 Eric Stokes.

This file is part of bflib.

bflib is free software: you can redistribute it and/or modify it under
the terms of the GNU Affero Public License as published by the Free
Software Foundation, either version 3 of the License, or (at your
option) any later version.

bflib is distributed in the hope that it will be useful, but WITHOUT
ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or
FITNESS FOR A PARTICULAR PURPOSE. See the GNU Affero Public License
for more details.
*/

use super::{
    Db, Map, MapM, MapS, Set, SetM,
    group::{DeployKind, SpawnedUnit},
    logistics::{Inventory, LogiStage, Warehouse},
};
use crate::{
    group, group_health, group_mut,
    landcache::LandCache,
    maybe, objective, objective_mut,
    spawnctx::{airbase_for_pad_template, Despawn, SpawnCtx, SpawnLoc},
    unit, unit_mut,
};
use anyhow::{Context, Result, anyhow, bail};
use bfprotocols::{
    cfg::{Deployable, DeployableObjective, UnitTag, Vehicle, VictoryCondition},
    db::{
        group::{GroupId, UnitId},
        objective::{ObjectiveId, ObjectiveKind},
    },
    stats::Stat,

};
use chrono::{Duration, prelude::*};
use compact_str::{format_compact, CompactString};
use core::f64;
use dcso3::{
    LuaVec2, LuaVec3, MizLua, Quad2, String, Vector2, Vector3,
    airbase::Airbase,
    azumith2d_to, centroid2d,
    coalition::Side,
    coord::Coord,
    country::Country,
    cvt_err,
    env::miz::{GroupKind, Miz, MizIndex},
    group::Group,
    land::{Land, SurfaceType},
    net::Ucid,
    object::DcsObject,
    warehouse::LiquidType,
};
use enumflags2::BitFlags;
use fxhash::{FxHashMap, FxHashSet};
use log::{debug, error, info, warn};
use mlua::{Value, prelude::*};
use serde_derive::{Deserialize, Serialize};
use smallvec::{SmallVec, smallvec};
use std::{cmp::max, str::FromStr, sync::Arc};

fn naval_carrier_pad(db: &Db, pad: &str) -> bool {
    db.ephemeral.global_pad_templates.contains(pad)
}

fn coalition_country_for_side(lua: MizLua, side: Side) -> Result<Country> {
    let miz = Miz::singleton(lua)?;
    let coa = miz.coalition(side)?;
    let countries = coa.countries()?;
    let country = countries
        .first()
        .with_context(|| format!("no countries for coalition {side:?}"))?;
    country.id()
}

/// ME template side for `get_template` (probe preferred, then other coalitions).
fn resolve_static_template_side(
    spctx: &SpawnCtx,
    idx: &MizIndex,
    template_name: &str,
    preferred: Side,
) -> Result<Side> {
    let mut order: SmallVec<[Side; 3]> = smallvec![preferred];
    for s in Side::ALL {
        if s != preferred {
            order.push(s);
        }
    }
    for s in order {
        if spctx
            .get_template_ref(idx, GroupKind::Any, s, template_name)
            .is_ok()
        {
            return Ok(s);
        }
    }
    bail!("no such template {template_name}")
}

/// Ground XZ for FARP markup / zone (persisted unit.pos can lag ME template after spawn).
pub(super) fn mobile_farp_anchor_ground2(lua: MizLua<'_>, pad_template: &str) -> Option<Vector2> {
    if let Ok(ab) = airbase_for_pad_template(lua, pad_template) {
        if ab.is_exist().unwrap_or(false) {
            if let Ok(p) = ab.get_point() {
                return Some(Vector2::new(p.0.x, p.0.z));
            }
        }
    }
    if let Ok(g) = Group::get_by_name(lua, pad_template) {
        if g.is_exist().unwrap_or(false) {
            if let Ok(u) = g.get_unit(1) {
                if let Ok(p) = u.get_point() {
                    return Some(Vector2::new(p.0.x, p.0.z));
                }
            }
        }
    }
    None
}

/// Hull / pad speed (m/s); used to pause supply arrows while a carrier is underway.
fn mobile_farp_speed_mps(lua: MizLua<'_>, pad_template: &str) -> Option<f64> {
    if let Ok(g) = Group::get_by_name(lua, pad_template) {
        if g.is_exist().unwrap_or(false) {
            if let Ok(u) = g.get_unit(1) {
                if let Ok(v) = u.get_velocity() {
                    let s = v.0.x * v.0.x + v.0.y * v.0.y + v.0.z * v.0.z;
                    return Some(s.sqrt());
                }
            }
        }
    }
    None
}

const MOBILE_FARP_UNDERWAY_SPEED_MPS: f64 = 0.5;
const MOBILE_FARP_UNDERWAY_POS_DELTA_M: f64 = 2.0;
const GROUND_FARP_ZONE_SYNC_EPS_M: f64 = 25.0;

/// DCS ship/pad hull HP % (`Unit.getLife` / `getLife0`). None if pad not live.
fn mobile_farp_hull_hp_percent(lua: MizLua<'_>, pad_template: &str) -> Option<u8> {
    let g = Group::get_by_name(lua, pad_template).ok()?;
    if !g.is_exist().ok()? {
        return None;
    }
    let u = g.get_unit(1).ok()?;
    if !u.is_exist().ok()? {
        return None;
    }
    let life = u.get_life().ok()?;
    let life0 = u.get_life0().ok()?;
    if life0 <= 0 {
        return Some(100);
    }
    // Hoggit: life <= 1 → dead / cooking off.
    if life <= 1 {
        return Some(0);
    }
    Some(((life as f32 / life0 as f32) * 100.).trunc().clamp(0., 100.) as u8)
}

fn default_objective_production() -> u8 {
    100
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ObjGroupClass {
    Logi,
    Aaa,
    Lr,
    Mr,
    Sr,
    Armor,
    Services,
    Production,
    /// ME static in OFO / OLO / OAB (CFG `objective_static_units`).
    ObjectiveStatic,
    Other,
    /// Strategic / long-range SAM templates (`BSLR` / `RSLR` / …).
    Slr,
}

impl ObjGroupClass {
    pub fn is_services(&self) -> bool {
        match self {
            Self::Services => true,
            Self::Logi
            | Self::Aaa
            | Self::Lr
            | Self::Slr
            | Self::Mr
            | Self::Sr
            | Self::Armor
            | Self::Production
            | Self::ObjectiveStatic
            | Self::Other => false,
        }
    }

    /// ME factory statics in OPR; never spawn/despawn (duplicate static risk).
    pub fn is_production(&self) -> bool {
        matches!(self, Self::Production)
    }

    /// Higher = spawn sooner within an objective activate wave (Slr first).
    pub fn spawn_queue_priority(self) -> u8 {
        match self {
            Self::Slr => 5,
            Self::Lr => 4,
            Self::Mr => 3,
            Self::Sr => 2,
            Self::Aaa => 1,
            Self::Logi
            | Self::Armor
            | Self::Services
            | Self::Production
            | Self::ObjectiveStatic
            | Self::Other => 0,
        }
    }

    /// ME-placed static tied to an objective; never spawn/despawn.
    pub fn is_me_objective_static(&self) -> bool {
        matches!(self, Self::Production | Self::ObjectiveStatic)
    }

    pub fn is_logi(&self) -> bool {
        match self {
            Self::Logi => true,
            Self::Services
            | Self::Aaa
            | Self::Lr
            | Self::Slr
            | Self::Mr
            | Self::Sr
            | Self::Armor
            | Self::Production
            | Self::ObjectiveStatic
            | Self::Other => false,
        }
    }

    /// Logi % and capture gate (`captureable` when logi == 0); not logi repair spawn.
    pub fn counts_toward_logi_pct(&self) -> bool {
        matches!(self, Self::Logi | Self::ObjectiveStatic)
    }
}

impl From<&str> for ObjGroupClass {
    fn from(s: &str) -> Self {
        if s.starts_with("BLOGI")
            || s.starts_with("RLOGI")
            || s.starts_with("NLOGI")
            || s.starts_with("LOGI")
            || s.starts_with("BDEPFARP")
            || s.starts_with("RDEPFARP")
        {
            ObjGroupClass::Logi
        } else if s.starts_with("BSERVICES")
            || s.starts_with("RSERVICES")
            || s.starts_with("NSERVICES")
            || s.starts_with("SERVICES")
        {
            ObjGroupClass::Services
        } else if s.starts_with("BAAA")
            || s.starts_with("RAAA")
            || s.starts_with("NAAA")
            || s.starts_with("AAA")
        {
            ObjGroupClass::Aaa
        } else if s.starts_with("BSLR")
            || s.starts_with("RSLR")
            || s.starts_with("NSLR")
            || s.starts_with("SLR")
        {
            ObjGroupClass::Slr
        } else if s.starts_with("BLR")
            || s.starts_with("RLR")
            || s.starts_with("NLR")
            || s.starts_with("LR")
        {
            ObjGroupClass::Lr
        } else if s.starts_with("BMR")
            || s.starts_with("RMR")
            || s.starts_with("NMR")
            || s.starts_with("MR")
        {
            ObjGroupClass::Mr
        } else if s.starts_with("BSR")
            || s.starts_with("RSR")
            || s.starts_with("NSR")
            || s.starts_with("SR")
        {
            ObjGroupClass::Sr
        } else if s.starts_with("BARMOR")
            || s.starts_with("RARMOR")
            || s.starts_with("NARMOR")
            || s.starts_with("ARMOR")
        {
            ObjGroupClass::Armor
        } else if s.starts_with("BPROD")
            || s.starts_with("RPROD")
            || s.starts_with("NPROD")
            || s.starts_with("PROD")
        {
            ObjGroupClass::Production
        } else {
            ObjGroupClass::Other
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ObjGroup(String);

impl FromStr for ObjGroup {
    type Err = LuaError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(String::from(s)))
    }
}

impl<'lua> FromLua<'lua> for ObjGroup {
    fn from_lua(value: LuaValue<'lua>, _lua: &'lua Lua) -> LuaResult<Self> {
        match value {
            Value::String(s) => s.to_str()?.parse(),
            _ => Err(cvt_err("ObjGroup")),
        }
    }
}

impl ObjGroup {
    pub(super) fn template(&self, side: Side) -> (Side, String) {
        let s = match self.0.rsplit_once("-") {
            Some((l, _)) => l,
            None => self.0.as_str(),
        };
        if s.starts_with("R") {
            (Side::Red, s.into())
        } else if s.starts_with("B") {
            (Side::Blue, s.into())
        } else if s.starts_with("N") {
            (Side::Neutral, s.into())
        } else {
            let pfx = match side {
                Side::Red => "R",
                Side::Blue => "B",
                Side::Neutral => "N",
            };
            (side, format_compact!("{}{}", pfx, s).into())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Zone {
    Circle { pos: Vector2, radius: f64 },
    Quad { pos: Vector2, points: Quad2 },
}

impl Default for Zone {
    fn default() -> Self {
        Self::Circle {
            pos: Vector2::zeros(),
            radius: 0.,
        }
    }
}

fn dist_sq_point_to_segment(
    p: na::Vector2<f64>,
    a: na::Vector2<f64>,
    b: na::Vector2<f64>,
) -> f64 {
    let ab = b - a;
    let ab2 = ab.norm_squared();
    if ab2 < 1e-24 {
        return (a - p).norm_squared();
    }
    let t = ((p - a).dot(&ab) / ab2).clamp(0., 1.);
    let c = a + ab * t;
    (c - p).norm_squared()
}

impl Zone {
    pub fn contains(&self, pos: Vector2) -> bool {
        match self {
            Self::Circle {
                pos: center,
                radius,
            } => na::distance_squared(&(*center).into(), &pos.into()) <= radius.powi(2),
            Self::Quad { points, .. } => points.contains(LuaVec2(pos)),
        }
    }

    pub fn pos(&self) -> Vector2 {
        match self {
            Self::Circle { pos, .. } => *pos,
            Self::Quad { pos, .. } => *pos,
        }
    }

    /// returns the radius of the smallest circle that contains the zone
    pub fn radius(&self) -> f64 {
        match self {
            Self::Circle { radius, .. } => *radius,
            Self::Quad { pos, points } => [points.p0, points.p1, points.p2, points.p3]
                .into_iter()
                .fold(0., |max, p| {
                    let d = na::distance_squared(&p.0.into(), &(*pos).into());
                    if d > max { d } else { max }
                })
                .sqrt(),
        }
    }

    /// scale the zone by the specified factor which must be non
    /// negative.
    pub fn scale(&self, factor: f64) -> Self {
        match self {
            Self::Quad { pos, points } => Self::Quad {
                pos: *pos,
                points: points.scale(factor),
            },
            Self::Circle { pos, radius } => {
                let factor = factor.clamp(0., f64::INFINITY);
                Self::Circle {
                    pos: *pos,
                    radius: *radius * factor,
                }
            }
        }
    }

    /// returns true if the specified circle is totally contained by the zone
    #[allow(unused)]
    pub fn contains_circle(&self, center: Vector2, radius: f64) -> bool {
        match self {
            Self::Quad { pos: _, points } => points.contains_circle(center, radius),
            Self::Circle { pos, radius: r } => {
                let d = na::distance(&center.into(), &(*pos).into());
                *r >= radius + d
            }
        }
    }

    /// `0` if `pos` is inside the trigger; otherwise squared distance to the zone boundary (nearest
    /// point on circle ring or quad edge). For ramps/heliports outside tight `O` quads after ME edits.
    pub fn non_containment_distance_sq(&self, pos: Vector2) -> f64 {
        let p: na::Vector2<f64> = pos.into();
        match self {
            Self::Circle { pos: center, radius } => {
                let c: na::Vector2<f64> = (*center).into();
                let r = *radius;
                let d = (c - p).norm();
                if d <= r {
                    0.
                } else {
                    (d - r).powi(2)
                }
            }
            Self::Quad { points, .. } => {
                if points.contains(LuaVec2(pos)) {
                    return 0.;
                }
                let p0 = points.p0.0;
                let p1 = points.p1.0;
                let p2 = points.p2.0;
                let p3 = points.p3.0;
                dist_sq_point_to_segment(p, p0, p1)
                    .min(dist_sq_point_to_segment(p, p1, p2))
                    .min(dist_sq_point_to_segment(p, p2, p3))
                    .min(dist_sq_point_to_segment(p, p3, p0))
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Objective {
    pub id: ObjectiveId,
    pub name: String,
    pub owner: Side,
    /// Default coalition from ME zone name (`OLOB…` / `OLOR…`); fixed for campaign life.
    #[serde(default)]
    pub(super) nominal_owner: Option<Side>,
    pub(super) kind: ObjectiveKind,
    pub(super) groups: MapS<Side, Set<GroupId>>,
    pub(super) health: u8,
    pub(super) logi: u8,
    #[serde(default)]
    pub(super) supply: u8,
    #[serde(default)]
    pub(super) fuel: u8,
    #[serde(default = "default_objective_production")]
    pub(super) production: u8,
    #[serde(default)]
    pub(super) production_repair: u16,
    /// Factory count from OPR zone `Capacity` (bftools) or linked statics at init.
    #[serde(default)]
    pub(super) production_capacity: u16,
    /// Sum of linked factory static HP (0–100 each); drives repair-slot count.
    #[serde(default)]
    pub(super) production_hp_sum: u32,
    /// Factory statics with HP < 100 (one repair crate respawns one unit).
    #[serde(default)]
    pub(super) production_repair_need: u16,
    /// Nearest friendly OLO while `production` > 0; cleared when disconnected.
    #[serde(default)]
    pub(super) feed_hub: Option<ObjectiveId>,
    /// Next OPR repair-queue tick (`production_repair` = queued crates).
    #[serde(default)]
    pub(super) production_repair_due: DateTime<Utc>,
    /// Dead ME `ObjectiveStatic` count (repair crates after spawnable logi is full).
    #[serde(default)]
    pub(super) static_repair_need: u16,
    /// Queued repair crates for ME static respawn.
    #[serde(default)]
    pub(super) static_repair: u16,
    /// Crates already applied toward the next dead ME static (multi-crate CFG costs).
    #[serde(default)]
    pub(super) static_repair_progress: u16,
    /// Next ME static repair tick (`static_repair` = queued crates).
    #[serde(default)]
    pub(super) static_repair_due: DateTime<Utc>,
    /// Crates needed to fully repair spawnable Logi (`1 + total/2` units per crate).
    #[serde(default)]
    pub(super) logi_repair_need: u16,
    /// Queued repair crates for spawnable Logi.
    #[serde(default)]
    pub(super) logi_repair: u16,
    /// Next spawnable Logi repair phase tick.
    #[serde(default)]
    pub(super) logi_repair_due: DateTime<Utc>,
    /// Units remaining in the active crate (0 = no active crate).
    #[serde(default)]
    pub(super) logi_repair_work_left: u16,
    /// Phases remaining in the active crate (0 = no active crate).
    #[serde(default)]
    pub(super) logi_repair_phases_left: u16,
    /// All spawnable logi groups alive (gates static repair processing + markup).
    #[serde(default = "default_true")]
    pub(super) spawnable_logi_repaired: bool,
    pub(super) threatened: bool,
    pub(super) last_threatened_ts: DateTime<Utc>,
    pub(super) last_change_ts: DateTime<Utc>,
    #[serde(default)]
    pub(super) warehouse: Warehouse,
    #[serde(default)]
    pub(super) zone: Zone,
    #[serde(default)]
    pub(super) logistics_detached: bool,
    /// ME zone property `LOGISTICS_PORT=true` — may supply naval mobile FARPs.
    #[serde(default)]
    pub(super) logistics_port: bool,
    #[serde(default)]
    pub points: i32,
    #[serde(skip)]
    pub(super) spawned: bool,
    #[serde(skip)]
    pub(super) enabled: bool,
    #[serde(skip)]
    pub(super) last_activate: DateTime<Utc>,
    #[serde(skip)]
    pub(super) threat_pos3: Vector3,
}

impl Objective {
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    pub fn zone(&self) -> &Zone {
        &self.zone
    }

    #[allow(dead_code)]
    pub fn health(&self) -> u8 {
        self.health
    }

    pub fn logi(&self) -> u8 {
        self.logi
    }

    pub fn supply(&self) -> u8 {
        self.supply
    }

    pub fn fuel(&self) -> u8 {
        self.fuel
    }

    pub fn production(&self) -> u8 {
        self.production
    }

    pub fn threatened(&self) -> bool {
        self.threatened
    }

    pub fn kind(&self) -> &ObjectiveKind {
        &self.kind
    }

    pub fn groups(&self) -> &MapS<Side, Set<GroupId>> {
        &self.groups
    }

    pub fn warehouse(&self) -> &Warehouse {
        &self.warehouse
    }

    pub fn points(&self) -> i32 {
        self.points
    }

    /// Crates to reach 100 %: one crate respawns one factory static (HP < 100).
    pub(super) fn production_repair_slots_needed(&self) -> u16 {
        self.production_repair_need
    }

    pub(super) fn can_queue_production_repair_crate(&self) -> bool {
        if !matches!(self.kind, ObjectiveKind::Production) {
            return false;
        }
        if self.production >= 100 {
            return false;
        }
        self.production_repair < self.production_repair_slots_needed()
    }

    pub(super) fn static_repair_slots_needed(&self) -> u16 {
        self.static_repair_need
    }

    pub(super) fn can_queue_logi_repair_crate(&self) -> bool {
        if matches!(self.kind, ObjectiveKind::Production) {
            return false;
        }
        self.logi_repair_need > 0 && self.logi_repair < self.logi_repair_need
    }

    pub(super) fn logi_repair_queue_full(&self) -> bool {
        self.logi_repair_need > 0 && self.logi_repair >= self.logi_repair_need
    }

    pub(super) fn can_queue_static_repair_crate(&self) -> bool {
        if matches!(self.kind, ObjectiveKind::Production) {
            return false;
        }
        if self.static_repair_need == 0 {
            return false;
        }
        if self.static_repair >= self.static_repair_need {
            return false;
        }
        // Fill static while Logi still repairing only after Logi queue is full.
        self.spawnable_logi_repaired || self.logi_repair_queue_full()
    }

    pub(super) fn show_logi_repair_in_markup(&self) -> bool {
        !matches!(self.kind, ObjectiveKind::Production) && self.logi_repair_need > 0
    }

    pub(super) fn show_static_repair_in_markup(&self) -> bool {
        !matches!(self.kind, ObjectiveKind::Production) && self.static_repair_need > 0
    }

    /// OPR: same gate as ME static Repair on OFO/OAB/OLO — hide when undamaged.
    pub(super) fn show_production_repair_in_markup(&self) -> bool {
        matches!(self.kind, ObjectiveKind::Production) && self.production_repair_need > 0
    }

    pub fn captureable(&self) -> bool {
        if matches!(self.kind, ObjectiveKind::Production) {
            return false;
        }
        self.logi == 0
    }

    pub fn owner(&self) -> Side {
        self.owner
    }

    pub(super) fn nominal_owner(&self) -> Side {
        self.nominal_owner.unwrap_or(self.owner)
    }

    /// Captured enemy OLO — no Production tip/bar (Discord live map / F10).
    pub(crate) fn is_occupied_logistics_hub(&self) -> bool {
        matches!(self.kind, ObjectiveKind::Logistics)
            && self.owner != self.nominal_owner()
            && matches!(self.nominal_owner(), Side::Red | Side::Blue)
    }

    pub(super) fn is_normal_logistics_hub(&self) -> bool {
        matches!(self.kind, ObjectiveKind::Logistics)
            && self.owner == self.nominal_owner()
            && matches!(self.nominal_owner(), Side::Red | Side::Blue)
    }

    /// `O…` trigger zone name in the `.miz` (`mizinit::init_objective`): `O` + kind (`AB` / `FO` / `LO`)
    /// + default-owner letter + label. Deployed FARPs are not `O` triggers → `None`.
    pub fn fowl_o_trigger_zone_name(&self) -> Option<std::string::String> {
        let kind = match &self.kind {
            ObjectiveKind::Airbase => "AB",
            ObjectiveKind::Fob => "FO",
            ObjectiveKind::Logistics => "LO",
            ObjectiveKind::Production => "PR",
            ObjectiveKind::Farp { .. } => return None,
        };
        let owner = match self.nominal_owner() {
            Side::Blue => "B",
            Side::Red => "R",
            Side::Neutral => "N",
        };
        Some(format!("O{}{}{}", kind, owner, self.name.as_str()))
    }

    pub fn is_farp(&self) -> bool {
        match &self.kind {
            ObjectiveKind::Farp { .. } => true,
            ObjectiveKind::Airbase
            | ObjectiveKind::Fob
            | ObjectiveKind::Logistics
            | ObjectiveKind::Production => false,
        }
    }

    /// Ground DEP dynamic FARP (not naval/mobile pad).
    pub fn is_ground_dep_farp(&self) -> bool {
        matches!(self.kind, ObjectiveKind::Farp { mobile: false, .. })
    }

    pub fn is_airbase(&self) -> bool {
        match &self.kind {
            ObjectiveKind::Airbase => true,
            ObjectiveKind::Farp { .. }
            | ObjectiveKind::Fob
            | ObjectiveKind::Logistics
            | ObjectiveKind::Production => false,
        }
    }

    pub fn is_logistics(&self) -> bool {
        matches!(&self.kind, ObjectiveKind::Logistics)
    }

    pub fn discord_map_icon_kind(&self) -> Option<&'static str> {
        match &self.kind {
            ObjectiveKind::Airbase => Some("airbase"),
            ObjectiveKind::Fob => Some("fob"),
            ObjectiveKind::Logistics => Some("logistics"),
            ObjectiveKind::Production => Some("production"),
            ObjectiveKind::Farp { .. } => None,
        }
    }

    pub fn kind_name(&self) -> &'static str {
        self.kind.name()
    }

    pub fn get_equipment(&self, name: &str) -> Inventory {
        self.warehouse
            .equipment
            .get(name)
            .map(|i| *i)
            .unwrap_or_default()
    }

    pub fn get_liquids(&self, name: &LiquidType) -> Inventory {
        self.warehouse
            .liquids
            .get(name)
            .map(|i| *i)
            .unwrap_or_default()
    }
}

const GROUND_DEP_FARP_ZONE_RADIUS_M: f64 = 1000.;

fn apply_farp_zone_pos(obj: &mut Objective, lua: MizLua, new_pos: Vector2) {
    if let Zone::Circle { pos, radius } = &mut obj.zone {
        *pos = new_pos;
        // Ground DEP FARP zones: keep capture/life/F10 radius at the current default.
        if matches!(
            obj.kind,
            ObjectiveKind::Farp { mobile: false, .. }
        ) {
            *radius = GROUND_DEP_FARP_ZONE_RADIUS_M;
        }
    }
    let alt = Land::singleton(lua)
        .and_then(|land| land.get_height(LuaVec2(new_pos)))
        .unwrap_or(0.)
        + 50.;
    obj.threat_pos3 = Vector3::new(new_pos.x, alt, new_pos.y);
}

impl Db {
    /// Emit one Objective + Health + Supply per base for bfdb JSONL.
    /// Needed after load-from-save (init already emits creates on fresh start).
    pub fn publish_objectives_as_stats(&mut self, lua: MizLua) -> Result<()> {
        let coord = Coord::singleton(lua)?;
        let n = self.persisted.objectives.len();
        for (oid, obj) in &self.persisted.objectives {
            let pos = obj.zone().pos();
            match coord.lo_to_ll(LuaVec3(Vector3::new(pos.x, 0., pos.y))) {
                Ok(llpos) => {
                    self.ephemeral.stat(Stat::Objective {
                        name: obj.name.clone(),
                        id: *oid,
                        kind: obj.kind.clone(),
                        owner: obj.owner,
                        pos: llpos,
                    });
                    let production = match &obj.kind {
                        ObjectiveKind::Logistics => {
                            super::logistics::effective_hub_production(
                                &self.ephemeral.cfg,
                                &self.persisted,
                                obj,
                            )
                        }
                        _ => obj.production,
                    };
                    self.ephemeral.stat(Stat::ObjectiveHealth {
                        id: *oid,
                        last_change: obj.last_change_ts,
                        health: obj.health,
                        logi: obj.logi,
                        production: Some(production),
                        threatened: Some(obj.threatened),
                    });
                    self.ephemeral.stat(Stat::ObjectiveSupply {
                        id: *oid,
                        supply: obj.supply,
                        fuel: obj.fuel,
                    });
                }
                Err(e) => log::error!(
                    "failed to convert objective position for {}: {e:?}",
                    obj.name
                ),
            }
        }
        log::info!("published {n} objectives as stats");
        Ok(())
    }

    pub(super) fn sync_ground_dep_farp_zone_from_pad(
        &mut self,
        lua: MizLua,
        oid: ObjectiveId,
    ) -> Result<bool> {
        let pad = match &objective!(self, oid)?.kind {
            ObjectiveKind::Farp {
                mobile: false,
                pad_template,
                ..
            } => pad_template.clone(),
            _ => return Ok(false),
        };
        let Some(live) = mobile_farp_anchor_ground2(lua, pad.as_str()) else {
            return Ok(false);
        };
        let (old_pos, old_r) = match &objective!(self, oid)?.zone {
            Zone::Circle { pos, radius } => (*pos, *radius),
            _ => return Ok(false),
        };
        let pos_moved = (live - old_pos).norm() >= GROUND_FARP_ZONE_SYNC_EPS_M;
        let radius_stale = (old_r - GROUND_DEP_FARP_ZONE_RADIUS_M).abs() > 0.5;
        if !pos_moved && !radius_stale {
            return Ok(false);
        }
        let obj = objective_mut!(self, oid)?;
        apply_farp_zone_pos(obj, lua, if pos_moved { live } else { old_pos });
        self.ephemeral.dirty();
        Ok(true)
    }

    pub fn objective(&self, id: &ObjectiveId) -> Result<&Objective> {
        objective!(self, id)
    }

    pub fn objectives(&self) -> impl Iterator<Item = (&ObjectiveId, &Objective)> {
        self.persisted.objectives.into_iter()
    }

    /// returns the closest objective that matches the critera to the specified point
    /// (distance, heading from objective to point, objective)
    pub fn objective_near_point<P: Fn(&Objective) -> bool>(
        obj: &MapM<ObjectiveId, Objective>,
        pos: Vector2,
        p: P,
    ) -> Option<(f64, f64, &Objective)> {
        let (dist, obj) =
            obj.into_iter()
                .fold((f64::MAX, None), |(cur_dist, cur_obj), (_, obj)| {
                    if !p(obj) {
                        (cur_dist, cur_obj)
                    } else {
                        let dist = na::distance_squared(&obj.zone.pos().into(), &pos.into());
                        if dist < cur_dist {
                            (dist, Some(obj))
                        } else {
                            (cur_dist, cur_obj)
                        }
                    }
                });
        obj.map(|obj| (dist.sqrt(), azumith2d_to(obj.zone.pos(), pos), obj))
    }

    /// Prefer objectives whose **`O` trigger contains** the spawn (tie: nearest zone center).
    /// If the ramp/heli lies **outside** every `O` quad (common after tight zone edits), pick the
    /// objective whose trigger boundary is **closest** (edge distance), not centroid distance.
    pub fn objective_for_dynamic_slot_pos(
        obj: &MapM<ObjectiveId, Objective>,
        pos: Vector2,
    ) -> Option<&Objective> {
        let mut best: Option<(&Objective, f64)> = None;
        for (_, o) in obj.into_iter() {
            if !o.zone.contains(pos) {
                continue;
            }
            let dsq = na::distance_squared(&o.zone.pos().into(), &pos.into());
            match best {
                None => best = Some((o, dsq)),
                Some((cur, cd)) => {
                    match dsq
                        .partial_cmp(&cd)
                        .unwrap_or(std::cmp::Ordering::Equal)
                    {
                        std::cmp::Ordering::Less => best = Some((o, dsq)),
                        std::cmp::Ordering::Equal if o.id < cur.id => {
                            best = Some((o, dsq))
                        }
                        _ => (),
                    }
                }
            }
        }
        if let Some((o, _)) = best {
            return Some(o);
        }
        let mut best_out: Option<(&Objective, f64)> = None;
        for (_, o) in obj.into_iter() {
            let dsq = o.zone.non_containment_distance_sq(pos);
            match best_out {
                None => best_out = Some((o, dsq)),
                Some((cur, cd)) => {
                    match dsq
                        .partial_cmp(&cd)
                        .unwrap_or(std::cmp::Ordering::Equal)
                    {
                        std::cmp::Ordering::Less => best_out = Some((o, dsq)),
                        std::cmp::Ordering::Equal if o.id < cur.id => {
                            best_out = Some((o, dsq))
                        }
                        _ => (),
                    }
                }
            }
        }
        best_out.map(|(o, _)| o)
    }

    fn objective_static_repair_crate_cost(&self, unit: &SpawnedUnit) -> u16 {
        self.ephemeral
            .cfg
            .objective_static_units
            .get(unit.typ.as_str())
            .map(|c| c.repair_crates.max(1))
            .unwrap_or(1)
    }

    fn compute_static_repair_need(&self, obj: &Objective) -> Result<u16> {
        let mut targets: SmallVec<[(UnitId, i64, CompactString, u16); 8]> = smallvec![];
        for (_, groups) in &obj.groups {
            for gid in groups {
                let group = group!(self, gid)?;
                if group.class != ObjGroupClass::ObjectiveStatic {
                    continue;
                }
                for uid in &group.units {
                    let unit = unit!(self, uid)?;
                    if unit.dead {
                        targets.push((
                            *uid,
                            self.objective_static_durability(unit),
                            CompactString::from(unit.name.as_str()),
                            self.objective_static_repair_crate_cost(unit),
                        ));
                    }
                }
            }
        }
        targets.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)));
        let mut need = 0u16;
        for (i, (_, _, _, cost)) in targets.iter().enumerate() {
            if i == 0 {
                need = need.saturating_add(cost.saturating_sub(obj.static_repair_progress));
            } else {
                need = need.saturating_add(*cost);
            }
        }
        Ok(need)
    }

    fn objective_static_durability(&self, unit: &SpawnedUnit) -> i64 {
        if unit.static_max_life > 0 {
            return unit.static_max_life;
        }
        self.ephemeral
            .cfg
            .objective_static_units
            .get(unit.typ.as_str())
            .and_then(|c| c.max_life)
            .unwrap_or(i64::MAX)
    }

    fn compute_spawnable_logi_repaired(&self, obj: &Objective) -> Result<bool> {
        let Some(groups) = obj.groups.get(&obj.owner) else {
            return Ok(true);
        };
        let ground_dep = obj.is_ground_dep_farp();
        for gid in groups {
            let group = group!(self, gid)?;
            // Ground DEP FARP: crate queue covers all component groups (ammo/fuel/tent/defenses).
            if !ground_dep && !group.class.is_logi() {
                continue;
            }
            for uid in &group.units {
                if unit!(self, uid)?.dead {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Spawnable Logi (OFO/OAB/OLO) or ground DEP FARP components: (dead units, units per crate).
    fn spawnable_logi_repair_stats(&self, obj: &Objective) -> Result<(usize, usize)> {
        let Some(groups) = obj.groups.get(&obj.owner) else {
            return Ok((0, 0));
        };
        let ground_dep = obj.is_ground_dep_farp();
        let mut dead = 0usize;
        let mut max_group = 0usize;
        for gid in groups {
            let group = group!(self, gid)?;
            if !ground_dep && !group.class.is_logi() {
                continue;
            }
            max_group = max(max_group, group.units.len());
            for uid in &group.units {
                if unit!(self, uid)?.dead {
                    dead += 1;
                }
            }
        }
        let per_crate = if max_group == 0 {
            0
        } else {
            1 + (max_group >> 1)
        };
        Ok((dead, per_crate))
    }

    fn compute_logi_repair_need(&self, obj: &Objective) -> Result<u16> {
        let (dead, per_crate) = self.spawnable_logi_repair_stats(obj)?;
        if dead == 0 || per_crate == 0 {
            return Ok(0);
        }
        Ok(((dead + per_crate - 1) / per_crate) as u16)
    }

    fn compute_objective_status(&self, obj: &Objective) -> Result<(u8, u8)> {
        if let ObjectiveKind::Farp {
            mobile: true,
            pad_template,
            ..
        } = &obj.kind
        {
            let (_, logi) = obj
                .groups
                .get(&obj.owner)
                .map(|groups| {
                    let mut logi_total = 0;
                    let mut logi_alive = 0;
                    for gid in groups {
                        let group = group!(self, gid)?;
                        if !group.class.counts_toward_logi_pct() {
                            continue;
                        }
                        for uid in &group.units {
                            let unit = unit!(self, uid)?;
                            if unit.tags.contains(UnitTag::Invincible) {
                                continue;
                            }
                            logi_total += 1;
                            if !unit.dead {
                                logi_alive += 1;
                            }
                        }
                    }
                    let logi = if logi_total == 0 {
                        100
                    } else {
                        ((logi_alive as f32 / logi_total as f32) * 100.).trunc() as u8
                    };
                    Ok::<_, anyhow::Error>((0u8, logi))
                })
                .unwrap_or(Ok((0, 0)))?;
            let health = self
                .persisted
                .units_by_name
                .get(pad_template.as_str())
                .and_then(|uid| self.persisted.units.get(uid))
                .map(|u| if u.dead { 0 } else { u.hp_percent })
                .unwrap_or(100);
            return Ok((health, logi));
        }
        // Ground DEP FARP: components are often not ObjGroupClass::Logi; Health and Logi both
        // track all component units so crate queue + logi==0 delete stay meaningful.
        if matches!(obj.kind, ObjectiveKind::Farp { mobile: false, .. }) {
            return obj
                .groups
                .get(&obj.owner)
                .map(|groups| {
                    let mut total = 0;
                    let mut alive = 0;
                    for gid in groups {
                        let group = group!(self, gid)?;
                        for uid in &group.units {
                            let unit = unit!(self, uid)?;
                            if unit.tags.contains(UnitTag::Invincible) {
                                continue;
                            }
                            total += 1;
                            if !unit.dead {
                                alive += 1;
                            }
                        }
                    }
                    let pct = if total == 0 {
                        100
                    } else {
                        ((alive as f32 / total as f32) * 100.).trunc() as u8
                    };
                    Ok((pct, pct))
                })
                .unwrap_or(Ok((0, 0)));
        }
        obj.groups
            .get(&obj.owner)
            .map(|groups| {
                let mut total = 0;
                let mut alive = 0;
                let mut logi_total = 0;
                let mut logi_alive = 0;
                for gid in groups {
                    let group = group!(self, gid)?;
                    let logi = group.class.counts_toward_logi_pct();
                    for uid in &group.units {
                        let unit = unit!(self, uid)?;
                        if !unit.tags.contains(UnitTag::Invincible) {
                            total += 1;
                            if logi {
                                logi_total += 1;
                            }
                            if !unit.dead {
                                alive += 1;
                                if logi {
                                    logi_alive += 1;
                                }
                            }
                        }
                    }
                }
                let health = ((alive as f32 / total as f32) * 100.).trunc() as u8;
                let logi = if logi_total == 0 {
                    100
                } else {
                    ((logi_alive as f32 / logi_total as f32) * 100.).trunc() as u8
                };
                Ok((health, logi))
            })
            .unwrap_or(Ok((0, 0)))
    }

    /// Poll DCS hull HP into persisted pad unit (`hp_percent`) for mobile FARPs.
    pub(super) fn sync_mobile_farp_hull_hp_from_dcs(
        &mut self,
        lua: MizLua,
        oid: ObjectiveId,
    ) -> Result<()> {
        let ObjectiveKind::Farp {
            mobile: true,
            pad_template,
            ..
        } = &objective!(self, oid)?.kind
        else {
            return Ok(());
        };
        let pad = pad_template.clone();
        let Some(hp) = mobile_farp_hull_hp_percent(lua, pad.as_str()) else {
            return Ok(());
        };
        let Some(uid) = self.persisted.units_by_name.get(&pad).copied() else {
            return Ok(());
        };
        if let Some(unit) = self.persisted.units.get_mut_cow(&uid) {
            if unit.hp_percent != hp {
                unit.hp_percent = hp;
                unit.dead = hp == 0;
                self.ephemeral.dirty();
            }
        }
        Ok(())
    }

    /// After mission load: DCS respawns ships at full life; no official `Unit.setLife`.
    pub(super) fn try_restore_mobile_farp_hull_hp_after_load(
        &mut self,
        lua: MizLua,
        oid: ObjectiveId,
    ) -> Result<()> {
        let ObjectiveKind::Farp {
            mobile: true,
            pad_template,
            ..
        } = &objective!(self, oid)?.kind
        else {
            return Ok(());
        };
        let pad = pad_template.clone();
        let Some(uid) = self.persisted.units_by_name.get(&pad).copied() else {
            return Ok(());
        };
        let Some(unit) = self.persisted.units.get(&uid) else {
            return Ok(());
        };
        if unit.dead || unit.hp_percent >= 100 {
            return Ok(());
        }
        let persisted_hp = unit.hp_percent;
        let live = mobile_farp_hull_hp_percent(lua, pad.as_str()).unwrap_or(100);
        if live == persisted_hp {
            return Ok(());
        }
        // Official DCS API: Unit.getLife/getLife0 only — no Unit.setLife (Hoggit / ED docs).
        // MOOSE uses undocumented a_unit_set_life_percentage via net.dostring_in; not used here.
        if !self.ephemeral.mobile_farp_hull_restore_unsupported_logged {
            self.ephemeral.mobile_farp_hull_restore_unsupported_logged = true;
            warn!(
                "mobile FARP hull HP restore after restart is not possible: DCS Unit has no setLife \
                 (persisted {pad} hp={persisted_hp}%, live DCS hp={live}%). Further restore attempts stopped."
            );
        }
        Ok(())
    }

    fn factory_unit_hp_from_dcs(&self, lua: MizLua, unit: &SpawnedUnit) -> Result<u8> {
        use dcso3::{coalition::Static, static_object::StaticObject};
        if unit.dead {
            return Ok(0);
        }
        if let Some(id) = self
            .ephemeral
            .uid_by_static
            .iter()
            .find_map(|(oid, uid)| if uid == &unit.id { Some(oid.clone()) } else { None })
        {
            let st = StaticObject::get_instance(lua, &id)?;
            return Self::static_hp_percent(&st);
        }
        match StaticObject::get_by_name(lua, unit.name.as_str()) {
            Ok(Static::Static(st)) => Self::static_hp_percent(&st),
            Ok(Static::Airbase(_)) => Ok(100),
            Err(_) => Ok(100),
        }
    }

    pub(super) fn static_hp_percent(st: &dcso3::static_object::StaticObject) -> Result<u8> {
        let Ok(life) = st.get_life() else {
            return Ok(100);
        };
        Ok(match st.try_get_life0() {
            Some(l0) => ((life * 100) / l0).clamp(0, 100) as u8,
            None => if life > 0 { 100 } else { 0 },
        })
    }

    pub(super) fn apply_factory_hp_to_dcs(
        st: &dcso3::static_object::StaticObject,
        hp_percent: u8,
    ) -> Result<()> {
        if hp_percent >= 100 {
            return Ok(());
        }
        if hp_percent == 0 {
            st.clone().destroy()?;
            return Ok(());
        }
        let Some(l0) = st.try_get_life0() else {
            return Ok(());
        };
        let life = ((i64::from(hp_percent) * l0) / 100).max(1);
        st.set_life(life)?;
        Ok(())
    }

    fn compute_production_hp(&self, obj: &Objective) -> Result<(u8, u32, u16)> {
        let Some(groups) = obj.groups.get(&obj.owner) else {
            return Ok((0, 0, 0));
        };
        let mut sum = 0u32;
        let mut linked = 0u32;
        let mut repair_need = 0u16;
        for gid in groups {
            let group = group!(self, gid)?;
            if group.class != ObjGroupClass::Production {
                continue;
            }
            for uid in &group.units {
                linked += 1;
                let unit = unit!(self, uid)?;
                let hp = if unit.dead { 0 } else { unit.hp_percent };
                if hp < 100 {
                    repair_need = repair_need.saturating_add(1);
                }
                sum += hp as u32;
            }
        }
        let cap = obj.production_capacity.max(linked as u16) as u32;
        if cap == 0 {
            return Ok((0, 0, 0));
        }
        Ok(((sum / cap) as u8, sum, repair_need))
    }

    /// One-time DCS read at mission init (not periodic poll).
    pub(super) fn sync_production_factory_hp_from_dcs(
        &mut self,
        lua: MizLua,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let uids: Vec<UnitId> = self
            .persisted
            .units
            .into_iter()
            .filter_map(|(uid, unit)| {
                let g = self.persisted.groups.get(&unit.group)?;
                if g.class == ObjGroupClass::Production {
                    Some(*uid)
                } else {
                    None
                }
            })
            .collect();
        for uid in uids {
            if unit!(self, uid)?.dead {
                continue;
            }
            let unit = unit!(self, uid)?;
            let hp = self.factory_unit_hp_from_dcs(lua, unit)?;
            if let Some(unit) = self.persisted.units.get_mut_cow(&uid) {
                unit.hp_percent = hp;
                unit.dead = hp == 0;
            }
        }
        self.refresh_all_production_objectives(now)
            .context("refreshing OPR after factory HP sync")?;
        Ok(())
    }

    pub(super) fn refresh_all_production_objectives(
        &mut self,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let oids: Vec<ObjectiveId> = self
            .persisted
            .objectives
            .into_iter()
            .filter(|(_, obj)| matches!(obj.kind, ObjectiveKind::Production))
            .map(|(id, _)| *id)
            .collect();
        for oid in oids {
            self.update_objective_status(None, &oid, now)?;
        }
        self.refresh_hub_production_from_opr()
            .context("hub production after OPR refresh")?;
        self.sync_logistics_hub_production_displays();
        Ok(())
    }

    pub(super) fn refresh_production_objective_after_factory_change(
        &mut self,
        oid: ObjectiveId,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.update_objective_status(None, &oid, now)?;
        self.refresh_hub_production_from_opr()
            .context("hub production after factory state change")?;
        self.sync_logistics_hub_production_displays();
        if let Some(obj) = self.persisted.objectives.get(&oid) {
            self.ephemeral
                .update_objective_markup(&self.persisted, obj, &[]);
        }
        for hid in self.persisted.logistics_hubs.clone().into_iter() {
            if let Some(hub) = self.persisted.objectives.get(&hid) {
                self.ephemeral
                    .update_objective_markup(&self.persisted, hub, &[]);
            }
        }
        Ok(())
    }

    pub(super) fn refresh_objective_after_static_change(
        &mut self,
        oid: ObjectiveId,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.update_objective_status(None, &oid, now)?;
        if let Some(obj) = self.persisted.objectives.get(&oid) {
            self.ephemeral
                .update_objective_markup(&self.persisted, obj, &[]);
        }
        Ok(())
    }

    fn farp_spawn_loc(
        spctx: &SpawnCtx,
        idx: &MizIndex,
        side: Side,
        pos: Vector2,
        parts: &DeployableObjective,
        pad_template: Option<&str>,
    ) -> Result<SpawnLoc> {
        let mut points: SmallVec<[Vector2; 16]> = smallvec![];
        let defenses = parts
            .defenses_template
            .as_ref()
            .map(|t| spctx.get_template_ref(idx, GroupKind::Any, side, t))
            .transpose()?;
        let ammo = parts
            .ammo_template
            .as_ref()
            .map(|t| spctx.get_template_ref(idx, GroupKind::Any, side, t))
            .transpose()?;
        let fuel = parts
            .fuel_template
            .as_ref()
            .map(|t| spctx.get_template_ref(idx, GroupKind::Any, side, t))
            .transpose()?;
        let barracks = parts
            .barracks_template
            .as_ref()
            .map(|t| spctx.get_template_ref(idx, GroupKind::Any, side, t))
            .transpose()?;
        let pad = pad_template
            .map(|t| spctx.get_template_ref(idx, GroupKind::Any, side, t))
            .transpose()?;
        macro_rules! acc_points {
            ($group:expr) => {
                if let Some(g) = $group.as_ref() {
                    for unit in g.group.units()? {
                        let unit = unit?;
                        points.push(unit.pos()?);
                    }
                }
            };
        }
        acc_points!(defenses);
        acc_points!(ammo);
        acc_points!(fuel);
        acc_points!(barracks);
        acc_points!(pad);
        if points.is_empty() {
            Ok(SpawnLoc::AtPosWithCenter {
                pos,
                center: pos,
                heading_add: 0.,
            })
        } else {
            let center = centroid2d(points);
            Ok(SpawnLoc::AtPosWithCenter {
                pos,
                center,
                heading_add: 0.,
            })
        }
    }

    fn pad_template_is_boat(
        &self,
        spctx: &SpawnCtx,
        idx: &MizIndex,
        side: Side,
        pad_template: &str,
    ) -> bool {
        (|| -> Result<bool> {
            let gifo = spctx.get_template_ref(idx, GroupKind::Any, side, pad_template)?;
            let unit = gifo.group.units()?.first()?;
            let typ = unit.typ()?;
            Ok(self
                .ephemeral
                .cfg
                .unit_classification
                .get(&Vehicle(typ))
                .map(|tags| tags.contains(UnitTag::Boat))
                .unwrap_or(false))
        })()
        .unwrap_or(false)
    }

    /// Ground DEP FARP: same surface rules as spawn (`Land`/`Road`/`Runway` only).
    pub fn ground_farp_site_clear_of_water(
        &self,
        spctx: &SpawnCtx,
        idx: &MizIndex,
        side: Side,
        pos: Vector2,
        spec: &Deployable,
        parts: &DeployableObjective,
    ) -> Result<()> {
        let dep_name = spec
            .path
            .last()
            .ok_or_else(|| anyhow!("deployable has no name"))?;
        let pad_template = self
            .ephemeral
            .peek_pad_template(side, dep_name)
            .ok_or_else(|| anyhow!("not enough farp pads available to build this farp"))?;
        if self.pad_template_is_boat(spctx, idx, side, pad_template.as_str()) {
            return Ok(());
        }
        let land = Land::singleton(spctx.lua())?;
        let location =
            Self::farp_spawn_loc(spctx, idx, side, pos, parts, Some(pad_template.as_str()))?;
        let (spawn_pos, center) = match location {
            SpawnLoc::AtPosWithCenter { pos, center, .. } => (pos, center),
            other => bail!("unexpected FARP spawn location {other:?}"),
        };
        let mut check = |p: Vector2| -> Result<()> {
            match land.get_surface_type(LuaVec2(p))? {
                SurfaceType::Land | SurfaceType::Road | SurfaceType::Runway => Ok(()),
                SurfaceType::ShallowWater | SurfaceType::Water => bail!(
                    "Cannot build DEP FARP here: too close to water. Move the crates farther inland."
                ),
            }
        };
        check(spawn_pos)?;
        for name in [
            &parts.defenses_template,
            &parts.ammo_template,
            &parts.fuel_template,
            &parts.barracks_template,
            &Some(pad_template.clone()),
        ] {
            let Some(name) = name else {
                continue;
            };
            let gifo = spctx.get_template_ref(idx, GroupKind::Any, side, name)?;
            for unit in gifo.group.units()? {
                let unit = unit?;
                check(unit.pos()? - center + spawn_pos)?;
            }
        }
        Ok(())
    }

    pub(super) fn delete_objective(&mut self, oid: &ObjectiveId) -> Result<()> {
        let obj = self
            .persisted
            .objectives
            .remove_cow(oid)
            .ok_or_else(|| anyhow!("no such objective {oid}"))?;
        self.persisted.objectives_by_name.remove_cow(&obj.name);
        if let Some(lid) = obj.warehouse.supplier {
            let logi = objective_mut!(self, lid)?;
            logi.warehouse.destination.remove_cow(&obj.id);
            self.ephemeral
                .create_objective_markup(&self.persisted, objective!(self, lid)?);
        }
        for (_, groups) in &obj.groups {
            for gid in groups {
                self.delete_group(gid)?;
                self.persisted.objectives_by_group.remove_cow(gid);
            }
        }
        self.ephemeral
            .slot_info
            .retain(|_, si| &si.objective != oid);
        if let ObjectiveKind::Farp { pad_template, .. } = &obj.kind {
            self.ephemeral.return_pad_template(pad_template);
        }
        self.persisted.farps.remove_cow(oid);
        self.ephemeral.airbase_by_oid.remove(oid);
        self.ephemeral.airbases_by_oid.remove(oid);
        self.ephemeral.remove_objective_markup(oid);
        self.ephemeral.stat(Stat::ObjectiveDestroyed { id: *oid });
        self.ephemeral.dirty();
        self.sync_carrier_last_stand();
        Ok(())
    }

    pub fn add_farp(
        &mut self,
        lua: MizLua,
        spctx: &SpawnCtx,
        idx: &MizIndex,
        side: Side,
        pos: Vector2,
        spec: &Deployable,
        parts: &DeployableObjective,
    ) -> Result<ObjectiveId> {
        let now = Utc::now();
        let land = Land::singleton(spctx.lua())?;
        let DeployableObjective {
            pad_templates: _,
            defenses_template,
            ammo_template,
            fuel_template,
            barracks_template,
        } = parts;
        let dep_name = spec
            .path
            .last()
            .ok_or_else(|| anyhow!("deployable has no name"))?;
        let pad_template = self
            .ephemeral
            .take_pad_template(side, dep_name)
            .ok_or_else(|| anyhow!("not enough farp pads available to build this farp"))?;
        let location = Self::farp_spawn_loc(
            spctx,
            idx,
            side,
            pos,
            parts,
            Some(pad_template.as_str()),
        )?;
        let layout_center = match &location {
            SpawnLoc::AtPosWithCenter { center, .. } => *center,
            _ => pos,
        };
        let oid = ObjectiveId::new();
        let mut groups: Set<GroupId> = Set::new();
        // if the pad template is a boat then add it to units/groups so that it
        // will be handled properly when it is born
        let mut mobile = false;
        if let Ok(gifo) = spctx.get_template_ref(idx, GroupKind::Any, side, &pad_template)
            && let Ok(units) = gifo.group.units()
            && let Ok(unit) = units.first()
            && let Ok(typ) = unit.typ()
            && let Some(tags) = self.ephemeral.cfg.unit_classification.get(&Vehicle(typ))
            && tags.contains(UnitTag::Boat)
        {
            log::info!("adding naval spawn point {pad_template}");
            match self.add_group(
                spctx,
                idx,
                side,
                location.clone(),
                &pad_template,
                DeployKind::Objective { origin: oid },
                UnitTag::NavalSpawnPoint.into(),
                None,
                None,
            ) {
                Ok(gid) => {
                    mobile = true;
                    groups.insert_cow(gid);
                }
                Err(e) => {
                    self.ephemeral.return_pad_template(&pad_template);
                    return Err(e);
                }
            }
        }
        // Ammo/fuel/barracks wait so the unpacker can clear; defenses (incl. ATC) with the pad.
        // Ground pad stays a separate clean FARP static; these are offset groups from ME templates.
        let component_delay = if spec.spawn_delay_secs == 0 {
            None
        } else {
            Some(now + Duration::seconds(spec.spawn_delay_secs as i64))
        };
        let component_specs: [(Option<&String>, Option<DateTime<Utc>>); 4] = [
            (defenses_template.as_ref(), None),
            (ammo_template.as_ref(), component_delay),
            (fuel_template.as_ref(), component_delay),
            (barracks_template.as_ref(), component_delay),
        ];
        for (name, delay) in component_specs {
            let Some(name) = name else {
                continue;
            };
            let gid = match self.add_and_queue_group(
                spctx,
                idx,
                side,
                location.clone(),
                name,
                DeployKind::Objective { origin: oid },
                BitFlags::empty(),
                delay,
                None,
                None,
            ) {
                Ok(gid) => gid,
                Err(e) => {
                    for gid in &groups {
                        let _ = self.delete_group(gid);
                    }
                    self.ephemeral.return_pad_template(&pad_template);
                    return Err(e);
                }
            };
            groups.insert_cow(gid);
        }
        let name = if mobile {
            let mut n = 0u32;
            let base = pad_template.as_str();
            loop {
                let name = if n == 0 {
                    String::from(base)
                } else {
                    String::from(format_compact!("{base}-{n}"))
                };
                if self.persisted.objectives_by_name.get(&name).is_none() {
                    break name;
                }
                n += 1;
            }
        } else {
            // CFG pad order: DEPRFARPPAD0 → "FARP 1", … PAD3 → "FARP 4".
            let slot = parts
                .pad_templates
                .iter()
                .position(|p| p == &pad_template)
                .map(|i| i + 1)
                .unwrap_or(1);
            let mut suffix = 0u32;
            loop {
                let name = if suffix == 0 {
                    String::from(format_compact!("FARP {slot}"))
                } else {
                    String::from(format_compact!("FARP {slot}-{suffix}"))
                };
                if self.persisted.objectives_by_name.get(&name).is_none() {
                    break name;
                }
                suffix += 1;
            }
        };
        let threat_pos3 = {
            let alt = land.get_height(LuaVec2(pos)).unwrap_or_else(|_| 0.);
            Vector3::new(pos.x, alt, pos.y)
        };
        let obj = Objective {
            id: oid,
            name: name.clone(),
            groups: MapS::from_iter([(side, groups)]),
            kind: ObjectiveKind::Farp {
                spec: spec.clone(),
                mobile,
                pad_template: pad_template.clone(),
            },
            zone: Zone::Circle {
                pos,
                radius: GROUND_DEP_FARP_ZONE_RADIUS_M,
            },
            owner: side,
            nominal_owner: Some(side),
            health: 100,
            logi: 100,
            supply: 0,
            fuel: 0,
            production: 100,
            production_repair: 0,
            production_capacity: 0,
            production_hp_sum: 0,
            production_repair_need: 0,
            feed_hub: None,
            production_repair_due: now,
            static_repair_need: 0,
            static_repair: 0,
            static_repair_progress: 0,
            static_repair_due: now,
            logi_repair_need: 0,
            logi_repair: 0,
            logi_repair_due: now,
            logi_repair_work_left: 0,
            logi_repair_phases_left: 0,
            spawnable_logi_repaired: true,
            spawned: true,
            enabled: true,
            threatened: false,
            warehouse: Warehouse::default(),
            logistics_detached: false,
            logistics_port: false,
            points: 0,
            last_threatened_ts: now,
            last_change_ts: now,
            last_activate: DateTime::<Utc>::default(),
            threat_pos3,
        };
        for (_, groups) in &obj.groups {
            for gid in groups {
                self.persisted.objectives_by_group.insert_cow(*gid, oid);
            }
        }
        let pos = obj.zone.pos();
        let llpos = Coord::singleton(lua)?.lo_to_ll(LuaVec3(Vector3::new(pos.x, 0., pos.y)))?;
        self.ephemeral.stat(Stat::Objective {
            name: name.clone(),
            id: obj.id,
            kind: obj.kind.clone(),
            owner: obj.owner,
            pos: llpos,
        });
        self.persisted.objectives.insert_cow(oid, obj);
        self.persisted.objectives_by_name.insert_cow(name, oid);
        self.persisted.farps.insert_cow(oid);
        if naval_carrier_pad(self, pad_template.as_str()) {
            self.ephemeral
                .pad_template_to_objective
                .insert(pad_template.clone(), oid);
        }
        // Same ME→world translation as defenses/ammo (`AtPosWithCenter`).
        let _ = spctx
            .move_farp_pad(
                idx,
                side,
                pad_template.as_str(),
                pos,
                Some(layout_center),
            )
            .context("moving farp pad")?;
        // Align objective zone to live pad (supplier / supply lines use zone.pos).
        if let Some(live) = mobile_farp_anchor_ground2(lua, pad_template.as_str()) {
            if let Some(obj) = self.persisted.objectives.get_mut_cow(&oid) {
                apply_farp_zone_pos(obj, lua, live);
            }
        }
        let airbase = airbase_for_pad_template(spctx.lua(), pad_template.as_str())
            .with_context(|| format_compact!("getting airbase {pad_template}"))?;
        airbase.set_coalition(side)?;
        let airbase_oid = airbase
            .object_id()
            .with_context(|| format_compact!("getting airbase {pad_template} object id"))?;
        let mut airbases = smallvec![airbase_oid.clone()];
        // Multi-pad siblings: `{pad}-N-LIVE` under one addGroup(-1); may share DCS warehouse.
        if !mobile {
            if let Ok(gifo) =
                spctx.get_template_ref(idx, GroupKind::Any, side, pad_template.as_str())
            {
                if let Ok(units) = gifo.group.units() {
                    for unit in units {
                        let Ok(unit) = unit else {
                            continue;
                        };
                        let Ok(uname) = unit.name() else {
                            continue;
                        };
                        if uname.as_str() == pad_template.as_str() {
                            continue;
                        }
                        let live = SpawnCtx::ground_dep_live_pad_name(uname.as_str());
                        let Ok(sib) = Airbase::get_by_name(spctx.lua(), live) else {
                            continue;
                        };
                        if !sib.is_exist().unwrap_or(false) {
                            continue;
                        }
                        let _ = sib.set_coalition(side);
                        if let Ok(sid) = sib.object_id() {
                            if !airbases.contains(&sid) {
                                airbases.push(sid);
                            }
                        }
                    }
                }
            }
        }
        self.ephemeral.airbase_by_oid.insert(oid, airbase_oid);
        self.ephemeral.airbases_by_oid.insert(oid, airbases);
        if !self.ephemeral.defer_initial_hub_distribute {
            if matches!(
                &objective!(self, oid)?.kind,
                ObjectiveKind::Farp { mobile: false, .. }
            ) {
                self.finish_dynamic_farp_warehouse(lua, &oid)
                    .context("initializing dynamic FARP warehouse")?;
            }
        }
        self.mark_farp_threatened_by_nearby_enemy_ground(oid)?;
        self.setup_supply_lines().context("setup supply lines")?;
        if !self.ephemeral.defer_initial_hub_distribute {
            let mut trs = self
                .deliver_supplies_from_logistics_hubs(lua)
                .context("distributing supplies")?;
            trs.retain(|t| t.target() != oid);
            match &mut self.ephemeral.logistics_stage {
                LogiStage::ExecuteTransfers { transfers } => transfers.extend(trs),
                stage @ (LogiStage::Complete { .. }
                | LogiStage::Init
                | LogiStage::SyncFromWarehouses { .. }
                | LogiStage::SyncToWarehouses { .. }) => {
                    *stage = LogiStage::ExecuteTransfers { transfers: trs };
                }
            }
            if matches!(
                &objective!(self, oid)?.kind,
                ObjectiveKind::Farp { mobile: false, .. }
            ) {
                self.apply_dep_farp_virtual_stock_to_dcs(lua, &oid)
                    .context("re-applying DEP FARP initial DCS stock after hub staging")?;
            }
        }
        self.ephemeral
            .create_objective_markup(&self.persisted, objective!(self, oid)?);
        self.flush_markup_messages(lua)
            .context("markup after DEP FARP deploy")?;
        self.ephemeral.dirty();
        Ok(oid)
    }

    /// Spawn/restore: enemy ground within `ground_vehicle_cull_distance` → threatened.
    pub(super) fn mark_farp_threatened_by_nearby_enemy_ground(
        &mut self,
        oid: ObjectiveId,
    ) -> Result<()> {
        let ground_cull = (self.ephemeral.cfg.ground_vehicle_cull_distance as f64).powi(2);
        let (owner, center) = {
            let obj = objective!(self, oid)?;
            (obj.owner, obj.zone.pos())
        };
        let mut threatened = false;
        let mut near: SmallVec<[UnitId; 32]> = smallvec![];
        for (uid, unit) in &self.persisted.units {
            if unit.dead || unit.side == owner {
                continue;
            }
            let air = unit.tags.0.contains(UnitTag::Aircraft)
                || unit.tags.0.contains(UnitTag::Helicopter);
            if air {
                continue;
            }
            let dist = na::distance_squared(&center.into(), &unit.pos.into());
            if dist <= ground_cull {
                near.push(*uid);
                // CSAR infantry: spawn proximity only, not objective threat
                if !self.persisted.csar_pilots.contains(&unit.group) {
                    threatened = true;
                }
            }
        }
        for uid in near {
            self.ephemeral
                .units_potentially_close_to_enemies
                .insert(uid);
        }
        if threatened {
            let now = Utc::now();
            let obj = objective_mut!(self, oid)?;
            if !obj.threatened {
                info!(
                    "DEP FARP {} threatened on spawn/scan (enemy ground within cull)",
                    obj.name
                );
            }
            obj.threatened = true;
            obj.last_threatened_ts = now;
            self.ephemeral.dirty();
        }
        Ok(())
    }

    pub(super) fn update_objective_status(
        &mut self,
        _lua: Option<MizLua>,
        oid: &ObjectiveId,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let kind = objective!(self, oid)?.kind.clone();
        let (health, logi, production, hp_sum, repair_need) = match &kind {
            ObjectiveKind::Production => {
                let obj = objective!(self, oid)?;
                let (p, sum, need) = self.compute_production_hp(obj)?;
                (100, 100, p, sum, need)
            }
            _ => {
                let obj = objective!(self, oid)?;
                let (h, l) = self.compute_objective_status(obj)?;
                (h, l, obj.production, obj.production_hp_sum, obj.production_repair_need)
            }
        };
        let (static_need, logi_need, spawnable_ok) = if matches!(kind, ObjectiveKind::Production)
        {
            (0u16, 0u16, true)
        } else {
            let obj = objective!(self, oid)?;
            (
                self.compute_static_repair_need(obj)?,
                self.compute_logi_repair_need(obj)?,
                self.compute_spawnable_logi_repaired(obj)?,
            )
        };
        let mut changed = false;
        let mut health_or_logi_changed = false;
        let mut production_changed = false;
        let threatened;
        {
            let obj = objective_mut!(self, oid)?;
            threatened = obj.threatened;
            let health_changed = obj.health != health;
            let logi_changed = obj.logi != logi;
            health_or_logi_changed = health_changed || logi_changed;
            changed |= health_or_logi_changed;
            obj.health = health;
            obj.logi = logi;
            if matches!(kind, ObjectiveKind::Production) {
                production_changed = obj.production != production
                    || obj.production_hp_sum != hp_sum
                    || obj.production_repair_need != repair_need;
                changed |= production_changed;
                obj.production = production;
                obj.production_hp_sum = hp_sum;
                obj.production_repair_need = repair_need;
            } else {
                changed |= obj.static_repair_need != static_need
                    || obj.logi_repair_need != logi_need
                    || obj.spawnable_logi_repaired != spawnable_ok;
                obj.static_repair_need = static_need;
                obj.logi_repair_need = logi_need;
                obj.spawnable_logi_repaired = spawnable_ok;
                if static_need == 0 && obj.static_repair_progress != 0 {
                    obj.static_repair_progress = 0;
                    changed = true;
                }
                if obj.static_repair > obj.static_repair_need {
                    obj.static_repair = obj.static_repair_need;
                    changed = true;
                }
                if spawnable_ok {
                    if obj.logi_repair != 0
                        || obj.logi_repair_work_left != 0
                        || obj.logi_repair_phases_left != 0
                    {
                        obj.logi_repair = 0;
                        obj.logi_repair_work_left = 0;
                        obj.logi_repair_phases_left = 0;
                        changed = true;
                    }
                }
            }
            if health_or_logi_changed {
                obj.last_change_ts = now;
            }
        }
        if health_or_logi_changed || production_changed {
            self.ephemeral.stat(Stat::ObjectiveHealth {
                id: *oid,
                last_change: now,
                health,
                logi,
                production: Some(production),
                threatened: Some(threatened),
            });
        }
        if let ObjectiveKind::Farp { .. } = &kind {
            if logi == 0 {
                self.delete_objective(oid)?;
                return Ok(());
            }
        }
        if changed {
            self.ephemeral.dirty();
        }
        if health != 100 || logi != 100 {
            debug!("objective {oid} health: {}, logi: {}", health, logi);
        }
        Ok(())
    }

    pub fn repair_objective(&mut self, oid: ObjectiveId, now: DateTime<Utc>) -> Result<()> {
        let obj = self
            .persisted
            .objectives
            .get(&oid)
            .ok_or_else(|| anyhow!("no such objective {:?}", oid))?;
        if let Some(groups) = obj.groups.get(&obj.owner) {
            let mut damaged_by_class: FxHashMap<ObjGroupClass, Vec<(GroupId, usize)>> =
                groups.into_iter().fold(
                    Ok(FxHashMap::default()),
                    |m: Result<FxHashMap<ObjGroupClass, Vec<(GroupId, usize)>>>, id| {
                        let mut m = m?;
                        let group = group!(self, id)?;
                        let mut damaged = 0;
                        for uid in &group.units {
                            damaged += if unit!(self, uid)?.dead { 1 } else { 0 };
                        }
                        if damaged > 0 {
                            m.entry(group.class).or_default().push((*id, damaged));
                            Ok(m)
                        } else {
                            Ok(m)
                        }
                    },
                )?;
            for class in [
                ObjGroupClass::Logi,
                ObjGroupClass::Services,
                ObjGroupClass::Sr,
                ObjGroupClass::Aaa,
                ObjGroupClass::Mr,
                ObjGroupClass::Lr,
                ObjGroupClass::Slr,
                ObjGroupClass::Armor,
                ObjGroupClass::Other,
            ] {
                if let Some(groups) = damaged_by_class.get_mut(&class) {
                    groups.sort_by_key(|(_, d)| *d); // pick the most damaged group
                    if let Some((gid, _)) = groups.pop() {
                        let group = group!(self, gid)?;
                        for uid in &group.units {
                            unit_mut!(self, uid)?.dead = false;
                        }
                        if obj.spawned || class == ObjGroupClass::Services {
                            self.ephemeral.push_spawn(gid)
                        }
                        self.update_objective_status(None, &oid, now)?;
                        self.ephemeral.dirty();
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    pub fn cull_or_respawn_objectives(
        &mut self,
        lua: MizLua,
        landcache: &mut LandCache,
        now: DateTime<Utc>,
    ) -> Result<(SmallVec<[ObjectiveId; 4]>, SmallVec<[ObjectiveId; 4]>)> {
        let land = Land::singleton(lua)?;
        let players = self
            .ephemeral
            .players_by_slot
            .values()
            .filter_map(|ucid| {
                let player = &self.persisted.players[ucid];
                let side = player.side;
                player
                    .current_slot
                    .as_ref()
                    .and_then(|(_, inst)| inst.as_ref())
                    .map(|inst| (side, inst.position.p, inst.velocity, inst.typ.clone()))
            })
            .collect::<SmallVec<[_; 64]>>();
        let cfg = Arc::clone(&self.ephemeral.cfg);
        let cull_distance = (cfg.unit_cull_distance as f64).powi(2);
        let mut is_close_to_enemies: FxHashSet<UnitId> = FxHashSet::default();
        let mut check_close_units = |units: &Map<UnitId, SpawnedUnit>,
                                     close_units: &FxHashSet<UnitId>,
                                     csar_pilots: &SetM<GroupId>,
                                     crates: &SetM<GroupId>,
                                     obj: &Objective,
                                     spawn: &mut bool,
                                     threat: &mut bool| {
            let ground_cull_distance =
                (cfg.ground_vehicle_cull_distance_for(&obj.kind) as f64).powi(2);
            for uid in close_units {
                let unit = units
                    .get(uid)
                    .ok_or_else(|| anyhow!("unknown unit {uid}"))?;
                if obj.owner != unit.side {
                    let air = unit.tags.0.contains(UnitTag::Aircraft)
                        || unit.tags.0.contains(UnitTag::Helicopter);
                    let unarmed = unit.tags.0.contains(UnitTag::Unarmed);
                    let csar = csar_pilots.contains(&unit.group);
                    let fowl_crate = crates.contains(&unit.group);
                    let cull_dist = if air {
                        cull_distance
                    } else {
                        ground_cull_distance
                    };
                    let dist = na::distance_squared(&obj.zone.pos().into(), &unit.pos.into());
                    if dist <= cull_dist {
                        // Crates/CSAR: no spawn keep-alive (would reveal presence).
                        if !csar && !fowl_crate {
                            *spawn = true;
                        }
                        if unarmed || csar {
                        } else if air {
                            let threat_dist =
                                (cfg.threatened_distance[unit.typ.as_str()] as f64).powi(2);
                            if dist <= threat_dist {
                                *threat = true
                            }
                        } else {
                            *threat = true;
                        }
                        is_close_to_enemies.insert(*uid);
                    }
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        let mut check_close_players = |obj: &Objective,
                                       pos3: Vector3,
                                       spawn: &mut bool,
                                       threat: &mut bool| {
            for (side, pos, v, typ) in &players {
                if obj.owner != *side {
                    let threat_dist = (cfg.threatened_distance[typ] as f64).powi(2);
                    let ppos = Vector2::new(pos.x, pos.z);
                    let (future_ppos30, future_ppos60) = {
                        let pos30 = pos.0 + (v * 30.);
                        let pos60 = pos.0 + (v * 60.);
                        (
                            Vector2::new(pos30.x, pos30.z),
                            Vector2::new(pos60.x, pos60.z),
                        )
                    };
                    let obj_pos = obj.zone.pos();
                    let dist = na::distance_squared(&obj_pos.into(), &ppos.into());
                    let fdist30 = na::distance_squared(&obj_pos.into(), &future_ppos30.into());
                    let fdist60 = na::distance_squared(&obj_pos.into(), &future_ppos60.into());
                    if dist <= cull_distance || fdist30 <= cull_distance || fdist60 <= cull_distance
                    {
                        *spawn = true;
                    }
                    if dist <= threat_dist {
                        if landcache.is_visible(&land, dist.sqrt(), pos3, pos.0)? {
                            *threat = true;
                        }
                    }
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        let mut became_threatened: SmallVec<[ObjectiveId; 4]> = smallvec![];
        let mut became_clear: SmallVec<[ObjectiveId; 4]> = smallvec![];
        let cooldown = Duration::seconds(self.ephemeral.cfg.threatened_cooldown as i64);
        for (oid, obj) in self.persisted.objectives.iter_mut_cow() {
            let mut spawn = false;
            let mut is_threatened = false;
            let pos3 = obj.threat_pos3;
            if let Err(e) = check_close_players(obj, pos3, &mut spawn, &mut is_threatened) {
                error!("failed to check for close players {} {e}", obj.id)
            }
            if let Err(e) = check_close_units(
                &self.persisted.units,
                &self.ephemeral.units_potentially_close_to_enemies,
                &self.persisted.csar_pilots,
                &self.persisted.crates,
                obj,
                &mut spawn,
                &mut is_threatened,
            ) {
                error!("failed to check close units {} {e}", obj.id)
            }
            if spawn {
                obj.last_activate = now;
            }
            if is_threatened {
                if !obj.threatened {
                    became_threatened.push(*oid);
                }
                obj.threatened = true;
                obj.last_threatened_ts = now;
                self.ephemeral.dirty = true;
            } else {
                if now - obj.last_threatened_ts >= cooldown {
                    if obj.threatened {
                        became_clear.push(*oid);
                    }
                    obj.threatened = false;
                    self.ephemeral.dirty = true;
                }
            }
            if !obj.spawned && spawn {
                obj.spawned = true;
                let mut wave: SmallVec<[(u8, GroupId); 32]> = smallvec![];
                for gid in obj.groups.get(&obj.owner).unwrap_or(&Set::new()) {
                    let group = group!(self, gid)?;
                    let farp = obj.kind.is_farp();
                    if !farp
                        && !group.class.is_services()
                        && !group.class.is_me_objective_static()
                    {
                        for uid in &group.units {
                            let unit = unit_mut!(self, uid)?;
                            if !obj.zone.contains(unit.pos) {
                                unit.pos = unit.spawn_pos;
                                unit.position = unit.spawn_position;
                            }
                        }
                        wave.push((group.class.spawn_queue_priority(), *gid));
                    }
                }
                // High priority (Slr, then Lr) first within this activate wave.
                wave.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                for (_, gid) in wave {
                    self.ephemeral.push_spawn(gid);
                }
            } else if obj.spawned
                && !spawn
                && !obj.threatened
                && now - obj.last_activate >= Duration::seconds(cfg.cull_after as i64)
            {
                obj.spawned = false;
                let mut wave: SmallVec<[(u8, GroupId, Despawn); 32]> = smallvec![];
                for gid in obj.groups.get(&obj.owner).unwrap_or(&Set::new()) {
                    let group = group!(self, gid)?;
                    let farp = obj.kind.is_farp();
                    let services = group.class.is_services();
                    let me_static = group.class.is_me_objective_static();
                    if !farp && !services && !me_static && group_health!(self, gid)?.0 > 0 {
                        let pri = group.class.spawn_queue_priority();
                        match group.kind {
                            Some(_) => {
                                if let Some(oid) = self.ephemeral.object_id_by_gid.get(gid) {
                                    wave.push((pri, *gid, Despawn::Group(oid.clone())));
                                }
                            }
                            None => {
                                for uid in &group.units {
                                    let unit = unit!(self, uid)?;
                                    wave.push((pri, *gid, Despawn::Static(unit.name.clone())));
                                }
                            }
                        }
                    }
                }
                // Low priority first on cull (Aaa/other before Lr).
                wave.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                for (_, gid, ds) in wave {
                    self.ephemeral.push_despawn(gid, ds);
                }
            } else if spawn != obj.enabled {
                obj.enabled = spawn;
                for gid in obj.groups.get(&obj.owner).unwrap_or(&Set::new()) {
                    if let Some(oid) = self.ephemeral.object_id_by_gid.get(gid) {
                        let group = match Group::get_instance(lua, oid) {
                            Ok(group) => group,
                            Err(e) => {
                                warn!("could not get group {gid} {e:?}");
                                continue;
                            }
                        };
                        group
                            .get_controller()
                            .context("get controller")?
                            .set_on_off(spawn)
                            .context("enable/disable ai")?
                    }
                }
            }
        }
        self.ephemeral
            .units_potentially_close_to_enemies
            .retain(|uid| is_close_to_enemies.contains(uid));
        for oid in became_threatened.iter().chain(became_clear.iter()) {
            if let Ok(obj) = objective!(self, oid) {
                let production = match &obj.kind {
                    ObjectiveKind::Logistics => {
                        super::logistics::effective_hub_production(
                            &self.ephemeral.cfg,
                            &self.persisted,
                            obj,
                        )
                    }
                    _ => obj.production,
                };
                self.ephemeral.stat(Stat::ObjectiveHealth {
                    id: *oid,
                    last_change: now,
                    health: obj.health,
                    logi: obj.logi,
                    production: Some(production),
                    threatened: Some(obj.threatened),
                });
            }
        }
        Ok((became_threatened, became_clear))
    }

    pub fn repair_services(
        &mut self,
        side: Side,
        now: DateTime<Utc>,
        oid: ObjectiveId,
    ) -> Result<()> {
        let obj = objective_mut!(self, oid)?;
        // despawn the previous services
        for side in [Side::Neutral, side.opposite()] {
            if let Some(groups) = obj.groups.get(&side) {
                for gid in groups {
                    if let Some(group) = self.persisted.groups.get(gid) {
                        if group.class.is_services() {
                            if let Some(oid) = self.ephemeral.object_id_by_gid.get(gid) {
                                self.ephemeral
                                    .push_despawn(*gid, Despawn::Group(oid.clone()))
                            }
                        }
                    }
                }
            }
        }
        for gid in maybe!(obj.groups, &side, "side group")? {
            let group = group_mut!(self, gid)?;
            if group.class.is_services() {
                for uid in &group.units {
                    unit_mut!(self, uid)?.dead = false;
                }
                self.ephemeral
                    .delayspawnq
                    .entry(now + Duration::minutes(3))
                    .or_default()
                    .push(*gid);
            }
        }
        self.update_objective_status(None, &oid, now)
    }

    /// Revive up to `count` dead spawnable Logi units (or ground DEP FARP components) for `side`.
    fn repair_n_spawnable_logi_units(
        &mut self,
        side: Side,
        oid: ObjectiveId,
        mut count: usize,
    ) -> Result<usize> {
        if count == 0 {
            return Ok(0);
        }
        let obj = objective!(self, oid)?;
        let spawned = obj.spawned;
        let ground_dep = obj.is_ground_dep_farp();
        let gids: SmallVec<[GroupId; 16]> = maybe!(&obj.groups, &side, "side group")?
            .into_iter()
            .copied()
            .collect();
        let mut repaired = 0usize;
        for gid in gids {
            let group = group!(self, gid)?;
            if !ground_dep && !group.class.is_logi() {
                continue;
            }
            let uids: SmallVec<[UnitId; 16]> = group.units.into_iter().copied().collect();
            let mut touched = false;
            for uid in uids {
                if count == 0 {
                    break;
                }
                let unit = unit_mut!(self, uid)?;
                if unit.dead {
                    unit.dead = false;
                    count -= 1;
                    repaired += 1;
                    touched = true;
                }
            }
            // Ground DEP FARP groups stay world-side even when objective.spawned flips.
            if touched && (spawned || ground_dep) {
                self.ephemeral.push_spawn(gid);
            }
            if count == 0 {
                break;
            }
        }
        Ok(repaired)
    }

    /// One full crate of spawnable Logi work (legacy step size).
    pub fn repair_one_logi_step(
        &mut self,
        side: Side,
        now: DateTime<Utc>,
        oid: ObjectiveId,
    ) -> Result<()> {
        let obj = objective!(self, oid)?;
        let (_, per_crate) = self.spawnable_logi_repair_stats(obj)?;
        self.repair_n_spawnable_logi_units(side, oid, per_crate)?;
        self.update_objective_status(None, &oid, now)
    }

    /// Instant floor used by capture grace: revive until Logi % >= `min_pct`.
    pub fn repair_logi_to_min_pct(
        &mut self,
        side: Side,
        now: DateTime<Utc>,
        oid: ObjectiveId,
        min_pct: u8,
    ) -> Result<()> {
        if min_pct == 0 {
            return self.update_objective_status(None, &oid, now);
        }
        for _ in 0..256 {
            let obj = objective!(self, oid)?;
            if obj.logi >= min_pct {
                break;
            }
            let (dead, _) = self.spawnable_logi_repair_stats(obj)?;
            if dead == 0 {
                break;
            }
            if self.repair_n_spawnable_logi_units(side, oid, 1)? == 0 {
                break;
            }
            self.update_objective_status(None, &oid, now)?;
        }
        self.update_objective_status(None, &oid, now)
    }

    pub fn enqueue_logi_repair_crate(
        &mut self,
        oid: ObjectiveId,
        now: DateTime<Utc>,
    ) -> Result<(u16, u16)> {
        let rate = self.ephemeral.cfg.logi_repair_rate_seconds;
        let phases = self.ephemeral.cfg.logi_repair_phases.max(1);
        let phase_secs = (rate / phases).max(1);
        let obj = objective_mut!(self, oid)?;
        if !obj.can_queue_logi_repair_crate() {
            bail!("spawnable logi repair queue is full or not needed");
        }
        if obj.logi_repair == 0 && obj.logi_repair_phases_left == 0 {
            obj.logi_repair_due = now + Duration::seconds(phase_secs as i64);
        }
        obj.logi_repair = obj.logi_repair.saturating_add(1);
        Ok((obj.logi_repair, obj.logi_repair_need))
    }

    pub fn maybe_do_logi_repairs(&mut self, now: DateTime<Utc>) -> Result<()> {
        let rate = self.ephemeral.cfg.logi_repair_rate_seconds;
        if rate == 0 {
            return Ok(());
        }
        let phases_cfg = self.ephemeral.cfg.logi_repair_phases.max(1);
        let phase_secs = (rate / phases_cfg).max(1);
        let interval = Duration::seconds(phase_secs as i64);
        let oids: Vec<ObjectiveId> = self
            .persisted
            .objectives
            .into_iter()
            .filter(|(_, obj)| {
                !matches!(obj.kind, ObjectiveKind::Production)
                    && (obj.logi_repair > 0 || obj.logi_repair_phases_left > 0)
                    && now >= obj.logi_repair_due
            })
            .map(|(id, _)| *id)
            .collect();
        for oid in oids {
            let side = objective!(self, oid)?.owner;
            let (dead, per_crate) = {
                let obj = objective!(self, oid)?;
                self.spawnable_logi_repair_stats(obj)?
            };
            if dead == 0 {
                let obj = objective_mut!(self, oid)?;
                obj.logi_repair = 0;
                obj.logi_repair_work_left = 0;
                obj.logi_repair_phases_left = 0;
                self.update_objective_status(None, &oid, now)?;
                if let Some(obj) = self.persisted.objectives.get(&oid) {
                    self.ephemeral
                        .update_objective_markup(&self.persisted, obj, &[]);
                }
                continue;
            }

            let mut phases_left = objective!(self, oid)?.logi_repair_phases_left;
            let mut work_left = objective!(self, oid)?.logi_repair_work_left;
            if phases_left == 0 {
                if objective!(self, oid)?.logi_repair == 0 {
                    continue;
                }
                work_left = (per_crate.min(dead)) as u16;
                if work_left == 0 {
                    let obj = objective_mut!(self, oid)?;
                    obj.logi_repair = obj.logi_repair.saturating_sub(1);
                    obj.logi_repair_due = now + interval;
                    continue;
                }
                phases_left = phases_cfg as u16;
                let obj = objective_mut!(self, oid)?;
                obj.logi_repair_work_left = work_left;
                obj.logi_repair_phases_left = phases_left;
            }

            // Divmod: remainder distributed to early phases.
            let n = if phases_left <= 1 {
                work_left
            } else {
                let base = work_left / phases_left;
                let rem = work_left % phases_left;
                base + u16::from(rem > 0)
            };
            let repaired = self.repair_n_spawnable_logi_units(side, oid, n as usize)? as u16;
            let mut leftover = 0u16;
            {
                let obj = objective_mut!(self, oid)?;
                obj.logi_repair_work_left = work_left.saturating_sub(repaired);
                obj.logi_repair_phases_left = phases_left.saturating_sub(1);
                obj.logi_repair_due = now + interval;
                if obj.logi_repair_phases_left == 0 {
                    leftover = obj.logi_repair_work_left;
                    obj.logi_repair_work_left = 0;
                    obj.logi_repair = obj.logi_repair.saturating_sub(1);
                }
            }
            if leftover > 0 {
                self.repair_n_spawnable_logi_units(side, oid, leftover as usize)?;
            }
            self.update_objective_status(None, &oid, now)?;
            if let Some(obj) = self.persisted.objectives.get(&oid) {
                self.ephemeral
                    .update_objective_markup(&self.persisted, obj, &[]);
            }
        }
        Ok(())
    }

    pub fn maybe_do_production_repairs(
        &mut self,
        lua: MizLua,
        spctx: &SpawnCtx,
        idx: &MizIndex,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let rate = self.ephemeral.cfg.production_repair_rate_seconds;
        if rate == 0 {
            return Ok(());
        }
        let interval = Duration::seconds(rate as i64);
        let oids: Vec<ObjectiveId> = self
            .persisted
            .objectives
            .into_iter()
            .filter(|(_, obj)| {
                matches!(obj.kind, ObjectiveKind::Production)
                    && obj.production_repair > 0
                    && obj.production < 100
                    && now >= obj.production_repair_due
            })
            .map(|(id, _)| *id)
            .collect();
        let mut refreshed = false;
        for oid in oids {
            if self.repair_one_production_factory(lua, spctx, idx, oid, now)? {
                let obj = objective_mut!(self, oid)?;
                obj.production_repair = obj.production_repair.saturating_sub(1);
                obj.production_repair_due = now + interval;
            }
            self.update_objective_status(None, &oid, now)?;
            refreshed = true;
        }
        if refreshed {
            self.refresh_hub_production_from_opr()
                .context("hub production after OPR repair")?;
        }
        Ok(())
    }

    fn repair_one_production_factory(
        &mut self,
        lua: MizLua,
        spctx: &SpawnCtx,
        idx: &MizIndex,
        oid: ObjectiveId,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        use super::objective::ObjGroupClass;
        use dcso3::{coalition::Static, static_object::StaticObject};

        let obj = objective!(self, oid)?;
        let side = obj.owner;
        let mut target: Option<UnitId> = None;
        let mut target_hp = 101u8;
        for gid in obj.groups.get(&side).into_iter().flatten() {
            let group = group!(self, gid)?;
            if group.class != ObjGroupClass::Production {
                continue;
            }
            for uid in &group.units {
                let unit = unit!(self, uid)?;
                let hp = if unit.dead { 0 } else { unit.hp_percent };
                if hp < target_hp {
                    target_hp = hp;
                    target = Some(*uid);
                }
            }
        }
        let Some(uid) = target else {
            return Ok(false);
        };
        if target_hp >= 100 {
            return Ok(false);
        }
        let (unit_name, template_name) = {
            let unit = unit!(self, uid)?;
            (unit.name.clone(), {
                let group = group!(self, unit.group)?;
                group.template_name.clone()
            })
        };
        if let Ok(Static::Static(st)) = StaticObject::get_by_name(lua, unit_name.as_str()) {
            let _ = st.destroy();
        }
        let tpl = spctx
            .get_template_ref(idx, GroupKind::Any, side, template_name.as_str())
            .with_context(|| format_compact!("OPR factory template {template_name}"))?;
        spctx
            .spawn(tpl)
            .with_context(|| format_compact!("respawning factory {unit_name}"))?;
        if let Some(unit) = self.persisted.units.get_mut_cow(&uid) {
            unit.dead = false;
            unit.hp_percent = 100;
        }
        self.ephemeral.dirty();
        let _ = (lua, now);
        Ok(true)
    }

    pub fn maybe_do_static_repairs(
        &mut self,
        lua: MizLua,
        spctx: &SpawnCtx,
        idx: &MizIndex,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let rate = self.ephemeral.cfg.static_repair_rate_seconds;
        if rate == 0 {
            return Ok(());
        }
        let interval = Duration::seconds(rate as i64);
        let oids: Vec<ObjectiveId> = self
            .persisted
            .objectives
            .into_iter()
            .filter(|(_, obj)| {
                !matches!(obj.kind, ObjectiveKind::Production)
                    && obj.spawnable_logi_repaired
                    && obj.static_repair > 0
                    && obj.static_repair_need > 0
                    && now >= obj.static_repair_due
            })
            .map(|(id, _)| *id)
            .collect();
        for oid in oids {
            if self.repair_one_objective_static(lua, spctx, idx, oid, now)? {
                let obj = objective_mut!(self, oid)?;
                obj.static_repair = obj.static_repair.saturating_sub(1);
                obj.static_repair_due = now + interval;
            }
            self.update_objective_status(None, &oid, now)?;
            if let Some(obj) = self.persisted.objectives.get(&oid) {
                self.ephemeral
                    .update_objective_markup(&self.persisted, obj, &[]);
            }
        }
        Ok(())
    }

    /// Respawn one ME objective static under `owner` (ME template side kept for lookup).
    fn respawn_objective_static_with_owner(
        &mut self,
        lua: MizLua,
        spctx: &SpawnCtx,
        idx: &MizIndex,
        uid: UnitId,
        owner: Side,
    ) -> Result<()> {
        use dcso3::{coalition::Static, static_object::StaticObject};

        let (unit_name, template_name, gid, preferred_tpl) = {
            let unit = unit!(self, uid)?;
            let group = group!(self, unit.group)?;
            (
                unit.name.clone(),
                group.template_name.clone(),
                unit.group,
                group.template_side.unwrap_or(group.side),
            )
        };
        let me_side = resolve_static_template_side(
            spctx,
            idx,
            template_name.as_str(),
            preferred_tpl,
        )
        .with_context(|| format_compact!("objective static template {template_name}"))?;
        {
            let group = group_mut!(self, gid)?;
            if group.template_side != Some(me_side) {
                group.template_side = Some(me_side);
            }
        }
        if let Ok(Static::Static(st)) = StaticObject::get_by_name(lua, unit_name.as_str()) {
            if let Ok(id) = st.object_id() {
                self.ephemeral.uid_by_static.remove(&id);
            }
            let _ = st.destroy();
        }
        let mut tpl = spctx
            .get_template(idx, GroupKind::Any, me_side, template_name.as_str())
            .with_context(|| format_compact!("objective static template {template_name}"))?;
        tpl.country = coalition_country_for_side(lua, owner)?;
        tpl.side = owner;
        spctx
            .spawn(tpl)
            .with_context(|| format_compact!("respawning objective static {unit_name}"))?;
        let old_side = {
            let group = group_mut!(self, gid)?;
            let old = group.side;
            group.side = owner;
            old
        };
        if let Some(unit) = self.persisted.units.get_mut_cow(&uid) {
            unit.dead = false;
            unit.hp_percent = 100;
            unit.side = owner;
        }
        if old_side != owner {
            if let Some(oid) = self.persisted.objectives_by_group.get(&gid).copied() {
                let obj = objective_mut!(self, oid)?;
                if let Some(set) = obj.groups.get_mut_cow(&old_side) {
                    set.remove_cow(&gid);
                }
                obj.groups.get_or_default_cow(owner).insert_cow(gid);
            }
            if let Some(set) = self.persisted.groups_by_side.get_mut_cow(&old_side) {
                set.remove_cow(&gid);
            }
            self.persisted
                .groups_by_side
                .get_or_default_cow(owner)
                .insert_cow(gid);
        }
        if let Ok(Static::Static(st)) = StaticObject::get_by_name(lua, unit_name.as_str()) {
            if let Ok(id) = st.object_id() {
                self.ephemeral.uid_by_static.insert(id, uid);
            }
            if let Some(l0) = st.try_get_life0() {
                if let Some(unit) = self.persisted.units.get_mut_cow(&uid) {
                    unit.static_max_life = l0;
                }
            }
        }
        self.ephemeral.dirty();
        Ok(())
    }

    /// Living ME objective statics whose DCS coalition != objective owner → respawn.
    pub(super) fn realign_me_objective_static_owners(
        &mut self,
        lua: MizLua,
        spctx: &SpawnCtx,
        idx: &MizIndex,
        only_oids: Option<&[ObjectiveId]>,
    ) -> Result<()> {
        use dcso3::{coalition::Static, static_object::StaticObject};

        let mut to_fix: SmallVec<[(UnitId, Side); 16]> = smallvec![];
        for (uid, unit) in &self.persisted.units {
            if unit.dead {
                continue;
            }
            let Some(group) = self.persisted.groups.get(&unit.group) else {
                continue;
            };
            if group.class != ObjGroupClass::ObjectiveStatic {
                continue;
            }
            let Some(oid) = self.persisted.objectives_by_group.get(&unit.group).copied() else {
                continue;
            };
            if let Some(filter) = only_oids {
                if !filter.contains(&oid) {
                    continue;
                }
            }
            let owner = objective!(self, oid)?.owner;
            match StaticObject::get_by_name(lua, unit.name.as_str()) {
                Ok(Static::Static(st)) => {
                    if st.get_coalition()? != owner {
                        to_fix.push((*uid, owner));
                    }
                }
                Ok(Static::Airbase(_)) | Err(_) => {}
            }
        }
        for (uid, owner) in &to_fix {
            self.respawn_objective_static_with_owner(lua, spctx, idx, *uid, *owner)?;
        }
        if !to_fix.is_empty() {
            info!(
                "realigned {} ME objective static(s) to objective owner coalition",
                to_fix.len()
            );
        }
        Ok(())
    }

    fn repair_one_objective_static(
        &mut self,
        lua: MizLua,
        spctx: &SpawnCtx,
        idx: &MizIndex,
        oid: ObjectiveId,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let owner = objective!(self, oid)?.owner;
        let gids: SmallVec<[GroupId; 16]> = objective!(self, oid)?
            .groups
            .into_iter()
            .flat_map(|(_, gs)| gs.into_iter().copied())
            .collect();
        let mut targets: SmallVec<[(UnitId, i64, CompactString, u16); 8]> = smallvec![];
        for gid in &gids {
            let group = group!(self, gid)?;
            if group.class != ObjGroupClass::ObjectiveStatic {
                continue;
            }
            for uid in &group.units {
                let unit = unit!(self, uid)?;
                if unit.dead {
                    targets.push((
                        *uid,
                        self.objective_static_durability(unit),
                        CompactString::from(unit.name.as_str()),
                        self.objective_static_repair_crate_cost(unit),
                    ));
                }
            }
        }
        targets.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)));
        let Some((uid, _, _, cost)) = targets.first().cloned() else {
            return Ok(false);
        };
        let progress = objective!(self, oid)?
            .static_repair_progress
            .saturating_add(1);
        if progress >= cost {
            self.respawn_objective_static_with_owner(lua, spctx, idx, uid, owner)?;
            objective_mut!(self, oid)?.static_repair_progress = 0;
        } else {
            objective_mut!(self, oid)?.static_repair_progress = progress;
        }
        let _ = now;
        Ok(true)
    }

    pub fn maybe_do_repairs(&mut self, now: DateTime<Utc>) -> Result<()> {
        let to_repair = self
            .persisted
            .objectives
            .into_iter()
            .filter_map(|(oid, obj)| {
                let logi = obj.logi as f32 / 100.;
                let repair_time = self.ephemeral.cfg.repair_time as f32 / logi;
                if repair_time < i64::MAX as f32 {
                    let repair_time = Duration::seconds(repair_time as i64);
                    if obj.health < 100 && (now - obj.last_change_ts) >= repair_time {
                        Some(*oid)
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        for oid in to_repair {
            self.repair_objective(oid, now)?
        }
        Ok(())
    }

    pub fn capturable_objectives(&self) -> SmallVec<[ObjectiveId; 1]> {
        let mut cap = smallvec![];
        for (oid, obj) in &self.persisted.objectives {
            if obj.captureable() {
                cap.push(*oid)
            }
        }
        cap
    }

    /// Land hubs (AB/FOB/LO) and naval carriers owned by Blue/Red.
    fn side_land_and_carrier_counts(&self) -> [(Side, u32, u32); 2] {
        let mut blue_land = 0u32;
        let mut blue_car = 0u32;
        let mut red_land = 0u32;
        let mut red_car = 0u32;
        for (_, obj) in &self.persisted.objectives {
            match &obj.kind {
                ObjectiveKind::Airbase | ObjectiveKind::Fob | ObjectiveKind::Logistics => {
                    match obj.owner {
                        Side::Blue => blue_land += 1,
                        Side::Red => red_land += 1,
                        Side::Neutral => {}
                    }
                }
                ObjectiveKind::Farp { mobile: true, .. } => match obj.owner {
                    Side::Blue => blue_car += 1,
                    Side::Red => red_car += 1,
                    Side::Neutral => {}
                },
                ObjectiveKind::Farp { mobile: false, .. } | ObjectiveKind::Production => {}
            }
        }
        [
            (Side::Blue, blue_land, blue_car),
            (Side::Red, red_land, red_car),
        ]
    }

    fn coalition_panel_name(side: Side) -> &'static str {
        match side {
            Side::Red => "Red coalition",
            Side::Blue => "Blue coalition",
            Side::Neutral => "Neutral",
        }
    }

    /// Enter / clear carrier last stand from current objective ownership.
    pub fn sync_carrier_last_stand(&mut self) {
        let Some(n) = self.ephemeral.cfg.carrier_last_stand_rounds_effective() else {
            return;
        };
        let round = self.persisted.carrier_last_stand.round;
        if round == 0 {
            return;
        }
        let counts = self.side_land_and_carrier_counts();
        let active = self.persisted.carrier_last_stand.side;

        if let Some(side) = active {
            let (land, car) = counts
                .iter()
                .find(|(s, _, _)| *s == side)
                .map(|(_, l, c)| (*l, *c))
                .unwrap_or((0, 0));
            if land > 0 {
                self.persisted.carrier_last_stand.side = None;
                self.persisted.carrier_last_stand.started_round = 0;
                self.ephemeral.dirty();
                self.ephemeral.msgs().panel_to_all(
                    30,
                    true,
                    format_compact!(
                        "{} secured a ground objective. Carrier last stand cancelled.",
                        Self::coalition_panel_name(side)
                    ),
                );
                return;
            }
            if car == 0 {
                self.persisted.carrier_last_stand.side = None;
                self.persisted.carrier_last_stand.started_round = 0;
                self.ephemeral.dirty();
                return;
            }
            return;
        }

        for (side, land, car) in counts {
            if land == 0 && car > 0 {
                let deadline = round.saturating_add(n);
                self.persisted.carrier_last_stand.side = Some(side);
                self.persisted.carrier_last_stand.started_round = round;
                self.ephemeral.dirty();
                self.ephemeral.msgs().panel_to_all(
                    60,
                    true,
                    format_compact!(
                        "{} holds only carrier(s). Last stand: capture a ground objective by the end of round {deadline} (current round {round}, +{n} more) or lose.",
                        Self::coalition_panel_name(side)
                    ),
                );
                break;
            }
        }
    }

    /// If last stand deadline passed, return the losing side.
    fn carrier_last_stand_expired_loser(&self) -> Option<Side> {
        let n = self.ephemeral.cfg.carrier_last_stand_rounds_effective()?;
        let st = &self.persisted.carrier_last_stand;
        let side = st.side?;
        if st.round == 0 || st.started_round == 0 {
            return None;
        }
        let deadline = st.started_round.saturating_add(n);
        if st.round > deadline {
            Some(side)
        } else {
            None
        }
    }

    pub fn check_victory(&mut self, now: DateTime<Utc>) -> Option<Side> {
        self.ephemeral.cfg.auto_reset.and_then(|vc| {
            if let Some((vts, side)) = self.ephemeral.victory {
                let delay = Duration::seconds(vc.delay as i64);
                let elapsed = now - vts;
                if elapsed >= delay {
                    return Some(side);
                } else {
                    let secs_left = (delay - elapsed).num_seconds().max(0);
                    self.ephemeral.msgs().panel_to_all(
                        10,
                        true,
                        format_compact!(
                            "{} has won. The server will reset in {secs_left}s",
                            Self::coalition_panel_name(side)
                        ),
                    );
                    return None;
                }
            }

            self.sync_carrier_last_stand();

            if let Some(loser) = self.carrier_last_stand_expired_loser() {
                let winner = loser.opposite();
                self.persisted.carrier_last_stand.side = None;
                self.persisted.carrier_last_stand.started_round = 0;
                self.ephemeral.victory = Some((now, winner));
                self.ephemeral.dirty();
                self.ephemeral.msgs().panel_to_all(
                    60,
                    true,
                    format_compact!(
                        "{} failed carrier last stand. {} has won.",
                        Self::coalition_panel_name(loser),
                        Self::coalition_panel_name(winner)
                    ),
                );
                return None;
            }

            if let Some(side) = self.persisted.carrier_last_stand.side {
                if let Some(n) = self.ephemeral.cfg.carrier_last_stand_rounds_effective() {
                    let started = self.persisted.carrier_last_stand.started_round;
                    let round = self.persisted.carrier_last_stand.round;
                    let deadline = started.saturating_add(n);
                    self.ephemeral.msgs().panel_to_all(
                        10,
                        true,
                        format_compact!(
                            "{} carrier last stand: capture a ground objective by end of round {deadline} (now round {round}, +{n} from start).",
                            Self::coalition_panel_name(side)
                        ),
                    );
                }
            }

            let VictoryCondition::MapOwned { fraction } = vc.condition;
            let (blue, red, neutral, total) = self.persisted.objectives.into_iter().fold(
                (0., 0., 0., 0.),
                |(blue, red, neutral, total), (_, obj)| {
                    // OPR + ground DEP FARP excluded; naval FARP (mobile) counts.
                    let counts = match &obj.kind {
                        ObjectiveKind::Airbase
                        | ObjectiveKind::Fob
                        | ObjectiveKind::Logistics => true,
                        ObjectiveKind::Farp { mobile: true, .. } => true,
                        ObjectiveKind::Farp { mobile: false, .. }
                        | ObjectiveKind::Production => false,
                    };
                    if !counts {
                        return (blue, red, neutral, total);
                    }
                    match obj.owner {
                        Side::Blue => (blue + 1., red, neutral, total + 1.),
                        Side::Red => (blue, red + 1., neutral, total + 1.),
                        Side::Neutral => (blue, red, neutral + 1., total + 1.),
                    }
                },
            );
            if total > 0. {
                if ((blue + neutral) / total) >= fraction {
                    self.ephemeral.victory = Some((now, Side::Blue));
                } else if ((red + neutral) / total) >= fraction {
                    self.ephemeral.victory = Some((now, Side::Red));
                }
            }
            None
        })
    }

    pub fn check_capture(
        &mut self,
        lua: MizLua,
        now: DateTime<Utc>,
    ) -> Result<SmallVec<[(Side, ObjectiveId); 1]>> {
        let mut captured: FxHashMap<ObjectiveId, Vec<(Side, Ucid, Option<ObjectiveId>, GroupId)>> =
            FxHashMap::default();
        for (oid, obj) in &self.persisted.objectives {
            if obj.captureable() {
                for gid in &self.persisted.troops {
                    let group = group!(self, gid)?;
                    match &group.origin {
                        DeployKind::Troop {
                            spec,
                            player,
                            origin,
                            ..
                        } if spec.can_capture => {
                            let in_range = group
                                .units
                                .into_iter()
                                .filter_map(|uid| self.persisted.units.get(uid))
                                .any(|u| obj.zone.contains(u.pos));
                            if in_range {
                                captured
                                    .entry(*oid)
                                    .or_default()
                                    .push((group.side, *player, *origin, *gid));
                            }
                        }
                        DeployKind::Crate { .. }
                        | DeployKind::Deployed { .. }
                        | DeployKind::Objective { .. }
                        | DeployKind::ObjectiveDeprecated
                        | DeployKind::Action { .. }
                        | DeployKind::Troop { .. }
                        | DeployKind::CsarPilot { .. } => (),
                    }
                }
            }
        }
        let mut actually_captured = smallvec![];
        let mut to_mark: SmallVec<[GroupId; 32]> = smallvec![];
        for (oid, gids) in captured {
            let (side, _, _, _) = gids.first().ok_or_else(|| anyhow!("no guid"))?;
            if gids.iter().all(|(s, _, _, _)| side == s) {
                let obj = objective_mut!(self, oid)?;
                let name = obj.name.clone();
                let previous_owner = obj.owner;
                let new_owner = *side;
                obj.spawned = false;
                obj.threatened = true;
                obj.last_threatened_ts = now;
                obj.last_activate = now;
                obj.owner = new_owner;
                if previous_owner != new_owner {
                    // Queued repairs belong to the previous owner; cancel on flip.
                    obj.static_repair = 0;
                    obj.static_repair_progress = 0;
                    obj.static_repair_due = now;
                    obj.logi_repair = 0;
                    obj.logi_repair_work_left = 0;
                    obj.logi_repair_phases_left = 0;
                    obj.logi_repair_due = now;
                }
                actually_captured.push((*side, oid));
                for gid in obj.groups.get(&obj.owner).unwrap_or(&Set::new()) {
                    to_mark.push(*gid);
                }
                for gid in obj.groups.get(&obj.owner.opposite()).unwrap_or(&Set::new()) {
                    if let Some(id) = self.ephemeral.group_marks.remove(gid) {
                        self.ephemeral.msgs.delete_mark(id)
                    }
                    for uid in &group!(self, gid)?.units {
                        if !unit!(self, uid)?.dead {
                            self.ephemeral
                                .units_potentially_close_to_enemies
                                .insert(*uid);
                        }
                    }
                }
                let set_owner = || -> Result<()> {
                    if let Some(abids) = self.ephemeral.airbases_by_oid.get(&oid) {
                        for abid in abids {
                            let airbase = Airbase::get_instance(lua, abid)
                                .context("getting captured airbase")?;
                            airbase
                                .set_coalition(*side)
                                .context("setting airbase coalition")?;
                        }
                        return Ok(());
                    }
                    let abid = self
                        .ephemeral
                        .airbase_by_oid
                        .get(&oid)
                        .ok_or_else(|| anyhow!("no airbase for objective {}", obj.name))?;
                    let airbase =
                        Airbase::get_instance(lua, abid).context("getting captured airbase")?;
                    airbase
                        .set_coalition(*side)
                        .context("setting airbase coalition")
                };
                set_owner()?;
                self.repair_logi_to_min_pct(*side, now, oid, 1)
                    .context("capture grace logi floor")?;
                self.repair_services(*side, now, oid)
                    .context("repairing captured airbase services")?;
                self.capture_warehouse(lua, oid, previous_owner)
                    .context("capturing warehouse")?;
                self.setup_supply_lines().context("setup supply lines")?;
                self.deliver_supplies_from_logistics_hubs(lua)
                    .context("delivering supplies")?;
                let mut ucids: SmallVec<[Ucid; 1]> = smallvec![];
                for (_, ucid, troop_origin, gid) in gids {
                    self.delete_group(&gid)
                        .context("deleting capturing troops")?;
                    if previous_owner != new_owner || troop_origin != Some(oid) {
                        if !ucids.contains(&ucid) {
                            ucids.push(ucid);
                        }
                    }
                }
                self.ephemeral.stat(Stat::Capture {
                    id: oid,
                    side: new_owner,
                    by: ucids.clone(),
                });
                self.campaign_on_capture(new_owner);
                self.campaign_top10_on_capture(&ucids);
                if let Some(points) = self.ephemeral.cfg.points.as_ref() {
                    let kind = objective!(self, oid)?.kind.clone();
                    let total = points.capture_points_for(&kind);
                    let ppp = (total as f32 / ucids.len() as f32).ceil() as i32;
                    let label = kind.name();
                    for ucid in &ucids {
                        self.adjust_points(
                            ucid,
                            ppp,
                            &format!("for capturing {name} ({label})"),
                        );
                    }
                }
                let obj = objective!(self, oid)?;
                self.ephemeral.create_objective_markup(&self.persisted, obj);
                self.ephemeral.dirty();
            }
        }
        if actually_captured.len() > 0 {
            if self.ephemeral.sync_front_line(&self.persisted) {
                self.ephemeral.request_objective_overlay_refresh();
            }
            self.ephemeral
                .prepare_objective_overlay_layer(&self.persisted);
            self.ephemeral.logistics_stage = LogiStage::SyncToWarehouses {
                objectives: self.warehouse_sync_objective_ids().into(),
            };
        }
        for gid in to_mark {
            if let Err(e) = self
                .mark_group(lua, &gid)
                .with_context(|| format_compact!("marking gid {gid} after capture"))
            {
                error!("{e:?}")
            }
        }
        if !actually_captured.is_empty() {
            let oids: SmallVec<[ObjectiveId; 1]> =
                actually_captured.iter().map(|(_, oid)| *oid).collect();
            let idx = self.ephemeral.miz_idx.clone();
            match SpawnCtx::new(lua) {
                Ok(spctx) => {
                    if let Err(e) = self.realign_me_objective_static_owners(
                        lua,
                        &spctx,
                        &idx,
                        Some(oids.as_slice()),
                    ) {
                        error!("realign ME objective statics after capture: {e:?}");
                    }
                }
                Err(e) => error!("spawn ctx after capture for static realign: {e:?}"),
            }
            self.sync_carrier_last_stand();
        }
        Ok(actually_captured)
    }

    pub fn update_objectives_markup(&mut self, lua: MizLua) -> Result<()> {
        let mut pos_update: SmallVec<[(ObjectiveId, String, bool); 8]> = smallvec![];
        for (id, obj) in &self.persisted.objectives {
            if let ObjectiveKind::Farp {
                mobile,
                pad_template,
                ..
            } = &obj.kind
                && let Zone::Circle { .. } = &obj.zone
            {
                pos_update.push((*id, pad_template.clone(), *mobile))
            }
        }
        let mut moved: SmallVec<[ObjectiveId; 8]> = smallvec![];
        let mut ground_zone_resync = false;
        for (oid, pad, mobile) in pos_update {
            let new_pos = mobile_farp_anchor_ground2(lua, pad.as_str()).or_else(|| {
                let uid = self.persisted.units_by_name.get(&pad)?;
                let unit = self.persisted.units.get(uid)?;
                Some(unit.pos)
            });
            let Some(new_pos) = new_pos else {
                continue;
            };
            let old_pos = match &objective!(self, oid)?.zone {
                Zone::Circle { pos, .. } => *pos,
                Zone::Quad { .. } => continue,
            };
            let pos_delta = (new_pos - old_pos).norm();
            if mobile {
                let speed = mobile_farp_speed_mps(lua, pad.as_str()).unwrap_or(0.);
                let was_underway = self.ephemeral.mobile_farp_underway.contains(&oid);
                let is_underway = speed >= MOBILE_FARP_UNDERWAY_SPEED_MPS
                    || pos_delta >= MOBILE_FARP_UNDERWAY_POS_DELTA_M;
                if is_underway {
                    self.ephemeral.mobile_farp_underway.insert(oid);
                } else {
                    self.ephemeral.mobile_farp_underway.remove(&oid);
                }
                let obj = objective_mut!(self, oid)?;
                if pos_delta > 1.0 {
                    apply_farp_zone_pos(obj, lua, new_pos);
                }
                if was_underway != is_underway || (!is_underway && pos_delta > 1.0) {
                    moved.push(oid);
                }
            } else if pos_delta >= GROUND_FARP_ZONE_SYNC_EPS_M {
                let obj = objective_mut!(self, oid)?;
                apply_farp_zone_pos(obj, lua, new_pos);
                moved.push(oid);
                ground_zone_resync = true;
            }
        }
        if ground_zone_resync {
            self.setup_supply_lines()
                .context("resync supply lines after ground DEP FARP zone sync")?;
        }
        let now = Utc::now();
        let mut mobile_farp_oids: SmallVec<[ObjectiveId; 8]> = smallvec![];
        let oids: Vec<ObjectiveId> = self
            .persisted
            .objectives
            .into_iter()
            .map(|(id, obj)| {
                if matches!(
                    &obj.kind,
                    ObjectiveKind::Farp {
                        mobile: true,
                        ..
                    }
                ) {
                    mobile_farp_oids.push(*id);
                }
                *id
            })
            .collect();
        for oid in &mobile_farp_oids {
            if let Err(e) = self.sync_mobile_farp_hull_hp_from_dcs(lua, *oid) {
                warn!("mobile FARP hull HP sync {oid:?}: {e:?}");
            }
        }
        for oid in oids {
            self.update_objective_status(None, &oid, now)?;
        }
        for (_, obj) in &self.persisted.objectives {
            self.ephemeral
                .update_objective_markup(&self.persisted, obj, &moved)
        }
        let underlay_dirty = self.ephemeral.sync_front_line(&self.persisted);
        if underlay_dirty {
            self.ephemeral.request_objective_overlay_refresh();
            if self.ephemeral.cfg.discord_map.front_line_map_active(self.ephemeral.cfg.front_line)
                && self.ephemeral.discord_map.is_some()
            {
                self.discord_map_debounce_post(now);
            }
        }
        self.ephemeral
            .prepare_objective_overlay_layer(&self.persisted);
        let net = dcso3::net::Net::singleton(lua).context("net for markup flush")?;
        let act = dcso3::trigger::Trigger::singleton(lua)
            .context("trigger for markup flush")?
            .action()
            .context("action for markup flush")?;
        while self.ephemeral.msgs.len() > 0 {
            self.ephemeral.msgs.process(100, &net, &act);
        }
        Ok(())
    }
}
