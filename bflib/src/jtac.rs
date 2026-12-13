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

use crate::{
    db::{Db, JtDesc, ai_air, group::SpawnedUnit, player::InstancedPlayer},
    landcache::LandCache,
};
use anyhow::{Context, Result, anyhow, bail};
use bfprotocols::{
    cfg::{UnitTag, UnitTags, Vehicle},
    db::{
        group::{GroupId, UnitId},
        objective::ObjectiveId,
    },
    stats::{DetectionSource, EnId, Stat},
};
use chrono::{Duration, prelude::*};
use compact_str::{CompactString, format_compact};
use dcso3::{
    LuaVec2, LuaVec3, MizLua, String, Vector2, Vector3, azumith2d, normal2,
    coalition::Side,
    controller::{
        ActionTyp, AltType, AttackParams, MissionPoint, PointType, Task, TurnMethod,
        VehicleFormation, WeaponExpend,
    },
    cvt_err, err,
    group::Group,
    land::Land,
    net::{SlotId, Ucid},
    object::{DcsObject, DcsOid},
    radians_to_degrees, simple_enum,
    spot::{ClassSpot, Spot},
    trigger::{MarkId, SmokeColor, Trigger},
    unit::{ClassUnit, Unit},
};
use enumflags2::BitFlags;
use fxhash::{FxBuildHasher, FxHashMap, FxHashSet};
use indexmap::IndexMap;
use log::{info, warn};
use mlua::{FromLua, IntoLua, Lua, Table, Value, prelude::LuaResult};
use rand::{Rng, thread_rng};
use serde::{Deserialize, Serialize};
use smallvec::{SmallVec, smallvec};
use std::{collections::hash_map::Entry, fmt, str::FromStr};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JtId {
    Group(GroupId),
    Slot(SlotId),
}

impl FromStr for JtId {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        if let Some(s) = s.strip_prefix("sl") {
            Ok(JtId::Slot(SlotId::Unit(s.parse()?)))
        } else {
            Ok(JtId::Group(s.parse()?))
        }
    }
}

impl<'lua> FromLua<'lua> for JtId {
    fn from_lua(value: Value<'lua>, lua: &'lua Lua) -> LuaResult<Self> {
        let tbl: Table = FromLua::from_lua(value, lua)?;
        match tbl.raw_get::<_, i64>("kind")? {
            0 => Ok(Self::Group(tbl.raw_get("id")?)),
            1 => Ok(Self::Slot(tbl.raw_get("id")?)),
            n => Err(err(&format_compact!("invalid jtid {n}"))),
        }
    }
}

impl<'lua> IntoLua<'lua> for JtId {
    fn into_lua(self, lua: &'lua Lua) -> LuaResult<Value<'lua>> {
        let tbl = lua.create_table()?;
        match self {
            Self::Group(id) => {
                tbl.raw_set("kind", 0)?;
                tbl.raw_set("id", id)?
            }
            Self::Slot(id) => {
                tbl.raw_set("kind", 1)?;
                tbl.raw_set("id", id)?;
            }
        }
        Ok(Value::Table(tbl))
    }
}

impl fmt::Display for JtId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Group(id) => write!(f, "{id}"),
            Self::Slot(id) => write!(f, "sl{id}"),
        }
    }
}

fn ui_jtac_dead(db: &mut Db, side: Side, gid: JtId) {
    db.ephemeral.msgs().panel_to_side(
        10,
        false,
        side,
        format_compact!("JTAC {gid} is no longer available"),
    )
}

fn objective_jtac_label(db: &Db, gid: JtId) -> Option<CompactString> {
    match gid {
        JtId::Group(g) if db.is_objective_jtac_group(&g) => db
            .objective_name_for_group(&g)
            .map(|n| format_compact!("{n} JTAC")),
        _ => None,
    }
}

/// Lower = prefer first for objective autofire (SPH before mortars / other).
fn arty_autofire_rank(db: &Db, gid: &GroupId) -> u8 {
    let Ok(g) = db.group(gid) else {
        return 100;
    };
    let mut best = 50u8;
    for uid in &g.units {
        let Ok(u) = db.unit(uid) else {
            continue;
        };
        let rank = match u.typ.as_str() {
            "M-109" | "SAU Akatsia" | "SAU Msta" | "SAU Gvozdika" | "SpGH_Dana" => 0,
            "2B11 mortar" => 1,
            _ => 20,
        };
        best = best.min(rank);
    }
    best
}

fn objective_jtac_culled(db: &Db, gid: &JtId) -> bool {
    match gid {
        JtId::Group(g) => {
            db.is_objective_jtac_group(g)
                && db.persisted.groups.get(g).is_some()
                && !db.group_instanced(g)
        }
        JtId::Slot(_) => false,
    }
}

simple_enum!(AdjustmentDir, u8, [
    Short => 0,
    Long => 1,
    Left => 2,
    Right => 3
]);

/// Per-battery fire solution offset (PR #5 manual adjust; shared across JTACs).
#[derive(Debug, Clone, Copy, Default)]
pub struct ArtilleryAdjustment {
    pub short_long: i16,
    pub left_right: i16,
}

impl ArtilleryAdjustment {
    fn compute_final_solution(&self, ip: Vector2, tp: Vector2) -> Vector2 {
        let delta = tp - ip;
        if delta.norm() < 1.0 {
            return tp;
        }
        let v = delta.normalize();
        tp + (v * self.short_long as f64) + (normal2(v) * self.left_right as f64)
    }
}

/// Hull-aim nudge before FireAtPoint (Grad/MLRS); port of Vector AGPL bflib helper.
const ARTILLERY_AIM_NUDGE_M: f64 = 35.0;
/// ~17 deg: already aligned → fire in place.
const ARTILLERY_AIM_TOLERANCE_RAD: f64 = 0.30;

fn group_facing(db: &Db, gid: &GroupId) -> Option<f64> {
    let g = db.group(gid).ok()?;
    g.units
        .into_iter()
        .find_map(|uid| db.unit(uid).ok().filter(|u| !u.dead).map(|u| u.heading))
}

fn aim_and_fire_route(
    center: Vector2,
    target: Vector2,
    facing: Option<f64>,
    fire_task: Task,
) -> Task {
    let delta = target - center;
    let bearing = azumith2d(delta);
    let aligned = facing
        .map(|h| {
            let mut d = (bearing - h).abs() % std::f64::consts::TAU;
            if d > std::f64::consts::PI {
                d = std::f64::consts::TAU - d;
            }
            d <= ARTILLERY_AIM_TOLERANCE_RAD
        })
        .unwrap_or(false);
    let (pos, speed) = if aligned || delta.norm() < 1.0 {
        (center, 0.0)
    } else {
        (center + delta.normalize() * ARTILLERY_AIM_NUDGE_M, 5.5)
    };
    Task::Mission {
        airborne: Some(false),
        route: vec![MissionPoint {
            action: Some(ActionTyp::Ground(VehicleFormation::OffRoad)),
            typ: PointType::TurningPoint,
            airdrome_id: None,
            helipad: None,
            time_re_fu_ar: None,
            link_unit: None,
            pos: LuaVec2(pos),
            alt: 0.,
            alt_typ: Some(AltType::RADIO),
            speed,
            speed_locked: None,
            eta: None,
            eta_locked: None,
            name: None,
            parking: None,
            task: Box::new(fire_task),
        }],
    }
}

/// JTAC artillery FireAtPoint zone radius (meters). CFG later if needed.
pub const TARGET_RADIUS_MIN_M: f64 = 10.0;
pub const TARGET_RADIUS_MAX_M: f64 = 500.0;
pub const TARGET_RADIUS_DEFAULT_M: f64 = 10.0;

fn clamp_target_radius_m(m: f64) -> f64 {
    if !m.is_finite() {
        return TARGET_RADIUS_DEFAULT_M;
    }
    m.clamp(TARGET_RADIUS_MIN_M, TARGET_RADIUS_MAX_M)
}

type LocByCode = FxHashMap<Side, FxHashMap<ObjectiveId, FxHashMap<u16, FxHashSet<JtId>>>>;

#[derive(Debug, Clone, Default)]
pub struct Contact {
    pub pos: Vector3,
    pub typ: Vehicle,
    pub tags: UnitTags,
    pub last_move: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct JtacTarget {
    pub id: EnId,
    pub pos: Vector3,
    pub typ: Vehicle,
    source: DcsOid<ClassUnit>,
    spot: DcsOid<ClassSpot>,
    ir_pointer: Option<DcsOid<ClassSpot>>,
    mark: Option<MarkId>,
}

impl JtacTarget {
    fn destroy(self, lua: MizLua) -> Result<()> {
        Spot::get_instance(lua, &self.spot)
            .context("getting laser spot")?
            .destroy()
            .context("destroying laser spot")?;
        if let Some(ir_pointer) = self.ir_pointer {
            Spot::get_instance(lua, &ir_pointer)
                .context("getting ir pointer")?
                .destroy()
                .context("destroying ir pointer")?
        }
        if let Some(id) = self.mark {
            Trigger::singleton(lua)?
                .action()?
                .remove_mark(id)
                .context("removing mark")?
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct JtacLocation {
    pub pos: Vector2,
    pub oid: ObjectiveId,
    pub bearing: f64,
    pub distance: f64,
}

impl JtacLocation {
    fn new(db: &Db, pos: Vector3) -> Self {
        let pos = Vector2::new(pos.x, pos.z);
        let (distance, bearing, obj) =
            Db::objective_near_point(&db.persisted.objectives, pos, |_| true).unwrap();
        Self {
            pos,
            oid: obj.id,
            bearing,
            distance,
        }
    }
}

pub struct ContactsIter<'a> {
    contacts: Vec<indexmap::map::Iter<'a, EnId, Contact>>,
    i: usize,
}

impl<'a> Iterator for ContactsIter<'a> {
    type Item = (&'a EnId, &'a Contact);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.contacts.len() == 0 {
                break None;
            }
            if self.i < self.contacts.len() {
                match self.contacts[self.i].next() {
                    Some(item) => {
                        self.i += 1;
                        break Some(item);
                    }
                    None => {
                        self.contacts.remove(self.i);
                        self.i += 1;
                    }
                }
            } else {
                self.i = 0;
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct Jtac {
    gid: JtId,
    side: Side,
    contacts: IndexMap<EnId, Contact>,
    filter: BitFlags<UnitTag>,
    location: JtacLocation,
    priority: Vec<UnitTags>,
    target: Option<JtacTarget>,
    autoshift: Option<usize>,
    ir_pointer: bool,
    code: u16,
    /// FireAtPoint radius / zoneRadius (m) for artillery missions from this JTAC.
    target_radius_m: f64,
    last_smoke: DateTime<Utc>,
    nearby_artillery: SmallVec<[GroupId; 8]>,
    nearby_calcm: SmallVec<[(GroupId, i32); 8]>,
    menu_dirty: bool,
    air: bool,
}

impl Jtac {
    fn new(
        db: &Db,
        gid: JtId,
        side: Side,
        priority: Vec<UnitTags>,
        pos: Vector3,
        air: bool,
        default_code: u16,
    ) -> Self {
        Self {
            gid,
            side,
            contacts: IndexMap::default(),
            filter: BitFlags::default(),
            priority,
            location: JtacLocation::new(db, pos),
            target: None,
            autoshift: None,
            ir_pointer: false,
            code: default_code,
            target_radius_m: TARGET_RADIUS_DEFAULT_M,
            last_smoke: DateTime::<Utc>::default(),
            nearby_artillery: smallvec![],
            nearby_calcm: smallvec![],
            menu_dirty: false,
            air,
        }
    }

    pub fn target_radius_m(&self) -> f64 {
        clamp_target_radius_m(self.target_radius_m)
    }

    fn set_target_radius_m(&mut self, meters: f64) -> Result<()> {
        if !meters.is_finite() {
            bail!("target radius must be a finite number");
        }
        if meters < TARGET_RADIUS_MIN_M || meters > TARGET_RADIUS_MAX_M {
            bail!(
                "target radius {meters} m out of range {}-{} m",
                TARGET_RADIUS_MIN_M,
                TARGET_RADIUS_MAX_M
            );
        }
        self.target_radius_m = meters;
        self.menu_dirty = true;
        Ok(())
    }

    fn fire_zone_radius(&self) -> Option<f64> {
        Some(self.target_radius_m())
    }

    pub fn status(&self, db: &Db, loc_by_code: &LocByCode) -> Result<CompactString> {
        use std::fmt::Write;
        fn get_typ(db: &Db, id: &EnId) -> Result<Vehicle> {
            Ok(match id {
                EnId::Unit(uid) => db.unit(uid)?.typ.clone(),
                EnId::Player(ucid) => db
                    .player(ucid)
                    .and_then(|p| p.current_slot.as_ref())
                    .and_then(|(_, i)| i.as_ref())
                    .map(|i| i.typ.clone())
                    .ok_or_else(|| anyhow!("player {ucid} isn't instanced"))?,
            })
        }
        let mut msg = CompactString::new("");
        write!(msg, "JTAC {} status\n", self.gid)?;
        match &self.target {
            None => {
                write!(msg, "no target\n")?;
            }
            Some(target) => {
                let unit_typ = get_typ(db, &target.id)?;
                let mid = match target.mark {
                    None => format_compact!("none"),
                    Some(mid) => format_compact!("{mid}"),
                };
                let conflicts = loc_by_code
                    .get(&self.side)
                    .and_then(|by_side| by_side.get(&self.location.oid))
                    .and_then(|by_code| by_code.get(&self.code))
                    .and_then(|gids| {
                        let len = gids.len();
                        if len <= 1 {
                            None
                        } else {
                            let mut msg = CompactString::new("(code conflicts with [");
                            for (i, gid) in gids.iter().filter(|gid| **gid != self.gid).enumerate()
                            {
                                if i < len - 2 {
                                    write!(msg, "{gid}, ").unwrap()
                                } else {
                                    write!(msg, "{gid}").unwrap()
                                }
                            }
                            write!(msg, "])").unwrap();
                            Some(String::from(msg))
                        }
                    })
                    .unwrap_or(String::from(""));
                write!(
                    msg,
                    "lasing {unit_typ} code {}{} marker {mid}\n",
                    self.code, conflicts
                )?;
            }
        };
        write!(
            msg,
            "position bearing {} for {:.1}km from {}\n\n",
            radians_to_degrees(self.location.bearing) as u32,
            self.location.distance / 1000.,
            db.objective(&self.location.oid)?.name
        )?;
        if self.contacts.is_empty() {
            write!(msg, "No enemies in sight")?;
        } else {
            let mut counts: IndexMap<Vehicle, usize, FxBuildHasher> = IndexMap::default();
            for id in self.contacts.keys() {
                let typ = get_typ(db, id)?;
                *counts.entry(typ).or_insert(0) += 1;
            }
            write!(msg, "Visual On: ")?;
            for (i, (typ, count)) in counts.into_iter().enumerate() {
                if i == self.contacts.len() - 1 {
                    if count > 1 {
                        write!(msg, "{}x{}", typ, count)?;
                    } else {
                        write!(msg, "{}", typ)?;
                    }
                } else {
                    if count > 1 {
                        write!(msg, "{}x{}, ", typ, count)?;
                    } else {
                        write!(msg, "{}, ", typ)?;
                    }
                }
            }
        }
        write!(
            msg,
            "\n\nautoshift: {}, ir_pointer: {}",
            self.autoshift.is_none(),
            self.ir_pointer
        )?;
        write!(msg, "\nfilter: [")?;
        let len = self.filter.len();
        for (i, tag) in self.filter.iter().enumerate() {
            let lbl = tag.jtac_filter_f10_label();
            if i < len - 1 {
                write!(msg, "{lbl}, ")?;
            } else {
                write!(msg, "{lbl}")?;
            }
        }
        write!(msg, "]\n")?;
        write!(msg, "target radius: {:.0}m\n", self.target_radius_m())?;
        write!(msg, "available artillery: [")?;
        let len = self.nearby_artillery.len();
        for (i, gid) in self.nearby_artillery.iter().enumerate() {
            if i < len - 1 {
                write!(msg, "{gid},")?;
            } else {
                write!(msg, "{gid}")?;
            }
        }
        write!(msg, "]\n")?;
        if db.ephemeral.cfg.calcm_mission {
            write!(msg, "available CALCM: [")?;
            let len = self.nearby_calcm.len();
            for (i, (gid, ammo)) in self.nearby_calcm.iter().enumerate() {
                if i < len - 1 {
                    write!(msg, "{gid}({ammo}),")?;
                } else {
                    write!(msg, "{gid}({ammo})")?;
                }
            }
            write!(msg, "]")?;
        }
        Ok(msg)
    }

    fn add_unit_contact(&mut self, unit: &SpawnedUnit) {
        self.add_unit_contact_at(unit, unit.position.p.0, unit.tags);
    }

    fn add_unit_contact_at(&mut self, unit: &SpawnedUnit, pos: Vector3, tags: UnitTags) {
        let first = self.contacts.is_empty();
        let ct = self.contacts.entry(EnId::Unit(unit.id)).or_default();
        ct.pos = pos;
        ct.last_move = unit.moved;
        ct.tags = tags;
        ct.typ = unit.typ.clone();
        if first {
            self.menu_dirty = true;
        }
    }

    fn add_player_contact(&mut self, ucid: Ucid, inst: &InstancedPlayer) {
        let first = self.contacts.is_empty();
        let ct = self.contacts.entry(EnId::Player(ucid)).or_default();
        ct.pos = inst.position.p.0;
        if first {
            self.menu_dirty = true;
        }
    }

    fn remove_target(&mut self, _db: &Db, lua: MizLua) -> Result<()> {
        if let Some(target) = self.target.take() {
            target
                .destroy(lua)
                .with_context(|| format_compact!("destroying target for jtac {}", self.gid))?
        }
        Ok(())
    }

    fn mark_target(&mut self, lua: MizLua) -> Result<()> {
        if let Some(target) = &mut self.target {
            let act = Trigger::singleton(lua)?.action()?;
            if let Some(mid) = target.mark.take() {
                act.remove_mark(mid).context("removing mark")?;
            }
            let new_mid = MarkId::new();
            let ct = &self.contacts[&target.id];
            let msg = format_compact!(
                "JTAC {} target {} marked by code {}",
                self.gid,
                ct.typ,
                self.code
            );
            act.mark_to_coalition(new_mid, msg.into(), LuaVec3(ct.pos), self.side, true, None)
                .context("marking target")?;
            target.mark = Some(new_mid);
        }
        Ok(())
    }

    fn set_target(&mut self, db: &Db, lua: MizLua, i: usize) -> Result<bool> {
        let (id, ct) = self
            .contacts
            .get_index(i)
            .ok_or_else(|| anyhow!("no such target"))?;
        let id = *id;
        let pos = ct.pos;
        let prev_arty = self.nearby_artillery.clone();
        let prev_calcm = self.nearby_calcm.clone();
        match &self.target {
            Some(target) if target.id == id => {
                self.nearby_artillery =
                    db.artillery_near_point(self.side, Vector2::new(pos.x, pos.z));
                self.menu_dirty |= prev_arty != self.nearby_artillery;

                if db.ephemeral.cfg.calcm_mission {
                    self.nearby_calcm =
                        db.calcm_near_point(self.side, lua, Vector2::new(pos.x, pos.z));
                } else {
                    self.nearby_calcm.clear();
                }
                self.menu_dirty |= prev_calcm != self.nearby_calcm;

                Ok(false)
            }
            Some(_) | None => {
                let typ = ct.typ.clone();
                self.remove_target(db, lua)?;
                let jtid = match &self.gid {
                    JtId::Group(gid) => db
                        .first_living_unit(gid)
                        .context("getting jtac beam source")?
                        .clone(),
                    JtId::Slot(sl) => db
                        .ephemeral
                        .get_object_id_by_slot(sl)
                        .ok_or_else(|| anyhow!("no unit for slot {sl}"))?
                        .clone(),
                };
                let jt = match Unit::get_instance(lua, &jtid) {
                    Ok(jt) => jt,
                    Err(_) => {
                        info!("jtac unit died while setting target {:?}", jtid);
                        return Ok(true);
                    }
                };
                let offset = if self.air {
                    Vector3::new(0., db.ephemeral.cfg.jtac_los_observer_air_m as f64, 0.)
                } else {
                    Vector3::new(0., db.ephemeral.cfg.jtac_los_observer_ground_m as f64, 0.)
                };
                let spot = Spot::create_laser(
                    lua,
                    jt.as_object()?,
                    Some(LuaVec3(offset)),
                    LuaVec3(pos),
                    self.code,
                )
                .context("creating laser spot")?
                .object_id()?;
                let ir_pointer = if self.ir_pointer {
                    Some(
                        Spot::create_infra_red(
                            lua,
                            jt.as_object()?,
                            Some(LuaVec3(Vector3::new(0., 5., 0.))),
                            LuaVec3(pos),
                        )
                        .context("creating ir pointer spot")?
                        .object_id()?,
                    )
                } else {
                    None
                };
                self.target = Some(JtacTarget {
                    pos,
                    spot,
                    typ,
                    source: jtid,
                    ir_pointer,
                    mark: None,
                    id,
                });
                self.nearby_artillery =
                    db.artillery_near_point(self.side, Vector2::new(pos.x, pos.z));
                if db.ephemeral.cfg.calcm_mission {
                    self.nearby_calcm =
                        db.calcm_near_point(self.side, lua, Vector2::new(pos.x, pos.z));
                } else {
                    self.nearby_calcm.clear();
                }
                self.menu_dirty |= prev_arty != self.nearby_artillery;
                self.menu_dirty |= prev_calcm != self.nearby_calcm;
                self.mark_target(lua).context("marking target")?;
                Ok(true)
            }
        }
    }

    fn set_code(&mut self, lua: MizLua, code_part: u16) -> Result<()> {
        let hundreds = code_part / 100;
        let tens = code_part / 10;
        if hundreds > 9 || (hundreds > 0 && code_part % 100 > 0) || (tens > 0 && code_part % 10 > 0)
        {
            bail!("invalid code part {code_part}, mixed scales")
        }
        if hundreds > 0 {
            let tens_ones = self.code % 100;
            self.code = 1000 + code_part + tens_ones;
        } else if tens > 0 {
            let hundreds = self.code / 100;
            let ones = self.code % 10;
            self.code = 100 * hundreds + code_part + ones;
        } else {
            let c = self.code / 10;
            self.code = 10 * c + code_part;
        }
        self.apply_code(lua)
    }

    fn set_full_code(&mut self, lua: MizLua, code: u16) -> Result<()> {
        if !(1111..=1788).contains(&code) {
            bail!("laser code {code} out of range 1111-1788");
        }
        self.code = code;
        self.apply_code(lua)
    }

    fn apply_code(&mut self, lua: MizLua) -> Result<()> {
        if let Some(target) = &self.target {
            let spot = Spot::get_instance(lua, &target.spot).context("getting laser spot")?;
            spot.set_code(self.code).context("setting laser code")?;
            self.mark_target(lua).context("marking target")?
        }
        Ok(())
    }

    pub fn shift(&mut self, db: &Db, lua: MizLua) -> Result<bool> {
        if self.contacts.is_empty() {
            return Ok(false);
        }
        let i = match (self.autoshift, &self.target) {
            (None, None) => 0,
            (None, Some(target)) => match self.contacts.get_index_of(&target.id) {
                None => 0,
                Some(i) => {
                    if i < self.contacts.len() - 1 {
                        i + 1
                    } else {
                        0
                    }
                }
            },
            (Some(i), _) => {
                if i < self.contacts.len() - 1 {
                    i + 1
                } else {
                    0
                }
            }
        };
        self.autoshift = Some(i);
        self.set_target(db, lua, i).context("setting target")
    }

    fn remove_contact(&mut self, lua: MizLua, db: &Db, id: &EnId) -> Result<bool> {
        if let Some(_) = self.contacts.swap_remove(id) {
            if self.contacts.is_empty() {
                self.menu_dirty = true;
            }
            if let Some(target) = &self.target {
                if &target.id == id {
                    self.remove_target(db, lua).context("removing target")?;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn sort_contacts(&mut self, db: &Db, lua: MizLua) -> Result<bool> {
        let plist = &self.priority;
        let priority = |tags: UnitTags| {
            plist
                .iter()
                .enumerate()
                .find(|(_, p)| tags.contains(p.0))
                .map(|(i, _)| i)
                .unwrap_or(plist.len())
        };
        self.contacts
            .sort_by(|_, ct0, _, ct1| priority(ct0.tags).cmp(&priority(ct1.tags)));
        if self.autoshift.is_none() && !self.contacts.is_empty() {
            return self.set_target(db, lua, 0).context("setting target");
        }
        Ok(false)
    }

    pub fn smoke_target(&mut self, lua: MizLua) -> Result<()> {
        if let Some(target) = &self.target {
            if let Some(ct) = self.contacts.get(&target.id) {
                let now = Utc::now();
                if now - self.last_smoke < Duration::seconds(60) {
                    let rdy = (now - self.last_smoke).num_seconds();
                    bail!("smoke will not be ready for another {}s", rdy)
                }
                self.last_smoke = now;
                let mut rng = thread_rng();
                let act = Trigger::singleton(lua)?.action()?;
                let land = Land::singleton(lua)?;
                let pos = Vector2::new(
                    ct.pos.x + rng.gen_range(0. ..10.),
                    ct.pos.z + rng.gen_range(0. ..10.),
                );
                let pos = Vector3::new(pos.x, land.get_height(LuaVec2(pos))?, pos.y);
                let color = match self.side {
                    Side::Blue => SmokeColor::Red,
                    Side::Red => SmokeColor::Blue,
                    Side::Neutral => SmokeColor::Green,
                };
                act.smoke(LuaVec3(pos), color).context("creating smoke")?;
            }
        }
        Ok(())
    }

    fn reset_target(&mut self, db: &Db, lua: MizLua) -> Result<()> {
        if let Some(target) = &self.target {
            if let Some(i) = self.contacts.get_index_of(&target.id) {
                self.remove_target(db, lua)?;
                self.set_target(db, lua, i).context("setting jtac target")?;
            }
        }
        Ok(())
    }

    pub fn artillery_mission(
        &mut self,
        db: &Db,
        lua: MizLua,
        adjustment: &ArtilleryAdjustment,
        gid: &GroupId,
        n: u8,
    ) -> Result<()> {
        match self.target.as_mut() {
            None => bail!("no target"),
            Some(target) => {
                let name = db.group(gid)?.name.clone();
                let apos = db.group_center(gid)?;
                let pos = Vector2::new(target.pos.x, target.pos.z);
                db.ensure_artillery_fire_range(gid, pos)?;
                let pos = adjustment.compute_final_solution(apos, pos);
                let fire = Task::FireAtPoint {
                    point: LuaVec2(pos),
                    radius: self.fire_zone_radius(),
                    expend_qty: Some(n as i64),
                    weapon_type: None,
                    altitude: Some(0.),
                    altitude_type: Some(AltType::RADIO),
                };
                let task = aim_and_fire_route(apos, pos, group_facing(db, gid), fire);
                let group = Group::get_by_name(lua, &name)
                    .with_context(|| format_compact!("getting group {}", name))?;
                let con = group.get_controller().context("getting controller")?;
                con.set_task(task)?;
            }
        }
        Ok(())
    }

    pub fn artillery_combo_mission(
        &mut self,
        db: &Db,
        lua: MizLua,
        adjustment: &ArtilleryAdjustment,
        gid: &GroupId,
        rounds_per_target: u8,
        num_targets: u8,
    ) -> Result<()> {
        match self.target.as_mut() {
            None => bail!("no target"),
            Some(target) => {
                let name = db.group(gid)?.name.clone();
                let apos = db.group_center(gid)?;
                let aim_target = adjustment.compute_final_solution(
                    apos,
                    Vector2::new(target.pos.x, target.pos.z),
                );

                // Ammo already validated by Jtacs::artillery_combo_mission.
                let total_required = rounds_per_target * num_targets;
                let mut fire_task_vec: Vec<Task> = vec![];
                let mut allocated_ammo = total_required;

                for (i, (_, target)) in self.contacts.iter().enumerate() {
                    if i >= num_targets as usize || allocated_ammo < rounds_per_target {
                        break;
                    }

                    let pos = Vector2::new(target.pos.x, target.pos.z);
                    db.ensure_artillery_fire_range(gid, pos)?;
                    let pos = adjustment.compute_final_solution(apos, pos);

                    let task = Task::FireAtPoint {
                        point: LuaVec2(pos),
                        radius: self.fire_zone_radius(),
                        expend_qty: Some(rounds_per_target as i64),
                        weapon_type: None,
                        altitude: Some(0.),
                        altitude_type: Some(AltType::RADIO),
                    };

                    fire_task_vec.push(task);
                    allocated_ammo -= rounds_per_target;
                }

                if fire_task_vec.is_empty() {
                    bail!("Artillery Abort: No valid targets found for combo mission.");
                }

                let task = aim_and_fire_route(
                    apos,
                    aim_target,
                    group_facing(db, gid),
                    Task::ComboTask(fire_task_vec),
                );

                let group = Group::get_by_name(lua, &name)
                    .with_context(|| format_compact!("getting group {}", name))?;
                let con = group.get_controller().context("getting controller")?;
                con.set_task(task)?;
            }
        }
        Ok(())
    }

    pub fn calcm_mission(
        &mut self,
        db: &Db,
        lua: MizLua,
        gid: &GroupId,
        mut n: Vec<u8>,
    ) -> Result<()> {
        let per_target = n.pop().unwrap();
        let magazine_expend = n.pop().unwrap();

        match self.target.as_mut() {
            None => bail!("no target"),
            Some(_target) => {
                let name = db.group(gid)?.name.clone();
                let apos = db.group_center(gid)?;
                let expend = match magazine_expend {
                    1 => WeaponExpend::Quarter,
                    2 => WeaponExpend::Half,
                    4 => WeaponExpend::All,
                    _ => bail!("invalid expend {0}", magazine_expend),
                };

                let per = match per_target {
                    1 => WeaponExpend::One,
                    2 => WeaponExpend::Two,
                    4 => WeaponExpend::Four,
                    _ => bail!("invalid per target {0}", per_target),
                };

                let total = ai_air::flight_calcm_missile_count(lua, db, *gid)?;
                if total == 0 {
                    bail!("CALCM Abort: {gid} is out of missiles.");
                }
                if total < per_target as u32 {
                    bail!(
                        "CALCM Abort: {gid} has only {total} missiles remaining, cannot launch {per_target} per target."
                    );
                }

                let mut allocated_ammo = {
                    let ammo = match expend {
                        WeaponExpend::Quarter => total / 4,
                        WeaponExpend::Half => total / 2,
                        WeaponExpend::All => total,
                        _ => bail!("invalid magazine expend"),
                    };
                    if ammo > 0 {
                        ammo as u8
                    } else {
                        bail!("CALCM Abort: not enough missiles to complete a minimum launch.")
                    }
                };

                let mut bombing_task_vec: Vec<MissionPoint> = vec![];
                let mut fire_task_vec: Vec<Task> = vec![];

                info!(
                    "CALCM expend {:?} total {total} allocated {allocated_ammo} per_target {per_target}",
                    expend
                );

                let mut calcm_targets: Vec<&Contact> = Vec::new();
                if let Some(t) = self.target.as_ref() {
                    if let Some(ct) = self.contacts.get(&t.id) {
                        calcm_targets.push(ct);
                    }
                }
                for (id, ct) in &self.contacts {
                    if self.target.as_ref().map(|t| &t.id) != Some(id) {
                        calcm_targets.push(ct);
                    }
                }

                for target in calcm_targets {
                    if allocated_ammo >= per_target {
                        allocated_ammo -= per_target;
                    } else {
                        break;
                    }

                    let attack_params = AttackParams {
                        altitude: Some(9000.),
                        attack_qty: Some(1),
                        direction: None,
                        expend: Some(per.clone()),
                        group_attack: Some(false),
                        weapon_type: Some(2097152), // hard coded, change later?
                        attack_qty_limit: None,
                        altitude_enabled: Some(false),
                        direction_enabled: Some(false),
                        point: None,
                        x: Some(target.pos.x),
                        y: Some(target.pos.z),
                    };

                    fire_task_vec.push(Task::Bombing {
                        point: dcso3::LuaVec2(Vector2::new(target.pos.x, target.pos.z)),
                        params: attack_params,
                    });
                }

                bombing_task_vec.push(MissionPoint {
                    action: Some(ActionTyp::Air(TurnMethod::FlyOverPoint)),
                    typ: PointType::TurningPoint,
                    airdrome_id: None,
                    helipad: None,
                    time_re_fu_ar: None,
                    link_unit: None,
                    pos: LuaVec2(apos),
                    alt: 9000.,
                    alt_typ: Some(AltType::BARO),
                    speed: 890.,
                    speed_locked: None,
                    eta: None,
                    eta_locked: None,
                    name: None,
                    parking: None,
                    task: Box::new(Task::ComboTask(fire_task_vec)),
                });

                // bombing_task_vec.push(MissionPoint {
                //     action: Some(ActionTyp::Air(TurnMethod::FlyOverPoint)),
                //     typ: PointType::TurningPoint,
                //     airdrome_id: None,
                //     helipad: None,
                //     time_re_fu_ar: None,
                //     link_unit: None,
                //     pos: LuaVec2(apos), // Same position as first point
                //     alt: 9000.,
                //     alt_typ: Some(AltType::BARO),
                //     speed: 890.,
                //     speed_locked: None,
                //     eta: None,
                //     eta_locked: None,
                //     name: None,
                //     task: Box::new(Task::Orbit {
                //         pattern: OrbitPattern::Circle,
                //         speed: Some(750.0),
                //         altitude: Some(9000.0),
                //         point2: Some(LuaVec2(apos)),
                //         point: Some(LuaVec2(apos)),
                //     }),
                // });

                let task = Task::Mission {
                    airborne: Some(true),
                    route: bombing_task_vec,
                };

                let dcs_names = db.action_dcs_group_names(*gid)?;
                for dcs_name in &dcs_names {
                    let group = Group::get_by_name(lua, dcs_name)
                        .with_context(|| format_compact!("getting group {}", dcs_name))?;
                    let con = group.get_controller().context("getting controller")?;
                    con.push_task(task.clone())?;
                }
            }
        }
        Ok(())
    }

    pub fn relay_target(&mut self, db: &Db, lua: MizLua, gid: &GroupId) -> Result<()> {
        match self.target.as_mut() {
            None => bail!("no target"),
            Some(target) => {
                let name = db.group(gid)?.name.clone();
                let shooter = Group::get_by_name(lua, &name)
                    .with_context(|| format_compact!("getting group {}", name))?;
                let static_target = match &target.id {
                    EnId::Unit(uid) => db
                        .group(&db.unit(uid)?.group)
                        .ok()
                        .is_some_and(|g| g.class.is_me_objective_static()),
                    EnId::Player(_) => false,
                };
                let task = if static_target {
                    let pos = Vector2::new(target.pos.x, target.pos.z);
                    Task::FireAtPoint {
                        point: LuaVec2(pos),
                        radius: self.fire_zone_radius(),
                        expend_qty: None,
                        weapon_type: None,
                        altitude: Some(0.),
                        altitude_type: Some(AltType::RADIO),
                    }
                } else {
                    let target_unit = match &target.id {
                        EnId::Unit(id) => Unit::get_by_name(lua, &db.unit(id)?.name)?,
                        EnId::Player(id) => match db.player(id) {
                            None => bail!("no player"),
                            Some(pl) => match &pl.current_slot {
                                None => bail!("player not slotted"),
                                Some((_, Some(inst))) => Unit::get_by_name(lua, &inst.unit_name)?,
                                Some((_, None)) => bail!("player not instanced"),
                            },
                        },
                    };
                    let pos = target_unit.get_ground_position()?;
                    let task = Task::AttackUnit {
                        unit: target_unit.id()?,
                        params: AttackParams {
                            altitude: None,
                            attack_qty: None,
                            direction: None,
                            expend: None,
                            group_attack: Some(true),
                            weapon_type: None,
                            attack_qty_limit: None,
                            altitude_enabled: None,
                            direction_enabled: None,
                            point: None,
                            x: None,
                            y: None,
                        },
                    };
                    let task = Task::Mission {
                        airborne: Some(false),
                        route: vec![MissionPoint {
                            action: Some(ActionTyp::Ground(VehicleFormation::OffRoad)),
                            typ: PointType::TurningPoint,
                            airdrome_id: None,
                            helipad: None,
                            time_re_fu_ar: None,
                            link_unit: None,
                            pos,
                            alt: 0.,
                            alt_typ: Some(AltType::RADIO),
                            speed: 0.,
                            speed_locked: None,
                            eta: None,
                            eta_locked: None,
                            name: None,
                            parking: None,
                            task: Box::new(task),
                        }],
                    };
                    let con = shooter.get_controller().context("getting controller")?;
                    con.set_task(task)?;
                    return Ok(());
                };
                let apos = db.group_center(gid)?;
                let task = Task::Mission {
                    airborne: Some(false),
                    route: vec![MissionPoint {
                        action: Some(ActionTyp::Ground(VehicleFormation::OffRoad)),
                        typ: PointType::TurningPoint,
                        airdrome_id: None,
                        helipad: None,
                        time_re_fu_ar: None,
                        link_unit: None,
                        pos: LuaVec2(apos),
                        alt: 0.,
                        alt_typ: Some(AltType::RADIO),
                        speed: 0.,
                        speed_locked: None,
                        eta: None,
                        eta_locked: None,
                        name: None,
                        parking: None,
                        task: Box::new(task),
                    }],
                };
                let con = shooter.get_controller().context("getting controller")?;
                con.set_task(task)?;
            }
        }
        Ok(())
    }

    fn update_target_position(&mut self, lua: MizLua, db: &Db) -> Result<()> {
        let Some(target) = &self.target else {
            return Ok(());
        };
        let tid = target.id;
        let spot_id = target.spot.clone();
        let (pos, velocity) = match &tid {
            EnId::Unit(uid) => {
                let unit = db.unit(uid)?;
                if db
                    .group(&unit.group)
                    .ok()
                    .is_some_and(|g| g.class.is_me_objective_static())
                {
                    // ME statics do not move; match contact-scan aim (persisted pos).
                    (unit.position.p.0, Vector3::default())
                } else {
                    let v = db
                        .ephemeral
                        .get_object_id_by_uid(uid)
                        .and_then(|oid| Unit::get_instance(lua, oid).ok())
                        .and_then(|unit| unit.get_velocity().ok())
                        .unwrap_or(LuaVec3(Vector3::default()));
                    (unit.position.p.0, v.0)
                }
            }
            EnId::Player(ucid) => {
                let player = db
                    .player(ucid)
                    .ok_or_else(|| anyhow!("no such player {ucid}"))?;
                let inst = player
                    .current_slot
                    .as_ref()
                    .and_then(|(_, i)| i.as_ref())
                    .ok_or_else(|| anyhow!("player not instanced {ucid}"))?;
                (inst.position.p.0, inst.velocity)
            }
        };
        let contact = self.contacts.get_mut(&tid).unwrap();
        let moved = (contact.pos - pos).magnitude_squared() > 2.;
        if moved {
            contact.pos = pos;
        }
        // Fire missions / autofire read target.pos; keep it live even under mark threshold.
        if let Some(t) = self.target.as_mut() {
            t.pos = pos;
        }
        if moved {
            let spot =
                Spot::get_instance(lua, &spot_id).context("getting the spot instance")?;
            spot.set_point(LuaVec3(pos + velocity))
                .context("setting the spot position")?;
            self.mark_target(lua).context("marking moved target")?;
        }
        Ok(())
    }

    pub fn toggle_auto_shift(&mut self, db: &Db, lua: MizLua) -> Result<()> {
        match self.autoshift {
            None => match self.target.as_ref() {
                None => self.autoshift = Some(0),
                Some(t) => match self.contacts.get_index_of(&t.id) {
                    None => self.autoshift = Some(0),
                    Some(i) => self.autoshift = Some(i),
                },
            },
            Some(_) => {
                self.autoshift = None;
                self.set_target(db, lua, 0)?;
            }
        }
        Ok(())
    }

    pub fn toggle_ir_pointer(&mut self, db: &Db, lua: MizLua) -> Result<()> {
        self.ir_pointer = !self.ir_pointer;
        self.reset_target(db, lua).context("resetting target")?;
        Ok(())
    }

    pub fn clear_filter(&mut self, db: &Db, lua: MizLua) -> Result<bool> {
        self.filter = BitFlags::empty();
        self.sort_contacts(db, lua)
    }

    pub fn add_filter(&mut self, db: &Db, lua: MizLua, tag: BitFlags<UnitTag>) -> Result<bool> {
        self.filter |= tag;
        self.sort_contacts(db, lua)
    }

    pub fn filter(&self) -> BitFlags<UnitTag> {
        self.filter
    }

    pub fn gid(&self) -> JtId {
        self.gid
    }

    pub fn side(&self) -> Side {
        self.side
    }

    pub fn location(&self) -> JtacLocation {
        self.location
    }

    pub fn target(&self) -> &Option<JtacTarget> {
        &self.target
    }

    pub fn autoshift(&self) -> bool {
        self.autoshift.is_none()
    }

    pub fn ir_pointer(&self) -> bool {
        self.ir_pointer
    }

    pub fn code(&self) -> u16 {
        self.code
    }

    pub fn nearby_artillery(&self) -> &[GroupId] {
        &self.nearby_artillery
    }

    pub fn nearby_calcm(&self) -> &[(GroupId, i32)] {
        &self.nearby_calcm
    }

    pub fn has_contacts(&self) -> bool {
        !self.contacts.is_empty()
    }

    /// Objective defense JTACs: F10/cockpit lists only while they see enemies.
    pub fn listed_in_ui(&self, db: &Db) -> bool {
        match self.gid {
            JtId::Slot(_) => true,
            JtId::Group(g) => !db.is_objective_jtac_group(&g) || self.has_contacts(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Detected {
    was_detected: bool,
    detected: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Jtacs {
    jtacs: FxHashMap<Side, FxHashMap<JtId, Jtac>>,
    detected: FxHashMap<Side, FxHashMap<EnId, Detected>>,
    artillery_adjustment: FxHashMap<GroupId, ArtilleryAdjustment>,
    code_by_location: LocByCode,
    menu_dirty: FxHashMap<Side, FxHashSet<ObjectiveId>>,
    /// Round-robin cursor for objective JTAC autofire battery selection.
    objective_jtac_autofire_rr: FxHashMap<JtId, usize>,
}

impl Jtacs {
    pub fn get(&self, gid: &JtId) -> Result<&Jtac> {
        self.jtacs
            .iter()
            .find_map(|(_, jtx)| jtx.get(gid))
            .ok_or_else(|| anyhow!("no such jtac {gid}"))
    }

    pub fn get_mut(&mut self, gid: &JtId) -> Result<&mut Jtac> {
        self.jtacs
            .iter_mut()
            .find_map(|(_, jtx)| jtx.get_mut(gid))
            .ok_or_else(|| anyhow!("no such jtac"))
    }

    pub fn jtacs(&self) -> impl Iterator<Item = &Jtac> {
        self.jtacs.values().flat_map(|jtx| jtx.values())
    }

    #[allow(dead_code)]
    pub fn jtacs_mut(&mut self) -> impl Iterator<Item = &mut Jtac> {
        self.jtacs.values_mut().flat_map(|jtx| jtx.values_mut())
    }

    pub fn artillery_mission(
        &mut self,
        db: &mut Db,
        lua: MizLua,
        jtid: &JtId,
        shooter: &GroupId,
        n: u8,
        caller: &Ucid,
    ) -> Result<()> {
        let jtac = self
            .jtacs
            .iter_mut()
            .find_map(|(_, jtx)| jtx.get_mut(&jtid))
            .ok_or_else(|| anyhow!("no such jtac"))?;
        let Some(target) = jtac.target.as_ref() else {
            bail!("no target");
        };
        db.ensure_artillery_fire_range(shooter, Vector2::new(target.pos.x, target.pos.z))?;
        db.ensure_artillery_not_rearming(lua, shooter)?;
        let available = db.artillery_rounds_available(lua, shooter)?;
        if available == 0 {
            bail!("Artillery Abort: {shooter} is out of ammunition.");
        }
        let n = n.min(available.min(u32::from(u8::MAX)) as u8);
        db.charge_jtac_artillery_fire(lua, caller, shooter, n as u32)?;
        let adjustment = *self.artillery_adjustment.entry(*shooter).or_default();
        jtac.artillery_mission(db, lua, &adjustment, shooter, n)
    }

    pub fn adjust_artillery_solution(&mut self, arty: &GroupId, dir: AdjustmentDir, mag: u16) {
        let adj = self.artillery_adjustment.entry(*arty).or_default();
        match dir {
            AdjustmentDir::Long => adj.short_long -= mag as i16,
            AdjustmentDir::Short => adj.short_long += mag as i16,
            AdjustmentDir::Left => adj.left_right -= mag as i16,
            AdjustmentDir::Right => adj.left_right += mag as i16,
        }
    }

    pub fn reset_artillery_solution(&mut self, arty: &GroupId) {
        self.artillery_adjustment.insert(*arty, ArtilleryAdjustment::default());
    }

    pub fn get_artillery_adjustment(&self, arty: &GroupId) -> ArtilleryAdjustment {
        self.artillery_adjustment
            .get(arty)
            .copied()
            .unwrap_or_default()
    }

    pub fn artillery_fire_all(
        &mut self,
        db: &mut Db,
        lua: MizLua,
        jtid: &JtId,
        shooter: &GroupId,
        caller: &Ucid,
    ) -> Result<()> {
        let jtac = self
            .jtacs
            .iter_mut()
            .find_map(|(_, jtx)| jtx.get_mut(&jtid))
            .ok_or_else(|| anyhow!("no such jtac"))?;
        let Some(target) = jtac.target.as_ref() else {
            bail!("no target");
        };
        db.ensure_artillery_fire_range(shooter, Vector2::new(target.pos.x, target.pos.z))?;
        db.ensure_artillery_not_rearming(lua, shooter)?;
        let available = db.artillery_rounds_available(lua, shooter)?;
        if available == 0 {
            bail!("Artillery Abort: {shooter} is out of ammunition.");
        }
        let total_ammo = available.min(u32::from(u8::MAX)) as u8;
        db.charge_jtac_artillery_fire(lua, caller, shooter, total_ammo as u32)?;
        let adjustment = *self.artillery_adjustment.entry(*shooter).or_default();
        jtac.artillery_mission(db, lua, &adjustment, shooter, total_ammo)
    }

    pub fn get_artillery_ammo(
        &self,
        db: &Db,
        lua: MizLua,
        shooter: &GroupId,
    ) -> Result<dcso3::String> {
        let billable = db.count_group_billable_ammo_live(lua, shooter);
        let group = db.group(shooter)?;
        let allow = db
            .ephemeral
            .cfg
            .points
            .as_ref()
            .map(|p| &p.deployables_billable_ammo);
        let mut total_ammo = 0u32;
        let mut type_sums: SmallVec<[(CompactString, CompactString, u32, bool); 24]> =
            SmallVec::new();
        let filter_total_to_billable = allow.map(|a| !a.is_empty()).unwrap_or(false);

        let dcs_group = Group::get_by_name(lua, group.name.as_str())
            .with_context(|| format_compact!("getting group {}", group.name))?;
        for unit in dcs_group.get_units()? {
            let Ok(unit) = unit else {
                continue;
            };
            if !unit.is_exist().unwrap_or(false) {
                continue;
            }
            let Ok(ammo_seq) = unit.get_ammo() else {
                continue;
            };
            for ammo in ammo_seq {
                let Ok(ammo) = ammo else {
                    continue;
                };
                let n = ammo.count().unwrap_or(0);
                let typ = CompactString::from(ammo.type_name().unwrap_or_default().as_str());
                let disp = CompactString::from(ammo.display_name().unwrap_or_default().as_str());
                let is_billable = allow
                    .map(|a| {
                        crate::db::cargo::ammo_name_in_allowlist(typ.as_str(), a)
                            || crate::db::cargo::ammo_name_in_allowlist(disp.as_str(), a)
                    })
                    .unwrap_or(false);
                if !filter_total_to_billable || is_billable {
                    total_ammo = total_ammo.saturating_add(n);
                }
                if let Some(slot) = type_sums
                    .iter_mut()
                    .find(|(t, _, _, _)| t.as_str() == typ.as_str())
                {
                    slot.2 = slot.2.saturating_add(n);
                    slot.3 |= is_billable;
                } else if type_sums.len() < 24 {
                    type_sums.push((typ, disp, n, is_billable));
                }
            }
        }

        type_sums.sort_by_key(|(_, _, _, bill)| !*bill);
        let types: SmallVec<[CompactString; 12]> = type_sums
            .into_iter()
            .take(12)
            .map(|(typ, disp, n, bill)| {
                let mark = if bill { "*" } else { "" };
                if disp.is_empty() || disp.as_str() == typ.as_str() {
                    format_compact!("{mark}{typ}:{n}")
                } else {
                    format_compact!("{mark}{typ}/{disp}:{n}")
                }
            })
            .collect();

        let g = db.group(shooter)?;
        // Set true to include total/billable/full_cached/remaining/free in get ammo.
        const SHOW_AMMO_DEBUG: bool = false;
        let types_s = types.join(", ");
        let result = if SHOW_AMMO_DEBUG {
            format!(
                "Artillery Group {shooter}: total={total_ammo}, billable={billable}, full_cached={}, remaining={}, free={}, types=[{types_s}]",
                g.full_billable_ammo,
                g.billable_ammo_remaining,
                g.free_billable_ammo,
            )
        } else {
            format!("Artillery Group {shooter}: types=[{types_s}]")
        };
        Ok(result.into())
    }

    pub fn artillery_combo_mission(
        &mut self,
        db: &mut Db,
        lua: MizLua,
        jtid: &JtId,
        shooter: &GroupId,
        rounds_per_target: u8,
        num_targets: u8,
        caller: &Ucid,
    ) -> Result<()> {
        let jtac = self
            .jtacs
            .iter_mut()
            .find_map(|(_, jtx)| jtx.get_mut(&jtid))
            .ok_or_else(|| anyhow!("no such jtac"))?;
        if jtac.target.is_none() {
            bail!("no target");
        }
        db.ensure_artillery_not_rearming(lua, shooter)?;
        let available = db.artillery_rounds_available(lua, shooter)?;
        let total_ammo = available.min(u32::from(u8::MAX)) as u8;
        let total_required = rounds_per_target.saturating_mul(num_targets);
        if total_ammo == 0 {
            bail!("Artillery Abort: {shooter} is out of ammunition.");
        }
        if total_ammo < total_required {
            bail!("Artillery Abort: {shooter} has only {total_ammo} rounds remaining, cannot fire {total_required} rounds ({rounds_per_target} per target for {num_targets} targets).");
        }
        db.charge_jtac_artillery_fire(lua, caller, shooter, total_required as u32)?;
        let adjustment = *self.artillery_adjustment.entry(*shooter).or_default();

        jtac.artillery_combo_mission(
            db,
            lua,
            &adjustment,
            shooter,
            rounds_per_target,
            num_targets,
        )
    }

    pub fn calcm_mission(
        &mut self,
        db: &Db,
        lua: MizLua,
        jtid: &JtId,
        shooter: &GroupId,
        n: Vec<u8>,
    ) -> Result<()> {
        if !db.ephemeral.cfg.calcm_mission {
            bail!("calcm missions are disabled");
        }
        let jtac = self
            .jtacs
            .iter_mut()
            .find_map(|(_, jtx)| jtx.get_mut(&jtid))
            .ok_or_else(|| anyhow!("no such jtac"))?;

        jtac.calcm_mission(db, lua, &shooter, n)
    }

    /// set part of the laser code, defined by the scale of the passed in number. For example,
    /// passing 600 sets the hundreds part of the code to 6. passing 8 sets the ones part of the code to 8.
    /// other parts of the existing code are left alone.
    pub fn set_code_part(&mut self, lua: MizLua, gid: &JtId, code_part: u16) -> Result<()> {
        let jt = self.get_mut(gid)?;
        let prev_code = jt.code;
        let oid = jt.location.oid;
        let side = jt.side;
        jt.set_code(lua, code_part)?;
        let code = jt.code;
        Self::remove_code_by_location(&mut self.code_by_location, side, oid, prev_code, *gid);
        Self::add_code_by_location(&mut self.code_by_location, side, oid, code, *gid);
        Ok(())
    }

    pub fn set_full_code(&mut self, lua: MizLua, gid: &JtId, code: u16) -> Result<()> {
        let jt = self.get_mut(gid)?;
        let prev_code = jt.code;
        let oid = jt.location.oid;
        let side = jt.side;
        jt.set_full_code(lua, code)?;
        let code = jt.code;
        Self::remove_code_by_location(&mut self.code_by_location, side, oid, prev_code, *gid);
        Self::add_code_by_location(&mut self.code_by_location, side, oid, code, *gid);
        Ok(())
    }

    pub fn set_target_radius_m(&mut self, gid: &JtId, meters: f64) -> Result<()> {
        self.get_mut(gid)?.set_target_radius_m(meters)
    }

    pub fn jtac_targets<'a>(&'a self) -> impl Iterator<Item = EnId> + 'a {
        self.jtacs.values().flat_map(|j| {
            j.values()
                .filter_map(|jt| jt.target.as_ref().map(|target| target.id))
        })
    }

    pub fn contacts_near_point<'a>(
        &'a self,
        side: Side,
        point: Vector2,
        dist: f64,
    ) -> ContactsIter<'a> {
        let dist = dist.powi(2);
        let contacts = self
            .jtacs()
            .filter_map(|jt| {
                if jt.side == side
                    && na::distance_squared(&jt.location.pos.into(), &point.into()) <= dist
                {
                    Some(jt.contacts.iter())
                } else {
                    None
                }
            })
            .collect();
        ContactsIter { i: 0, contacts }
    }

    fn add_code_by_location(t: &mut LocByCode, side: Side, oid: ObjectiveId, code: u16, gid: JtId) {
        t.entry(side)
            .or_default()
            .entry(oid)
            .or_default()
            .entry(code)
            .or_default()
            .insert(gid);
    }

    fn remove_code_by_location(
        t: &mut LocByCode,
        side: Side,
        oid: ObjectiveId,
        code: u16,
        gid: JtId,
    ) {
        match t
            .entry(side)
            .or_default()
            .entry(oid)
            .or_default()
            .entry(code)
        {
            Entry::Vacant(_) => (),
            Entry::Occupied(mut e) => {
                let set = e.get_mut();
                set.remove(&gid);
                if set.is_empty() {
                    e.remove();
                }
            }
        }
    }

    pub fn location_by_code(&self) -> &LocByCode {
        &self.code_by_location
    }

    pub fn unit_dead(&mut self, lua: MizLua, db: &mut Db, id: &DcsOid<ClassUnit>) -> Result<()> {
        let ctid = db
            .ephemeral
            .player_in_unit(id)
            .map(|ucid| EnId::Player(*ucid))
            .or_else(|| {
                db.ephemeral
                    .get_uid_by_object_id(id)
                    .map(|uid| EnId::Unit(*uid))
            });
        let jtid = {
            let sl = db.ephemeral.get_slot_by_object_id(id).map(|sl| *sl);
            match &ctid {
                Some(EnId::Unit(uid)) => db.unit(uid).ok().map(|spu| JtId::Group(spu.group)),
                Some(_) | None => sl.map(|sl| JtId::Slot(sl)),
            }
        };
        if let Some(jtid) = jtid {
            for (side, jtx) in self.jtacs.iter_mut() {
                jtx.retain(|gid, jt| {
                    if &jtid == gid {
                        macro_rules! dead {
                            () => {{
                                if let Err(e) = jt.remove_target(db, lua) {
                                    warn!("0 could not remove jtac target {:?}", e)
                                }
                                ui_jtac_dead(db, *side, jtid);
                                Self::remove_code_by_location(
                                    &mut self.code_by_location,
                                    jt.side,
                                    jt.location.oid,
                                    jt.code,
                                    jt.gid,
                                );
                                self.menu_dirty
                                    .entry(jt.side)
                                    .or_default()
                                    .insert(jt.location.oid);
                                return false;
                            }};
                        }
                        match jtid {
                            JtId::Slot(_) => dead!(),
                            JtId::Group(gid) => {
                                if db.group_health(&gid).unwrap_or((0, 0)).0 <= 1 {
                                    dead!()
                                }
                            }
                        }
                        if let Some(target) = &jt.target {
                            if &target.source == id {
                                if let Err(e) = jt.reset_target(db, lua) {
                                    warn!("could not reset jtac target {:?}", e)
                                }
                            }
                        }
                    }
                    let dead = match &jt.target {
                        None => false,
                        Some(target) => match ctid {
                            None => false,
                            Some(id) => target.id == id,
                        },
                    };
                    if dead {
                        if let Err(e) = jt.remove_target(db, lua) {
                            warn!("1 could not remove jtac target {:?}", e)
                        }
                        db.ephemeral.msgs().panel_to_side(
                            10,
                            false,
                            jt.side,
                            format_compact!("{} target destroyed", jt.gid),
                        );
                    }
                    true
                })
            }
        }
        Ok(())
    }

    pub fn update_target_positions(
        &mut self,
        lua: MizLua,
        now: DateTime<Utc>,
        db: &mut Db,
    ) -> Result<Vec<DcsOid<ClassUnit>>> {
        let mut units: SmallVec<[UnitId; 16]> = smallvec![];
        let mut players: SmallVec<[Ucid; 16]> = smallvec![];
        for id in self.jtac_targets() {
            match id {
                EnId::Unit(uid) => {
                    let is_static = db
                        .unit(&uid)
                        .ok()
                        .and_then(|u| db.group(&u.group).ok())
                        .is_some_and(|g| g.class.is_me_objective_static());
                    if !is_static {
                        units.push(uid);
                    }
                }
                EnId::Player(ucid) => players.push(ucid),
            }
        }
        let mut dead = db
            .update_unit_positions(lua, now, &units)
            .context("updating the position of jtac targets")?;
        dead.extend(
            db.update_player_positions(lua, now, &players)
                .context("updating the position of player jtac targets")?
                .into_iter(),
        );
        for jtx in self.jtacs.values_mut() {
            for jt in jtx.values_mut() {
                if let Err(e) = jt.update_target_position(lua, db) {
                    warn!("failed to update target position for {} {e:?}", jt.gid)
                }
            }
        }
        Ok(dead)
    }

    fn prepare_detected(&mut self) {
        for detected in self.detected.values_mut() {
            for dt in detected.values_mut() {
                dt.detected = false;
            }
        }
    }

    fn update_jtac(
        &mut self,
        lua: MizLua,
        land: &Land,
        landcache: &mut LandCache,
        db: &Db,
        saw_jtacs: &mut SmallVec<[JtId; 32]>,
        saw_units: &mut FxHashSet<EnId>,
        lost_targets: &mut SmallVec<[(Side, JtId, Option<EnId>); 64]>,
        jt: JtDesc,
    ) -> Result<()> {
        let JtDesc {
            mut pos,
            id,
            side,
            spec,
            air,
        } = jt;
        if !saw_jtacs.contains(&id) {
            saw_jtacs.push(id)
        }
        let detected = self.detected.entry(side.opposite()).or_default();
        let range = (spec.range as f64).powi(2);
        let jtac = self
            .jtacs
            .entry(side)
            .or_default()
            .entry(id)
            .or_insert_with(|| {
                let default_code = db.ephemeral.cfg.jtac_default_code(side);
                let jt = Jtac::new(
                    db,
                    id,
                    side,
                    db.ephemeral.cfg.jtac_priority.clone(),
                    pos,
                    air,
                    default_code,
                );
                self.menu_dirty
                    .entry(side)
                    .or_default()
                    .insert(jt.location.oid);
                Self::add_code_by_location(
                    &mut self.code_by_location,
                    jt.side,
                    jt.location.oid,
                    jt.code,
                    jt.gid,
                );
                jt
            });
        let prev_loc = jtac.location;
        jtac.location = JtacLocation::new(db, pos);
        let jtac_moved = (prev_loc.pos - jtac.location.pos).magnitude_squared() > 1.0;
        if prev_loc.oid != jtac.location.oid {
            Self::remove_code_by_location(
                &mut self.code_by_location,
                jtac.side,
                prev_loc.oid,
                jtac.code,
                jtac.gid,
            );
            Self::add_code_by_location(
                &mut self.code_by_location,
                jtac.side,
                jtac.location.oid,
                jtac.code,
                jtac.gid,
            );
            let menu = self.menu_dirty.entry(jtac.side).or_default();
            menu.insert(prev_loc.oid);
            menu.insert(jtac.location.oid);
        }
        if air {
            pos.y += db.ephemeral.cfg.jtac_los_observer_air_m as f64;
        } else {
            pos.y += db.ephemeral.cfg.jtac_los_observer_ground_m as f64;
        };

        let unit_aim = db.ephemeral.cfg.jtac_los_unit_aim_m as f64;
        let static_aim = db.ephemeral.cfg.jtac_los_static_aim_m as f64;

        for (unit, _) in db.instanced_units() {
            let id = EnId::Unit(unit.id);
            macro_rules! lost {
                () => {{
                    match jtac.remove_contact(lua, db, &id) {
                        Err(e) => warn!(
                            "could not remove airborne jtac contact {} {:?}",
                            unit.name, e
                        ),
                        Ok(false) => (),
                        Ok(true) => lost_targets.push((jtac.side, jtac.gid, None)),
                    }
                    continue;
                }};
            }
            if unit.side == jtac.side {
                continue;
            }
            // CSAR downed pilots (ME "Downed Pilot Blue/Red" or Fowl CsarPilot groups): never JTAC targets.
            let typ = unit.typ.as_str();
            if db.persisted.csar_pilots.contains(&unit.group)
                || matches!(
                    db.group(&unit.group).map(|g| &g.origin),
                    Ok(crate::db::group::DeployKind::CsarPilot { .. })
                )
                || typ == "Downed Pilot Blue"
                || typ == "Downed Pilot Red"
            {
                lost!();
            }
            saw_units.insert(id);
            let detected = detected.entry(id).or_default();
            if !unit.tags.contains(jtac.filter) {
                lost!();
            }
            // Fixed-wing: parked / taxi only. Helicopters: air or ground.
            let airborne = unit.airborne_velocity.is_some();
            if unit.tags.contains(UnitTag::Aircraft) {
                if airborne {
                    lost!();
                }
            } else if airborne && !unit.tags.contains(UnitTag::Helicopter) {
                lost!();
            }
            if let Some(ct) = jtac.contacts.get(&id) {
                if !jtac_moved && unit.moved == ct.last_move {
                    detected.detected = true;
                    continue;
                }
            };
            let mut aim = unit.position.p.0;
            aim.y += unit_aim;
            let dist = na::distance_squared(&pos.into(), &aim.into());
            if dist <= range
                && (spec.nolos || landcache.is_visible(&land, dist.sqrt(), pos, aim)?)
            {
                detected.detected = true;
                jtac.add_unit_contact(unit)
            } else {
                lost!()
            }
        }
        // ME/native JTAC cannot designate StaticObject / scenery; objective JTACs match that.
        if matches!(&id, JtId::Group(g) if db.is_objective_jtac_group(g)) {
            let drop: SmallVec<[EnId; 16]> = jtac
                .contacts
                .iter()
                .filter(|(_, ct)| {
                    ct.tags.contains(UnitTag::Structure) || ct.tags.contains(UnitTag::Factory)
                })
                .map(|(eid, _)| *eid)
                .collect();
            for eid in drop {
                match jtac.remove_contact(lua, db, &eid) {
                    Err(e) => warn!("could not remove static jtac contact {eid:?} {e:?}"),
                    Ok(false) => (),
                    Ok(true) => lost_targets.push((jtac.side, jtac.gid, None)),
                }
            }
        } else {
            for unit in db.living_objective_statics() {
                let id = EnId::Unit(unit.id);
                macro_rules! lost_static {
                    () => {{
                        match jtac.remove_contact(lua, db, &id) {
                            Err(e) => warn!(
                                "could not remove static jtac contact {} {:?}",
                                unit.name, e
                            ),
                            Ok(false) => (),
                            Ok(true) => lost_targets.push((jtac.side, jtac.gid, None)),
                        }
                        continue;
                    }};
                }
                // Hostility by objective owner (unit.side can lag after capture).
                let owner = db
                    .persisted
                    .objectives_by_group
                    .get(&unit.group)
                    .and_then(|oid| db.persisted.objectives.get(oid))
                    .map(|o| o.owner);
                let hostile = match owner {
                    Some(Side::Neutral) | None => false,
                    Some(s) => s != jtac.side,
                };
                if !hostile {
                    continue;
                }
                let mut tags = unit.tags;
                if let Ok(g) = db.group(&unit.group) {
                    if g.class.is_production() {
                        tags.0 |= UnitTag::Factory;
                    } else if g.class == crate::db::objective::ObjGroupClass::ObjectiveStatic {
                        tags.0 |= UnitTag::Structure;
                    }
                }
                saw_units.insert(id);
                let detected = detected.entry(id).or_default();
                if !tags.contains(jtac.filter) {
                    lost_static!();
                }
                // ME statics: persisted pos + CFG AGL aim (no per-tick get_by_name).
                let mut pos3 = unit.position.p.0;
                pos3.y += static_aim;
                let dist = na::distance_squared(&pos.into(), &pos3.into());
                if dist > range {
                    lost_static!();
                }
                if let Some(ct) = jtac.contacts.get(&id) {
                    if !jtac_moved && (ct.pos - pos3).magnitude_squared() <= 2. {
                        detected.detected = true;
                        continue;
                    }
                }
                if spec.nolos || landcache.is_visible(&land, dist.sqrt(), pos, pos3)? {
                    detected.detected = true;
                    jtac.add_unit_contact_at(unit, pos3, tags)
                } else {
                    lost_static!()
                }
            }
        }
        for (ucid, player, inst) in db.instanced_players() {
            if player.side == jtac.side {
                continue;
            }
            if db.csar_hidden_from_jtac(ucid) {
                let id = EnId::Player(*ucid);
                if let Err(e) = jtac.remove_contact(lua, db, &id) {
                    warn!("could not remove csar downed contact {ucid} {e:?}")
                }
                continue;
            }
            let id = EnId::Player(*ucid);
            saw_units.insert(id);
            let detected = detected.entry(id).or_default();
            let Some(tags) = db.ephemeral.cfg.unit_classification.get(&inst.typ) else {
                let typ = &inst.typ;
                warn!("jtac: unknown unit type {typ} for player {ucid:?}");
                if let Err(e) = jtac.remove_contact(lua, db, &id) {
                    warn!("could not remove unknown-type jtac contact {ucid} {e:?}");
                }
                continue;
            };
            if !tags.contains(jtac.filter) {
                if let Err(e) = jtac.remove_contact(lua, db, &id) {
                    warn!("could not filter player contact {ucid} {e:?}")
                }
                continue;
            }
            // Fixed-wing: parked / taxi only. Helicopters: air or ground.
            if tags.contains(UnitTag::Aircraft) {
                if inst.in_air {
                    continue;
                }
            } else if inst.in_air && !tags.contains(UnitTag::Helicopter) {
                continue;
            }
            let mut aim = inst.position.p.0;
            aim.y += unit_aim;
            let dist = na::distance_squared(&pos.into(), &aim.into());
            if dist <= range
                && (spec.nolos || landcache.is_visible(&land, dist.sqrt(), pos, aim)?)
            {
                detected.detected = true;
                jtac.add_player_contact(*ucid, inst)
            } else {
                match jtac.remove_contact(lua, db, &id) {
                    Err(e) => warn!("could not remove jtac contact {ucid} {e:?}"),
                    Ok(false) => (),
                    Ok(true) => lost_targets.push((jtac.side, jtac.gid, None)),
                }
            }
        }
        Ok(())
    }

    pub fn update_contacts(
        &mut self,
        lua: MizLua,
        landcache: &mut LandCache,
        db: &mut Db,
    ) -> Result<FxHashMap<Side, FxHashSet<ObjectiveId>>> {
        let land = Land::singleton(lua)?;
        self.prepare_detected();
        let mut saw_jtacs: SmallVec<[JtId; 32]> = smallvec![];
        let mut saw_units: FxHashSet<EnId> = FxHashSet::default();
        let mut lost_targets: SmallVec<[(Side, JtId, Option<EnId>); 64]> = smallvec![];
        for jt in db.jtacs() {
            self.update_jtac(
                lua,
                &land,
                landcache,
                db,
                &mut saw_jtacs,
                &mut saw_units,
                &mut lost_targets,
                jt,
            )?
        }
        for (side, jtx) in self.jtacs.iter_mut() {
            jtx.retain(|gid, jt| {
                saw_jtacs.contains(gid) || {
                    let silent = objective_jtac_culled(db, gid);
                    if let Err(e) = jt.remove_target(db, lua) {
                        warn!("2 could not remove jtac target {:?}", e)
                    }
                    if !silent {
                        ui_jtac_dead(db, *side, *gid);
                    }
                    Self::remove_code_by_location(
                        &mut self.code_by_location,
                        jt.side,
                        jt.location.oid,
                        jt.code,
                        jt.gid,
                    );
                    self.menu_dirty
                        .entry(*side)
                        .or_default()
                        .insert(jt.location.oid);
                    false
                }
            })
        }
        for (side, jtx) in self.jtacs.iter_mut() {
            for jtac in jtx.values_mut() {
                for uid in jtac.contacts.keys() {
                    if !saw_units.contains(&uid) {
                        lost_targets.push((*side, jtac.gid, Some(*uid)));
                    }
                }
            }
        }
        for detected in self.detected.values_mut() {
            detected.retain(|id, detected| {
                if !saw_units.contains(id) {
                    false
                } else {
                    if detected.was_detected != detected.detected {
                        detected.was_detected = detected.detected;
                        db.ephemeral.stat(Stat::Detected {
                            id: *id,
                            detected: detected.detected,
                            source: DetectionSource::Jtac,
                        });
                    }
                    true
                }
            })
        }
        for (side, gid, uid) in lost_targets {
            match uid {
                Some(uid) => match self.get_mut(&gid)?.remove_contact(lua, db, &uid) {
                    Ok(was_target) => {
                        if was_target {
                            let text = match objective_jtac_label(db, gid) {
                                Some(pfx) => format_compact!("{pfx}: target lost"),
                                None => format_compact!("JTAC {gid} target lost"),
                            };
                            db.ephemeral.msgs().panel_to_side(10, false, side, text);
                        } else if let Some(pfx) = objective_jtac_label(db, gid) {
                            db.ephemeral.msgs().panel_to_side(
                                10,
                                false,
                                side,
                                format_compact!("{pfx}: contact lost"),
                            );
                        }
                    }
                    Err(e) => warn!("3 could not remove jtac target {uid} {:?}", e),
                },
                None => {
                    let text = match objective_jtac_label(db, gid) {
                        Some(pfx) => format_compact!("{pfx}: target lost"),
                        None => format_compact!("JTAC {gid} target lost"),
                    };
                    db.ephemeral.msgs().panel_to_side(10, false, side, text);
                }
            }
        }
        let mut new_contacts: SmallVec<[&Jtac; 32]> = smallvec![];
        for j in self.jtacs.values_mut() {
            for (_, jtac) in j.iter_mut() {
                if db.ephemeral.cfg.calcm_mission {
                    jtac.nearby_calcm = db.calcm_near_point(jtac.side, lua, jtac.location().pos);
                } else if !jtac.nearby_calcm.is_empty() {
                    jtac.nearby_calcm.clear();
                    jtac.menu_dirty = true;
                }
                match jtac.sort_contacts(db, lua) {
                    Ok(false) => (),
                    Ok(true) => new_contacts.push(jtac),
                    Err(e) => warn!("could not sort contacts for jtac {}, {:?}", jtac.gid, e),
                }
            }
        }
        let mut msgs: SmallVec<[(Side, CompactString); 32]> = smallvec![];
        for jtac in new_contacts {
            let msg = jtac
                .status(db, &self.code_by_location)
                .with_context(|| format_compact!("generating jtac status for {}", jtac.gid))?;
            let msg = match objective_jtac_label(db, jtac.gid) {
                Some(pfx) => format_compact!("{pfx}\n{msg}"),
                None => msg,
            };
            msgs.push((jtac.side, msg))
        }
        for (side, msg) in msgs {
            db.ephemeral.msgs().panel_to_side(10, false, side, msg);
        }
        for (side, jtx) in self.jtacs.iter_mut() {
            for jt in jtx.values_mut() {
                if jt.menu_dirty {
                    self.menu_dirty
                        .entry(*side)
                        .or_default()
                        .insert(jt.location.oid);
                    jt.menu_dirty = false;
                }
            }
        }
        Ok(std::mem::take(&mut self.menu_dirty))
    }

    /// Objective defense JTACs: auto FireAtPoint on current ground target.
    /// One battery per JTAC per pass (SPH-first round-robin); cooldown avoids re-task mid-aim.
    pub fn autofire_objective_jtacs(
        &mut self,
        db: &mut Db,
        lua: MizLua,
        now: DateTime<Utc>,
    ) {
        if !db.ephemeral.cfg.objective_jtac_autofire {
            return;
        }
        let rounds = db.ephemeral.cfg.objective_jtac_autofire_rounds;
        if rounds == 0 {
            return;
        }
        let cooldown =
            Duration::seconds(db.ephemeral.cfg.objective_jtac_autofire_cooldown_secs as i64);
        let mut jobs: SmallVec<[(JtId, Side, GroupId); 16]> = smallvec![];
        let jtac_ids: SmallVec<[JtId; 32]> = self.jtacs().map(|j| j.gid).collect();
        for jtid in jtac_ids {
            let (side, candidates) = {
                let Ok(jtac) = self.get(&jtid) else {
                    continue;
                };
                let JtId::Group(jg) = jtac.gid else {
                    continue;
                };
                if !db.is_objective_jtac_group(&jg) {
                    continue;
                }
                let Some(target) = jtac.target.as_ref() else {
                    continue;
                };
                let Some(ct) = jtac.contacts.get(&target.id) else {
                    continue;
                };
                if ct.tags.contains(UnitTag::Helicopter) {
                    continue;
                }
                let tpos = Vector2::new(target.pos.x, target.pos.z);
                let mut candidates: SmallVec<[GroupId; 8]> = smallvec![];
                for agid in db.artillery_near_point(jtac.side, tpos) {
                    if db
                        .ephemeral
                        .objective_jtac_autofire_at
                        .get(&agid)
                        .is_some_and(|t| now.signed_duration_since(*t) < cooldown)
                    {
                        continue;
                    }
                    if db.ensure_artillery_fire_range(&agid, tpos).is_err() {
                        continue;
                    }
                    candidates.push(agid);
                }
                if candidates.is_empty() {
                    continue;
                }
                candidates.sort_by_key(|gid| (arty_autofire_rank(db, gid), *gid));
                (jtac.side, candidates)
            };
            let rr = self.objective_jtac_autofire_rr.entry(jtid).or_insert(0);
            let pick = candidates[*rr % candidates.len()];
            *rr = rr.wrapping_add(1);
            jobs.push((jtid, side, pick));
        }
        for (jtid, side, agid) in jobs {
            let (tpos, radius) = match self.get(&jtid) {
                Ok(jt) => match jt.target.as_ref() {
                    Some(t) => (Vector2::new(t.pos.x, t.pos.z), jt.fire_zone_radius()),
                    None => continue,
                },
                Err(e) => {
                    warn!("objective jtac autofire missing {jtid}: {e:?}");
                    continue;
                }
            };
            let name = match db.group(&agid) {
                Ok(g) => g.name.clone(),
                Err(e) => {
                    warn!("objective jtac autofire arty {agid}: {e:?}");
                    continue;
                }
            };
            let apos = match db.group_center(&agid) {
                Ok(p) => p,
                Err(e) => {
                    warn!("objective jtac autofire center {agid}: {e:?}");
                    continue;
                }
            };
            let fire = Task::FireAtPoint {
                point: LuaVec2(tpos),
                radius,
                expend_qty: Some(rounds as i64),
                weapon_type: None,
                altitude: Some(0.),
                altitude_type: Some(AltType::RADIO),
            };
            let mission = aim_and_fire_route(apos, tpos, group_facing(db, &agid), fire);
            let fired = (|| -> Result<()> {
                let group = Group::get_by_name(lua, &name)
                    .with_context(|| format_compact!("getting group {name}"))?;
                let con = group.get_controller().context("getting controller")?;
                con.set_task(mission)?;
                Ok(())
            })();
            match fired {
                Ok(()) => {
                    db.ephemeral.objective_jtac_autofire_at.insert(agid, now);
                    if let Some(pfx) = objective_jtac_label(db, jtid) {
                        db.ephemeral.msgs().panel_to_side(
                            10,
                            false,
                            side,
                            format_compact!("{pfx}: firing on contact"),
                        );
                    }
                }
                Err(e) => warn!("objective jtac autofire {jtid} -> {agid}: {e:?}"),
            }
        }
    }
}
