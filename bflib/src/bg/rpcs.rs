use crate::admin::{AdminCommand, WarehouseKind};
use anyhow::Result;
use arcstr::ArcStr;
use bfprotocols::db::group::GroupId;
use chrono::prelude::*;
use crossbeam::queue::SegQueue;
use dcso3::{coalition::Side, net::{PlayerId, Ucid}};
use futures::{channel::mpsc, stream::StreamExt};
use netidx::{
    chars::Chars,
    path::Path,
    publisher::{Publisher, Value},
};
use netidx_protocols::{
    define_rpc,
    rpc::server::{ArgSpec, Proc, RpcCall},
    rpc_err,
};
use regex::Regex;
use std::{str::FromStr, sync::Arc};
use tokio::{sync::oneshot, task};

pub struct Rpcs {
    _reduce_inventory: Proc,
    _transfer_supply: Proc,
    _logistics_tick_now: Proc,
    _logistics_deliver_now: Proc,
    _repair: Proc,
    _tim: Proc,
    _spawn: Proc,
    _side_switch: Proc,
    _ban: Proc,
    _unban: Proc,
    _kick: Proc,
    _connected: Proc,
    _banned: Proc,
    _search: Proc,
    _log_warehouse: Proc,
    _reset_lives: Proc,
    _add_admin: Proc,
    _remove_admin: Proc,
    _balance: Proc,
    _set_points: Proc,
    _delete: Proc,
    _deslot: Proc,
    _remark: Proc,
    _reset: Proc,
    _shutdown: Proc,
    _query_objectives: Proc,
    _query_objective: Proc,
    _query_campaign_state: Proc,
    _query_web_link_gates: Proc,
    _query_perf: Proc,
    _query_briefing: Proc,
    _resolve_player_id: Proc,
    _jtac_list: Proc,
    _jtac_action: Proc,
    _cargo_list: Proc,
    _cargo_action: Proc,
    _cargo_spawn_crate: Proc,
    _main_list: Proc,
    _main_transfer: Proc,
    _info_list: Proc,
    _player_side_info: Proc,
    _player_side_switch: Proc,
    _mark_web_linked: Proc,
    _clear_web_linked: Proc,
    _web_link_sync: Proc,
}

async fn wait_task(mut ch: mpsc::Receiver<(RpcCall, oneshot::Receiver<Value>)>) {
    while let Some((mut c, ch)) = ch.next().await {
        match ch.await {
            Err(_) => c.reply.send(Value::Error("call failed".into())),
            Ok(v) => c.reply.send(v),
        }
    }
}

impl Rpcs {
    pub async fn new(
        publisher: &Publisher,
        q: &Arc<SegQueue<(AdminCommand, oneshot::Sender<Value>)>>,
        base: &Path,
    ) -> Result<Self> {
        let base = base.append("api");
        let (wait, rx) = mpsc::channel(10);
        task::spawn(wait_task(rx));
        let _q = Arc::clone(&q);
        let reduce_inventory = define_rpc!(
            publisher,
            base.append("reduce-inventory"),
            "Reduce inventory at an airfield",
            |c: RpcCall, airbase: Chars, amount: u8| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::ReduceInventory { airbase: airbase.as_ref().into(), amount };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            airbase: Chars = Value::Null; "The airbase to reduce",
            amount: u8 = Value::Null; "The amount, as a whole number percentage, to reduce"
        )?;
        let _q = Arc::clone(&q);
        let transfer_supply = define_rpc!(
            publisher,
            base.append("transfer-supply"),
            "Transfer supply from one objective to another",
            |c: RpcCall, from: Chars, to: Chars| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::TransferSupply { from: from.as_ref().into(), to: to.as_ref().into() };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            from: Chars = Value::Null; "The airbase to transfer supply from",
            to: Chars = Value::Null; "The airbase to transfer supply to"
        )?;
        let _q = Arc::clone(&q);
        let logistics_tick_now = define_rpc!(
            publisher,
            base.append("logistics-tick-now"),
            "Force a logistics tick to happen on the next timed events",
            |c: RpcCall, _: Value| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::LogisticsTickNow;
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            arg: Value = Value::Null; ""
        )?;
        let _q = Arc::clone(&q);
        let logistics_deliver_now = define_rpc!(
            publisher,
            base.append("logistics-deliver-now"),
            "Force a logistics delivery to happen on the next timed events",
            |c: RpcCall, _: Value| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::LogisticsDeliverNow;
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            arg: Value = Value::Null; ""
        )?;
        let _q = Arc::clone(&q);
        let repair = define_rpc!(
            publisher,
            base.append("repair"),
            "Repair one logistics group",
            |c: RpcCall, airbase: Chars| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::Repair { airbase: airbase.as_ref().into() };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            airbase: Chars = Value::Null; "The airbase to repair"
        )?;
        let _q = Arc::clone(&q);
        let tim = define_rpc!(
            publisher,
            base.append("tim"),
            "Cause an explosion on the specified mark",
            |c: RpcCall, key: Chars, size: usize, alt: Option<i64>| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::Tim { key: key.as_ref().into(), size, alt: alt.map(|i| i as isize) };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            key: Chars = Value::Null; "The text in the mark you want to blow up",
            size: usize = 3000; "The size of the explosion in kg of TNT",
            alt: Option<i64> = Value::Null; "The altitude of the explosion"
        )?;
        let _q = Arc::clone(&q);
        let spawn = define_rpc!(
            publisher,
            base.append("spawn"),
            "Spawn a group at the specified mark",
            |c: RpcCall, key: Chars| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::Spawn { key: key.as_ref().into() };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            key: Chars = Value::Null; "The key of the mark you want to spawn"
        )?;
        let _q = Arc::clone(&q);
        let side_switch = define_rpc!(
            publisher,
            base.append("side-switch"),
            "Side switch a player",
            |mut c: RpcCall, player: Chars, side: Chars| {
                let (tx, rx) = oneshot::channel();
                let side = match Side::from_str(&side) {
                    Ok(side) => side,
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    },
                };
                let cmd = AdminCommand::SideSwitch { side, player: player.as_ref().into() };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            player: Chars = Value::Null; "The name of the player to switch",
            side: Chars = Value::Null; "The side to switch the player to"
        )?;
        let _q = Arc::clone(&q);
        let ban = define_rpc!(
            publisher,
            base.append("ban"),
            "Ban a player",
            |c: RpcCall, player: Chars, until: Option<DateTime<Utc>>| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::Ban { player: player.as_ref().into(), until };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            player: Chars = Value::Null; "The name of the player to ban",
            until: Option<DateTime<Utc>> = Value::Null; "Optional end time of the ban"
        )?;
        let _q = Arc::clone(&q);
        let unban = define_rpc!(
            publisher,
            base.append("unban"),
            "Unban a player",
            |c: RpcCall, player: Chars| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::Unban { player: player.as_ref().into() };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            player: Chars = Value::Null; "The name of the player to unban"
        )?;
        let _q = Arc::clone(&q);
        let kick = define_rpc!(
            publisher,
            base.append("kick"),
            "Kick a player",
            |c: RpcCall, player: Chars| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::Kick { player: player.as_ref().into() };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            player: Chars = Value::Null; "The name of the player to kick"
        )?;
        let _q = Arc::clone(&q);
        let connected = define_rpc!(
            publisher,
            base.append("connected"),
            "List connected players",
            |c: RpcCall, _: Value| {
                let (tx, rx) = oneshot::channel();
                _q.push((AdminCommand::Connected, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            arg: Value = Value::Null; ""
        )?;
        let _q = Arc::clone(&q);
        let banned = define_rpc!(
            publisher,
            base.append("banned"),
            "List banned players",
            |c: RpcCall, _: Value| {
                let (tx, rx) = oneshot::channel();
                _q.push((AdminCommand::Banned, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            arg: Value = Value::Null; ""
        )?;
        let _q = Arc::clone(&q);
        let search = define_rpc!(
            publisher,
            base.append("search"),
            "Search players",
            |mut c: RpcCall, expr: Chars| {
                let (tx, rx) = oneshot::channel();
                let cmd = match Regex::new(&expr) {
                    Ok(expr) => AdminCommand::Search { expr },
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    }
                };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            expr: Chars = Value::Null; "The regular expression to search for"
        )?;
        let _q = Arc::clone(&q);
        let log_warehouse = define_rpc!(
            publisher,
            base.append("log-warehouse"),
            "Log the contents of the specified warehouse",
            |mut c: RpcCall, airbase: Chars, kind: Chars| {
                let (tx, rx) = oneshot::channel();
                let kind = match kind.as_ref() {
                    "Objective" => WarehouseKind::Objective,
                    "DCS" => WarehouseKind::DCS,
                    s => {
                        c.reply.send(Value::Error(format!("invalid objective kind {s}").into()));
                        return None
                    }
                };
                let cmd = AdminCommand::LogWarehouse { kind, airbase: airbase.as_ref().into() };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            airbase: Chars = Value::Null; "The airbase to log",
            kind: Chars = Value::Null; "The kind of warehouse to log (Objective or DCS)"
        )?;
        let _q = Arc::clone(&q);
        let reset_lives = define_rpc!(
            publisher,
            base.append("reset-lives"),
            "Reset the specified player's lives",
            |c: RpcCall, player: Chars| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::ResetLives { player: player.as_ref().into() };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            player: Chars = Value::Null; "The player to reset"
        )?;
        let _q = Arc::clone(&q);
        let add_admin = define_rpc!(
            publisher,
            base.append("add-admin"),
            "Add player as an admin",
            |c: RpcCall, player: Chars| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::AddAdmin { player: player.as_ref().into() };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            player: Chars = Value::Null; "The player to add"
        )?;
        let _q = Arc::clone(&q);
        let remove_admin = define_rpc!(
            publisher,
            base.append("remove-admin"),
            "Remove player as an admin",
            |c: RpcCall, player: Chars| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::RemoveAdmin { player: player.as_ref().into() };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            player: Chars = Value::Null; "The player to remove"
        )?;
        let _q = Arc::clone(&q);
        let balance = define_rpc!(
            publisher,
            base.append("balance"),
            "Return a player's points balance",
            |c: RpcCall, player: Chars| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::Balance { player: player.as_ref().into() };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            player: Chars = Value::Null; "The player"
        )?;
        let _q = Arc::clone(&q);
        let set_points = define_rpc!(
            publisher,
            base.append("set-points"),
            "Set a player's points balance",
            |c: RpcCall, player: Chars, amount: i32| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::SetPoints { player: player.as_ref().into(), amount };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            player: Chars = Value::Null; "The player",
            amount: i32 = Value::Null; "The balance"
        )?;
        let _q = Arc::clone(&q);
        let delete = define_rpc!(
            publisher,
            base.append("delete-group"),
            "Delete a group",
            |c: RpcCall, group: i64| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::Delete { group: GroupId::from(group) };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            group: i64 = Value::Null; "The id of the group to delete"
        )?;
        let _q = Arc::clone(&q);
        let deslot = define_rpc!(
            publisher,
            base.append("deslot"),
            "Deslot a player",
            |c: RpcCall, player: Chars| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::Deslot { player: player.as_ref().into() };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            player: Chars = Value::Null; "The player to deslot"
        )?;
        let _q = Arc::clone(&q);
        let remark = define_rpc!(
            publisher,
            base.append("remark"),
            "Remark an objective",
            |c: RpcCall, objective: Chars| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::Remark { objective: objective.as_ref().into() };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            objective: Chars = Value::Null; "The objective to remark"
        )?;
        let _q = Arc::clone(&q);
        let reset = define_rpc!(
            publisher,
            base.append("reset"),
            "Reset the campaign",
            |mut c: RpcCall, winner: Option<Chars>| {
                let (tx, rx) = oneshot::channel();
                let cmd = match winner.map(|s| Side::from_str(&s)).transpose() {
                    Ok(winner) => AdminCommand::Reset { winner },
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    }
                };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            winner: Option<Chars> = Value::Null; "The winner, if any"
        )?;
        let _q = Arc::clone(&q);
        let shutdown = define_rpc!(
            publisher,
            base.append("shutdown"),
            "Shutdown the server",
            |c: RpcCall, _: Value| {
                let (tx, rx) = oneshot::channel();
                _q.push((AdminCommand::Shutdown, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            arg: Value = Value::Null; ""
        )?;
        let _q = Arc::clone(&q);
        let query_objectives = define_rpc!(
            publisher,
            base.append("query-objectives"),
            "Query all objectives (returns JSON)",
            |c: RpcCall, _: Value| {
                let (tx, rx) = oneshot::channel();
                _q.push((AdminCommand::QueryObjectives, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            arg: Value = Value::Null; ""
        )?;
        let _q = Arc::clone(&q);
        let query_objective = define_rpc!(
            publisher,
            base.append("query-objective"),
            "Query a single objective by name (returns JSON)",
            |c: RpcCall, name: Chars| {
                let (tx, rx) = oneshot::channel();
                let cmd = AdminCommand::QueryObjective { name: name.as_ref().into() };
                _q.push((cmd, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            name: Chars = Value::Null; "The objective name or partial match"
        )?;
        let _q = Arc::clone(&q);
        let query_campaign_state = define_rpc!(
            publisher,
            base.append("query-campaign-state"),
            "Query overall campaign state summary (returns JSON)",
            |c: RpcCall, _: Value| {
                let (tx, rx) = oneshot::channel();
                _q.push((AdminCommand::QueryCampaignState, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            arg: Value = Value::Null; ""
        )?;
        let _q = Arc::clone(&q);
        let query_web_link_gates = define_rpc!(
            publisher,
            base.append("query-web-link-gates"),
            "Query free-join / link gates per UCID (returns JSON)",
            |c: RpcCall, _: Value| {
                let (tx, rx) = oneshot::channel();
                _q.push((AdminCommand::QueryWebLinkGates, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            arg: Value = Value::Null; ""
        )?;
        let _q = Arc::clone(&q);
        let query_perf = define_rpc!(
            publisher,
            base.append("query-perf"),
            "Query live engine/API performance stats for the current session (returns JSON)",
            |c: RpcCall, _: Value| {
                let (tx, rx) = oneshot::channel();
                _q.push((AdminCommand::QueryPerf, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            arg: Value = Value::Null; ""
        )?;
        let _q = Arc::clone(&q);
        let query_briefing = define_rpc!(
            publisher,
            base.append("query-briefing"),
            "Query the per-side kneeboard briefing (returns JSON)",
            |mut c: RpcCall, side: Chars| {
                let (tx, rx) = oneshot::channel();
                let side = match Side::from_str(&side.trim().to_lowercase()) {
                    Ok(side) => side,
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    }
                };
                _q.push((AdminCommand::QueryBriefing { side }, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            side: Chars = Value::Null; "The side (blue, red, neutral)"
        )?;
        // Attrition cockpit UI (player-scoped)
        let _q = Arc::clone(&q);
        let resolve_player_id = define_rpc!(
            publisher,
            base.append("resolve-player-id"),
            "Resolve a connected player's local DCS player id to their ucid",
            |c: RpcCall, id: i64| {
                let (tx, rx) = oneshot::channel();
                _q.push((
                    AdminCommand::ResolvePlayerId { id: PlayerId::from(id) },
                    tx,
                ));
                Some((c, rx))
            },
            Some(wait.clone()),
            id: i64 = Value::Null; "The player's local DCS player id"
        )?;
        let _q = Arc::clone(&q);
        let jtac_list = define_rpc!(
            publisher,
            base.append("jtac-list"),
            "List friendly JTACs and related options for the calling player (JSON)",
            |mut c: RpcCall, ucid: Chars| {
                let (tx, rx) = oneshot::channel();
                let ucid = match Ucid::from_str(&ucid) {
                    Ok(ucid) => ucid,
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    }
                };
                _q.push((AdminCommand::JtacList { ucid }, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            ucid: Chars = Value::Null; "The calling player's ucid"
        )?;
        let _q = Arc::clone(&q);
        let jtac_action = define_rpc!(
            publisher,
            base.append("jtac-action"),
            "Run one F10-parity JTAC action for the calling player (JSON body)",
            |mut c: RpcCall, ucid: Chars, body: Chars| {
                let (tx, rx) = oneshot::channel();
                let ucid = match Ucid::from_str(&ucid) {
                    Ok(ucid) => ucid,
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    }
                };
                _q.push((
                    AdminCommand::JtacAction {
                        ucid,
                        body: body.as_ref().into(),
                    },
                    tx,
                ));
                Some((c, rx))
            },
            Some(wait.clone()),
            ucid: Chars = Value::Null; "The calling player's ucid",
            body: Chars = Value::Null; "JSON object with jtac_id, action, and action params"
        )?;
        let _q = Arc::clone(&q);
        let cargo_list = define_rpc!(
            publisher,
            base.append("cargo-list"),
            "List spawnable crates / troops for the calling player (JSON)",
            |mut c: RpcCall, ucid: Chars| {
                let (tx, rx) = oneshot::channel();
                let ucid = match Ucid::from_str(&ucid) {
                    Ok(ucid) => ucid,
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    }
                };
                _q.push((AdminCommand::CargoList { ucid }, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            ucid: Chars = Value::Null; "The calling player's ucid"
        )?;
        let _q = Arc::clone(&q);
        let cargo_action = define_rpc!(
            publisher,
            base.append("cargo-action"),
            "Run one F10-parity cargo/troops action for the calling player (JSON body)",
            |mut c: RpcCall, ucid: Chars, body: Chars| {
                let (tx, rx) = oneshot::channel();
                let ucid = match Ucid::from_str(&ucid) {
                    Ok(ucid) => ucid,
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    }
                };
                _q.push((
                    AdminCommand::CargoAction {
                        ucid,
                        body: body.as_ref().into(),
                    },
                    tx,
                ));
                Some((c, rx))
            },
            Some(wait.clone()),
            ucid: Chars = Value::Null; "The calling player's ucid",
            body: Chars = Value::Null; "JSON object with action and params"
        )?;
        // Alias used by bfdb POST /api/cockpit/cargo/spawn
        let _q = Arc::clone(&q);
        let cargo_spawn_crate = define_rpc!(
            publisher,
            base.append("cargo-spawn-crate"),
            "Spawn qty copies of a named crate for the calling player",
            |mut c: RpcCall, ucid: Chars, crate_name: Chars, qty: i64, _c130: bool| {
                let (tx, rx) = oneshot::channel();
                let ucid = match Ucid::from_str(&ucid) {
                    Ok(ucid) => ucid,
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    }
                };
                let qty = if qty < 1 { 1u32 } else { qty as u32 };
                let body = format!(
                    "{{\"action\":\"spawn\",\"crate_name\":{},\"qty\":{}}}",
                    serde_json::Value::String(crate_name.as_ref().into()),
                    qty
                );
                _q.push((AdminCommand::CargoAction { ucid, body }, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            ucid: Chars = Value::Null; "The calling player's ucid",
            crate_name: Chars = Value::Null; "Crate name from CFG",
            qty: i64 = Value::from(1i64); "How many crates to spawn",
            c130: bool = Value::False; "Ignored (reserved)"
        )?;
        let _q = Arc::clone(&q);
        let main_list = define_rpc!(
            publisher,
            base.append("main-list"),
            "MAIN cockpit panel: identity, lives, points, time, transfer targets (JSON)",
            |mut c: RpcCall, ucid: Chars| {
                let (tx, rx) = oneshot::channel();
                let ucid = match Ucid::from_str(&ucid) {
                    Ok(ucid) => ucid,
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    }
                };
                _q.push((AdminCommand::MainList { ucid }, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            ucid: Chars = Value::Null; "The calling player's ucid"
        )?;
        let _q = Arc::clone(&q);
        let main_transfer = define_rpc!(
            publisher,
            base.append("main-transfer"),
            "Transfer points to a same-side player or objective (JSON body)",
            |mut c: RpcCall, ucid: Chars, body: Chars| {
                let (tx, rx) = oneshot::channel();
                let ucid = match Ucid::from_str(&ucid) {
                    Ok(ucid) => ucid,
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    }
                };
                _q.push((
                    AdminCommand::MainTransfer {
                        ucid,
                        body: body.as_ref().into(),
                    },
                    tx,
                ));
                Some((c, rx))
            },
            Some(wait.clone()),
            ucid: Chars = Value::Null; "The calling player's ucid",
            body: Chars = Value::Null; "JSON { kind, target, amount }"
        )?;
        let _q = Arc::clone(&q);
        let info_list = define_rpc!(
            publisher,
            base.append("info-list"),
            "INFO cockpit panel: live CFG campaign rules and DEP/troop tables (JSON)",
            |mut c: RpcCall, ucid: Chars| {
                let (tx, rx) = oneshot::channel();
                let ucid = match Ucid::from_str(&ucid) {
                    Ok(ucid) => ucid,
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    }
                };
                _q.push((AdminCommand::InfoList { ucid }, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            ucid: Chars = Value::Null; "The calling player's ucid"
        )?;
        let _q = Arc::clone(&q);
        let player_side_info = define_rpc!(
            publisher,
            base.append("player-side-info"),
            "Return a player's side and remaining side_switches (JSON)",
            |mut c: RpcCall, ucid: Chars| {
                let (tx, rx) = oneshot::channel();
                let ucid = match Ucid::from_str(&ucid) {
                    Ok(ucid) => ucid,
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    }
                };
                _q.push((AdminCommand::PlayerSideInfo { ucid }, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            ucid: Chars = Value::Null; "Player UCID"
        )?;
        let _q = Arc::clone(&q);
        let player_side_switch = define_rpc!(
            publisher,
            base.append("player-side-switch"),
            "Player self side-switch respecting CFG side_switches limits",
            |mut c: RpcCall, ucid: Chars, side: Chars| {
                let (tx, rx) = oneshot::channel();
                let ucid = match Ucid::from_str(&ucid) {
                    Ok(ucid) => ucid,
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    }
                };
                let side = match Side::from_str(&side) {
                    Ok(side) => side,
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    }
                };
                _q.push((AdminCommand::PlayerSideSwitch { ucid, side }, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            ucid: Chars = Value::Null; "Player UCID",
            side: Chars = Value::Null; "Blue or Red"
        )?;
        let _q = Arc::clone(&q);
        let mark_web_linked = define_rpc!(
            publisher,
            base.append("mark-web-linked"),
            "Mark a UCID as dashboard-linked (from bfdb after -linkme)",
            |mut c: RpcCall, ucid: Chars| {
                let (tx, rx) = oneshot::channel();
                let ucid = match Ucid::from_str(&ucid) {
                    Ok(ucid) => ucid,
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    }
                };
                _q.push((AdminCommand::MarkWebLinked { ucid }, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            ucid: Chars = Value::Null; "Player UCID"
        )?;
        let _q = Arc::clone(&q);
        let clear_web_linked = define_rpc!(
            publisher,
            base.append("clear-web-linked"),
            "Admin: clear dashboard-linked flag and free-join counter for a UCID",
            |mut c: RpcCall, ucid: Chars| {
                let (tx, rx) = oneshot::channel();
                let ucid = match Ucid::from_str(&ucid) {
                    Ok(ucid) => ucid,
                    Err(e) => {
                        c.reply.send(Value::Error(format!("{e:?}").into()));
                        return None
                    }
                };
                _q.push((AdminCommand::ClearWebLinked { ucid }, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            ucid: Chars = Value::Null; "Player UCID"
        )?;
        let _q = Arc::clone(&q);
        let web_link_sync = define_rpc!(
            publisher,
            base.append("web-link-sync"),
            "Heartbeat: JSON array of linked UCIDs; enables web-link enforcement",
            |mut c: RpcCall, ucids: Chars| {
                let (tx, rx) = oneshot::channel();
                let parsed: Result<Vec<std::string::String>, _> =
                    serde_json::from_str(ucids.as_ref());
                let list = match parsed {
                    Ok(v) => v,
                    Err(e) => {
                        c.reply.send(Value::Error(format!("invalid ucids json: {e}").into()));
                        return None
                    }
                };
                let mut out = Vec::with_capacity(list.len());
                for s in list {
                    match Ucid::from_str(&s) {
                        Ok(u) => out.push(u),
                        Err(e) => {
                            c.reply.send(Value::Error(format!("bad ucid {s}: {e:?}").into()));
                            return None
                        }
                    }
                }
                _q.push((AdminCommand::WebLinkSync { ucids: out }, tx));
                Some((c, rx))
            },
            Some(wait.clone()),
            ucids: Chars = Value::Null; "JSON array of linked UCID strings"
        )?;
        Ok(Self {
            _reduce_inventory: reduce_inventory,
            _transfer_supply: transfer_supply,
            _logistics_tick_now: logistics_tick_now,
            _logistics_deliver_now: logistics_deliver_now,
            _repair: repair,
            _tim: tim,
            _spawn: spawn,
            _side_switch: side_switch,
            _ban: ban,
            _unban: unban,
            _kick: kick,
            _connected: connected,
            _banned: banned,
            _search: search,
            _log_warehouse: log_warehouse,
            _reset_lives: reset_lives,
            _add_admin: add_admin,
            _remove_admin: remove_admin,
            _balance: balance,
            _set_points: set_points,
            _delete: delete,
            _deslot: deslot,
            _remark: remark,
            _reset: reset,
            _shutdown: shutdown,
            _query_objectives: query_objectives,
            _query_objective: query_objective,
            _query_campaign_state: query_campaign_state,
            _query_web_link_gates: query_web_link_gates,
            _query_perf: query_perf,
            _query_briefing: query_briefing,
            _resolve_player_id: resolve_player_id,
            _jtac_list: jtac_list,
            _jtac_action: jtac_action,
            _cargo_list: cargo_list,
            _cargo_action: cargo_action,
            _cargo_spawn_crate: cargo_spawn_crate,
            _main_list: main_list,
            _main_transfer: main_transfer,
            _info_list: info_list,
            _player_side_info: player_side_info,
            _player_side_switch: player_side_switch,
            _mark_web_linked: mark_web_linked,
            _clear_web_linked: clear_web_linked,
            _web_link_sync: web_link_sync,
        })
    }
}
