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
    campaign_stats,
    campaign_top10,
    dynamic_cargo::DynamicCargoCrate,
    group::{SpawnedGroup, SpawnedUnit},
    objective::Objective,
    player::{Player, WebLinkGate},
    Map, MapM, MapS, Set, SetM, SetS,
};
use bfprotocols::db::{
    group::{GroupId, UnitId},
    objective::ObjectiveId,
};
use chrono::{DateTime, Utc};
use dcso3::{coalition::Side, net::Ucid, String};
use serde_derive::{Deserialize, Serialize};

/// DEP repair/rearm waiting for `repair_rearm_delay_secs` (survives mission reload).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingRepairRespawn {
    pub due: DateTime<Utc>,
    pub by: Ucid,
    pub name: String,
    /// Troop helo-rearm delay (vs crate repair/rearm).
    #[serde(default)]
    pub helo_rearm: bool,
}

/// Carrier-only last stand (persists across mission reloads).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CarrierLastStand {
    /// Campaign round counter (bumped on each resumed mission start when auto_reset).
    #[serde(default)]
    pub round: u32,
    /// Side that owns only naval carriers and no AB/FOB/LO.
    #[serde(default)]
    pub side: Option<Side>,
    /// Round when last stand began (inclusive).
    #[serde(default)]
    pub started_round: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Persisted {
    pub groups: Map<GroupId, SpawnedGroup>,
    pub units: Map<UnitId, SpawnedUnit>,
    pub groups_by_name: Map<String, GroupId>,
    pub units_by_name: Map<String, UnitId>,
    pub groups_by_side: MapS<Side, Set<GroupId>>,
    pub deployed: SetM<GroupId>,
    pub farps: SetS<ObjectiveId>,
    pub crates: SetM<GroupId>,
    pub troops: SetM<GroupId>,
    #[serde(default)]
    pub csar_pilots: SetM<GroupId>,
    pub jtacs: SetM<GroupId>,
    pub ewrs: SetS<GroupId>,
    #[serde(default)]
    pub actions: SetS<GroupId>,
    pub objectives: MapM<ObjectiveId, Objective>,
    pub objectives_by_name: MapM<String, ObjectiveId>,
    pub objectives_by_group: MapM<GroupId, ObjectiveId>,
    pub players: Map<Ucid, Player>,
    /// Dashboard `-linkme` gate (persists across reconnects / mission reloads).
    #[serde(default)]
    pub web_link_gates: Map<Ucid, WebLinkGate>,
    #[serde(default)]
    pub logistics_hubs: SetS<ObjectiveId>,
    #[serde(default)]
    pub nukes_used: u32,
    #[serde(default)]
    pub logistics_ticks_since_delivery: u32,
    #[serde(default)]
    pub oid: i64,
    #[serde(default)]
    pub gid: i64,
    #[serde(default)]
    pub uid: i64,
    #[serde(default)]
    pub migrated_v0: bool,
    #[serde(default)]
    pub campaign_stats: campaign_stats::CampaignStats,
    #[serde(default)]
    pub campaign_top10: campaign_top10::CampaignTop10,
    #[serde(default)]
    pub dynamic_cargo_crates: MapM<String, DynamicCargoCrate>,
    #[serde(default)]
    pub dynamic_cargo_next_index: MapS<Side, u64>,
    /// Last `setmission.setmissionweather` profile index (None = use CFG `weather_start_index`).
    #[serde(default)]
    pub setmission_weather_index: Option<u32>,
    /// DEP groups awaiting delayed repair/rearm respawn.
    #[serde(default)]
    pub pending_repair_respawn: MapM<GroupId, PendingRepairRespawn>,
    /// Ambient + reactive AI opposition waves / budgets (survive round restart).
    #[serde(default)]
    pub ai_opposition: crate::ai_opposition::AiOppositionState,
    /// Carrier-only last stand deadline (survives round restart).
    #[serde(default)]
    pub carrier_last_stand: CarrierLastStand,
}

impl Persisted {
    pub fn players(&self) -> &Map<Ucid, Player> {
        &self.players
    }
}
