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
    ai_air::HubSlotKind,
    cargo::Cargo,
    discord_map::DiscordMapRuntime,
    group::{DeployKind, SpawnedGroup, SpawnedUnit},
    logistics::LogiStage,
    front_line::FrontLine,
    markup::ObjectiveMarkup,
    objective::{Objective, Zone},
    persisted::Persisted,
};
use crate::{
    bg::Task,
    maybe,
    msgq::MsgQ,
    shots::ShotDb,
    spawnctx::{Despawn, SpawnCtx, Spawned, DESPAWN_COMBAT_RETRY, despawn_defer_combat},
};
use anyhow::{Context, Result, anyhow, bail};
use bfprotocols::{
    cfg::{
        ActionKind, AiPlaneCfg, AwacsCfg, BomberCfg, Cfg, Crate, Deployable, DeployableCfg,
        DeployableKind, DeployableObjective, DroneCfg, Troop, UnitTag, Vehicle, VictoryCondition,
        WarehouseConfig,
    },
    db::{
        group::{GroupId, UnitId},
        objective::ObjectiveId,
    },
    fowl_miz_export::FowlMizExport,
    perf::PerfInner,
    stats::Stat,
};
use chrono::prelude::*;
use compact_str::{CompactString, format_compact};

/// Top-right panel time for the exhausted dashboard-join notice.
const WEB_LINK_PANEL_SECS: i64 = 30;
use dcso3::{
    MizLua, Position3, String, Vector2,
    airbase::ClassAirbase,
    centroid2d,
    coalition::Side,
    controller::{Command, MissionPoint},
    env::miz::{self, GroupKind, Miz, MizIndex},
    group::{ClassGroup, Group},
    net::{SlotId, Ucid},
    object::{DcsObject, DcsOid},
    perf::record_perf,
    static_object::ClassStatic,
    trigger::MarkId,
    unit::{ClassUnit, Unit},
    warehouse::LiquidType,
};
use fxhash::{FxBuildHasher, FxHashMap, FxHashSet};
use indexmap::{IndexMap, IndexSet};
use log::{error, info, warn};
use mlua::prelude::*;
use smallvec::{SmallVec, smallvec};
use std::{
    cmp::max,
    collections::{BTreeMap, VecDeque, hash_map::Entry},
    mem,
    sync::Arc,
};
use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone)]
pub struct SlotInfo {
    pub unit_name: String,
    pub typ: Vehicle,
    pub objective: ObjectiveId,
    pub ground_start: bool,
    pub miz_gid: miz::GroupId,
    pub side: Side,
}

#[derive(Debug, Clone, Default)]
pub(super) struct DeployableIndex {
    pub(super) deployables_by_name: FxHashMap<String, Deployable>,
    pub(super) deployables_by_crates: FxHashMap<String, String>,
    pub(super) deployables_by_repair: FxHashMap<String, String>,
    pub(super) crates_by_name: FxHashMap<String, Crate>,
    pub(super) squads_by_name: FxHashMap<String, Troop>,
    /// CFG `pad_templates` order (first free → first deploy).
    pub(super) pad_templates: FxHashMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct WarehouseResourceMeta {
    pub quad: Option<[i32; 4]>,
    pub is_aircraft: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Equipment {
    pub(super) production: u32,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Production {
    pub(super) equipment: FxHashMap<String, Equipment>,
    pub(super) liquids: FxHashMap<LiquidType, u32>,
}

#[derive(Debug)]
pub struct Ephemeral {
    pub(super) dirty: bool,
    pub cfg: Arc<Cfg>,
    pub(super) miz_idx: MizIndex,
    /// From `<sortie>_fowl_export.json` (FowlTools); weapon `wsType` allowlists for logistics filtering.
    pub(crate) fowl_miz_export: Arc<FowlMizExport>,
    pub(super) to_bg: Option<UnboundedSender<Task>>,
    pub(super) players_by_slot: IndexMap<SlotId, Ucid, FxBuildHasher>,
    pub(super) cargo: FxHashMap<SlotId, Cargo>,
    pub(super) deployable_idx: FxHashMap<Side, Arc<DeployableIndex>>,
    pub(super) group_marks: FxHashMap<GroupId, MarkId>,
    objective_markup: FxHashMap<ObjectiveId, ObjectiveMarkup>,
    pub(super) object_id_by_uid: FxHashMap<UnitId, DcsOid<ClassUnit>>,
    pub(super) uid_by_object_id: FxHashMap<DcsOid<ClassUnit>, UnitId>,
    pub(super) object_id_by_slot: FxHashMap<SlotId, DcsOid<ClassUnit>>,
    pub(super) slot_by_object_id: FxHashMap<DcsOid<ClassUnit>, SlotId>,
    pub(super) object_id_by_gid: FxHashMap<GroupId, DcsOid<ClassGroup>>,
    /// AI air flight: one DCS `Group` oid per parking spawn.
    pub(super) ai_air_dcs_oids: FxHashMap<GroupId, SmallVec<[DcsOid<ClassGroup>; 4]>>,
    pub(super) gid_by_object_id: FxHashMap<DcsOid<ClassGroup>, GroupId>,
    pub(super) uid_by_static: FxHashMap<DcsOid<ClassStatic>, UnitId>,
    pub(super) static_last_hit:
        FxHashMap<DcsOid<ClassStatic>, (bfprotocols::shots::Who, Option<String>)>,
    pub(super) slot_by_miz_gid: FxHashMap<miz::GroupId, SlotId>,
    pub(super) airbase_by_oid: FxHashMap<ObjectiveId, DcsOid<ClassAirbase>>,
    pub(super) airbases_by_oid: FxHashMap<ObjectiveId, SmallVec<[DcsOid<ClassAirbase>; 2]>>,
    /// FARP pad ME name (e.g. `BForrestal`) -> naval objective id.
    pub(super) pad_template_to_objective: FxHashMap<String, ObjectiveId>,
    /// `TTSN` + pad name trigger zones for deck slot association when `O` zones miss the ship.
    pub(super) naval_slot_zones: FxHashMap<String, Zone>,
    pub(super) slot_info: FxHashMap<SlotId, SlotInfo>,
    used_pad_templates: FxHashSet<String>,
    /// Player ground starts occupying hub parking/helipad slots (blocks AI air spawn).
    pub(super) player_hub_slot_claims: FxHashSet<(ObjectiveId, HubSlotKind, i64)>,
    pub(super) player_hub_slot_claim_by_slot:
        FxHashMap<dcso3::net::SlotId, smallvec::SmallVec<[(ObjectiveId, HubSlotKind, i64); 4]>>,
    /// Cached ground position when player claimed a hub parking slot.
    pub(super) player_hub_blocker_positions:
        FxHashMap<dcso3::net::SlotId, (ObjectiveId, Vector2)>,
    /// Birth `subPlace` indices occupied by players (blocks AI and player-vs-player spawn).
    pub(super) player_hub_subplaces: FxHashSet<(ObjectiveId, i64)>,
    pub(super) player_hub_subplace_by_slot:
        FxHashMap<dcso3::net::SlotId, (ObjectiveId, i64)>,
    pub(super) global_pad_templates: FxHashSet<String>,
    force_to_spectators: BTreeMap<DateTime<Utc>, SmallVec<[Ucid; 1]>>,
    /// Delayed public Server chat (e.g. web-link reminders after DCSServerBot greetings).
    pending_server_chat: BTreeMap<DateTime<Utc>, SmallVec<[(CompactString, bool); 2]>>,
    /// Join/leave/switch sounds queued from hooks (no `trigger`); flushed on mission tick.
    pending_out_sounds: VecDeque<std::string::String>,
    /// Last successful bfdb web-link sync/mark. Gate is fail-open when missing or stale.
    pub(super) web_link_last_sync: Option<DateTime<Utc>>,
    /// Ejected pilot DCS unit id -> owning player (CSAR).
    pub(super) csar_pilot_unit: FxHashMap<DcsOid<ClassUnit>, Ucid>,
    /// Pilot units to destroy on next CSAR tick (life reset without MizLua).
    pub(super) pending_csar_pilot_destroy: Vec<DcsOid<ClassUnit>>,
    /// Friendly extract in progress: downed group -> rescuing slot.
    pub(super) csar_extracting: FxHashMap<GroupId, SlotId>,
    /// Last walk order while extracting (time, helo pos).
    pub(super) csar_extract_walk_at: FxHashMap<GroupId, (DateTime<Utc>, dcso3::Vector2)>,
    /// Capture walk: capturing troop group -> downed pilot group.
    pub(super) csar_capture_walk: FxHashMap<GroupId, GroupId>,
    /// Capture squads that already received a walk task.
    pub(super) csar_capture_ordered: FxHashSet<GroupId>,
    /// Last CSAR smoke request per player.
    pub(super) csar_smoke_at: FxHashMap<Ucid, DateTime<Utc>>,
    pub(super) units_able_to_move: IndexSet<UnitId, FxBuildHasher>,
    pub(super) groups_with_move_missions: FxHashMap<GroupId, Vector2>,
    pub(super) units_potentially_close_to_enemies: FxHashSet<UnitId>,
    pub(super) production_by_side: FxHashMap<Side, Arc<Production>>,
    /// Built once per session; DCS item name → wsType meta for warehouse prune/sync.
    pub(super) warehouse_resource_meta: Option<Arc<FxHashMap<String, WarehouseResourceMeta>>>,
    pub(super) actions_taken: FxHashMap<Side, FxHashMap<String, u32>>,
    pub(super) delayspawnq: BTreeMap<DateTime<Utc>, SmallVec<[GroupId; 8]>>,
    delaydespawnq: BTreeMap<DateTime<Utc>, SmallVec<[(GroupId, Despawn); 8]>>,
    /// New round only: wall-clock time to run `place_tisp_initial_ships` after full startup.
    pub(super) tisp_initial_after: Option<DateTime<Utc>>,
    /// New round only: `-action` disabled until this wall-clock time.
    pub(super) actions_unlock_after: Option<DateTime<Utc>>,
    pub(super) actions_unlock_announced: bool,
    /// New round: do not push virtual stock into DCS during initial `setup_warehouses` passes.
    pub(super) preserve_initial_warehouse_fill: bool,
    /// Loaded campaign: push persisted virtual stock to DCS; do not SyncFrom ME template.
    pub(super) warehouses_apply_persisted: bool,
    /// New round only: skip one hub distribute after bftools/`setup_warehouses` fill.
    pub(super) defer_initial_hub_distribute: bool,
    /// New round: first logistics cycle reads DCS (SyncFrom) and skips SyncTo to ME.
    pub(super) defer_initial_logistics_sync_to: bool,
    /// DCS `getInventory` equipment names per objective (supply % denominator).
    pub(super) warehouse_dcs_equipment_names: FxHashMap<ObjectiveId, FxHashSet<String>>,
    /// Ground DEP FARP after deploy: virtual stock is authoritative; skip DCS hydrate until this time.
    pub(super) dep_farp_authoritative_until: FxHashMap<ObjectiveId, DateTime<Utc>>,
    /// Objective JTAC autofire: last FireAtPoint time per artillery group.
    pub(crate) objective_jtac_autofire_at: FxHashMap<GroupId, DateTime<Utc>>,
    pub(super) awacs_stn: u32,
    pub(super) logistics_stage: LogiStage,
    spawnq: VecDeque<GroupId>,
    despawnq: VecDeque<(GroupId, Despawn)>,
    sync_warehouse: Vec<(ObjectiveId, Vehicle)>,
    pub(super) msgs: MsgQ,
    pub(super) victory: Option<(DateTime<Utc>, Side)>,
    /// `SETTINGS-aliases` zone: internal id → map / UI label.
    pub(super) objective_display_aliases: FxHashMap<std::string::String, std::string::String>,
    /// Cached hub→destination virtual resupply efficiency (whole percent).
    pub(super) hub_delivery_efficiency: FxHashMap<(ObjectiveId, ObjectiveId), u8>,
    front_line: FrontLine,
    pub(super) discord_map: Option<DiscordMapRuntime>,
    pub(super) discord_map_post_due: Option<DateTime<Utc>>,
    pub(super) discord_map_periodic_due: Option<DateTime<Utc>>,
    /// DCSServerBot restart skew (DCS elapsed at mission ready); map + warning timing.
    pub(super) restart_display_skew_secs: u32,
    /// Wall-clock session start for campaign Online hours (connect → disconnect; slot ignored).
    pub(super) campaign_online_since: FxHashMap<dcso3::net::Ucid, DateTime<Utc>>,
    /// Player airframe war-loss already counted (PilotDead + UnitLost both hit unit_killed).
    pub(super) campaign_airframe_loss_ids: FxHashSet<DcsOid<ClassUnit>>,
    /// Over-limit Fowl crate eject waiting on cargo ramp — panel once per gid.
    pub(super) shared_ed_eject_ramp_warned: FxHashSet<GroupId>,
    /// UnloadCargo clear attempts while over CFG limit (force place after retries).
    pub(super) shared_ed_eject_attempts: FxHashMap<GroupId, u8>,
    /// Intentional destroy for ED unload place — ignore Dead (no ed_carrier / dead flip).
    pub(super) shared_ed_place_ignore_dead: FxHashSet<GroupId>,
    /// After ED unload place: suppress bay re-count / relocate until this time (UTC).
    pub(super) shared_ed_fowl_eject_grace_until: FxHashMap<GroupId, DateTime<Utc>>,
    /// Over-limit eject waiting for ED bay slot clear before ground respawn (gid → carrier).
    pub(super) shared_ed_eject_pending_place: FxHashMap<GroupId, Ucid>,
    /// Old crate static names to scrub from `getCargosOnBoard` after eject rename/respawn.
    pub(super) shared_ed_bay_ghost_names: FxHashMap<GroupId, String>,
    /// Over-limit crate script could not eject (Mi-8 closed doors): discard on F8 rear unload.
    pub(super) shared_ed_discard_on_f8_unload: FxHashMap<GroupId, Ucid>,
    /// Fowl crates last seen geometrically in a shared-ED bay (gid → carrier). F8 unload detect.
    pub(super) shared_ed_fowl_aboard: FxHashMap<GroupId, Ucid>,
    /// F8 load order per carrier (oldest first) — over-limit eject drops the last entry.
    pub(super) shared_ed_fowl_load_order: FxHashMap<Ucid, SmallVec<[GroupId; 8]>>,
    /// Crates delivered via sling hook — skip F8 unload-line relocation until re-loaded.
    pub(super) shared_ed_sling_landed: FxHashSet<GroupId>,
    /// Previous tick slung crates (gid → carrier) for drop-transition detection.
    pub(super) shared_ed_prev_slung: FxHashMap<GroupId, Ucid>,
    /// Warehouse dynamic cargo name → register time (brief prune grace during F8 fill/load).
    pub(super) dynamic_cargo_registered_at: FxHashMap<String, DateTime<Utc>>,
    /// Consecutive slow-tick world misses before prune treats cargo as gone.
    pub(super) dynamic_cargo_miss_count: FxHashMap<String, u8>,
    /// Names mid canCargo airdrop-rehook (ignore Dead / prune).
    pub(super) dynamic_cargo_rehook_in_progress: FxHashSet<String>,
    /// When `air_dropped` was first set (chute grace / rehook timing).
    pub(super) dynamic_cargo_air_dropped_at: FxHashMap<String, DateTime<Utc>>,
    /// Names waiting for post-init respawn (staggered off the mizinit Lua stack).
    pub(super) pending_dynamic_cargo_restore: VecDeque<String>,
    /// Slot/deslot airframe: re-clamp DCS count after engine warehouse apply.
    /// `(due_utc, oid, typ_name, target_stored)`.
    pub(super) pending_deslot_airframe_fix: Vec<(DateTime<Utc>, ObjectiveId, String, u32)>,
    pub(super) pending_deslot_weapon_fix: Vec<(DateTime<Utc>, ObjectiveId, Vec<(String, u32)>)>,
    /// Aircraft inst snapshot when MP slot change (FO/observer) overwrites `current_slot` before LeaveUnit.
    pub(super) pending_aircraft_deslot: FxHashMap<dcso3::net::SlotId, super::player::InstancedPlayer>,
    /// `life_return` queued at TryChangeSlot; played to coalition after deslot.
    pub(super) pending_life_return_sound: FxHashMap<Ucid, Side>,
    /// Crate arty unpack or repair/rearm: grant `free_billable_ammo = full` on spawn cache.
    pub(super) grant_free_billable_on_spawn: FxHashSet<GroupId>,
    /// Airframe loss: delayed destroy of dumped ED cargo `(due, ucid, wreck_x, wreck_y)`.
    pub(super) pending_airframe_loss_dynamic_cargo: Vec<(DateTime<Utc>, Ucid, f64, f64)>,
    /// Hub/crate transfer credits for sync-to (target oid + item → amount).
    /// Sync-to may raise DCS stock only up to this credit (prevents phantom free stock).
    pub(super) sync_to_equipment_credit: FxHashMap<(ObjectiveId, String), u32>,
    pub(super) sync_to_liquid_credit: FxHashMap<(ObjectiveId, LiquidType), u32>,
    /// Outbound hub transfers this tick (source oid + item → amount).
    pub(super) sync_to_equipment_debit: FxHashMap<(ObjectiveId, String), u32>,
    pub(super) sync_to_liquid_debit: FxHashMap<(ObjectiveId, LiquidType), u32>,
    /// Combined Arms: object id → UCID of player currently controlling a Fowl deployable/troop.
    pub(crate) ca_controller_by_oid: FxHashMap<DcsOid<ClassUnit>, Ucid>,
    /// Reverse of `ca_controller_by_oid` (one controlled unit per player).
    pub(crate) ca_oid_by_controller: FxHashMap<Ucid, DcsOid<ClassUnit>>,
    /// PRI_LINE redraw pending; re-queue PRI_OVERLAY before the next markup flush.
    overlay_underlay_dirty: bool,
    /// Mobile FARP / carrier pads currently underway (no supply arrow / no virtual deliveries).
    pub(super) mobile_farp_underway: FxHashSet<ObjectiveId>,
    /// Logged once: DCS cannot restore ship hull HP after restart (no Unit.setLife).
    pub(super) mobile_farp_hull_restore_unsupported_logged: bool,
}

impl Default for Ephemeral {
    fn default() -> Self {
        Self {
            dirty: false,
            cfg: Arc::new(Cfg::default()),
            miz_idx: MizIndex::default(),
            fowl_miz_export: Arc::new(FowlMizExport::default()),
            to_bg: None,
            players_by_slot: IndexMap::default(),
            cargo: FxHashMap::default(),
            deployable_idx: FxHashMap::default(),
            group_marks: FxHashMap::default(),
            objective_markup: FxHashMap::default(),
            object_id_by_uid: FxHashMap::default(),
            uid_by_object_id: FxHashMap::default(),
            object_id_by_slot: FxHashMap::default(),
            slot_by_object_id: FxHashMap::default(),
            slot_by_miz_gid: FxHashMap::default(),
            object_id_by_gid: FxHashMap::default(),
            ai_air_dcs_oids: FxHashMap::default(),
            gid_by_object_id: FxHashMap::default(),
            uid_by_static: FxHashMap::default(),
            static_last_hit: FxHashMap::default(),
            airbase_by_oid: FxHashMap::default(),
            airbases_by_oid: FxHashMap::default(),
            pad_template_to_objective: FxHashMap::default(),
            naval_slot_zones: FxHashMap::default(),
            slot_info: FxHashMap::default(),
            used_pad_templates: FxHashSet::default(),
            player_hub_slot_claims: FxHashSet::default(),
            player_hub_slot_claim_by_slot: FxHashMap::default(),
            player_hub_blocker_positions: FxHashMap::default(),
            player_hub_subplaces: FxHashSet::default(),
            player_hub_subplace_by_slot: FxHashMap::default(),
            global_pad_templates: FxHashSet::default(),
            force_to_spectators: BTreeMap::default(),
            pending_server_chat: BTreeMap::default(),
            pending_out_sounds: VecDeque::default(),
            web_link_last_sync: None,
            csar_pilot_unit: FxHashMap::default(),
            pending_csar_pilot_destroy: Vec::default(),
            csar_extracting: FxHashMap::default(),
            csar_extract_walk_at: FxHashMap::default(),
            csar_capture_walk: FxHashMap::default(),
            csar_capture_ordered: FxHashSet::default(),
            csar_smoke_at: FxHashMap::default(),
            units_able_to_move: IndexSet::default(),
            groups_with_move_missions: FxHashMap::default(),
            units_potentially_close_to_enemies: FxHashSet::default(),
            production_by_side: FxHashMap::default(),
            warehouse_resource_meta: None,
            actions_taken: FxHashMap::default(),
            delayspawnq: BTreeMap::default(),
            delaydespawnq: BTreeMap::default(),
            tisp_initial_after: None,
            actions_unlock_after: None,
            actions_unlock_announced: false,
            preserve_initial_warehouse_fill: false,
            warehouses_apply_persisted: false,
            defer_initial_hub_distribute: false,
            defer_initial_logistics_sync_to: false,
            warehouse_dcs_equipment_names: FxHashMap::default(),
            dep_farp_authoritative_until: FxHashMap::default(),
            objective_jtac_autofire_at: FxHashMap::default(),
            awacs_stn: 0o77777,
            spawnq: VecDeque::default(),
            despawnq: VecDeque::default(),
            sync_warehouse: Vec::default(),
            msgs: MsgQ::default(),
            logistics_stage: LogiStage::default(),
            victory: None,
            objective_display_aliases: FxHashMap::default(),
            hub_delivery_efficiency: FxHashMap::default(),
            front_line: FrontLine::default(),
            discord_map: None,
            discord_map_post_due: None,
            discord_map_periodic_due: None,
            restart_display_skew_secs: 0,
            campaign_online_since: FxHashMap::default(),
            campaign_airframe_loss_ids: FxHashSet::default(),
            shared_ed_eject_ramp_warned: FxHashSet::default(),
            shared_ed_eject_attempts: FxHashMap::default(),
            shared_ed_place_ignore_dead: FxHashSet::default(),
            shared_ed_fowl_eject_grace_until: FxHashMap::default(),
            shared_ed_eject_pending_place: FxHashMap::default(),
            shared_ed_bay_ghost_names: FxHashMap::default(),
            shared_ed_discard_on_f8_unload: FxHashMap::default(),
            shared_ed_fowl_aboard: FxHashMap::default(),
            shared_ed_fowl_load_order: FxHashMap::default(),
            shared_ed_sling_landed: FxHashSet::default(),
            shared_ed_prev_slung: FxHashMap::default(),
            dynamic_cargo_registered_at: FxHashMap::default(),
            dynamic_cargo_miss_count: FxHashMap::default(),
            dynamic_cargo_rehook_in_progress: FxHashSet::default(),
            dynamic_cargo_air_dropped_at: FxHashMap::default(),
            pending_dynamic_cargo_restore: VecDeque::default(),
            pending_deslot_airframe_fix: Vec::default(),
            pending_deslot_weapon_fix: Vec::default(),
            pending_aircraft_deslot: FxHashMap::default(),
            pending_life_return_sound: FxHashMap::default(),
            grant_free_billable_on_spawn: FxHashSet::default(),
            pending_airframe_loss_dynamic_cargo: Vec::default(),
            sync_to_equipment_credit: FxHashMap::default(),
            sync_to_liquid_credit: FxHashMap::default(),
            sync_to_equipment_debit: FxHashMap::default(),
            sync_to_liquid_debit: FxHashMap::default(),
            ca_controller_by_oid: FxHashMap::default(),
            ca_oid_by_controller: FxHashMap::default(),
            overlay_underlay_dirty: false,
            mobile_farp_underway: FxHashSet::default(),
            mobile_farp_hull_restore_unsupported_logged: false,
        }
    }
}

impl Ephemeral {
    pub(super) fn do_bg(&self, task: Task) {
        if let Some(to_bg) = &self.to_bg {
            match to_bg.send(task) {
                Ok(()) => (),
                Err(_) => panic!("background thread is dead"),
            }
        }
    }

    pub fn stat(&self, stat: Stat) {
        self.do_bg(Task::Stat(stat))
    }

    pub fn slot_for_ucid(&self, ucid: &Ucid) -> Option<SlotId> {
        self.players_by_slot
            .iter()
            .find_map(|(slot, u)| if *u == *ucid { Some(*slot) } else { None })
    }

    pub fn get_slot_info(&self, slot: &SlotId) -> Option<&SlotInfo> {
        self.slot_info.get(slot)
    }

    pub fn iter_slot_info(&self) -> impl Iterator<Item = &SlotInfo> {
        self.slot_info.values()
    }

    pub fn get_slot_info_by_miz_gid(&self, gid: &miz::GroupId) -> Option<(SlotId, &SlotInfo)> {
        self.slot_by_miz_gid
            .get(gid)
            .and_then(|sl| self.slot_info.get(sl).map(|s| (*sl, s)))
    }

    pub(super) fn note_static_hit(
        &mut self,
        id: DcsOid<ClassStatic>,
        who: bfprotocols::shots::Who,
        weapon_name: Option<String>,
    ) {
        self.static_last_hit.insert(id, (who, weapon_name));
    }

    pub(super) fn take_static_hit(
        &mut self,
        id: &DcsOid<ClassStatic>,
    ) -> Option<(bfprotocols::shots::Who, Option<String>)> {
        self.static_last_hit.remove(id)
    }

    pub fn create_objective_markup(&mut self, persisted: &Persisted, obj: &Objective) {
        if let Some(mk) = self.objective_markup.remove(&obj.id) {
            mk.remove(&mut self.msgs);
        }
        self.objective_markup.insert(
            obj.id,
            ObjectiveMarkup::new(
                &self.cfg,
                &mut self.hub_delivery_efficiency,
                &mut self.msgs,
                obj,
                persisted,
                &self.objective_display_aliases,
                self.fowl_miz_export.as_ref(),
                &self.mobile_farp_underway,
            ),
        );
        // Recreates PRI_LINE supply arrows; DCS stacks new mark ids above existing overlay.
        self.request_objective_overlay_refresh();
    }

    pub(super) fn request_objective_overlay_refresh(&mut self) {
        self.overlay_underlay_dirty = true;
    }

    pub(super) fn prepare_objective_overlay_layer(&mut self, persisted: &Persisted) {
        if self.overlay_underlay_dirty {
            self.refresh_objective_overlay_layer(persisted);
            self.overlay_underlay_dirty = false;
        }
    }

    pub(super) fn markup_pending(&self) -> bool {
        self.overlay_underlay_dirty || self.msgs.len() > 0
    }

    /// Underlay first, then re-queue objective name/stats overlay (DCS F10 send order).
    pub(super) fn process_markup_frame(
        &mut self,
        persisted: &Persisted,
        max_rate: usize,
        net: &dcso3::net::Net,
        act: &dcso3::trigger::Action,
    ) {
        let line_pending = self.msgs.line_pending();
        if self.overlay_underlay_dirty {
            self.msgs.drain_line_layer(net, act);
            self.refresh_objective_overlay_layer(persisted);
            self.overlay_underlay_dirty = false;
            self.msgs.drain_overlay_raise(net, act);
        } else if line_pending {
            self.msgs.drain_underlay_then_overlay(net, act);
        } else {
            self.prepare_objective_overlay_layer(persisted);
        }
        self.msgs.process(max_rate, net, act);
    }

    pub(super) fn sync_logistics_hub_production_displays(&mut self, persisted: &Persisted) {
        super::markup::sync_logistics_hub_production_displays(
            &self.cfg,
            persisted,
            &mut self.msgs,
            &mut self.objective_markup,
            self.fowl_miz_export.as_ref(),
        );
    }

    pub fn update_objective_markup(
        &mut self,
        persisted: &Persisted,
        obj: &Objective,
        moved: &[ObjectiveId],
    ) {
        // Distance-based efficiency: invalidate only when geometry/topology moves.
        // Full clear happens in setup_supply_lines.
        for oid in moved {
            super::logistics::invalidate_virtual_resupply_efficiency_for(
                &mut self.hub_delivery_efficiency,
                *oid,
            );
        }
        let mut underlay_dirty = false;
        match self.objective_markup.entry(obj.id) {
            Entry::Occupied(mut e) => {
                underlay_dirty |= e.get_mut().update(
                    &self.cfg,
                    &mut self.hub_delivery_efficiency,
                    persisted,
                    &mut self.msgs,
                    obj,
                    moved,
                    self.fowl_miz_export.as_ref(),
                    &self.mobile_farp_underway,
                );
            }
            Entry::Vacant(e) => {
                e.insert(ObjectiveMarkup::new(
                    &self.cfg,
                    &mut self.hub_delivery_efficiency,
                    &mut self.msgs,
                    obj,
                    persisted,
                    &self.objective_display_aliases,
                    self.fowl_miz_export.as_ref(),
                    &self.mobile_farp_underway,
                ));
            }
        }
        if underlay_dirty {
            self.request_objective_overlay_refresh();
        }
        if !moved.is_empty() {
            use super::logistics::nearest_normal_logistics_hub;
            for occ_id in persisted.logistics_hubs.into_iter() {
                if *occ_id == obj.id {
                    continue;
                }
                let Some(occ) = persisted.objectives.get(occ_id) else {
                    continue;
                };
                if !occ.is_occupied_logistics_hub() {
                    continue;
                }
                let refresh = nearest_normal_logistics_hub(persisted, occ.owner, occ.zone.pos())
                    .is_some_and(|anchor| moved.contains(&anchor) || moved.contains(occ_id));
                if !refresh {
                    continue;
                }
                if let Entry::Occupied(mut e) = self.objective_markup.entry(*occ_id) {
                    if e.get_mut().update(
                        &self.cfg,
                        &mut self.hub_delivery_efficiency,
                        persisted,
                        &mut self.msgs,
                        occ,
                        moved,
                        self.fowl_miz_export.as_ref(),
                        &self.mobile_farp_underway,
                    ) {
                        self.request_objective_overlay_refresh();
                    }
                }
            }
        }
    }

    pub fn remove_objective_markup(&mut self, oid: &ObjectiveId) {
        super::logistics::invalidate_virtual_resupply_efficiency_for(
            &mut self.hub_delivery_efficiency,
            *oid,
        );
        if let Some(mk) = self.objective_markup.remove(oid) {
            mk.remove(&mut self.msgs)
        }
    }

    /// Re-queue PRI_OVERLAY after underlay (PRI_LINE) updates; DCS stacks by send order.
    pub(super) fn refresh_objective_overlay_layer(&mut self, persisted: &Persisted) {
        for (_, obj) in persisted.objectives.into_iter() {
            if let Some(mk) = self.objective_markup.get_mut(&obj.id) {
                mk.raise_overlay(
                    &mut self.msgs,
                    obj,
                    &self.cfg,
                    persisted,
                    self.fowl_miz_export.as_ref(),
                );
            }
        }
    }

    pub(super) fn sync_front_line(&mut self, persisted: &Persisted) -> bool {
        self.front_line.sync(&self.cfg, persisted, &mut self.msgs)
    }

    pub(super) fn supply_linked(&self, a: Vector2, b: Vector2, side: Side) -> bool {
        self.front_line.supply_linked(a, b, side)
    }

    pub(crate) fn front_line_map_quads(&self) -> &[super::front_line::FrontLineMapQuad] {
        self.front_line.map_quads()
    }

    pub(crate) fn load_front_line_water_grid(
        &mut self,
        state_path: &std::path::Path,
        theatre: &str,
    ) {
        self.front_line
            .load_water_grid_from_file(state_path, theatre, &self.cfg);
    }

    pub fn push_sync_warehouse(&mut self, oid: ObjectiveId, vehicle: Vehicle) {
        self.sync_warehouse.push((oid, vehicle));
    }

    pub fn warehouses_to_sync(&mut self) -> Vec<(ObjectiveId, Vehicle)> {
        mem::take(&mut self.sync_warehouse)
    }

    pub fn push_despawn(&mut self, gid: GroupId, ds: Despawn) {
        let mut queued_spawn = false;
        self.spawnq.retain(|sp_gid| {
            let qs = &gid == sp_gid;
            queued_spawn |= qs;
            !qs
        });
        let e = (gid, ds);
        if !queued_spawn && !self.despawnq.contains(&e) {
            self.despawnq.push_back(e)
        }
    }

    pub fn push_spawn(&mut self, gid: GroupId) {
        let mut queued_despawn = false;
        self.despawnq.retain(|(ds_gid, _)| {
            let qs = &gid == ds_gid;
            queued_despawn |= qs;
            !qs
        });
        if !queued_despawn && !self.spawnq.contains(&gid) {
            self.spawnq.push_back(gid)
        }
    }

    pub fn cancel_queued_spawn(&mut self, gid: GroupId) {
        self.spawnq.retain(|g| *g != gid);
    }

    pub fn spawnq_len(&self) -> usize {
        self.spawnq.len()
    }

    pub fn process_spawn_queue(
        &mut self,
        perf: &mut PerfInner,
        persisted: &mut Persisted,
        now: DateTime<Utc>,
        idx: &MizIndex,
        spctx: &SpawnCtx,
        shots: &ShotDb,
        unthrottled: bool,
    ) -> Result<()> {
        let mut delayed: SmallVec<[GroupId; 16]> = smallvec![];
        while let Some((at, gids)) = self.delayspawnq.first_key_value() {
            if now < *at {
                break;
            } else {
                for gid in gids {
                    delayed.push(*gid);
                }
                let at = *at;
                self.delayspawnq.remove(&at);
            }
        }
        for gid in delayed {
            if let Some(pending) = persisted.pending_repair_respawn.remove_cow(&gid) {
                let player = persisted
                    .players
                    .get(&pending.by)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| String::from("Unknown"));
                let side = persisted
                    .groups
                    .get(&gid)
                    .map(|g| g.side)
                    .or_else(|| persisted.players.get(&pending.by).map(|p| p.side))
                    .unwrap_or(Side::Neutral);
                let msg = if pending.helo_rearm {
                    format_compact!("{player} completed helo rearm of {}", pending.name)
                } else {
                    format_compact!("{player} completed repair/rearm of {}", pending.name)
                };
                self.msgs().panel_to_side(10, false, side, msg);
                self.dirty();
            }
            self.push_spawn(gid)
        }
        let mut due_despawns: SmallVec<[(GroupId, Despawn); 16]> = smallvec![];
        while let Some((at, items)) = self.delaydespawnq.first_key_value() {
            if now < *at {
                break;
            }
            for item in items {
                due_despawns.push(item.clone());
            }
            let at = *at;
            self.delaydespawnq.remove(&at);
        }
        for item in due_despawns {
            self.push_despawn(item.0, item.1);
        }
        let dlen = self.despawnq.len();
        let slen = self.spawnq.len();
        let stretch = self.cfg.groups_spawn_queue_stretch_effective() as usize;
        let batch = |len: usize| -> usize {
            if len == 0 {
                return 0;
            }
            if unthrottled {
                return len;
            }
            // Legacy rate is len/16 (>> 4). stretch multiplies that denominator.
            max(1, len / (16usize.saturating_mul(stretch).max(1)))
        };
        if dlen > 0 {
            for _ in 0..batch(dlen) {
                if let Some((gid, despawn)) = self.despawnq.pop_front() {
                    if despawn_defer_combat(spctx.lua(), shots, persisted, now, gid, &despawn) {
                        self.delaydespawnq
                            .entry(now + DESPAWN_COMBAT_RETRY)
                            .or_default()
                            .push((gid, despawn));
                        continue;
                    }
                    if let Some(group) = persisted.groups.get(&gid) {
                        if let Some(id) = self.object_id_by_gid.remove(&gid) {
                            self.gid_by_object_id.remove(&id);
                        }
                        for uid in &group.units {
                            self.units_able_to_move.swap_remove(uid);
                            self.units_potentially_close_to_enemies.remove(uid);
                            if let Some(id) = self.object_id_by_uid.remove(uid) {
                                self.uid_by_object_id.remove(&id);
                            }
                        }
                    }
                    spctx.despawn(perf, despawn)?;
                }
            }
        } else if slen > 0 {
            for _ in 0..batch(slen) {
                if let Some(gid) = self.spawnq.pop_front() {
                    let group = maybe!(persisted.groups, gid, "group")?;
                    let cache_billable = matches!(
                        group.origin,
                        DeployKind::Troop { .. } | DeployKind::Deployed { .. }
                    );
                    self.spawn_group(perf, persisted, idx, spctx, group, vec![])?;
                    if cache_billable {
                        if let Some(points) = self.cfg.points.as_ref() {
                            if !points.deployables_billable_ammo.is_empty() {
                                let n = super::cargo::count_group_billable_ammo(
                                    spctx.lua(),
                                    persisted,
                                    &points.deployables_billable_ammo,
                                    &gid,
                                );
                                let grant_free =
                                    self.grant_free_billable_on_spawn.remove(&gid);
                                if let Some(g) = persisted.groups.get_mut_cow(&gid) {
                                    g.full_billable_ammo = n;
                                    g.billable_ammo_remaining = n;
                                    if grant_free {
                                        g.free_billable_ammo = n;
                                    }
                                    self.dirty();
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn take_pad_template(&mut self, side: Side, name: &String) -> Option<String> {
        self.deployable_idx.get(&side).and_then(|idx| {
            if let Some(templates) = idx.pad_templates.get(name) {
                for pad in templates {
                    if self.used_pad_templates.insert(pad.clone()) {
                        return Some(pad.clone());
                    }
                }
            }
            None
        })
    }

    /// Next free pad name without marking it used (preflight checks).
    pub fn peek_pad_template(&self, side: Side, name: &String) -> Option<String> {
        self.deployable_idx.get(&side).and_then(|idx| {
            if let Some(templates) = idx.pad_templates.get(name) {
                for pad in templates {
                    if !self.used_pad_templates.contains(pad) {
                        return Some(pad.clone());
                    }
                }
            }
            None
        })
    }

    pub fn return_pad_template(&mut self, pad: &str) {
        self.used_pad_templates.remove(pad);
    }

    pub fn set_pad_template_used(&mut self, pad: String) {
        self.used_pad_templates.insert(pad);
    }

    pub fn msgs(&mut self) -> &mut MsgQ {
        &mut self.msgs
    }

    pub fn get_uid_by_object_id(&self, id: &DcsOid<ClassUnit>) -> Option<&UnitId> {
        self.uid_by_object_id.get(id)
    }

    pub fn get_object_id_by_uid(&self, id: &UnitId) -> Option<&DcsOid<ClassUnit>> {
        self.object_id_by_uid.get(id)
    }

    pub fn get_slot_by_object_id(&self, id: &DcsOid<ClassUnit>) -> Option<&SlotId> {
        self.slot_by_object_id.get(id)
    }

    pub fn get_object_id_by_slot(&self, id: &SlotId) -> Option<&DcsOid<ClassUnit>> {
        self.object_id_by_slot.get(id)
    }

    fn index_deployables_for_side(
        &mut self,
        miz: &Miz,
        mizidx: &MizIndex,
        side: Side,
        repair_crate: Crate,
        whcfg: &Option<WarehouseConfig>,
        points: bool,
        deployables: &[Deployable],
    ) -> Result<()> {
        let idx = Arc::make_mut(self.deployable_idx.entry(side).or_default());
        idx.crates_by_name
            .insert(repair_crate.name.clone(), repair_crate);
        if let Some(whcfg) = whcfg.as_ref() {
            match whcfg.supply_transfer_crate.get(&side) {
                None => bail!("missing supply transfer crate for {side}"),
                Some(cr) => match idx.crates_by_name.entry(cr.name.clone()) {
                    Entry::Occupied(_) => bail!("multiple {} crates for side {side}", cr.name),
                    Entry::Vacant(e) => {
                        e.insert(cr.clone());
                    }
                },
            };
        }
        for dep in deployables.iter() {
            if let DeployableKind::Group { template } = &dep.kind {
                miz.get_group_by_name(mizidx, GroupKind::Any, side, template)?
                    .ok_or_else(|| anyhow!("missing deployable template {:?} {:?}", side, dep))?;
            }
            if !points && dep.cost > 0 {
                bail!(
                    "the points system is disabled, but {:?} costs points",
                    dep.path
                )
            }
            let name = match dep.path.last() {
                None => bail!("deployable with empty path {:?}", dep),
                Some(name) => name,
            };
            match idx.deployables_by_name.entry(name.clone()) {
                Entry::Occupied(_) => bail!("deployable with duplicate name {name}"),
                Entry::Vacant(e) => e.insert(dep.clone()),
            };
            if let Some(rep) = dep.repair_crate.as_ref() {
                match idx.deployables_by_repair.entry(rep.name.clone()) {
                    Entry::Occupied(_) => {
                        bail!(
                            "multiple deployables use the same repair crate {}",
                            rep.name
                        )
                    }
                    Entry::Vacant(e) => {
                        if idx.deployables_by_crates.contains_key(&rep.name) {
                            bail!(
                                "deployable {} uses repair crate of {}",
                                &idx.deployables_by_crates[&rep.name],
                                name
                            )
                        }
                        e.insert(name.clone())
                    }
                };
            }
            for cr in dep.crates.iter() {
                match idx.deployables_by_crates.entry(cr.name.clone()) {
                    Entry::Occupied(_) => bail!("multiple deployables use crate {}", cr.name),
                    Entry::Vacant(e) => {
                        if idx.deployables_by_repair.contains_key(&cr.name) {
                            bail!(
                                "deployable repair {} uses crate of {}",
                                &idx.deployables_by_repair[&cr.name],
                                name
                            )
                        }
                        e.insert(name.clone())
                    }
                };
            }
            for c in dep.crates.iter().chain(dep.repair_crate.iter()) {
                match idx.crates_by_name.entry(c.name.clone()) {
                    Entry::Occupied(_) => bail!("duplicate crate name {}", c.name),
                    Entry::Vacant(e) => e.insert(c.clone()),
                };
            }
            if let DeployableKind::Objective(DeployableObjective {
                pad_templates,
                defenses_template,
                ammo_template,
                fuel_template,
                barracks_template,
            }) = &dep.kind
            {
                let mut names = FxHashSet::default();
                for name in defenses_template
                    .iter()
                    .chain(ammo_template.iter())
                    .chain(fuel_template.iter())
                    .chain(barracks_template.iter())
                    .chain(pad_templates.iter())
                {
                    miz.get_group_by_name(mizidx, GroupKind::Any, side, name)?
                        .ok_or_else(|| anyhow!("missing farp template {:?} {:?}", side, name))?;
                    if !names.insert(name) {
                        bail!(
                            "deployables with logistics must use unique templates for each part {name} is reused"
                        )
                    }
                }
                for pad in pad_templates {
                    let slots = idx.pad_templates.entry(name.clone()).or_default();
                    if slots.iter().any(|p| p == pad) {
                        bail!("{:?} has a duplicate pad template {pad}", dep)
                    }
                    slots.push(pad.clone());
                    if !self.global_pad_templates.insert(pad.clone()) {
                        bail!(
                            "pad template names must be globally unique {pad} is used more than once"
                        )
                    }
                    let gifo = miz
                        .get_group_by_name(mizidx, GroupKind::Any, side, pad)?
                        .ok_or_else(|| anyhow!("missing pad template {:?} {:?}", side, pad))?;
                    let mut anchor_ok = false;
                    for unit in gifo.group.units()? {
                        let unit = unit?;
                        let uname = unit.name()?;
                        if &uname == pad {
                            anchor_ok = true;
                            continue;
                        }
                        if pad_template_extra_unit_name_ok(pad, uname.as_str()) {
                            continue;
                        }
                        bail!(
                            "pad template groups and units must be named the same thing {uname} != {pad}"
                        )
                    }
                    if !anchor_ok {
                        bail!("pad template {pad} must include anchor unit named {pad}");
                    }
                }
                if dep.limit as usize > pad_templates.len() {
                    bail!(
                        "{:?} does not have enough pad templates {} are required {} are provided",
                        dep,
                        dep.limit,
                        pad_templates.len()
                    )
                }
            }
        }
        Ok(())
    }

    pub fn dirty(&mut self) {
        self.dirty = true
    }

    pub(super) fn take_dirty(&mut self) -> bool {
        let cur = self.dirty;
        self.dirty = false;
        cur
    }

    pub fn slot_instance_unit<'lua>(&self, lua: MizLua<'lua>, slot: &SlotId) -> Result<Unit<'lua>> {
        self.object_id_by_slot
            .get(slot)
            .ok_or_else(|| anyhow!("unit {:?} not currently in the mission", slot))
            .and_then(|id| Unit::get_instance(lua, id))
    }

    #[allow(dead_code)]
    pub fn instance_unit<'lua>(&self, lua: MizLua<'lua>, uid: &UnitId) -> Result<Unit<'lua>> {
        self.object_id_by_uid
            .get(uid)
            .ok_or_else(|| anyhow!("unit {:?} not currently in the mission", uid))
            .and_then(|id| Unit::get_instance(lua, id))
    }

    pub fn slot_instance_pos(&self, lua: MizLua, slot: &SlotId) -> Result<Position3> {
        self.slot_instance_unit(lua, slot)?.get_position()
    }

    pub fn players_to_force_to_spectators<'a>(
        &'a mut self,
        now: DateTime<Utc>,
    ) -> BTreeMap<DateTime<Utc>, SmallVec<[Ucid; 1]>> {
        let keep = self.force_to_spectators.split_off(&now);
        mem::replace(&mut self.force_to_spectators, keep)
    }

    pub fn cancel_force_to_spectators(&mut self, ucid: &Ucid) {
        info!("canceling force to spectators for {ucid}");
        self.force_to_spectators.retain(|_, ids| {
            ids.retain(|pucid| pucid != ucid);
            !ids.is_empty()
        })
    }

    pub fn force_player_to_spectators(&mut self, ucid: &Ucid) {
        self.force_to_spectators
            .entry(Utc::now())
            .or_default()
            .push(ucid.clone())
    }

    pub fn force_player_to_spectators_at(&mut self, ucid: &Ucid, ts: DateTime<Utc>) {
        self.force_to_spectators
            .entry(ts)
            .or_default()
            .push(ucid.clone())
    }

    /// Queue a public Server chat line; `panel` also shows the top-right notice.
    pub fn schedule_server_chat_panel(
        &mut self,
        when: DateTime<Utc>,
        msg: CompactString,
        panel: bool,
    ) {
        self.pending_server_chat
            .entry(when)
            .or_default()
            .push((msg, panel));
    }

    /// Emit due delayed Server chat lines.
    pub fn flush_pending_server_chat(&mut self, now: DateTime<Utc>) {
        let keep = self.pending_server_chat.split_off(&now);
        let due = mem::replace(&mut self.pending_server_chat, keep);
        for (_, msgs) in due {
            for (msg, panel) in msgs {
                if panel {
                    self.msgs.panel_to_all(WEB_LINK_PANEL_SECS, false, msg.clone());
                }
                self.msgs.send(crate::msgq::MsgTyp::Chat(None), msg);
            }
        }
    }

    pub fn queue_out_sound(&mut self, path: std::string::String) {
        self.pending_out_sounds.push_back(path);
    }

    pub fn take_pending_out_sounds(&mut self) -> VecDeque<std::string::String> {
        mem::take(&mut self.pending_out_sounds)
    }

    pub(super) fn reserve_player_spawn_pad(
        &mut self,
        slot: SlotId,
        oid: ObjectiveId,
        pos: Vector2,
        parking_subplace: Option<i64>,
    ) {
        self.player_hub_blocker_positions.insert(slot, (oid, pos));
        if let Some(sub) = parking_subplace {
            if let Some(old) = self.player_hub_subplace_by_slot.remove(&slot) {
                self.player_hub_subplaces.remove(&old);
            }
            let key = (oid, sub);
            self.player_hub_subplaces.insert(key);
            self.player_hub_subplace_by_slot.insert(slot, key);
        }
    }

    pub(super) fn set_player_hub_slot_claims(
        &mut self,
        slot: SlotId,
        claims: &[(ObjectiveId, HubSlotKind, i64)],
        blocker_pos: Option<(ObjectiveId, Vector2)>,
        parking_subplace: Option<i64>,
    ) {
        if let Some(old) = self.player_hub_slot_claim_by_slot.remove(&slot) {
            for c in old {
                self.player_hub_slot_claims.remove(&c);
            }
        }
        if let Some(old) = self.player_hub_subplace_by_slot.remove(&slot) {
            self.player_hub_subplaces.remove(&old);
        }
        let mut stored = smallvec::smallvec![];
        for claim in claims {
            self.player_hub_slot_claims.insert(*claim);
            stored.push(*claim);
        }
        if !stored.is_empty() {
            self.player_hub_slot_claim_by_slot.insert(slot, stored);
        }
        if let Some(pos) = blocker_pos {
            self.player_hub_blocker_positions.insert(slot, pos);
        }
        if let Some(sub) = parking_subplace {
            if let Some((oid, _)) = blocker_pos {
                let key = (oid, sub);
                self.player_hub_subplaces.insert(key);
                self.player_hub_subplace_by_slot.insert(slot, key);
            }
        }
    }

    pub(super) fn clear_player_hub_slot_claim(&mut self, slot: &SlotId) {
        if let Some(old) = self.player_hub_slot_claim_by_slot.remove(slot) {
            for c in old {
                self.player_hub_slot_claims.remove(&c);
            }
        }
        if let Some(old) = self.player_hub_subplace_by_slot.remove(slot) {
            self.player_hub_subplaces.remove(&old);
        }
        self.player_hub_blocker_positions.remove(slot);
    }

    pub(super) fn player_deslot(
        &mut self,
        per: &Persisted,
        slot: &SlotId,
        expected_ucid: Option<Ucid>,
    ) -> Option<(UnitId, Ucid)> {
        self.clear_player_hub_slot_claim(slot);
        self.pending_aircraft_deslot.remove(slot);
        if let Some(ucid) = self.players_by_slot.swap_remove(slot) {
            if let Some(expected_ucid) = expected_ucid {
                if expected_ucid != ucid {
                    error!("players_by_slot ucid mismatch {expected_ucid} vs {ucid} in slot {slot}")
                }
            }
            self.pending_life_return_sound.remove(&ucid);
            info!("deslotting player {ucid}");
            if let Some(player) = per.players.get(&ucid) {
                if !player.changing_slots && !player.jtac_or_spectators {
                    info!("queuing force player {ucid} to spectators");
                    self.force_to_spectators
                        .entry(Utc::now())
                        .or_default()
                        .push(ucid.clone());
                }
            }
            self.cargo.remove(slot);
            self.csar_extracting.retain(|_, s| s != slot);
            self.csar_extract_walk_at
                .retain(|gid, _| self.csar_extracting.contains_key(gid));
            if let Some(id) = self.object_id_by_slot.remove(slot) {
                self.slot_by_object_id.remove(&id);
                if let Some(uid) = self.uid_by_object_id.remove(&id) {
                    self.object_id_by_uid.remove(&uid);
                    self.units_able_to_move.swap_remove(&uid);
                    return Some((uid, ucid));
                }
            } else {
                self.slot_by_object_id.retain(|_, s| s != slot);
                warn!(
                    "deslot {slot} for {ucid}: unit object id mapping already cleared"
                );
            }
        }
        None
    }

    pub(super) fn unit_dead(
        &mut self,
        per: &Persisted,
        id: &DcsOid<ClassUnit>,
    ) -> Option<(UnitId, Option<Ucid>)> {
        let (uid, ucid) = match self.slot_by_object_id.remove(id) {
            Some(slot) => match self.player_deslot(per, &slot, None) {
                Some((uid, ucid)) => (uid, Some(ucid)),
                None => return None,
            },
            None => match self.uid_by_object_id.remove(id) {
                Some(uid) => {
                    self.object_id_by_uid.remove(&uid);
                    (uid, None)
                }
                None => {
                    info!("no uid for object id {:?}", id);
                    return None;
                }
            },
        };
        self.units_potentially_close_to_enemies.remove(&uid);
        self.units_able_to_move.swap_remove(&uid);
        Some((uid, ucid))
    }

    pub fn player_in_slot(&self, slot: &SlotId) -> Option<&Ucid> {
        self.players_by_slot.get(slot)
    }

    pub fn player_in_unit(&self, id: &DcsOid<ClassUnit>) -> Option<&Ucid> {
        self.slot_by_object_id
            .get(id)
            .and_then(|slot| self.players_by_slot.get(slot))
    }

    pub fn panel_to_player<S: Into<String>>(
        &mut self,
        persisted: &Persisted,
        duration: i64,
        ucid: &Ucid,
        msg: S,
    ) {
        let msg = msg.into();
        let Some(player) = persisted.players.get(ucid) else {
            return;
        };
        let side = player.side;
        let miz_gid = player
            .current_slot
            .as_ref()
            .and_then(|(s, _)| self.slot_info.get(s).map(|ifo| ifo.miz_gid));
        if let Some(miz_gid) = miz_gid {
            self.msgs()
                .panel_to_group(duration, false, miz_gid, msg);
        } else {
            self.msgs().panel_to_side(duration, false, side, msg);
        }
    }

    pub(super) fn set_cfg(
        &mut self,
        miz: &Miz,
        mizidx: &MizIndex,
        cfg: Arc<Cfg>,
        to_bg: UnboundedSender<Task>,
        fowl_miz_export: Arc<FowlMizExport>,
    ) -> Result<()> {
        self.to_bg = Some(to_bg);
        self.miz_idx = mizidx.clone();
        self.fowl_miz_export = fowl_miz_export;
        let check_unit_classification = || -> Result<()> {
            let mut not_classified = FxHashSet::default();
            for side in Side::ALL {
                let coa = miz.coalition(side)?;
                for country in coa.countries()? {
                    let country = country?;
                    for group in country
                        .planes()?
                        .into_iter()
                        .chain(country.helicopters()?)
                        .chain(country.vehicles()?)
                        .chain(country.ships()?)
                        .chain(country.statics()?)
                    {
                        let group = group?;
                        for unit in group.units()? {
                            let typ = unit?.typ()?;
                            if !cfg.unit_classification.contains_key(typ.as_str()) {
                                not_classified.insert(typ);
                            }
                        }
                    }
                }
            }
            if not_classified.is_empty() {
                Ok(())
            } else {
                bail!("unit types not classified {:?}", not_classified)
            }
        };
        check_unit_classification()?;
        for (typ, tags) in &cfg.unit_classification {
            let tier_count = [
                tags.contains(UnitTag::ShipCarrier),
                tags.contains(UnitTag::ShipWithHeliport),
                tags.contains(UnitTag::ShipNoHeliport),
            ]
            .into_iter()
            .filter(|b| *b)
            .count();
            if tier_count > 1 {
                warn!(
                    "unit_classification {typ:?}: multiple ship kill tier tags; \
                     use only one of ShipCarrier, ShipWithHeliport, ShipNoHeliport"
                );
            }
        }
        if let Some(VictoryCondition::MapOwned { fraction }) = cfg.auto_reset.map(|vc| vc.condition)
        {
            if fraction > 1. || fraction < 0. {
                bail!("auto_reset fraction must be between 0 and 1")
            }
        }
        for (side, template) in cfg.crate_template.iter() {
            miz.get_group_by_name(mizidx, GroupKind::Any, *side, template)?
                .ok_or_else(|| anyhow!("missing crate template {:?} {template}", side))?;
        }
        let points = cfg.points.is_some();
        for (side, deployables) in cfg.deployables.iter() {
            let repair_crate = maybe!(cfg.repair_crate, side, "side repair crate")?.clone();
            self.index_deployables_for_side(
                miz,
                mizidx,
                *side,
                repair_crate,
                &cfg.warehouse,
                points,
                deployables,
            )?
        }
        for (side, troops) in cfg.troops.iter() {
            let idx = Arc::make_mut(self.deployable_idx.entry(*side).or_default());
            for troop in troops {
                miz.get_group_by_name(mizidx, GroupKind::Any, *side, &troop.template)?
                    .ok_or_else(|| anyhow!("missing troop template {:?} {:?}", side, troop.name))?;
                if !points && troop.cost > 0 {
                    bail!(
                        "the points system is disabled but {} troops cost points",
                        troop.name
                    )
                }
                match idx.squads_by_name.entry(troop.name.clone()) {
                    Entry::Occupied(_) => bail!("duplicate squad name {}", troop.name),
                    Entry::Vacant(e) => e.insert(troop.clone()),
                };
            }
        }
        for (side, actions) in &cfg.actions {
            for (_, act) in actions {
                if !points && (act.cost > 0 || act.penalty.unwrap_or(0) > 0) {
                    bail!("the points system is disabled but {act:?} costs points")
                }
                match &act.kind {
                    ActionKind::Awacs(AwacsCfg {
                        plane: AiPlaneCfg { template, .. },
                        ..
                    })
                    | ActionKind::Bomber(BomberCfg {
                        plane: AiPlaneCfg { template, .. },
                        ..
                    })
                    | ActionKind::CruiseMissileSpawn(AiPlaneCfg { template, .. })
                    | ActionKind::Tanker(AiPlaneCfg { template, .. })
                    | ActionKind::Drone(DroneCfg {
                        plane: AiPlaneCfg { template, .. },
                        ..
                    })
                    | ActionKind::Fighters(AiPlaneCfg { template, .. })
                    | ActionKind::Attackers(AiPlaneCfg { template, .. })
                    | ActionKind::LogisticsRepair(AiPlaneCfg { template, .. })
                    | ActionKind::LogisticsTransfer(AiPlaneCfg { template, .. }) => {
                        miz.get_group_by_name(mizidx, GroupKind::Any, *side, template.as_str())?
                            .ok_or_else(|| anyhow!("missing template for action {act:?}"))?;
                    }
                    ActionKind::Deployable(DeployableCfg { name, plane }) => {
                        if let Some(AiPlaneCfg { template, .. }) = plane {
                            miz.get_group_by_name(
                                mizidx,
                                GroupKind::Any,
                                *side,
                                template.as_str(),
                            )?
                            .ok_or_else(|| anyhow!("missing template for action {act:?}"))?;
                        }
                        self.deployable_idx
                            .get(side)
                            .and_then(|idx| idx.deployables_by_name.get(name))
                            .ok_or_else(|| anyhow!("missing deployable for action {act:?}"))?;
                    }
                    ActionKind::Paratrooper(DeployableCfg {
                        name,
                        plane: Some(AiPlaneCfg { template, .. }),
                    }) => {
                        miz.get_group_by_name(mizidx, GroupKind::Any, *side, template.as_str())?
                            .ok_or_else(|| anyhow!("missing template for action {act:?}"))?;
                        self.deployable_idx
                            .get(side)
                            .and_then(|idx| idx.squads_by_name.get(name))
                            .ok_or_else(|| anyhow!("missing troop for action {act:?}"))?;
                    }
                    ActionKind::Paratrooper(DeployableCfg { name, plane: None }) => {
                        bail!("patroop mission {name} does not include an ai plane config")
                    }
                    ActionKind::AwacsWaypoint
                    | ActionKind::TankerWaypoint
                    | ActionKind::DroneWaypoint
                    | ActionKind::CruiseMissileWaypoint
                    | ActionKind::FighersWaypoint
                    | ActionKind::AttackersWaypoint
                    | ActionKind::Sead(_)
                    | ActionKind::SeadWaypoint
                    | ActionKind::Move(_)
                    | ActionKind::Rtb
                    | ActionKind::Start
                    | ActionKind::Status
                    | ActionKind::Rearm
                    | ActionKind::Nuke(_) => (),
                }
            }
        }
        self.objective_display_aliases =
            super::aliases::load_objective_display_aliases(miz)?;
        self.cfg = cfg;
        Ok(())
    }

    /// After `coalition.addGroup`, runtime `groupId` differs from the ME template. Client slots and
    /// `out_text_for_group` still use template ids from `init_objective_slots` until remapped.
    pub(super) fn remap_slot_miz_gid(&mut self, old: miz::GroupId, new: miz::GroupId) {
        if old == new {
            return;
        }
        for si in self.slot_info.values_mut() {
            if si.miz_gid == old {
                si.miz_gid = new;
            }
        }
        if let Some(slot) = self.slot_by_miz_gid.remove(&old) {
            self.slot_by_miz_gid.insert(new, slot);
        }
    }

    /// Destroy leftover DCS wrecks/units before DEP respawn (repair/rearm).
    fn clear_deployed_dcs_before_respawn<'lua>(
        &mut self,
        lua: MizLua<'lua>,
        persisted: &Persisted,
        group: &SpawnedGroup,
    ) {
        if !matches!(group.origin, DeployKind::Deployed { .. }) {
            return;
        }
        if let Some(oid) = self.object_id_by_gid.remove(&group.id) {
            self.gid_by_object_id.remove(&oid);
            if let Ok(g) = Group::get_instance(lua, &oid) {
                if g.is_exist().unwrap_or(false) {
                    let _ = g.destroy();
                }
            }
        }
        if let Ok(g) = Group::get_by_name(lua, group.name.as_str()) {
            if g.is_exist().unwrap_or(false) {
                let _ = g.destroy();
            }
        }
        for uid in &group.units {
            if let Some(id) = self.object_id_by_uid.remove(uid) {
                self.uid_by_object_id.remove(&id);
            }
            let Some(unit) = persisted.units.get(uid) else {
                continue;
            };
            if let Ok(u) = Unit::get_by_name(lua, unit.name.as_str()) {
                if u.is_exist().unwrap_or(false) {
                    let _ = u.destroy();
                }
            }
        }
    }

    pub(super) fn spawn_group<'lua>(
        &mut self,
        perf: &mut PerfInner,
        persisted: &Persisted,
        idx: &MizIndex,
        spctx: &SpawnCtx<'lua>,
        group: &SpawnedGroup,
        mission: Vec<MissionPoint<'lua>>,
    ) -> Result<Option<Spawned<'lua>>> {
        let ts = Utc::now();
        self.clear_deployed_dcs_before_respawn(spctx.lua(), persisted, group);
        let template = spctx
            .get_template(
                idx,
                GroupKind::Any,
                group.side,
                group.template_name.as_str(),
            )
            .with_context(|| format_compact!("getting template {}", group.template_name))?;
        template.group.set("lateActivation", false)?;
        template.group.set("hidden", false)?;
        template.group.set_name(group.name.clone())?;
        if mission.len() > 0 {
            template
                .group
                .route()
                .context("getting route")?
                .set_points(mission)
                .context("setting points")?;
        }
        let mut points: SmallVec<[Vector2; 16]> = smallvec![];
        let mut unit_pool: Vec<&SpawnedUnit> = group
            .units
            .into_iter()
            .filter_map(|uid| {
                persisted.units.get(uid).and_then(|u| {
                    points.push(u.pos);
                    if u.dead {
                        None
                    } else {
                        Some(u)
                    }
                })
            })
            .collect();
        let alive = {
            let units = template.group.units().context("getting units")?;
            let mut i = 1;
            while i as usize <= units.len() {
                let unit = units.get(i)?;
                let uname = unit.name()?;
                let j = unit_pool
                    .iter()
                    .position(|su| su.template_name.as_str() == uname.as_str());
                match j {
                    None => units.remove(i)?,
                    Some(j) => {
                        let su = unit_pool.remove(j);
                        if su.tags.contains(UnitTag::AWACS) {
                            let stn = String::from(format_compact!("{:005o}", self.awacs_stn));
                            if let Ok(props) = unit.raw_get::<_, LuaTable>("AddPropAircraft") {
                                self.awacs_stn -= 1;
                                props.raw_set("STN_L16", stn)?;
                            }
                        }
                        unit.raw_remove("unitId")?;
                        unit.set_pos(su.pos)?;
                        unit.set_alt(su.position.p.y)?;
                        unit.set_heading(su.heading)?;
                        unit.set_name(su.name.clone())?;
                        if let DeployKind::Crate { spec, .. } = &group.origin {
                            // ED F8 / sling require Cargos + canCargo + mass (Hoggit / CTLD).
                            let _ = unit.raw_set("canCargo", true);
                            let _ = unit.raw_set("category", "Cargos");
                            let _ = unit.raw_set("mass", spec.weight.max(100) as f64);
                        }
                        if let Err(e) = super::ai_air::apply_persisted_crate_ship_link(
                            spctx.lua(),
                            persisted,
                            &self.global_pad_templates,
                            group,
                            &unit,
                        ) {
                            log::warn!(
                                "crate ship link for {} skipped: {e:#}",
                                su.name
                            );
                        }
                        i += 1;
                    }
                }
            }
            units.len() > 0
        };
        if !alive {
            record_perf(&mut perf.spawn, ts);
            Ok(None)
        } else {
            if points.is_empty() {
                bail!(
                    "spawn_group: no persisted positions for group {:?} template {:?}",
                    group.name,
                    group.template_name
                );
            }
            let point = centroid2d(points.iter().map(|p| *p));
            template.group.set_pos(point)?;
            let activate_gci = me_route_activate_gci(&template.group);
            if matches!(group.origin, DeployKind::Deployed { .. }) {
                let radius = points
                    .iter()
                    .map(|p| {
                        let dx = p.x - point.x;
                        let dy = p.y - point.y;
                        dx * dx + dy * dy
                    })
                    .fold(0f64, f64::max)
                    .sqrt()
                    .max(50.0)
                    * 1.10;
                if let Err(e) = spctx.remove_junk(point, radius) {
                    warn!(
                        "removeJunk before DEP respawn {}: {e:#}",
                        group.template_name
                    );
                }
            }
            let spawned = spctx
                .spawn(template)
                .with_context(|| format_compact!("spawning template {}", group.template_name))?;
            match &spawned {
                Spawned::Static => (),
                Spawned::Group(g) => {
                    let oid = g.object_id()?;
                    self.object_id_by_gid.insert(group.id, oid.clone());
                    self.gid_by_object_id.insert(oid, group.id);
                    if let Ok(tpl) = spctx.get_template_ref(
                        idx,
                        GroupKind::Any,
                        group.side,
                        group.template_name.as_str(),
                    ) {
                        let old_gid = tpl.group.id()?;
                        let new_gid = g.id()?;
                        if old_gid != new_gid {
                            self.remap_slot_miz_gid(old_gid, new_gid);
                        }
                    }
                    if let Some(gci) = activate_gci {
                        if let Err(e) = push_activate_gci(g, gci) {
                            warn!(
                                "ActivateGCI after spawn of {}: {e:#}",
                                group.template_name
                            );
                        }
                    }
                }
            }
            record_perf(&mut perf.spawn, ts);
            Ok(Some(spawned))
        }
    }
}

#[derive(Clone, Copy)]
struct ActivateGciParams {
    channel: i64,
    radius: f64,
    x: f64,
    y: f64,
}

/// ME ActivateGCI keeps template unitId; DEP addGroup assigns a new one.
/// ME multi Invisible FARP: `{pad}-1`…; legacy static slots: `{pad}-HP-…`.
pub(crate) fn pad_template_extra_unit_name_ok(pad: &str, uname: &str) -> bool {
    let Some(rest) = uname.strip_prefix(pad).and_then(|s| s.strip_prefix('-')) else {
        return false;
    };
    (!rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())) || rest.starts_with("HP-")
}

/// Ground DEP pad airbase name vs CFG `pad_template` (anchor or `{pad}-N` / `{pad}-HP-…`).
/// Runtime live pads use `{meName}-LIVE`.
pub(crate) fn ground_dep_pad_airbase_kind(
    pad_template: &str,
    airbase_name: &str,
) -> Option<GroundDepPadAirbaseKind> {
    let name = airbase_name.strip_suffix("-LIVE").unwrap_or(airbase_name);
    if name == pad_template {
        Some(GroundDepPadAirbaseKind::Anchor)
    } else if pad_template_extra_unit_name_ok(pad_template, name) {
        Some(GroundDepPadAirbaseKind::Sibling)
    } else if name.starts_with(pad_template)
        && name.as_bytes().get(pad_template.len()) == Some(&b'-')
    {
        // Belts/suspenders for odd ME suffixes beyond `-N` / `-HP-`.
        Some(GroundDepPadAirbaseKind::Sibling)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GroundDepPadAirbaseKind {
    Anchor,
    Sibling,
}

fn me_route_activate_gci(group: &miz::Group) -> Option<ActivateGciParams> {
    let route: LuaTable = group.raw_get("route").ok()?;
    let points: LuaTable = route.raw_get("points").ok()?;
    for pair in points.pairs::<i64, LuaTable>() {
        let (_, point) = pair.ok()?;
        let Ok(task) = point.raw_get::<_, LuaTable>("task") else {
            continue;
        };
        let Ok(params) = task.raw_get::<_, LuaTable>("params") else {
            continue;
        };
        let Ok(tasks) = params.raw_get::<_, LuaTable>("tasks") else {
            continue;
        };
        for tpair in tasks.pairs::<i64, LuaTable>() {
            let (_, t) = tpair.ok()?;
            let Ok(id) = t.raw_get::<_, String>("id") else {
                continue;
            };
            if id.as_str() != "WrappedAction" {
                continue;
            }
            let Ok(tparams) = t.raw_get::<_, LuaTable>("params") else {
                continue;
            };
            let Ok(action) = tparams.raw_get::<_, LuaTable>("action") else {
                continue;
            };
            let Ok(aid) = action.raw_get::<_, String>("id") else {
                continue;
            };
            if aid.as_str() != "ActivateGCI" {
                continue;
            }
            let Ok(ap) = action.raw_get::<_, LuaTable>("params") else {
                continue;
            };
            let channel: i64 = ap.raw_get("channel").ok()?;
            let radius: f64 = ap.raw_get("radius").ok()?;
            let x: f64 = ap.raw_get("x").unwrap_or(0.);
            let y: f64 = ap.raw_get("y").unwrap_or(0.);
            return Some(ActivateGciParams {
                channel,
                radius,
                x,
                y,
            });
        }
    }
    None
}

fn push_activate_gci(g: &Group, gci: ActivateGciParams) -> Result<()> {
    let unit = g.get_unit(1).context("GCI group unit")?;
    let unit_id = unit.id().context("GCI unit id")?;
    g.get_controller()
        .context("GCI controller")?
        .set_command(Command::ActivateGCI {
            channel: gci.channel,
            radius: gci.radius,
            unit: unit_id,
            x: gci.x,
            y: gci.y,
        })
        .context("ActivateGCI setCommand")?;
    info!(
        "ActivateGCI channel={} radius={} unitId={} group={}",
        gci.channel,
        gci.radius,
        unit_id.inner(),
        g.get_name().unwrap_or_else(|_| String::from("?"))
    );
    Ok(())
}
