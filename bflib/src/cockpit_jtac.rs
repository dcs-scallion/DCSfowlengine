//! Attrition in-game cockpit: JTAC list + F10-parity actions (bfdb RPC).

use crate::{
    db::{
        actions::{ActionArgs, ActionCmd, WithGroup},
        group::DeployKind,
    },
    jtac::{JtId, TARGET_RADIUS_MAX_M, TARGET_RADIUS_MIN_M},
    menu::{
        jtac::{
            call_bomber, init_jtac_menu_for_slot, jtac_adjust_solution,
            jtac_artillery_combo_mission, jtac_artillery_fire_all, jtac_artillery_mission,
            jtac_calcm_mission, jtac_clear_filter, jtac_filter, jtac_get_artillery_ammo,
            jtac_relay_target, jtac_reset_adjustment, jtac_set_code, jtac_set_full_code,
            jtac_set_target_radius, jtac_shift, jtac_show_adjustment, jtac_smoke_target,
            jtac_status, jtac_toggle_auto_shift, jtac_toggle_ir_pointer,
        },
        ArgQuad, ArgTriple, ArgTuple,
    },
    spawnctx::SpawnCtx,
    Context,
};
use crate::jtac::AdjustmentDir;
use anyhow::{anyhow, bail, Context as _, Result};
use bfprotocols::{
    cfg::{ActionKind, UnitTag},
    db::group::GroupId,
    perf::Perf,
};
use dcso3::{coalition::Side, net::Ucid, MizLua, Vector2};
use enumflags2::{BitFlag, BitFlags};
use nalgebra as na;
use serde::{Deserialize, Serialize};
use std::{str::FromStr, sync::Arc};

type StdString = std::string::String;

#[derive(Debug, Serialize)]
struct BomberMissionEntry {
    name: StdString,
    cost: u32,
}

#[derive(Debug, Serialize)]
struct FilterTagEntry {
    /// Engine `UnitTag` Debug name (action / active-filter match key).
    tag: StdString,
    /// Short Control panel button label.
    label: StdString,
    /// Hover tooltip (= F10 display name).
    tooltip: StdString,
}

#[derive(Debug, Serialize)]
struct JtacListResponse {
    jtacs: Vec<JtacListEntry>,
    filter_tags: Vec<FilterTagEntry>,
    calcm_enabled: bool,
    bomber_missions: Vec<BomberMissionEntry>,
    /// Calling player's campaign points (bomber affordability).
    points: i32,
}

#[derive(Debug, Serialize)]
struct JtacListEntry {
    id: StdString,
    name: StdString,
    objective: StdString,
    code: u16,
    /// Artillery FireAtPoint zone radius (meters), 10..=500.
    target_radius_m: f64,
    autoshift: bool,
    ir_pointer: bool,
    pinned: bool,
    filter: Vec<StdString>,
    status: StdString,
    nearby_artillery: Vec<ArtyEntry>,
    nearby_calcm: Vec<CalcmEntry>,
}

#[derive(Debug, Serialize)]
struct ArtyEntry {
    id: StdString,
    name: StdString,
    /// `null` when JTAC has no target (distance unknown).
    #[serde(skip_serializing_if = "Option::is_none")]
    in_range: Option<bool>,
    short_long_m: i16,
    left_right_m: i16,
}

#[derive(Debug, Serialize)]
struct CalcmEntry {
    id: StdString,
    ammo: i32,
}

#[derive(Debug, Deserialize)]
struct JtacActionReq {
    jtac_id: StdString,
    action: StdString,
    #[serde(default)]
    arty_id: Option<StdString>,
    #[serde(default)]
    rounds: Option<u8>,
    #[serde(default)]
    rounds_per_target: Option<u8>,
    #[serde(default)]
    num_targets: Option<u8>,
    #[serde(default)]
    code: Option<u16>,
    #[serde(default)]
    code_part: Option<u16>,
    #[serde(default)]
    target_radius_m: Option<f64>,
    #[serde(default)]
    filter_tag: Option<StdString>,
    #[serde(default)]
    bomber: Option<StdString>,
    #[serde(default)]
    calcm_n: Option<u8>,
    #[serde(default)]
    calcm_per: Option<u8>,
    #[serde(default)]
    adjust_dir: Option<StdString>,
    #[serde(default)]
    adjust_m: Option<u16>,
}

/// Shared with SELECT JTAC / ARTILLERY: `1200 (Mortar) Player` — unit in (), owner after.
fn group_display_name(ctx: &Context, gid: GroupId) -> StdString {
    match ctx.db.group(&gid) {
        Err(_) => format!("{gid}"),
        Ok(group) => match &group.origin {
            DeployKind::Action { name, .. } => format!("{gid} ({name})"),
            DeployKind::Deployed { player, spec, .. } => {
                let unit = spec.path.last().unwrap();
                match ctx.db.player(player) {
                    Some(player) => format!("{gid} ({unit}) {}", player.name),
                    None => format!("{gid} ({unit})"),
                }
            }
            DeployKind::Troop { player, spec, .. } => match ctx.db.player(player) {
                Some(player) => format!("{gid} ({}) {}", spec.name, player.name),
                None => format!("{gid} ({})", spec.name),
            },
            DeployKind::Objective { .. }
            | DeployKind::ObjectiveDeprecated
            | DeployKind::Crate { .. }
            | DeployKind::CsarPilot { .. } => format!("{gid}"),
        },
    }
}

fn jtac_display_name(ctx: &Context, jtac_id: JtId) -> StdString {
    match jtac_id {
        JtId::Group(gid) => group_display_name(ctx, gid),
        JtId::Slot(sl) => {
            let name = match ctx.db.ephemeral.player_in_slot(&sl) {
                None => StdString::new(),
                Some(ucid) => match ctx.db.player(ucid) {
                    None => StdString::new(),
                    Some(p) => p.name.to_string(),
                },
            };
            let typ = ctx
                .db
                .ephemeral
                .get_slot_info(&sl)
                .map(|ifo| ifo.typ.clone())
                .unwrap_or_else(|| bfprotocols::cfg::Vehicle::from(""));
            if name.is_empty() {
                format!("sl{sl} ({typ})")
            } else {
                format!("sl{sl} ({typ}) {name}")
            }
        }
    }
}

fn artillery_label(ctx: &Context, gid: GroupId) -> (StdString, StdString) {
    (gid.to_string(), group_display_name(ctx, gid))
}

fn filter_tag_names(bits: BitFlags<UnitTag>) -> Vec<StdString> {
    bits.iter().map(|t| format!("{:?}", t)).collect()
}

fn parse_filter_tag(name: &str) -> Result<BitFlags<UnitTag>> {
    for tag in UnitTag::jtac_filter_choices() {
        if format!("{:?}", tag).eq_ignore_ascii_case(name) {
            return Ok(BitFlags::from(tag));
        }
    }
    bail!("unknown or unavailable filter tag {name}")
}

pub(crate) fn list_jtacs_for_ucid(ctx: &Context, ucid: &Ucid) -> Result<StdString> {
    let player = ctx
        .db
        .player(ucid)
        .ok_or_else(|| anyhow!("player not registered"))?;
    let side = player.side;
    if !matches!(side, Side::Blue | Side::Red) {
        bail!("join a coalition first");
    }
    let slot = player.current_slot.as_ref().map(|(s, _)| *s);
    let pinned = slot
        .and_then(|s| ctx.subscribed_jtac_menus.get(&s))
        .map(|sub| sub.pinned.clone())
        .unwrap_or_default();

    let mut jtacs = Vec::new();
    for jtac in ctx.jtac.jtacs() {
        if jtac.side() != side || !jtac.listed_in_ui(&ctx.db) {
            continue;
        }
        let id = jtac.gid();
        let objective = ctx
            .db
            .objective(&jtac.location().oid)
            .map(|o| o.name.to_string())
            .unwrap_or_else(|_| "unknown".into());
        let status = jtac
            .status(&ctx.db, ctx.jtac.location_by_code())
            .map(|s| s.to_string())
            .unwrap_or_else(|e| format!("status error: {e:?}"));
        jtacs.push(JtacListEntry {
            id: id.to_string(),
            name: jtac_display_name(ctx, id),
            objective,
            code: jtac.code(),
            target_radius_m: jtac.target_radius_m(),
            autoshift: jtac.autoshift(),
            ir_pointer: jtac.ir_pointer(),
            pinned: pinned.contains(&id),
            filter: filter_tag_names(jtac.filter()),
            status,
            nearby_artillery: {
                let tgt_pos = jtac
                    .target()
                    .as_ref()
                    .map(|t| Vector2::new(t.pos.x, t.pos.z));
                let mut arty: Vec<(f64, ArtyEntry)> = jtac
                    .nearby_artillery()
                    .iter()
                    .filter_map(|g| {
                        let (id, base) = artillery_label(ctx, *g);
                        let (dist_m, name, in_range) = match tgt_pos {
                            Some(tp) => {
                                let center = ctx.db.group_center(g).ok()?;
                                let d = na::distance(&center.into(), &tp.into());
                                let in_range =
                                    ctx.db.artillery_dist_in_fire_range(g, d).unwrap_or(false);
                                (
                                    d,
                                    format!("{base} → {:.1} km", d / 1000.),
                                    Some(in_range),
                                )
                            }
                            None => (f64::INFINITY, base, None),
                        };
                        let adj = ctx.jtac.get_artillery_adjustment(g);
                        Some((
                            dist_m,
                            ArtyEntry {
                                id,
                                name,
                                in_range,
                                short_long_m: adj.short_long,
                                left_right_m: adj.left_right,
                            },
                        ))
                    })
                    .collect();
                arty.sort_by(|a, b| {
                    a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal)
                });
                arty.into_iter().map(|(_, e)| e).collect()
            },
            nearby_calcm: jtac
                .nearby_calcm()
                .iter()
                .map(|(g, ammo)| CalcmEntry {
                    id: g.to_string(),
                    ammo: *ammo,
                })
                .collect(),
        });
    }
    jtacs.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(a.objective.cmp(&b.objective)));

    let bomber_missions: Vec<BomberMissionEntry> = ctx
        .db
        .ephemeral
        .cfg
        .actions
        .get(&side)
        .into_iter()
        .flat_map(|acts| {
            acts.iter().filter_map(|(n, a)| match a.kind {
                ActionKind::Bomber(_) => Some(BomberMissionEntry {
                    name: n.to_string(),
                    cost: a.cost,
                }),
                _ => None,
            })
        })
        .collect();

    let filter_tags: Vec<FilterTagEntry> = UnitTag::jtac_filter_choices()
        .map(|t| FilterTagEntry {
            tag: format!("{:?}", t),
            label: t.jtac_filter_cockpit_label().into(),
            tooltip: t.jtac_filter_f10_label().into(),
        })
        .collect();

    let points = ctx.db.player(ucid).map(|p| p.points).unwrap_or(0);

    let resp = JtacListResponse {
        jtacs,
        filter_tags,
        calcm_enabled: ctx.db.ephemeral.cfg.calcm_mission,
        bomber_missions,
        points,
    };
    Ok(serde_json::to_string(&resp)?)
}

fn ensure_side(ctx: &Context, ucid: &Ucid, jtid: JtId) -> Result<()> {
    let side = ctx
        .db
        .player(ucid)
        .ok_or_else(|| anyhow!("player not registered"))?
        .side;
    let jtac = ctx.jtac.get(&jtid)?;
    if jtac.side() != side {
        bail!("you can't give orders to enemy jtacs");
    }
    Ok(())
}

pub(crate) fn run_jtac_action(
    ctx: &mut Context,
    lua: MizLua,
    ucid: Ucid,
    body: &str,
) -> Result<StdString> {
    let req: JtacActionReq = serde_json::from_str(body).context("parse jtac action")?;
    let jtid = JtId::from_str(&req.jtac_id).context("jtac_id")?;
    ensure_side(ctx, &ucid, jtid)?;

    let action = req.action.to_ascii_lowercase();
    match action.as_str() {
        "status" => {
            jtac_status(
                lua,
                ArgTuple {
                    fst: Some(ucid),
                    snd: jtid,
                },
            )?;
            Ok("status sent".into())
        }
        "shift" => {
            jtac_shift(
                lua,
                ArgTuple {
                    fst: ucid,
                    snd: jtid,
                },
            )?;
            Ok("shifted".into())
        }
        "toggle_auto_shift" | "autoshift" => {
            jtac_toggle_auto_shift(
                lua,
                ArgTuple {
                    fst: ucid,
                    snd: jtid,
                },
            )?;
            Ok("auto shift toggled".into())
        }
        "toggle_ir" | "pointer" => {
            jtac_toggle_ir_pointer(
                lua,
                ArgTuple {
                    fst: ucid,
                    snd: jtid,
                },
            )?;
            Ok("ir pointer toggled".into())
        }
        "smoke" => {
            jtac_smoke_target(
                lua,
                ArgTuple {
                    fst: ucid,
                    snd: jtid,
                },
            )?;
            Ok("smoke requested".into())
        }
        "pin" | "unpin" | "toggle_pin" => {
            let slot = ctx
                .db
                .player(&ucid)
                .and_then(|p| p.current_slot.as_ref().map(|(s, _)| *s))
                .ok_or_else(|| anyhow!("occupy a slot to pin JTACs"))?;
            let subd = ctx.subscribed_jtac_menus.entry(slot).or_default();
            if subd.pinned.contains(&jtid) {
                subd.pinned.remove(&jtid);
            } else {
                subd.pinned.insert(jtid);
            }
            init_jtac_menu_for_slot(ctx, lua, &slot)?;
            Ok("pin toggled".into())
        }
        "clear_filter" => {
            jtac_clear_filter(
                lua,
                ArgTuple {
                    fst: ucid,
                    snd: jtid,
                },
            )?;
            Ok("filter cleared".into())
        }
        "filter" => {
            let tag = req
                .filter_tag
                .as_deref()
                .ok_or_else(|| anyhow!("filter_tag required"))?;
            let bits = parse_filter_tag(tag)?;
            jtac_filter(
                lua,
                ArgTriple {
                    fst: jtid,
                    snd: bits.bits(),
                    trd: ucid,
                },
            )?;
            Ok(format!("filter {tag}"))
        }
        "set_code" => {
            let code = req.code.ok_or_else(|| anyhow!("code required"))?;
            jtac_set_full_code(
                lua,
                ArgTriple {
                    fst: jtid,
                    snd: code,
                    trd: ucid,
                },
            )?;
            Ok(format!("code {code}"))
        }
        "set_target_radius" => {
            let meters = req
                .target_radius_m
                .ok_or_else(|| anyhow!("target_radius_m required"))?;
            if !meters.is_finite() {
                bail!("target radius must be a finite number");
            }
            let rounded = meters.round();
            if rounded < TARGET_RADIUS_MIN_M || rounded > TARGET_RADIUS_MAX_M {
                bail!(
                    "target radius {rounded} m out of range {}-{} m",
                    TARGET_RADIUS_MIN_M as u16,
                    TARGET_RADIUS_MAX_M as u16
                );
            }
            let meters_u = rounded as u16;
            jtac_set_target_radius(
                lua,
                ArgTriple {
                    fst: jtid,
                    snd: meters_u,
                    trd: ucid,
                },
            )?;
            Ok(format!("target radius {meters_u} m"))
        }
        "set_code_part" => {
            let part = req.code_part.ok_or_else(|| anyhow!("code_part required"))?;
            jtac_set_code(
                lua,
                ArgTriple {
                    fst: jtid,
                    snd: part,
                    trd: ucid,
                },
            )?;
            Ok(format!("code part {part}"))
        }
        "arty_relay" => {
            let aid = parse_arty(&req)?;
            jtac_relay_target(
                lua,
                ArgTriple {
                    fst: jtid,
                    snd: aid,
                    trd: ucid,
                },
            )?;
            Ok("target relayed".into())
        }
        "arty_ammo" => {
            let aid = parse_arty(&req)?;
            jtac_get_artillery_ammo(
                lua,
                ArgTriple {
                    fst: jtid,
                    snd: aid,
                    trd: ucid,
                },
            )?;
            Ok("ammo report sent".into())
        }
        "arty_fire" => {
            let aid = parse_arty(&req)?;
            let n = req.rounds.ok_or_else(|| anyhow!("rounds required"))?;
            jtac_artillery_mission(
                lua,
                ArgQuad {
                    fst: jtid,
                    snd: aid,
                    trd: n,
                    fth: ucid,
                },
            )?;
            Ok(format!("arty fire {n}"))
        }
        "arty_fire_all" => {
            let aid = parse_arty(&req)?;
            jtac_artillery_fire_all(
                lua,
                ArgTriple {
                    fst: jtid,
                    snd: aid,
                    trd: ucid,
                },
            )?;
            Ok("arty fire all".into())
        }
        "arty_combo" => {
            let aid = parse_arty(&req)?;
            let rpt = req
                .rounds_per_target
                .ok_or_else(|| anyhow!("rounds_per_target required"))?;
            let nt = req
                .num_targets
                .ok_or_else(|| anyhow!("num_targets required"))?;
            jtac_artillery_combo_mission(
                lua,
                ArgQuad {
                    fst: jtid,
                    snd: aid,
                    trd: vec![rpt, nt],
                    fth: ucid,
                },
            )?;
            Ok(format!("arty combo {rpt}x{nt}"))
        }
        "arty_adjust" => {
            let aid = parse_arty(&req)?;
            let dir = parse_adjust_dir(
                req.adjust_dir
                    .as_deref()
                    .ok_or_else(|| anyhow!("adjust_dir required"))?,
            )?;
            let meters = req
                .adjust_m
                .ok_or_else(|| anyhow!("adjust_m required"))?;
            jtac_adjust_solution(
                lua,
                ArgQuad {
                    fst: aid,
                    snd: dir,
                    trd: meters,
                    fth: ucid,
                },
            )?;
            Ok(format!("arty adjust {dir:?} {meters}m"))
        }
        "arty_show_adjustment" => {
            let aid = parse_arty(&req)?;
            jtac_show_adjustment(
                lua,
                ArgTuple {
                    fst: aid,
                    snd: ucid,
                },
            )?;
            Ok("arty adjustment shown".into())
        }
        "arty_reset_adjustment" => {
            let aid = parse_arty(&req)?;
            jtac_reset_adjustment(
                lua,
                ArgTuple {
                    fst: aid,
                    snd: ucid,
                },
            )?;
            Ok("arty adjustment reset".into())
        }
        "calcm" => {
            let aid = parse_arty(&req)?;
            let n = req.calcm_n.ok_or_else(|| anyhow!("calcm_n required"))?;
            let per = req.calcm_per.ok_or_else(|| anyhow!("calcm_per required"))?;
            jtac_calcm_mission(
                lua,
                ArgQuad {
                    fst: jtid,
                    snd: aid,
                    trd: vec![n, per],
                    fth: ucid,
                },
            )?;
            Ok(format!("calcm {n}/{per}"))
        }
        "calcm_status" => {
            let gid = parse_arty(&req)?;
            {
                let group = ctx.db.group(&gid)?;
                let DeployKind::Action { spec, .. } = &group.origin else {
                    bail!("{gid} is not an action group");
                };
                if !matches!(&spec.kind, ActionKind::CruiseMissileSpawn(_)) {
                    bail!("{gid} is not a CALCM flight");
                }
            }
            let side = ctx
                .db
                .player(&ucid)
                .map(|p| p.side)
                .ok_or_else(|| anyhow!("player not found"))?;
            let (name, action) = ctx
                .db
                .ephemeral
                .cfg
                .actions
                .get(&side)
                .into_iter()
                .flatten()
                .find(|(_, a)| matches!(a.kind, ActionKind::Status))
                .map(|(n, a)| (n.clone(), a.clone()))
                .ok_or_else(|| anyhow!("status action not configured"))?;
            let cmd = ActionCmd {
                name,
                action,
                args: ActionArgs::Status(WithGroup { group: gid }),
            };
            let spctx = SpawnCtx::new(lua)?;
            let perf = Arc::make_mut(&mut unsafe { Perf::get_mut() }.inner);
            ctx.db.start_action(
                lua,
                perf,
                &spctx,
                &ctx.idx,
                &ctx.jtac,
                side,
                Some(ucid),
                cmd,
            )?;
            Ok("status sent".into())
        }
        "bomber" => {
            let name = match req.bomber.clone() {
                Some(n) if !n.is_empty() => n,
                _ => {
                    let side = ctx.db.player(&ucid).map(|p| p.side).unwrap_or(Side::Neutral);
                    ctx.db
                        .ephemeral
                        .cfg
                        .actions
                        .get(&side)
                        .into_iter()
                        .flat_map(|acts| {
                            acts.iter().filter_map(|(n, a)| match a.kind {
                                ActionKind::Bomber(_) => Some(n.to_string()),
                                _ => None,
                            })
                        })
                        .next()
                        .ok_or_else(|| anyhow!("no bomber mission"))?
                }
            };
            call_bomber(
                lua,
                ArgTriple {
                    fst: jtid,
                    snd: ucid,
                    trd: name.clone().into(),
                },
            )?;
            Ok(format!("bomber {name}"))
        }
        other => bail!("unknown action {other}"),
    }
}

fn parse_arty(req: &JtacActionReq) -> Result<GroupId> {
    let s = req
        .arty_id
        .as_deref()
        .ok_or_else(|| anyhow!("arty_id required"))?;
    s.parse::<GroupId>()
        .map_err(|e| anyhow!("invalid arty_id: {e:?}"))
}

fn parse_adjust_dir(s: &str) -> Result<AdjustmentDir> {
    match s.to_ascii_lowercase().as_str() {
        "short" => Ok(AdjustmentDir::Short),
        "long" => Ok(AdjustmentDir::Long),
        "left" => Ok(AdjustmentDir::Left),
        "right" => Ok(AdjustmentDir::Right),
        other => bail!("invalid adjust_dir {other}"),
    }
}
