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
    Context,
    bg::Task,
    db::{
        Db, SetS,
        front_line::export_water_grid,
        group::DeployKind,
        objective::Objective,
    },
    msgq::MsgTyp,
    objective_mut, return_lives,
    spawnctx::{SpawnCtx, SpawnLoc},
};
use anyhow::{Context as AnyhowContext, Result, anyhow, bail};
use bfprotocols::{
    api::{
        Briefing, CampaignState, ObjectiveDetails, ObjectiveInfo,
    },
    cfg::{Cfg, DeployableKind},
    db::{
        group::GroupId,
        objective::{ObjectiveId, ObjectiveKind},
    },
    perf::Perf,
    stats::Stat,
};
use chrono::prelude::*;
use compact_str::format_compact;
use dcso3::{
    LuaEnv, MizLua, String, Vector2,
    airbase::Airbase,
    coalition::Side,
    degrees_to_radians,
    lfs::Lfs,
    net::{Net, PlayerId, Ucid},
    object::DcsObject,
    perf::Perf as ApiPerf,
    pointing_towards2,
    trigger::{MarkId, Trigger},
    unit::Unit,
    value_to_json,
    world::World,
};
use enumflags2::BitFlags;
use log::{error, info, warn};
use mlua::Value;
use netidx::publisher::Value as NetIdxValue;
use parking_lot::{Condvar, Mutex};
use regex::{Regex, RegexBuilder};
use serde_json::{Value as JsonValue, json};
use smallvec::{SmallVec, smallvec};
use std::{
    collections::HashMap,
    mem,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

#[derive(Debug, Clone, Copy)]
pub enum WarehouseKind {
    Objective,
    DCS,
}

impl FromStr for WarehouseKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> std::prelude::v1::Result<Self, Self::Err> {
        match s {
            "objective" => Ok(Self::Objective),
            "dcs" => Ok(Self::DCS),
            x => bail!("unknown warehouse kind {x}"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum AdminResult {
    Shutdown,
    Continue,
}

#[derive(Debug, Clone)]
pub enum AdminCommand {
    Help,
    ReduceInventory {
        airbase: String,
        amount: u8,
    },
    TransferSupply {
        from: String,
        to: String,
    },
    LogisticsTickNow,
    LogisticsDeliverNow,
    Repair {
        airbase: String,
    },
    Tim {
        key: String,
        size: usize,
        alt: Option<isize>,
    },
    Spawn {
        key: String,
    },
    SideSwitch {
        side: Side,
        player: String,
    },
    Ban {
        player: String,
        until: Option<DateTime<Utc>>,
    },
    Unban {
        player: String,
    },
    Kick {
        player: String,
    },
    Connected,
    Banned,
    Search {
        expr: Regex,
    },
    LogWarehouse {
        kind: WarehouseKind,
        airbase: String,
    },
    Logdesc,
    ResetLives {
        player: String,
    },
    AddAdmin {
        player: String,
    },
    RemoveAdmin {
        player: String,
    },
    Balance {
        player: String,
    },
    SetPoints {
        amount: i32,
        player: String,
    },
    Delete {
        group: GroupId,
    },
    Deslot {
        player: String,
    },
    Remark {
        objective: String,
    },
    Reset {
        winner: Option<Side>,
    },
    Shutdown,
    AirbaseExport,
    ScanWater,
    // Dashboard / bfdb live query API (netidx)
    QueryObjectives,
    QueryObjective {
        name: String,
    },
    QueryCampaignState,
    /// Dashboard ADMIN: free-join counters for unlinked pilots
    QueryWebLinkGates,
    QueryPerf,
    QueryBriefing {
        side: Side,
    },
    /// Attrition cockpit: DCS `net.get_my_player_id()` → UCID
    ResolvePlayerId {
        id: PlayerId,
    },
    /// Attrition cockpit: JSON list of friendly JTACs for a player
    JtacList {
        ucid: Ucid,
    },
    /// Attrition cockpit: run one F10-parity JTAC action (JSON body)
    JtacAction {
        ucid: Ucid,
        body: std::string::String,
    },
    /// Attrition cockpit: cargo/troops catalogue for the calling player (JSON)
    CargoList {
        ucid: Ucid,
    },
    /// Attrition cockpit: run one F10-parity cargo/troops action (JSON body)
    CargoAction {
        ucid: Ucid,
        body: std::string::String,
    },
    /// Attrition cockpit: MAIN panel (name, lives, points, time, transfer targets)
    MainList {
        ucid: Ucid,
    },
    /// Attrition cockpit: transfer points to player or objective (JSON body)
    MainTransfer {
        ucid: Ucid,
        body: std::string::String,
    },
    /// Attrition cockpit: INFO panel (live CFG rules + DEP/troop tables for player side)
    InfoList {
        ucid: Ucid,
    },
    /// Dashboard MY PROFILE: side + remaining side_switches for a UCID
    PlayerSideInfo {
        ucid: Ucid,
    },
    /// Dashboard MY PROFILE: player self side-switch (respects CFG side_switches)
    PlayerSideSwitch {
        ucid: Ucid,
        side: Side,
    },
    /// bfdb: mark one UCID as dashboard-linked (after successful -linkme claim)
    MarkWebLinked {
        ucid: Ucid,
    },
    /// bfdb admin: clear linked flag + free-join counter for a UCID
    ClearWebLinked {
        ucid: Ucid,
    },
    /// bfdb heartbeat: full linked-UCID set (JSON); enables fail-open enforcement
    WebLinkSync {
        ucids: Vec<Ucid>,
    },
}

impl AdminCommand {
    pub fn help() -> &'static [&'static str] {
        &[
            "reduce <objective> <percent>: reduce supplies at objective by <percent>",
            "transfer <from-objective> <to-objective>: transfer supplies between two objectives",
            "tick: execute a logistics tick now",
            "deliver: execute a logistics delivery now",
            "repair <airbase>: repair one step at the specified airbase",
            "tim <key> [size] [alt]: create explosions of [size] default 3000 at every f10 mark with text <key>",
            "spawn <key>: spawn at f10 mark. <key> <troop|deployable> <side> <heading> <name>",
            "switch <side> <alias|playerid|ucid>: force side switch a player",
            "ban <duration|forever> <alias|playerid|ucid>: kick a player and ban them. e.g. ban 10days D4n",
            "unban <alias|ucid>: unban a player",
            "kick <alias|playerid|ucid>: kick a player",
            "reset-lives <alias|playerid|ucid>",
            "connected: list connected players",
            "banned: list banned players",
            "search <regex>: search the player list by regular expression",
            "log-warehouse <objective|dcs> <airbase>: write the contents of the selected warehouse to the log file",
            "log-desc: write the getDesc of the plane you are currently in to the log file",
            "add-admin <player>: make the specified player a server admin",
            "remove-admin <player>: remove the specified player from the admin list",
            "balance <player>: show <player>'s point balance",
            "set-points <n> <player>: set <player>'s point balance to <n>",
            "delete <groupid>: delete deployed group, now with 100% less mess",
            "deslot <player>: force <player> to spectators",
            "remark <obj>: force refresh the markup on objective",
            "reset [winner]: shutdown the server and reset the campaign state",
            "shutdown: shutdown the server",
            "airbaseexport: export runtime airbase IDs and warehouse links",
            "scanwater: export front-line water grid near objectives",
        ]
    }
}

impl FromStr for AdminCommand {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        if s.trim() == "help" {
            Ok(Self::Help)
        } else if let Some(s) = s.strip_prefix("reduce ") {
            match s.split_once(" ") {
                None => bail!("reduce <airbase> <amount>"),
                Some((airbase, amount)) => {
                    let amount = amount.parse::<u8>()?;
                    Ok(Self::ReduceInventory {
                        airbase: String::from(airbase),
                        amount,
                    })
                }
            }
        } else if let Some(s) = s.strip_prefix("transfer ") {
            match s.split_once(" ") {
                None => bail!("transfer <from> <to>"),
                Some((from, to)) => Ok(Self::TransferSupply {
                    from: from.into(),
                    to: to.into(),
                }),
            }
        } else if let Some(_) = s.strip_prefix("tick") {
            Ok(Self::LogisticsTickNow)
        } else if let Some(_) = s.strip_prefix("deliver") {
            Ok(Self::LogisticsDeliverNow)
        } else if let Some(s) = s.strip_prefix("repair ") {
            Ok(Self::Repair { airbase: s.into() })
        } else if let Some(s) = s.strip_prefix("tim ") {
            match &s.split(" ").collect::<SmallVec<[&str; 4]>>()[..] {
                [] => Ok(Self::Tim {
                    key: String::from(s),
                    size: 3000,
                    alt: None,
                }),
                [key, size] => {
                    let size = size.parse::<usize>()?;
                    Ok(Self::Tim {
                        key: String::from(*key),
                        size,
                        alt: None,
                    })
                }
                [key, size, alt] => {
                    let size = size.parse::<usize>()?;
                    let alt = alt.parse::<isize>()?;
                    Ok(Self::Tim {
                        key: String::from(*key),
                        size,
                        alt: Some(alt),
                    })
                }
                _ => bail!("tim <mark> [size] [alt]"),
            }
        } else if let Some(s) = s.strip_prefix("spawn ") {
            Ok(Self::Spawn { key: s.into() })
        } else if let Some(s) = s.strip_prefix("switch ") {
            match s.split_once(" ") {
                None => bail!("switch <side> <player>"),
                Some((side, player)) => {
                    let side = side.parse::<Side>()?;
                    Ok(Self::SideSwitch {
                        side,
                        player: player.into(),
                    })
                }
            }
        } else if let Some(s) = s.strip_prefix("ban ") {
            match s.split_once(" ") {
                None => bail!("ban <duration|forever> <alias|id|ucid>"),
                Some((dur, player)) => {
                    let until = if dur == "forever" {
                        None
                    } else {
                        let dur = humantime::Duration::from_str(dur)?;
                        Some(Utc::now() + chrono::Duration::seconds(dur.as_secs() as i64))
                    };
                    Ok(Self::Ban {
                        player: player.into(),
                        until,
                    })
                }
            }
        } else if let Some(s) = s.strip_prefix("unban ") {
            Ok(Self::Unban { player: s.into() })
        } else if let Some(s) = s.strip_prefix("kick ") {
            Ok(Self::Kick { player: s.into() })
        } else if let Some(_) = s.strip_prefix("connected") {
            Ok(Self::Connected)
        } else if let Some(_) = s.strip_prefix("banned") {
            Ok(Self::Banned)
        } else if let Some(s) = s.strip_prefix("search ") {
            Ok(Self::Search {
                expr: RegexBuilder::new(s).case_insensitive(true).build()?,
            })
        } else if let Some(s) = s.strip_prefix("log-warehouse ") {
            match s.split_once(" ") {
                None => bail!("log-warehouse <objective|dcs> <airbase>"),
                Some((kind, airbase)) => Ok(Self::LogWarehouse {
                    kind: kind.parse()?,
                    airbase: String::from(airbase),
                }),
            }
        } else if let Some(_) = s.strip_prefix("log-desc") {
            Ok(Self::Logdesc)
        } else if let Some(s) = s.strip_prefix("reset-lives ") {
            Ok(Self::ResetLives { player: s.into() })
        } else if let Some(_) = s.strip_prefix("shutdown") {
            Ok(Self::Shutdown)
        } else if s.trim() == "airbaseexport" {
            Ok(Self::AirbaseExport)
        } else if s.trim() == "scanwater" {
            Ok(Self::ScanWater)
        } else if let Some(s) = s.strip_prefix("add-admin ") {
            Ok(Self::AddAdmin { player: s.into() })
        } else if let Some(s) = s.strip_prefix("remove-admin ") {
            Ok(Self::RemoveAdmin { player: s.into() })
        } else if let Some(s) = s.strip_prefix("balance ") {
            Ok(Self::Balance { player: s.into() })
        } else if let Some(s) = s.strip_prefix("set-points ") {
            match s.split_once(" ") {
                None => bail!("set-points: <amount> <player>"),
                Some((amount, player)) => Ok(Self::SetPoints {
                    amount: amount.parse::<i32>()?,
                    player: player.into(),
                }),
            }
        } else if let Some(s) = s.strip_prefix("delete ") {
            Ok(Self::Delete { group: s.parse()? })
        } else if let Some(s) = s.strip_prefix("deslot ") {
            Ok(Self::Deslot { player: s.into() })
        } else if let Some(s) = s.strip_prefix("remark ") {
            Ok(Self::Remark {
                objective: s.into(),
            })
        } else if let Some(s) = s.strip_prefix("reset") {
            let s = s.trim();
            let winner = if s.is_empty() {
                None
            } else {
                Some(Side::from_str(s)?)
            };
            Ok(Self::Reset { winner })
        } else {
            bail!("unknown command {s}")
        }
    }
}

fn admin_spawn(ctx: &mut Context, lua: MizLua, id: Option<PlayerId>, key: String) -> Result<()> {
    let mut to_remove: SmallVec<[MarkId; 8]> = smallvec![];
    let act = Trigger::singleton(lua)?.action()?;
    let spctx = SpawnCtx::new(lua)?;
    let key = format_compact!("{} ", key);
    let ucid = match id {
        None => Ucid::default(),
        Some(id) => {
            ctx.connected
                .get(&id)
                .ok_or_else(|| anyhow!("unknown admin"))?
                .ucid
        }
    };
    enum Kind {
        Troop,
        Deployable,
    }
    impl FromStr for Kind {
        type Err = anyhow::Error;

        fn from_str(s: &str) -> std::prelude::v1::Result<Self, Self::Err> {
            match s {
                "troop" => Ok(Kind::Troop),
                "deployable" => Ok(Kind::Deployable),
                s => bail!("invalid kind, expected troop or deployable got {s}"),
            }
        }
    }
    for mk in World::singleton(lua)?
        .get_mark_panels()
        .context("getting marks")?
    {
        let mk = mk?;
        if mk.text.starts_with(key.as_str()) {
            to_remove.push(mk.id);
            let spec = mk.text.as_str().strip_prefix(key.as_str()).unwrap();
            let mut iter = spec.splitn(4, " ");
            let kind = iter
                .next()
                .ok_or_else(|| {
                    anyhow!(
                        "spawn mark '{}' missing kind expected troop or deployable",
                        spec
                    )
                })?
                .parse::<Kind>()?;
            let side = iter
                .next()
                .ok_or_else(|| anyhow!("spawn mark {} missing side", spec))?;
            let side = side.parse::<Side>().with_context(|| {
                format_compact!("error parsing {} as a side in mark {}", side, spec)
            })?;
            let heading = iter
                .next()
                .ok_or_else(|| anyhow!("spawn mark {} missing heading", spec))?;
            let heading = degrees_to_radians(heading.parse::<u32>().with_context(|| {
                format_compact!("error parsing {} as a heading in mark {}", heading, spec)
            })? as f64);
            let name = iter
                .next()
                .ok_or_else(|| anyhow!("spawn mark {} missing name of the thing to spawn", spec))?;
            let pos = Vector2::new(mk.pos.x, mk.pos.z);
            let loc = SpawnLoc::AtPos {
                pos,
                offset_direction: pointing_towards2(heading),
                group_heading: heading,
            };
            match kind {
                Kind::Troop => {
                    let specs = ctx
                        .db
                        .ephemeral
                        .cfg
                        .troops
                        .get(&side)
                        .ok_or_else(|| anyhow!("no troops on {side}"))?;
                    let spec = specs
                        .iter()
                        .find(|tr| tr.name.as_str() == name)
                        .ok_or_else(|| anyhow!("no troop called {name} on {side}"))?
                        .clone();
                    let origin = DeployKind::Troop {
                        player: ucid,
                        moved_by: None,
                        spec: spec.clone(),
                        origin: None,
                        cost_fraction: 1.,
                        ship_hub: None,
                        ship_offsets: None,
                    };
                    ctx.db
                        .add_and_queue_group(
                            &spctx,
                            &ctx.idx,
                            side,
                            loc,
                            &spec.template,
                            origin,
                            BitFlags::empty(),
                            None,
                            None,
                            None,
                        )
                        .context("adding group")?;
                }
                Kind::Deployable => {
                    let specs = ctx
                        .db
                        .ephemeral
                        .cfg
                        .deployables
                        .get(&side)
                        .ok_or_else(|| anyhow!("no deployables on {side}"))?;
                    let spec = specs
                        .iter()
                        .find(|dp| dp.path.ends_with(&[String::from(name)]))
                        .ok_or_else(|| anyhow!("no deployable called {name} on {side}"))?
                        .clone();
                    match &spec.kind {
                        DeployableKind::Objective(parts) => {
                            ctx.db
                                .add_farp(lua, &spctx, &ctx.idx, side, pos, &spec, parts)
                                .context("adding farp")?;
                        }
                        DeployableKind::Group { template } => {
                            let origin = DeployKind::Deployed {
                                player: ucid,
                                moved_by: None,
                                spec: spec.clone(),
                                cost_fraction: 1.,
                                origin: None,
                            };
                            let (n, _) = ctx.db.number_deployed(side, name)?;
                            let spawn_group_label: Option<std::string::String> =
                                if spec.limit > 1 {
                                    let i = n;
                                    Some(if i == 0 {
                                        template.to_string()
                                    } else {
                                        format!("{}-{}", template.as_str(), i)
                                    })
                                } else {
                                    None
                                };
                            ctx.db
                                .add_and_queue_group(
                                    &spctx,
                                    &ctx.idx,
                                    side,
                                    loc,
                                    template.as_str(),
                                    origin,
                                    BitFlags::empty(),
                                    None,
                                    spawn_group_label.as_deref(),
                                    None,
                                )
                                .context("adding group")?;
                        }
                    }
                }
            }
        }
    }
    for id in to_remove {
        act.remove_mark(id).context("removing mark")?;
    }
    Ok(())
}

pub(super) fn get_player_ucid<'a>(ctx: &'a Context, key: &str) -> Result<Ucid> {
    if let Ok(id) = key.parse::<PlayerId>() {
        if let Some(ifo) = ctx.connected.get(&id) {
            return Ok(ifo.ucid.clone());
        }
    }
    if let Ok(ucid) = key.parse::<Ucid>() {
        if ctx.db.player(&ucid).is_some() {
            return Ok(ucid);
        }
    }
    enum Matcher<'a> {
        Re(Regex),
        Exact(&'a str),
    }
    impl<'a> Matcher<'a> {
        fn is_match(&self, candidate: &str) -> bool {
            match self {
                Self::Re(re) => re.is_match(candidate),
                Self::Exact(s) => *s == candidate,
            }
        }
    }
    let expr = match RegexBuilder::new(key).case_insensitive(true).build() {
        Ok(re) => Matcher::Re(re),
        Err(_) => Matcher::Exact(key),
    };
    let mut candidates: SmallVec<[(&Ucid, &String); 32]> = {
        ctx.db
            .persisted
            .players()
            .into_iter()
            .filter(|(_, player)| {
                player
                    .alts
                    .into_iter()
                    .any(|alt| expr.is_match(alt.as_str()))
            })
            .map(|(ucid, player)| (ucid, &player.name))
            .collect()
    };
    if candidates.len() == 1 {
        return Ok(candidates.pop().unwrap().0.clone());
    } else if candidates.len() > 1 {
        bail!("multiple matching candidates {:?}", candidates)
    }
    bail!("no player found for alias, player id, or ucid \"{}\"", key)
}

pub fn get_airbase(db: &Db, name: &str) -> Result<ObjectiveId> {
    let name = name.trim();
    if name.is_empty() {
        bail!("empty objective name");
    }
    for (oid, obj) in db.objectives() {
        if obj.name.as_str() == name {
            return Ok(*oid);
        }
    }
    for (oid, obj) in db.objectives() {
        if db.objective_display_name(obj).as_str() == name {
            return Ok(*oid);
        }
    }
    let mut short: SmallVec<[(ObjectiveId, String); 8]> = smallvec![];
    for (oid, obj) in db.objectives() {
        if db.objective_matches_chat_name(obj, name) {
            short.push((*oid, obj.name.clone()));
        }
    }
    match short.len() {
        0 => {}
        1 => return Ok(short[0].0),
        _ => bail!("multiple objectives match {name}, matches: {short:?}"),
    }
    let re = RegexBuilder::new(name)
        .case_insensitive(true)
        .build()
        .context("building regex")?;
    let mut candidates: SmallVec<[(ObjectiveId, String); 32]> = smallvec![];
    for (oid, obj) in db.objectives() {
        if re.is_match(obj.name.as_str()) || re.is_match(db.objective_display_name(obj).as_str()) {
            candidates.push((*oid, obj.name.clone()));
        }
    }
    if candidates.len() == 0 {
        bail!("no objective name matches {name}")
    } else if candidates.len() == 1 {
        Ok(candidates[0].0)
    } else {
        bail!("multiple objectives match {name}, matches: {candidates:?}")
    }
}

fn admin_sideswitch(ctx: &mut Context, lua: MizLua, side: Side, name: String) -> Result<()> {
    let ucid = get_player_ucid(ctx, name.as_str())?;
    let display = ctx
        .db
        .player(&ucid)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| name.clone());
    ctx.db.force_sideswitch_player(&ucid, side)?;
    crate::chatcmd::sideswitch_success(ctx, lua, display, side);
    Ok(())
}

fn with_mut_cfg<F: FnOnce(&mut Cfg) -> Result<()>>(ctx: &mut Context, f: F) -> Result<()> {
    {
        let cfg = Arc::make_mut(&mut ctx.db.ephemeral.cfg);
        f(cfg)?
    }
    let cfg = Arc::clone(&ctx.db.ephemeral.cfg);
    ctx.do_bg_task(Task::SaveConfig(ctx.cfg_base_path.clone(), cfg));
    Ok(())
}

fn admin_ban(
    ctx: &mut Context,
    lua: MizLua,
    until: Option<DateTime<Utc>>,
    name: &String,
) -> Result<()> {
    let ucid = get_player_ucid(ctx, name.as_str())?;
    let name = ctx
        .db
        .player(&ucid)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| name.clone());
    with_mut_cfg(ctx, |cfg| {
        cfg.banned.insert(ucid.clone(), (until, name));
        Ok(())
    })?;
    if let Some(id) = ctx.connected.id_by_ucid.get(&ucid) {
        let msg = match until {
            None => format_compact!("you are banned forever"),
            Some(ts) => format_compact!("you are banned until {}", ts),
        };
        Net::singleton(lua)?.kick(*id, msg.into())?;
    }
    Ok(())
}

fn admin_kick(ctx: &mut Context, lua: MizLua, name: &String) -> Result<()> {
    let ucid = get_player_ucid(ctx, name.as_str())?;
    let id = match ctx.connected.id_by_ucid.get(&ucid) {
        None => bail!("no connected player found, is {name} on the server?"),
        Some(id) => *id,
    };
    Net::singleton(lua)?.kick(id, "you have been kicked by an admin".into())
}

// FreeDanielUnjustifiedBan
fn admin_unban(ctx: &mut Context, name: &String) -> Result<()> {
    let ucid = get_player_ucid(ctx, name.as_str())?;
    with_mut_cfg(ctx, |cfg| match cfg.banned.remove(&ucid) {
        None => bail!("was not banned"),
        Some(_) => Ok(()),
    })
}

fn admin_list_banned(ctx: &Context) -> SmallVec<[(Ucid, String, Option<DateTime<Utc>>); 16]> {
    ctx.db
        .ephemeral
        .cfg
        .banned
        .iter()
        .map(|(ucid, (until, name))| (ucid.clone(), name.clone(), *until))
        .collect()
}

fn admin_list_connected(ctx: &Context) -> SmallVec<[(PlayerId, Ucid, String); 64]> {
    ctx.connected
        .info_by_player_id
        .iter()
        .map(|(id, ifo)| (*id, ifo.ucid.clone(), ifo.name.clone()))
        .collect()
}

fn admin_search(
    ctx: &Context,
    expr: Regex,
) -> SmallVec<[(Option<PlayerId>, Ucid, SetS<String>); 64]> {
    ctx.db
        .persisted
        .players()
        .into_iter()
        .filter_map(|(ucid, player)| {
            if player
                .alts
                .into_iter()
                .any(|name| expr.is_match(name.as_str()))
            {
                Some((
                    ctx.connected.id_by_ucid.get(ucid).map(|id| *id),
                    ucid.clone(),
                    player.alts.clone(),
                ))
            } else {
                None
            }
        })
        .collect()
}

fn admin_log_desc(ctx: &Context, lua: MizLua, ucid: &Ucid) -> Result<()> {
    let slot = &ctx
        .db
        .player(ucid)
        .ok_or_else(|| anyhow!("no such player {ucid}"))?
        .current_slot
        .as_ref()
        .ok_or_else(|| anyhow!("player {ucid} isn't in a slot"))?
        .0;
    let id = ctx
        .db
        .ephemeral
        .get_object_id_by_slot(&slot)
        .ok_or_else(|| anyhow!("player {ucid} unit not found"))?;
    let unit = Unit::get_instance(lua, &id).context("getting unit")?;
    let desc = Value::Table(unit.get_desc().context("getting desc")?);
    let desc = value_to_json(&desc);
    let ammo = Value::Table(unit.get_ammo().context("getting ammo")?.into_inner());
    let ammo = value_to_json(&ammo);
    warn!("{desc}\n{ammo}");
    Ok(())
}

fn admin_reset_lives(ctx: &mut Context, player: &String) -> Result<()> {
    let ucid = get_player_ucid(ctx, player)?;
    ctx.db.player_reset_lives(&ucid)
}

pub(super) fn admin_shutdown(
    ctx: &mut Context,
    lua: MizLua,
    reset: Option<Option<Side>>,
) -> Result<AdminResult> {
    if ctx.db_ready {
        if let Err(e) = crate::acmi_sanitize::maybe_spawn(&ctx.db.ephemeral.cfg.acmi_sanitize) {
            error!("acmi_sanitize: {e:?}");
        }
        let new_campaign = reset.is_some();
        match crate::db::discord_map::resolve_mission_miz_path(lua, &ctx.cfg_base_path) {
            Ok(miz_path) => {
                let weather_index = ctx.db.persisted.setmission_weather_index;
                let args = crate::setmission::SpawnArgs {
                    cfg: &ctx.db.ephemeral.cfg.setmission,
                    campaign_stats_enabled: ctx.db.ephemeral.cfg.discord_map.campaign_stats,
                    campaign_rounds: ctx.db.persisted.campaign_stats.campaign_rounds,
                    rounds_per_day: ctx.db.ephemeral.cfg.discord_map.rounds_per_day,
                    miz_path: &miz_path,
                    cfg_base_path: &ctx.cfg_base_path,
                    new_campaign,
                    weather_index,
                    scheduled_restart: ctx
                        .db
                        .ephemeral
                        .cfg
                        .dcsserver_bot_scheduled_restart
                        .as_ref(),
                };
                match crate::setmission::maybe_spawn(args) {
                    Ok(Some(outcome)) => {
                        if let Some(idx) = outcome.weather_index {
                            ctx.db.persisted.setmission_weather_index = Some(idx);
                            ctx.db.ephemeral.dirty();
                        } else if new_campaign {
                            ctx.db.persisted.setmission_weather_index = None;
                            ctx.db.ephemeral.dirty();
                        }
                    }
                    Ok(None) => {
                        if new_campaign && ctx.db.persisted.setmission_weather_index.is_some() {
                            ctx.db.persisted.setmission_weather_index = None;
                            ctx.db.ephemeral.dirty();
                        }
                    }
                    Err(e) => error!("setmission: {e:?}"),
                }
            }
            Err(e) => error!("setmission: resolve miz path failed: {e:?}"),
        }
    } else {
        warn!(
            "shutdown: campaign not initialized; skipping persist, ACMI, and setmission spawn"
        );
    }
    let wait = Arc::new((Mutex::new(false), Condvar::new()));
    let se = {
        let perf = unsafe { Perf::get_mut() };
        let api_perf = unsafe { ApiPerf::get_mut() };
        Stat::SessionEnd {
            perf: (*perf.inner).clone(),
            frame: (*perf.frame).clone(),
            api_perf: (*api_perf.0).clone(),
        }
    };
    if let Some(winner) = reset {
        if ctx.db_ready {
            match super::discord_map_live_ctx(lua, ctx) {
                Ok(live) => ctx.db.queue_discord_map_campaign_end_archive(
                    lua,
                    &live,
                    &ctx.cfg_base_path,
                ),
                Err(e) => {
                    error!(
                        "discord map: campaign-end live ctx failed ({e:?}); archiving existing HTML only"
                    );
                    ctx.db.queue_discord_map_campaign_end_archive(
                        lua,
                        &crate::db::discord_map::DiscordMapLiveCtx {
                            generated_at: Utc::now(),
                            shutdown_when: None,
                            online_red: 0,
                            online_blue: 0,
                            blue_pilots: vec![],
                            red_pilots: vec![],
                            spectators: vec![],
                        },
                        &ctx.cfg_base_path,
                    );
                }
            }
            ctx.do_bg_task(Task::ResetState(ctx.miz_state_path.clone()));
            ctx.do_bg_task(Task::Stat(se));
            ctx.do_bg_task(Task::Stat(Stat::RoundEnd { winner }));
        } else {
            warn!("refusing ResetState: campaign not initialized");
            ctx.do_bg_task(Task::Stat(se));
        }
    } else if ctx.db_ready {
        return_lives(lua, ctx, DateTime::<Utc>::MAX_UTC);
        if let Err(e) = ctx.db.flush_positions_for_shutdown(lua) {
            error!("shutdown position flush: {e}");
        }
        ctx.do_bg_task(Task::SaveState(
            ctx.miz_state_path.clone(),
            ctx.db.persisted.clone(),
        ));
        ctx.do_bg_task(Task::Stat(se));
    } else {
        warn!("skipping SaveState: campaign db was never initialized");
        ctx.do_bg_task(Task::Stat(se));
    }
    ctx.do_bg_task(Task::Shutdown(Arc::clone(&wait)));
    let start = Instant::now();
    let wait_for = Duration::from_secs(60);
    let &(ref lock, ref cvar) = &*wait;
    let mut synced = lock.lock();
    while !*synced && start.elapsed() < wait_for {
        cvar.wait_for(&mut synced, wait_for - start.elapsed());
    }
    Ok(AdminResult::Shutdown)
}

/// Graceful round shutdown for DCSServerBot scheduler (`onShutdown` / `lua:require('bflib').requestShutdown()`).
pub fn request_shutdown(ctx: &mut Context, lua: MizLua) -> Result<()> {
    info!("requestShutdown: graceful shutdown requested by external caller");
    admin_shutdown(ctx, lua, None).map(|_| ())
}

fn add_admin(ctx: &mut Context, player: &String) -> Result<()> {
    let ucid = get_player_ucid(ctx, player)?;
    let name = ctx
        .db
        .player(&ucid)
        .ok_or_else(|| anyhow!("missing info for admin {ucid}"))?
        .name
        .clone();
    with_mut_cfg(ctx, move |cfg| {
        cfg.admins.insert(ucid, name);
        Ok(())
    })
}

fn remove_admin(ctx: &mut Context, player: &String) -> Result<()> {
    let ucid = get_player_ucid(ctx, player)?;
    with_mut_cfg(ctx, |cfg| {
        cfg.admins.remove(&ucid);
        Ok(())
    })
}

fn balance(ctx: &Context, player: &String) -> Result<i32> {
    let ucid = get_player_ucid(ctx, player)?;
    let player = ctx
        .db
        .player(&ucid)
        .ok_or_else(|| anyhow!("no such player {player}"))?;
    Ok(player.points)
}

fn set_points(ctx: &mut Context, player: &String, amount: i32) -> Result<()> {
    match player.strip_prefix("objective:") {
        None => {
            let ucid = get_player_ucid(ctx, player)?;
            {
                let p = ctx
                    .db
                    .player_mut(&ucid)
                    .ok_or_else(|| anyhow!("no such player {player}"))?;
                p.points = amount;
            }
            ctx.db
                .emit_points_balance_stat(&ucid, "sync after admin set-points");
            ctx.db.ephemeral.dirty();
            Ok(())
        }
        Some(target) => {
            let oid = get_airbase(&ctx.db, target)?;
            let obj = objective_mut!(&mut ctx.db, oid)?;
            obj.points = amount;
            ctx.db.ephemeral.dirty();
            Ok(())
        }
    }
}

fn delete(ctx: &mut Context, id: &GroupId) -> Result<()> {
    match &ctx.db.group(id)?.origin {
        DeployKind::Objective { .. } | DeployKind::ObjectiveDeprecated => {
            bail!("you can't delete objective groups")
        }
        DeployKind::Crate { .. }
        | DeployKind::Deployed { .. }
        | DeployKind::Troop { .. }
        | DeployKind::CsarPilot { .. }
        | DeployKind::Action { .. } => ctx.db.delete_group(id),
    }
}

fn deslot(ctx: &mut Context, player: &String) -> Result<()> {
    let ucid = get_player_ucid(ctx, player)?;
    ctx.db.ephemeral.force_player_to_spectators(&ucid);
    Ok(())
}

fn remark(ctx: &mut Context, objective: &String) -> Result<()> {
    let oid = get_airbase(&ctx.db, objective)?;
    let obj = ctx
        .db
        .persisted
        .objectives
        .get(&oid)
        .ok_or_else(|| anyhow!("no such objective {oid}"))?;
    ctx.db
        .ephemeral
        .create_objective_markup(&ctx.db.persisted, obj);
    Ok(())
}

fn slugify(raw: &str, allow_dot: bool) -> std::string::String {
    let mut out = std::string::String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || (allow_dot && ch == '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let out = out.trim_matches(|c| c == '.' || c == '_').to_string();
    if out.is_empty() { "unknown".into() } else { out }
}

fn extract_version_like(raw: &str) -> Option<std::string::String> {
    let mut best4: Option<&str> = None;
    let mut best3: Option<&str> = None;
    for token in raw.split(|c: char| !(c.is_ascii_digit() || c == '.')) {
        if token.is_empty() {
            continue;
        }
        if token.starts_with('.') || token.ends_with('.') || token.contains("..") {
            continue;
        }
        let dots = token.chars().filter(|c| *c == '.').count();
        if dots >= 3 && best4.is_none() {
            best4 = Some(token);
            continue;
        }
        if dots >= 2 && best3.is_none() {
            best3 = Some(token);
        }
    }
    best4.or(best3).map(std::string::String::from)
}

fn dcs_version_from_logs(writedir: &Path) -> Option<std::string::String> {
    let mut latest: Option<(std::time::SystemTime, PathBuf)> = None;
    for rel in ["Logs\\dcs.log", "Logs\\dcs.log.old"] {
        let p = writedir.join(rel);
        let Ok(modified) = std::fs::metadata(&p).and_then(|m| m.modified()) else {
            continue;
        };
        match &latest {
            Some((t, _)) if *t >= modified => (),
            _ => latest = Some((modified, p)),
        }
    }
    let (_, path) = latest?;
    let body = std::fs::read_to_string(path).ok()?;
    let dcs_re = Regex::new(r"DCS/(\d+\.\d+\.\d+\.\d+)").ok()?;
    if let Some(caps) = dcs_re.captures_iter(&body).last() {
        return Some(std::string::String::from(&caps[1]));
    }
    let fallback_re = Regex::new(r"\b\d+\.\d+\.\d+\.\d+\b").ok()?;
    fallback_re
        .find_iter(&body)
        .last()
        .map(|m| std::string::String::from(m.as_str()))
}

/// Product version string for display (e.g. `2.9.27.25340`); `"unknown"` if unavailable.
pub(crate) fn dcs_product_version(lua: MizLua, writedir: &Path) -> std::string::String {
    let l = lua.inner();
    let raw_ver: std::string::String = match l
        .load(
            r#"local function r()
          local function version_like(v)
            if type(v) ~= "string" then return nil end
            local m = v:match("(%d+%.%d+%.%d+%.%d+)")
            if m and m ~= "" then return m end
            m = v:match("(%d+%.%d+%.%d+)")
            if m and m ~= "" then return m end
            return nil
          end
          if type(DCS) == "table" and type(DCS.getVersion) == "function" then
            local okv, v = pcall(DCS.getVersion)
            local okb, b = pcall(DCS.getBuildNumber)
            if okv then
              if type(v) == "table" then
                v = v.version or v.Version or v.productVersion or v.ProductVersion or v[1]
              end
              if type(v) == "number" then v = tostring(v) end
              if type(v) == "string" and v ~= "" then
                local vv = version_like(v) or v
                if okb and b ~= nil and tostring(b) ~= "" then
                  return tostring(vv) .. "-build." .. tostring(b)
                end
                return tostring(vv)
              end
            end
          end
          local g = _G or {}
          local direct = g.__DCS_VERSION__ or g.DCS_VERSION or g.ED_FINAL_VERSION
          if type(direct) == "string" or type(direct) == "number" then
            local s = tostring(direct)
            if s ~= "" then return s end
          end
          if DCS ~= nil and type(DCS) == "table" and type(DCS.version) == "string" and DCS.version ~= "" then
            return DCS.version
          end
          if LoGetVersion ~= nil and type(LoGetVersion) == "function" then
            local ok, t = pcall(LoGetVersion)
            if ok and type(t) == "table" then
              local v = t.short_txt or t.short or t.file_version or t.product_version
                or t.revision or t.ProductVersion or t.ProductVersion_txt
              if type(v) == "string" and v ~= "" then return v end
            end
          end
          return "unknown"
        end
        return r()"#,
        )
        .eval()
    {
        Ok(s) => s,
        Err(_) => "unknown".into(),
    };
    extract_version_like(&raw_ver)
        .or_else(|| dcs_version_from_logs(writedir))
        .unwrap_or_else(|| "unknown".into())
}

fn dcs_version_slug(ctx: &Context, lua: MizLua) -> std::string::String {
    let writedir = ctx
        .cfg_base_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    slugify(&dcs_product_version(lua, writedir), true)
}

pub(crate) fn theatre_slug(lua: MizLua) -> std::string::String {
    let l = lua.inner();
    let theatre: std::string::String = match l
        .load(
            r#"local function pick_theatre(src)
          if type(src) ~= "table" then return nil end
          local t = src.theatre or src.theater or src.terrain
          if type(t) == "table" then
            t = t.name or t.id or t.code
          end
          if type(t) == "string" and t ~= "" then
            return t
          end
          return nil
        end
        local function r()
          local m = rawget(_G, "mission")
          local t = pick_theatre(m)
          if t ~= nil then return t end
          if env ~= nil and type(env) == "table" then
            t = pick_theatre(env.mission)
            if t ~= nil then return t end
          end
          return "unknown"
        end
        return r()"#,
        )
        .eval()
    {
        Ok(s) => s,
        Err(_) => "unknown".into(),
    };
    slugify(&theatre, false)
}

fn airbase_export_category(ab: &Airbase<'_>) -> i64 {
    ab.get_desc()
        .ok()
        .and_then(|d| d.get::<_, i64>("category").ok())
        .unwrap_or(-1)
}

fn dist_sq_airbase_xz(a: Vector2, b: Vector2) -> f64 {
    let dx = a.x - b.x;
    let dy = a.y - b.y;
    dx * dx + dy * dy
}

fn should_export_airport_warehouse_objective(obj: &Objective) -> bool {
    let n = obj.name();
    // Miz zones are OAB*/OLO* in the editor; mizinit strips the O+type+coalition prefix (see
    // init_objective) so persisted names are usually display-only — OLO hubs are `Logistics`.
    n.starts_with("OAB") || n.starts_with("OLO") || obj.is_airbase() || obj.is_logistics()
}

/// Pairing matches `setup_warehouses_after_load`: airbase `getPoint` must fall in the objective
/// trigger zone. `getByName(objective label)` is only a fallback when nothing lies in-zone.
fn airbase_for_objective_zone_export<'lua>(
    lua: MizLua<'lua>,
    obj: &Objective,
    objective_name: &str,
) -> Result<Option<Airbase<'lua>>> {
    let world = World::singleton(lua)?;
    let zone_center = obj.zone().pos();
    let mut in_zone: Vec<(f64, Airbase<'lua>)> = Vec::new();

    for ab_res in world.get_airbases()? {
        let ab = ab_res?;
        if !ab.is_exist()? {
            continue;
        }
        if airbase_export_category(&ab) == 2 {
            continue;
        }
        let pt = match ab.get_point() {
            Ok(p) => p,
            Err(_) => continue,
        };
        let p2 = Vector2::new(pt.x, pt.z);
        if !obj.zone().contains(p2) {
            continue;
        }
        in_zone.push((dist_sq_airbase_xz(p2, zone_center), ab));
    }

    if !in_zone.is_empty() {
        in_zone.sort_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let first_id = in_zone[0].1.get_id().ok().map(|id| id.inner());
        for (_, ab) in in_zone.iter().skip(1) {
            if let Ok(id) = ab.get_id() {
                if first_id != Some(id.inner()) {
                    warn!(
                        "airbaseexport: {:?} zone contains airbases with differing getId(); using closest to zone center",
                        objective_name
                    );
                    break;
                }
            }
        }
        return Ok(Some(in_zone[0].1.clone()));
    }

    match Airbase::get_by_name(lua, String::from(objective_name)) {
        Ok(ab) => {
            if !ab.is_exist()? {
                warn!(
                    "airbaseexport: getByName({:?}) invalid for objective {:?}",
                    objective_name, objective_name
                );
                return Ok(None);
            }
            if airbase_export_category(&ab) == 2 {
                warn!(
                    "airbaseexport: getByName({:?}) resolved to category 2; skipped",
                    objective_name
                );
                return Ok(None);
            }
            warn!(
                "airbaseexport: no airbase point in {:?} zone; using getByName fallback",
                objective_name
            );
            Ok(Some(ab))
        }
        Err(e) => {
            warn!(
                "airbaseexport: no airbase in zone and getByName({:?}) failed: {:?}",
                objective_name, e
            );
            Ok(None)
        }
    }
}

fn export_runtime_airbases(ctx: &Context, lua: MizLua) -> Result<PathBuf> {
    let mut rows: Vec<JsonValue> = Vec::new();
    for obj in ctx
        .db
        .persisted
        .objectives
        .into_iter()
        .map(|(_, o)| o)
        .filter(|o| should_export_airport_warehouse_objective(o))
    {
        let objective_name = obj.name().to_string();
        let ab = match airbase_for_objective_zone_export(lua, &obj, objective_name.as_str())? {
            Some(ab) => ab,
            None => continue,
        };
        let pt = match ab.get_point() {
            Ok(p) => p,
            Err(_) => continue,
        };
        let category = ab
            .get_desc()
            .ok()
            .and_then(|d| d.get::<_, i64>("category").ok())
            .unwrap_or(-1);
        if category == 2 {
            continue;
        }
        let airbase_name = ab
            .as_object()
            .and_then(|o| o.get_name())
            .unwrap_or_else(|_| "unknown".into());
        let warehouse_whid = ab.get_warehouse().ok().and_then(|w| w.whid().ok());
        let airport_warehouse_id = match ab.get_id() {
            Ok(id) => {
                let n = id.inner();
                if n > 0 {
                    Some(n)
                } else {
                    None
                }
            }
            Err(e) => {
                warn!(
                    "airbaseexport: getId for {:?} (DCS {:?}): {:?}",
                    objective_name, airbase_name.as_str(), e
                );
                None
            }
        };
        let Some(export_id) = airport_warehouse_id else {
            continue;
        };
        rows.push(json!({
            "id": export_id,
            "name": objective_name,
            "trigger_zone_name": obj
                .fowl_o_trigger_zone_name()
                .unwrap_or_else(|| objective_name.clone()),
            "objective_kind": obj.kind_name(),
            "airbase_name": airbase_name,
            "category": category,
            "warehouse_whid": warehouse_whid,
            "x": (pt.x * 10.0).round() / 10.0,
            "z": (pt.z * 10.0).round() / 10.0,
        }));
    }
    rows.sort_by(|a, b| {
        let ia = a.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
        let ib = b.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
        ia.cmp(&ib).then_with(|| {
            let sa = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let sb = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
            sa.cmp(sb)
        })
    });
    let doc = json!({
        "schema_version": 1,
        "source": "bflib admin airbaseexport (Airbase or Logistics objective: zone contains airbase point -> getId; else getByName; optional legacy OAB*/OLO* name prefixes)",
        "airbases": rows,
    });
    let slug = dcs_version_slug(ctx, lua);
    let theatre = theatre_slug(lua);
    let out = ctx
        .cfg_base_path
        .with_file_name(format!("fowl_airbase_export-DCS.version.{slug}_{theatre}.json"));
    std::fs::write(&out, serde_json::to_string_pretty(&doc)?)?;
    Ok(out)
}

// ── Dashboard / bfdb live query API (netidx) ─────────────────────────────────

pub(crate) fn query_objectives(ctx: &Context) -> Vec<ObjectiveInfo> {
    ctx.db
        .objectives()
        .map(|(_, obj)| {
            let mut group_count = HashMap::new();
            for (side, groups) in obj.groups() {
                group_count.insert(format!("{:?}", side), groups.len());
            }
            ObjectiveInfo {
                id: obj.id,
                name: obj.name.to_string(),
                display_name: Some(ctx.db.objective_display_name(obj)),
                kind: obj.kind().name().to_string(),
                owner: obj.owner,
                pos: (obj.zone().pos().x, obj.zone().pos().y),
                health: obj.health(),
                logi: obj.logi(),
                supply: obj.supply(),
                fuel: obj.fuel(),
                // Occupied OLO: hide; Logistics: F10/Discord display % (all assigned OPR).
                production: if obj.is_occupied_logistics_hub() {
                    None
                } else {
                    Some(match obj.kind() {
                        ObjectiveKind::Logistics => {
                            crate::db::logistics::effective_hub_production(
                                &ctx.db.ephemeral.cfg,
                                &ctx.db.persisted,
                                obj,
                            )
                        }
                        _ => obj.production(),
                    })
                },
                threatened: obj.threatened(),
                captureable: obj.captureable(),
                group_count,
                priority: false,
            }
        })
        .collect()
}

pub(crate) fn query_objective_details(ctx: &Context, name: &str) -> Result<ObjectiveDetails> {
    let oid = get_airbase(&ctx.db, name)?;
    let obj = ctx
        .db
        .persisted
        .objectives
        .get(&oid)
        .ok_or_else(|| anyhow!("no such objective {oid}"))?;

    let mut group_count = HashMap::new();
    for (side, groups) in obj.groups() {
        group_count.insert(format!("{:?}", side), groups.len());
    }

    let mut equipment = HashMap::new();
    for (item, inv) in obj.warehouse().equipment() {
        equipment.insert(item.to_string(), inv.stored);
    }

    let mut liquids = HashMap::new();
    for (liquid_type, inv) in obj.warehouse().liquids() {
        liquids.insert(format!("{:?}", liquid_type), inv.stored);
    }

    let pos = obj.zone().pos();
    Ok(ObjectiveDetails {
        info: ObjectiveInfo {
            id: obj.id,
            name: obj.name.to_string(),
            display_name: Some(ctx.db.objective_display_name(obj)),
            kind: obj.kind().name().to_string(),
            owner: obj.owner,
            pos: (pos.x, pos.y),
            health: obj.health(),
            logi: obj.logi(),
            supply: obj.supply(),
            fuel: obj.fuel(),
            production: if obj.is_occupied_logistics_hub() {
                None
            } else {
                Some(match obj.kind() {
                    ObjectiveKind::Logistics => {
                        crate::db::logistics::effective_hub_production(
                            &ctx.db.ephemeral.cfg,
                            &ctx.db.persisted,
                            obj,
                        )
                    }
                    _ => obj.production(),
                })
            },
            threatened: obj.threatened(),
            captureable: obj.captureable(),
            group_count,
            priority: false,
        },
        equipment,
        liquids,
        points: obj.points(),
    })
}

pub(crate) fn query_campaign_state(lua: MizLua, ctx: &Context) -> CampaignState {
    let mut objectives_by_side: HashMap<std::string::String, usize> = HashMap::new();
    let mut players_by_side: HashMap<std::string::String, usize> = HashMap::new();
    let mut points_by_side: HashMap<std::string::String, i64> = HashMap::new();

    for (_, obj) in ctx.db.objectives() {
        *objectives_by_side
            .entry(format!("{:?}", obj.owner))
            .or_insert(0) += 1;
    }

    for (_, player) in ctx.db.persisted.players() {
        *players_by_side
            .entry(format!("{:?}", player.side))
            .or_insert(0) += 1;
        *points_by_side
            .entry(format!("{:?}", player.side))
            .or_insert(0) += player.points as i64;
    }

    let (factories_red, factories_blue) = crate::db::discord_map::factory_counts(&ctx.db);
    let production_blue = crate::db::discord_map::avg_logistics_production(&ctx.db, Side::Blue);
    let production_red = crate::db::discord_map::avg_logistics_production(&ctx.db, Side::Red);

    let (weather_preset_count, weather_preset_index) = {
        let wx = &ctx.db.ephemeral.cfg.setmission.setmissionweather;
        if wx.enabled && !wx.profiles.is_empty() {
            let n = wx.profiles.len();
            let start = wx.weather_start_index.min(n.saturating_sub(1));
            let idx = ctx
                .db
                .persisted
                .setmission_weather_index
                .map(|i| i as usize)
                .filter(|&i| i < n)
                .unwrap_or(start);
            (Some(n as u32), Some(idx as u32))
        } else {
            (None, None)
        }
    };

    // Each Lua probe tolerates failure — missing field is better than a dead RPC.
    let (mission_date, mission_tod_secs, mission_elapsed_days) =
        match crate::db::discord_map::mission_clock(lua) {
            Ok(clock) => (
                Some(clock.date.format("%Y-%m-%d").to_string()),
                Some(clock.tod_secs),
                Some(clock.elapsed_days),
            ),
            Err(e) => {
                log::warn!("query_campaign_state: mission_clock failed: {e:?}");
                (None, None, None)
            }
        };

    let (balancing_blue, balancing_red) = match crate::dcs_coalition_side_counts(lua, ctx) {
        Ok((online_red, online_blue)) => {
            let (b, r) = crate::db::discord_map::balancing_points_display(
                &ctx.db.ephemeral.cfg,
                online_red,
                online_blue,
            );
            (Some(b), Some(r))
        }
        Err(e) => {
            log::warn!("query_campaign_state: side counts failed: {e:?}");
            (None, None)
        }
    };

    let (carriers_blue, carriers_red) =
        match crate::db::discord_map::count_spawned_ship_carriers(lua, &ctx.db) {
            Ok((red, blue)) => (Some(blue), Some(red)),
            Err(e) => {
                log::warn!("query_campaign_state: carrier count failed: {e:?}");
                (None, None)
            }
        };

    let dcs_version = {
        let writedir = match Lfs::singleton(lua).and_then(|lfs| lfs.writedir()) {
            Ok(wd) => PathBuf::from(wd.as_str()),
            Err(e) => {
                log::warn!("query_campaign_state: writedir failed: {e:?}");
                PathBuf::new()
            }
        };
        let v = dcs_product_version(lua, &writedir);
        if v.is_empty() { None } else { Some(v) }
    };

    CampaignState {
        objectives_by_side,
        players_by_side,
        points_by_side,
        factories_blue,
        factories_red,
        production_blue,
        production_red,
        weather_preset_count,
        weather_preset_index,
        mission_date,
        mission_tod_secs,
        mission_elapsed_days,
        balancing_blue,
        balancing_red,
        carriers_blue,
        carriers_red,
        dcs_version,
    }
}

/// Live session perf snapshot for bfdb admin (same shape as SessionEnd fields).
pub(crate) fn query_perf() -> serde_json::Value {
    let perf = unsafe { Perf::get_mut() };
    let api_perf = unsafe { ApiPerf::get_mut() };
    let engine = (*perf.inner).clone();
    let frame = (*perf.frame).clone();
    let api = (*api_perf.0).clone();
    serde_json::json!({
        "time": Utc::now(),
        "frame": frame,
        "api": api,
        "engine": engine,
    })
}

/// Kneeboard briefing stub — Fowl does not yet persist Vector-style navaids;
/// returns an empty briefing so bfdb RPC does not time out.
pub(crate) fn query_briefing(_ctx: &Context, _lua: MizLua, side: Side) -> Briefing {
    Briefing {
        side,
        generated: Utc::now().to_rfc3339(),
        navaids: vec![],
        radios: vec![],
        artillery: vec![],
        deployables: vec![],
        threats: vec![],
    }
}

#[derive(Debug)]
pub(super) enum Caller {
    Player(PlayerId),
    External(oneshot::Sender<NetIdxValue>),
}

pub(super) fn run_admin_commands(ctx: &mut Context, lua: MizLua) -> Result<AdminResult> {
    let mut cmds = mem::take(&mut ctx.admin_commands);
    while let Some((cmd, ch)) = ctx.external_admin_commands.pop() {
        cmds.push((Caller::External(ch), cmd));
    }
    let mut result = AdminResult::Continue;
    for (caller, cmd) in cmds.drain(..) {
        let mut replies: SmallVec<[NetIdxValue; 4]> = smallvec![];
        macro_rules! reply_ok {
            ($($arg:expr),+) => {
                match caller {
                    Caller::Player(id) => {
                        ctx.db.ephemeral.msgs().send(MsgTyp::Chat(Some(id)), format_compact!($($arg),+))
                    },
                    Caller::External(_) => {
                        replies.push(NetIdxValue::from(format!($($arg),+)));
                    }
                }

            }
        }
        macro_rules! reply_err {
            ($($arg:expr),+) => {
                match caller {
                    Caller::Player(id) => {
                        ctx.db.ephemeral.msgs().send(MsgTyp::Chat(Some(id)), format_compact!($($arg),+))
                    },
                    Caller::External(_) => {
                        replies.push(NetIdxValue::Error(format!($($arg),+).into()));
                    }
                }

            }
        }
        macro_rules! airbase {
            ($name:expr) => {
                match get_airbase(&ctx.db, $name) {
                    Ok(oid) => oid,
                    Err(e) => {
                        reply_err!("{e:?}");
                        continue;
                    }
                }
            };
        }
        match cmd {
            AdminCommand::Help => (),
            AdminCommand::ReduceInventory { airbase, amount } => {
                match ctx
                    .db
                    .admin_reduce_inventory(lua, airbase!(&airbase), amount)
                {
                    Err(e) => reply_err!("reduce inventory failed: {:?}", e),
                    Ok(()) => reply_ok!("inventory reduced"),
                }
            }
            AdminCommand::TransferSupply { from, to } => {
                let from = airbase!(&from);
                let to = airbase!(&to);
                match ctx.db.transfer_supplies(lua, from, to) {
                    Err(e) => reply_err!("transfer inventory failed {:?}", e),
                    Ok(()) => reply_ok!("transfer complete. disconnect"),
                }
            }
            AdminCommand::LogisticsTickNow => {
                ctx.db.admin_tick_now();
                reply_ok!("tick scheduled")
            }
            AdminCommand::LogisticsDeliverNow => {
                ctx.db.admin_deliver_now();
                reply_ok!("delivery scheduled")
            }
            AdminCommand::Repair { airbase } => {
                match ctx.db.repair_objective(airbase!(&airbase), Utc::now()) {
                    Ok(()) => reply_ok!("repaired {airbase}"),
                    Err(e) => reply_ok!("failed to repair {e:?}"),
                }
            }
            AdminCommand::Tim { key, size, alt } => {
                let mut to_remove: SmallVec<[MarkId; 8]> = smallvec![];
                let act = Trigger::singleton(lua)?.action()?;
                for mk in World::singleton(lua)?
                    .get_mark_panels()
                    .context("getting marks")?
                {
                    let mut mk = mk?;
                    if mk.text == key {
                        to_remove.push(mk.id);
                        if let Some(alt) = alt {
                            mk.pos.y = alt as f64;
                        }
                        act.explosion(mk.pos, size as f32)
                            .context("making boom beserker!")?;
                    }
                }
                for id in to_remove {
                    ctx.db.ephemeral.msgs().delete_mark(id);
                }
            }
            AdminCommand::Spawn { key } => {
                let id = match &caller {
                    Caller::Player(id) => Some(*id),
                    Caller::External(_) => None,
                };
                if let Err(e) = admin_spawn(ctx, lua, id, key) {
                    reply_ok!("could not spawn {:?}", e)
                }
            }
            AdminCommand::SideSwitch { side, player } => {
                if let Err(e) = admin_sideswitch(ctx, lua, side, player.clone()) {
                    reply_err!("could not sideswitch {:?}", e)
                } else {
                    reply_ok!("{player} sideswitched to {side}")
                }
            }
            AdminCommand::Ban { player, until } => match admin_ban(ctx, lua, until, &player) {
                Ok(()) => reply_ok!("{player} banned until {:?}", until),
                Err(e) => reply_err!("could not ban {player}, {:?}", e),
            },
            AdminCommand::Unban { player } => match admin_unban(ctx, &player) {
                Ok(()) => reply_ok!("{player} unbanned"),
                Err(e) => reply_err!("could not unban {}, {:?}", player, e),
            },
            AdminCommand::Kick { player } => match admin_kick(ctx, lua, &player) {
                Ok(()) => reply_ok!("{player} kicked"),
                Err(e) => reply_err!("could not kick {player}, {:?}", e),
            },
            AdminCommand::Banned => {
                for (ucid, name, until) in admin_list_banned(ctx) {
                    reply_ok!("{ucid} \"{name}\" {:?}", until)
                }
            }
            AdminCommand::Connected => {
                for (pid, ucid, name) in admin_list_connected(ctx) {
                    reply_ok!("{pid} {ucid} {name}")
                }
            }
            AdminCommand::Search { expr } => {
                for (pid, ucid, names) in admin_search(ctx, expr) {
                    match pid {
                        None => reply_err!("{ucid} {:?}", names),
                        Some(pid) => reply_ok!("{pid} {ucid} {:?}", names),
                    }
                }
            }
            AdminCommand::LogWarehouse { kind, airbase } => {
                match ctx.db.admin_log_inventory(lua, kind, airbase!(&airbase)) {
                    Ok(()) => reply_err!("{airbase} inventory logged"),
                    Err(e) => reply_ok!("could not log {airbase} inventory {:?}", e),
                }
            }
            AdminCommand::Logdesc => match &caller {
                Caller::External(_) => reply_err!("external clients can't be in a plane"),
                Caller::Player(id) => match ctx.connected.get(&id) {
                    None => reply_err!("no player {id}"),
                    Some(ifo) => match admin_log_desc(ctx, lua, &ifo.ucid) {
                        Ok(()) => reply_ok!("{} desc logged", ifo.ucid),
                        Err(e) => reply_err!("could not log admin desc {:?}", e),
                    },
                },
            },
            AdminCommand::ResetLives { player } => match admin_reset_lives(ctx, &player) {
                Ok(()) => reply_ok!("{player} lives reset"),
                Err(e) => reply_err!("could not reset {player} lives {:?}", e),
            },
            AdminCommand::Shutdown => match admin_shutdown(ctx, lua, None) {
                Ok(s) => {
                    result = s;
                    reply_ok!("shutting down")
                }
                Err(e) => reply_err!("failed to shutdown {:?}", e),
            },
            AdminCommand::AirbaseExport => match export_runtime_airbases(ctx, lua) {
                Ok(path) => reply_ok!("airbase export written to {:?}", path),
                Err(e) => reply_err!("airbase export failed {:?}", e),
            },
            AdminCommand::ScanWater => {
                let theatre = theatre_slug(lua);
                match export_water_grid(
                    &ctx.db.ephemeral.cfg,
                    &ctx.db.persisted,
                    &ctx.cfg_base_path,
                    theatre.as_str(),
                    lua,
                ) {
                    Ok(path) => reply_ok!("water grid export written to {:?}", path),
                    Err(e) => reply_err!("water grid export failed {:?}", e),
                }
            }
            AdminCommand::AddAdmin { player } => match add_admin(ctx, &player) {
                Ok(()) => reply_ok!("{player} is now an admin"),
                Err(e) => reply_err!("failed to make {player} an admin {e:?}"),
            },
            AdminCommand::RemoveAdmin { player } => match remove_admin(ctx, &player) {
                Ok(()) => reply_ok!("{player} is no longer an admin"),
                Err(e) => reply_err!("failed to remove {player} from the admin list {e:?}"),
            },
            AdminCommand::Balance { player } => match balance(ctx, &player) {
                Ok(b) => reply_ok!("{player}'s balance is {b}"),
                Err(e) => reply_err!("could not get {player}'s balance {e:?}"),
            },
            AdminCommand::SetPoints { amount, player } => match set_points(ctx, &player, amount) {
                Ok(()) => reply_ok!("{player}'s points set to {amount}"),
                Err(e) => reply_err!("could not set {player}'s points {e:?}"),
            },
            AdminCommand::Delete { group } => match delete(ctx, &group) {
                Ok(()) => reply_ok!("{group} deleted"),
                Err(e) => reply_err!("could not delete group {e:?}"),
            },
            AdminCommand::Deslot { player } => match deslot(ctx, &player) {
                Ok(()) => reply_ok!("{player} deslotted"),
                Err(e) => reply_err!("could not deslot {player} {e:?}"),
            },
            AdminCommand::Remark { objective } => match remark(ctx, &objective) {
                Ok(()) => reply_ok!("{objective} remark queued"),
                Err(e) => reply_err!("could not remark {objective} {e:?}"),
            },
            AdminCommand::Reset { winner } => match admin_shutdown(ctx, lua, Some(winner)) {
                Ok(s) => {
                    result = s;
                    reply_ok!("the state has been reset");
                }
                Err(e) => reply_err!("the state could not be reset {e:?}"),
            },
            AdminCommand::QueryObjectives => {
                let objectives = query_objectives(ctx);
                match serde_json::to_string(&objectives) {
                    Ok(json) => replies.push(NetIdxValue::from(json)),
                    Err(e) => reply_err!("failed to serialize objectives: {e:?}"),
                }
            }
            AdminCommand::QueryObjective { name } => match query_objective_details(ctx, &name) {
                Ok(details) => match serde_json::to_string(&details) {
                    Ok(json) => replies.push(NetIdxValue::from(json)),
                    Err(e) => reply_err!("failed to serialize objective: {e:?}"),
                },
                Err(e) => reply_err!("failed to query objective: {e:?}"),
            },
            AdminCommand::QueryCampaignState => {
                let state = query_campaign_state(lua, ctx);
                match serde_json::to_string(&state) {
                    Ok(json) => replies.push(NetIdxValue::from(json)),
                    Err(e) => reply_err!("failed to serialize campaign state: {e:?}"),
                }
            }
            AdminCommand::QueryWebLinkGates => {
                let limit = ctx.db.ephemeral.cfg.web_link_free_joins;
                let gates: Vec<_> = (&ctx.db.persisted.web_link_gates)
                    .into_iter()
                    .map(|(ucid, g)| {
                        serde_json::json!({
                            "ucid": ucid.to_string(),
                            "free_joins_used": g.free_joins_used,
                            "linked": g.linked,
                        })
                    })
                    .collect();
                let payload = serde_json::json!({
                    "free_joins_limit": limit,
                    "gates": gates,
                });
                match serde_json::to_string(&payload) {
                    Ok(json) => replies.push(NetIdxValue::from(json)),
                    Err(e) => reply_err!("failed to serialize web-link gates: {e:?}"),
                }
            }
            AdminCommand::QueryPerf => match serde_json::to_string(&query_perf()) {
                Ok(json) => replies.push(NetIdxValue::from(json)),
                Err(e) => reply_err!("failed to serialize perf: {e:?}"),
            },
            AdminCommand::QueryBriefing { side } => {
                let briefing = query_briefing(ctx, lua, side);
                match serde_json::to_string(&briefing) {
                    Ok(json) => replies.push(NetIdxValue::from(json)),
                    Err(e) => reply_err!("failed to serialize briefing: {e:?}"),
                }
            }
            AdminCommand::ResolvePlayerId { id } => match ctx.connected.get(&id) {
                Some(ifo) => replies.push(NetIdxValue::from(format!("{}", ifo.ucid))),
                None => reply_err!("player id {id} is not connected"),
            },
            AdminCommand::JtacList { ucid } => match crate::cockpit_jtac::list_jtacs_for_ucid(ctx, &ucid)
            {
                Ok(json) => replies.push(NetIdxValue::from(json)),
                Err(e) => reply_err!("{e:#}"),
            },
            AdminCommand::JtacAction { ucid, body } => {
                match crate::cockpit_jtac::run_jtac_action(ctx, lua, ucid, body.as_str()) {
                    Ok(msg) => replies.push(NetIdxValue::from(msg)),
                    Err(e) => reply_err!("{e:#}"),
                }
            }
            AdminCommand::CargoList { ucid } => {
                match crate::cockpit_cargo::list_cargo_panel_for_ucid(ctx, &ucid) {
                    Ok(json) => replies.push(NetIdxValue::from(json)),
                    Err(e) => reply_err!("{e:#}"),
                }
            }
            AdminCommand::CargoAction { ucid, body } => {
                match crate::cockpit_cargo::run_cargo_action(ctx, lua, ucid, body.as_str()) {
                    Ok(msg) => replies.push(NetIdxValue::from(msg)),
                    Err(e) => reply_err!("{e:#}"),
                }
            }
            AdminCommand::MainList { ucid } => {
                match crate::cockpit_main::list_main_panel_for_ucid(ctx, &ucid) {
                    Ok(json) => replies.push(NetIdxValue::from(json)),
                    Err(e) => reply_err!("{e:#}"),
                }
            }
            AdminCommand::MainTransfer { ucid, body } => {
                match crate::cockpit_main::run_main_transfer(ctx, lua, ucid, body.as_str()) {
                    Ok(msg) => replies.push(NetIdxValue::from(msg)),
                    Err(e) => reply_err!("{e:#}"),
                }
            }
            AdminCommand::InfoList { ucid } => {
                match crate::cockpit_info::list_info_panel_for_ucid(ctx, &ucid) {
                    Ok(json) => replies.push(NetIdxValue::from(json)),
                    Err(e) => reply_err!("{e:#}"),
                }
            }
            AdminCommand::PlayerSideInfo { ucid } => match ctx.db.player(&ucid) {
                Some(p) => {
                    let json = serde_json::json!({
                        "ucid": ucid.to_string(),
                        "side": format!("{:?}", p.side),
                        "side_switches": p.side_switches,
                        "name": p.name.to_string(),
                    });
                    replies.push(NetIdxValue::from(json.to_string()));
                }
                None => reply_err!("player not registered on this server"),
            },
            AdminCommand::PlayerSideSwitch { ucid, side } => {
                match ctx.db.sideswitch_player(&ucid, side) {
                    Ok(()) => {
                        let name = ctx.db.player(&ucid).map(|p| p.name.clone());
                        if let Some(name) = name {
                            crate::chatcmd::sideswitch_success(ctx, lua, name, side);
                        }
                        reply_ok!("switched to {side}")
                    }
                    Err(e) => reply_err!("{e}"),
                }
            }
            AdminCommand::MarkWebLinked { ucid } => {
                ctx.db.mark_web_linked(&ucid);
                reply_ok!("web-linked {ucid}");
            }
            AdminCommand::ClearWebLinked { ucid } => {
                ctx.db.clear_web_linked(&ucid);
                reply_ok!("web-unlinked {ucid}");
            }
            AdminCommand::WebLinkSync { ucids } => {
                let n = ucids.len();
                ctx.db.sync_web_linked(&ucids);
                reply_ok!("web-link-sync {n} linked");
            }
        }
        match caller {
            Caller::Player(_) => (),
            Caller::External(ch) => {
                if replies.len() == 1 {
                    let _ = ch.send(replies.pop().unwrap());
                } else {
                    let _ = ch.send(NetIdxValue::from(replies));
                }
            }
        }
    }
    ctx.admin_commands = cmds;
    Ok(result)
}
