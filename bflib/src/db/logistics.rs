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
    ephemeral::{
        ground_dep_pad_airbase_kind, Equipment, GroundDepPadAirbaseKind, Production,
        WarehouseResourceMeta,
    },
    objective::Objective,
    persisted::Persisted,
    Db, Map, MapS, SetS,
};
use crate::{admin::WarehouseKind, maybe, objective, objective_mut, spawnctx::airbase_for_pad_template, Task};
use anyhow::{anyhow, bail, Context, Result};
use bfprotocols::{
    cfg::Vehicle,
    db::objective::{ObjectiveId, ObjectiveKind},
    fowl_miz_export::{FowlMizExport, ObjectiveCoalitionStock, ObjectiveStockItem},
    perf::{Perf, PerfInner},
    stats::Stat,
    tisp::ship_pad_display_name,
};
use chrono::{prelude::*, Duration};
use compact_str::{format_compact, CompactString};
use dcso3::{
    airbase::Airbase,
    coalition::Side,
    env::miz::{GroupKind, Miz},
    land::{Land, SurfaceType},
    object::DcsObject,
    perf::record_perf,
    unit::Unit,
    warehouse::{self, LiquidType, WSAircraftCategory, WSCategory},
    world::World,
    DeepClone, LuaEnv, LuaVec2, MizLua, String, Vector2,
};
use fxhash::{FxHashMap, FxHashSet};
use log::{debug, error, info, warn};
use mlua::{prelude::*, Value};
use serde_derive::{Deserialize, Serialize};
use smallvec::{smallvec, SmallVec};
use std::{
    cell::{Cell, RefCell},
    cmp::{max, min},
    collections::hash_map::Entry,
    mem,
    ops::{AddAssign, SubAssign},
    sync::Arc,
    time::{Duration as StdDuration, Instant},
};
use tokio::sync::mpsc::UnboundedSender;

fn objective_airbase_on_water(lua: MizLua, obj: &Objective) -> Result<bool> {
    if !matches!(obj.kind, ObjectiveKind::Airbase) {
        return Ok(false);
    }
    let land = Land::singleton(lua)?;
    let st = land.get_surface_type(LuaVec2(obj.zone.pos()))?;
    Ok(matches!(
        st,
        SurfaceType::Water | SurfaceType::ShallowWater
    ))
}

/// DCS Airbase desc.category: 0 land, 1 FARP/helipad, 2 ship.
fn objective_dcs_airbase_is_ship(lua: MizLua, db: &Db, oid: ObjectiveId) -> bool {
    let Some(ab_oids) = db.ephemeral.airbases_by_oid.get(&oid) else {
        return false;
    };
    for ab_oid in ab_oids {
        let Ok(ab) = Airbase::get_instance(lua, ab_oid) else {
            continue;
        };
        let Ok(desc) = ab.get_desc() else {
            continue;
        };
        if desc.raw_get::<_, i64>("category").unwrap_or(-1) == 2 {
            return true;
        }
    }
    false
}

fn objective_is_carrier_logistics_dest(lua: MizLua, db: &Db, obj: &Objective) -> bool {
    match &obj.kind {
        ObjectiveKind::Farp { mobile: true, .. } => true,
        ObjectiveKind::Airbase => {
            objective_airbase_on_water(lua, obj).unwrap_or(false)
                || objective_dcs_airbase_is_ship(lua, db, obj.id)
        }
        _ => false,
    }
}


fn scale_capacity_by_percent_floor(capacity: u32, pct: u8) -> u32 {
    capacity.saturating_mul(pct as u32) / 100
}

fn env_warehouses_table(lua: MizLua) -> Result<Option<LuaTable>> {
    let env: LuaTable = lua.inner().globals().raw_get("env")?;
    match env.raw_get::<_, Value>("warehouses")? {
        Value::Table(t) => Ok(Some(t)),
        _ => Ok(None),
    }
}

fn me_warehouse_table_for_airbase_id<'lua>(
    warehouses: &LuaTable<'lua>,
    ab_id: i64,
) -> Result<Option<LuaTable<'lua>>> {
    for section in ["airports", "warehouses"] {
        let Ok(section_tbl) = warehouses.raw_get::<_, LuaTable>(section) else {
            continue;
        };
        // ME keys may be integer or stringified id.
        if let Ok(t) = section_tbl.raw_get::<_, LuaTable>(ab_id) {
            return Ok(Some(t));
        }
        let key = format!("{ab_id}");
        if let Ok(t) = section_tbl.raw_get::<_, LuaTable>(key.as_str()) {
            return Ok(Some(t));
        }
    }
    Ok(None)
}

/// ME pad template `unitId` (warehouse key) for a ground DEP pad group name.
fn me_pad_template_unit_id(
    lua: MizLua,
    idx: &dcso3::env::miz::MizIndex,
    side: Side,
    pad_template: &str,
) -> Result<Option<i64>> {
    let miz = Miz::singleton(lua)?;
    let Some(gifo) = miz.get_group_by_name(idx, GroupKind::Any, side, pad_template)? else {
        return Ok(None);
    };
    let unit = gifo.group.units()?.first()?;
    Ok(Some(unit.id()?.inner()))
}

/// Copy ME pad `aircrafts` (incl. `linkDynTempl`) onto the live DEP FARP warehouse id.
/// ED has no Warehouse:setDynSpawnTempl; this mirrors bftools ME wiring via `env.warehouses`.
fn wire_ground_dep_farp_dyn_templates(
    lua: MizLua,
    live_ab_id: i64,
    src_me_unit_id: i64,
) -> Result<usize> {
    let Some(warehouses) = env_warehouses_table(lua)? else {
        return Ok(0);
    };
    let Some(src) = me_warehouse_table_for_airbase_id(&warehouses, src_me_unit_id)? else {
        warn!(
            "ground DEP dynTemplates: no ME warehouse for pad unitId {src_me_unit_id}"
        );
        return Ok(0);
    };
    let Ok(src_aircrafts) = src.raw_get::<_, LuaTable>("aircrafts") else {
        warn!(
            "ground DEP dynTemplates: ME warehouse {src_me_unit_id} has no aircrafts table"
        );
        return Ok(0);
    };
    let lua_inner = lua.inner();
    let dest = if let Some(existing) = me_warehouse_table_for_airbase_id(&warehouses, live_ab_id)? {
        existing
    } else {
        let section: LuaTable = match warehouses.raw_get("warehouses") {
            Ok(t) => t,
            Err(_) => {
                let t = lua_inner.create_table()?;
                warehouses.raw_set("warehouses", t.clone())?;
                t
            }
        };
        let clone = src.deep_clone(lua_inner)?;
        section.raw_set(live_ab_id, clone.clone())?;
        // Also try string key (ME sometimes stringifies ids).
        let _ = section.raw_set(format!("{live_ab_id}").as_str(), clone.clone());
        clone
    };
    let aircrafts = src_aircrafts.deep_clone(lua_inner)?;
    let mut linked = 0usize;
    for cat in ["helicopters", "planes"] {
        let Ok(cat_tbl) = aircrafts.raw_get::<_, LuaTable>(cat) else {
            continue;
        };
        for pair in cat_tbl.pairs::<Value, LuaTable>() {
            let Ok((_, row)) = pair else {
                continue;
            };
            let link = row.raw_get::<_, i64>("linkDynTempl").unwrap_or(0);
            if link != 0 {
                linked += 1;
            }
        }
    }
    dest.raw_set("aircrafts", aircrafts)?;
    dest.raw_set("dynamicSpawn", true)?;
    Ok(linked)
}

/// Opposite/capture: Invisible FARP / ROAD FOB ME weapon tables are incomplete vs airports.
/// Rebuild `weapons` from virtual stock (drop opponent leftovers) before `Warehouse.setItem`.
fn rebuild_me_warehouse_weapons_from_virtual(
    lua: MizLua,
    ab_id: i64,
    obj: &Objective,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
) -> Result<usize> {
    let Some(warehouses) = env_warehouses_table(lua)? else {
        return Ok(0);
    };
    let Some(wh) = me_warehouse_table_for_airbase_id(&warehouses, ab_id)? else {
        return Ok(0);
    };
    let weapons = lua.inner().create_table()?;
    let mut written: FxHashSet<[i32; 4]> = FxHashSet::default();
    let mut added = 0usize;
    for (name, inv) in &obj.warehouse.equipment {
        if inv.capacity == 0 {
            continue;
        }
        if resource_meta
            .get(name.as_str())
            .map(|m| m.is_aircraft)
            .unwrap_or(false)
        {
            continue;
        }
        let Some(quad) = equipment_ws_quad(name.as_str(), resource_meta) else {
            continue;
        };
        let need_me_row = (quad[0] == 1 && quad[1] == 3)
            || (quad[0] == 4 && ((4..=8).contains(&quad[1]) || quad[1] == 15));
        if !need_me_row {
            continue;
        }
        if !written.insert(quad) {
            continue;
        }
        let label = preferred_resource_meta_name_for_quad(quad, resource_meta)
            .unwrap_or_else(|| name.clone());
        let row = lua.inner().create_table()?;
        let ws = lua.inner().create_table()?;
        ws.raw_set(1, quad[0])?;
        ws.raw_set(2, quad[1])?;
        ws.raw_set(3, quad[2])?;
        ws.raw_set(4, quad[3])?;
        row.raw_set("wsType", ws)?;
        row.raw_set("initialAmount", 0u32)?;
        row.raw_set("name", label.as_str())?;
        row.raw_set("displayName", label.as_str())?;
        added += 1;
        weapons.raw_set(added, row)?;
    }
    wh.raw_set("weapons", weapons)?;
    Ok(added)
}

#[derive(Debug)]
struct WarehouseSyncSkipped;

impl std::fmt::Display for WarehouseSyncSkipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("warehouse sync skipped")
    }
}

impl std::error::Error for WarehouseSyncSkipped {}

fn warehouse_sync_skip(e: &anyhow::Error) -> bool {
    e.downcast_ref::<WarehouseSyncSkipped>().is_some()
}

#[derive(Debug, Clone)]
pub enum LogiStage {
    Complete {
        last_tick: DateTime<Utc>,
    },
    SyncFromWarehouses {
        objectives: SmallVec<[ObjectiveId; 128]>,
    },
    SyncToWarehouses {
        objectives: SmallVec<[ObjectiveId; 128]>,
    },
    ExecuteTransfers {
        transfers: Vec<Transfer>,
    },
    Init,
}

impl Default for LogiStage {
    fn default() -> Self {
        Self::Init
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Inventory {
    pub stored: u32,
    pub capacity: u32,
}

impl Inventory {
    pub fn percent(&self) -> Option<u8> {
        if self.capacity == 0 {
            None
        } else {
            let stored: f32 = self.stored as f32;
            let capacity: f32 = self.capacity as f32;
            Some(min(100, ((stored / capacity) * 100.) as u32) as u8)
        }
    }

    pub fn reduce(&mut self, percent: f32) -> u32 {
        if self.stored == 0 {
            0
        } else {
            let taken = max(1, (self.stored as f32 * percent) as u32);
            self.stored -= taken;
            taken
        }
    }
}

impl AddAssign<u32> for Inventory {
    fn add_assign(&mut self, rhs: u32) {
        let qty = self.stored + rhs;
        if qty > self.capacity {
            self.stored = self.capacity
        } else {
            self.stored = qty
        }
    }
}

impl SubAssign<u32> for Inventory {
    fn sub_assign(&mut self, rhs: u32) {
        if rhs > self.stored {
            self.stored = 0
        } else {
            self.stored = self.stored - rhs;
        }
    }
}

#[derive(Debug, Clone)]
enum TransferItem {
    Equipment(String),
    Liquid(LiquidType),
}

#[derive(Debug, Clone)]
pub struct Transfer {
    source: ObjectiveId,
    target: ObjectiveId,
    amount: u32,
    item: TransferItem,
}

fn wh_diag(msg: impl AsRef<str>) {
    info!("warehouse diag: {}", msg.as_ref());
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WhPhase {
    SyncFrom = 0,
    SyncTo = 1,
    Other = 2,
}

#[derive(Clone, Copy, Default)]
struct WhPhaseStats {
    inv_reads: u32,
    inv_rows: u32,
    inv_us: u64,
    fb_zero: u32,
    fb_nonzero: u32,
    fb_liquid: u32,
    fb_us: u64,
    reused: u32,
}

thread_local! {
    static WH_PHASE: Cell<WhPhase> = const { Cell::new(WhPhase::Other) };
    static WH_STATS: RefCell<[WhPhaseStats; 3]> = RefCell::new([WhPhaseStats::default(); 3]);
}

/// Scopes `WhPhase` for logistics stage attribution; restores previous phase on drop.
struct WhPhaseGuard(WhPhase);

impl WhPhaseGuard {
    fn enter(phase: WhPhase) -> Self {
        Self(WH_PHASE.with(|c| c.replace(phase)))
    }
}

impl Drop for WhPhaseGuard {
    fn drop(&mut self) {
        WH_PHASE.with(|c| c.set(self.0));
    }
}

fn wh_stats_update(f: impl FnOnce(&mut WhPhaseStats)) {
    let phase = WH_PHASE.with(|c| c.get()) as usize;
    WH_STATS.with(|s| f(&mut s.borrow_mut()[phase]));
}

fn wh_stats_inventory_read(rows: usize, elapsed: StdDuration) {
    wh_stats_update(|s| {
        s.inv_reads += 1;
        s.inv_rows += rows as u32;
        s.inv_us += elapsed.as_micros() as u64;
    });
}

fn wh_stats_item_fallback(qty: u32, elapsed: StdDuration) {
    wh_stats_update(|s| {
        if qty == 0 {
            s.fb_zero += 1;
        } else {
            s.fb_nonzero += 1;
        }
        s.fb_us += elapsed.as_micros() as u64;
    });
}

fn wh_stats_liquid_fallback(elapsed: StdDuration) {
    wh_stats_update(|s| {
        s.fb_liquid += 1;
        s.fb_us += elapsed.as_micros() as u64;
    });
}

fn wh_stats_snapshot_reused() {
    wh_stats_update(|s| s.reused += 1);
}

/// One line per phase with activity; resets counters.
fn wh_stats_flush() {
    let stats = WH_STATS.with(|s| mem::take(&mut *s.borrow_mut()));
    for (label, s) in [
        ("sync-from", stats[WhPhase::SyncFrom as usize]),
        ("sync-to", stats[WhPhase::SyncTo as usize]),
        ("other", stats[WhPhase::Other as usize]),
    ] {
        if s.inv_reads == 0 && s.fb_zero + s.fb_nonzero + s.fb_liquid == 0 && s.reused == 0 {
            continue;
        }
        wh_diag(format_compact!(
            "api stats {label}: getInventory x{} rows={} {}us; getItemCount fallback x{} \
             (zero={} nonzero={}) getLiquidAmount fallback x{} {}us; snapshot reused x{}",
            s.inv_reads,
            s.inv_rows,
            s.inv_us,
            s.fb_zero + s.fb_nonzero,
            s.fb_zero,
            s.fb_nonzero,
            s.fb_liquid,
            s.fb_us,
            s.reused
        ));
    }
}

/// One-shot `getInventory` read with hybrid per-name fallback.
///
/// DCS `getInventory` omits 0-qty and no-friendly-name SKUs (Hoggit / ED forum). Any name
/// missing from the map must fall back to `getItemCount` / `getLiquidAmount` to preserve
/// identical semantics with prior per-name reads.
struct WarehouseSnapshot {
    weapons: FxHashMap<String, u32>,
    aircraft: FxHashMap<String, u32>,
    liquids: [Option<u32>; 4],
    /// Precomputed `weapons ∪ aircraft` keys (Supply gate + DCS-tracked names).
    equipment_names: FxHashSet<String>,
}

impl WarehouseSnapshot {
    fn item_count(&self, name: &str) -> Option<u32> {
        self.weapons
            .get(name)
            .copied()
            .or_else(|| self.aircraft.get(name).copied())
    }

    fn item_count_or_fetch(
        &self,
        warehouse: &warehouse::Warehouse<'_>,
        name: &String,
    ) -> Result<u32> {
        if let Some(q) = self.item_count(name.as_str()) {
            return Ok(q);
        }
        let t0 = Instant::now();
        let q = warehouse
            .get_item_count(name.clone())
            .with_context(|| format_compact!("fallback getItemCount {name}"))?;
        wh_stats_item_fallback(q, t0.elapsed());
        Ok(q)
    }

    fn liquid_amount_or_fetch(
        &self,
        warehouse: &warehouse::Warehouse<'_>,
        typ: LiquidType,
    ) -> Result<u32> {
        if let Some(q) = self.liquids[typ as usize] {
            return Ok(q);
        }
        let t0 = Instant::now();
        let q = warehouse
            .get_liquid_amount(typ)
            .with_context(|| format_compact!("fallback getLiquidAmount {typ:?}"))?;
        wh_stats_liquid_fallback(t0.elapsed());
        Ok(q)
    }
}

fn read_warehouse_snapshot(
    warehouse: &warehouse::Warehouse<'_>,
) -> Result<WarehouseSnapshot> {
    let t0 = Instant::now();
    let inv = warehouse
        .get_inventory(None)
        .context("warehouse getInventory for snapshot")?;
    let mut weapons: FxHashMap<String, u32> = FxHashMap::default();
    inv.weapons()
        .context("warehouse weapons for snapshot")?
        .for_each(|name, qty| {
            weapons.insert(name, qty);
            Ok(())
        })?;
    let mut aircraft: FxHashMap<String, u32> = FxHashMap::default();
    inv.aircraft()
        .context("warehouse aircraft for snapshot")?
        .for_each(|name, qty| {
            aircraft.insert(name, qty);
            Ok(())
        })?;
    let mut liquids: [Option<u32>; 4] = [None; 4];
    inv.liquids()
        .context("warehouse liquids for snapshot")?
        .for_each(|typ, qty| {
            liquids[typ as usize] = Some(qty);
            Ok(())
        })?;
    let mut equipment_names: FxHashSet<String> = FxHashSet::default();
    equipment_names.extend(weapons.keys().cloned());
    equipment_names.extend(aircraft.keys().cloned());
    wh_stats_inventory_read(weapons.len() + aircraft.len(), t0.elapsed());
    Ok(WarehouseSnapshot {
        weapons,
        aircraft,
        liquids,
        equipment_names,
    })
}

fn transfer_item_label(item: &TransferItem) -> CompactString {
    match item {
        TransferItem::Equipment(name) => format_compact!("eq:{name}"),
        TransferItem::Liquid(liq) => format_compact!("liq:{liq:?}"),
    }
}

impl Transfer {
    pub(super) fn target(&self) -> ObjectiveId {
        self.target
    }

    fn execute(
        &self,
        db: &mut Persisted,
        to_bg: &Option<UnboundedSender<Task>>,
        export: &FowlMizExport,
        resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
    ) -> Result<()> {
        let src_name = db
            .objectives
            .get(&self.source)
            .map(|o| o.name.clone())
            .unwrap_or_else(|| format_compact!("{:?}", self.source).into());
        let dst_name = db
            .objectives
            .get(&self.target)
            .map(|o| o.name.clone())
            .unwrap_or_else(|| format_compact!("{:?}", self.target).into());
        let item = transfer_item_label(&self.item);
        let src_cap = match &self.item {
            TransferItem::Equipment(name) => db
                .objectives
                .get(&self.source)
                .and_then(|o| o.warehouse.equipment.get(name.as_str()))
                .map(|i| i.capacity)
                .unwrap_or(0),
            TransferItem::Liquid(name) => db
                .objectives
                .get(&self.source)
                .and_then(|o| o.warehouse.liquids.get(name))
                .map(|i| i.capacity)
                .unwrap_or(0),
        };
        let src = db
            .objectives
            .get_mut_cow(&self.source)
            .ok_or_else(|| anyhow!("no such objective {:?}", self.source))?;
        let src_before = match &self.item {
            TransferItem::Equipment(name) => src.warehouse.equipment[name].stored,
            TransferItem::Liquid(name) => src.warehouse.liquids[name].stored,
        };
        match &self.item {
            TransferItem::Equipment(name) => {
                let d = &mut src.warehouse.equipment[name].stored;
                *d -= self.amount;
                if let Some(to_bg) = to_bg.as_ref() {
                    let _ = to_bg.send(Task::Stat(Stat::EquipmentInventory {
                        id: src.id,
                        item: name.clone(),
                        amount: *d,
                    }));
                }
            }
            TransferItem::Liquid(name) => {
                let d = &mut src.warehouse.liquids[name].stored;
                *d -= self.amount;
                if let Some(to_bg) = to_bg.as_ref() {
                    let _ = to_bg.send(Task::Stat(Stat::LiquidInventory {
                        id: src.id,
                        item: *name,
                        amount: *d,
                    }));
                }
            }
        }
        let src_after = match &self.item {
            TransferItem::Equipment(name) => src.warehouse.equipment[name].stored,
            TransferItem::Liquid(name) => src.warehouse.liquids[name].stored,
        };
        let dst = db
            .objectives
            .get_mut_cow(&self.target)
            .ok_or_else(|| anyhow!("no such objective {:?}", self.target))?;
        let dst_before = match &self.item {
            TransferItem::Equipment(name) => dst
                .warehouse
                .equipment
                .get(name.as_str())
                .map(|i| i.stored)
                .unwrap_or(0),
            TransferItem::Liquid(name) => dst
                .warehouse
                .liquids
                .get(name)
                .map(|i| i.stored)
                .unwrap_or(0),
        };
        match &self.item {
            TransferItem::Equipment(name) => {
                let stored_after = dst_before.saturating_add(self.amount);
                let export_cap = equipment_capacity_for_discovered_row(
                    dst,
                    name.as_str(),
                    stored_after,
                    export,
                    resource_meta,
                    None,
                    None,
                    false,
                );
                let inv = dst
                    .warehouse
                    .equipment
                    .get_or_default_cow(name.clone());
                inv.stored = stored_after;
                if inv.capacity == 0 {
                    inv.capacity = export_cap.max(src_cap).max(inv.stored);
                }
                if let Some(to_bg) = to_bg.as_ref() {
                    let _ = to_bg.send(Task::Stat(Stat::EquipmentInventory {
                        id: dst.id,
                        item: name.clone(),
                        amount: inv.stored,
                    }));
                }
            }
            TransferItem::Liquid(name) => {
                let stored_after = dst_before.saturating_add(self.amount);
                let export_cap = liquid_capacity_for_discovered_row(
                    dst,
                    *name,
                    stored_after,
                    export,
                    None,
                    None,
                    false,
                );
                let inv = dst.warehouse.liquids.get_or_default_cow(*name);
                inv.stored = stored_after;
                if inv.capacity == 0 {
                    inv.capacity = export_cap.max(src_cap).max(inv.stored);
                }
                if let Some(to_bg) = to_bg.as_ref() {
                    let _ = to_bg.send(Task::Stat(Stat::LiquidInventory {
                        id: dst.id,
                        item: *name,
                        amount: inv.stored,
                    }));
                }
            }
        }
        let dst_after = match &self.item {
            TransferItem::Equipment(name) => dst.warehouse.equipment[name].stored,
            TransferItem::Liquid(name) => dst.warehouse.liquids[name].stored,
        };
        wh_diag(format_compact!(
            "transfer {item} x{amount}: {src_name} {src_before}->{src_after} => {dst_name} {dst_before}->{dst_after}",
            amount = self.amount,
        ));
        Ok(())
    }
}

struct Needed<'a> {
    oid: &'a ObjectiveId,
    obj: &'a Objective,
    demanded: u32,
    allocated: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Warehouse {
    pub(super) base_equipment: Map<String, Inventory>,
    pub(super) equipment: Map<String, Inventory>,
    pub(super) liquids: MapS<LiquidType, Inventory>,
    pub(super) supplier: Option<ObjectiveId>,
    pub(super) destination: SetS<ObjectiveId>,
}

impl Warehouse {
    pub fn equipment(&self) -> &Map<String, Inventory> {
        &self.equipment
    }

    pub fn liquids(&self) -> &MapS<LiquidType, Inventory> {
        &self.liquids
    }
}

fn sync_obj_to_warehouse(
    oid: ObjectiveId,
    obj: &mut Objective,
    warehouse: &warehouse::Warehouse,
    export_farp_liquids_tons: bool,
    mut credits: Option<(
        &mut FxHashMap<(ObjectiveId, String), u32>,
        &mut FxHashMap<(ObjectiveId, LiquidType), u32>,
    )>,
    // Open checkout: do not push DCS stock back up for reserved items only (OLO exploit).
    checkout_eq_reserved: &FxHashMap<String, u32>,
    checkout_liq_reserved: &FxHashMap<LiquidType, u32>,
    snapshot: &WarehouseSnapshot,
) -> Result<()> {
    let perf = unsafe { Perf::get_mut() };
    let perf = Arc::make_mut(&mut perf.inner);
    let mut eq_deltas = 0u32;
    let mut liq_deltas = 0u32;
    for (item, inv) in obj.warehouse.equipment.iter_mut_cow() {
        perf.logistics_items.insert((item.clone(), obj.id));
        let current = snapshot
            .item_count_or_fetch(warehouse, item)
            .with_context(|| format_compact!("getting item count for {item}"))?;
        if current < inv.stored {
            if checkout_eq_reserved.get(item).copied().unwrap_or(0) > 0 {
                if eq_deltas < 12 {
                    wh_diag(format_compact!(
                        "sync-to {} eq:{item} skip restore DCS {current} virtual {} (open checkout item)",
                        obj.name,
                        inv.stored
                    ));
                }
                eq_deltas += 1;
                continue;
            }
            let want = inv.stored - current;
            let add = match credits.as_mut() {
                None => want,
                Some((eq_credit, _)) => {
                    let key = (oid, item.clone());
                    let allowed = eq_credit.get(&key).copied().unwrap_or(0);
                    let add = min(want, allowed);
                    if add < want {
                        wh_diag(format_compact!(
                            "sync-to {} eq:{item} clamp virtual {}->{} (uncredited +{})",
                            obj.name,
                            inv.stored,
                            current + add,
                            want - add
                        ));
                        inv.stored = current + add;
                    }
                    if add > 0 {
                        let left = eq_credit.entry(key).or_default();
                        *left = left.saturating_sub(add);
                    }
                    add
                }
            };
            if add > 0 {
                warehouse
                    .add_item(item.clone(), add)
                    .with_context(|| format_compact!("adding item {item}"))?;
                if eq_deltas < 12 {
                    wh_diag(format_compact!(
                        "sync-to {} eq:{item} DCS {current}->{} (+{add})",
                        obj.name,
                        current + add
                    ));
                }
                eq_deltas += 1;
            }
        } else if current > inv.stored {
            let delta = current - inv.stored;
            warehouse
                .remove_item(item.clone(), delta)
                .with_context(|| format_compact!("removing item {item}"))?;
            if eq_deltas < 12 {
                wh_diag(format_compact!(
                    "sync-to {} eq:{item} DCS {current}->{} (-{delta})",
                    obj.name,
                    inv.stored
                ));
            }
            eq_deltas += 1;
        }
    }
    for (name, inv) in obj.warehouse.liquids.iter_mut_cow() {
        let current = snapshot
            .liquid_amount_or_fetch(warehouse, *name)
            .with_context(|| format_compact!("getting liquid amount for {name:?}"))?;
        let current_virtual = if export_farp_liquids_tons {
            dcs_liquid_kg_to_fowl_tons(current)
        } else {
            current
        };
        if current_virtual < inv.stored {
            if checkout_liq_reserved.get(name).copied().unwrap_or(0) > 0 {
                if liq_deltas < 8 {
                    wh_diag(format_compact!(
                        "sync-to {} liq:{name:?} skip restore DCS {current_virtual} virtual {} (open checkout item)",
                        obj.name,
                        inv.stored
                    ));
                }
                liq_deltas += 1;
                continue;
            }
            let want = inv.stored - current_virtual;
            let add = match credits.as_mut() {
                None => want,
                Some((_, liq_credit)) => {
                    let key = (oid, *name);
                    let allowed = liq_credit.get(&key).copied().unwrap_or(0);
                    let add = min(want, allowed);
                    if add < want {
                        wh_diag(format_compact!(
                            "sync-to {} liq:{name:?} clamp virtual {}->{} (uncredited +{})",
                            obj.name,
                            inv.stored,
                            current_virtual + add,
                            want - add
                        ));
                        inv.stored = current_virtual + add;
                    }
                    if add > 0 {
                        let left = liq_credit.entry(key).or_default();
                        *left = left.saturating_sub(add);
                    }
                    add
                }
            };
            if add > 0 {
                let add_kg = if export_farp_liquids_tons {
                    fowl_liquid_tons_to_dcs_kg(add)
                } else {
                    add
                };
                let target_kg = if export_farp_liquids_tons {
                    fowl_liquid_tons_to_dcs_kg(inv.stored)
                } else {
                    inv.stored
                };
                warehouse
                    .add_liquid(*name, add_kg)
                    .with_context(|| format_compact!("adding liquid {name:?}"))?;
                if liq_deltas < 8 {
                    wh_diag(format_compact!(
                        "sync-to {} liq:{name:?} DCS {current}->{target_kg} (+{add_kg})",
                        obj.name
                    ));
                }
                liq_deltas += 1;
            }
        } else if current_virtual > inv.stored {
            let target_kg = if export_farp_liquids_tons {
                fowl_liquid_tons_to_dcs_kg(inv.stored)
            } else {
                inv.stored
            };
            let delta = current.saturating_sub(target_kg);
            if delta > 0 {
                warehouse
                    .remove_liquid(*name, delta)
                    .with_context(|| format_compact!("removing liquid {name:?}"))?;
                if liq_deltas < 8 {
                    wh_diag(format_compact!(
                        "sync-to {} liq:{name:?} DCS {current}->{target_kg} (-{delta})",
                        obj.name
                    ));
                }
                liq_deltas += 1;
            }
        }
    }
    if eq_deltas > 0 || liq_deltas > 0 {
        wh_diag(format_compact!(
            "sync-to {} summary: {eq_deltas} equipment deltas, {liq_deltas} liquid deltas",
            obj.name
        ));
    }
    Ok(())
}

fn sync_warehouse_to_obj(
    obj: &mut Objective,
    warehouse: &warehouse::Warehouse,
    export_farp_liquids_tons: bool,
    snapshot: &WarehouseSnapshot,
) -> Result<()> {
    let mut eq_deltas = 0u32;
    let mut liq_deltas = 0u32;
    for (name, inv) in obj.warehouse.equipment.iter_mut_cow() {
        let prev = inv.stored;
        inv.stored = snapshot.item_count_or_fetch(warehouse, name)?;
        if prev != inv.stored {
            if eq_deltas < 12 {
                wh_diag(format_compact!(
                    "sync-from {} eq:{name} virtual {prev}->{}",
                    obj.name,
                    inv.stored
                ));
            }
            eq_deltas += 1;
        }
    }
    for (name, inv) in obj.warehouse.liquids.iter_mut_cow() {
        let prev = inv.stored;
        let kg = snapshot.liquid_amount_or_fetch(warehouse, *name)?;
        inv.stored = if export_farp_liquids_tons {
            dcs_liquid_kg_to_fowl_tons(kg)
        } else {
            kg
        };
        if prev != inv.stored {
            if liq_deltas < 8 {
                wh_diag(format_compact!(
                    "sync-from {} liq:{name:?} virtual {prev}->{}",
                    obj.name,
                    inv.stored
                ));
            }
            liq_deltas += 1;
        }
    }
    if eq_deltas > 0 || liq_deltas > 0 {
        wh_diag(format_compact!(
            "sync-from {} summary: {eq_deltas} equipment deltas, {liq_deltas} liquid deltas",
            obj.name
        ));
    }
    Ok(())
}

/// ME build may leave `initialAmount=1` on opposite DT rows so DCS registers `linkDynTempl`.
/// After SyncFrom with preserve_fill, zero those aircraft if they are not in the owner export profile.
/// Do not wipe ferried airframes already tracked in virtual stock (`stored > 0`).
fn prune_registration_aircraft_outside_export_profile(
    obj: &mut Objective,
    warehouse: &warehouse::Warehouse<'_>,
    export: &FowlMizExport,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
) -> Result<usize> {
    let Some(profile) = objective_coalition_stock_for_objective(export, obj) else {
        return Ok(0);
    };
    let mut allowed: FxHashSet<String> = FxHashSet::default();
    for (name, item) in &profile.equipment {
        if item.baseline == 0 {
            continue;
        }
        let dcs_name = resolve_export_equipment_dcs_name(name.as_str(), resource_meta);
        let is_ac = resource_meta
            .get(dcs_name.as_str())
            .map(|m| m.is_aircraft)
            .unwrap_or(false);
        if is_ac {
            allowed.insert(dcs_name);
        }
    }
    let inv = warehouse
        .get_inventory(None)
        .context("warehouse inventory for DT registration prune")?;
    let mut pruned = 0usize;
    inv.aircraft()
        .context("aircraft inventory for DT registration prune")?
        .for_each(|name, qty| {
            if qty == 0 || allowed.contains(name.as_str()) {
                return Ok(());
            }
            let key = String::from(name.as_str());
            if obj
                .warehouse
                .equipment
                .get(&key)
                .map(|i| i.stored > 0)
                .unwrap_or(false)
            {
                return Ok(());
            }
            warehouse
                .set_item(name.clone(), 0)
                .with_context(|| format_compact!("zero registration A/C {name}"))?;
            obj.warehouse.equipment.remove_cow(&key);
            pruned += 1;
            Ok(())
        })?;
    Ok(pruned)
}

fn set_warehouse_equipment_count<'lua>(
    lua: MizLua<'lua>,
    warehouse: &warehouse::Warehouse<'lua>,
    name: &String,
    count: u32,
    resource_meta: Option<&FxHashMap<String, WarehouseResourceMeta>>,
) -> Result<()> {
    // Hoggit: setItem accepts name or wsType table — quads avoid alias/name mismatches (KMGU/BKF).
    if let Some(meta) = resource_meta.and_then(|m| m.get(name.as_str())) {
        if !meta.is_aircraft {
            if let Some(quad) = meta.quad {
                let wst = warehouse::WSType::from_quad(lua, quad)
                    .with_context(|| format_compact!("wsType from quad for {name}"))?;
                return warehouse
                    .set_item(warehouse::WarehouseItem::Typ(wst), count)
                    .with_context(|| {
                        format_compact!("set_item wsType {quad:?} ({name}) to {count}")
                    });
            }
        }
    }
    if let Some(quad) = parse_export_ws_type_key(name.as_str()) {
        let wst = warehouse::WSType::from_quad(lua, quad)
            .with_context(|| format_compact!("wsType from export key {name}"))?;
        return warehouse
            .set_item(warehouse::WarehouseItem::Typ(wst), count)
            .with_context(|| format_compact!("set_item wsType {quad:?} to {count}"));
    }
    warehouse
        .set_item(name.clone(), count)
        .with_context(|| format_compact!("set_item {name} to {count}"))
}

/// Drop DCS rows not in virtual; optional full profile row registration (capture reseed).
fn apply_virtual_warehouse_to_dcs<'lua>(
    lua: MizLua<'lua>,
    obj: &Objective,
    warehouse: &warehouse::Warehouse<'lua>,
    export_farp_liquids_tons: bool,
    establish_profile_rows: bool,
    resource_meta: Option<&FxHashMap<String, WarehouseResourceMeta>>,
) -> Result<()> {
    let mut virtual_quads: FxHashSet<[i32; 4]> = FxHashSet::default();
    if let Some(meta) = resource_meta {
        for (name, _) in &obj.warehouse.equipment {
            if let Some(q) = equipment_ws_quad(name.as_str(), meta) {
                virtual_quads.insert(q);
            }
        }
    }
    let inv = warehouse
        .get_inventory(None)
        .context("warehouse getInventory for virtual apply")?;
    let trim_equipment = |items: warehouse::ItemInventory<'_>| -> Result<()> {
        items.for_each(|name, qty| {
            if qty == 0 {
                return Ok(());
            }
            let in_virtual_by_name = obj.warehouse.equipment.get(name.as_str()).is_some();
            let in_virtual_by_quad = resource_meta
                .and_then(|m| m.get(name.as_str()))
                .and_then(|meta| meta.quad)
                .map(|q| virtual_quads.contains(&remap_legacy_kmgu_ws(q)))
                .unwrap_or(false);
            if !in_virtual_by_name && !in_virtual_by_quad {
                if let Some(quad) = resource_meta
                    .and_then(|m| m.get(name.as_str()))
                    .and_then(|meta| meta.quad)
                {
                    clear_dcs_warehouse_equipment_quad(lua, warehouse, quad, name.as_str())?;
                } else {
                    warehouse
                        .remove_item(name.clone(), qty)
                        .with_context(|| format_compact!("remove_item orphan {name}"))?;
                }
                return Ok(());
            }
            let Some(inv) = obj.warehouse.equipment.get(name.as_str()) else {
                // Kept by wsType quad under a different ResourceMap alias; establish sets amount.
                return Ok(());
            };
            let target = inv.stored;
            if qty != target {
                let key = String::from(name.as_str());
                set_warehouse_equipment_count(
                    lua,
                    warehouse,
                    &key,
                    target,
                    resource_meta,
                )?;
            }
            Ok(())
        })
    };
    trim_equipment(inv.weapons().context("warehouse weapons for virtual apply")?)?;
    trim_equipment(inv.aircraft().context("warehouse aircraft for virtual apply")?)?;
    for typ in LiquidType::ALL {
        let target = obj
            .warehouse
            .liquids
            .get(&typ)
            .map(|i| {
                if export_farp_liquids_tons {
                    fowl_liquid_tons_to_dcs_kg(i.stored)
                } else {
                    i.stored
                }
            })
            .unwrap_or(0);
        let current = warehouse
            .get_liquid_amount(typ)
            .with_context(|| format_compact!("get_liquid_amount {typ:?}"))?;
        if obj.warehouse.liquids.get(&typ).is_none() {
            if current > 0 {
                warehouse
                    .remove_liquid(typ, current)
                    .with_context(|| format_compact!("remove_liquid orphan {typ:?}"))?;
            }
        } else if current != target {
            warehouse
                .set_liquid_amount(typ, target)
                .with_context(|| format_compact!("set_liquid_amount {typ:?} to {target} kg"))?;
        }
    }
    if establish_profile_rows {
        for (name, inv) in &obj.warehouse.equipment {
            set_warehouse_equipment_count(lua, warehouse, name, inv.stored, resource_meta)?;
        }
        for (typ, inv) in &obj.warehouse.liquids {
            let kg = if export_farp_liquids_tons {
                fowl_liquid_tons_to_dcs_kg(inv.stored)
            } else {
                inv.stored
            };
            warehouse
                .set_liquid_amount(*typ, kg)
                .with_context(|| format_compact!("establish warehouse liquid {typ:?}"))?;
        }
    }
    Ok(())
}

/// Ground DEP FARP: trim orphans and establish virtual rows (incl. 0/`capacity` stubs).
fn reconcile_dcs_warehouse_to_virtual<'lua>(
    lua: MizLua<'lua>,
    obj: &Objective,
    warehouse: &warehouse::Warehouse<'lua>,
    resource_meta: Option<&FxHashMap<String, WarehouseResourceMeta>>,
) -> Result<()> {
    apply_virtual_warehouse_to_dcs(lua, obj, warehouse, true, true, resource_meta)
}

fn equipment_capacity_for_discovered_row(
    obj: &Objective,
    name: &str,
    stored: u32,
    export: &FowlMizExport,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
    whcfg: Option<&bfprotocols::cfg::WarehouseConfig>,
    production: Option<&Production>,
    on_water: bool,
) -> u32 {
    if let Some(profile) = objective_coalition_stock_for_objective(export, obj) {
        let item = if objective_is_ground_dep_farp(obj) {
            profile_export_equipment_item(profile, name, resource_meta)
        } else {
            profile.equipment.get(name)
        };
        if let Some(item) = item {
            if item.baseline > 0 {
                return item.baseline;
            }
        }
    }
    if let Some(inv) = obj.warehouse.equipment.get(name) {
        if inv.capacity > 0 {
            // Keep template ceiling; stored may exceed after dynamic cargo To stock.
            return inv.capacity;
        }
    }
    if let (Some(whcfg), Some(prod)) = (whcfg, production) {
        if let Some(eq) = prod.equipment.get(name) {
            return whcfg.capacity(&obj.kind, on_water, eq.production);
        }
    }
    stored.max(1)
}

fn liquid_capacity_for_discovered_row(
    obj: &Objective,
    typ: LiquidType,
    stored: u32,
    export: &FowlMizExport,
    whcfg: Option<&bfprotocols::cfg::WarehouseConfig>,
    production: Option<&Production>,
    on_water: bool,
) -> u32 {
    if let Some(profile) = objective_coalition_stock_for_objective(export, obj) {
        for (key, liq) in &profile.liquids {
            if liquid_type_from_export_key(key).ok() == Some(typ) && liq.baseline > 0 {
                return liq.baseline;
            }
        }
    }
    if let Some(inv) = obj.warehouse.liquids.get(&typ) {
        if inv.capacity > 0 {
            return inv.capacity;
        }
    }
    if let (Some(whcfg), Some(prod)) = (whcfg, production) {
        if let Some(qty) = prod.liquids.get(&typ) {
            return whcfg.capacity(&obj.kind, on_water, *qty);
        }
    }
    stored.max(1)
}

/// FARP pads: virtual rows keyed by pad template when runtime objective name differs from export.
fn discover_dcs_warehouse_into_obj(
    obj: &mut Objective,
    _warehouse: &warehouse::Warehouse,
    export: &FowlMizExport,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
    whcfg: Option<&bfprotocols::cfg::WarehouseConfig>,
    production: Option<&Production>,
    on_water: bool,
    snapshot: &WarehouseSnapshot,
) -> Result<()> {
    let profile = objective_coalition_stock_for_objective(export, obj);
    let mut ingest_equipment_row = |name: &String, stored: u32| -> Result<()> {
        if stored == 0 {
            return Ok(());
        }
        let meta = resource_meta.get(name.as_str()).copied();
        if !equipment_allowed_for_objective(export, obj, obj.owner, name.as_str(), meta) {
            return Ok(());
        }
        if let Some(profile) = profile {
            if !discover_equipment_allowed_by_export_profile(
                obj,
                profile,
                name.as_str(),
                resource_meta,
            ) && !profile.equipment.is_empty()
            {
                return Ok(());
            }
        }
        let capacity = equipment_capacity_for_discovered_row(
            obj,
            name.as_str(),
            stored,
            export,
            resource_meta,
            whcfg,
            production,
            on_water,
        );
        let row = obj
            .warehouse
            .equipment
            .get_or_default_cow(String::from(name.as_str()));
        row.stored = stored;
        if capacity > 0 {
            row.capacity = capacity;
        } else if row.capacity == 0 {
            row.capacity = stored.max(1);
        }
        Ok(())
    };
    for (name, stored) in &snapshot.weapons {
        ingest_equipment_row(name, *stored)?;
    }
    for (name, stored) in &snapshot.aircraft {
        ingest_equipment_row(name, *stored)?;
    }
    for typ in LiquidType::ALL {
        let Some(stored) = snapshot.liquids[typ as usize] else {
            continue;
        };
        if stored == 0 {
            continue;
        }
        if let Some(profile) = profile {
            let keep = profile
                .liquids
                .keys()
                .any(|k| liquid_type_from_export_key(k).ok() == Some(typ));
            if !profile.liquids.is_empty() && !keep {
                continue;
            }
        }
        let stored_virtual = if objective_liquids_stored_as_tons(export, obj) {
            dcs_liquid_kg_to_fowl_tons(stored)
        } else {
            stored
        };
        let capacity = liquid_capacity_for_discovered_row(
            obj,
            typ,
            stored_virtual,
            export,
            whcfg,
            production,
            on_water,
        );
        let row = obj.warehouse.liquids.get_or_default_cow(typ);
        row.stored = stored_virtual;
        if capacity > 0 {
            row.capacity = capacity;
        } else if row.capacity == 0 {
            row.capacity = stored_virtual.max(1);
        }
    }
    Ok(())
}

/// FARP/helipad `getInventory` can omit SKUs that `getItemCount` still returns.
/// Ensure side production keys exist in virtual for logistics/production.
fn hydrate_production_keys_from_dcs(
    obj: &mut Objective,
    warehouse: &warehouse::Warehouse,
    export: &FowlMizExport,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
    whcfg: Option<&bfprotocols::cfg::WarehouseConfig>,
    production: &Production,
    on_water: bool,
    snapshot: &WarehouseSnapshot,
) -> Result<u32> {
    let mut new_eq = 0u32;
    for name in production.equipment.keys() {
        let meta = resource_meta.get(name).copied();
        if !equipment_allowed_for_objective(export, obj, obj.owner, name.as_str(), meta) {
            continue;
        }
        let stored = snapshot
            .item_count_or_fetch(warehouse, name)
            .with_context(|| format_compact!("get_item_count production hydrate {name}"))?;
        let capacity = equipment_capacity_for_discovered_row(
            obj,
            name.as_str(),
            stored,
            export,
            resource_meta,
            whcfg,
            Some(production),
            on_water,
        );
        let existed = obj.warehouse.equipment.get(name).is_some();
        let row = obj.warehouse.equipment.get_or_default_cow(name.clone());
        row.stored = stored;
        if capacity > 0 {
            row.capacity = capacity;
        } else if row.capacity == 0 {
            row.capacity = stored.max(1);
        }
        if !existed {
            new_eq = new_eq.saturating_add(1);
        }
    }
    for typ in production.liquids.keys() {
        let stored_kg = snapshot
            .liquid_amount_or_fetch(warehouse, *typ)
            .with_context(|| format_compact!("get_liquid_amount production hydrate {typ:?}"))?;
        let stored = if objective_liquids_stored_as_tons(export, obj) {
            dcs_liquid_kg_to_fowl_tons(stored_kg)
        } else {
            stored_kg
        };
        let capacity = liquid_capacity_for_discovered_row(
            obj,
            *typ,
            stored,
            export,
            whcfg,
            Some(production),
            on_water,
        );
        let row = obj.warehouse.liquids.get_or_default_cow(*typ);
        row.stored = stored;
        if capacity > 0 {
            row.capacity = capacity;
        } else if row.capacity == 0 {
            row.capacity = stored.max(1);
        }
    }
    if new_eq > 0 {
        wh_diag(format_compact!(
            "production-hydrate {}: +{new_eq} equipment keys via get_item_count",
            obj.name
        ));
    }
    Ok(new_eq)
}

fn mark_production_equipment_dcs_tracked(
    ephemeral: &mut super::ephemeral::Ephemeral,
    oid: ObjectiveId,
    production: &Production,
) {
    let Some(tracked) = ephemeral.warehouse_dcs_equipment_names.get_mut(&oid) else {
        return;
    };
    for name in production.equipment.keys() {
        tracked.insert(name.clone());
    }
}

fn get_supplier<'lua>(lua: MizLua<'lua>, template: String) -> Result<warehouse::Warehouse<'lua>> {
    Airbase::get_by_name(lua, template.clone())
        .with_context(|| format_compact!("getting airbase {}", template))?
        .get_warehouse()
        .context("getting warehouse")
}

fn export_has_any_weapon_allowlist(export: &FowlMizExport) -> bool {
    !export.blue_weapon_ws.is_empty() || !export.red_weapon_ws.is_empty()
}

fn export_has_objective_stock(export: &FowlMizExport) -> bool {
    !export.objective_stock.is_empty()
}

fn objective_coalition_stock_for_side<'a>(
    export: &'a FowlMizExport,
    objective_name: &str,
    side: Side,
) -> Option<&'a ObjectiveCoalitionStock> {
    let by_coa = export.objective_stock.get(objective_name)?;
    Some(match side {
        Side::Blue => &by_coa.blue,
        Side::Red => &by_coa.red,
        Side::Neutral => return None,
    })
}

/// Pozemní DEP FARP (`DEPBFARPPAD*`); not naval deck pads or carrier airbases.
fn objective_is_ground_dep_farp(obj: &Objective) -> bool {
    matches!(obj.kind, ObjectiveKind::Farp { mobile: false, .. })
}

/// Export `objective_stock` for mobile naval pads (allowlist / defaults), not DEP pads.
fn farp_export_lookup_keys(obj: &Objective) -> Option<SmallVec<[String; 3]>> {
    let ObjectiveKind::Farp {
        mobile: true,
        pad_template,
        ..
    } = &obj.kind
    else {
        return None;
    };
    let mut keys: SmallVec<[String; 3]> = smallvec![];
    let display = ship_pad_display_name(pad_template.as_str());
    if display.as_str() != obj.name.as_str() {
        keys.push(String::from(display));
    }
    if pad_template.as_str() != obj.name.as_str() {
        keys.push(pad_template.clone());
    }
    if keys.is_empty() {
        None
    } else {
        Some(keys)
    }
}

fn dep_farp_export_profile<'a>(
    export: &'a FowlMizExport,
    obj: &Objective,
) -> Option<&'a ObjectiveCoalitionStock> {
    if !objective_is_ground_dep_farp(obj) {
        return None;
    }
    let ObjectiveKind::Farp { pad_template, .. } = &obj.kind else {
        return None;
    };
    objective_coalition_stock_for_side(export, pad_template.as_str(), obj.owner).or_else(|| {
        objective_coalition_stock_for_side(export, obj.name.as_str(), obj.owner)
    })
}

/// Ground DEP FARP with per-pad export stock: 20% initial fill, DCS sync in tons, virtual prune.
fn objective_is_ground_dep_farp_export(export: &FowlMizExport, obj: &Objective) -> bool {
    dep_farp_export_profile(export, obj).is_some()
}

/// Allowlist stubs (`stored=0`, `capacity>=1`) so deslot / dyn cargo can land like other hubs.
fn seed_dep_farp_allowlist_stubs(
    obj: &mut Objective,
    export: &FowlMizExport,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
) {
    let pad = match &obj.kind {
        ObjectiveKind::Farp { pad_template, .. } => pad_template.as_str(),
        _ => return,
    };
    let Some((aircraft, weapon_ws)) = objective_defaults_for_side(export, pad, obj.owner)
        .or_else(|| objective_defaults_for_side(export, obj.name.as_str(), obj.owner))
    else {
        return;
    };
    for ac in aircraft {
        let row = obj
            .warehouse
            .equipment
            .get_or_default_cow(String::from(ac.as_str()));
        if row.capacity == 0 {
            row.capacity = 1;
        }
    }
    for quad in weapon_ws {
        let name = preferred_resource_meta_name_for_quad(*quad, resource_meta).unwrap_or_else(|| {
            String::from(format_compact!(
                "wsType [{},{},{},{}]",
                quad[0], quad[1], quad[2], quad[3]
            ))
        });
        let row = obj.warehouse.equipment.get_or_default_cow(name);
        if row.capacity == 0 {
            row.capacity = 1;
        }
    }
}

/// Fowl export / bftools `InitFuel` baselines: metric tons; DCS `getLiquidAmount` / `setLiquidAmount`: kg.
const FOWL_LIQUID_TONS_TO_DCS_KG: u32 = 1000;

/// Export `InitFuel` / `objective_stock` liquid baselines are metric tons; DCS API uses kg.
pub(crate) fn objective_liquids_stored_as_tons(export: &FowlMizExport, obj: &Objective) -> bool {
    if matches!(obj.kind, ObjectiveKind::Production) {
        return false;
    }
    objective_coalition_stock_for_objective(export, obj).is_some()
        || objective_is_ground_dep_farp_export(export, obj)
}

pub(crate) fn fowl_liquid_tons_to_dcs_kg(tons: u32) -> u32 {
    tons.saturating_mul(FOWL_LIQUID_TONS_TO_DCS_KG)
}

pub(crate) fn dcs_liquid_kg_to_fowl_tons(kg: u32) -> u32 {
    kg / FOWL_LIQUID_TONS_TO_DCS_KG
}

/// Persisted deploy: virtual rows already set (e.g. after 20% init); do not hydrate from ME pad template on load.
fn dep_farp_has_persisted_virtual_stock(obj: &Objective) -> bool {
    if !objective_is_ground_dep_farp(obj) {
        return false;
    }
    for (_, inv) in &obj.warehouse.equipment {
        if inv.capacity > 0 {
            return true;
        }
    }
    for (_, inv) in &obj.warehouse.liquids {
        if inv.capacity > 0 {
            return true;
        }
    }
    false
}

fn objective_coalition_stock_for_objective_side<'a>(
    export: &'a FowlMizExport,
    obj: &Objective,
    side: Side,
) -> Option<&'a ObjectiveCoalitionStock> {
    if objective_is_ground_dep_farp(obj) {
        let ObjectiveKind::Farp { pad_template, .. } = &obj.kind else {
            return None;
        };
        return objective_coalition_stock_for_side(export, pad_template.as_str(), side).or_else(
            || objective_coalition_stock_for_side(export, obj.name.as_str(), side),
        );
    }
    if let Some(stock) = objective_coalition_stock_for_side(export, obj.name.as_str(), side) {
        return Some(stock);
    }
    let keys = farp_export_lookup_keys(obj)?;
    for key in keys {
        if let Some(stock) = objective_coalition_stock_for_side(export, key.as_str(), side) {
            return Some(stock);
        }
    }
    None
}

fn objective_coalition_stock_for_objective<'a>(
    export: &'a FowlMizExport,
    obj: &Objective,
) -> Option<&'a ObjectiveCoalitionStock> {
    objective_coalition_stock_for_objective_side(export, obj, obj.owner)
}

/// New clean campaign only: list objectives missing Blue and/or Red `objective_stock` rows.
fn missing_objective_stock_profile_labels(
    export: &FowlMizExport,
    objectives: &super::MapM<ObjectiveId, Objective>,
) -> Vec<CompactString> {
    let mut missing: Vec<CompactString> = Vec::new();
    for (_, obj) in objectives {
        if matches!(obj.kind, ObjectiveKind::Production) {
            continue;
        }
        let mut sides: SmallVec<[&'static str; 2]> = smallvec![];
        if objective_coalition_stock_for_objective_side(export, obj, Side::Blue).is_none() {
            sides.push("Blue");
        }
        if objective_coalition_stock_for_objective_side(export, obj, Side::Red).is_none() {
            sides.push("Red");
        }
        if !sides.is_empty() {
            missing.push(format_compact!("{} ({})", obj.name, sides.join(", ")));
        }
    }
    missing.sort();
    missing
}

/// Capture spoils: old warehouse stock that is also in the new owner's export template.
/// Amounts are exact (may exceed new template baseline); Neutral→capture needs no old profile.
fn capture_spoils_intersection(
    export: &FowlMizExport,
    obj: &Objective,
    _previous_owner: Side,
    new_owner: Side,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
    warehouse_eq: &FxHashMap<String, u32>,
    warehouse_liq: &FxHashMap<LiquidType, u32>,
) -> (FxHashMap<String, u32>, FxHashMap<LiquidType, u32>) {
    let mut spoils_eq: FxHashMap<String, u32> = FxHashMap::default();
    let mut spoils_liq: FxHashMap<LiquidType, u32> = FxHashMap::default();
    let Some(new_prof) = objective_coalition_stock_for_objective_side(export, obj, new_owner)
    else {
        return (spoils_eq, spoils_liq);
    };
    let new_eq: FxHashSet<String> = new_prof
        .equipment
        .iter()
        .filter(|(_, item)| item.baseline > 0)
        .map(|(k, _)| resolve_export_equipment_dcs_name(k.as_str(), resource_meta))
        .collect();
    for (name, &stored) in warehouse_eq {
        if stored > 0 && new_eq.contains(name) {
            spoils_eq.insert(name.clone(), stored);
        }
    }
    let new_liq: FxHashSet<LiquidType> = new_prof
        .liquids
        .iter()
        .filter(|(_, item)| item.baseline > 0)
        .filter_map(|(k, _)| liquid_type_from_export_key(k.as_str()).ok())
        .collect();
    for (typ, &stored) in warehouse_liq {
        if stored > 0 && new_liq.contains(typ) {
            spoils_liq.insert(*typ, stored);
        }
    }
    (spoils_eq, spoils_liq)
}

fn objective_defaults_for_objective<'a>(
    export: &'a FowlMizExport,
    obj: &Objective,
    side: Side,
) -> Option<(&'a [std::string::String], &'a [[i32; 4]])> {
    if let Some(d) = objective_defaults_for_side(export, obj.name.as_str(), side) {
        return Some(d);
    }
    let keys = farp_export_lookup_keys(obj)?;
    for key in keys {
        if let Some(d) = objective_defaults_for_side(export, key.as_str(), side) {
            return Some(d);
        }
    }
    None
}

fn liquid_type_from_export_key(key: &str) -> Result<LiquidType> {
    match key {
        "jet_fuel" => Ok(LiquidType::JetFuel),
        "gasoline" => Ok(LiquidType::Avgas),
        "diesel" => Ok(LiquidType::Diesel),
        "methanol_mixture" => Ok(LiquidType::MW50),
        _ => bail!("unknown liquid key in Fowl export: {key}"),
    }
}

/// DCS ME / warehouse liquid list order; unknown `LiquidType` variants follow sorted by discriminant.
const FUELS_INFOBAR_ORDER: [LiquidType; 4] = [
    LiquidType::JetFuel,
    LiquidType::Avgas,
    LiquidType::MW50,
    LiquidType::Diesel,
];

fn objective_liquid_stored_tons(stored_in_tons: bool, stored: u32) -> u32 {
    if stored_in_tons {
        stored
    } else {
        dcs_liquid_kg_to_fowl_tons(stored)
    }
}

/// Non-zero liquid stocks for F10 fuel infobar (`50+20`), metric tons; `0` when empty.
pub(super) fn objective_warehouse_fuel_infobar_amounts(
    export: &FowlMizExport,
    obj: &Objective,
) -> (CompactString, u8) {
    let stored_in_tons = objective_liquids_stored_as_tons(export, obj);
    let mut out = CompactString::new("");
    let mut first = true;
    let mut kinds = 0u8;
    let mut push = |tons: u32| {
        if tons == 0 {
            return;
        }
        kinds = kinds.saturating_add(1);
        if !first {
            out.push('+');
        }
        out.push_str(format_compact!("{tons}").as_str());
        first = false;
    };
    for typ in FUELS_INFOBAR_ORDER {
        let Some(inv) = obj.warehouse.liquids.get(&typ) else {
            continue;
        };
        push(objective_liquid_stored_tons(stored_in_tons, inv.stored));
    }
    let mut extra: SmallVec<[(LiquidType, u32); 4]> = smallvec![];
    for (typ, inv) in obj.warehouse.liquids.into_iter() {
        if FUELS_INFOBAR_ORDER.contains(&typ) {
            continue;
        }
        let tons = objective_liquid_stored_tons(stored_in_tons, inv.stored);
        if tons > 0 {
            extra.push((*typ, tons));
        }
    }
    extra.sort_by_key(|(typ, _)| *typ as u8);
    for (_, tons) in extra {
        push(tons);
    }
    let amounts = if first {
        CompactString::from("0")
    } else {
        out
    };
    (amounts, kinds)
}

fn parse_export_ws_type_key(key: &str) -> Option<[i32; 4]> {
    let inner = key.strip_prefix("wsType [")?.strip_suffix(']')?;
    let parts: Vec<i32> = inner
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    match parts.as_slice() {
        [a, b, c, d] => Some(remap_legacy_kmgu_ws([*a, *b, *c, *d])),
        _ => None,
    }
}

/// Zone/INV legacy KMGU markers → armable BKF/KMGU-2 dispenser wsTypes.
fn remap_legacy_kmgu_ws(ws: [i32; 4]) -> [i32; 4] {
    match ws {
        [4, 5, 32, 94] => [4, 5, 38, 361],
        [4, 5, 32, 95] => [4, 5, 38, 362],
        other => other,
    }
}

/// ME may keep both legacy `[4,5,32,94|95]` and armable `[4,5,38,361|362]` rows; DCS
/// Inventory treats them as distinct — clear every alias when zeroing orphans.
fn kmgu_ws_aliases(ws: [i32; 4]) -> SmallVec<[[i32; 4]; 2]> {
    match remap_legacy_kmgu_ws(ws) {
        [4, 5, 38, 361] => smallvec![[4, 5, 38, 361], [4, 5, 32, 94]],
        [4, 5, 38, 362] => smallvec![[4, 5, 38, 362], [4, 5, 32, 95]],
        other => smallvec![other],
    }
}

/// Zero DCS stock by wsType (KMGU/BKF name aliases are unreliable for removeItem).
fn clear_dcs_warehouse_equipment_quad<'lua>(
    lua: MizLua<'lua>,
    warehouse: &warehouse::Warehouse<'lua>,
    quad: [i32; 4],
    label: &str,
) -> Result<()> {
    for q in kmgu_ws_aliases(quad) {
        let wst = warehouse::WSType::from_quad(lua, q).with_context(|| {
            format_compact!("wsType from quad {q:?} clearing {label}")
        })?;
        warehouse
            .set_item(warehouse::WarehouseItem::Typ(wst), 0)
            .with_context(|| format_compact!("set_item wsType {q:?} (clear {label}) to 0"))?;
    }
    Ok(())
}

fn equipment_ws_quad(
    name: &str,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
) -> Option<[i32; 4]> {
    if let Some(meta) = resource_meta.get(name) {
        if let Some(q) = meta.quad {
            return Some(remap_legacy_kmgu_ws(q));
        }
    }
    parse_export_ws_type_key(name)
}

fn preferred_resource_meta_name_for_quad(
    quad: [i32; 4],
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
) -> Option<String> {
    let mut best: Option<&String> = None;
    for (name, meta) in resource_meta {
        if meta.quad == Some(quad) {
            best = Some(match best {
                None => name,
                Some(cur) => {
                    let pick = preferred_dcs_equipment_name(cur.as_str(), name.as_str());
                    if pick == name.as_str() {
                        name
                    } else {
                        cur
                    }
                }
            });
        }
    }
    best.cloned()
}

fn resolve_export_equipment_dcs_name(
    export_key: &str,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
) -> String {
    if let Some(quad) = parse_export_ws_type_key(export_key) {
        if let Some(name) = preferred_resource_meta_name_for_quad(quad, resource_meta) {
            return name;
        }
    }
    if let Some(meta) = resource_meta.get(export_key) {
        if let Some(quad) = meta.quad {
            let quad = remap_legacy_kmgu_ws(quad);
            if let Some(name) = preferred_resource_meta_name_for_quad(quad, resource_meta) {
                return name;
            }
        }
    }
    String::from(export_key)
}

/// Prefer Warehouse.setItem-friendly labels (KMGU/BKF/UPK…), not numeric launcher ids.
fn dcs_equipment_name_score(s: &str) -> i32 {
    let u = s.to_ascii_uppercase();
    if u.contains("EMPTY") {
        return 2000;
    }
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
        return 1500;
    }
    if u.contains("BYCLSID") || u.contains("CATEGORIES/") || u.starts_with("DB/") {
        return 900;
    }
    if (u.starts_with('{') && u.ends_with('}')) || u.contains("GUID") {
        return 700;
    }
    // Composite dispenser / gun-pod family: human labels beat short CLSID stubs.
    if u.contains("KMGU") && (u.contains(" - ") || u.contains("DISPENSER")) {
        return -50;
    }
    if u.contains("BKF") && u.contains(" - ") {
        return -45;
    }
    if u.contains("KMGU") || u.contains("BKF") || u.contains("UPK") || u.contains("SPPU") || u.contains("PKT")
    {
        if u.contains(" - ") || u.contains("GUN POD") || u.contains("MMG") {
            return -40;
        }
        return -10;
    }
    if u.contains("GIAT") || u.contains("M621") {
        return -20;
    }
    s.len() as i32
}

fn preferred_dcs_equipment_name<'a>(a: &'a str, b: &'a str) -> &'a str {
    let sa = dcs_equipment_name_score(a);
    let sb = dcs_equipment_name_score(b);
    if sa != sb {
        return if sa < sb { a } else { b };
    }
    if a.len() != b.len() {
        return if a.len() < b.len() { a } else { b };
    }
    if a < b {
        a
    } else {
        b
    }
}

/// Merge export `wsType [...]` virtual rows onto resolved DCS resource names.
fn canonicalize_virtual_equipment_keys(
    obj: &mut Objective,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
) {
    let names: SmallVec<[String; 64]> = obj
        .warehouse
        .equipment
        .iter_mut_cow()
        .map(|(name, _)| name.clone())
        .collect();
    for old in names {
        let canonical = resolve_export_equipment_dcs_name(old.as_str(), resource_meta);
        if canonical == old {
            continue;
        }
        let Some(old_inv) = obj.warehouse.equipment.remove_cow(&old) else {
            continue;
        };
        let row = obj.warehouse.equipment.get_or_default_cow(canonical);
        if old_inv.stored > row.stored {
            row.stored = old_inv.stored;
        }
        if old_inv.capacity > row.capacity {
            row.capacity = old_inv.capacity;
        }
        if row.capacity == 0 && row.stored > 0 {
            row.capacity = row.stored;
        }
    }
}

/// After DCS setItem, align virtual keys to getInventory aliases (FARP ME name ≠ ResourceMap preferred).
fn rematch_virtual_equipment_to_dcs_names(
    obj: &mut Objective,
    dcs_names: &FxHashSet<String>,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
) {
    let mut quad_to_dcs: FxHashMap<[i32; 4], String> = FxHashMap::default();
    for name in dcs_names {
        let Some(meta) = resource_meta.get(name.as_str()) else {
            continue;
        };
        let Some(q) = meta.quad.map(remap_legacy_kmgu_ws) else {
            continue;
        };
        match quad_to_dcs.get(&q) {
            None => {
                quad_to_dcs.insert(q, name.clone());
            }
            Some(cur) => {
                let pick = preferred_dcs_equipment_name(cur.as_str(), name.as_str());
                if pick == name.as_str() {
                    quad_to_dcs.insert(q, name.clone());
                }
            }
        }
    }
    let names: SmallVec<[String; 64]> = obj
        .warehouse
        .equipment
        .iter_mut_cow()
        .map(|(name, _)| name.clone())
        .collect();
    for old in names {
        let Some(quad) = equipment_ws_quad(old.as_str(), resource_meta) else {
            continue;
        };
        let Some(canonical) = quad_to_dcs.get(&quad).cloned() else {
            continue;
        };
        if canonical == old {
            continue;
        }
        let Some(old_inv) = obj.warehouse.equipment.remove_cow(&old) else {
            continue;
        };
        let row = obj.warehouse.equipment.get_or_default_cow(canonical);
        if old_inv.stored > row.stored {
            row.stored = old_inv.stored;
        }
        if old_inv.capacity > row.capacity {
            row.capacity = old_inv.capacity;
        }
        if row.capacity == 0 && row.stored > 0 {
            row.capacity = row.stored;
        }
    }
}

fn collect_dcs_warehouse_equipment_names(
    warehouse: &warehouse::Warehouse,
) -> Result<FxHashSet<String>> {
    let inv = warehouse
        .get_inventory(None)
        .context("warehouse getInventory for supply tracking")?;
    let mut out: FxHashSet<String> = FxHashSet::default();
    let mut ingest = |items: warehouse::ItemInventory<'_>| -> Result<()> {
        items.for_each(|name, _qty| {
            out.insert(name);
            Ok(())
        })
    };
    ingest(inv.weapons().context("warehouse weapon inventory for supply tracking")?)?;
    ingest(inv.aircraft().context("warehouse aircraft inventory for supply tracking")?)?;
    Ok(out)
}

fn record_objective_dcs_equipment_names(
    ephemeral: &mut super::ephemeral::Ephemeral,
    oid: ObjectiveId,
    warehouse: &warehouse::Warehouse,
) -> Result<()> {
    ephemeral
        .warehouse_dcs_equipment_names
        .insert(oid, collect_dcs_warehouse_equipment_names(warehouse)?);
    Ok(())
}

/// Snapshot-fed variant of `record_objective_dcs_equipment_names` (dedup `getInventory`).
fn record_objective_dcs_equipment_names_from_snapshot(
    ephemeral: &mut super::ephemeral::Ephemeral,
    oid: ObjectiveId,
    snapshot: &WarehouseSnapshot,
) {
    ephemeral
        .warehouse_dcs_equipment_names
        .insert(oid, snapshot.equipment_names.clone());
}

/// Non-OLO: drop airframe demand for types not in the objective export template (baseline 0 / missing).
/// Keep ferried stock (`stored > 0`) like delivered weapons outside the local template.
fn clamp_non_olo_airframe_rows_to_export(
    obj: &mut Objective,
    export: &FowlMizExport,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
) {
    if matches!(obj.kind, ObjectiveKind::Logistics | ObjectiveKind::Production) {
        return;
    }
    let profile = objective_coalition_stock_for_objective(export, obj);
    for (name, inv) in obj.warehouse.equipment.iter_mut_cow() {
        let Some(meta) = resource_meta.get(name) else {
            continue;
        };
        if !meta.is_aircraft {
            continue;
        }
        let baseline = profile
            .and_then(|p| profile_export_equipment_item(p, name.as_str(), resource_meta))
            .map(|item| item.baseline)
            .unwrap_or(0);
        if baseline == 0 {
            if inv.stored > 0 {
                inv.capacity = inv.capacity.max(inv.stored);
                continue;
            }
            inv.capacity = 0;
            inv.stored = 0;
        }
    }
}

/// Ferried weapon SKUs outside the objective profile keep `capacity >= stored` (OLO autofill gate stays closed).
fn raise_out_of_profile_weapon_capacity_to_stored(
    obj: &mut Objective,
    export: &FowlMizExport,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
) {
    if !export_has_objective_stock(export) {
        return;
    }
    let Some(profile) = objective_coalition_stock_for_objective(export, obj)
        .filter(|p| p.equipment.values().any(|i| i.baseline > 0))
    else {
        return;
    };
    for (name, inv) in obj.warehouse.equipment.iter_mut_cow() {
        if inv.stored <= inv.capacity {
            continue;
        }
        let Some(meta) = resource_meta.get(name) else {
            continue;
        };
        if meta.is_aircraft {
            continue;
        }
        let in_profile = profile_export_equipment_item(profile, name.as_str(), resource_meta)
            .is_some_and(|i| i.baseline > 0);
        if !in_profile {
            inv.capacity = inv.stored;
        }
    }
}

/// Weapon SKU a deslotting unit / absorbed crate may credit: ordnance only (no guns, pods), coalition allowlist applies.
fn weapon_credit_allowed(export: &FowlMizExport, side: Side, meta: &WarehouseResourceMeta) -> bool {
    if meta.is_aircraft {
        return false;
    }
    let Some(quad) = meta.quad else {
        return false;
    };
    if quad[0] != 4 || !matches!(quad[1], 4 | 5 | 7 | 8) {
        return false;
    }
    if !export_has_any_weapon_allowlist(export) {
        return true;
    }
    let list = side_allowlist(export, side);
    if list.is_empty() {
        return true;
    }
    let norm = remap_legacy_kmgu_ws(quad);
    list.iter().any(|w| *w == quad || *w == norm)
}

/// DT registration / filler pattern: empty 0/1 (or capacity 1) rows must not skew Supply %.
/// Warehouse rows are unchanged — this is only for the Supply % average.
fn equipment_counts_toward_supply_pct(inv: &Inventory) -> bool {
    !(inv.stored == 0 && inv.capacity <= 1)
}

fn equipment_is_airframe(
    name: &str,
    resource_meta: Option<&FxHashMap<String, WarehouseResourceMeta>>,
) -> bool {
    resource_meta
        .and_then(|m| m.get(name))
        .map(|m| m.is_aircraft)
        .unwrap_or(false)
}

/// Hub auto-fill / template-zero Supply %: owner's export `objective_stock` with `baseline > 0`.
/// No usable profile → unrestricted (legacy). Enemy / missing SKU → false.
fn equipment_autofill_allowed_by_owner_template(
    export: Option<&FowlMizExport>,
    obj: &Objective,
    name: &str,
    resource_meta: Option<&FxHashMap<String, WarehouseResourceMeta>>,
) -> bool {
    let Some(export) = export.filter(|e| export_has_objective_stock(e)) else {
        return true;
    };
    let Some(profile) = objective_coalition_stock_for_objective(export, obj) else {
        return true;
    };
    if !profile.equipment.values().any(|i| i.baseline > 0) {
        return true;
    }
    let empty = FxHashMap::default();
    let meta = resource_meta.unwrap_or(&empty);
    profile_export_equipment_item(profile, name, meta).is_some_and(|i| i.baseline > 0)
}

/// Supply % row: DCS-tracked (incl. ferried), or untracked friendly-template row (qty-0 omitted by DCS).
fn equipment_included_in_supply_pct(
    name: &str,
    inv: &Inventory,
    dcs_tracked: Option<&FxHashSet<String>>,
    export: Option<&FowlMizExport>,
    obj: &Objective,
    resource_meta: Option<&FxHashMap<String, WarehouseResourceMeta>>,
) -> bool {
    if inv.capacity == 0 || !equipment_counts_toward_supply_pct(inv) {
        return false;
    }
    // Ferried weapons outside the owner profile never count toward Supply %.
    if resource_meta.is_some_and(|m| m.get(name).is_some_and(|x| !x.is_aircraft))
        && !equipment_autofill_allowed_by_owner_template(export, obj, name, resource_meta)
    {
        return false;
    }
    let tracked = match dcs_tracked {
        None => true,
        Some(t) => t.contains(name),
    };
    if tracked {
        return true;
    }
    let Some(export) = export.filter(|e| export_has_objective_stock(e)) else {
        return false;
    };
    equipment_autofill_allowed_by_owner_template(Some(export), obj, name, resource_meta)
}

/// Markup Supply % after a DCS snapshot: qty-0 rows do not count (template ghosts, forced production keys).
/// Logistics auto-fill still uses `equipment_included_in_supply_pct`. No snapshot yet: same as that filter.
fn equipment_counts_toward_displayed_supply(
    name: &str,
    inv: &Inventory,
    dcs_tracked: Option<&FxHashSet<String>>,
    export: Option<&FowlMizExport>,
    obj: &Objective,
    resource_meta: Option<&FxHashMap<String, WarehouseResourceMeta>>,
) -> bool {
    if !equipment_included_in_supply_pct(
        name,
        inv,
        dcs_tracked,
        export,
        obj,
        resource_meta,
    ) {
        return false;
    }
    dcs_tracked.is_none() || inv.stored > 0
}

/// Average Supply % for airframe or non-airframe rows (logistics gate, includes template qty-0).
/// `None` when the bucket has no countable rows.
fn equipment_bucket_supply_pct(
    obj: &Objective,
    dcs_tracked: Option<&FxHashSet<String>>,
    export: Option<&FowlMizExport>,
    resource_meta: Option<&FxHashMap<String, WarehouseResourceMeta>>,
    airframes: bool,
) -> Option<u8> {
    let mut n = 0u32;
    let mut sum = 0u32;
    for (name, inv) in &obj.warehouse.equipment {
        if !equipment_included_in_supply_pct(
            name.as_str(),
            inv,
            dcs_tracked,
            export,
            obj,
            resource_meta,
        ) {
            continue;
        }
        if equipment_is_airframe(name.as_str(), resource_meta) != airframes {
            continue;
        }
        if let Some(pct) = inv.percent() {
            sum += pct as u32;
            n += 1;
        }
    }
    if n == 0 {
        None
    } else {
        Some((sum / n) as u8)
    }
}

/// Why a hub destination failed the airframe Supply % gate (carrier debug).
fn equipment_airframe_bucket_skip_reason(
    obj: &Objective,
    dcs_tracked: Option<&FxHashSet<String>>,
    export: Option<&FowlMizExport>,
    resource_meta: Option<&FxHashMap<String, WarehouseResourceMeta>>,
    min_ac: u8,
) -> CompactString {
    let pct = equipment_bucket_supply_pct(obj, dcs_tracked, export, resource_meta, true);
    let mut virtual_ac = 0u32;
    let mut tracked_ac = 0u32;
    let mut counted_ac = 0u32;
    let mut samples = CompactString::new("");
    for (name, inv) in &obj.warehouse.equipment {
        if inv.capacity == 0 || !equipment_is_airframe(name.as_str(), resource_meta) {
            continue;
        }
        virtual_ac += 1;
        let in_tracked = match dcs_tracked {
            Some(tracked) => tracked.contains(name.as_str()),
            None => true,
        };
        if in_tracked {
            tracked_ac += 1;
        }
        let counts = equipment_included_in_supply_pct(
            name.as_str(),
            inv,
            dcs_tracked,
            export,
            obj,
            resource_meta,
        );
        if counts {
            counted_ac += 1;
        }
        if samples.len() >= 160 {
            continue;
        }
        if !samples.is_empty() {
            samples.push_str("; ");
        }
        let tag = if counts {
            ""
        } else if !in_tracked {
            " !tracked"
        } else {
            " !counted"
        };
        samples.push_str(&format_compact!(
            "{name} {}/{}={}%{tag}",
            inv.stored,
            inv.capacity,
            inv.percent().unwrap_or(0),
        ));
    }
    let dcs_names = match dcs_tracked {
        None => "unset".into(),
        Some(t) if t.is_empty() => "empty".into(),
        Some(t) => format_compact!("{} names", t.len()),
    };
    match pct {
        Some(p) if p >= min_ac => format_compact!(
            "pct={p} gate={min_ac} at/above dcs={dcs_names} tracked={tracked_ac}/{virtual_ac} counted={counted_ac} [{samples}]"
        ),
        Some(p) => format_compact!(
            "pct={p} gate={min_ac} below_gate_not_scheduled dcs={dcs_names} tracked={tracked_ac}/{virtual_ac} counted={counted_ac} [{samples}]"
        ),
        None => format_compact!(
            "no_pct gate={min_ac} dcs={dcs_names} tracked={tracked_ac}/{virtual_ac} counted={counted_ac} [{samples}]"
        ),
    }
}

/// SETTINGS-Ai supplement airframes (`production == 0`): align virtual capacity to DCS stock.
/// Legacy exports doubled baseline via `merge_ai_template_stock_export`; skip when already matched.
fn reconcile_objective_stock_aircraft_capacity_to_dcs(
    obj: &mut Objective,
    export: &FowlMizExport,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
) {
    let Some(profile) = objective_coalition_stock_for_objective(export, obj) else {
        return;
    };
    if matches!(obj.kind, ObjectiveKind::Production) {
        return;
    }
    for (name, inv) in obj.warehouse.equipment.iter_mut_cow() {
        let Some(meta) = resource_meta.get(name) else {
            continue;
        };
        if !meta.is_aircraft {
            continue;
        }
        let Some(item) = profile_export_equipment_item(profile, name.as_str(), resource_meta) else {
            continue;
        };
        if item.production != 0 {
            continue;
        }
        if inv.stored == 0 || inv.capacity <= inv.stored {
            continue;
        }
        if inv.capacity == inv.stored.saturating_mul(2) {
            inv.capacity = inv.stored.max(1);
        }
    }
}

fn profile_export_equipment_item<'a>(
    profile: &'a ObjectiveCoalitionStock,
    dcs_name: &str,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
) -> Option<&'a ObjectiveStockItem> {
    profile.equipment.get(dcs_name).or_else(|| {
        profile.equipment.iter().find_map(|(key, item)| {
            (resolve_export_equipment_dcs_name(key, resource_meta).as_str() == dcs_name).then_some(item)
        })
    })
}

fn profile_export_equipment_has(
    profile: &ObjectiveCoalitionStock,
    dcs_name: &str,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
) -> bool {
    profile_export_equipment_item(profile, dcs_name, resource_meta).is_some()
}

fn discover_equipment_allowed_by_export_profile(
    obj: &Objective,
    profile: &ObjectiveCoalitionStock,
    dcs_name: &str,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
) -> bool {
    // When bftools wrote a non-empty profile, never invent SKUs outside it (OAB/OFO/DEP/OLO).
    if profile.equipment.values().any(|i| i.baseline > 0) {
        return profile_export_equipment_has(profile, dcs_name, resource_meta);
    }
    let _ = obj;
    true
}

/// DCS `wsType_Weapon` branch (`l1 == 4`): missile 4, bomb 5, shell 6, NURS 7, torpedo 8 (see DCS modding wsType list). Fowl `campaign_cfg` used 5/6 for some buckets; runtime `getResourceMap` often uses **7** for Hydra-class rockets.
fn ws_type_is_ordnance_allowlist_target(quad: &[i32; 4]) -> bool {
    quad[0] == 4 && (4..=8).contains(&quad[1])
}

/// Effective allowlist per coalition. Empty `blue_weapon_ws` with non-empty red → use red for blue (symmetric campaigns); otherwise blue-only missions keep full blue stock when blue list is empty.
fn side_allowlist<'a>(export: &'a FowlMizExport, side: Side) -> &'a [[i32; 4]] {
    match side {
        Side::Blue => {
            if export.blue_weapon_ws.is_empty() && !export.red_weapon_ws.is_empty() {
                &export.red_weapon_ws
            } else {
                &export.blue_weapon_ws
            }
        }
        Side::Red => &export.red_weapon_ws,
        Side::Neutral => &[],
    }
}

/// Rows the coalition allowlist may restrict: explicit export quads, or ordnance-shaped `wsType` (incl. misclassified resource-map rows). Pods/MISC use other `l2` values — skipped.
fn row_subject_to_weapon_allowlist(export: &FowlMizExport, quad: &[i32; 4]) -> bool {
    if export.blue_weapon_ws.iter().any(|w| w == quad)
        || export.red_weapon_ws.iter().any(|w| w == quad)
    {
        return true;
    }
    ws_type_is_ordnance_allowlist_target(quad)
}

/// Ordnance / export-listed rows: empty side allowlist → no filter for that coalition; else quad must be listed.
fn weapon_allowed_by_fowl_export<'lua>(
    export: &FowlMizExport,
    side: Side,
    typ: &warehouse::WSType<'lua>,
) -> Result<bool> {
    if !export_has_any_weapon_allowlist(export) {
        return Ok(true);
    }
    let quad = typ
        .quad()
        .context("reading wsType quad for Fowl weapon allowlist")?;
    if !row_subject_to_weapon_allowlist(export, &quad) {
        return Ok(true);
    }
    let list = side_allowlist(export, side);
    if list.is_empty() {
        return Ok(true);
    }
    Ok(list.iter().any(|w| *w == quad))
}

fn objective_defaults_for_side<'a>(
    export: &'a FowlMizExport,
    objective_name: &str,
    side: Side,
) -> Option<(&'a [std::string::String], &'a [[i32; 4]])> {
    let defaults = export.objective_defaults.get(objective_name)?;
    match side {
        Side::Blue => Some((&defaults.blue_aircraft, &defaults.blue_weapon_ws)),
        Side::Red => Some((&defaults.red_aircraft, &defaults.red_weapon_ws)),
        Side::Neutral => None,
    }
}

fn equipment_allowed_for_objective(
    export: &FowlMizExport,
    obj: &Objective,
    side: Side,
    _name: &str,
    meta: Option<WarehouseResourceMeta>,
) -> bool {
    // OLO: `objective_stock` is full INV+DEFAULT synthesize; `objective_defaults` weapon
    // lists are thin TTD/policy (e.g. Zestafoni red_weapon_ws=3) and must not prune hubs.
    if matches!(obj.kind, ObjectiveKind::Logistics)
        && objective_coalition_stock_for_side(export, obj.name.as_str(), side).is_some()
    {
        return true;
    }
    let Some((_, allowed_ws)) = objective_defaults_for_objective(export, obj, side) else {
        return true;
    };
    if let Some(meta) = meta {
        // Aircraft allowlist is enforced by DCS linkDynTempl per helipad; skip here.
        if meta.is_aircraft {
            return true;
        }
        if let Some(quad) = meta.quad {
            if row_subject_to_weapon_allowlist(export, &quad) {
                return allowed_ws.iter().any(|w| *w == quad);
            }
        }
    }
    true
}

fn build_resource_meta_map(lua: MizLua) -> Result<FxHashMap<String, WarehouseResourceMeta>> {
    let mut out: FxHashMap<String, WarehouseResourceMeta> = FxHashMap::default();
    let map = warehouse::Warehouse::get_resource_map(lua).context("getting resource map")?;
    map.for_each(|name, typ| {
        let quad = typ.quad().ok();
        let is_aircraft = typ.category().map(|c| c.is_aircraft()).unwrap_or(false);
        out.insert(name, WarehouseResourceMeta { quad, is_aircraft });
        Ok(())
    })
    .context("building resource meta map")?;
    Ok(out)
}

fn allowed_weapon_quads(export: &FowlMizExport, side: Side) -> FxHashSet<[i32; 4]> {
    side_allowlist(export, side).iter().copied().collect()
}

/// Prune via warehouse snapshot + cached resource map (not full DCS catalog scan).
///
/// Returns `true` when at least one row was actually cleared (DCS state mutated) — the caller
/// must then refresh any cached snapshot before further reads.
fn prune_disallowed_dcs_weapon_stock<'lua>(
    lua: MizLua<'lua>,
    warehouse: &warehouse::Warehouse<'lua>,
    export: &FowlMizExport,
    side: Side,
    resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
    snapshot: &WarehouseSnapshot,
) -> Result<bool> {
    if !export_has_any_weapon_allowlist(export) {
        return Ok(false);
    }
    if side_allowlist(export, side).is_empty() {
        return Ok(false);
    }
    let allowed = allowed_weapon_quads(export, side);
    let mut mutated = false;
    for (name, qty) in &snapshot.weapons {
        if *qty == 0 {
            continue;
        }
        let Some(meta) = resource_meta.get(name.as_str()) else {
            continue;
        };
        let Some(quad) = meta.quad else {
            continue;
        };
        let quad_n = remap_legacy_kmgu_ws(quad);
        if !row_subject_to_weapon_allowlist(export, &quad)
            && !row_subject_to_weapon_allowlist(export, &quad_n)
        {
            continue;
        }
        if allowed.contains(&quad) || allowed.contains(&quad_n) {
            continue;
        }
        clear_dcs_warehouse_equipment_quad(lua, warehouse, quad, name.as_str())
            .context("pruning disallowed weapon stock from DCS")?;
        mutated = true;
    }
    Ok(mutated)
}

pub(super) fn hub_to_objective_distance_km(hub: &Objective, dest: &Objective) -> f64 {
    na::distance(&hub.zone.pos().into(), &dest.zone.pos().into()) / 1000.
}

pub(super) fn virtual_resupply_threatened_without_deliveries(cfg: &bfprotocols::cfg::Cfg) -> bool {
    cfg.virtual_resupply && cfg.virtual_resupply_threatened_without_deliveries
}

pub(super) fn virtual_resupply_threatened_blocks(
    cfg: &bfprotocols::cfg::Cfg,
    obj: &Objective,
) -> bool {
    virtual_resupply_threatened_without_deliveries(cfg) && obj.threatened
}

/// Snapshot before DCS sync-from (threatened: block DCS/ME stock refill).
fn snapshot_liquid_stored(obj: &Objective) -> SmallVec<[(LiquidType, u32); 4]> {
    obj.warehouse
        .liquids
        .into_iter()
        .map(|(typ, inv)| (*typ, inv.stored))
        .collect()
}

fn snapshot_equipment_stored(obj: &Objective) -> FxHashMap<String, u32> {
    obj.warehouse
        .equipment
        .into_iter()
        .map(|(name, inv)| (name.clone(), inv.stored))
        .collect()
}

fn snap_liq_stored(snap: &[(LiquidType, u32)], typ: LiquidType) -> u32 {
    snap.iter()
        .find(|(t, _)| *t == typ)
        .map(|(_, stored)| *stored)
        .unwrap_or(0)
}

/// After SyncFrom: keep OLO/virtual deliveries; keep DCS-only absorb (player unload).
fn merge_stored_after_sync_from(
    v: u32,
    dcs: u32,
    credit: u32,
    debit: u32,
) -> u32 {
    let expected_dcs = v.saturating_sub(credit).saturating_add(debit);
    let absorb = dcs.saturating_sub(expected_dcs);
    v.saturating_add(absorb)
}

fn clamp_liquid_stored_no_increase(obj: &mut Objective, previous: &[(LiquidType, u32)]) {
    for &(typ, prev_stored) in previous {
        if let Some(inv) = obj.warehouse.liquids.get_mut_cow(&typ) {
            if inv.stored > prev_stored {
                inv.stored = prev_stored;
            }
        }
    }
}

fn clamp_equipment_stored_no_increase(obj: &mut Objective, previous: &FxHashMap<String, u32>) {
    for (name, inv) in obj.warehouse.equipment.iter_mut_cow() {
        let prev = previous.get(name.as_str()).copied().unwrap_or(0);
        if inv.stored > prev {
            inv.stored = prev;
        }
    }
}

fn clamp_threatened_sync_from_refill(
    obj: &mut Objective,
    prev_equipment: &FxHashMap<String, u32>,
    prev_liquids: &[(LiquidType, u32)],
) {
    clamp_equipment_stored_no_increase(obj, prev_equipment);
    clamp_liquid_stored_no_increase(obj, prev_liquids);
}

pub(super) fn virtual_resupply_link_active(
    cfg: &bfprotocols::cfg::Cfg,
    hub: &Objective,
    dest: &Objective,
) -> bool {
    !virtual_resupply_threatened_blocks(cfg, hub)
        && !virtual_resupply_threatened_blocks(cfg, dest)
}

pub(super) fn virtual_resupply_dest_receives(
    cfg: &bfprotocols::cfg::Cfg,
    hub: &Objective,
    dest: &Objective,
    mobile_underway: &FxHashSet<ObjectiveId>,
) -> bool {
    virtual_resupply_link_active(cfg, hub, dest) && !mobile_underway.contains(&dest.id)
}

pub(super) fn opr_feed_hub(persisted: &Persisted, opr: &Objective) -> Option<ObjectiveId> {
    if !matches!(opr.kind, ObjectiveKind::Production) {
        return None;
    }
    opr.feed_hub
        .or_else(|| nearest_logistics_hub(persisted, opr.owner, opr.zone.pos()))
}

/// F10 OLO Production: factory damage (OPR `production` %) and threatened feed cuts vs full assigned capacity.
fn hub_production_display_from_opr_feeds(
    persisted: &Persisted,
    cfg: &bfprotocols::cfg::Cfg,
    hub_id: ObjectiveId,
) -> u8 {
    let (active, potential) = hub_opr_feed_weighted_sums(persisted, cfg, hub_id);
    weighted_production_pct(active, potential)
}

fn hub_opr_feed_weighted_sums(
    persisted: &Persisted,
    cfg: &bfprotocols::cfg::Cfg,
    hub_id: ObjectiveId,
) -> (u32, u32) {
    let Some(hub) = persisted.objectives.get(&hub_id) else {
        return (0, 0);
    };
    let mut active_weighted: u32 = 0;
    let mut potential_weighted: u32 = 0;
    for (_, opr) in persisted.objectives.into_iter() {
        if !matches!(opr.kind, ObjectiveKind::Production) {
            continue;
        }
        if opr_feed_hub(persisted, opr) != Some(hub_id) {
            continue;
        }
        let capacity = opr.production_capacity.max(1);
        potential_weighted = potential_weighted.saturating_add(
            100u32.saturating_mul(u32::from(capacity)),
        );
        if production_feed_line_active(cfg, opr, hub) {
            active_weighted = active_weighted.saturating_add(
                u32::from(opr.production).saturating_mul(u32::from(capacity)),
            );
        }
    }
    (active_weighted, potential_weighted)
}

fn weighted_production_pct(active_weighted: u32, potential_weighted: u32) -> u8 {
    if potential_weighted == 0 {
        return 0;
    }
    let numer = u64::from(active_weighted).saturating_mul(100);
    let denom = u64::from(potential_weighted);
    ((numer + denom - 1) / denom).min(100) as u8
}

fn log_opr_threat_hub_production(
    db: &Db,
    opr_id: ObjectiveId,
    opr: &Objective,
) {
    if !virtual_resupply_threatened_without_deliveries(&db.ephemeral.cfg) {
        return;
    }
    if !matches!(opr.kind, ObjectiveKind::Production) {
        return;
    }
    let cfg = &db.ephemeral.cfg;
    let persisted = &db.persisted;
    let Some(hid) = opr_feed_hub(persisted, opr) else {
        info!(
            "OPR threat feed: opr {} id={:?} threatened={} has no OLO feed hub",
            db.objective_f10_map_label(opr),
            opr_id,
            opr.threatened,
        );
        return;
    };
    let Some(hub) = persisted.objectives.get(&hid) else {
        return;
    };
    let eff = effective_hub_production(cfg, persisted, hub);
    let (active, potential) = hub_opr_feed_weighted_sums(persisted, cfg, hid);
    let mut feeders = CompactString::default();
    for (_, o) in persisted.objectives.into_iter() {
        if !matches!(o.kind, ObjectiveKind::Production) {
            continue;
        }
        if opr_feed_hub(persisted, o) != Some(hid) {
            continue;
        }
        if !feeders.is_empty() {
            feeders.push_str("; ");
        }
        feeders.push_str(&format_compact!(
            "{} th={} prod={}% active={}",
            db.objective_f10_map_label(o),
            o.threatened,
            o.production,
            production_feed_line_active(cfg, o, hub),
        ));
    }
    info!(
        "OPR threat feed: opr {} threatened={} -> hub {} stored={}% display={}% active_w={} potential_w={} feeders=[{}]",
        db.objective_f10_map_label(opr),
        opr.threatened,
        db.objective_f10_map_label(hub),
        hub.production,
        eff,
        active,
        potential,
        feeders,
    );
}

pub(crate) fn effective_hub_production(
    cfg: &bfprotocols::cfg::Cfg,
    persisted: &Persisted,
    hub: &Objective,
) -> u8 {
    if virtual_resupply_threatened_blocks(cfg, hub) {
        return 0;
    }
    if virtual_resupply_threatened_without_deliveries(cfg) {
        hub_production_display_from_opr_feeds(persisted, cfg, hub.id)
    } else {
        hub.production
    }
}

pub(super) fn production_feed_line_active(
    cfg: &bfprotocols::cfg::Cfg,
    opr: &Objective,
    hub: &Objective,
) -> bool {
    opr.production > 0
        && !virtual_resupply_threatened_blocks(cfg, opr)
        && !virtual_resupply_threatened_blocks(cfg, hub)
}

/// OPR feed line mark target; None when the line is hidden (threat, zero production, no hub).
pub(super) fn visible_production_feed_hub(
    cfg: &bfprotocols::cfg::Cfg,
    persisted: &Persisted,
    obj: &Objective,
) -> Option<ObjectiveId> {
    let hid = opr_feed_hub(persisted, obj)?;
    let hub = persisted.objectives.get(&hid)?;
    if production_feed_line_active(cfg, obj, hub) {
        Some(hid)
    } else {
        None
    }
}

/// Occupied-hub supply line anchor; None when the line is not drawn.
pub(super) fn visible_occupied_supply_anchor(
    cfg: &bfprotocols::cfg::Cfg,
    persisted: &Persisted,
    obj: &Objective,
) -> Option<ObjectiveId> {
    if !obj.is_occupied_logistics_hub() || virtual_resupply_threatened_blocks(cfg, obj) {
        return None;
    }
    let aid = nearest_normal_logistics_hub(persisted, obj.owner, obj.zone.pos())?;
    let anchor = persisted.objectives.get(&aid)?;
    if virtual_resupply_threatened_blocks(cfg, anchor) {
        None
    } else {
        Some(aid)
    }
}

pub(crate) fn refresh_virtual_resupply_threat_markups(
    persisted: &Persisted,
    ephemeral: &mut super::ephemeral::Ephemeral,
    changed: &[ObjectiveId],
) {
    if !virtual_resupply_threatened_without_deliveries(&ephemeral.cfg) {
        return;
    }
    for oid in changed {
        let Some(obj) = persisted.objectives.get(oid) else {
            continue;
        };
        ephemeral.update_objective_markup(persisted, obj, &[]);
        if let Some(sid) = obj.warehouse.supplier {
            if let Some(hub) = persisted.objectives.get(&sid) {
                ephemeral.update_objective_markup(persisted, hub, &[*oid]);
            }
        }
        if matches!(obj.kind, ObjectiveKind::Logistics) {
            for (pid, opr) in &persisted.objectives {
                if opr_feed_hub(persisted, opr) == Some(*oid) {
                    if let Some(opr_obj) = persisted.objectives.get(pid) {
                        ephemeral.update_objective_markup(persisted, opr_obj, &[*oid]);
                    }
                }
            }
        }
        if matches!(obj.kind, ObjectiveKind::Production) {
            if let Some(hid) = opr_feed_hub(persisted, obj) {
                if let Some(hub) = persisted.objectives.get(&hid) {
                    ephemeral.update_objective_markup(persisted, hub, &[*oid]);
                }
            }
        }
    }
}

impl Db {
    /// Recompute every OLO `production` for F10/Discord/dashboard display
    /// (factory damage + threatened feed cuts vs full assigned OPR capacity).
    pub(crate) fn recompute_all_logistics_hub_production_from_opr_feeds(&mut self) -> Result<()> {
        if !virtual_resupply_threatened_without_deliveries(&self.ephemeral.cfg) {
            return Ok(());
        }
        let cfg = &self.ephemeral.cfg;
        for hid in self.persisted.logistics_hubs.clone().into_iter() {
            let new_prod = {
                let hub_ref = objective!(self, hid)?;
                if virtual_resupply_threatened_blocks(cfg, hub_ref) {
                    0
                } else {
                    hub_production_display_from_opr_feeds(&self.persisted, cfg, *hid)
                }
            };
            objective_mut!(self, hid)?.production = new_prod;
        }
        self.publish_logistics_hub_production_stats();
        Ok(())
    }

    /// Push OLO Production % to bfdb (same value as Discord / F10 `effective_hub_production`).
    pub(super) fn publish_logistics_hub_production_stats(&mut self) {
        let hubs: Vec<ObjectiveId> = self.persisted.logistics_hubs.into_iter().copied().collect();
        for hid in hubs {
            let (production, health, logi, threatened, last_change) = {
                let Some(obj) = self.persisted.objectives.get(&hid) else {
                    continue;
                };
                (
                    effective_hub_production(&self.ephemeral.cfg, &self.persisted, obj),
                    obj.health,
                    obj.logi,
                    obj.threatened,
                    obj.last_change_ts,
                )
            };
            self.ephemeral.stat(Stat::ObjectiveHealth {
                id: hid,
                last_change,
                health,
                logi,
                production: Some(production),
                threatened: Some(threatened),
            });
        }
    }

    /// Recompute OLO `production` from non-threatened OPR feeds and refresh F10 stats.
    pub(crate) fn sync_hub_production_for_opr_threat_feeds(
        &mut self,
        changed: &[ObjectiveId],
    ) -> Result<()> {
        if !virtual_resupply_threatened_without_deliveries(&self.ephemeral.cfg) {
            return Ok(());
        }
        let mut feed_updates: SmallVec<[(ObjectiveId, ObjectiveId); 8]> = smallvec![];
        for oid in changed {
            let Some(obj) = self.persisted.objectives.get(oid) else {
                continue;
            };
            if matches!(obj.kind, ObjectiveKind::Production) {
                if let Some(hid) = opr_feed_hub(&self.persisted, obj) {
                    if obj.feed_hub != Some(hid) {
                        feed_updates.push((*oid, hid));
                    }
                }
            }
        }
        for (oid, hid) in feed_updates {
            objective_mut!(self, oid)?.feed_hub = Some(hid);
        }
        self.recompute_all_logistics_hub_production_from_opr_feeds()?;
        for oid in changed {
            let Some(obj) = self.persisted.objectives.get(oid) else {
                continue;
            };
            if matches!(obj.kind, ObjectiveKind::Production) {
                log_opr_threat_hub_production(self, *oid, obj);
            }
            self.ephemeral
                .update_objective_markup(&self.persisted, obj, &[]);
            if matches!(obj.kind, ObjectiveKind::Production) {
                if let Some(hid) = opr_feed_hub(&self.persisted, obj) {
                    if let Some(hub) = self.persisted.objectives.get(&hid) {
                        self.ephemeral
                            .update_objective_markup(&self.persisted, hub, &[*oid]);
                    }
                }
            }
        }
        self.sync_logistics_hub_production_displays();
        Ok(())
    }

    pub(super) fn sync_logistics_hub_production_displays(&mut self) {
        self.ephemeral
            .sync_logistics_hub_production_displays(&self.persisted);
    }
}

pub(super) fn clear_virtual_resupply_efficiency_cache(
    cache: &mut FxHashMap<(ObjectiveId, ObjectiveId), u8>,
) {
    cache.clear();
}

pub(super) fn invalidate_virtual_resupply_efficiency_for(
    cache: &mut FxHashMap<(ObjectiveId, ObjectiveId), u8>,
    oid: ObjectiveId,
) {
    cache.retain(|(hub, dest), _| *hub != oid && *dest != oid);
}

pub(super) fn virtual_resupply_delivery_efficiency_cached(
    cache: &mut FxHashMap<(ObjectiveId, ObjectiveId), u8>,
    cfg: &bfprotocols::cfg::Cfg,
    hub: &Objective,
    dest: &Objective,
) -> u8 {
    if !cfg.virtual_resupply {
        return 100;
    }
    let key = (hub.id, dest.id);
    if let Some(&eff) = cache.get(&key) {
        return eff;
    }
    let eff = cfg
        .virtual_resupply_decay
        .efficiency_at_distance_km(hub_to_objective_distance_km(hub, dest));
    cache.insert(key, eff);
    eff
}

fn scale_by_delivery_efficiency(base: u32, efficiency_pct: u8) -> u32 {
    if efficiency_pct == 0 || base == 0 {
        return 0;
    }
    let scaled = base.saturating_mul(efficiency_pct as u32) / 100;
    if scaled == 0 { 1 } else { scaled }
}

fn nearest_logistics_hub_filtered(
    persisted: &Persisted,
    owner: Side,
    pos: Vector2,
    hub_ok: impl Fn(&Objective) -> bool,
) -> Option<ObjectiveId> {
    persisted
        .logistics_hubs
        .into_iter()
        .filter_map(|hid| {
            let hub = persisted.objectives.get(hid)?;
            if hub.owner != owner || !hub_ok(hub) {
                return None;
            }
            let dist = na::distance_squared(&pos.into(), &hub.zone.pos().into());
            Some((*hid, dist))
        })
        .min_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(hid, _)| hid)
}

pub(super) fn nearest_logistics_hub(
    persisted: &Persisted,
    owner: Side,
    pos: Vector2,
) -> Option<ObjectiveId> {
    nearest_logistics_hub_filtered(persisted, owner, pos, |hub| hub.is_normal_logistics_hub())
}

pub(super) fn nearest_normal_logistics_hub(
    persisted: &Persisted,
    owner: Side,
    pos: Vector2,
) -> Option<ObjectiveId> {
    nearest_logistics_hub_filtered(persisted, owner, pos, |hub| hub.is_normal_logistics_hub())
}

impl Db {
    pub(super) fn warehouse_sync_objective_ids(&self) -> Vec<ObjectiveId> {
        self.persisted
            .objectives
            .into_iter()
            .filter(|(_, obj)| !matches!(obj.kind, ObjectiveKind::Production))
            .map(|(id, _)| *id)
            .collect()
    }

    fn scale_production_amount(base: u32, production: u8) -> u32 {
        if production == 0 || base == 0 {
            return 0;
        }
        let scaled = base.saturating_mul(production as u32) / 100;
        if scaled == 0 { 1 } else { scaled }
    }

    pub(super) fn refresh_hub_production_from_opr(&mut self) -> Result<()> {
        let cfg = &self.ephemeral.cfg;
        let threat_feed_cut = virtual_resupply_threatened_without_deliveries(cfg);
        let mut sums: FxHashMap<ObjectiveId, (u32, u32)> = FxHashMap::default();
        let opr_ids: Vec<ObjectiveId> = self
            .persisted
            .objectives
            .into_iter()
            .filter(|(_, obj)| matches!(obj.kind, ObjectiveKind::Production))
            .map(|(id, _)| *id)
            .collect();
        for oid in opr_ids {
            let (owner, pos, production, capacity) = {
                let obj = objective!(self, oid)?;
                (
                    obj.owner,
                    obj.zone.pos(),
                    obj.production,
                    obj.production_capacity.max(1),
                )
            };
            let hub = nearest_logistics_hub(&self.persisted, owner, pos);
            let obj = objective_mut!(self, oid)?;
            obj.feed_hub = hub;
            if let Some(hid) = hub {
                if threat_feed_cut && virtual_resupply_threatened_blocks(cfg, obj) {
                    continue;
                }
                let e = sums.entry(hid).or_insert((0, 0));
                e.0 = e.0.saturating_add(u32::from(production) * u32::from(capacity));
                e.1 = e.1.saturating_add(u32::from(capacity));
            }
        }
        for hid in &self.persisted.logistics_hubs {
            let hid = *hid;
            let new_prod = if threat_feed_cut {
                let hub_ref = objective!(self, hid)?;
                if virtual_resupply_threatened_blocks(cfg, hub_ref) {
                    0
                } else {
                    // Same formula as F10/Discord display (include destroyed OPR capacity).
                    hub_production_display_from_opr_feeds(&self.persisted, cfg, hid)
                }
            } else if let Some((weighted, cap_sum)) = sums.get(&hid).copied() {
                let denom = cap_sum.max(1) as u64;
                let numer = weighted as u64;
                ((numer + denom - 1) / denom).min(100) as u8
            } else {
                0
            };
            objective_mut!(self, hid)?.production = new_prod;
        }
        self.publish_logistics_hub_production_stats();
        Ok(())
    }

    fn warehouse_resource_meta_cache(
        &mut self,
        lua: MizLua,
    ) -> Result<Arc<FxHashMap<String, WarehouseResourceMeta>>> {
        if self.ephemeral.warehouse_resource_meta.is_none() {
            let map = build_resource_meta_map(lua).context("warehouse resource meta cache")?;
            self.ephemeral.warehouse_resource_meta = Some(Arc::new(map));
        }
        Ok(Arc::clone(
            self.ephemeral
                .warehouse_resource_meta
                .as_ref()
                .expect("warehouse_resource_meta just set"),
        ))
    }

    /// Deslot at a friendly airbase: credit remaining unit ordnance (any SKU, profile-independent).
    /// Absolute `set_item(dcs + n)` plus deferred clamp-down, so a late DCS return cannot double-count.
    pub(super) fn credit_deslot_weapons(
        &mut self,
        lua: MizLua,
        oid: ObjectiveId,
        unit: &Unit,
    ) -> Result<()> {
        let resource_meta = self
            .warehouse_resource_meta_cache(lua)
            .context("resource meta for deslot weapons")?;
        let export = Arc::clone(&self.ephemeral.fowl_miz_export);
        let side = objective!(self, oid)?.owner;
        let id = maybe!(self.ephemeral.airbase_by_oid, oid, "airbase")?;
        let wh = Airbase::get_instance(lua, &id)
            .context("get airbase for deslot weapons")?
            .get_warehouse()
            .context("get warehouse for deslot weapons")?;
        let mut carried: FxHashMap<String, u32> = FxHashMap::default();
        let mut skipped: SmallVec<[String; 4]> = smallvec![];
        for ammo in unit.get_ammo().context("get ammo")? {
            let ammo = ammo?;
            let n = ammo.count().context("ammo count")?;
            if n == 0 {
                continue;
            }
            let typ = ammo.type_name().context("ammo typ")?;
            match resource_meta.get(typ.as_str()) {
                Some(meta) if weapon_credit_allowed(export.as_ref(), side, meta) => {
                    *carried.entry(typ).or_default() += n;
                }
                _ => skipped.push(typ),
            }
        }
        if !skipped.is_empty() {
            debug!("deslot weapons not credited at {oid:?}: {skipped:?}");
        }
        if carried.is_empty() {
            return Ok(());
        }
        let mut expected: Vec<(String, u32)> = Vec::with_capacity(carried.len());
        for (name, n) in carried {
            let before = wh
                .get_item_count(name.clone())
                .context("deslot weapon get_item_count")?;
            let target = before.saturating_add(n);
            wh.set_item(name.clone(), target)
                .context("deslot weapon set_item")?;
            let obj = objective_mut!(self, oid)?;
            let inv = obj.warehouse.equipment.get_or_default_cow(name.clone());
            inv.stored = target;
            if inv.capacity < target {
                inv.capacity = target.max(1);
            }
            info!("deslot weapon credit {name} at {oid:?}: dcs {before} +{n} -> {target}");
            expected.push((name, target));
        }
        for (_, pend_oid, items) in self.ephemeral.pending_deslot_weapon_fix.iter_mut() {
            if *pend_oid != oid {
                continue;
            }
            for (name, target) in items.iter_mut() {
                if let Some((_, new_t)) = expected.iter().find(|(n, _)| n == name) {
                    *target = (*target).max(*new_t);
                }
            }
        }
        let now = Utc::now();
        for secs in [2, 10] {
            self.ephemeral.pending_deslot_weapon_fix.push((
                now + Duration::seconds(secs),
                oid,
                expected.clone(),
            ));
        }
        self.ephemeral.dirty();
        Ok(())
    }

    /// AI logistics repair / shutdown: credit airframe to landing hub (same absolute set as player deslot).
    pub(super) fn credit_ai_airframe_at_hub(
        &mut self,
        lua: MizLua,
        land_oid: ObjectiveId,
        typ_name: String,
    ) -> Result<()> {
        let id = maybe!(self.ephemeral.airbase_by_oid, land_oid, "airbase")?;
        let wh = Airbase::get_instance(lua, &id)
            .context("get airbase for ai airframe credit")?
            .get_warehouse()
            .context("get warehouse for ai airframe credit")?;
        let land_dcs = wh
            .get_item_count(typ_name.clone())
            .context("ai airframe get_item_count")?;
        let land_prev = self
            .persisted
            .objectives
            .get(&land_oid)
            .and_then(|o| o.warehouse.equipment.get(&typ_name))
            .map(|i| i.stored)
            .unwrap_or(0);
        let target = land_prev.saturating_add(1);
        wh.set_item(typ_name.clone(), target)
            .context("ai airframe set_item")?;
        {
            let obj = objective_mut!(self, land_oid)?;
            let inv = obj.warehouse.equipment.get_or_default_cow(typ_name.clone());
            inv.stored = target;
            if inv.capacity < target {
                inv.capacity = target.max(1);
            }
        }
        info!(
            "ai airframe credit: set {typ_name} at {land_oid:?} to {target} (dcs_before={land_dcs} prev={land_prev})"
        );
        let due = Utc::now() + Duration::seconds(2);
        self.ephemeral
            .pending_deslot_airframe_fix
            .push((due, land_oid, typ_name, target));
        self.ephemeral.dirty();
        Ok(())
    }

    /// AI logistics repair / shutdown: credit remaining internal fuel (kg) to landing hub.
    pub(super) fn credit_ai_fuel_at_hub(
        &mut self,
        lua: MizLua,
        land_oid: ObjectiveId,
        liq: LiquidType,
        kg: u32,
    ) -> Result<()> {
        if kg == 0 {
            return Ok(());
        }
        let id = maybe!(self.ephemeral.airbase_by_oid, land_oid, "airbase")?;
        let wh = Airbase::get_instance(lua, &id)
            .context("get airbase for ai fuel credit")?
            .get_warehouse()
            .context("get warehouse for ai fuel credit")?;
        let before = wh.get_liquid_amount(liq).unwrap_or(0);
        let target = before.saturating_add(kg);
        wh.set_liquid_amount(liq, target)
            .context("ai fuel set_liquid_amount")?;
        let tons_mode = {
            let export = &*self.ephemeral.fowl_miz_export;
            self.persisted
                .objectives
                .get(&land_oid)
                .map(|obj| objective_liquids_stored_as_tons(export, obj))
                .unwrap_or(false)
        };
        {
            let obj = objective_mut!(self, land_oid)?;
            let inv = obj.warehouse.liquids.get_or_default_cow(liq);
            inv.stored = if tons_mode {
                dcs_liquid_kg_to_fowl_tons(target)
            } else {
                target
            };
            if inv.capacity < inv.stored {
                inv.capacity = inv.stored.max(1);
            }
        }
        info!("ai fuel credit {liq:?} +{kg} kg at {land_oid:?} ({before} -> {target})");
        self.ephemeral.dirty();
        Ok(())
    }

    /// Deferred pass: DCS returned stores on top of the Fowl credit -> clamp back down.
    pub(super) fn apply_deslot_weapon_clamp(
        &mut self,
        lua: MizLua,
        oid: ObjectiveId,
        expected: &[(String, u32)],
    ) -> Result<()> {
        let id = maybe!(self.ephemeral.airbase_by_oid, oid, "airbase")?;
        let wh = Airbase::get_instance(lua, &id)
            .context("get airbase")?
            .get_warehouse()
            .context("get warehouse")?;
        for (name, target) in expected {
            let dcs = wh
                .get_item_count(name.clone())
                .context("deslot weapon clamp get_item_count")?;
            if dcs > *target {
                wh.set_item(name.clone(), *target)
                    .context("deslot weapon clamp set_item")?;
                info!("deslot weapon clamp {name} at {oid:?} {dcs}->{target}");
            }
        }
        Ok(())
    }

    /// DCS absorb of a dynamic cargo crate: make sure rows exist for its weapon SKUs so SyncFrom
    /// reads the real DCS count even when the SKU is outside the objective export profile.
    pub(super) fn seed_ferried_weapon_rows(
        &mut self,
        lua: MizLua,
        oid: ObjectiveId,
        equipment: &MapS<String, u32>,
    ) -> Result<()> {
        if equipment.len() == 0 {
            return Ok(());
        }
        let resource_meta = self
            .warehouse_resource_meta_cache(lua)
            .context("resource meta for ferried weapons")?;
        let export = Arc::clone(&self.ephemeral.fowl_miz_export);
        let obj = objective_mut!(self, oid)?;
        let side = obj.owner;
        for (name, qty) in equipment {
            if *qty == 0 || obj.warehouse.equipment.get(name).is_some() {
                continue;
            }
            let Some(meta) = resource_meta.get(name.as_str()) else {
                continue;
            };
            if !weapon_credit_allowed(export.as_ref(), side, meta) {
                continue;
            }
            let inv = obj.warehouse.equipment.get_or_default_cow(name.clone());
            inv.capacity = (*qty).max(1);
            info!("ferried weapon row seeded {name} at {oid:?} (capacity {qty})");
        }
        Ok(())
    }

    /// After DCS absorb / To stock SyncFrom: pull coalition-allowed weapons that sit in DCS but are
    /// outside the objective export profile into virtual (so they persist across restart).
    /// In-profile rows are already handled by SyncFrom; empty crate `equipment` snapshots skip seed.
    pub(super) fn ingest_ferried_weapons_from_dcs(
        &mut self,
        lua: MizLua,
        oid: ObjectiveId,
    ) -> Result<()> {
        let resource_meta = self
            .warehouse_resource_meta_cache(lua)
            .context("resource meta for ferried DCS ingest")?;
        let export = Arc::clone(&self.ephemeral.fowl_miz_export);
        let airbase_oid = maybe!(self.ephemeral.airbase_by_oid, oid, "airbase")?;
        let warehouse = Airbase::get_instance(lua, &airbase_oid)
            .context("get airbase for ferried ingest")?
            .get_warehouse()
            .context("get warehouse for ferried ingest")?;
        let snapshot =
            read_warehouse_snapshot(&warehouse).context("warehouse snapshot for ferried ingest")?;
        let obj = objective_mut!(self, oid)?;
        let side = obj.owner;
        let profile = objective_coalition_stock_for_objective(export.as_ref(), obj)
            .filter(|p| p.equipment.values().any(|i| i.baseline > 0));
        let mut ingested = 0u32;
        for (name, stored) in &snapshot.weapons {
            if *stored == 0 {
                continue;
            }
            let Some(meta) = resource_meta.get(name.as_str()) else {
                continue;
            };
            if !weapon_credit_allowed(export.as_ref(), side, meta) {
                continue;
            }
            let in_profile = profile.is_some_and(|p| {
                profile_export_equipment_item(p, name.as_str(), resource_meta.as_ref())
                    .is_some_and(|i| i.baseline > 0)
            });
            if in_profile {
                continue;
            }
            let prev = obj
                .warehouse
                .equipment
                .get(name)
                .map(|i| i.stored)
                .unwrap_or(0);
            let inv = obj.warehouse.equipment.get_or_default_cow(name.clone());
            inv.stored = *stored;
            if inv.capacity < *stored {
                inv.capacity = (*stored).max(1);
            }
            if prev != *stored {
                if ingested < 12 {
                    info!(
                        "ferried weapon ingested from DCS {name} at {oid:?}: virtual {prev}->{stored}"
                    );
                }
                ingested += 1;
            }
        }
        if ingested > 0 {
            self.ephemeral.dirty();
        }
        Ok(())
    }

    /// Drops DCS `initialAmount=1` opposite-DT registration filler A/C rows outside owner export.
    /// Shared by fresh (preserve_fill) and loaded (apply_persisted) load paths; capture flow
    /// rebuilds rows from the new-owner export separately.
    fn prune_dt_registration_aircraft_for_oid(
        &mut self,
        lua: MizLua,
        oid: ObjectiveId,
        context_tag: &'static str,
    ) -> Result<()> {
        let export = Arc::clone(&self.ephemeral.fowl_miz_export);
        let resource_meta = self
            .warehouse_resource_meta_cache(lua)
            .context("resource meta for DT registration prune")?;
        let airbase_oid = self
            .ephemeral
            .airbase_by_oid
            .get(&oid)
            .ok_or_else(|| anyhow!("no airbase for DT registration prune {oid:?}"))?
            .clone();
        let warehouse = Airbase::get_instance(lua, &airbase_oid)?
            .get_warehouse()
            .context("warehouse for DT registration prune")?;
        let obj = objective_mut!(self, oid)?;
        let n = prune_registration_aircraft_outside_export_profile(
            obj,
            &warehouse,
            export.as_ref(),
            resource_meta.as_ref(),
        )?;
        if n > 0 {
            info!(
                "{context_tag}: pruned {n} registration-only A/C row(s) outside export for {:?}",
                obj.name
            );
        }
        Ok(())
    }

    fn init_resource_map(&mut self, lua: MizLua) -> Result<()> {
        let whcfg = match self.ephemeral.cfg.warehouse.as_ref() {
            None => return Ok(()),
            Some(w) => w,
        };
        if self.ephemeral.production_by_side.is_empty() {
            let map =
                warehouse::Warehouse::get_resource_map(lua).context("getting resource map")?;
            map.for_each(|name, typ| {
                let category = typ.category().context("getting category")?;
                let export = self.ephemeral.fowl_miz_export.as_ref();
                for side in Side::ALL {
                    let template = match whcfg.supply_source.get(&side) {
                        Some(tmpl) => tmpl,
                        None => continue, // side didn't produce anything, bummer
                    };
                    let w = get_supplier(lua, template.clone())
                        .with_context(|| format_compact!("getting supplier {template}"))?;
                    if !weapon_allowed_by_fowl_export(export, side, &typ)? {
                        continue;
                    }
                    let production =
                        Arc::make_mut(self.ephemeral.production_by_side.entry(side).or_default());
                    let qty = w
                        .get_item_count(name.clone())
                        .with_context(|| format_compact!("getting {name} from the warehouse"))?;
                    if qty > 0 {
                        production
                            .equipment
                            .insert(name.clone(), Equipment { production: qty });
                        if category.is_aircraft() {
                            let vehicle = Vehicle::from(name.clone());
                            self.ephemeral
                                .cfg
                                .check_vehicle_has_threat_distance(&vehicle)?;
                            self.ephemeral
                                .cfg
                                .check_vehicle_has_life_type(&vehicle)?;
                        }
                    }
                    for name in LiquidType::ALL {
                        let qty = w.get_liquid_amount(name).context("getting liquid amount")?;
                        if qty > 0 {
                            production.liquids.insert(name, qty);
                        }
                    }
                }
                Ok(())
            })
            .context("iterating resource map")?
        }
        Ok(())
    }

    pub(super) fn init_farp_warehouse(&mut self, lua: MizLua, oid: &ObjectiveId) -> Result<()> {
        if self.ephemeral.cfg.warehouse.is_none() {
            return Ok(());
        }
        let initial_stock_pct = self
            .ephemeral
            .cfg
            .warehouse
            .as_ref()
            .map(|w| w.dynamic_farps_initial_stock_percentage)
            .unwrap_or(100)
            .min(100);
        let export = Arc::clone(&self.ephemeral.fowl_miz_export);
        let obj_read = objective!(self, oid)?;
        if !objective_is_ground_dep_farp(obj_read) {
            bail!(
                "init_farp_warehouse: {:?} is not a ground DEP FARP (naval pads use DCS ME stock)",
                obj_read.name
            );
        }
        let profile = dep_farp_export_profile(export.as_ref(), obj_read).cloned();
        let resource_meta = self
            .warehouse_resource_meta_cache(lua)
            .context("resource map for DEP FARP export stock")?;
        let obj = objective_mut!(self, oid)?;
        if let Some(profile) = profile {
            obj.warehouse = Warehouse::default();
            for (name, item) in &profile.equipment {
                if item.baseline == 0 {
                    continue;
                }
                let dcs_name =
                    resolve_export_equipment_dcs_name(name.as_str(), resource_meta.as_ref());
                // DEP FARP objective_stock is authoritative.
                obj.warehouse.equipment.insert_cow(
                    dcs_name,
                    Inventory {
                        stored: scale_capacity_by_percent_floor(item.baseline, initial_stock_pct),
                        capacity: item.baseline,
                    },
                );
            }
            for (key, liq) in &profile.liquids {
                if liq.baseline == 0 {
                    continue;
                }
                let typ = liquid_type_from_export_key(key)
                    .with_context(|| format_compact!("FARP objective {:?}", obj.name))?;
                obj.warehouse.liquids.insert_cow(
                    typ,
                    Inventory {
                        stored: scale_capacity_by_percent_floor(liq.baseline, initial_stock_pct),
                        capacity: liq.baseline,
                    },
                );
            }
            seed_dep_farp_allowlist_stubs(obj, export.as_ref(), resource_meta.as_ref());
            log::info!(
                "ground DEP FARP {:?} ({:?}): warehouse from export pad profile ({}% initial stock)",
                oid,
                obj.name,
                initial_stock_pct
            );
            return Ok(());
        }
        let whcfg = self.ephemeral.cfg.warehouse.as_ref().unwrap();
        let production = match self.ephemeral.production_by_side.get(&obj.owner) {
            Some(q) => Arc::clone(q),
            None => return Ok(()),
        };
        for (name, equip) in &production.equipment {
            let capacity = whcfg.capacity(&obj.kind, false, equip.production);
            let inv = Inventory {
                stored: scale_capacity_by_percent_floor(capacity, initial_stock_pct),
                capacity,
            };
            obj.warehouse.equipment.insert_cow(name.clone(), inv);
        }
        for (name, qty) in &production.liquids {
            let capacity = whcfg.capacity(&obj.kind, false, *qty);
            let inv = Inventory {
                stored: scale_capacity_by_percent_floor(capacity, initial_stock_pct),
                capacity,
            };
            obj.warehouse.liquids.insert_cow(*name, inv);
        }
        warn!(
            "dynamic FARP {:?} ({:?}): no export profile for pad; using coalition BINVENTORY/RINVENTORY ({}% stock)",
            oid,
            obj.name,
            initial_stock_pct
        );
        Ok(())
    }

    /// Push virtual DEP FARP stock (tons→kg) into DCS and prune ME template overflow.
    pub(super) fn apply_dep_farp_virtual_stock_to_dcs(
        &mut self,
        lua: MizLua,
        oid: &ObjectiveId,
    ) -> Result<()> {
        let export = self.ephemeral.fowl_miz_export.as_ref();
        let obj = objective!(self, oid)?;
        if !objective_is_ground_dep_farp_export(export, obj) {
            return Ok(());
        }
        self.try_wire_ground_dep_dyn_templates(lua, *oid);
        self.sync_objective_to_warehouse(lua, *oid, false)
            .context("applying ground DEP FARP virtual stock to DCS warehouse")?;
        Ok(())
    }

    /// Copy ME pad `aircrafts`+`linkDynTempl` onto the live DEP FARP warehouse (`env.warehouses`).
    fn try_wire_ground_dep_dyn_templates(&self, lua: MizLua, oid: ObjectiveId) {
        let (name, pad_template, owner) = match objective!(self, oid) {
            Ok(obj) => {
                let pad = match &obj.kind {
                    ObjectiveKind::Farp {
                        mobile: false,
                        pad_template,
                        ..
                    } => pad_template.clone(),
                    _ => return,
                };
                (obj.name.clone(), pad, obj.owner)
            }
            Err(_) => return,
        };
        let Some(ab_oid) = self.ephemeral.airbase_by_oid.get(&oid).cloned() else {
            return;
        };
        let Ok(ab) = Airbase::get_instance(lua, &ab_oid) else {
            return;
        };
        let Ok(live_id) = ab.get_id() else {
            return;
        };
        let live_id = live_id.inner();
        let src_id = match me_pad_template_unit_id(
            lua,
            &self.ephemeral.miz_idx,
            owner,
            pad_template.as_str(),
        ) {
            Ok(Some(id)) => id,
            Ok(None) => {
                warn!(
                    "ground DEP FARP {:?} ({:?}): ME pad {:?} not found for dynTemplates",
                    oid, name, pad_template
                );
                return;
            }
            Err(e) => {
                warn!(
                    "ground DEP FARP {:?} ({:?}): ME pad unitId lookup failed: {e:?}",
                    oid, name
                );
                return;
            }
        };
        match wire_ground_dep_farp_dyn_templates(lua, live_id, src_id) {
            Ok(n) => info!(
                "ground DEP FARP {:?} ({:?}): wired {n} aircraft linkDynTempl row(s) from ME pad unitId {src_id} → live {live_id}",
                oid, name
            ),
            Err(e) => warn!(
                "ground DEP FARP {:?} ({:?}): dynTemplates wire failed: {e:?}",
                oid, name
            ),
        }
    }

    fn mark_dep_farp_virtual_authoritative(&mut self, oid: ObjectiveId) {
        let until = Utc::now() + Duration::seconds(90);
        self.ephemeral
            .dep_farp_authoritative_until
            .insert(oid, until);
    }

    fn dep_farp_skip_dcs_hydrate(&self, oid: ObjectiveId) -> bool {
        self.ephemeral
            .dep_farp_authoritative_until
            .get(&oid)
            .is_some_and(|until| Utc::now() < *until)
    }

    /// Initial DEP FARP fill only: [`Self::init_farp_warehouse`] at `dynamicFARPs_InitialStockPercentage`, then DCS sync.
    /// Later hub resupply uses normal `capacity` like any other objective (`virtual_resupply`).
    pub(super) fn finish_dynamic_farp_warehouse(
        &mut self,
        lua: MizLua,
        oid: &ObjectiveId,
    ) -> Result<()> {
        let pct = self
            .ephemeral
            .cfg
            .warehouse
            .as_ref()
            .map(|w| w.dynamic_farps_initial_stock_percentage)
            .unwrap_or(100)
            .min(100);
        let name = objective!(self, oid)?.name.clone();
        self.init_farp_warehouse(lua, oid)
            .context("initializing dynamic FARP warehouse")?;
        self.mark_dep_farp_virtual_authoritative(*oid);
        // `apply_dep_farp_virtual_stock_to_dcs` also wires ME `linkDynTempl` before setItem.
        self.apply_dep_farp_virtual_stock_to_dcs(lua, oid)
            .context("applying ground DEP FARP initial stock to DCS warehouse")?;
        self.update_supply_status()
            .context("updating supply/fuel after FARP warehouse init")?;
        info!(
            "ground DEP FARP {:?} ({:?}): DCS warehouse set to {}% export stock (infobar supply/fuel updated)",
            oid, name, pct
        );
        Ok(())
    }

    /// Fowl 2.0: virtual rows from export baselines; DCS amounts applied in [`Self::setup_warehouses_after_load`].
    /// Called only on a new clean campaign (`Db::init`).
    pub(super) fn seed_objective_warehouses_from_export(&mut self, lua: MizLua) -> Result<()> {
        self.init_resource_map(lua)
            .context("initializing resource map")?;
        if self.ephemeral.cfg.warehouse.is_none() {
            return Ok(());
        }
        let export = self.ephemeral.fowl_miz_export.as_ref();
        if !export_has_objective_stock(export) {
            bail!(
                "Fowl: mission export has no objective_stock (rebuild with FowlTools schema v5)"
            );
        }
        let missing = missing_objective_stock_profile_labels(export, &self.persisted.objectives);
        if !missing.is_empty() {
            let list = missing.join("\n");
            error!(
                "Fowl: missing objective_stock profiles for {} objective(s):\n{list}",
                missing.len()
            );
            bail!(
                "Fowl: missing warehouse profiles in _fowl_export.json for:\n{list}\n\
                 Rebuild the mission with bftools so every objective has Blue and Red stock."
            );
        }
        let resource_meta =
            build_resource_meta_map(lua).context("resource map for objective stock seed")?;
        for (_oid, obj) in self.persisted.objectives.iter_mut_cow() {
            obj.warehouse = Warehouse::default();
            if matches!(obj.kind, ObjectiveKind::Production) {
                continue;
            }
            if objective_is_ground_dep_farp(obj) {
                let Some(profile) = dep_farp_export_profile(export, obj) else {
                    // Validated Blue+Red above; Neutral owner has no side profile to seed yet.
                    continue;
                };
                for (name, item) in &profile.equipment {
                    if item.baseline == 0 {
                        continue;
                    }
                    let dcs_name =
                        resolve_export_equipment_dcs_name(name.as_str(), &resource_meta);
                    // objective_stock is authoritative (see apply_export_profile).
                    let row = obj.warehouse.equipment.get_or_default_cow(dcs_name);
                    if item.baseline > row.capacity {
                        row.capacity = item.baseline;
                    }
                }
                for (key, liq) in &profile.liquids {
                    if liq.baseline == 0 {
                        continue;
                    }
                    let typ = liquid_type_from_export_key(key)
                        .with_context(|| format_compact!("DEP FARP {:?}", obj.name))?;
                    let row = obj.warehouse.liquids.get_or_default_cow(typ);
                    if liq.baseline > row.capacity {
                        row.capacity = liq.baseline;
                    }
                }
                canonicalize_virtual_equipment_keys(obj, &resource_meta);
                continue;
            }
            let Some(profile) =
                objective_coalition_stock_for_side(export, obj.name.as_str(), obj.owner)
            else {
                // Neutral owner: Blue/Red rows exist (validated); seed waits until capture.
                continue;
            };
            for (name, item) in &profile.equipment {
                if item.baseline == 0 {
                    continue;
                }
                let dcs_name =
                    resolve_export_equipment_dcs_name(name.as_str(), &resource_meta);
                // objective_stock is authoritative (see apply_export_profile).
                let row = obj.warehouse.equipment.get_or_default_cow(dcs_name);
                if item.baseline > row.capacity {
                    row.capacity = item.baseline;
                }
            }
            for (key, liq) in &profile.liquids {
                if liq.baseline == 0 {
                    continue;
                }
                let typ = liquid_type_from_export_key(key)
                    .with_context(|| format_compact!("objective {:?}", obj.name))?;
                let row = obj.warehouse.liquids.get_or_default_cow(typ);
                if liq.baseline > row.capacity {
                    row.capacity = liq.baseline;
                }
            }
            canonicalize_virtual_equipment_keys(obj, &resource_meta);
        }
        self.ephemeral.dirty();
        Ok(())
    }

    /// Test-only: swap Red↔Blue owners from ME zone prefixes (OAB/OFO/OLO).
    pub(super) fn apply_debugging_objectives_coalition_switch(&mut self) {
        if !self.ephemeral.cfg.debugging_objectives_coalition_switch {
            return;
        }
        let mut flipped = 0usize;
        for (_oid, obj) in self.persisted.objectives.iter_mut_cow() {
            if !matches!(
                obj.kind,
                ObjectiveKind::Airbase | ObjectiveKind::Fob | ObjectiveKind::Logistics
            ) {
                continue;
            }
            let from = obj.owner;
            if !matches!(from, Side::Blue | Side::Red) {
                continue;
            }
            let to = from.opposite();
            obj.owner = to;
            obj.nominal_owner = Some(to);
            flipped += 1;
            info!(
                "debugging_objectives_coalition_switch: {} {:?} -> {:?}",
                obj.name, from, to
            );
        }
        info!(
            "debugging_objectives_coalition_switch: flipped {flipped} objective owner(s)"
        );
        if flipped > 0 {
            for (uid, unit) in &self.persisted.units {
                if !unit.dead {
                    self.ephemeral
                        .units_potentially_close_to_enemies
                        .insert(*uid);
                }
            }
        }
        self.ephemeral.dirty();
    }

    /// Test-only: after opposite export seed, fill stored=capacity for SyncTo into DCS.
    pub(super) fn fill_virtual_warehouses_to_capacity_for_debug(&mut self) {
        if !self.ephemeral.cfg.debugging_objectives_coalition_switch {
            return;
        }
        for (_oid, obj) in self.persisted.objectives.iter_mut_cow() {
            if !matches!(
                obj.kind,
                ObjectiveKind::Airbase | ObjectiveKind::Fob | ObjectiveKind::Logistics
            ) {
                continue;
            }
            if !matches!(obj.owner, Side::Blue | Side::Red) {
                continue;
            }
            for (_name, inv) in obj.warehouse.equipment.iter_mut_cow() {
                inv.stored = inv.capacity;
            }
            for (_typ, inv) in obj.warehouse.liquids.iter_mut_cow() {
                inv.stored = inv.capacity;
            }
        }
        info!(
            "debugging_objectives_coalition_switch: virtual warehouses filled to opposite export capacity"
        );
        self.ephemeral.dirty();
    }

    /// Replace virtual warehouse rows with the export profile for `obj.owner`.
    fn apply_export_profile_to_objective_virtual_warehouse(
        obj: &mut Objective,
        export: &FowlMizExport,
        resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
    ) -> Result<bool> {
        if matches!(obj.kind, ObjectiveKind::Production) {
            return Ok(false);
        }
        let profile = if objective_is_ground_dep_farp(obj) {
            dep_farp_export_profile(export, obj)
        } else {
            objective_coalition_stock_for_objective(export, obj)
        };
        let Some(profile) = profile else {
            return Ok(false);
        };
        let supplier = obj.warehouse.supplier;
        obj.warehouse = Warehouse {
            supplier,
            ..Warehouse::default()
        };
        for (name, item) in &profile.equipment {
            if item.baseline == 0 {
                continue;
            }
            let dcs_name = resolve_export_equipment_dcs_name(name.as_str(), resource_meta);
            // objective_stock is the build-time allowlist; do not re-filter with narrower
            // objective_defaults (policy-only, misses B/RDEFAULT+ / zone ordnance e.g. AGM-114K).
            let row = obj.warehouse.equipment.get_or_default_cow(dcs_name);
            if item.baseline > row.capacity {
                row.capacity = item.baseline;
            }
        }
        for (key, liq) in &profile.liquids {
            if liq.baseline == 0 {
                continue;
            }
            let typ = liquid_type_from_export_key(key)
                .with_context(|| format_compact!("capture warehouse {:?}", obj.name))?;
            let row = obj.warehouse.liquids.get_or_default_cow(typ);
            if liq.baseline > row.capacity {
                row.capacity = liq.baseline;
            }
        }
        canonicalize_virtual_equipment_keys(obj, resource_meta);
        Ok(true)
    }

    fn apply_capture_spoils_to_virtual(
        obj: &mut Objective,
        equipment: &FxHashMap<String, u32>,
        liquids: &FxHashMap<LiquidType, u32>,
    ) {
        // Exact transfer; over-template amounts are kept (capacity stays template baseline).
        for (name, inv) in obj.warehouse.equipment.iter_mut_cow() {
            if let Some(&stored) = equipment.get(name.as_str()) {
                inv.stored = stored;
            }
        }
        for (typ, inv) in obj.warehouse.liquids.iter_mut_cow() {
            if let Some(&stored) = liquids.get(typ) {
                inv.stored = stored;
            }
        }
    }

    /// Fill template rows still at `stored == 0` after spoils (CFG % of capacity). OFO/OAB/OLO.
    fn apply_capture_stock_percentage_to_virtual(obj: &mut Objective, pct: u8) -> usize {
        if pct == 0 {
            return 0;
        }
        let pct = pct.min(100);
        let mut filled = 0usize;
        for (_, inv) in obj.warehouse.equipment.iter_mut_cow() {
            if inv.capacity > 0 && inv.stored == 0 {
                inv.stored = scale_capacity_by_percent_floor(inv.capacity, pct);
                if inv.stored > 0 {
                    filled += 1;
                }
            }
        }
        for (_, inv) in obj.warehouse.liquids.iter_mut_cow() {
            if inv.capacity > 0 && inv.stored == 0 {
                inv.stored = scale_capacity_by_percent_floor(inv.capacity, pct);
                if inv.stored > 0 {
                    filled += 1;
                }
            }
        }
        filled
    }

    /// Re-assert export template maxima after spoils / capture % (and before DCS sync).
    fn reapply_export_capacities_to_virtual(
        obj: &mut Objective,
        export: &FowlMizExport,
        resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
    ) {
        let Some(profile) = (if objective_is_ground_dep_farp(obj) {
            dep_farp_export_profile(export, obj)
        } else {
            objective_coalition_stock_for_objective(export, obj)
        }) else {
            return;
        };
        for (name, inv) in obj.warehouse.equipment.iter_mut_cow() {
            if let Some(item) = profile_export_equipment_item(profile, name.as_str(), resource_meta)
            {
                if item.baseline > 0 {
                    inv.capacity = item.baseline.max(inv.stored);
                }
            } else if inv.capacity == 0 && inv.stored > 0 {
                inv.capacity = inv.stored;
            }
        }
        for (typ, inv) in obj.warehouse.liquids.iter_mut_cow() {
            let baseline = profile.liquids.iter().find_map(|(key, liq)| {
                (liquid_type_from_export_key(key).ok() == Some(*typ) && liq.baseline > 0)
                    .then_some(liq.baseline)
            });
            if let Some(baseline) = baseline {
                inv.capacity = baseline.max(inv.stored);
            } else if inv.capacity == 0 && inv.stored > 0 {
                inv.capacity = inv.stored;
            }
        }
    }

    fn execute_transfer(&mut self, tr: &Transfer) -> Result<()> {
        let export = self.ephemeral.fowl_miz_export.as_ref();
        let empty_meta = FxHashMap::default();
        let resource_meta = self
            .ephemeral
            .warehouse_resource_meta
            .as_ref()
            .map(|m| m.as_ref())
            .unwrap_or(&empty_meta);
        tr.execute(
            &mut self.persisted,
            &self.ephemeral.to_bg,
            export,
            resource_meta,
        )?;
        if let TransferItem::Equipment(name) = &tr.item {
            *self
                .ephemeral
                .sync_to_equipment_credit
                .entry((tr.target, name.clone()))
                .or_default() += tr.amount;
            *self
                .ephemeral
                .sync_to_equipment_debit
                .entry((tr.source, name.clone()))
                .or_default() += tr.amount;
        } else if let TransferItem::Liquid(name) = &tr.item {
            *self
                .ephemeral
                .sync_to_liquid_credit
                .entry((tr.target, *name))
                .or_default() += tr.amount;
            *self
                .ephemeral
                .sync_to_liquid_debit
                .entry((tr.source, *name))
                .or_default() += tr.amount;
        }
        Ok(())
    }

    fn merge_virtual_keep_logistics_and_absorb(
        &mut self,
        oid: ObjectiveId,
        snap_eq: &FxHashMap<String, u32>,
        snap_liq: &[(LiquidType, u32)],
    ) {
        let Db {
            persisted,
            ephemeral,
            ..
        } = self;
        let Some(obj) = persisted.objectives.get_mut_cow(&oid) else {
            return;
        };
        let mut eq_logs = 0u32;
        let mut liq_logs = 0u32;
        let mut dirty = false;
        for (item, inv) in obj.warehouse.equipment.iter_mut_cow() {
            let v = snap_eq.get(item.as_str()).copied().unwrap_or(0);
            let dcs = inv.stored;
            let credit = ephemeral
                .sync_to_equipment_credit
                .get(&(oid, item.clone()))
                .copied()
                .unwrap_or(0);
            let debit = ephemeral
                .sync_to_equipment_debit
                .get(&(oid, item.clone()))
                .copied()
                .unwrap_or(0);
            let merged = merge_stored_after_sync_from(v, dcs, credit, debit);
            if merged != dcs {
                if eq_logs < 12 {
                    if merged == v {
                        wh_diag(format_compact!(
                            "sync-from {} eq:{item} keep virtual {dcs}->{merged} (OLO delivery)",
                            obj.name
                        ));
                    } else {
                        wh_diag(format_compact!(
                            "sync-from {} eq:{item} keep absorb+virtual {dcs}->{merged} (was {v})",
                            obj.name
                        ));
                    }
                    eq_logs += 1;
                }
                inv.stored = merged;
                dirty = true;
            }
        }
        for (typ, inv) in obj.warehouse.liquids.iter_mut_cow() {
            let v = snap_liq_stored(snap_liq, *typ);
            let dcs = inv.stored;
            let credit = ephemeral
                .sync_to_liquid_credit
                .get(&(oid, *typ))
                .copied()
                .unwrap_or(0);
            let debit = ephemeral
                .sync_to_liquid_debit
                .get(&(oid, *typ))
                .copied()
                .unwrap_or(0);
            let merged = merge_stored_after_sync_from(v, dcs, credit, debit);
            if merged != dcs {
                if liq_logs < 8 {
                    if merged == v {
                        wh_diag(format_compact!(
                            "sync-from {} liq:{typ:?} keep virtual {dcs}->{merged} (OLO delivery)",
                            obj.name
                        ));
                    } else {
                        wh_diag(format_compact!(
                            "sync-from {} liq:{typ:?} keep absorb+virtual {dcs}->{merged} (was {v})",
                            obj.name
                        ));
                    }
                    liq_logs += 1;
                }
                inv.stored = merged;
                dirty = true;
            }
        }
        if dirty {
            ephemeral.dirty();
        }
    }

    /// Persisted load only: DEFAULT-only rows (`production == 0`) at `stored == 0` on
    /// non-occupy OLOs → `floor(baseline × hub Production% / 100)`. Clean start skips this.
    fn top_up_default_stock_on_persisted_load(
        &mut self,
        resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
    ) -> Result<()> {
        let export = Arc::clone(&self.ephemeral.fowl_miz_export);
        if !export_has_objective_stock(export.as_ref()) {
            return Ok(());
        }
        self.refresh_hub_production_from_opr()
            .context("refresh hub production before DEFAULT top-up")?;
        let hub_oids: Vec<ObjectiveId> = self.persisted.logistics_hubs.into_iter().copied().collect();
        let mut hubs_touched = 0u32;
        let mut rows_filled = 0u32;
        for oid in hub_oids {
            let (hub_name, hub_prod, profile_items) = {
                let obj = objective!(self, oid)?;
                if !obj.is_normal_logistics_hub() {
                    continue;
                }
                let hub_prod =
                    effective_hub_production(&self.ephemeral.cfg, &self.persisted, obj);
                if hub_prod == 0 {
                    continue;
                }
                let Some(profile) =
                    objective_coalition_stock_for_objective(export.as_ref(), obj)
                else {
                    continue;
                };
                let items: Vec<(std::string::String, u32)> = profile
                    .equipment
                    .iter()
                    .filter(|(_, item)| item.baseline > 0 && item.production == 0)
                    .map(|(name, item)| (name.clone(), item.baseline))
                    .collect();
                if items.is_empty() {
                    continue;
                }
                (obj.name.clone(), hub_prod, items)
            };
            let mut filled_here = 0u32;
            {
                let obj = objective_mut!(self, oid)?;
                for (export_name, baseline) in profile_items {
                    let dcs_name =
                        resolve_export_equipment_dcs_name(export_name.as_str(), resource_meta);
                    let target = scale_capacity_by_percent_floor(baseline, hub_prod);
                    if target == 0 {
                        continue;
                    }
                    let row = obj.warehouse.equipment.get_or_default_cow(dcs_name);
                    if row.stored != 0 {
                        continue;
                    }
                    if baseline > row.capacity {
                        row.capacity = baseline;
                    }
                    row.stored = target;
                    filled_here = filled_here.saturating_add(1);
                }
            }
            if filled_here > 0 {
                hubs_touched = hubs_touched.saturating_add(1);
                rows_filled = rows_filled.saturating_add(filled_here);
                wh_diag(format_compact!(
                    "DEFAULT top-up {hub_name}: prod={hub_prod}% filled_rows={filled_here}"
                ));
            }
        }
        if hubs_touched > 0 {
            info!(
                "loaded campaign: DEFAULT stock top-up on {hubs_touched} normal OLO(s), {rows_filled} row(s)"
            );
            self.ephemeral.dirty();
        }
        Ok(())
    }

    /// Clean start only: DCS often leaves ME `initialAmount` (esp. wsType-only rows) at 0.
    /// After SyncFrom, set owner-template holes to export baseline; caller SyncTo to DCS.
    fn heal_me_template_gaps_after_sync_from(
        &mut self,
        resource_meta: &FxHashMap<String, WarehouseResourceMeta>,
    ) -> Result<Vec<ObjectiveId>> {
        let export = Arc::clone(&self.ephemeral.fowl_miz_export);
        if !export_has_objective_stock(export.as_ref()) {
            return Ok(vec![]);
        }
        let oids: Vec<ObjectiveId> = self.ephemeral.airbase_by_oid.keys().copied().collect();
        let mut healed: Vec<ObjectiveId> = Vec::new();
        let mut objs_touched = 0u32;
        let mut rows_filled = 0u32;
        for oid in oids {
            let (obj_name, profile_items) = {
                let obj = objective!(self, oid)?;
                if matches!(obj.kind, ObjectiveKind::Production) || objective_is_ground_dep_farp(obj)
                {
                    continue;
                }
                if !matches!(obj.owner, Side::Blue | Side::Red) {
                    continue;
                }
                let Some(profile) =
                    objective_coalition_stock_for_objective(export.as_ref(), obj)
                else {
                    continue;
                };
                let items: Vec<(std::string::String, u32)> = profile
                    .equipment
                    .iter()
                    .filter(|(_, item)| item.baseline > 1)
                    .map(|(name, item)| (name.clone(), item.baseline))
                    .collect();
                if items.is_empty() {
                    continue;
                }
                (obj.name.clone(), items)
            };
            let mut filled_here = 0u32;
            {
                let obj = objective_mut!(self, oid)?;
                for (export_name, baseline) in profile_items {
                    let dcs_name =
                        resolve_export_equipment_dcs_name(export_name.as_str(), resource_meta);
                    let row = obj.warehouse.equipment.get_or_default_cow(dcs_name);
                    if row.stored != 0 {
                        continue;
                    }
                    // DT registration fillers (0/1) stay empty until ferry / capture refill.
                    if row.capacity <= 1 && baseline <= 1 {
                        continue;
                    }
                    if baseline > row.capacity {
                        row.capacity = baseline;
                    }
                    row.stored = baseline;
                    filled_here = filled_here.saturating_add(1);
                }
            }
            if filled_here > 0 {
                objs_touched = objs_touched.saturating_add(1);
                rows_filled = rows_filled.saturating_add(filled_here);
                healed.push(oid);
                wh_diag(format_compact!(
                    "ME gap heal {obj_name}: filled_rows={filled_here}"
                ));
            }
        }
        if objs_touched > 0 {
            info!(
                "new campaign: ME gap heal on {objs_touched} objective(s), {rows_filled} row(s)"
            );
            self.ephemeral.dirty();
        }
        Ok(healed)
    }

    pub(super) fn setup_warehouses_after_load(&mut self, lua: MizLua) -> Result<()> {
        self.init_resource_map(lua)
            .context("initializing resource map")?;
        let resource_meta = self
            .warehouse_resource_meta_cache(lua)
            .context("resource map for objective defaults")?;
        let whcfg = match self.ephemeral.cfg.warehouse.as_ref() {
            Some(cfg) => cfg,
            None => return Ok(()),
        };
        let export = self.ephemeral.fowl_miz_export.as_ref();
        let _map = warehouse::Warehouse::get_resource_map(lua).context("getting resource map")?;
        let world = World::singleton(lua).context("getting world")?;
        self.ephemeral.airbase_by_oid.clear();
        self.ephemeral.airbases_by_oid.clear();
        let mut objective_whid: FxHashMap<ObjectiveId, String> = FxHashMap::default();
        let mut load_and_sync_airbases = || -> Result<()> {
            world
                .get_airbases()
                .context("getting airbases")?
                .for_each(|airbase| {
                    let airbase = airbase.context("getting airbase")?;
                    let name = airbase.as_object()?.get_name()?;
                    log::info!("setting up airbase {name}");
                    if !airbase.is_exist()? {
                        return Ok(()); // can happen when farps get recycled
                    }
                    let pos3 = airbase.get_point().context("getting airbase position")?;
                    let pos = Vector2::new(pos3.x, pos3.z);
                    airbase
                        .auto_capture(false)
                        .context("setting airbase autocapture")?;
                    let oid = self
                        .persisted
                        .objectives
                        .into_iter()
                        .find(|(_, obj)| obj.zone.contains(pos));
                    let w = airbase
                        .get_warehouse()
                        .context("getting airbase warehouse")?;
                    let whid = w.whid().context("getting airbase warehouse id")?;
                    let (oid, obj) = match oid {
                        Some((oid, obj)) => {
                            airbase
                                .set_coalition(obj.owner)
                                .context("setting airbase owner")?;
                            (*oid, obj)
                        }
                        None if !self.ephemeral.global_pad_templates.contains(&name) => {
                            // Do not mutate DCS item tables for non-objective airbases.
                            // Bulk zeroing can remove aircraft rows (and their dynamic template links).
                            return Ok(());
                        }
                        None => {
                            log::info!("airbase {name} has no objective");
                            return Ok(());
                        }
                    };
                    let airbase_oid =
                        airbase.object_id().context("getting airbase object_id")?;
                    let dep_pad_kind = match &obj.kind {
                        ObjectiveKind::Farp {
                            mobile: false,
                            pad_template,
                            ..
                        } => ground_dep_pad_airbase_kind(pad_template.as_str(), name.as_str()),
                        _ => None,
                    };
                    match self.ephemeral.airbase_by_oid.entry(oid) {
                        Entry::Vacant(e) => {
                            e.insert(airbase_oid.clone());
                            self.ephemeral
                                .airbases_by_oid
                                .insert(oid, smallvec![airbase_oid]);
                            objective_whid.insert(oid, whid);
                        }
                        Entry::Occupied(mut e) => {
                            match objective_whid.get(&oid) {
                                Some(expected) if expected == &whid => {
                                    let oairbases = self
                                        .ephemeral
                                        .airbases_by_oid
                                        .entry(oid)
                                        .or_insert_with(|| smallvec![]);
                                    if !oairbases.contains(&airbase_oid) {
                                        oairbases.push(airbase_oid);
                                    }
                                }
                                Some(_) => match dep_pad_kind {
                                    // Multi Invisible FARP: sibling pads may get distinct DCS warehouses.
                                    Some(GroundDepPadAirbaseKind::Sibling) => {
                                        let oairbases = self
                                            .ephemeral
                                            .airbases_by_oid
                                            .entry(oid)
                                            .or_insert_with(|| smallvec![]);
                                        if !oairbases.contains(&airbase_oid) {
                                            oairbases.push(airbase_oid);
                                        }
                                    }
                                    Some(GroundDepPadAirbaseKind::Anchor) => {
                                        let prev = e.insert(airbase_oid.clone());
                                        objective_whid.insert(oid, whid);
                                        let oairbases = self
                                            .ephemeral
                                            .airbases_by_oid
                                            .entry(oid)
                                            .or_insert_with(|| smallvec![]);
                                        if !oairbases.contains(&prev) {
                                            oairbases.push(prev);
                                        }
                                        if !oairbases.contains(&airbase_oid) {
                                            oairbases.push(airbase_oid);
                                        }
                                    }
                                    None => {
                                        bail!(
                                            "multiple warehouses inside the trigger zone of {}",
                                            obj.name
                                        )
                                    }
                                },
                                None => bail!("missing warehouse key while processing {}", obj.name),
                            }
                        }
                    }
                    Ok(())
                })
        };
        load_and_sync_airbases().context("loading and syncing airbases")?;
        // Dynamic FARPs (TISP / -action): zone center is a heuristic; DCS ship airbase `getPoint`
        // can sit outside the circle after `move_farp_pad`. Pair by ME pad group name like `add_farp`.
        let mut pair_farp_airbases_by_pad = || -> Result<()> {
            for (oid, obj) in &self.persisted.objectives {
                if self.ephemeral.airbase_by_oid.contains_key(oid) {
                    continue;
                }
                let ObjectiveKind::Farp { pad_template, .. } = &obj.kind else {
                    continue;
                };
                let airbase = airbase_for_pad_template(lua, pad_template.as_str()).with_context(|| {
                    format_compact!(
                        "FARP objective {:?}: expected DCS airbase named {:?}",
                        obj.name,
                        pad_template
                    )
                })?;
                if !airbase.is_exist()? {
                    bail!(
                        "FARP objective {:?}: airbase {:?} not spawned",
                        obj.name,
                        pad_template
                    );
                }
                airbase
                    .auto_capture(false)
                    .context("setting airbase autocapture")?;
                airbase
                    .set_coalition(obj.owner)
                    .context("setting airbase coalition")?;
                let w = airbase
                    .get_warehouse()
                    .context("getting airbase warehouse")?;
                let whid = w.whid().context("getting airbase warehouse id")?;
                let airbase_oid = airbase
                    .object_id()
                    .context("getting airbase object_id")?;
                if self
                    .ephemeral
                    .airbase_by_oid
                    .values()
                    .any(|existing| existing == &airbase_oid)
                {
                    bail!(
                        "FARP pad {:?} already paired to another objective (duplicate pad name?)",
                        pad_template
                    );
                }
                if let Entry::Vacant(e) = self.ephemeral.airbase_by_oid.entry(*oid) {
                    e.insert(airbase_oid.clone());
                    self.ephemeral
                        .airbases_by_oid
                        .insert(*oid, smallvec![airbase_oid]);
                    objective_whid.insert(*oid, whid);
                }
            }
            Ok(())
        };
        pair_farp_airbases_by_pad().context("pairing FARP objectives to ship airbases by pad name")?;
        let mut adjust_warehouses_for_miz_changes = || -> Result<()> {
            let use_export_stock = export_has_objective_stock(export);
            for (_oid, obj) in self.persisted.objectives.iter_mut_cow() {
                if matches!(obj.kind, ObjectiveKind::Production) {
                    continue;
                }
                let mut del_eq: SmallVec<[String; 8]> = smallvec![];
                let mut del_l: SmallVec<[LiquidType; 4]> = smallvec![];
                let mut ferried_eq: SmallVec<[String; 4]> = smallvec![];
                let mut ferried_l: SmallVec<[LiquidType; 2]> = smallvec![];
                if use_export_stock {
                    if objective_is_ground_dep_farp(obj) {
                        let Some(profile) = dep_farp_export_profile(export, obj) else {
                            continue;
                        };
                        for (name, inv) in &obj.warehouse.equipment {
                            let mut keep = profile_export_equipment_has(
                                profile,
                                name.as_str(),
                                resource_meta.as_ref(),
                            );
                            if keep {
                                let meta = resource_meta.get(name).copied();
                                keep = equipment_allowed_for_objective(
                                    export,
                                    obj,
                                    obj.owner,
                                    name.as_str(),
                                    meta,
                                );
                            }
                            if !keep {
                                // Ferried / delivered stock outside export (e.g. C-130 to OAB).
                                if inv.stored > 0 {
                                    ferried_eq.push(name.clone());
                                } else {
                                    del_eq.push(name.clone());
                                }
                            }
                        }
                        for name in &ferried_eq {
                            if let Some(inv) = obj.warehouse.equipment.get_mut_cow(name) {
                                inv.capacity = inv.capacity.max(inv.stored);
                            }
                        }
                        for name in del_eq {
                            obj.warehouse.equipment.remove_cow(&name);
                        }
                        for (liq, inv) in &obj.warehouse.liquids {
                            let keep = profile.liquids.keys().any(|k| {
                                liquid_type_from_export_key(k).ok() == Some(*liq)
                            });
                            if !keep {
                                if inv.stored > 0 {
                                    ferried_l.push(*liq);
                                } else {
                                    del_l.push(*liq);
                                }
                            }
                        }
                        for liq in &ferried_l {
                            if let Some(inv) = obj.warehouse.liquids.get_mut_cow(liq) {
                                inv.capacity = inv.capacity.max(inv.stored);
                            }
                        }
                        for liq in del_l {
                            obj.warehouse.liquids.remove_cow(&liq);
                        }
                        for (name, item) in &profile.equipment {
                            if item.baseline == 0 {
                                continue;
                            }
                            let dcs_name = resolve_export_equipment_dcs_name(
                                name.as_str(),
                                resource_meta.as_ref(),
                            );
                            let meta = resource_meta.get(&dcs_name).copied();
                            if !equipment_allowed_for_objective(
                                export,
                                obj,
                                obj.owner,
                                name.as_str(),
                                meta,
                            ) {
                                continue;
                            }
                            let inv = obj.warehouse.equipment.get_or_default_cow(dcs_name);
                            inv.capacity = item.baseline;
                        }
                        for (key, liq) in &profile.liquids {
                            if liq.baseline == 0 {
                                continue;
                            }
                            let typ = liquid_type_from_export_key(key)?;
                            let inv = obj.warehouse.liquids.get_or_default_cow(typ);
                            inv.capacity = liq.baseline;
                        }
                    } else {
                        let Some(profile) = objective_coalition_stock_for_side(
                            export,
                            obj.name.as_str(),
                            obj.owner,
                        ) else {
                            continue;
                        };
                        for (name, inv) in &obj.warehouse.equipment {
                            let mut keep = profile_export_equipment_has(
                                profile,
                                name.as_str(),
                                resource_meta.as_ref(),
                            );
                            if keep {
                                let meta = resource_meta.get(name).copied();
                                keep = equipment_allowed_for_objective(
                                    export,
                                    obj,
                                    obj.owner,
                                    name.as_str(),
                                    meta,
                                );
                            }
                            if !keep {
                                // Ferried / delivered stock outside export (e.g. C-130 to OAB).
                                if inv.stored > 0 {
                                    ferried_eq.push(name.clone());
                                } else {
                                    del_eq.push(name.clone());
                                }
                            }
                        }
                        for name in &ferried_eq {
                            if let Some(inv) = obj.warehouse.equipment.get_mut_cow(name) {
                                inv.capacity = inv.capacity.max(inv.stored);
                            }
                        }
                        for name in del_eq {
                            obj.warehouse.equipment.remove_cow(&name);
                        }
                        for (liq, inv) in &obj.warehouse.liquids {
                            let keep = profile.liquids.keys().any(|k| {
                                liquid_type_from_export_key(k).ok() == Some(*liq)
                            });
                            if !keep {
                                if inv.stored > 0 {
                                    ferried_l.push(*liq);
                                } else {
                                    del_l.push(*liq);
                                }
                            }
                        }
                        for liq in &ferried_l {
                            if let Some(inv) = obj.warehouse.liquids.get_mut_cow(liq) {
                                inv.capacity = inv.capacity.max(inv.stored);
                            }
                        }
                        for liq in del_l {
                            obj.warehouse.liquids.remove_cow(&liq);
                        }
                        for (name, item) in &profile.equipment {
                            if item.baseline == 0 {
                                continue;
                            }
                            let dcs_name = resolve_export_equipment_dcs_name(
                                name.as_str(),
                                resource_meta.as_ref(),
                            );
                            let meta = resource_meta.get(&dcs_name).copied();
                            if !equipment_allowed_for_objective(
                                export,
                                obj,
                                obj.owner,
                                name.as_str(),
                                meta,
                            ) {
                                continue;
                            }
                            let inv = obj.warehouse.equipment.get_or_default_cow(dcs_name);
                            inv.capacity = item.baseline;
                        }
                        for (key, liq) in &profile.liquids {
                            if liq.baseline == 0 {
                                continue;
                            }
                            let typ = liquid_type_from_export_key(key)?;
                            let inv = obj.warehouse.liquids.get_or_default_cow(typ);
                            inv.capacity = liq.baseline;
                        }
                    }
                } else if let Some(prod) = self.ephemeral.production_by_side.get(&obj.owner) {
                    let on_water = objective_airbase_on_water(lua, obj)?;
                    for (name, inv) in &obj.warehouse.equipment {
                        let mut keep = prod.equipment.contains_key(name);
                        if keep {
                            let meta = resource_meta.get(name).copied();
                            keep =
                                equipment_allowed_for_objective(export, obj, obj.owner, name.as_str(), meta);
                        }
                        if !keep {
                            if inv.stored > 0 {
                                ferried_eq.push(name.clone());
                            } else {
                                del_eq.push(name.clone());
                            }
                        }
                    }
                    for name in &ferried_eq {
                        if let Some(inv) = obj.warehouse.equipment.get_mut_cow(name) {
                            inv.capacity = inv.capacity.max(inv.stored);
                        }
                    }
                    for name in del_eq {
                        obj.warehouse.equipment.remove_cow(&name);
                    }
                    for (liq, inv) in &obj.warehouse.liquids {
                        if !prod.liquids.contains_key(liq) {
                            if inv.stored > 0 {
                                ferried_l.push(*liq);
                            } else {
                                del_l.push(*liq);
                            }
                        }
                    }
                    for liq in &ferried_l {
                        if let Some(inv) = obj.warehouse.liquids.get_mut_cow(liq) {
                            inv.capacity = inv.capacity.max(inv.stored);
                        }
                    }
                    for liq in del_l {
                        obj.warehouse.liquids.remove_cow(&liq);
                    }
                    for (name, eqip) in &prod.equipment {
                        let meta = resource_meta.get(name).copied();
                        if !equipment_allowed_for_objective(
                            export,
                            obj,
                            obj.owner,
                            name.as_str(),
                            meta,
                        ) {
                            continue;
                        }
                        let capacity = whcfg.capacity(&obj.kind, on_water, eqip.production);
                        let inv = obj.warehouse.equipment.get_or_default_cow(name.clone());
                        inv.capacity = capacity;
                    }
                    for (name, prod) in &prod.liquids {
                        let capacity = whcfg.capacity(&obj.kind, on_water, *prod);
                        let inv = obj.warehouse.liquids.get_or_default_cow(*name);
                        inv.capacity = capacity;
                    }
                }
            }
            Ok(())
        };
        adjust_warehouses_for_miz_changes().context("adjusting warehouses for miz changes")?;
        let mut missing = vec![];
        for (oid, obj) in &self.persisted.objectives {
            if matches!(obj.kind, ObjectiveKind::Production) {
                continue;
            }
            if !self.ephemeral.airbase_by_oid.contains_key(oid) {
                missing.push(obj.name.clone());
            }
        }
        if !missing.is_empty() {
            bail!("objectives missing a warehouse {:?}", missing)
        }
        let sync_oids: Vec<ObjectiveId> = self.ephemeral.airbase_by_oid.keys().copied().collect();
        let preserve_fill = self.ephemeral.preserve_initial_warehouse_fill;
        let apply_persisted = self.ephemeral.warehouses_apply_persisted;
        let debug_coalition_switch = self.ephemeral.cfg.debugging_objectives_coalition_switch;
        if apply_persisted && !debug_coalition_switch {
            self.top_up_default_stock_on_persisted_load(resource_meta.as_ref())
                .context("DEFAULT stock top-up for normal OLOs on persisted load")?;
        }
        for oid in sync_oids {
            if matches!(objective!(self, oid)?.kind, ObjectiveKind::Production) {
                continue;
            }
            if apply_persisted && !debug_coalition_switch {
                // Full push (no transfer credits): load must restore persisted stock to DCS.
                let (owner, is_hub) = {
                    let obj = objective!(self, oid)?;
                    (obj.owner, matches!(obj.kind, ObjectiveKind::Logistics))
                };
                let (_, wh) = self.sync_objective_to_warehouse(lua, oid, false).with_context(|| {
                    format_compact!(
                        "loaded campaign: apply persisted warehouse to DCS for {:?}",
                        oid
                    )
                })?;
                record_objective_dcs_equipment_names(&mut self.ephemeral, oid, &wh)
                    .context("recording DCS warehouse equipment after load SyncTo")?;
                if is_hub {
                    if let Some(prod) = self.ephemeral.production_by_side.get(&owner).map(Arc::clone)
                    {
                        mark_production_equipment_dcs_tracked(&mut self.ephemeral, oid, prod.as_ref());
                    }
                }
                // ME `initialAmount=1` opposite DT rows resurrect after load; virtual has no
                // matching entry so SyncTo alone leaves DCS at 1. Reapply the same prune as
                // preserve_fill so UI shows 0/1 and capture path can still refill on ownership change.
                self.prune_dt_registration_aircraft_for_oid(lua, oid, "loaded campaign")?;
                continue;
            }
            if debug_coalition_switch {
                let (kind, owner) = {
                    let obj = objective!(self, oid)?;
                    (obj.kind.clone(), obj.owner)
                };
                if matches!(
                    kind,
                    ObjectiveKind::Airbase | ObjectiveKind::Fob | ObjectiveKind::Logistics
                ) && matches!(owner, Side::Blue | Side::Red)
                {
                    self.replace_dcs_warehouse_from_virtual(lua, oid)
                        .with_context(|| {
                            format_compact!(
                                "debugging_objectives_coalition_switch: replace DCS stock {:?}",
                                oid
                            )
                        })?;
                } else {
                    self.sync_warehouse_to_objective(lua, oid).with_context(|| {
                        format_compact!(
                            "debugging_objectives_coalition_switch: SyncFrom ME {:?}",
                            oid
                        )
                    })?;
                }
                continue;
            }
            self.sync_warehouse_to_objective(lua, oid)
                .with_context(|| format_compact!("seed virtual stock from DCS warehouse for {:?}", oid))?;
            if !preserve_fill {
                self.sync_objective_to_warehouse(lua, oid, false).with_context(|| {
                    format_compact!("Fowl export: prune/sync DCS warehouse for {:?}", oid)
                })?;
            } else {
                self.prune_dt_registration_aircraft_for_oid(lua, oid, "preserve_fill")?;
            }
        }
        if apply_persisted && !debug_coalition_switch {
            info!(
                "loaded campaign: applied persisted warehouses to DCS (skipped SyncFrom ME template)"
            );
        } else if debug_coalition_switch {
            info!(
                "debugging_objectives_coalition_switch: replaced DCS stock with opposite export (orphans removed)"
            );
        } else if preserve_fill {
            self.ephemeral.preserve_initial_warehouse_fill = false;
            let healed = self
                .heal_me_template_gaps_after_sync_from(resource_meta.as_ref())
                .context("ME template gap heal after SyncFrom")?;
            for oid in healed {
                let (owner, is_hub) = {
                    let obj = objective!(self, oid)?;
                    (obj.owner, matches!(obj.kind, ObjectiveKind::Logistics))
                };
                let (_, wh) = self
                    .sync_objective_to_warehouse(lua, oid, false)
                    .with_context(|| {
                        format_compact!("ME gap heal SyncTo DCS for {:?}", oid)
                    })?;
                record_objective_dcs_equipment_names(&mut self.ephemeral, oid, &wh)
                    .context("recording DCS warehouse equipment after ME gap heal SyncTo")?;
                if is_hub {
                    if let Some(prod) = self.ephemeral.production_by_side.get(&owner).map(Arc::clone)
                    {
                        mark_production_equipment_dcs_tracked(
                            &mut self.ephemeral,
                            oid,
                            prod.as_ref(),
                        );
                    }
                }
            }
            info!(
                "new campaign: preserved bftools ME warehouse stock (SyncFrom + ME gap heal SyncTo)"
            );
        }
        let mut dep_farp_restore: SmallVec<[(ObjectiveId, String); 8]> = smallvec![];
        for oid in &self.persisted.farps {
            let obj = objective!(self, oid)?;
            if dep_farp_has_persisted_virtual_stock(obj) {
                dep_farp_restore.push((*oid, obj.name.clone()));
            }
        }
        for (oid, name) in dep_farp_restore {
            if let Err(e) = self.apply_dep_farp_virtual_stock_to_dcs(lua, &oid) {
                error!(
                    "failed to restore persisted ground DEP FARP {:?} ({:?}) warehouse to DCS: {e:?}",
                    oid, name
                );
            } else {
                info!(
                    "restored persisted ground DEP FARP {:?} ({:?}) virtual warehouse to DCS",
                    oid, name
                );
            }
        }
        let mut farp_zone_resync = false;
        let farp_oids: Vec<ObjectiveId> =
            self.persisted.farps.into_iter().copied().collect();
        for oid in farp_oids {
            match self.sync_ground_dep_farp_zone_from_pad(lua, oid) {
                Ok(true) => farp_zone_resync = true,
                Ok(false) => (),
                Err(e) => warn!("ground DEP FARP zone sync {:?}: {e:?}", oid),
            }
            if let Err(e) = self.mark_farp_threatened_by_nearby_enemy_ground(oid) {
                warn!("ground DEP FARP threat scan {:?}: {e:?}", oid);
            }
        }
        if farp_zone_resync {
            self.setup_supply_lines()
                .context("supply lines after ground DEP FARP zone sync on load")?;
        }
        self.update_supply_status()
            .context("updating supply status")?;
        self.setup_supply_lines()
            .context("setting up supply lines")?;
        Ok(())
    }

    pub fn admin_tick_now(&mut self) {
        match &mut self.ephemeral.logistics_stage {
            LogiStage::Init
            | LogiStage::SyncFromWarehouses { .. }
            | LogiStage::SyncToWarehouses { .. }
            | LogiStage::ExecuteTransfers { .. } => (),
            LogiStage::Complete { last_tick } => {
                *last_tick = DateTime::<Utc>::MIN_UTC;
            }
        }
    }

    pub fn admin_deliver_now(&mut self) {
        self.admin_tick_now();
        self.persisted.logistics_ticks_since_delivery = u32::MAX;
    }

    pub fn logistics_step(
        &mut self,
        lua: MizLua,
        perf: &mut PerfInner,
        ts: DateTime<Utc>,
    ) -> Result<()> {
        if let Some((tick, ticks_per_delivery)) = self
            .ephemeral
            .cfg
            .warehouse
            .as_ref()
            .map(|w| (w.tick, w.ticks_per_delivery))
        {
            self.refresh_hub_production_from_opr()
                .context("refreshing hub production before logistics step")?;
            self.sync_logistics_hub_production_displays();
            let freq = Duration::minutes(tick as i64);
            let start_ts = Utc::now();
            if matches!(
                self.ephemeral.logistics_stage,
                LogiStage::ExecuteTransfers { ref transfers } if !transfers.is_empty()
            ) {
                let st = Utc::now();
                let mut pending = match mem::replace(
                    &mut self.ephemeral.logistics_stage,
                    LogiStage::ExecuteTransfers {
                        transfers: Vec::new(),
                    },
                ) {
                    LogiStage::ExecuteTransfers { transfers } => transfers,
                    other => {
                        self.ephemeral.logistics_stage = other;
                        Vec::new()
                    }
                };
                let before = pending.len();
                while let Some(tr) = pending.pop() {
                    if let Err(e) = self.execute_transfer(&tr) {
                        error!("executing transfer {:?} {e:?}", tr)
                    }
                    if Utc::now() - st > Duration::milliseconds(6) {
                        break;
                    }
                }
                wh_diag(format_compact!(
                    "executed {} transfers ({} remaining this stage)",
                    before.saturating_sub(pending.len()),
                    pending.len()
                ));
                self.ephemeral.logistics_stage = LogiStage::ExecuteTransfers {
                    transfers: pending,
                };
                record_perf(&mut perf.logistics_transfer, st);
                record_perf(&mut perf.logistics, start_ts);
                return Ok(());
            }
            match &mut self.ephemeral.logistics_stage {
                LogiStage::Init => {
                    self.ephemeral.sync_to_equipment_credit.clear();
                    self.ephemeral.sync_to_liquid_credit.clear();
                    self.ephemeral.sync_to_equipment_debit.clear();
                    self.ephemeral.sync_to_liquid_debit.clear();
                    let objectives = self.warehouse_sync_objective_ids().into();
                    self.ephemeral.logistics_stage = if self
                        .ephemeral
                        .defer_initial_logistics_sync_to
                    {
                        LogiStage::SyncFromWarehouses { objectives }
                    } else {
                        LogiStage::SyncToWarehouses { objectives }
                    };
                }
                LogiStage::Complete { last_tick } if ts - *last_tick >= freq => {
                    let objectives = self.warehouse_sync_objective_ids();
                    wh_diag(format_compact!(
                        "tick start: sync-from {} objectives; ticks_since_delivery={}/{}",
                        objectives.len(),
                        self.persisted.logistics_ticks_since_delivery,
                        ticks_per_delivery
                    ));
                    self.ephemeral.sync_to_equipment_credit.clear();
                    self.ephemeral.sync_to_liquid_credit.clear();
                    self.ephemeral.sync_to_equipment_debit.clear();
                    self.ephemeral.sync_to_liquid_debit.clear();
                    self.ephemeral.logistics_stage =
                        LogiStage::SyncFromWarehouses { objectives: objectives.into() };
                }
                LogiStage::Complete { last_tick: _ } => (),
                LogiStage::SyncFromWarehouses { objectives } => match objectives.pop() {
                    Some(oid) => {
                        let _phase = WhPhaseGuard::enter(WhPhase::SyncFrom);
                        let start_ts = Utc::now();
                        if let Err(e) = self.sync_warehouse_to_objective(lua, oid) {
                            if !warehouse_sync_skip(&e) {
                                error!("failed to sync objective {oid} from warehouse {:?}", e)
                            }
                        }
                        record_perf(&mut perf.logistics_sync_from, start_ts);
                    }
                    None => {
                        let sts = Utc::now();
                        let transfers = if self.persisted.logistics_ticks_since_delivery
                            >= ticks_per_delivery
                        {
                            self.persisted.logistics_ticks_since_delivery = 0;
                            wh_diag("phase: deliver_production (+ hub distribute)");
                            let v = match self.deliver_production(lua) {
                                Ok(v) => v,
                                Err(e) => {
                                    error!("failed to deliver production {:?}", e);
                                    vec![]
                                }
                            };
                            record_perf(&mut perf.logistics_deliver, sts);
                            v
                        } else {
                            self.persisted.logistics_ticks_since_delivery += 1;
                            wh_diag(format_compact!(
                                "phase: hub distribute (ticks_since_delivery now {})",
                                self.persisted.logistics_ticks_since_delivery
                            ));
                            let v = if self.ephemeral.defer_initial_hub_distribute {
                                info!(
                                    "new campaign: skipping hub-to-objective distribute (bftools warehouse fill)"
                                );
                                vec![]
                            } else {
                                match self.deliver_supplies_from_logistics_hubs(lua) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        error!("failed to deliver supplies from hubs {:?}", e);
                                        vec![]
                                    }
                                }
                            };
                            record_perf(&mut perf.logistics_distribute, sts);
                            v
                        };
                        wh_diag(format_compact!(
                            "planned {} transfers this tick",
                            transfers.len()
                        ));
                        self.ephemeral.logistics_stage = LogiStage::ExecuteTransfers { transfers };
                    }
                },
                LogiStage::ExecuteTransfers { transfers } if transfers.is_empty() => {
                    let st = Utc::now();
                    if self.ephemeral.defer_initial_logistics_sync_to {
                        self.ephemeral.defer_initial_logistics_sync_to = false;
                        info!(
                            "new campaign: skipping logistics sync-to DCS (bftools ME warehouse fill)"
                        );
                        self.update_supply_status()
                            .context("supply status after bootstrap")?;
                        self.ephemeral.logistics_stage = LogiStage::Complete { last_tick: ts };
                        wh_stats_flush();
                    } else {
                        wh_diag("no transfers; balance hubs then sync-to DCS");
                        self.balance_logistics_hubs()?;
                        let objectives = self.warehouse_sync_objective_ids().into();
                        self.ephemeral.logistics_stage =
                            LogiStage::SyncToWarehouses { objectives };
                    }
                    record_perf(&mut perf.logistics_transfer, st);
                }
                LogiStage::ExecuteTransfers { .. } => {
                    // Non-empty handled before this match (transfer credits need &mut Db).
                }
                LogiStage::SyncToWarehouses { objectives } => match objectives.pop() {
                    None => {
                        self.ephemeral.sync_to_equipment_credit.clear();
                        self.ephemeral.sync_to_liquid_credit.clear();
                        self.ephemeral.sync_to_equipment_debit.clear();
                        self.ephemeral.sync_to_liquid_debit.clear();
                        self.update_supply_status()
                            .context("supply status after logistics sync-to")?;
                        self.ephemeral.logistics_stage = LogiStage::Complete { last_tick: ts };
                        wh_stats_flush();
                    }
                    Some(oid) => {
                        let _phase = WhPhaseGuard::enter(WhPhase::SyncTo);
                        let start_ts = Utc::now();
                        let mut reuse: Option<WarehouseSnapshot> = None;
                        // SyncFrom then merge: DCS absorb vs virtual OLO delivery.
                        if self.dynamic_cargo_enabled() {
                            let snap_eq = snapshot_equipment_stored(objective!(self, oid)?);
                            let snap_liq = snapshot_liquid_stored(objective!(self, oid)?);
                            if let Err(e) =
                                self.sync_warehouse_to_objective_keep_snapshot(lua, oid, &mut reuse)
                            {
                                reuse = None;
                                if !warehouse_sync_skip(&e) {
                                    error!(
                                        "dynamic cargo SyncFrom before SyncTo {oid:?}: {e:?}"
                                    )
                                }
                            } else {
                                self.merge_virtual_keep_logistics_and_absorb(
                                    oid, &snap_eq, &snap_liq,
                                );
                                self.clamp_dynamic_cargo_checkout(oid);
                            }
                        }
                        if let Err(e) =
                            self.sync_objective_to_warehouse_with(lua, oid, true, reuse)
                        {
                            if !warehouse_sync_skip(&e) {
                                error!("failed to sync objective {oid} to warehouse {:?}", e)
                            }
                        }
                        record_perf(&mut perf.logistics_sync_to, start_ts);
                    }
                },
            }
            record_perf(&mut perf.logistics, start_ts);
        }
        Ok(())
    }

    pub(super) fn capture_warehouse(
        &mut self,
        lua: MizLua,
        oid: ObjectiveId,
        previous_owner: Side,
    ) -> Result<()> {
        if self.ephemeral.cfg.warehouse.is_none() {
            return Ok(());
        }
        let export = Arc::clone(&self.ephemeral.fowl_miz_export);
        if !export_has_objective_stock(export.as_ref()) {
            warn!(
                "capture warehouse {:?}: Fowl export has no objective_stock (mission build bug)",
                objective!(self, oid)?.name
            );
            return Ok(());
        }
        let resource_meta = self
            .warehouse_resource_meta_cache(lua)
            .context("resource meta for capture warehouse")?;
        let (spoils_eq, spoils_liq, new_owner, name) = {
            let obj = objective!(self, oid)?;
            let mut raw_eq: FxHashMap<String, u32> = FxHashMap::default();
            for (k, v) in &obj.warehouse.equipment {
                raw_eq.insert(k.clone(), v.stored);
            }
            let mut raw_liq: FxHashMap<LiquidType, u32> = FxHashMap::default();
            for (k, v) in &obj.warehouse.liquids {
                raw_liq.insert(*k, v.stored);
            }
            let (spoils_eq, spoils_liq) = capture_spoils_intersection(
                export.as_ref(),
                obj,
                previous_owner,
                obj.owner,
                resource_meta.as_ref(),
                &raw_eq,
                &raw_liq,
            );
            (spoils_eq, spoils_liq, obj.owner, obj.name.clone())
        };
        let reseeded = {
            let obj = objective_mut!(self, oid)?;
            Self::apply_export_profile_to_objective_virtual_warehouse(
                obj,
                export.as_ref(),
                resource_meta.as_ref(),
            )?
        };
        if !reseeded {
            warn!(
                "capture warehouse {name}: missing objective_stock profile for {new_owner:?} \
                 (previous {previous_owner:?}) — should have failed at new campaign start"
            );
            return Ok(());
        }
        let capture_stock_pct = self
            .ephemeral
            .cfg
            .warehouse
            .as_ref()
            .map(|w| {
                let kind = match objective!(self, oid) {
                    Ok(o) => &o.kind,
                    Err(_) => return 0,
                };
                match kind {
                    ObjectiveKind::Fob => w.captured_stock_percentage_ofo,
                    ObjectiveKind::Airbase => w.captured_stock_percentage_oab,
                    ObjectiveKind::Logistics => w.captured_stock_percentage_olo,
                    _ => 0,
                }
            })
            .unwrap_or(0);
        let (eq_cap_rows, liq_cap_rows, pct_filled, pct) = {
            let obj = objective_mut!(self, oid)?;
            Self::apply_capture_spoils_to_virtual(obj, &spoils_eq, &spoils_liq);
            let pct = capture_stock_pct;
            let pct_filled = Self::apply_capture_stock_percentage_to_virtual(obj, pct);
            Self::reapply_export_capacities_to_virtual(obj, export.as_ref(), resource_meta.as_ref());
            let mut eq_cap_rows = 0usize;
            for (_, inv) in &obj.warehouse.equipment {
                if inv.capacity > 0 {
                    eq_cap_rows += 1;
                }
            }
            let mut liq_cap_rows = 0usize;
            for (_, inv) in &obj.warehouse.liquids {
                if inv.capacity > 0 {
                    liq_cap_rows += 1;
                }
            }
            (eq_cap_rows, liq_cap_rows, pct_filled, pct)
        };
        // Capture-style DCS push (same as OAB/OFO): rebuild ME ordnance rows, then one
        // establish pass via wsType setItem — not sync_obj add_item deltas (misses RDEFAULT keys).
        if let Err(e) = self.push_capture_warehouse_to_dcs(lua, oid, &name, new_owner) {
            error!("push DCS warehouse after capture {oid}: {e:?}");
        }
        self.update_supply_status()
            .context("supply status after capture warehouse reseed")?;
        info!(
            "capture warehouse {name}: reseeded to {new_owner:?} profile; \
             virtual eq_cap={eq_cap_rows} liq_cap={liq_cap_rows}; spoils eq={} liq={}; \
             capture_stock_pct={pct} filled_rows={pct_filled}",
            spoils_eq.len(),
            spoils_liq.len(),
        );
        Ok(())
    }

    pub(super) fn compute_supplier(&self, obj: &Objective) -> Result<Option<ObjectiveId>> {
        let naval_mobile = matches!(obj.kind, ObjectiveKind::Farp { mobile: true, .. });
        let skip_pocket = naval_mobile || obj.is_ground_dep_farp();
        let obj_pos = obj.zone.pos();
        Ok(self
            .persisted
            .logistics_hubs
            .into_iter()
            .fold(Ok::<_, anyhow::Error>(None), |acc, id| {
                let logi = objective!(self, id)?;
                if obj.logistics_detached || logi.owner != obj.owner {
                    return acc;
                }
                if naval_mobile && !logi.logistics_port {
                    return acc;
                }
                if !skip_pocket
                    && !self
                        .ephemeral
                        .supply_linked(obj_pos, logi.zone.pos(), obj.owner)
                {
                    return acc;
                }
                let dist = na::distance_squared(&obj_pos.into(), &logi.zone.pos().into());
                match acc {
                    Err(e) => Err(e),
                    Ok(None) => Ok(Some((dist, *id))),
                    Ok(Some((pdist, _))) if dist < pdist => Ok(Some((dist, *id))),
                    Ok(Some((dist, id))) => Ok(Some((dist, id))),
                }
            })?
            .map(|(_, id)| id))
    }

    pub fn setup_supply_lines(&mut self) -> Result<()> {
        self.ephemeral.sync_front_line(&self.persisted);
        clear_virtual_resupply_efficiency_cache(&mut self.ephemeral.hub_delivery_efficiency);
        let mut suppliers: SmallVec<[(ObjectiveId, Option<ObjectiveId>); 64]> = smallvec![];
        for (oid, obj) in &self.persisted.objectives {
            match obj.kind {
                ObjectiveKind::Logistics => (),
                ObjectiveKind::Production => (),
                ObjectiveKind::Airbase | ObjectiveKind::Farp { .. } | ObjectiveKind::Fob => {
                    let hub = self.compute_supplier(obj)?;
                    suppliers.push((*oid, hub));
                }
            }
        }
        let mut current: FxHashMap<ObjectiveId, SetS<ObjectiveId>> = FxHashMap::default();
        for oid in &self.persisted.logistics_hubs {
            let obj = objective_mut!(self, oid)?;
            current.insert(*oid, mem::take(&mut obj.warehouse.destination));
        }
        for (oid, supplier) in suppliers {
            let obj = objective_mut!(self, oid)?;
            obj.warehouse.supplier = supplier;
            if let Some(id) = supplier {
                objective_mut!(self, id)?
                    .warehouse
                    .destination
                    .insert_cow(oid);
            }
        }
        for (oid, current) in current {
            let obj = objective!(self, oid)?;
            if obj.warehouse.destination != current {
                self.ephemeral.create_objective_markup(&self.persisted, obj)
            }
        }
        Ok(())
    }

    pub fn deliver_production(&mut self, lua: MizLua) -> Result<Vec<Transfer>> {
        if self.ephemeral.cfg.warehouse.is_none() {
            return Ok(vec![]);
        }
        self.refresh_hub_production_from_opr()
            .context("refreshing OPR to OLO production map")?;
        self.setup_supply_lines()
            .context("setting up supply lines")?;
        let cfg = &self.ephemeral.cfg;
        let mut deliver_produced_supplies = || -> Result<()> {
            let hub_ids: Vec<ObjectiveId> =
                self.persisted.logistics_hubs.into_iter().copied().collect();
            for side in Side::ALL {
                let production = match self.ephemeral.production_by_side.get(&side).cloned() {
                    Some(e) => e,
                    None => continue,
                };
                for oid in &hub_ids {
                    let Some(logi_ref) = self.persisted.objectives.get(oid) else {
                        continue;
                    };
                    if logi_ref.owner != side || !logi_ref.is_normal_logistics_hub() {
                        continue;
                    }
                    if virtual_resupply_threatened_blocks(cfg, logi_ref) {
                        continue;
                    }
                    let hub_prod = effective_hub_production(cfg, &self.persisted, logi_ref);
                    let hub_name = logi_ref.name.clone();
                    let hid = *oid;
                    let (added_eq, added_liq, eq_credits, liq_credits) = {
                        let logi = objective_mut!(self, oid)?;
                        let mut added_eq = 0u32;
                        let mut added_liq = 0u32;
                        let mut eq_credits: Vec<(String, u32)> = Vec::new();
                        let mut liq_credits: Vec<(LiquidType, u32)> = Vec::new();
                        for (name, inv) in logi.warehouse.equipment.iter_mut_cow() {
                            if let Some(eq) = production.equipment.get(name) {
                                let add = Self::scale_production_amount(eq.production, hub_prod);
                                if add > 0 {
                                    let before = inv.stored;
                                    *inv += add;
                                    let actual = inv.stored.saturating_sub(before);
                                    if actual > 0 {
                                        added_eq = added_eq.saturating_add(actual);
                                        eq_credits.push((name.clone(), actual));
                                    }
                                }
                            }
                        }
                        for (name, inv) in logi.warehouse.liquids.iter_mut_cow() {
                            if let Some(pr) = production.liquids.get(name) {
                                let add = Self::scale_production_amount(*pr, hub_prod);
                                if add > 0 {
                                    let before = inv.stored;
                                    *inv += add;
                                    let actual = inv.stored.saturating_sub(before);
                                    if actual > 0 {
                                        added_liq = added_liq.saturating_add(actual);
                                        liq_credits.push((*name, actual));
                                    }
                                }
                            }
                        }
                        (added_eq, added_liq, eq_credits, liq_credits)
                    };
                    for (name, qty) in eq_credits {
                        *self
                            .ephemeral
                            .sync_to_equipment_credit
                            .entry((hid, name))
                            .or_default() += qty;
                    }
                    for (liq, qty) in liq_credits {
                        *self
                            .ephemeral
                            .sync_to_liquid_credit
                            .entry((hid, liq))
                            .or_default() += qty;
                    }
                    if added_eq > 0 || added_liq > 0 {
                        wh_diag(format_compact!(
                            "production {hub_name}: hub_prod={hub_prod}% added equipment_units={added_eq} liquid_units={added_liq}"
                        ));
                    }
                }
            }
            Ok(())
        };
        deliver_produced_supplies().context("delivering produced supplies")?;
        self.ephemeral.dirty();
        self.deliver_supplies_from_logistics_hubs(lua)
            .context("delivering supplies from logistics hubs")
    }

    pub fn sync_vehicle_at_obj(
        &mut self,
        lua: MizLua,
        oid: ObjectiveId,
        typ: Vehicle,
    ) -> Result<()> {
        let obj = objective_mut!(self, oid)?;
        let id = maybe!(self.ephemeral.airbase_by_oid, oid, "airbase")?;
        let wh = Airbase::get_instance(lua, id)
            .context("getting airbase")?
            .get_warehouse()
            .context("getting warehouse")?;
        if let Some(inv) = obj.warehouse.equipment.get_mut_cow(&typ.0) {
            inv.stored = wh.get_item_count(typ.0).context("getting item")?;
            self.ephemeral.dirty();
        }
        Ok(())
    }

    pub fn deliver_supplies_from_logistics_hubs(&mut self, lua: MizLua) -> Result<Vec<Transfer>> {
        if !self.ephemeral.cfg.virtual_resupply {
            wh_diag("hub distribute skipped (virtual_resupply=false)");
            return Ok(vec![]);
        }
        self.update_supply_status()
            .context("updating supply status")?;
        let cfg = &self.ephemeral.cfg;
        let wh = cfg.warehouse.as_ref();
        let export = Arc::clone(&self.ephemeral.fowl_miz_export);
        let resource_meta = self.ephemeral.warehouse_resource_meta.clone();
        let resource_meta = resource_meta.as_deref();
        let thresholds_for = |obj: &Objective| -> (u8, u8, u8) {
            let Some(w) = wh else {
                return (100, 100, 100);
            };
            if obj.is_occupied_logistics_hub() {
                return (
                    w.tick_occupiedhub_minimum_global_supply_percentage_clamped(),
                    w.tick_occupiedhub_minimum_airframe_global_supply_percentage_clamped(),
                    w.tick_occupiedhub_minimum_fuel_supply_percentage_clamped(),
                );
            }
            let on_water = objective_airbase_on_water(lua, obj).unwrap_or(false);
            (
                w.tick_minimum_global_supply_percentage_for(&obj.kind, on_water),
                w.tick_minimum_airframe_global_supply_percentage_for(&obj.kind, on_water),
                w.tick_minimum_fuel_supply_percentage_for(&obj.kind, on_water),
            )
        };
        let bucket_pct = |oid: &ObjectiveId, obj: &Objective, airframes: bool| -> Option<u8> {
            equipment_bucket_supply_pct(
                obj,
                self.ephemeral.warehouse_dcs_equipment_names.get(oid),
                Some(export.as_ref()),
                resource_meta,
                airframes,
            )
        };
        let needs_bucket = |oid: &ObjectiveId, obj: &Objective, airframes: bool| -> bool {
            let (min_non_ac, min_ac, _) = thresholds_for(obj);
            let min = if airframes { min_ac } else { min_non_ac };
            bucket_pct(oid, obj, airframes).is_some_and(|pct| pct < min)
        };
        let needs_fuel = |obj: &Objective| -> bool {
            let (_, _, min_fuel) = thresholds_for(obj);
            obj.fuel < min_fuel
        };
        let mut transfers: Vec<Transfer> = vec![];
        for lid in &self.persisted.logistics_hubs {
            let logi = objective!(self, lid)?;
            if virtual_resupply_threatened_blocks(cfg, logi) {
                wh_diag(format_compact!(
                    "hub {} skipped (threatened blocks deliveries)",
                    logi.name
                ));
                continue;
            }
            let hub_destinations = || {
                logi.warehouse
                    .destination
                    .into_iter()
                    .filter_map(|oid| Some((oid, self.persisted.objectives.get(oid)?)))
                    .filter(|(_, obj)| logi.owner == obj.owner)
                    .filter(|(_, obj)| !virtual_resupply_threatened_blocks(cfg, obj))
                    .filter(|(oid, _)| !self.ephemeral.mobile_farp_underway.contains(oid))
            };
            let mut needed_non_ac: SmallVec<[Needed; 64]> = hub_destinations()
                .filter(|(oid, obj)| needs_bucket(oid, obj, false))
                .map(|(oid, obj)| Needed {
                    oid,
                    obj,
                    demanded: 0,
                    allocated: 0,
                })
                .collect();
            let mut needed_ac: SmallVec<[Needed; 64]> = hub_destinations()
                .filter(|(oid, obj)| needs_bucket(oid, obj, true))
                .map(|(oid, obj)| Needed {
                    oid,
                    obj,
                    demanded: 0,
                    allocated: 0,
                })
                .collect();
            for (oid, obj) in hub_destinations() {
                if needs_bucket(oid, obj, true) {
                    continue;
                }
                if !objective_is_carrier_logistics_dest(lua, self, obj) {
                    continue;
                }
                let (_, min_ac, _) = thresholds_for(obj);
                let on_water = objective_airbase_on_water(lua, obj).unwrap_or(false);
                let ship = objective_dcs_airbase_is_ship(lua, self, *oid);
                wh_diag(format_compact!(
                    "hub {} skip-ac {}: on_water={on_water} ship={ship} {}",
                    logi.name,
                    obj.name,
                    equipment_airframe_bucket_skip_reason(
                        obj,
                        self.ephemeral.warehouse_dcs_equipment_names.get(oid),
                        Some(export.as_ref()),
                        resource_meta,
                        min_ac,
                    ),
                ));
            }
            let mut needed_liquid: SmallVec<[Needed; 64]> = hub_destinations()
                .filter(|(_, obj)| needs_fuel(obj))
                .map(|(oid, obj)| Needed {
                    oid,
                    obj,
                    demanded: 0,
                    allocated: 0,
                })
                .collect();
            if needed_non_ac.is_empty() && needed_ac.is_empty() && needed_liquid.is_empty() {
                wh_diag(format_compact!(
                    "hub {} supply/fuel: all destinations at/above non-AC, A/C, and fuel gates (no outbound demand)",
                    logi.name
                ));
            } else {
                let mut eq_names = CompactString::new("");
                let mut push_eq = |airframes: bool, list: &[Needed]| {
                    let label = if airframes { "ac" } else { "nonAC" };
                    for n in list {
                        if !eq_names.is_empty() {
                            eq_names.push_str(", ");
                        }
                        if eq_names.len() > 200 {
                            eq_names.push_str("...");
                            return;
                        }
                        let pct = bucket_pct(n.oid, n.obj, airframes).unwrap_or(0);
                        eq_names.push_str(&format_compact!(
                            "{} {}={}%",
                            n.obj.name,
                            label,
                            pct
                        ));
                    }
                };
                push_eq(false, &needed_non_ac);
                push_eq(true, &needed_ac);
                let mut liq_names = CompactString::new("");
                for (i, n) in needed_liquid.iter().enumerate() {
                    if i > 0 {
                        liq_names.push_str(", ");
                    }
                    if i >= 8 {
                        liq_names.push_str("...");
                        break;
                    }
                    liq_names.push_str(&format_compact!("{} fuel={}%", n.obj.name, n.obj.fuel));
                }
                wh_diag(format_compact!(
                    "hub {} demand: nonAC_dests={} ac_dests={} [{}] liq_dests={} [{}]",
                    logi.name,
                    needed_non_ac.len(),
                    needed_ac.len(),
                    eq_names,
                    needed_liquid.len(),
                    liq_names
                ));
            }
            let transfers_before = transfers.len();
            macro_rules! schedule_transfers {
                ($typ:expr, $from:ident, $get:ident, $needed:ident, $reserved_fn:ident) => {
                    for (name, inv) in &logi.warehouse.$from {
                        if inv.stored == 0 {
                            continue;
                        }
                        $needed.sort_by(|n0, n1| {
                            let i0 = n0.obj.$get(name);
                            let i1 = n1.obj.$get(name);
                            i0.stored.cmp(&i1.stored)
                        });
                        let mut total_demanded = 0;
                        for n in &mut $needed {
                            let inv = n.obj.$get(name);
                            let reserved = self.$reserved_fn(*n.oid, name);
                            let demanded =
                                Db::dynamic_cargo_demand_room(inv.stored, inv.capacity, reserved);
                            total_demanded += demanded;
                            n.demanded = demanded;
                            n.allocated = 0;
                        }
                        let mut have = inv.stored;
                        let mut total_filled = 0;
                        while have > 0 && total_filled < total_demanded {
                            for n in &mut $needed {
                                if have == 0 {
                                    break;
                                }
                                let allocation = max(1, have >> 3);
                                let amount = min(allocation, n.demanded - n.allocated);
                                n.allocated += amount;
                                total_filled += amount;
                                have -= amount;
                            }
                        }
                        for n in &$needed {
                            if n.allocated > 0 {
                                let amount = scale_by_delivery_efficiency(
                                    n.allocated,
                                    virtual_resupply_delivery_efficiency_cached(
                                        &mut self.ephemeral.hub_delivery_efficiency,
                                        &self.ephemeral.cfg,
                                        logi,
                                        n.obj,
                                    ),
                                );
                                if amount == 0 {
                                    continue;
                                }
                                transfers.push(Transfer {
                                    source: *lid,
                                    target: *n.oid,
                                    amount,
                                    item: $typ(name.clone()),
                                })
                            }
                        }
                    }
                };
                ($typ:expr, $from:ident, $get:ident, $needed:ident, $reserved_fn:ident, $want_ac:expr) => {
                    for (name, inv) in &logi.warehouse.$from {
                        if inv.stored == 0 {
                            continue;
                        }
                        if equipment_is_airframe(name.as_str(), resource_meta) != $want_ac {
                            continue;
                        }
                        $needed.sort_by(|n0, n1| {
                            let i0 = n0.obj.$get(name);
                            let i1 = n1.obj.$get(name);
                            i0.stored.cmp(&i1.stored)
                        });
                        let mut total_demanded = 0;
                        for n in &mut $needed {
                            let inv = n.obj.$get(name);
                            let reserved = self.$reserved_fn(*n.oid, name);
                            let demanded = if equipment_autofill_allowed_by_owner_template(
                                Some(export.as_ref()),
                                n.obj,
                                name.as_str(),
                                resource_meta,
                            ) {
                                Db::dynamic_cargo_demand_room(inv.stored, inv.capacity, reserved)
                            } else {
                                0
                            };
                            total_demanded += demanded;
                            n.demanded = demanded;
                            n.allocated = 0;
                        }
                        let mut have = inv.stored;
                        let mut total_filled = 0;
                        while have > 0 && total_filled < total_demanded {
                            for n in &mut $needed {
                                if have == 0 {
                                    break;
                                }
                                let allocation = max(1, have >> 3);
                                let amount = min(allocation, n.demanded - n.allocated);
                                n.allocated += amount;
                                total_filled += amount;
                                have -= amount;
                            }
                        }
                        for n in &$needed {
                            if n.allocated > 0 {
                                let amount = scale_by_delivery_efficiency(
                                    n.allocated,
                                    virtual_resupply_delivery_efficiency_cached(
                                        &mut self.ephemeral.hub_delivery_efficiency,
                                        &self.ephemeral.cfg,
                                        logi,
                                        n.obj,
                                    ),
                                );
                                if amount == 0 {
                                    continue;
                                }
                                transfers.push(Transfer {
                                    source: *lid,
                                    target: *n.oid,
                                    amount,
                                    item: $typ(name.clone()),
                                })
                            }
                        }
                    }
                };
            }
            schedule_transfers!(
                TransferItem::Equipment,
                equipment,
                get_equipment,
                needed_non_ac,
                dynamic_cargo_equipment_reserved,
                false
            );
            schedule_transfers!(
                TransferItem::Equipment,
                equipment,
                get_equipment,
                needed_ac,
                dynamic_cargo_equipment_reserved,
                true
            );
            schedule_transfers!(
                TransferItem::Liquid,
                liquids,
                get_liquids,
                needed_liquid,
                dynamic_cargo_liquid_reserved
            );
            let hub_planned = transfers.len() - transfers_before;
            if hub_planned > 0 {
                wh_diag(format_compact!(
                    "hub {} scheduled {} outbound transfers",
                    logi.name,
                    hub_planned
                ));
            }
        }
        // Carrier supply-line audit (once per distribute tick).
        {
            for (oid, obj) in &self.persisted.objectives {
                if !objective_is_carrier_logistics_dest(lua, self, obj) {
                    continue;
                }
                let on_water = objective_airbase_on_water(lua, obj).unwrap_or(false);
                let ship = objective_dcs_airbase_is_ship(lua, self, *oid);
                let (supplier_name, in_dest) = match obj.warehouse.supplier {
                    Some(sid) => {
                        let name = self
                            .persisted
                            .objectives
                            .get(&sid)
                            .map(|h| h.name.as_str())
                            .unwrap_or("?");
                        let in_dest = self
                            .persisted
                            .objectives
                            .get(&sid)
                            .map(|h| h.warehouse.destination.contains(oid))
                            .unwrap_or(false);
                        (name, in_dest)
                    }
                    None => ("none", false),
                };
                let (_, min_ac, _) = thresholds_for(obj);
                wh_diag(format_compact!(
                    "carrier-link {}: on_water={on_water} ship={ship} detached={} supplier={supplier_name} in_dest={in_dest} {}",
                    obj.name,
                    obj.logistics_detached,
                    equipment_airframe_bucket_skip_reason(
                        obj,
                        self.ephemeral.warehouse_dcs_equipment_names.get(oid),
                        Some(export.as_ref()),
                        resource_meta,
                        min_ac,
                    ),
                ));
            }
        }
        for occ_id in self
            .persisted
            .logistics_hubs
            .into_iter()
            .copied()
            .collect::<Vec<_>>()
        {
            let (occ_owner, occ_pos, need_non_ac, need_ac, need_fuel) = {
                let occ = objective!(self, occ_id)?;
                if !occ.is_occupied_logistics_hub() {
                    continue;
                }
                if virtual_resupply_threatened_blocks(cfg, occ) {
                    continue;
                }
                (
                    occ.owner,
                    occ.zone.pos(),
                    needs_bucket(&occ_id, occ, false),
                    needs_bucket(&occ_id, occ, true),
                    needs_fuel(occ),
                )
            };
            if !need_non_ac && !need_ac && !need_fuel {
                continue;
            }
            let Some(supplier_id) = nearest_normal_logistics_hub(
                &self.persisted,
                occ_owner,
                occ_pos,
            ) else {
                continue;
            };
            if supplier_id == occ_id {
                continue;
            }
            let logi = objective!(self, supplier_id)?;
            if virtual_resupply_threatened_blocks(cfg, logi) {
                continue;
            }
            let occ = objective!(self, occ_id)?;
            let mut needed_non_ac: SmallVec<[Needed; 1]> = if need_non_ac {
                smallvec![Needed {
                    oid: &occ_id,
                    obj: occ,
                    demanded: 0,
                    allocated: 0,
                }]
            } else {
                smallvec![]
            };
            let mut needed_ac: SmallVec<[Needed; 1]> = if need_ac {
                smallvec![Needed {
                    oid: &occ_id,
                    obj: occ,
                    demanded: 0,
                    allocated: 0,
                }]
            } else {
                smallvec![]
            };
            let mut needed_liquid: SmallVec<[Needed; 1]> = if need_fuel {
                smallvec![Needed {
                    oid: &occ_id,
                    obj: occ,
                    demanded: 0,
                    allocated: 0,
                }]
            } else {
                smallvec![]
            };
            macro_rules! schedule_occupied_transfers {
                ($typ:expr, $from:ident, $get:ident, $needed:ident, $reserved_fn:ident) => {
                    for (name, inv) in &logi.warehouse.$from {
                        if inv.stored == 0 {
                            continue;
                        }
                        $needed.sort_by(|n0, n1| {
                            let i0 = n0.obj.$get(name);
                            let i1 = n1.obj.$get(name);
                            i0.stored.cmp(&i1.stored)
                        });
                        let mut total_demanded = 0;
                        for n in &mut $needed {
                            let inv = n.obj.$get(name);
                            let reserved = self.$reserved_fn(*n.oid, name);
                            let demanded =
                                Db::dynamic_cargo_demand_room(inv.stored, inv.capacity, reserved);
                            total_demanded += demanded;
                            n.demanded = demanded;
                            n.allocated = 0;
                        }
                        let mut have = inv.stored;
                        let mut total_filled = 0;
                        while have > 0 && total_filled < total_demanded {
                            for n in &mut $needed {
                                if have == 0 {
                                    break;
                                }
                                let allocation = max(1, have >> 3);
                                let amount = min(allocation, n.demanded - n.allocated);
                                n.allocated += amount;
                                total_filled += amount;
                                have -= amount;
                            }
                        }
                        for n in &$needed {
                            if n.allocated > 0 {
                                let amount = scale_by_delivery_efficiency(
                                    n.allocated,
                                    virtual_resupply_delivery_efficiency_cached(
                                        &mut self.ephemeral.hub_delivery_efficiency,
                                        &self.ephemeral.cfg,
                                        logi,
                                        n.obj,
                                    ),
                                );
                                if amount == 0 {
                                    continue;
                                }
                                transfers.push(Transfer {
                                    source: supplier_id,
                                    target: occ_id,
                                    amount,
                                    item: $typ(name.clone()),
                                })
                            }
                        }
                    }
                };
                ($typ:expr, $from:ident, $get:ident, $needed:ident, $reserved_fn:ident, $want_ac:expr) => {
                    for (name, inv) in &logi.warehouse.$from {
                        if inv.stored == 0 {
                            continue;
                        }
                        if equipment_is_airframe(name.as_str(), resource_meta) != $want_ac {
                            continue;
                        }
                        $needed.sort_by(|n0, n1| {
                            let i0 = n0.obj.$get(name);
                            let i1 = n1.obj.$get(name);
                            i0.stored.cmp(&i1.stored)
                        });
                        let mut total_demanded = 0;
                        for n in &mut $needed {
                            let inv = n.obj.$get(name);
                            let reserved = self.$reserved_fn(*n.oid, name);
                            let demanded = if equipment_autofill_allowed_by_owner_template(
                                Some(export.as_ref()),
                                n.obj,
                                name.as_str(),
                                resource_meta,
                            ) {
                                Db::dynamic_cargo_demand_room(inv.stored, inv.capacity, reserved)
                            } else {
                                0
                            };
                            total_demanded += demanded;
                            n.demanded = demanded;
                            n.allocated = 0;
                        }
                        let mut have = inv.stored;
                        let mut total_filled = 0;
                        while have > 0 && total_filled < total_demanded {
                            for n in &mut $needed {
                                if have == 0 {
                                    break;
                                }
                                let allocation = max(1, have >> 3);
                                let amount = min(allocation, n.demanded - n.allocated);
                                n.allocated += amount;
                                total_filled += amount;
                                have -= amount;
                            }
                        }
                        for n in &$needed {
                            if n.allocated > 0 {
                                let amount = scale_by_delivery_efficiency(
                                    n.allocated,
                                    virtual_resupply_delivery_efficiency_cached(
                                        &mut self.ephemeral.hub_delivery_efficiency,
                                        &self.ephemeral.cfg,
                                        logi,
                                        n.obj,
                                    ),
                                );
                                if amount == 0 {
                                    continue;
                                }
                                transfers.push(Transfer {
                                    source: supplier_id,
                                    target: occ_id,
                                    amount,
                                    item: $typ(name.clone()),
                                })
                            }
                        }
                    }
                };
            }
            schedule_occupied_transfers!(
                TransferItem::Equipment,
                equipment,
                get_equipment,
                needed_non_ac,
                dynamic_cargo_equipment_reserved,
                false
            );
            schedule_occupied_transfers!(
                TransferItem::Equipment,
                equipment,
                get_equipment,
                needed_ac,
                dynamic_cargo_equipment_reserved,
                true
            );
            schedule_occupied_transfers!(
                TransferItem::Liquid,
                liquids,
                get_liquids,
                needed_liquid,
                dynamic_cargo_liquid_reserved
            );
        }
        wh_diag(format_compact!(
            "hub distribute total planned transfers={}",
            transfers.len()
        ));
        Ok(transfers)
    }

    fn balance_logistics_hubs(&mut self) -> Result<()> {
        // Virtual resupply: no domestic OLO↔OLO equalization (only hub→base / hub→captured).
        if self.ephemeral.cfg.virtual_resupply {
            return Ok(());
        }
        struct Needed<'a> {
            oid: &'a ObjectiveId,
            obj: &'a Objective,
            had: u32,
            have: u32,
        }
        for side in Side::ALL {
            let mut transfers: Vec<Transfer> = vec![];
            let cfg = &self.ephemeral.cfg;
            macro_rules! schedule_transfers {
                ($typ:expr, $from:ident, $get:ident) => {{
                    let mut needed: SmallVec<[Needed; 16]> = self
                        .persisted
                        .logistics_hubs
                        .into_iter()
                        .filter_map(|lid| {
                            let obj = &self.persisted.objectives[lid];
                            if obj.owner != side
                                || obj.is_occupied_logistics_hub()
                                || virtual_resupply_threatened_blocks(cfg, obj)
                            {
                                None
                            } else {
                                Some(Needed {
                                    oid: lid,
                                    obj,
                                    had: 0,
                                    have: 0,
                                })
                            }
                        })
                        .collect();
                    if needed.len() < 2 {
                        continue;
                    }
                    let items = needed[0].obj.warehouse.$from.clone();
                    for (name, _) in &items {
                        let mean = {
                            let sum: u32 = needed
                                .iter_mut()
                                .map(|n| {
                                    n.have = n.obj.$get(name).stored;
                                    n.had = n.have;
                                    n.had
                                })
                                .sum();
                            sum / needed.len() as u32
                        };
                        if mean >> 2 == 0 {
                            continue;
                        }
                        needed.sort_by(|n0, n1| n0.had.cmp(&n1.had));
                        let mut take = needed.len() - 1;
                        for i in 0..needed.len() {
                            if needed[i].have + 1 >= mean {
                                break;
                            }
                            while needed[i].have + 1 < mean {
                                while take > i && needed[take].have <= mean {
                                    take -= 1;
                                }
                                if take == i {
                                    break;
                                }
                                let need = mean - needed[i].have;
                                let available = needed[take].have - mean;
                                let xfer = min(need, available);
                                needed[i].have += xfer;
                                needed[take].have -= xfer;
                                transfers.push(Transfer {
                                    source: *needed[take].oid,
                                    target: *needed[i].oid,
                                    amount: xfer,
                                    item: $typ(name.clone()),
                                });
                            }
                        }
                    }
                }};
            }
            schedule_transfers!(TransferItem::Equipment, equipment, get_equipment);
            schedule_transfers!(TransferItem::Liquid, liquids, get_liquids);
            if !transfers.is_empty() {
                wh_diag(format_compact!(
                    "balance hubs side={side:?}: executing {} transfers",
                    transfers.len()
                ));
            }
            for tr in transfers.drain(..) {
                self.execute_transfer(&tr)
                    .with_context(|| format_compact!("executing transfer {:?}", tr))?
            }
            self.ephemeral.dirty();
        }
        self.update_supply_status()?;
        Ok(())
    }

    pub(crate) fn update_supply_status(&mut self) -> Result<()> {
        let export = Arc::clone(&self.ephemeral.fowl_miz_export);
        let resource_meta = self.ephemeral.warehouse_resource_meta.clone();
        let resource_meta = resource_meta.as_deref();
        for (id, obj) in self.persisted.objectives.iter_mut_cow() {
            let current_supply = obj.supply;
            let current_fuel = obj.fuel;
            let dcs_tracked = self.ephemeral.warehouse_dcs_equipment_names.get(id);
            let mut n = 0;
            let mut sum: u32 = 0;
            for (name, inv) in &obj.warehouse.equipment {
                if !equipment_counts_toward_displayed_supply(
                    name.as_str(),
                    inv,
                    dcs_tracked,
                    Some(export.as_ref()),
                    obj,
                    resource_meta,
                ) {
                    continue;
                }
                if let Some(pct) = inv.percent() {
                    sum += pct as u32;
                    n += 1;
                }
            }
            obj.supply = if n == 0 { 0 } else { (sum / n) as u8 };
            let mut fuel_stored: u64 = 0;
            let mut fuel_capacity: u64 = 0;
            for (_, inv) in &obj.warehouse.liquids {
                if inv.capacity == 0 {
                    continue;
                }
                fuel_stored += u64::from(inv.stored);
                fuel_capacity += u64::from(inv.capacity);
            }
            obj.fuel = if fuel_capacity == 0 {
                0
            } else {
                min(100, (fuel_stored * 100 / fuel_capacity) as u32) as u8
            };
            if current_supply != obj.supply || current_fuel != obj.fuel {
                wh_diag(format_compact!(
                    "status {} ({:?}): supply {}->{}% fuel {}->{}% (eq_rows={n})",
                    obj.name,
                    obj.kind,
                    current_supply,
                    obj.supply,
                    current_fuel,
                    obj.fuel
                ));
                self.ephemeral.stat(Stat::ObjectiveSupply {
                    id: obj.id,
                    supply: obj.supply,
                    fuel: obj.fuel,
                });
            }
        }
        self.ephemeral.dirty();
        Ok(())
    }

    pub fn sync_warehouse_to_objective<'lua>(
        &mut self,
        lua: MizLua<'lua>,
        oid: ObjectiveId,
    ) -> Result<(&mut Objective, warehouse::Warehouse<'lua>)> {
        self.sync_warehouse_to_objective_keep_snapshot(lua, oid, &mut None)
    }

    /// `keep` is set only on the pure-read path (no DCS writes after the read), so the
    /// caller may feed it to `sync_objective_to_warehouse_with` within the same call.
    fn sync_warehouse_to_objective_keep_snapshot<'lua>(
        &mut self,
        lua: MizLua<'lua>,
        oid: ObjectiveId,
        keep: &mut Option<WarehouseSnapshot>,
    ) -> Result<(&mut Objective, warehouse::Warehouse<'lua>)> {
        *keep = None;
        if matches!(objective!(self, oid)?.kind, ObjectiveKind::Production) {
            debug!(
                "warehouse sync skipped for production objective {}",
                objective!(self, oid)?.name
            );
            return Err(WarehouseSyncSkipped.into());
        }
        let obj_name = objective!(self, oid)?.name.clone();
        let owner = objective!(self, oid)?.owner;
        let on_water = objective_airbase_on_water(lua, objective!(self, oid)?)?;
        let airbase_oid = self
            .ephemeral
            .airbase_by_oid
            .get(&oid)
            .ok_or_else(|| anyhow!("no logistics for objective {}", obj_name))?
            .clone();
        let warehouse = Airbase::get_instance(lua, &airbase_oid)
            .context("getting airbase")?
            .get_warehouse()
            .context("getting warehouse")?;
        let resource_meta = self
            .warehouse_resource_meta_cache(lua)
            .context("warehouse resource meta for DCS hydrate")?;
        let export = Arc::clone(&self.ephemeral.fowl_miz_export);
        let whcfg = self.ephemeral.cfg.warehouse.as_ref();
        let production = self
            .ephemeral
            .production_by_side
            .get(&owner)
            .map(Arc::clone);
        let skip_dep_hydrate = self.dep_farp_skip_dcs_hydrate(oid);
        let block_sync_from_refill = {
            let obj = objective!(self, oid)?;
            virtual_resupply_threatened_blocks(&self.ephemeral.cfg, obj)
        };
        let obj = objective_mut!(self, oid)?;
        let (prev_equipment, prev_liquids) = if block_sync_from_refill {
            (snapshot_equipment_stored(obj), snapshot_liquid_stored(obj))
        } else {
            (FxHashMap::default(), smallvec![])
        };
        canonicalize_virtual_equipment_keys(obj, resource_meta.as_ref());
        if objective_is_ground_dep_farp_export(export.as_ref(), obj) {
            let keep_virtual = skip_dep_hydrate || dep_farp_has_persisted_virtual_stock(obj);
            // `reconcile_dcs_warehouse_to_virtual` may write to DCS; snapshot is taken AFTER.
            reconcile_dcs_warehouse_to_virtual(
                lua,
                obj,
                &warehouse,
                Some(resource_meta.as_ref()),
            )
                .context("pruning ground DEP FARP DCS warehouse to virtual stock")?;
            let snapshot = read_warehouse_snapshot(&warehouse)
                .context("warehouse snapshot for ground DEP FARP SyncFrom")?;
            if !keep_virtual {
                self.ephemeral.dep_farp_authoritative_until.remove(&oid);
                sync_warehouse_to_obj(obj, &warehouse, true, &snapshot)
                    .context("syncing ground DEP FARP warehouse from DCS (tracked rows only)")?;
            }
            if block_sync_from_refill {
                clamp_threatened_sync_from_refill(obj, &prev_equipment, &prev_liquids);
            }
            canonicalize_virtual_equipment_keys(obj, resource_meta.as_ref());
            record_objective_dcs_equipment_names_from_snapshot(
                &mut self.ephemeral,
                oid,
                &snapshot,
            );
            if self.ephemeral.cfg.dynamic_cargo_delivery.enabled
                && Db::clamp_dynamic_cargo_checkout_obj(
                    obj,
                    oid,
                    &self.persisted.dynamic_cargo_crates,
                    self.ephemeral.fowl_miz_export.as_ref(),
                )
            {
                self.ephemeral.dirty();
            }
            return Ok((obj, warehouse));
        }
        let is_logistics_hub = matches!(obj.kind, ObjectiveKind::Logistics);
        let liquids_tons = objective_liquids_stored_as_tons(export.as_ref(), obj);
        // SyncFrom is pure reads; one snapshot serves sync-from + discover + hydrate + record.
        let snapshot = read_warehouse_snapshot(&warehouse)
            .context("warehouse snapshot for SyncFrom")?;
        sync_warehouse_to_obj(obj, &warehouse, liquids_tons, &snapshot)
            .context("syncing warehouse to objective")?;
        discover_dcs_warehouse_into_obj(
            obj,
            &warehouse,
            export.as_ref(),
            resource_meta.as_ref(),
            whcfg,
            production.as_deref(),
            on_water,
            &snapshot,
        )
        .context("hydrating virtual warehouse from DCS inventory")?;
        // Production-key hydrate is OLO-only (FARP/helipad Inventory gaps). On OAB/OFO/FARP
        // it invented airframe demand and skewed Supply %.
        if is_logistics_hub {
            if let Some(prod) = production.as_deref() {
                hydrate_production_keys_from_dcs(
                    obj,
                    &warehouse,
                    export.as_ref(),
                    resource_meta.as_ref(),
                    whcfg,
                    prod,
                    on_water,
                    &snapshot,
                )
                .context("hydrating production keys from DCS get_item_count")?;
            }
        }
        if block_sync_from_refill {
            clamp_threatened_sync_from_refill(obj, &prev_equipment, &prev_liquids);
        }
        reconcile_objective_stock_aircraft_capacity_to_dcs(
            obj,
            export.as_ref(),
            resource_meta.as_ref(),
        );
        if !is_logistics_hub {
            clamp_non_olo_airframe_rows_to_export(
                obj,
                export.as_ref(),
                resource_meta.as_ref(),
            );
        }
        raise_out_of_profile_weapon_capacity_to_stored(
            obj,
            export.as_ref(),
            resource_meta.as_ref(),
        );
        canonicalize_virtual_equipment_keys(obj, resource_meta.as_ref());
        record_objective_dcs_equipment_names_from_snapshot(
            &mut self.ephemeral,
            oid,
            &snapshot,
        );
        if is_logistics_hub {
            if let Some(prod) = production.as_deref() {
                mark_production_equipment_dcs_tracked(&mut self.ephemeral, oid, prod);
            }
        }
        if self.ephemeral.cfg.dynamic_cargo_delivery.enabled
            && Db::clamp_dynamic_cargo_checkout_obj(
                obj,
                oid,
                &self.persisted.dynamic_cargo_crates,
                self.ephemeral.fowl_miz_export.as_ref(),
            )
        {
            self.ephemeral.dirty();
        }
        *keep = Some(snapshot);
        Ok((obj, warehouse))
    }

    /// `use_transfer_credits`: logistics tick only. Load / capture / DEP restore push full virtual.
    pub fn sync_objective_to_warehouse<'lua>(
        &mut self,
        lua: MizLua<'lua>,
        oid: ObjectiveId,
        use_transfer_credits: bool,
    ) -> Result<(&mut Objective, warehouse::Warehouse<'lua>)> {
        self.sync_objective_to_warehouse_with(lua, oid, use_transfer_credits, None)
    }

    /// `reuse`: snapshot from a pure-read SyncFrom in the same call; read fresh when `None`.
    fn sync_objective_to_warehouse_with<'lua>(
        &mut self,
        lua: MizLua<'lua>,
        oid: ObjectiveId,
        use_transfer_credits: bool,
        reuse: Option<WarehouseSnapshot>,
    ) -> Result<(&mut Objective, warehouse::Warehouse<'lua>)> {
        let resource_meta = self
            .warehouse_resource_meta_cache(lua)
            .context("warehouse resource meta for prune")?;
        let (checkout_eq, checkout_liq) = if self.ephemeral.cfg.dynamic_cargo_delivery.enabled {
            self.dynamic_cargo_open_checkout_reserved(oid)
        } else {
            (FxHashMap::default(), FxHashMap::default())
        };
        let obj = objective_mut!(self, oid)?;
        if matches!(obj.kind, ObjectiveKind::Production) {
            debug!(
                "warehouse sync skipped for production objective {}",
                obj.name
            );
            return Err(WarehouseSyncSkipped.into());
        }
        let airbase = self
            .ephemeral
            .airbase_by_oid
            .get(&oid)
            .ok_or_else(|| anyhow!("no logistics for objective {}", obj.name))?
            .clone();
        let warehouse = Airbase::get_instance(lua, &airbase)
            .context("getting airbase")?
            .get_warehouse()
            .context("getting warehouse")?;
        let owner = obj.owner;
        let export = Arc::clone(&self.ephemeral.fowl_miz_export);
        // One snapshot serves prune + sync_obj_to_warehouse; refresh only if prune mutated DCS.
        let mut snapshot = match reuse {
            Some(s) => {
                wh_stats_snapshot_reused();
                s
            }
            None => read_warehouse_snapshot(&warehouse)
                .context("warehouse snapshot for SyncTo prune")?,
        };
        let prune_mutated = prune_disallowed_dcs_weapon_stock(
            lua,
            &warehouse,
            export.as_ref(),
            owner,
            resource_meta.as_ref(),
            &snapshot,
        )?;
        if prune_mutated {
            snapshot = read_warehouse_snapshot(&warehouse)
                .context("warehouse snapshot for SyncTo after prune")?;
        }
        let liquids_tons = objective_liquids_stored_as_tons(export.as_ref(), obj);
        let ground_dep = objective_is_ground_dep_farp_export(export.as_ref(), obj);
        let _ = obj;
        {
            let Db {
                persisted,
                ephemeral,
                ..
            } = self;
            let obj = persisted
                .objectives
                .get_mut_cow(&oid)
                .ok_or_else(|| anyhow!("no such objective {oid:?}"))?;
            let credits = if use_transfer_credits {
                Some((
                    &mut ephemeral.sync_to_equipment_credit,
                    &mut ephemeral.sync_to_liquid_credit,
                ))
            } else {
                None
            };
            sync_obj_to_warehouse(
                oid,
                obj,
                &warehouse,
                liquids_tons,
                credits,
                &checkout_eq,
                &checkout_liq,
                &snapshot,
            )
            .context("syncing warehouse to objective")?;
            if ground_dep {
                reconcile_dcs_warehouse_to_virtual(
                    lua,
                    obj,
                    &warehouse,
                    Some(resource_meta.as_ref()),
                )
                .context("pruning ground DEP FARP DCS warehouse after virtual push")?;
            }
        }
        Ok((objective_mut!(self, oid)?, warehouse))
    }

    /// OAB/OFO/OLO capture: rebuild ME `weapons`, prune opponent ordnance, establish full virtual profile in DCS.
    fn push_capture_warehouse_to_dcs(
        &mut self,
        lua: MizLua,
        oid: ObjectiveId,
        name: &str,
        new_owner: Side,
    ) -> Result<()> {
        let resource_meta = self
            .warehouse_resource_meta_cache(lua)
            .context("warehouse resource meta for capture DCS push")?;
        let export = self.ephemeral.fowl_miz_export.as_ref();
        let airbase = self
            .ephemeral
            .airbase_by_oid
            .get(&oid)
            .ok_or_else(|| anyhow!("no airbase for capture warehouse push {name}"))?;
        let airbase_inst = Airbase::get_instance(lua, airbase).context("getting airbase")?;
        let ab_id = airbase_inst
            .get_id()
            .context("airbase id for capture ME weapon rows")?
            .inner();
        let warehouse = airbase_inst
            .get_warehouse()
            .context("getting warehouse")?;
        let obj = objective_mut!(self, oid)?;
        match rebuild_me_warehouse_weapons_from_virtual(
            lua,
            ab_id,
            obj,
            resource_meta.as_ref(),
        ) {
            Ok(n) if n > 0 => info!(
                "capture {name}: rebuilt {n} ME weapon row(s) for {new_owner:?} export stock"
            ),
            Ok(_) => {}
            Err(e) => warn!("capture {name}: ME weapon rebuild {e:?}"),
        }
        let prune_snapshot = read_warehouse_snapshot(&warehouse)
            .context("warehouse snapshot for capture DCS push")?;
        prune_disallowed_dcs_weapon_stock(
            lua,
            &warehouse,
            export,
            new_owner,
            resource_meta.as_ref(),
            &prune_snapshot,
        )?;
        let obj = objective_mut!(self, oid)?;
        let liquids_tons = objective_liquids_stored_as_tons(export, obj);
        apply_virtual_warehouse_to_dcs(
            lua,
            obj,
            &warehouse,
            liquids_tons,
            true,
            Some(resource_meta.as_ref()),
        )
        .context("establish DCS warehouse after capture")?;
        let post = read_warehouse_snapshot(&warehouse)
            .context("warehouse snapshot after capture establish")?;
        let mut weapon_rows = 0usize;
        let mut aircraft_rows = 0usize;
        for qty in post.weapons.values() {
            if *qty > 0 {
                weapon_rows += 1;
            }
        }
        for qty in post.aircraft.values() {
            if *qty > 0 {
                aircraft_rows += 1;
            }
        }
        info!(
            "capture {name}: DCS established {} equipment row(s) \
             ({weapon_rows} weapons, {aircraft_rows} aircraft)",
            weapon_rows + aircraft_rows
        );
        let dcs_names = collect_dcs_warehouse_equipment_names(&warehouse)
            .context("collect DCS equipment names after capture")?;
        rematch_virtual_equipment_to_dcs_names(obj, &dcs_names, resource_meta.as_ref());
        canonicalize_virtual_equipment_keys(obj, resource_meta.as_ref());
        let mut tracked = dcs_names;
        for (eq_name, inv) in &obj.warehouse.equipment {
            if inv.capacity > 0 {
                tracked.insert(eq_name.clone());
            }
        }
        self.ephemeral
            .warehouse_dcs_equipment_names
            .insert(oid, tracked);
        self.ephemeral.dirty();
        Ok(())
    }

    /// Drop DCS rows not in virtual, then set all virtual rows (opposite-owner debug / capture-style).
    fn replace_dcs_warehouse_from_virtual<'lua>(
        &mut self,
        lua: MizLua<'lua>,
        oid: ObjectiveId,
    ) -> Result<()> {
        let resource_meta = self
            .warehouse_resource_meta_cache(lua)
            .context("warehouse resource meta for opposite replace")?;
        let obj = objective_mut!(self, oid)?;
        if matches!(obj.kind, ObjectiveKind::Production) {
            return Ok(());
        }
        let airbase = self
            .ephemeral
            .airbase_by_oid
            .get(&oid)
            .ok_or_else(|| anyhow!("no logistics for objective {}", obj.name))?;
        let airbase_inst = Airbase::get_instance(lua, airbase).context("getting airbase")?;
        let ab_id = airbase_inst
            .get_id()
            .context("airbase id for ME weapon rows")?
            .inner();
        let warehouse = airbase_inst
            .get_warehouse()
            .context("getting warehouse")?;
        let owner = obj.owner;
        let export = self.ephemeral.fowl_miz_export.as_ref();
        // ROAD FOB / Invisible FARP: additive ensure_me leaves owner leftover weapons and
        // misses most opposite rows (eq_rows ~20–70). Rebuild ME weapons from virtual.
        let rebuilt = rebuild_me_warehouse_weapons_from_virtual(
            lua,
            ab_id,
            obj,
            resource_meta.as_ref(),
        )?;
        if rebuilt > 0 {
            info!(
                "ME warehouse weapons: rebuilt {rebuilt} row(s) for {:?} (opposite/export stock)",
                obj.name
            );
        }
        let prune_snapshot = read_warehouse_snapshot(&warehouse)
            .context("warehouse snapshot for replace_dcs prune")?;
        prune_disallowed_dcs_weapon_stock(
            lua,
            &warehouse,
            export,
            owner,
            resource_meta.as_ref(),
            &prune_snapshot,
        )?;
        let liquids_tons = objective_liquids_stored_as_tons(export, obj);
        apply_virtual_warehouse_to_dcs(
            lua,
            obj,
            &warehouse,
            liquids_tons,
            true,
            Some(resource_meta.as_ref()),
        )
            .context("replace DCS warehouse from virtual")?;
        let dcs_names = collect_dcs_warehouse_equipment_names(&warehouse)
            .context("collect DCS equipment names after opposite replace")?;
        rematch_virtual_equipment_to_dcs_names(obj, &dcs_names, resource_meta.as_ref());
        canonicalize_virtual_equipment_keys(obj, resource_meta.as_ref());
        self.ephemeral
            .warehouse_dcs_equipment_names
            .insert(oid, dcs_names);
        Ok(())
    }

    pub fn transfer_supplies(
        &mut self,
        lua: MizLua,
        from: ObjectiveId,
        to: ObjectiveId,
    ) -> Result<()> {
        if from == to {
            bail!("you can't transfer supplies to the same objective")
        }
        let whcfg = match self.ephemeral.cfg.warehouse.as_ref() {
            Some(whcfg) => whcfg,
            None => return Ok(()),
        };
        let size = whcfg.supply_transfer_size as f32 / 100.;
        let side = objective!(self, from)?.owner;
        if side != objective!(self, to)?.owner {
            bail!("can't transfer supply from an enemy objective")
        }
        let mut transfers: SmallVec<[Transfer; 128]> = smallvec![];
        let (_, from_wh) = self
            .sync_warehouse_to_objective(lua, from)
            .context("syncing from objective")?;
        let (_, to_wh) = self
            .sync_warehouse_to_objective(lua, to)
            .context("syncing to objective")?;
        let from_obj = objective!(self, from)?;
        let to_obj = objective!(self, to)?;
        macro_rules! compute {
            ($src:ident, $typ:ident, $reserved_fn:ident) => {
                for (name, inv) in &from_obj.warehouse.$src {
                    if inv.stored > 0 {
                        let needed = match to_obj.warehouse.$src.get(name) {
                            None => 0,
                            Some(inv) => {
                                let reserved = self.$reserved_fn(to, name);
                                Db::dynamic_cargo_demand_room(inv.stored, inv.capacity, reserved)
                            }
                        };
                        let amount = min(needed, max(1, (inv.stored as f32 * size) as u32));
                        transfers.push(Transfer {
                            amount,
                            source: from,
                            target: to,
                            item: TransferItem::$typ(name.clone()),
                        });
                    }
                }
            };
        }
        compute!(equipment, Equipment, dynamic_cargo_equipment_reserved);
        compute!(liquids, Liquid, dynamic_cargo_liquid_reserved);
        for tr in transfers {
            self.execute_transfer(&tr)?
        }
        let export = Arc::clone(&self.ephemeral.fowl_miz_export);
        let from_tons = objective_liquids_stored_as_tons(export.as_ref(), objective!(self, from)?);
        let to_tons = objective_liquids_stored_as_tons(export.as_ref(), objective!(self, to)?);
        let (from_eq, from_liq) = if self.ephemeral.cfg.dynamic_cargo_delivery.enabled {
            self.dynamic_cargo_open_checkout_reserved(from)
        } else {
            (FxHashMap::default(), FxHashMap::default())
        };
        let (to_eq, to_liq) = if self.ephemeral.cfg.dynamic_cargo_delivery.enabled {
            self.dynamic_cargo_open_checkout_reserved(to)
        } else {
            (FxHashMap::default(), FxHashMap::default())
        };
        let from_snapshot = read_warehouse_snapshot(&from_wh)
            .context("warehouse snapshot for transfer_supplies from")?;
        let to_snapshot = read_warehouse_snapshot(&to_wh)
            .context("warehouse snapshot for transfer_supplies to")?;
        {
            let Db {
                persisted,
                ephemeral,
                ..
            } = self;
            sync_obj_to_warehouse(
                from,
                persisted
                    .objectives
                    .get_mut_cow(&from)
                    .ok_or_else(|| anyhow!("no such objective {from:?}"))?,
                &from_wh,
                from_tons,
                Some((
                    &mut ephemeral.sync_to_equipment_credit,
                    &mut ephemeral.sync_to_liquid_credit,
                )),
                &from_eq,
                &from_liq,
                &from_snapshot,
            )?;
            sync_obj_to_warehouse(
                to,
                persisted
                    .objectives
                    .get_mut_cow(&to)
                    .ok_or_else(|| anyhow!("no such objective {to:?}"))?,
                &to_wh,
                to_tons,
                Some((
                    &mut ephemeral.sync_to_equipment_credit,
                    &mut ephemeral.sync_to_liquid_credit,
                )),
                &to_eq,
                &to_liq,
                &to_snapshot,
            )?;
        }
        self.update_supply_status()
            .context("updating supply status")?;
        Ok(())
    }

    pub fn admin_reduce_inventory(
        &mut self,
        lua: MizLua,
        oid: ObjectiveId,
        amount: u8,
    ) -> Result<()> {
        if amount > 100 {
            bail!("enter a percentage")
        }
        let percent = amount as f32 / 100.;
        let production = match self
            .ephemeral
            .production_by_side
            .get(&objective!(self, oid)?.owner)
        {
            Some(p) => Arc::clone(p),
            None => return Ok(()),
        };
        let liquids_tons = objective_liquids_stored_as_tons(
            self.ephemeral.fowl_miz_export.as_ref(),
            objective!(self, oid)?,
        );
        let (obj, warehouse) = self
            .sync_warehouse_to_objective(lua, oid)
            .with_context(|| format_compact!("syncing warehouses to {oid}"))?;
        for name in production.equipment.keys() {
            if let Some(inv) = obj.warehouse.equipment.get_mut_cow(name) {
                inv.reduce(percent);
            }
        }
        for liq in production.liquids.keys() {
            if let Some(inv) = obj.warehouse.liquids.get_mut_cow(&liq) {
                inv.reduce(percent);
            }
        }
        let snapshot = read_warehouse_snapshot(&warehouse)
            .context("warehouse snapshot for admin_reduce_inventory SyncTo")?;
        sync_obj_to_warehouse(
            oid,
            obj,
            &warehouse,
            liquids_tons,
            None,
            &FxHashMap::default(),
            &FxHashMap::default(),
            &snapshot,
        )
            .context("syncing from warehouse")?;
        self.update_supply_status()
            .context("updating supply status")?;
        self.ephemeral.dirty();
        Ok(())
    }

    pub fn admin_log_inventory(
        &mut self,
        lua: MizLua,
        kind: WarehouseKind,
        oid: ObjectiveId,
    ) -> Result<()> {
        use std::fmt::Write;
        match kind {
            WarehouseKind::DCS => {
                let abid = self
                    .ephemeral
                    .airbase_by_oid
                    .get(&oid)
                    .ok_or_else(|| anyhow!("no airbase for {oid}"))?;
                let wh = Airbase::get_instance(lua, &abid)
                    .context("getting airbase")?
                    .get_warehouse()
                    .context("getting warehouse")?;
                let map =
                    warehouse::Warehouse::get_resource_map(lua).context("getting resource map")?;
                let mut msg = CompactString::new("");
                map.for_each(|name, _| {
                    let qty = wh
                        .get_item_count(name.clone())
                        .with_context(|| format_compact!("getting {name} count from warehouse"))?;
                    if qty > 0 {
                        write!(msg, "{name}, {qty}\n")?
                    }
                    Ok(())
                })?;
                for name in LiquidType::ALL {
                    let qty = wh.get_liquid_amount(name).with_context(|| {
                        format_compact!("getting liquid {:?} from warehouse", name)
                    })?;
                    if qty > 0 {
                        write!(msg, "{:?}, {qty}\n", name)?
                    }
                }
                warn!("{msg}")
            }
            WarehouseKind::Objective => {
                let obj = objective!(self, oid)?;
                let mut msg = CompactString::new("");
                for (name, inv) in &obj.warehouse.equipment {
                    write!(msg, "{name}, {}/{}\n", inv.stored, inv.capacity)?
                }
                for (name, inv) in &obj.warehouse.liquids {
                    write!(msg, "{:?}, {}/{}\n", name, inv.stored, inv.capacity)?
                }
                warn!("{msg}")
            }
        }
        Ok(())
    }
}
