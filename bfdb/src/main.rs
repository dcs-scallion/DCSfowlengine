#![recursion_limit = "512"]

use anyhow::Result;
use bfprotocols::cfg::UnitTag;
use bfprotocols::db::objective::ObjectiveKind;
use clap::Parser;
use db::{SessionData, SessionEnd, StatsDb, WikiImage, WikiPage};
use futures::{SinkExt, StreamExt};
use netidx::{config::Config, path::Path as NetidxPath, subscriber::SubscriberBuilder};
use regex::Regex;
use serde_derive::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::{
    sync::{broadcast, Notify},
    task,
};
use uuid::Uuid;
use warp::{
    http::Method,
    reply::{self, Reply, Response},
    ws::{Message, WebSocket},
    Filter,
};

mod db;
mod db_id;
mod instance;
mod pilot_public;
mod squadrons;
mod ucid_alias;
mod web_auth;

use crate::db::InstanceState;
use crate::instance::{InstanceCfg, InstanceId, Registry, DEFAULT_INSTANCE};

type Inst = Arc<InstanceState>;

/// Load stats and serve the Fowl Engine API
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Args {
    /// The base path to find and subscribe to the stats (omit for offline mode)
    #[arg(short, long)]
    base: Option<NetidxPath>,
    /// JSON file listing every DCS server instance this bfdb fronts.
    /// Mutually exclusive with flat --base/--stats-jsonl/--stats-dir/
    /// --engine-config/--srs-url. Omit to synthesize one instance "default".
    #[arg(long)]
    instances: Option<PathBuf>,
    /// The path to the database
    #[arg(short, long)]
    db: PathBuf,
    /// The certificate to use for TLS
    #[arg(short, long)]
    cert: Option<PathBuf>,
    /// The private key to use for TLS
    #[arg(short, long)]
    key: Option<PathBuf>,
    /// Path to the netidx-archive stats directory (e.g. "E:/Saved Games/DCS/Logs/stats")
    #[arg(long)]
    stats_dir: Option<PathBuf>,
    /// Path to stats JSONL file (e.g. "E:/Saved Games/DCS/Logs/stats.jsonl")
    #[arg(long)]
    stats_jsonl: Option<PathBuf>,
    /// Include only scenarios that match the given regex
    #[arg(long)]
    include: Option<Regex>,
    /// Exclude scenarios that match the given regex
    #[arg(long)]
    exclude: Option<Regex>,
    /// The web address to listen on
    #[arg(long)]
    listen_address: SocketAddr,
    /// Discord OAuth2 client ID
    #[arg(long)]
    discord_client_id: Option<String>,
    /// Discord OAuth2 client secret
    #[arg(long)]
    discord_client_secret: Option<String>,
    /// Discord OAuth2 redirect URI (e.g. http://localhost:8080/api/auth/callback)
    #[arg(long)]
    discord_redirect_uri: Option<String>,
    /// Discord guild ID (for role-based admin check)
    #[arg(long)]
    discord_guild_id: Option<String>,
    /// Discord role ID that grants admin access
    #[arg(long)]
    discord_admin_role_id: Option<String>,
    /// Path to campaign config JSON (e.g. campaign.json).
    /// Served at GET /api/config so the web UI can brand itself.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Deprecated (ignored): public marketing site is not embedded in Fowl 2.0 bfdb.
    #[arg(long)]
    site_address: Option<SocketAddr>,
    /// Local admin username for password-based login (alternative to Discord OAuth)
    #[arg(long)]
    admin_username: Option<String>,
    /// Local admin password for password-based login
    #[arg(long)]
    admin_password: Option<String>,
    /// SRS HTTP base URL for the dashboard radio panel (e.g. http://localhost:8081).
    /// bfdb GETs {url}/clients with header X-API-KEY (Ciribob DCS-SRS 2.3+).
    #[arg(long)]
    srs_url: Option<String>,
    /// Value for the X-API-KEY header (HTTP_SERVER_API_KEY in SRS.cfg).
    /// Required even when the key is empty — omit the header and SRS returns 401.
    /// Leave unset to send an empty key (matches a blank HTTP_SERVER_API_KEY).
    #[arg(long)]
    srs_api_key: Option<String>,
    /// Path to the campaign engine config JSON that bflib loads (e.g. ODFv2_CFG).
    /// Enables the admin config editor at GET/POST /api/admin/cfg. Distinct from
    /// --config, which is just dashboard branding.
    #[arg(long)]
    engine_config: Option<PathBuf>,
    /// Origin(s) allowed to make cross-origin, credentialed API requests
    /// (e.g. https://dashboard.example.com). Repeat for multiple origins.
    /// Pass this when a separate dashboard origin calls the API with credentials.
    /// Without it, CORS defaults to same-origin-only and session cookies use
    /// SameSite=Lax. Setting this switches cookies to SameSite=None; Secure,
    /// which requires bfdb over TLS (--cert/--key).
    #[arg(long = "cors-origin")]
    cors_origins: Vec<String>,
    /// Write logs to this file instead of the console (in addition to the
    /// in-process log history/WebSocket stream used by the dashboard's Engine
    /// Log viewer). Lets the launcher's status console stay quiet and just
    /// show whether bfdb is running.
    #[arg(long = "log-file")]
    log_file: Option<PathBuf>,
    /// Base URL of DCSServerBot's RestAPI plugin, including its configured
    /// `prefix` (e.g. http://127.0.0.1:9876/stats). Discord account linking
    /// (dashboard "My Profile", the in-DCS cockpit UI, etc.) resolves a
    /// player's ucid by querying this bot endpoint's /getuser -- bfdb keeps
    /// no Discord-link database of its own; DCSServerBot's own /linkme +
    /// -linkme <token> flow is the only way to link. Leave unset to disable
    /// linking entirely (those features return "account not linked").
    #[arg(long = "dcsserverbot-url")]
    dcsserverbot_url: Option<String>,
    /// X-API-Key for DCSServerBot's RestAPI plugin (the `api_key` in its
    /// restapi.yaml). Required if --dcsserverbot-url is set.
    #[arg(long = "dcsserverbot-api-key")]
    dcsserverbot_api_key: Option<String>,
    /// One-off maintenance: clear the `session` tree (per-round Cfg
    /// snapshot + perf history) and exit immediately without starting the
    /// server. Use this to recover from old Session records that predate a
    /// bincode-incompatible Cfg/Deployable change, which surface as
    /// "string is not valid utf8" errors from /api/admin/perf and
    /// /api/admin/banned. Round/kill/objective/pilot data is untouched.
    #[arg(long = "clear-sessions")]
    clear_sessions: bool,
    /// Wipe derived stats trees and rewind JSONL/archive cursors, then exit.
    /// Next normal start re-ingests from the top with idempotency guards.
    /// Needs --stats-jsonl and/or --stats-dir still present as the source.
    #[arg(long = "rebuild-stats")]
    rebuild_stats: bool,
}

#[derive(Debug, Clone)]
struct AuthConfig {
    client_id:     String,
    client_secret: String,
    redirect_uri:  String,
    guild_id:      String,
    admin_role_id: String,
}

#[derive(Debug, Clone)]
struct LocalAdminConfig {
    username: String,
    password: String,
}

#[derive(Debug, Clone)]
struct BotLinkConfig {
    base_url: String,
    api_key:  String,
}

#[derive(Deserialize)]
struct BotUserEntry {
    ucid: std::string::String,
}

/// Resolves a Discord user's ucid via DCSServerBot's own player-linking
/// database (RestAPI plugin's POST {prefix}/getuser) -- bfdb has no linking
/// store of its own, so this is the only way a Discord session ever becomes
/// a "linked player". Returns `Ok(None)` both when the bot isn't configured
/// and when the bot has no link for this user (both mean "not linked").
/// Never fails outright -- Discord linking is supplementary information for
/// an already-established session, not something that should be able to
/// break login/session-check itself. Any problem talking to the bot (down,
/// misconfigured, bad response) just logs a warning and resolves to "not
/// linked", the same as if the bot genuinely has no link for this user.
async fn resolve_ucid_via_bot(
    bot_cfg: &Option<BotLinkConfig>,
    discord_id: &str,
) -> Option<dcso3::net::Ucid> {
    let cfg = bot_cfg.as_ref()?;
    // Skip local-admin / non-snowflake ids — bot /getuser expects bigint.
    if discord_id.starts_with("local:") || !discord_id.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let result: anyhow::Result<Option<dcso3::net::Ucid>> = async {
        let http = reqwest::Client::new();
        let users: Vec<BotUserEntry> = http
            .post(format!("{}/getuser", cfg.base_url))
            .header("X-API-Key", &cfg.api_key)
            .form(&[("discord_id", discord_id)])
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("DCSServerBot getuser request failed: {e}"))?
            .json()
            .await
            .map_err(|e| anyhow::anyhow!("DCSServerBot getuser response parse failed: {e}"))?;
        Ok(match users.into_iter().next() {
            Some(u) => Some(u.ucid.parse().map_err(|e| anyhow::anyhow!("bad ucid from bot: {e:?}"))?),
            None => None,
        })
    }.await;
    match result {
        Ok(ucid) => ucid,
        Err(e) => {
            log::warn!("DCSServerBot link lookup failed for discord_id={discord_id}: {e:?}");
            None
        }
    }
}

// Units per DCSServerBot's own RestAPI plugin WeatherInfo model:
// temperature=Celsius, wind_speed=knots, wind_direction=degrees,
// pressure=mmHg, clouds_base=feet. Only clouds_base/pressure need
// converting to match bfdb's existing meters/hPa convention.
#[derive(Deserialize, Clone)]
struct BotWeather {
    temperature:    Option<f64>,
    wind_speed:     Option<f64>,
    wind_direction: Option<f64>,
    pressure:       Option<f64>,
    clouds_base:    Option<f64>,
    clouds_density: Option<u8>,
    visibility:     Option<f64>,
}

#[derive(Deserialize, Clone)]
struct BotServerInfo {
    #[serde(default)]
    name:         std::string::String,
    #[serde(default)]
    status:       Option<std::string::String>,
    restart_time: Option<std::string::String>,
    weather:      Option<BotWeather>,
}

/// DCSServerBot's RestAPI plugin serializes datetimes inconsistently across
/// versions -- sometimes RFC3339 with an offset, sometimes a naive
/// "YYYY-MM-DDTHH:MM:SS" with no timezone. Try both; treat a naive one as
/// already UTC (matches how the bot's own scheduler stores it).
fn parse_bot_datetime(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S")
        .ok()
        .map(|ndt| chrono::DateTime::from_naive_utc_and_offset(ndt, chrono::Utc))
}

/// Fetches DCSServerBot's GET {prefix}/servers -- never fails outright,
/// same never-fails contract as resolve_ucid_via_bot (a dashboard falling
/// back to bflib-derived data, or nothing, beats /api/stats breaking
/// because the bot is down). Backs both the restart countdown and live
/// weather, which live in the same response.
async fn fetch_bot_servers(bot_cfg: &Option<BotLinkConfig>) -> Vec<BotServerInfo> {
    let Some(cfg) = bot_cfg.as_ref() else {
        return Vec::new();
    };
    let result: anyhow::Result<Vec<BotServerInfo>> = async {
        let http = reqwest::Client::new();
        let servers: Vec<BotServerInfo> = http
            .get(format!("{}/servers", cfg.base_url))
            .header("X-API-Key", &cfg.api_key)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("DCSServerBot servers request failed: {e}"))?
            .json()
            .await
            .map_err(|e| anyhow::anyhow!("DCSServerBot servers response parse failed: {e}"))?;
        Ok(servers)
    }
    .await;
    match result {
        Ok(v) => v,
        Err(e) => {
            log::warn!("DCSServerBot /servers lookup failed: {e:?}");
            Vec::new()
        }
    }
}

/// Strip decorative / non-ASCII noise so `▌ATTRITION▐ …` still matches bot names.
fn normalize_bot_server_name(s: &str) -> std::string::String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '|' | '/' | '-' | '+') {
                c.to_ascii_lowercase()
            } else if c.is_whitespace() {
                ' '
            } else {
                ' '
            }
        })
        .collect::<std::string::String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Prefer the bot row whose `name` matches `want_name` (`dcs_server_name`).
/// Exact first, then normalized. No match → `None` (keep bflib-local). No want → first row.
async fn fetch_bot_server_info(
    bot_cfg: &Option<BotLinkConfig>,
    want_name: Option<&str>,
) -> Option<BotServerInfo> {
    let servers = fetch_bot_servers(bot_cfg).await;
    if servers.is_empty() {
        return None;
    }
    match want_name {
        Some(want) => {
            if let Some(s) = servers.iter().find(|s| s.name == want) {
                return Some(s.clone());
            }
            let want_n = normalize_bot_server_name(want);
            let mut hits: Vec<BotServerInfo> = servers
                .iter()
                .filter(|s| normalize_bot_server_name(&s.name) == want_n)
                .cloned()
                .collect();
            if hits.len() == 1 {
                return hits.pop();
            }
            let names: Vec<&str> = servers.iter().map(|s| s.name.as_str()).collect();
            log::warn!(
                "DCSServerBot: no server named {want:?} (normalized {want_n:?}); have {names:?} — using bflib-local restart/weather"
            );
            None
        }
        None => servers.into_iter().next(),
    }
}

/// Calls one of DCSServerBot's RestAPI instance/mission control endpoints
/// (POST {base_url}/{path}?server_name=...) against the single server this
/// deployment assumes -- the server name is looked up from GET /servers on
/// every call rather than cached, since it's cheap and avoids acting on a
/// stale name after the bot restarts or the server gets renamed. Unlike
/// resolve_ucid_via_bot/fetch_bot_server_info this does NOT swallow errors:
/// these are admin-triggered actions (start/stop/restart the live DCS
/// server), so the caller needs to know if it actually happened.
async fn bot_instance_action(
    bot_cfg: &Option<BotLinkConfig>,
    path: &str,
) -> anyhow::Result<serde_json::Value> {
    let cfg = bot_cfg.as_ref().ok_or_else(|| {
        anyhow::anyhow!("DCSServerBot is not configured (--dcsserverbot-url/--dcsserverbot-api-key)")
    })?;
    let http = reqwest::Client::new();
    let servers: Vec<BotServerInfo> = http
        .get(format!("{}/servers", cfg.base_url))
        .header("X-API-Key", &cfg.api_key)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("DCSServerBot /servers request failed: {e}"))?
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("DCSServerBot /servers response parse failed: {e}"))?;
    let name = servers
        .into_iter()
        .next()
        .map(|s| s.name)
        .filter(|n| !n.is_empty())
        .ok_or_else(|| anyhow::anyhow!("DCSServerBot has no servers registered"))?;
    let resp = http
        .post(format!("{}/{path}", cfg.base_url))
        .header("X-API-Key", &cfg.api_key)
        .query(&[("server_name", name.as_str())])
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("DCSServerBot {path} request failed: {e}"))?;
    let status = resp.status();
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("DCSServerBot {path} response parse failed: {e}"))?;
    if !status.is_success() {
        anyhow::bail!("DCSServerBot {path} returned {status}: {body}");
    }
    Ok(body)
}

#[derive(Debug)]
struct Error(anyhow::Error);

impl Reply for Error {
    fn into_response(self) -> Response {
        let body = serde_json::json!({ "error": format!("{:?}", self.0) });
        warp::reply::with_status(
            warp::reply::json(&body),
            warp::http::StatusCode::INTERNAL_SERVER_ERROR,
        )
        .into_response()
    }
}

impl From<anyhow::Error> for Error {
    fn from(value: anyhow::Error) -> Self {
        Self(value)
    }
}

// ── Real-time log broadcaster ─────────────────────────────────────────────────

const LOG_HISTORY_CAP: usize = 500;

type LogHistory = Arc<Mutex<VecDeque<String>>>;

#[derive(Debug, Clone, Serialize)]
struct LogLine {
    ts:     String,
    level:  String,
    target: String,
    msg:    String,
}

struct BroadcastLogger {
    inner:   env_logger::Logger,
    tx:      broadcast::Sender<String>,
    history: LogHistory,
}

impl log::Log for BroadcastLogger {
    fn enabled(&self, meta: &log::Metadata) -> bool {
        self.inner.enabled(meta)
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        self.inner.log(record);
        let line = LogLine {
            ts:     chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            level:  record.level().to_string(),
            target: record.target().to_string(),
            msg:    record.args().to_string(),
        };
        if let Ok(json) = serde_json::to_string(&line) {
            let mut hist = self.history.lock().unwrap();
            if hist.len() >= LOG_HISTORY_CAP {
                hist.pop_front();
            }
            hist.push_back(json.clone());
            let _ = self.tx.send(json);
        }
    }

    fn flush(&self) {
        self.inner.flush();
    }
}

fn json_response(data: String) -> impl warp::Reply {
    reply::with_header(
        reply::with_header(data, "content-type", "application/json"),
        "cache-control",
        "no-store",
    )
}

/// Filter empty / literal `"nil"`. Remaining gaps → `"Guns"`: DCS gun hits usually
/// omit `weapon_name`; missiles are backfilled from prior Shot when possible.
fn display_weapon(name: Option<&str>) -> std::string::String {
    name.map(str::trim)
        .filter(|w| !w.is_empty() && *w != "nil")
        .unwrap_or("Guns")
        .to_string()
}

fn kill_weapon(dead: &bfprotocols::shots::Dead, shot: &bfprotocols::shots::Shot) -> std::string::String {
    display_weapon(dead.resolve_weapon_name(shot))
}

/// Airframe for a shot; Hit path used to omit `shooter_typ` — fall back to
/// another shot by the same player that still has a type name.
fn shot_airframe(
    dead: &bfprotocols::shots::Dead,
    shot: &bfprotocols::shots::Shot,
) -> Option<std::string::String> {
    if let Some(t) = shot.shooter_typ.as_ref() {
        return Some(t.to_string());
    }
    let Some(ucid) = shot.shooter.ucid() else {
        return None;
    };
    dead.shots.iter().rev().find_map(|s| {
        if s.shooter.ucid() == Some(ucid) {
            s.shooter_typ.as_ref().map(|t| t.to_string())
        } else {
            None
        }
    })
}

// ── Campaign config handler ──────────────────────────────────────────

async fn api_config(cfg_json: Arc<String>) -> impl warp::Reply {
    reply::with_header(
        reply::with_header((*cfg_json).clone(), "content-type", "application/json"),
        "cache-control",
        "no-store",
    )
}

// ── API handlers ────────────────────────────────────────────────────

/// GET /api/rounds — round history for one instance (`?instance=`), or all
/// when `?instance=all`. Each row includes its `instance` id.
async fn api_rounds(
    db: StatsDb,
    q: std::collections::HashMap<std::string::String, std::string::String>,
    inst: Inst,
) -> std::result::Result<impl warp::Reply, Error> {
    let all = q.get("instance").map(|s| s == "all").unwrap_or(false);
    let data = task::block_in_place(|| -> Result<String> {
        let rounds = db.all_rounds()?;
        let entries: Vec<_> = rounds
            .iter()
            .filter_map(|(scenario, rid, round)| {
                let owner = db.round_instance_of(*rid);
                if !all && owner != inst.id {
                    return None;
                }
                Some(serde_json::json!({
                    "id": rid.0,
                    "instance": owner.to_string(),
                    "scenario": scenario.to_string(),
                    "start": round.start.to_rfc3339(),
                    "end": round.end.map(|d| d.to_rfc3339()),
                    "active": round.end.is_none(),
                    "winner": round.winner.map(|s| format!("{s:?}")),
                }))
            })
            .collect();
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}

/// GET /api/leaderboard — pilot aggregates for one instance (`?instance=`).
/// Omit `round`/`scope` for all-time; `?scope=current` = open campaign round;
/// `?round=N` scopes to that round id.
/// Requires login + completed -linkme (UCID), or admin.
async fn api_leaderboard(
    session_id: Option<Uuid>,
    db: StatsDb,
    inst: Inst,
    round_id: Option<u64>,
    current_only: bool,
) -> std::result::Result<impl warp::Reply, Error> {
    let Some(id) = session_id else {
        return Err(anyhow::anyhow!("not logged in").into());
    };
    let session = task::block_in_place(|| db.get_session(id))?
        .ok_or_else(|| anyhow::anyhow!("session expired"))?;
    if !session.is_admin {
        let _ = session_ucid(&db, &session).ok_or_else(|| {
            anyhow::anyhow!("account not linked — type -linkme <code> in DCS chat")
        })?;
    }
    let data = task::block_in_place(|| -> Result<String> {
        // Only pilots with a linked dashboard account (same set as admin "linked").
        let linked = db.web_auth().linked_ucids()?;
        // CURRENT: open round only (do not fall back to latest closed).
        let round = if current_only {
            db.latest_rounds_for(&inst.id)?
                .into_iter()
                .find(|(_, _, r)| r.end.is_none())
                .map(|(_, rid, _)| rid)
        } else {
            match round_id {
                Some(rid) => db.resolve_round_id(&inst.id, Some(rid))?,
                None => None,
            }
        };
        if (current_only || round_id.is_some()) && round.is_none() {
            return Ok("[]".to_string());
        }
        let pilots = db.pilot_leaderboard(round, Some(&inst.id))?;
        let mut entries = Vec::with_capacity(pilots.len().min(linked.len()));
        for (ucid, name, agg) in &pilots {
            if !linked.contains(&ucid.to_string()) {
                continue;
            }
            let side = db
                .pilot_current_side(ucid)
                .ok()
                .flatten()
                .filter(|s| matches!(s, dcso3::coalition::Side::Blue | dcso3::coalition::Side::Red))
                .map(|s| format!("{s:?}"));
            let id = db.public_id_for(ucid)?;
            entries.push(serde_json::json!({
                "id": id,
                "name": name.to_string(),
                "side": side,
                "air_kills": agg.air_kills,
                "ground_kills": agg.ground_kills,
                "ship_kills": agg.ship_kills,
                "ground_air_kills": agg.ground_air_kills,
                "ground_ground_kills": agg.ground_ground_kills,
                "ground_ship_kills": agg.ground_ship_kills,
                "csar": agg.csar,
                "captures": agg.captures,
                "repairs": agg.repairs,
                "supply_transfers": agg.supply_transfers,
                "troops": agg.troops,
                "farps": agg.farps,
                "deploys": agg.deploys,
                "actions": agg.actions,
                "deaths": agg.deaths,
                "hours": agg.hours,
                "donated_points": agg.donated_points,
            }));
        }
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}

/// GET /api/pilots — public pilot ids + names (all-time, for name resolution)
/// `?dcs=1` returns last DCS join names (Kill Feed); default uses pinned display names.
async fn api_all_pilots(
    db: StatsDb,
    q: std::collections::HashMap<String, String>,
) -> std::result::Result<impl warp::Reply, Error> {
    let data = task::block_in_place(|| -> Result<String> {
        let dcs_names = q
            .get("dcs")
            .is_some_and(|s| s == "1" || s.eq_ignore_ascii_case("true"));
        let pilots = if dcs_names {
            db.all_pilot_dcs_names()?
        } else {
            db.all_pilot_names()?
        };
        let mut entries = Vec::with_capacity(pilots.len());
        for (ucid, name) in &pilots {
            entries.push(serde_json::json!({
                "id": db.public_id_for(ucid)?,
                "name": name.to_string(),
            }));
        }
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}

/// Call one of bflib's netidx RPC procs and return its reply as an owned
/// String (bail on Value::Error or an unexpected reply shape).
/// Move an existing log file aside as `<stem><UTC-timestamp>.<ext>` so each run
/// starts a fresh file. No-op if the file doesn't exist. Mirrors bflib's
/// `rotate_log`.
fn rotate_log(path: &std::path::Path) {
    if !path.exists() {
        return;
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("log");
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("bfdb");
    let ts: std::string::String = chrono::Utc::now()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        .chars()
        .filter(|c| *c != '-' && *c != ':')
        .collect();
    let rotated = path.with_file_name(format!("{stem}{ts}.{ext}"));
    if let Err(e) = std::fs::rename(path, &rotated) {
        eprintln!("could not rotate log file {path:?} to {rotated:?}: {e}");
    }
}

async fn call_engine_rpc_str(
    db: &StatsDb,
    proc_name: &str,
    args: Vec<(&str, netidx::publisher::Value)>,
) -> std::result::Result<std::string::String, Error> {
    use netidx::publisher::Value;
    let inst = db.default_state();
    match db.call_engine_rpc(&inst, proc_name, args).await? {
        Value::Error(e) => Err(Error(anyhow::anyhow!("{e}"))),
        Value::String(s) => Ok(s.to_string()),
        other => Err(Error(anyhow::anyhow!("unexpected RPC reply: {other:?}"))),
    }
}

async fn call_engine_rpc_str_for(
    db: &StatsDb,
    inst: &db::InstanceState,
    proc_name: &str,
    args: Vec<(&str, netidx::publisher::Value)>,
) -> std::result::Result<std::string::String, Error> {
    use netidx::publisher::Value;
    match db.call_engine_rpc(inst, proc_name, args).await? {
        Value::Error(e) => Err(Error(anyhow::anyhow!("{e}"))),
        Value::String(s) => Ok(s.to_string()),
        other => Err(Error(anyhow::anyhow!("unexpected RPC reply: {other:?}"))),
    }
}

async fn api_objectives(
    db: StatsDb,
    inst: Inst,
    round_id: Option<u64>,
) -> std::result::Result<impl warp::Reply, Error> {
    let (mut entries, is_active) = task::block_in_place(|| -> Result<(Vec<serde_json::Value>, bool)> {
        let rounds = db.latest_rounds_for(&inst.id)?;
        let active_rid = rounds.iter().find(|(_, _, r)| r.end.is_none()).map(|(_, rid, _)| *rid);
        let Some(rid) = db.resolve_round_id(&inst.id, round_id)? else {
            return Ok((vec![], false));
        };
        let is_active = active_rid == Some(rid);
        let objs = db.objectives_for_round(rid)?;
        let entries: Vec<_> = objs
            .iter()
            .filter_map(|(oid, obj)| {
                // Special SAM sites are secret objectives -- hidden entirely.
                if obj.kind.is_special_sam_site() {
                    return None;
                }
                // Carrier groups are shown for status (health/supply/owner/etc)
                // but their position is withheld -- it's mobile and sensitive.
                let hide_pos = obj.kind.is_carrier_group();
                let mobile = matches!(
                    &obj.kind,
                    ObjectiveKind::Farp { mobile: true, .. }
                );
                Some(serde_json::json!({
                    "id": format!("{:?}", oid),
                    "name": obj.name.to_string(),
                    "kind": obj.kind.name(),
                    "owner": format!("{:?}", obj.owner),
                    "lat": if hide_pos { 0.0 } else { obj.pos.latitude },
                    "lon": if hide_pos { 0.0 } else { obj.pos.longitude },
                    "health": obj.health,
                    "logi": obj.logi,
                    "supply": obj.supply,
                    "fuel": obj.fuel,
                    "production": obj.production,
                    "last_change": obj.last_change.to_rfc3339(),
                    // Overwritten below with live values for the active round,
                    // when bflib is reachable. Historical rounds keep the defaults.
                    "priority": false,
                    "threatened": obj.threatened,
                    "captureable": false,
                    "mobile": mobile,
                }))
            })
            .collect();
        Ok((entries, is_active))
    })?;

    // The priority flag is live engine state, not something bfdb persists on
    // its own -- refresh it from bflib for the currently active round only.
    // bflib's netidx RPC has no timeout of its own, so if the mission is
    // restarting/unreachable this call would otherwise hang the whole
    // request indefinitely -- bound it so /api/objectives always answers
    // within 8s, falling back to the persisted (possibly stale)
    // priority flags on timeout rather than blocking every caller (including
    // the Discord bot's poller, which has its own 10s client timeout).
    if is_active {
        match tokio::time::timeout(
            std::time::Duration::from_secs(8),
            call_engine_rpc_str_for(&db, &inst, "query-objectives", vec![]),
        ).await {
            Ok(Ok(json)) => {
                match serde_json::from_str::<Vec<bfprotocols::api::ObjectiveInfo>>(&json) {
                    Ok(live) => {
                        // The persisted health/logi/supply/fuel can lag the engine
                        // (e.g. after a mission reload re-emits Stat::Objective at
                        // 100, or if the archive replay missed a batch), which made
                        // the tactical map disagree with the in-game markup. For the
                        // active round, take these straight from the engine.
                        // Match by ObjectiveId — ME mirrors (OPRR/OPRB Ind.Park.N)
                        // share display names; a name key collapsed both to one owner.
                        let by_id: std::collections::HashMap<String, &bfprotocols::api::ObjectiveInfo> =
                            live.iter()
                                .map(|o| (format!("{:?}", o.id), o))
                                .collect();
                        for entry in entries.iter_mut() {
                            if let Some(id) = entry.get("id").and_then(|n| n.as_str()) {
                                if let Some(&o) = by_id.get(id) {
                                    entry["priority"] = serde_json::Value::Bool(o.priority);
                                    entry["health"] = serde_json::json!(o.health);
                                    entry["logi"] = serde_json::json!(o.logi);
                                    entry["supply"] = serde_json::json!(o.supply);
                                    entry["fuel"] = serde_json::json!(o.fuel);
                                    entry["owner"] = serde_json::json!(format!("{:?}", o.owner));
                                    entry["threatened"] = serde_json::Value::Bool(o.threatened);
                                    entry["captureable"] = serde_json::Value::Bool(o.captureable);
                                    // Occupied OLO: engine omits production — clear stale persisted %.
                                    match o.production {
                                        Some(p) => entry["production"] = serde_json::json!(p),
                                        None => {
                                            entry["production"] = serde_json::Value::Null;
                                        }
                                    }
                                    if let Some(ref dn) = o.display_name {
                                        entry["display_name"] = serde_json::json!(dn);
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => log::warn!(
                        "api_objectives: query-objectives JSON parse failed: {e}; body_prefix={:?}",
                        json.chars().take(180).collect::<String>()
                    ),
                }
            }
            Ok(Err(e)) => log::warn!("api_objectives: query-objectives RPC failed: {}", e.0),
            Err(_) => log::warn!("api_objectives: query-objectives RPC timed out after 8s, engine may be unreachable"),
        }
    }

    let data = serde_json::to_string(&entries).map_err(|e| Error(e.into()))?;
    Ok(json_response(data))
}

/// GET /api/frontline?round=N — the dividing line between blue-held and
/// red-held ground, as `{mid, blue, red}` where each is a `[[lat, lon], …]`
/// polyline. Computed with the exact same code bflib uses for the F10-map
/// overlay (`bfprotocols::frontline`). Empty rounds return
/// `{mid:[],blue:[],red:[]}` (not `[]`) so the dashboard TacMap can `.map` safely.
/// Fowl F10/HTML live-map ribbons stay in `bflib` `front_line` — separate path.
async fn api_frontline(
    db: StatsDb,
    inst: Inst,
    round_id: Option<u64>,
) -> std::result::Result<impl warp::Reply, Error> {
    let empty = || Ok(r#"{"mid":[],"blue":[],"red":[]}"#.to_string());
    let data = task::block_in_place(|| -> Result<String> {
        let Some(rid) = db.resolve_round_id(&inst.id, round_id)? else {
            return empty();
        };
        let objs = db.objectives_for_round(rid)?;

        // Owned capturable ground only — no dynamic FARPs, no OPR (Production).
        // Fowl F10/Discord front_line is a separate path and is not filtered here.
        let ll: Vec<(f64, f64, dcso3::coalition::Side)> = objs
            .iter()
            .filter(|(_, o)| matches!(o.owner, dcso3::coalition::Side::Blue | dcso3::coalition::Side::Red))
            .filter(|(_, o)| {
                !matches!(
                    o.kind,
                    ObjectiveKind::Farp { .. } | ObjectiveKind::Production
                )
            })
            .filter(|(_, o)| o.pos.latitude != 0.0 || o.pos.longitude != 0.0)
            .map(|(_, o)| (o.pos.latitude, o.pos.longitude, o.owner))
            .collect();
        if ll.len() < 4 {
            return empty();
        }

        // Project lat/lon to a local equirectangular frame in metres so the
        // metre-denominated tuning in bfprotocols::frontline means the same
        // thing here as it does in the engine.
        const M_PER_DEG: f64 = 111_320.0;
        let lat0 = ll.iter().map(|(la, _, _)| *la).sum::<f64>() / ll.len() as f64;
        let lon0 = ll.iter().map(|(_, lo, _)| *lo).sum::<f64>() / ll.len() as f64;
        let coslat = lat0.to_radians().cos().max(1e-6);
        let to_m = |lat: f64, lon: f64| ((lat - lat0) * M_PER_DEG, (lon - lon0) * M_PER_DEG * coslat);
        let to_ll = |x: f64, y: f64| [lat0 + x / M_PER_DEG, lon0 + y / (M_PER_DEG * coslat)];

        let pts: Vec<(f64, f64, f64)> = ll
            .iter()
            .map(|&(lat, lon, side)| {
                let (x, y) = to_m(lat, lon);
                (x, y, if side == dcso3::coalition::Side::Blue { 1.0 } else { -1.0 })
            })
            .collect();

        // Default Params use σ up to 95 km; after dropping OPR/FARP the median
        // spacing grows and the field becomes a smooth arc that can leave an
        // isolated OFO on the wrong side of the opposite-colour ribbon.
        // Tight σ + higher edge_level pulls coloured lines onto own ground.
        let params = bfprotocols::frontline::Params {
            sigma_mult: 1.15,
            sigma_min: 8_000.0,
            sigma_max: 25_000.0,
            contested_mult: 2.2,
            edge_level: 0.28,
            ..bfprotocols::frontline::Params::default()
        };
        let fl = bfprotocols::frontline::compute(&pts, &params);

        // Trim tails that leave the objective belt. Use *any* side: the coloured
        // ribbon sits in the contested band between red and blue, so same-side-only
        // either deleted real front (frac filter) or kept everything (closed-only).
        const ORPHAN_MAX_M: f64 = 100_000.0;
        const MIN_RUN_VERTS: usize = 3;
        let near_any = |p: &[f64; 2]| -> bool {
            let max2 = ORPHAN_MAX_M * ORPHAN_MAX_M;
            pts.iter().any(|&(x, y, _)| {
                let dx = p[0] - x;
                let dy = p[1] - y;
                dx * dx + dy * dy <= max2
            })
        };
        let trim_line = |line: &[[f64; 2]]| -> Vec<Vec<[f64; 2]>> {
            let mut out = Vec::new();
            let mut run: Vec<[f64; 2]> = Vec::new();
            let flush = |run: &mut Vec<[f64; 2]>, out: &mut Vec<Vec<[f64; 2]>>| {
                if run.len() >= MIN_RUN_VERTS {
                    out.push(std::mem::take(run));
                } else {
                    run.clear();
                }
            };
            for p in line {
                if near_any(p) {
                    run.push(*p);
                } else {
                    flush(&mut run, &mut out);
                }
            }
            flush(&mut run, &mut out);
            out
        };
        let mut blue = Vec::new();
        for l in &fl.blue {
            blue.extend(trim_line(l));
        }
        let mut red = Vec::new();
        for l in &fl.red {
            red.extend(trim_line(l));
        }
        if fl.blue.len() != blue.len() || fl.red.len() != red.len() {
            log::info!(
                "api_frontline: trimmed ribbons (blue {}→{} runs, red {}→{} runs)",
                fl.blue.len(),
                blue.len(),
                fl.red.len(),
                red.len()
            );
        }

        let cvt = |lines: &[Vec<[f64; 2]>]| -> Vec<Vec<[f64; 2]>> {
            lines
                .iter()
                .map(|l| l.iter().map(|q| to_ll(q[0], q[1])).collect())
                .collect()
        };
        let out = serde_json::json!({
            // Dashboard SITREP does not draw the white F=0 ribbon; keep key for API shape.
            "mid": [],
            "blue": cvt(&blue),
            "red": cvt(&red),
        });
        Ok(serde_json::to_string(&out)?)
    })?;
    Ok(json_response(data))
}

/// GET /api/briefing?side=blue — the per-side kneeboard briefing (navaids,
/// radios, artillery, deployables, threats). Proxied live from the engine;
/// only meaningful for the active round.
async fn api_briefing(
    db: StatsDb,
    inst: Inst,
    query: std::collections::HashMap<std::string::String, std::string::String>,
) -> std::result::Result<impl warp::Reply, Error> {
    use netidx::publisher::Value;
    // dcso3's Side::from_str only accepts lowercase.
    let side = match query.get("side").map(|s| s.to_ascii_lowercase()) {
        Some(s) if s.starts_with('r') => "red",
        Some(s) if s.starts_with('n') => "neutral",
        _ => "blue",
    };
    match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        call_engine_rpc_str_for(
            &db,
            &inst,
            "query-briefing",
            vec![("side", Value::from(side.to_string()))],
        ),
    )
    .await
    {
        Ok(Ok(data)) => Ok(json_response(data)),
        Ok(Err(e)) => {
            log::warn!("api_briefing: query-briefing RPC failed ({side}): {}", e.0);
            Err(e)
        }
        Err(_) => {
            log::warn!("api_briefing: query-briefing RPC timed out after 5s ({side}) -- engine unreachable or old bflib.dll");
            Err(Error(anyhow::anyhow!("engine did not answer query-briefing (unreachable, or bflib.dll predates this feature)")))
        }
    }
}

fn public_id_opt(db: &StatsDb, ucid: Option<&dcso3::net::Ucid>) -> Result<Option<std::string::String>> {
    match ucid {
        Some(u) => Ok(Some(db.public_id_for(u)?)),
        None => Ok(None),
    }
}

/// GET /api/war-losses?scope=current|all&round=N — victim-side WAR LOSSES for SITREP.
async fn api_war_losses(
    db: StatsDb,
    inst: Inst,
    scope: Option<String>,
    round_id: Option<u64>,
) -> std::result::Result<impl warp::Reply, Error> {
    let data = task::block_in_place(|| -> Result<String> {
        let all_time = matches!(
            scope.as_deref().map(|s| s.to_ascii_lowercase()).as_deref(),
            Some("all") | Some("all_time") | Some("all-time")
        );
        let rows = db.war_losses(&inst.id, all_time, round_id)?;
        let categories: Vec<_> = rows
            .into_iter()
            .map(|(c, blue, red)| {
                serde_json::json!({
                    "id": c.id(),
                    "label": c.label(),
                    "tip": c.label(),
                    "divider_before": c.divider_before(),
                    "blue": blue,
                    "red": red,
                })
            })
            .collect();
        Ok(serde_json::to_string(&serde_json::json!({
            "scope": if all_time { "all" } else { "current" },
            "categories": categories,
        }))?)
    })?;
    Ok(json_response(data))
}

async fn api_kills(
    db: StatsDb,
    inst: Inst,
    round_id: Option<u64>,
    limit: Option<usize>,
) -> std::result::Result<impl warp::Reply, Error> {
    let data = task::block_in_place(|| -> Result<String> {
        let Some(rid) = db.resolve_round_id(&inst.id, round_id)? else {
            return Ok("[]".to_string());
        };
        let kills = db.recent_kills(rid, limit.unwrap_or(50))?;
        let static_kills = db.recent_static_kills(rid, limit.unwrap_or(50))?;
        let mut entries = Vec::with_capacity(kills.len() + static_kills.len());
        for dead in &kills {
            let victim_side = format!("{:?}", dead.victim.side());
            // Same classification as air_kills/ground_kills in the stats
            // aggregator (record_kill) -- lets API consumers (e.g. the
            // Discord kill-streak/achievement poller) filter on air kills
            // specifically instead of guessing from target_type's raw DCS
            // unit-type string.
            let is_air = db.victim_is_air(rid, &dead.victim).unwrap_or(false);
            let is_ship = db
                .victim_is_ship(rid, &dead.victim, Some(dead))
                .unwrap_or(false);
            // Last non-self hit = finishing blow (ignore DCS self-hit noise).
            let killer = match dead
                .shots
                .iter()
                .filter(|s| s.hit && s.shooter.unit() != dead.victim.unit())
                .max_by_key(|s| s.time)
                .or_else(|| dead.shots.iter().filter(|s| s.hit).max_by_key(|s| s.time))
                .or_else(|| dead.shots.last())
            {
                Some(s) => Some(serde_json::json!({
                    "id": public_id_opt(&db, s.shooter.ucid())?,
                    "side": format!("{:?}", s.shooter.side()),
                    "weapon": kill_weapon(dead, s),
                    "airframe": shot_airframe(dead, s),
                })),
                None => None,
            };
            entries.push(serde_json::json!({
                "time": dead.time.to_rfc3339(),
                "victim": {
                    "id": public_id_opt(&db, dead.victim.ucid())?,
                    "side": victim_side,
                },
                "killer": killer,
                "target_type": dead.shots.first().map(|s| s.target_typ.to_string()),
                "is_air": is_air,
                "is_ship": is_ship,
                "static_kill": false,
            }));
        }
        for sk in &static_kills {
            entries.push(serde_json::json!({
                "time": sk.time.to_rfc3339(),
                "victim": {
                    "id": serde_json::Value::Null,
                    "side": format!("{:?}", sk.owner),
                },
                "killer": {
                    "id": db.public_id_for(&sk.by)?,
                    "side": format!("{:?}", sk.side),
                    "weapon": display_weapon(sk.weapon_name.as_deref()),
                    "airframe": sk.shooter_typ,
                },
                "target_type": sk.target_typ,
                "objective": sk.objective,
                "static_kind": format!("{:?}", sk.kind),
                "points": sk.points,
                "is_air": false,
                "is_ship": false,
                "static_kill": true,
            }));
        }
        entries.sort_by(|a, b| {
            let ta = a.get("time").and_then(|v| v.as_str()).unwrap_or("");
            let tb = b.get("time").and_then(|v| v.as_str()).unwrap_or("");
            tb.cmp(ta)
        });
        entries.truncate(limit.unwrap_or(50));
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}

async fn api_pilot(
    pilot_key: String,
    db: StatsDb,
    inst: Inst,
) -> std::result::Result<impl warp::Reply, Error> {
    let data = task::block_in_place(|| -> Result<String> {
        let ucid = db.resolve_pilot_key(&pilot_key)?;
        let id = db.public_id_for(&ucid)?;
        match db.pilot_detail(&ucid)? {
            None => Ok(serde_json::json!({ "error": "not found" }).to_string()),
            Some((name, agg)) => {
                let side = db
                    .pilot_side_for_instance(&ucid, &inst.id)
                    .ok()
                    .flatten()
                    .filter(|s| matches!(s, dcso3::coalition::Side::Blue | dcso3::coalition::Side::Red))
                    .map(|s| format!("{s:?}"));
                Ok(serde_json::to_string(&serde_json::json!({
                    "id": id,
                    "name": name.to_string(),
                    "side": side,
                    "air_kills": agg.air_kills,
                    "ground_kills": agg.ground_kills,
                    "ship_kills": agg.ship_kills,
                    "ground_air_kills": agg.ground_air_kills,
                    "ground_ground_kills": agg.ground_ground_kills,
                    "ground_ship_kills": agg.ground_ship_kills,
                    "csar": agg.csar,
                    "captures": agg.captures,
                    "repairs": agg.repairs,
                    "supply_transfers": agg.supply_transfers,
                    "troops": agg.troops,
                    "farps": agg.farps,
                    "deploys": agg.deploys,
                    "actions": agg.actions,
                    "deaths": agg.deaths,
                    "hours": agg.hours,
                    "donated_points": agg.donated_points,
                }))?)
            }
        }
    })?;
    Ok(json_response(data))
}

/// GET /api/pilot/:id/sorties — all sorties for a pilot (public id; legacy UCID accepted)
async fn api_pilot_sorties(
    pilot_key: String,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let data = task::block_in_place(|| -> Result<String> {
        let ucid = db.resolve_pilot_key(&pilot_key)?;
        let sorties = db.pilot_sorties(&ucid)?;
        let mut entries = Vec::with_capacity(sorties.len());
        for (round_id, sortie_id, s, crashed, restart) in sorties.iter().rev() {
            let duration_secs = s
                .land
                .map(|l| (l - s.takeoff).num_seconds().max(0))
                .unwrap_or(0);
            let restart = *restart && s.land.is_some();
            // Takeoff-stamped side when present; legacy rows fall back to round_info.
            let side = db
                .pilot_sortie_side(&ucid, *round_id, *sortie_id)?
                .map(|s| format!("{s:?}"));
            let instance = db.round_instance_of(*round_id).to_string();
            entries.push(serde_json::json!({
                "round_id": round_id.0,
                "instance": instance,
                "aircraft": s.vehicle.to_string(),
                "side": side,
                "takeoff": s.takeoff.to_rfc3339(),
                "land": s.land.map(|l| l.to_rfc3339()),
                "duration_secs": duration_secs,
                "landed": s.land.is_some() && !*crashed && !restart,
                "restart": restart,
            }));
        }
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}

/// GET /api/pilot/:id/breakdown — per-round aggregates for a pilot
async fn api_pilot_breakdown(
    pilot_key: String,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let data = task::block_in_place(|| -> Result<String> {
        let ucid = db.resolve_pilot_key(&pilot_key)?;
        let rounds = db.pilot_round_breakdown(&ucid)?;
        let entries: Vec<_> = rounds.iter().map(|(scenario, rid, agg)| serde_json::json!({
            "round_id": rid.0,
            "scenario": scenario,
            "air_kills": agg.air_kills,
            "ground_kills": agg.ground_kills,
            "ship_kills": agg.ship_kills,
            "ground_air_kills": agg.ground_air_kills,
            "ground_ground_kills": agg.ground_ground_kills,
            "ground_ship_kills": agg.ground_ship_kills,
            "csar": agg.csar,
            "captures": agg.captures,
            "repairs": agg.repairs,
            "supply_transfers": agg.supply_transfers,
            "troops": agg.troops,
            "farps": agg.farps,
            "deploys": agg.deploys,
            "actions": agg.actions,
            "deaths": agg.deaths,
            "hours": agg.hours,
        })).collect();
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}

/// GET /api/pilot/:id/kills — all kills made by a pilot
async fn api_pilot_kills(
    pilot_key: String,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let data = task::block_in_place(|| -> Result<String> {
        let ucid = db.resolve_pilot_key(&pilot_key)?;
        let kills = db.pilot_kills_for(&ucid)?;
        let static_kills = db.pilot_static_kills_for(&ucid)?;
        let mut entries = Vec::with_capacity(kills.len() + static_kills.len());
        for (round_id, dead) in &kills {
            // Same as Kill Feed: finishing blow (latest non-self hit).
            let shot = dead
                .shots
                .iter()
                .filter(|s| s.hit && s.shooter.unit() != dead.victim.unit())
                .max_by_key(|s| s.time)
                .or_else(|| dead.shots.iter().filter(|s| s.hit).max_by_key(|s| s.time))
                .or_else(|| dead.shots.last());
            let weapon = shot
                .map(|s| kill_weapon(dead, s))
                .unwrap_or_else(|| display_weapon(None));
            let airframe = shot.and_then(|s| shot_airframe(dead, s));
            let target_type = shot.map(|s| s.target_typ.to_string());
            let victim_side = format!("{:?}", dead.victim.side());
            entries.push(serde_json::json!({
                "round_id": round_id.0,
                "time": dead.time.to_rfc3339(),
                "victim_id": public_id_opt(&db, dead.victim.ucid())?,
                "victim_side": victim_side,
                "target_type": target_type,
                "weapon": weapon,
                "killer_airframe": airframe,
                "static_kill": false,
            }));
        }
        for (round_id, sk) in &static_kills {
            entries.push(serde_json::json!({
                "round_id": round_id.0,
                "time": sk.time.to_rfc3339(),
                "victim_id": serde_json::Value::Null,
                "victim_side": format!("{:?}", sk.owner),
                "target_type": sk.target_typ,
                "weapon": display_weapon(sk.weapon_name.as_deref()),
                "killer_airframe": sk.shooter_typ,
                "objective": sk.objective,
                "static_kind": format!("{:?}", sk.kind),
                "points": sk.points,
                "static_kill": true,
            }));
        }
        entries.sort_by(|a, b| {
            let ta = a.get("time").and_then(|v| v.as_str()).unwrap_or("");
            let tb = b.get("time").and_then(|v| v.as_str()).unwrap_or("");
            tb.cmp(ta)
        });
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}

/// GET /api/pilot/:id/deploys — all deployable-crate deploys done by a pilot
async fn api_pilot_deploys(
    pilot_key: String,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let data = task::block_in_place(|| -> Result<String> {
        let ucid = db.resolve_pilot_key(&pilot_key)?;
        let deploys = db.pilot_deploys_for(&ucid)?;
        let entries: Vec<_> = deploys.iter().map(|(round_id, rec)| {
            serde_json::json!({
                "round_id": round_id.0,
                "time": rec.time.to_rfc3339(),
                "deployable": rec.deployable,
                "aircraft": rec.aircraft,
                "method": rec.method,
            })
        }).collect();
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}

async fn api_stats(
    db: StatsDb,
    inst: Inst,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    let mut value = task::block_in_place(|| -> Result<serde_json::Value> {
        let rounds = db.latest_rounds_for(&inst.id)?;
        let active_round = rounds.iter().find(|(_, _, r)| r.end.is_none());
        let active_rid = active_round.map(|(_, rid, _)| *rid);
        let pilots = db.pilot_leaderboard(active_rid, None)?;
        let obj_count = if let Some((_, rid, _)) = active_round {
            // Match the filtering in api_objectives (only special SAM sites
            // are hidden now) so this count stays consistent with what
            // /api/objectives actually reports.
            db.objectives_for_round(*rid)?
                .iter()
                .filter(|(_, obj)| !obj.kind.is_special_sam_site())
                .count()
        } else {
            0
        };
        // Unique kill events in the open round (0 if none). Do not sum pilot
        // air/ground credits (shared kills inflate) or fall back to all-time.
        let total_kills: u32 = match active_rid {
            Some(rid) => db.round_kill_count(rid)?,
            None => 0,
        };
        // Fallback only -- bflib's own session stop_time, used when
        // DCSServerBot isn't configured/reachable (see below, api_stats
        // prefers the bot's own scheduler restart time when available,
        // since that's what actually restarts the server on this setup).
        let local_restart_at = active_round
            .and_then(|(_, rid, _)| db.active_session_stop(*rid))
            .map(|t| t.to_rfc3339());
        let weather = db.latest_weather(&inst).map(|w| serde_json::json!({
            "temp_c": w.temp_c,
            "wind_speed_kts": w.wind_speed_kts,
            "wind_from_deg": w.wind_from_deg,
            "cloud_base_m": w.cloud_base_m,
            "qnh_hpa": w.qnh_hpa,
            "cloud_density": w.cloud_density,
            "visibility_m": w.visibility_m,
        }));
        let (blue_reg, red_reg, blue_online, red_online) = if let Some((_, rid, _)) = active_round {
            db.pilot_side_counts(*rid).unwrap_or_default()
        } else {
            (0, 0, 0, 0)
        };
        let (cargo_deliveries_blue, cargo_deliveries_red, cargo_kg_blue, cargo_kg_red) =
            if active_round.is_some() {
                db.dynamic_cargo_totals(&inst.id, None).unwrap_or((0, 0, 0, 0))
            } else {
                (0, 0, 0, 0)
            };
        let (deaths_blue, deaths_red) = if active_round.is_some() {
            db.player_death_totals(&inst.id, None).unwrap_or((0, 0))
        } else {
            (0, 0)
        };
        // Discord "Campaign strt" V1: UTC calendar date of the open round (not cross-round
        // Discord campaign_stats.campaign_start_date — that dies with Discord map off).
        let campaign_start = active_round
            .map(|(_, _, r)| r.start.date_naive().format("%Y-%m-%d").to_string());
        Ok(serde_json::json!({
            "total_pilots": pilots.len(),
            "total_rounds": rounds.len(),
            "active_round": active_round.map(|(s, rid, r)| serde_json::json!({
                "id": rid.0,
                "scenario": s.to_string(),
                "start": r.start.to_rfc3339(),
            })),
            "campaign_start": campaign_start,
            "objective_count": obj_count,
            "total_kills": total_kills,
            "restart_at": local_restart_at,
            "weather": weather,
            "blue_registered": blue_reg,
            "red_registered": red_reg,
            "blue_online": blue_online,
            "red_online": red_online,
            "cargo_deliveries_blue": cargo_deliveries_blue,
            "cargo_deliveries_red": cargo_deliveries_red,
            "cargo_tonnage_blue": cargo_kg_blue / 1000,
            "cargo_tonnage_red": cargo_kg_red / 1000,
            "deaths_blue": deaths_blue,
            "deaths_red": deaths_red,
        }))
    })?;

    let bot_info = fetch_bot_server_info(&bot_cfg, inst.cfg.dcs_server_name.as_deref()).await;

    // DCSServerBot's Scheduler plugin is what actually restarts this server
    // (bflib's own stop_time isn't in play here) -- prefer its restart_time
    // when reachable, keep the bflib-derived fallback above otherwise. The
    // bot appears to hold onto the last-computed restart_time rather than
    // always keeping a future one queued (observed: it can sit on an
    // already-elapsed moment for a while after a restart), so only trust
    // it if it's actually still ahead of us -- a countdown to the past
    // just clamps to zero and sits there, which reads as broken rather
    // than "no restart currently scheduled".
    if let Some(bot_restart_at) = bot_info.as_ref().and_then(|s| s.restart_time.as_deref()).and_then(parse_bot_datetime) {
        if bot_restart_at > chrono::Utc::now() {
            value["restart_at"] = serde_json::json!(bot_restart_at.to_rfc3339());
        } else {
            value["restart_at"] = serde_json::Value::Null;
        }
    }

    // Prefer DCSServerBot's live weather reading (same /servers response as
    // restart_time above -- no extra request). bflib's own pipeline
    // (bftools --live-weather -> mission file -> atmosphere.getWind ->
    // Stat::Weather) reports dead calm (0 kt) whenever the live-weather sync
    // isn't running, and the bot has the real METAR-derived values. Fall
    // back to whatever bflib published only when the bot has nothing.
    // See BotWeather for the unit conversions this needs (feet->meters,
    // mmHg->hPa).
    if let Some(w) = bot_info.as_ref().and_then(|s| s.weather.as_ref()) {
        if w.wind_speed.is_some() || w.temperature.is_some() || w.pressure.is_some() {
            value["weather"] = serde_json::json!({
                "temp_c": w.temperature,
                "wind_speed_kts": w.wind_speed,
                "wind_from_deg": w.wind_direction,
                "cloud_base_m": w.clouds_base.map(|ft| ft * 0.3048),
                "qnh_hpa": w.pressure.map(|mmhg| mmhg * 1.33322),
                "cloud_density": w.clouds_density,
                "visibility_m": w.visibility,
            });
        }
    }

    // Live factory counts + hub Production % (same math as Discord HTML map).
    if value["active_round"].is_object() {
        match tokio::time::timeout(
            std::time::Duration::from_secs(8),
            call_engine_rpc_str_for(&db, &inst, "query-campaign-state", vec![]),
        )
        .await
        {
            Ok(Ok(json)) => {
                match serde_json::from_str::<bfprotocols::api::CampaignState>(&json) {
                    Ok(cs) => {
                        value["factories_blue"] = serde_json::json!(cs.factories_blue);
                        value["factories_red"] = serde_json::json!(cs.factories_red);
                        value["production_blue"] = serde_json::json!(cs.production_blue);
                        value["production_red"] = serde_json::json!(cs.production_red);
                        if let (Some(count), Some(index)) =
                            (cs.weather_preset_count, cs.weather_preset_index)
                        {
                            if count > 0 {
                                value["weather_preset"] = serde_json::json!({
                                    "count": count,
                                    "index": index,
                                });
                            }
                        }
                        if let Some(d) = cs.mission_date.as_ref() {
                            value["mission_date"] = serde_json::json!(d);
                        }
                        if let Some(s) = cs.mission_tod_secs {
                            value["mission_tod_secs"] = serde_json::json!(s);
                        }
                        if let Some(d) = cs.mission_elapsed_days {
                            value["mission_elapsed_days"] = serde_json::json!(d);
                        }
                        if let Some(b) = cs.balancing_blue {
                            value["balancing_blue"] = serde_json::json!(b);
                        }
                        if let Some(r) = cs.balancing_red {
                            value["balancing_red"] = serde_json::json!(r);
                        }
                        if let Some(b) = cs.carriers_blue {
                            value["carriers_blue"] = serde_json::json!(b);
                        }
                        if let Some(r) = cs.carriers_red {
                            value["carriers_red"] = serde_json::json!(r);
                        }
                        if let Some(v) = cs.dcs_version.as_ref() {
                            if !v.is_empty() {
                                value["dcs_version"] = serde_json::json!(v);
                            }
                        }
                    }
                    Err(e) => log::warn!(
                        "api_stats: query-campaign-state JSON parse failed: {e}; body_prefix={:?}",
                        json.chars().take(180).collect::<String>()
                    ),
                }
            }
            Ok(Err(e)) => log::warn!("api_stats: query-campaign-state failed: {}", e.0),
            Err(_) => log::warn!("api_stats: query-campaign-state timed out after 8s"),
        }
    }

    Ok(json_response(serde_json::to_string(&value).map_err(anyhow::Error::from)?))
}

async fn api_points(db: StatsDb, inst: Inst) -> std::result::Result<impl warp::Reply, Error> {
    let data = task::block_in_place(|| -> Result<String> {
        let Some(rid) = db.resolve_round_id(&inst.id, None)? else {
            return Ok("[]".to_string());
        };
        let entries = db.pilot_points(rid)?;
        let json: Vec<_> = entries.iter().map(|(name, pts, side)| serde_json::json!({
            "name": name, "points": pts, "side": side,
        })).collect();
        Ok(serde_json::to_string(&json)?)
    })?;
    Ok(json_response(data))
}

/// GET /api/points-economy — Discord Points sidebar breakdown for RANKINGS → Points economy.
/// Independent of `discord_map.campaign_stats`; emitted via `Stat::PointsEconomy`.
async fn api_points_economy(
    db: StatsDb,
    inst: Inst,
    round_id: Option<u64>,
) -> std::result::Result<impl warp::Reply, Error> {
    let data = task::block_in_place(|| -> Result<String> {
        let rows = db.points_economy_totals(&inst.id, round_id)?;
        let entries: Vec<_> = rows
            .into_iter()
            .map(|(kind, blue, red)| {
                serde_json::json!({
                    "id": kind.id(),
                    "blue": blue,
                    "red": red,
                })
            })
            .collect();
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}

async fn api_captures(db: StatsDb, inst: Inst) -> std::result::Result<impl warp::Reply, Error> {
    let data = task::block_in_place(|| -> Result<String> {
        let Some(rid) = db.resolve_round_id(&inst.id, None)? else {
            return Ok("[]".to_string());
        };
        let entries = db.most_captured(rid)?;
        let json: Vec<_> = entries.iter().map(|(name, count)| serde_json::json!({
            "name": name, "count": count,
        })).collect();
        Ok(serde_json::to_string(&json)?)
    })?;
    Ok(json_response(data))
}

/// Recent capture events with pilot attribution -- distinct from
/// /api/captures, which is just a per-objective running count with no
/// timeline or "who did it".
async fn api_capture_events(
    db: StatsDb,
    inst: Inst,
    round_id: Option<u64>,
    limit: Option<usize>,
) -> std::result::Result<impl warp::Reply, Error> {
    let data = task::block_in_place(|| -> Result<String> {
        let Some(rid) = db.resolve_round_id(&inst.id, round_id)? else {
            return Ok("[]".to_string());
        };
        let entries = db.recent_captures(rid, limit.unwrap_or(50))?;
        let mut json = Vec::with_capacity(entries.len());
        for c in &entries {
            let mut by_ids = Vec::with_capacity(c.by.len());
            for u in &c.by {
                by_ids.push(db.public_id_for(u)?);
            }
            json.push(serde_json::json!({
                "time": c.time.to_rfc3339(),
                "objective": c.objective_name,
                "side": format!("{:?}", c.side),
                "by": c.by.iter()
                    .map(|u| db.last_dcs_pilot_name(u).unwrap_or_else(|| "Unknown".into()))
                    .collect::<Vec<_>>(),
                "by_id": by_ids,
            }));
        }
        Ok(serde_json::to_string(&json)?)
    })?;
    Ok(json_response(data))
}

async fn api_aircraft_usage(
    db: StatsDb,
    inst: Inst,
    q: std::collections::HashMap<std::string::String, std::string::String>,
) -> std::result::Result<impl warp::Reply, Error> {
    let data = task::block_in_place(|| -> Result<String> {
        let Some(rid) = db.resolve_round_id(&inst.id, None)? else {
            return Ok("[]".to_string());
        };
        let side_filter = match q.get("side").map(|s| s.as_str()) {
            Some("Blue") | Some("blue") => Some(dcso3::coalition::Side::Blue),
            Some("Red") | Some("red") => Some(dcso3::coalition::Side::Red),
            _ => None,
        };
        let entries = db.aircraft_usage(rid, side_filter)?;
        let json: Vec<_> = entries.iter().map(|(vehicle, count, hours)| serde_json::json!({
            "vehicle": vehicle, "sorties": count, "hours": (hours * 10.0).round() / 10.0,
        })).collect();
        Ok(serde_json::to_string(&json)?)
    })?;
    Ok(json_response(data))
}

async fn api_online(
    session_id: Option<Uuid>,
    db: StatsDb,
    inst: Inst,
) -> std::result::Result<impl warp::Reply, Error> {
    // Connect rows persist after a DCS crash until Disconnect arrives — do not
    // advertise them while the same health probe that drives NO ENGINE failed.
    let engine_up = match &*inst.health_cache.lock().unwrap() {
        Some((_, ok, _)) => *ok,
        None => true,
    };
    if !engine_up {
        return Ok(json_response("[]".to_string()));
    }

    let admin = match session_id {
        Some(id) => task::block_in_place(|| db.get_session(id))?
            .map(|s| s.is_admin)
            .unwrap_or(false),
        None => false,
    };
    let data = task::block_in_place(|| -> Result<String> {
        let Some(rid) = db.resolve_round_id(&inst.id, None)? else {
            return Ok("[]".to_string());
        };
        let pilots = db.connected_pilots(rid)?;
        let mut entries = Vec::with_capacity(pilots.len());
        for (ucid_s, name, side, aircraft) in &pilots {
            let ucid: dcso3::net::Ucid = ucid_s
                .parse()
                .map_err(|e| anyhow::anyhow!("bad connected pilot ucid: {e:?}"))?;
            let mut row = serde_json::json!({
                "id": db.public_id_for(&ucid)?,
                "name": name,
                "side": format!("{:?}", side),
                "aircraft": aircraft,
            });
            // UCID only for dashboard admins (ban / kick / merge tools).
            if admin {
                row["ucid"] = serde_json::Value::String(ucid.to_string());
            }
            entries.push(row);
        }
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}

async fn api_units(db: StatsDb, inst: Inst) -> std::result::Result<impl warp::Reply, Error> {
    let data = task::block_in_place(|| -> Result<String> {
        let Some(rid) = db.resolve_round_id(&inst.id, None)? else {
            return Ok("[]".to_string());
        };
        let units = db.detected_units_for_round(rid)?;
        let entries: Vec<_> = units
            .iter()
            .filter(|(_, unit, _)| !unit.tags.contains(UnitTag::Boat))
            .map(|(eid, unit, flags)| {
                let vel = &unit.pos.velocity;
                // DCS world axes: x=north, z=east. Bearing is atan2(east, north).
                let heading = (vel.z.atan2(vel.x).to_degrees() + 360.0) % 360.0;
                let speed_mps = (vel.x * vel.x + vel.y * vel.y + vel.z * vel.z).sqrt();
                let speed_kts = speed_mps * 1.94384;
                let tags: Vec<String> = unit.tags.iter().map(|t| format!("{:?}", t)).collect();
                let detected_by: Vec<String> = flags.iter().map(|d| format!("{:?}", d)).collect();
                serde_json::json!({
                    "id": format!("{}", eid),
                    "owner": format!("{:?}", unit.owner),
                    "typ": unit.typ.to_string(),
                    "tags": tags,
                    "lat": unit.pos.pos.latitude,
                    "lon": unit.pos.pos.longitude,
                    "alt": unit.pos.pos.altitude,
                    "heading": heading,
                    "speed": speed_kts,
                    "detected_by": detected_by,
                })
            })
            .collect();
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}

// ── Auth handlers ────────────────────────────────────────────────────

#[derive(Deserialize)]
struct LoginQuery {
    /// Where to send the browser after a successful login -- the initiating
    /// frontend's own origin (e.g. "https://dashboard.vectorstrike.org/" or
    /// "https://wiki.vectorstrike.org/"). Only trusted if it exactly matches
    /// one of the configured --cors-origin values; anything else is dropped
    /// silently rather than erroring, since an open redirect here (this
    /// endpoint has no auth gate) would be a phishing vector.
    return_to: Option<std::string::String>,
}

/// GET /api/auth/login  — Discord OAuth disabled (Attrition web accounts)
async fn api_auth_login(
    _q: LoginQuery,
    _cfg: AuthConfig,
    _db: StatsDb,
    _allowed_origins: Arc<Vec<std::string::String>>,
) -> std::result::Result<impl warp::Reply, Error> {
    Ok(warp::http::Response::builder()
        .status(410)
        .header("content-type", "application/json")
        .body(
            r#"{"error":"Discord login is disabled — use Register / Sign in with username and password"}"#
                .to_string(),
        )
        .unwrap())
}

#[derive(Deserialize)]
struct CallbackQuery { code: String, state: String }

/// Session cookie attributes. SameSite=None (needed for cross-origin fetch/XHR
/// with credentials) requires Secure, which requires bfdb to be served over
/// TLS — so we only opt into it when --cors-origin was actually configured.
fn session_cookie_attrs(cross_origin: bool) -> &'static str {
    if cross_origin { "SameSite=None; Secure" } else { "SameSite=Lax" }
}

/// GET /api/auth/callback — Discord OAuth disabled (Attrition web accounts)
async fn api_auth_callback(
    _q: CallbackQuery,
    _cfg: AuthConfig,
    _db: StatsDb,
    _cross_origin: bool,
) -> std::result::Result<impl warp::Reply, Error> {
    Ok(warp::http::Response::builder()
        .status(410)
        .header("content-type", "application/json")
        .body(
            r#"{"error":"Discord login is disabled — use Register / Sign in with username and password"}"#
                .to_string(),
        )
        .unwrap())
}

fn session_ucid(db: &StatsDb, s: &SessionData) -> Option<dcso3::net::Ucid> {
    if let Some(ref u) = s.ucid {
        if let Ok(ucid) = u.parse() {
            return Some(ucid);
        }
    }
    if let Some(ref user) = s.account_username {
        if let Ok(Some(acc)) = db.web_auth().get_account(user) {
            if let Some(ref u) = acc.ucid {
                return u.parse().ok();
            }
        }
    }
    None
}

fn player_session_from_account(account: &crate::web_auth::WebAccount, must_set_password: bool) -> SessionData {
    SessionData {
        discord_id: format!("account:{}", account.username),
        username: account.username.clone(),
        avatar: None,
        is_admin: false,
        expires: chrono::Utc::now() + chrono::Duration::days(7),
        account_username: Some(account.username.clone()),
        ucid: account.ucid.clone(),
        must_set_password,
    }
}

/// GET /api/auth/me  — return current user (reads session cookie)
/// `side` is for the selected `?instance=` / `?server=` (per-server coalition).
async fn api_auth_me(
    session_id: Option<Uuid>,
    db: StatsDb,
    inst: Inst,
    _bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    let Some(id) = session_id else {
        return Ok(json_response(r#"{"user":null}"#.to_string()));
    };
    let session = task::block_in_place(|| db.get_session(id))?;
    let Some(s) = session else {
        return Ok(json_response(r#"{"user":null}"#.to_string()));
    };
    // Drop unlinked accounts whose link codes expired; invalidate orphan sessions.
    let _ = task::block_in_place(|| db.web_auth().purge_stale());
    if let Some(ref user) = s.account_username {
        let still_there = task::block_in_place(|| db.web_auth().get_account(user))?
            .is_some();
        if !still_there {
            let _ = task::block_in_place(|| db.delete_session(id));
            return Ok(json_response(r#"{"user":null}"#.to_string()));
        }
    }
    // Refresh UCID + prefs from web account if present (claim may complete after login).
    let mut ucid = session_ucid(&db, &s);
    let mut preferences = serde_json::json!({ "units": "metric" });
    if s.account_username.is_some() {
        if let Some(ref user) = s.account_username {
            if let Ok(Some(acc)) = task::block_in_place(|| db.web_auth().get_account(user)) {
                ucid = acc.ucid.as_ref().and_then(|u| u.parse().ok());
            }
            if let Ok(prefs) = task::block_in_place(|| db.web_auth().get_preferences(user)) {
                preferences = serde_json::to_value(&prefs).unwrap_or(preferences);
            }
        }
    }
    let (side, sides) = match &ucid {
        Some(u) => {
            let side = task::block_in_place(|| db.pilot_side_for_instance(u, &inst.id))?
                .filter(|s| matches!(s, dcso3::coalition::Side::Blue | dcso3::coalition::Side::Red))
                .map(|s| format!("{s:?}"));
            let map: serde_json::Map<std::string::String, serde_json::Value> =
                task::block_in_place(|| db.pilot_sides_by_instance(u))?
                    .into_iter()
                    .map(|(id, s)| {
                        (
                            id.to_string(),
                            serde_json::Value::String(format!("{s:?}")),
                        )
                    })
                    .collect();
            (side, serde_json::Value::Object(map))
        }
        None => (None, serde_json::json!({})),
    };
    let squadron = match &ucid {
        Some(u) => task::block_in_place(|| db.squadrons().active_for_ucid(&u.to_string()))?
            .map(|(sq, _)| crate::squadrons::SquadronStore::public_summary(&sq)),
        None => None,
    };
    let public_id = match &ucid {
        Some(u) => Some(task::block_in_place(|| db.public_id_for(u))?),
        None => None,
    };
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "user": {
            "discord_id": s.discord_id,
            "username":   s.username,
            "avatar":     s.avatar,
            "is_admin":   s.is_admin,
            // Public dashboard identity (opaque). UCID only for the signed-in user.
            "id":         public_id,
            "ucid":       ucid.as_ref().map(|u| u.to_string()),
            "side":       side,
            "sides":      sides,
            "squadron":   squadron,
            "must_set_password": s.must_set_password,
            "claim_pending": ucid.is_none() && s.account_username.is_some(),
            "instance": inst.id.to_string(),
            "preferences": preferences,
        }
    })).map_err(anyhow::Error::from)?))
}

#[derive(Deserialize)]
struct RegisterBody {
    username: String,
    password: String,
}

/// POST /api/auth/register — create player web account + claim code
async fn api_auth_register(
    body: RegisterBody,
    db: StatsDb,
    cross_origin: bool,
) -> std::result::Result<impl warp::Reply, Error> {
    let (account, code) = task::block_in_place(|| db.web_auth().register(&body.username, &body.password))?;
    let session_id = Uuid::new_v4();
    let session = player_session_from_account(&account, false);
    task::block_in_place(|| db.create_session(session_id, session))?;
    let cookie = format!(
        "session={}; Path=/; HttpOnly; {}; Max-Age=604800",
        session_id,
        session_cookie_attrs(cross_origin)
    );
    Ok(warp::http::Response::builder()
        .status(200)
        .header("set-cookie", cookie)
        .header("content-type", "application/json")
        .body(
            serde_json::to_string(&serde_json::json!({
                "ok": true,
                "username": account.username,
                "claim_code": code,
                "claim_ttl_days": crate::web_auth::CLAIM_TTL_DAYS,
                "ingame": format!("-linkme {code}"),
            }))
            .unwrap(),
        )
        .unwrap())
}

/// POST /api/auth/login — player username/password
async fn api_auth_player_login(
    body: LocalLoginBody,
    db: StatsDb,
    cross_origin: bool,
) -> std::result::Result<impl warp::Reply, Error> {
    let account = task::block_in_place(|| db.web_auth().verify_login(&body.username, &body.password))?;
    let session_id = Uuid::new_v4();
    let session = player_session_from_account(&account, false);
    task::block_in_place(|| db.create_session(session_id, session))?;
    let cookie = format!(
        "session={}; Path=/; HttpOnly; {}; Max-Age=604800",
        session_id,
        session_cookie_attrs(cross_origin)
    );
    Ok(warp::http::Response::builder()
        .status(200)
        .header("set-cookie", cookie)
        .header("content-type", "application/json")
        .body(r#"{"ok":true}"#)
        .unwrap())
}

#[derive(Deserialize)]
struct ForgotBody {
    username: String,
}

/// POST /api/auth/forgot — issue recovery claim code (no email)
async fn api_auth_forgot(
    body: ForgotBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let code = task::block_in_place(|| db.web_auth().forgot(&body.username))?;
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "ok": true,
        "found": code.is_some(),
        "claim_code": code,
        "claim_ttl_days": crate::web_auth::CLAIM_TTL_DAYS,
        "ingame": code.as_ref().map(|c| format!("-linkme {c}")),
        "hint": "Enter the code in DCS chat while flying with your linked UCID, then set a new password.",
    })).map_err(anyhow::Error::from)?))
}

#[derive(Deserialize)]
struct ResetPasswordBody {
    username: String,
    password: String,
}

/// POST /api/auth/reset-password — after recovery `-linkme` unlocked the account
async fn api_auth_reset_password(
    body: ResetPasswordBody,
    db: StatsDb,
    cross_origin: bool,
) -> std::result::Result<impl warp::Reply, Error> {
    let account = task::block_in_place(|| {
        db.web_auth()
            .set_password_after_recovery(&body.username, &body.password)
    })?;
    let session_id = Uuid::new_v4();
    let session = player_session_from_account(&account, false);
    task::block_in_place(|| db.create_session(session_id, session))?;
    let cookie = format!(
        "session={}; Path=/; HttpOnly; {}; Max-Age=604800",
        session_id,
        session_cookie_attrs(cross_origin)
    );
    Ok(warp::http::Response::builder()
        .status(200)
        .header("set-cookie", cookie)
        .header("content-type", "application/json")
        .body(r#"{"ok":true}"#)
        .unwrap())
}

/// POST /api/auth/claim-code — issue a new link code for the logged-in account
async fn api_auth_claim_code(
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let Some(id) = session_id else {
        return Err(anyhow::anyhow!("not logged in").into());
    };
    let session = task::block_in_place(|| db.get_session(id))?
        .ok_or_else(|| anyhow::anyhow!("session expired"))?;
    let user = session
        .account_username
        .ok_or_else(|| anyhow::anyhow!("not a player web account"))?;
    let code = task::block_in_place(|| db.web_auth().issue_link_code(&user))?;
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "ok": true,
        "claim_code": code,
        "claim_ttl_days": crate::web_auth::CLAIM_TTL_DAYS,
        "ingame": format!("-linkme {code}"),
    })).map_err(anyhow::Error::from)?))
}

/// GET /api/auth/logout  — clear session cookie
async fn api_auth_logout(
    session_id: Option<Uuid>,
    db: StatsDb,
    cross_origin: bool,
) -> std::result::Result<impl warp::Reply, Error> {
    if let Some(id) = session_id {
        task::block_in_place(|| db.delete_session(id))?;
    }
    let cookie = format!("session=; Path=/; HttpOnly; {}; Max-Age=0", session_cookie_attrs(cross_origin));
    Ok(warp::http::Response::builder()
        .status(200)
        .header("set-cookie", cookie)
        .body("")
        .unwrap())
}

#[derive(Deserialize)]
struct LocalLoginBody { username: String, password: String }

/// POST /api/auth/local-login  — username/password admin login (no Discord required)
async fn api_auth_local_login(
    body: LocalLoginBody,
    local_cfg: Option<LocalAdminConfig>,
    db: StatsDb,
    cross_origin: bool,
) -> std::result::Result<impl warp::Reply, Error> {
    let cfg = local_cfg
        .ok_or_else(|| anyhow::anyhow!("Local login is not enabled on this server"))?;
    if body.username != cfg.username || body.password != cfg.password {
        return Err(anyhow::anyhow!("Invalid username or password").into());
    }
    let session_id = Uuid::new_v4();
    let session = SessionData {
        discord_id: format!("local:{}", cfg.username),
        username:   cfg.username.clone(),
        avatar:     None,
        is_admin:   true,
        expires:    chrono::Utc::now() + chrono::Duration::days(7),
        account_username: None,
        ucid: None,
        must_set_password: false,
    };
    task::block_in_place(|| db.create_session(session_id, session))?;
    let cookie = format!(
        "session={}; Path=/; HttpOnly; {}; Max-Age=604800",
        session_id, session_cookie_attrs(cross_origin)
    );
    Ok(warp::http::Response::builder()
        .status(200)
        .header("set-cookie", cookie)
        .header("content-type", "application/json")
        .body(r#"{"ok":true}"#)
        .unwrap())
}

// ── Profile / side-switch / squadrons ────────────────────────────────

async fn require_claimed_ucid(
    session_id: Option<Uuid>,
    db: &StatsDb,
) -> std::result::Result<(SessionData, dcso3::net::Ucid), Error> {
    let Some(id) = session_id else {
        return Err(anyhow::anyhow!("not logged in").into());
    };
    let session = task::block_in_place(|| db.get_session(id))?
        .ok_or_else(|| anyhow::anyhow!("session expired"))?;
    let ucid = session_ucid(db, &session).ok_or_else(|| {
        anyhow::anyhow!("account not linked — type -linkme <code> in DCS chat")
    })?;
    Ok((session, ucid))
}

/// GET /api/profile — MY PROFILE payload (claim, sides + side_switches, squadron).
async fn api_profile(
    session_id: Option<Uuid>,
    db: StatsDb,
    inst: Inst,
) -> std::result::Result<impl warp::Reply, Error> {
    let (session, ucid) = require_claimed_ucid(session_id, &db).await?;
    let ucid_s = ucid.to_string();

    let base_rows: Vec<(String, String, Option<String>, Inst)> =
        task::block_in_place(|| -> Result<_, anyhow::Error> {
            let mut rows = Vec::new();
            for cfg in db.instances().all() {
                let id: crate::instance::InstanceId = std::sync::Arc::from(cfg.id.as_str());
                let side = db
                    .pilot_side_for_instance(&ucid, &id)?
                    .filter(|s| matches!(s, dcso3::coalition::Side::Blue | dcso3::coalition::Side::Red))
                    .map(|s| format!("{s:?}"));
                rows.push((cfg.id.clone(), cfg.label().to_string(), side, db.state(&id)));
            }
            Ok(rows)
        })?;

    let live_futs = base_rows.iter().map(|(_, _, _, state)| {
        let db = db.clone();
        let state = state.clone();
        let ucid_s = ucid_s.clone();
        async move {
            match tokio::time::timeout(
                std::time::Duration::from_secs(3),
                call_engine_rpc_str_for(
                    &db,
                    &state,
                    "player-side-info",
                    vec![("ucid", netidx::publisher::Value::from(ucid_s))],
                ),
            )
            .await
            {
                Ok(Ok(json)) => serde_json::from_str::<serde_json::Value>(&json).ok(),
                _ => None,
            }
        }
    });
    let live_infos = futures::future::join_all(live_futs).await;

    let mut sides = Vec::with_capacity(base_rows.len());
    let mut live_selected: Option<serde_json::Value> = None;
    for ((instance_id, label, persisted_side, _), live) in base_rows.into_iter().zip(live_infos) {
        let engine_side = live
            .as_ref()
            .and_then(|v| v.get("side"))
            .and_then(|v| v.as_str())
            .filter(|s| *s == "Blue" || *s == "Red")
            .map(|s| s.to_string());
        let side = engine_side.or(persisted_side);
        // live=false → SPA hides SWITCH; null switches + live = unlimited CFG.
        let side_switches = live.as_ref().map(|v| {
            v.get("side_switches")
                .cloned()
                .unwrap_or(serde_json::Value::Null)
        });
        if instance_id == inst.id.as_ref() {
            live_selected = live.clone();
        }
        sides.push(serde_json::json!({
            "instance": instance_id,
            "label": label,
            "side": side,
            "side_switches": side_switches,
            "live": live.is_some(),
        }));
    }

    let squadron = task::block_in_place(|| {
        let Some((sq, mem)) = db.squadrons().active_for_ucid(&ucid_s)? else {
            return Ok::<_, anyhow::Error>(None);
        };
        // Solo squadrons may not keep an icon (lazy cleanup for older uploads).
        let _ = db.squadrons().clear_icon_if_undersized(&sq.id);
        let sq = db
            .squadrons()
            .get(&sq.id)?
            .unwrap_or(sq);
        let member_count = db.squadrons().members(&sq.id)?.len();
        Ok(Some(serde_json::json!({
            "squadron": crate::squadrons::SquadronStore::public_summary(&sq),
            "joined_at": mem.joined_at.to_rfc3339(),
            "is_commander": sq.commander_ucid == ucid_s,
            "member_count": member_count,
        })))
    })?;
    let pending_join_squadron_ids: Vec<String> = task::block_in_place(|| {
        db.squadrons()
            .pending_join_squadron_ids_for_ucid(&ucid_s)
            .map(|ids| ids.into_iter().map(|id| id.to_string()).collect())
    })?;
    let public_id = task::block_in_place(|| db.public_id_for(&ucid))?;
    let preferences = session
        .account_username
        .as_ref()
        .and_then(|user| {
            task::block_in_place(|| db.web_auth().get_preferences(user))
                .ok()
                .and_then(|p| serde_json::to_value(&p).ok())
        })
        .unwrap_or_else(|| serde_json::json!({ "units": "metric" }));
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "username": session.account_username.clone().unwrap_or(session.username.clone()),
        "id": public_id,
        "ucid": ucid_s,
        "display_name": task::block_in_place(|| db.pilot_name(&ucid)),
        "display_name_editable": db.can_edit_display_name(&ucid),
        "sides": sides,
        "selected_instance": inst.id.to_string(),
        "live": live_selected,
        "squadron": squadron,
        "pending_join_squadron_ids": pending_join_squadron_ids,
        "preferences": preferences,
    })).map_err(anyhow::Error::from)?))
}

#[derive(Deserialize)]
struct SideSwitchBody {
    side: String,
    #[serde(default)]
    instance: Option<String>,
}

#[derive(Deserialize)]
struct PreferencesBody {
    units: String,
}

#[derive(Deserialize)]
struct DisplayNameBody {
    display_name: String,
}

/// POST /api/profile/display-name — pin dashboard name (UCID allowlist only).
async fn api_profile_display_name(
    session_id: Option<Uuid>,
    body: DisplayNameBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let (_session, ucid) = require_claimed_ucid(session_id, &db).await?;
    let display_name = task::block_in_place(|| db.set_display_name_override(&ucid, &body.display_name))?;
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "ok": true,
        "display_name": display_name,
    })).map_err(anyhow::Error::from)?))
}

/// POST /api/profile/preferences — account settings (units, …).
async fn api_profile_preferences(
    session_id: Option<Uuid>,
    body: PreferencesBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let (session, _ucid) = require_claimed_ucid(session_id, &db).await?;
    let username = session
        .account_username
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("web account required"))?;
    let units = match body.units.trim().to_ascii_lowercase().as_str() {
        "metric" => crate::web_auth::UnitSystem::Metric,
        "imperial" => crate::web_auth::UnitSystem::Imperial,
        _ => return Err(anyhow::anyhow!("units must be metric or imperial").into()),
    };
    let prefs = crate::web_auth::WebPreferences { units };
    let preferences = task::block_in_place(|| db.web_auth().set_preferences(username, prefs))?;
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "ok": true,
        "preferences": preferences,
    })).map_err(anyhow::Error::from)?))
}

/// POST /api/profile/side-switch — player self side-switch (engine CFG limits).
async fn api_profile_side_switch(
    session_id: Option<Uuid>,
    body: SideSwitchBody,
    db: StatsDb,
    inst: Inst,
) -> std::result::Result<impl warp::Reply, Error> {
    let (_session, ucid) = require_claimed_ucid(session_id, &db).await?;
    // Engine Side::from_str expects lowercase ("blue"/"red"); dashboard sends "Blue"/"Red".
    let side = body.side.trim().to_ascii_lowercase();
    if !matches!(side.as_str(), "blue" | "red") {
        return Err(anyhow::anyhow!("side must be Blue or Red").into());
    }
    let target = match body.instance.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => db
            .resolve_state(Some(id))
            .map_err(|e| Error(anyhow::anyhow!("unknown instance: {e}")))?,
        None => inst,
    };
    use netidx::publisher::Value;
    let msg = call_engine_rpc_str_for(
        &db,
        &target,
        "player-side-switch",
        vec![
            ("ucid", Value::from(ucid.to_string())),
            ("side", Value::from(side)),
        ],
    )
    .await?;
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "ok": true,
        "message": msg,
    })).map_err(anyhow::Error::from)?))
}

/// GET /api/squadrons?dissolved=0|1
async fn api_squadrons_list(
    query: std::collections::HashMap<std::string::String, std::string::String>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let include = query.get("dissolved").map(|s| s == "1" || s == "true").unwrap_or(false);
    let list = task::block_in_place(|| db.squadrons().list(include))?;
    let json: Vec<_> = list
        .iter()
        .map(crate::squadrons::SquadronStore::public_summary)
        .collect();
    Ok(json_response(serde_json::to_string(&json).map_err(anyhow::Error::from)?))
}

/// Overall SCORE — same weights as bfweb `computeScore` / RANKINGS.
fn overall_score(a: &db::Aggregates) -> f64 {
    (a.air_kills as f64) * 3.0
        + (a.ground_air_kills as f64) * 3.0
        + (a.ground_kills as f64) * 2.0
        + (a.ground_ground_kills as f64) * 2.0
        + (a.ship_kills as f64) * 3.0
        + (a.ground_ship_kills as f64) * 3.0
        + (a.captures as f64) * 5.0
        + (a.repairs as f64)
        + (a.supply_transfers as f64)
        + (a.troops as f64) * 0.5
        + (a.farps as f64) * 4.0
        + (a.deploys as f64) * 2.0
        + (a.actions as f64)
        - (a.deaths as f64) * 2.0
}

/// GET /api/squadrons/:id — members + Overall score for selected `?instance=`.
async fn api_squadron_get(
    id: Uuid,
    db: StatsDb,
    inst: Inst,
) -> std::result::Result<impl warp::Reply, Error> {
    let data = task::block_in_place(|| -> Result<String, anyhow::Error> {
        let sq = db
            .squadrons()
            .get(&id)?
            .ok_or_else(|| anyhow::anyhow!("squadron not found"))?;
        let members = db.squadrons().members(&id)?;
        let board = db.pilot_leaderboard(None, Some(&inst.id))?;
        let mut score_by_ucid = std::collections::HashMap::new();
        for (ucid, _, agg) in &board {
            score_by_ucid.insert(ucid.clone(), overall_score(agg));
        }
        let mut member_rows = Vec::with_capacity(members.len());
        for m in &members {
            let ucid = m
                .ucid
                .parse::<dcso3::net::Ucid>()
                .map_err(|e| anyhow::anyhow!("bad member ucid: {e:?}"))?;
            let name = db
                .pilot_name(&ucid)
                .unwrap_or_else(|| "Unknown".into());
            let last = db.pilot_last_seen_any(&ucid)?;
            member_rows.push(serde_json::json!({
                "id": db.public_id_for(&ucid)?,
                "name": name,
                "joined_at": m.joined_at.to_rfc3339(),
                "is_commander": m.ucid == sq.commander_ucid,
                "score": score_by_ucid.get(&ucid).copied().unwrap_or(0.0),
                "last_connected": last.map(|t| t.to_rfc3339()),
            }));
        }
        Ok(serde_json::to_string(&serde_json::json!({
            "squadron": crate::squadrons::SquadronStore::public_summary(&sq),
            "members": member_rows,
            "member_count": member_rows.len(),
            "instance": inst.id.to_string(),
        }))?)
    })?;
    Ok(json_response(data))
}

/// GET /api/squadrons/:id/icon.png
async fn api_squadron_icon(
    id: Uuid,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let sq = task::block_in_place(|| db.squadrons().get(&id))?
        .ok_or_else(|| anyhow::anyhow!("squadron not found"))?;
    let png = sq.icon_png.ok_or_else(|| anyhow::anyhow!("no icon"))?;
    Ok(warp::http::Response::builder()
        .status(200)
        .header("content-type", "image/png")
        .header("cache-control", "public, max-age=300")
        .body(png)
        .unwrap())
}

#[derive(Deserialize)]
struct SquadronNameBody {
    name: String,
}

/// POST /api/squadrons — create (founder = CO)
async fn api_squadron_create(
    session_id: Option<Uuid>,
    body: SquadronNameBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let (_s, ucid) = require_claimed_ucid(session_id, &db).await?;
    let sq = task::block_in_place(|| db.squadrons().create(&body.name, &ucid.to_string()))?;
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "ok": true,
        "squadron": crate::squadrons::SquadronStore::public_summary(&sq),
    })).map_err(anyhow::Error::from)?))
}

/// POST /api/squadrons/:id/join
async fn api_squadron_join(
    id: Uuid,
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let (_s, ucid) = require_claimed_ucid(session_id, &db).await?;
    let req = task::block_in_place(|| db.squadrons().request_join(&id, &ucid.to_string()))?;
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "ok": true,
        "request_id": req.id.to_string(),
    })).map_err(anyhow::Error::from)?))
}

#[derive(Deserialize)]
struct JoinDecideBody {
    approve: bool,
}

/// POST /api/squadrons/requests/:id/decide
async fn api_squadron_decide(
    request_id: Uuid,
    session_id: Option<Uuid>,
    body: JoinDecideBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let (_s, ucid) = require_claimed_ucid(session_id, &db).await?;
    let req = task::block_in_place(|| {
        db.squadrons()
            .decide_join(&request_id, &ucid.to_string(), body.approve)
    })?;
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "ok": true,
        "status": format!("{:?}", req.status),
    })).map_err(anyhow::Error::from)?))
}

/// POST /api/squadrons/leave
async fn api_squadron_leave(
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let (_s, ucid) = require_claimed_ucid(session_id, &db).await?;
    let result = task::block_in_place(|| db.squadrons().leave(&ucid.to_string()))?;
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "ok": true,
        "result": result,
    })).map_err(anyhow::Error::from)?))
}

/// POST /api/squadrons/:id/rename
async fn api_squadron_rename(
    id: Uuid,
    session_id: Option<Uuid>,
    body: SquadronNameBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let (_s, ucid) = require_claimed_ucid(session_id, &db).await?;
    let sq = task::block_in_place(|| db.squadrons().rename(&id, &body.name, &ucid.to_string()))?;
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "ok": true,
        "squadron": crate::squadrons::SquadronStore::public_summary(&sq),
    })).map_err(anyhow::Error::from)?))
}

#[derive(Deserialize)]
struct TransferBody {
    /// Public pilot id (`p_…`); legacy raw UCID still accepted by resolve.
    id: String,
}

/// POST /api/squadrons/:id/transfer
async fn api_squadron_transfer(
    id: Uuid,
    session_id: Option<Uuid>,
    body: TransferBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let (_s, ucid) = require_claimed_ucid(session_id, &db).await?;
    let new_co = task::block_in_place(|| db.resolve_pilot_key(body.id.trim()))?;
    let sq = task::block_in_place(|| {
        db.squadrons()
            .transfer_command(&id, &ucid.to_string(), &new_co.to_string())
    })?;
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "ok": true,
        "squadron": crate::squadrons::SquadronStore::public_summary(&sq),
    })).map_err(anyhow::Error::from)?))
}

/// POST /api/squadrons/:id/kick — CO removes a member (`id` = public pilot id).
async fn api_squadron_kick(
    id: Uuid,
    session_id: Option<Uuid>,
    body: TransferBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let (_s, actor) = require_claimed_ucid(session_id, &db).await?;
    let target = task::block_in_place(|| db.resolve_pilot_key(body.id.trim()))?;
    task::block_in_place(|| {
        db.squadrons()
            .kick(&id, &actor.to_string(), &target.to_string())
    })?;
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "ok": true,
    })).map_err(anyhow::Error::from)?))
}

/// GET /api/squadrons/:id/requests — pending (CO only)
async fn api_squadron_requests(
    id: Uuid,
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let (_s, ucid) = require_claimed_ucid(session_id, &db).await?;
    let sq = task::block_in_place(|| db.squadrons().get(&id))?
        .ok_or_else(|| anyhow::anyhow!("squadron not found"))?;
    if sq.commander_ucid != ucid.to_string() {
        return Err(anyhow::anyhow!("only the commander can view join requests").into());
    }
    let pending = task::block_in_place(|| db.squadrons().pending_for_squadron(&id))?;
    let mut rows = Vec::with_capacity(pending.len());
    for r in &pending {
        let ucid = r
            .ucid
            .parse::<dcso3::net::Ucid>()
            .map_err(|e| anyhow::anyhow!("bad request ucid: {e:?}"))?;
        let name = db
            .pilot_name(&ucid)
            .unwrap_or_else(|| "Unknown".into());
        rows.push(serde_json::json!({
            "id": r.id.to_string(),
            "pilot_id": db.public_id_for(&ucid)?,
            "name": name,
            "requested_at": r.requested_at.to_rfc3339(),
        }));
    }
    Ok(json_response(serde_json::to_string(&rows).map_err(anyhow::Error::from)?))
}

/// POST /api/squadrons/:id/icon — raw PNG body
async fn api_squadron_set_icon(
    id: Uuid,
    session_id: Option<Uuid>,
    body: bytes::Bytes,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let (_s, ucid) = require_claimed_ucid(session_id, &db).await?;
    let sq = task::block_in_place(|| db.squadrons().set_icon(&id, &body, &ucid.to_string()))?;
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "ok": true,
        "squadron": crate::squadrons::SquadronStore::public_summary(&sq),
    })).map_err(anyhow::Error::from)?))
}

/// DELETE /api/squadrons/:id/icon
async fn api_squadron_clear_icon(
    id: Uuid,
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let (_s, ucid) = require_claimed_ucid(session_id, &db).await?;
    let sq = task::block_in_place(|| db.squadrons().clear_icon(&id, &ucid.to_string()))?;
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "ok": true,
        "squadron": crate::squadrons::SquadronStore::public_summary(&sq),
    })).map_err(anyhow::Error::from)?))
}

/// GET /api/squadron-members — active membership map for pilot list icons (keyed by public pilot id).
/// Only squadrons with at least 2 members are included (solo “squadrons” stay profile-only).
async fn api_squadron_members(db: StatsDb) -> std::result::Result<impl warp::Reply, Error> {
    let list = task::block_in_place(|| db.squadrons().list(false))?;
    let mut map = serde_json::Map::new();
    for sq in list {
        let members = task::block_in_place(|| db.squadrons().members(&sq.id))?;
        if members.len() < 2 {
            continue;
        }
        let summary = crate::squadrons::SquadronStore::public_summary(&sq);
        for m in members {
            if let Ok(ucid) = m.ucid.parse::<dcso3::net::Ucid>() {
                if let Ok(pid) = task::block_in_place(|| db.public_id_for(&ucid)) {
                    map.insert(pid, summary.clone());
                }
            }
        }
    }
    Ok(json_response(
        serde_json::to_string(&serde_json::Value::Object(map)).map_err(anyhow::Error::from)?,
    ))
}

/// GET /api/squadron-stats — aggregates for active (or all) squadrons
async fn api_squadron_stats(
    query: std::collections::HashMap<std::string::String, std::string::String>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let include = query.get("dissolved").map(|s| s == "1" || s == "true").unwrap_or(false);
    let list = task::block_in_place(|| db.squadrons().list(include))?;
    let mut out = Vec::new();
    for sq in list {
        let members = task::block_in_place(|| db.squadrons().members(&sq.id))?;
        let mut air_kills = 0u32;
        let mut ground_kills = 0u32;
        for m in &members {
            if let Ok(ucid) = m.ucid.parse::<dcso3::net::Ucid>() {
                if let Ok((a, g)) = task::block_in_place(|| db.pilot_career_kills(&ucid)) {
                    air_kills = air_kills.saturating_add(a);
                    ground_kills = ground_kills.saturating_add(g);
                }
            }
        }
        out.push(serde_json::json!({
            "id": sq.id.to_string(),
            "name": sq.name,
            "dissolved": sq.dissolved_at.is_some(),
            "has_icon": sq.icon_png.is_some(),
            "member_count": members.len(),
            "air_kills": air_kills,
            "ground_kills": ground_kills,
        }));
    }
    Ok(json_response(serde_json::to_string(&out).map_err(anyhow::Error::from)?))
}

// ── Admin handlers ───────────────────────────────────────────────────

async fn require_admin(session_id: Option<Uuid>, db: StatsDb) -> std::result::Result<SessionData, Error> {
    let Some(id) = session_id else {
        return Err(anyhow::anyhow!("not logged in").into());
    };
    let session = task::block_in_place(|| db.get_session(id))?
        .ok_or_else(|| anyhow::anyhow!("session expired"))?;
    if !session.is_admin {
        return Err(anyhow::anyhow!("forbidden").into());
    }
    Ok(session)
}

// ── Cockpit UI handlers ──────────────────────────────────────────────
// Identifies the calling player and forwards to a player-scoped bflib RPC
// (see bflib/src/bg/rpcs.rs "Cockpit UI API"). Two ways in:
//  - `?playerid=<id>` from bflib/lua/cockpit.lua, the in-DCS Hooks-script
//    overlay -- <id> is net.get_my_player_id(), meaningful only for the
//    current connection, resolved to a ucid via the live connected-player
//    table (bflib's "resolve-player-id" RPC). No manual step: it's only
//    valid while that player is actually connected.
//  - a browser session cookie with a claimed web account (Login + -linkme).

async fn resolve_by_player_id(
    id: i64,
    db: &StatsDb,
    inst: &Inst,
) -> std::result::Result<dcso3::net::Ucid, Error> {
    use netidx::publisher::Value;
    let s = call_engine_rpc_str_for(db, inst, "resolve-player-id", vec![("id", Value::from(id))])
        .await?;
    s.parse::<dcso3::net::Ucid>()
        .map_err(|e| anyhow::anyhow!("bad ucid from engine: {e:?}").into())
}

/// GET /api/cockpit/jtac — friendly JTACs + filter/bomber options for the caller.
async fn api_cockpit_jtac_list(
    session_id: Option<Uuid>,
    query: std::collections::HashMap<std::string::String, std::string::String>,
    inst: Inst,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    let ucid = require_linked_player(&query, session_id, db.clone(), &bot_cfg, &inst).await?;
    use netidx::publisher::Value;
    let json = call_engine_rpc_str_for(
        &db,
        &inst,
        "jtac-list",
        vec![("ucid", Value::from(ucid.to_string()))],
    )
    .await?;
    let data: serde_json::Value = serde_json::from_str(&json)
        .map_err(|e| anyhow::anyhow!("bad jtac list from engine: {e:?}"))?;
    Ok(warp::reply::json(&data))
}

#[derive(serde::Deserialize, serde::Serialize)]
struct JtacActionBody {
    jtac_id: std::string::String,
    action: std::string::String,
    #[serde(default)]
    arty_id: Option<std::string::String>,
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
    filter_tag: Option<std::string::String>,
    #[serde(default)]
    bomber: Option<std::string::String>,
    #[serde(default)]
    calcm_n: Option<u8>,
    #[serde(default)]
    calcm_per: Option<u8>,
    #[serde(default)]
    adjust_dir: Option<std::string::String>,
    #[serde(default)]
    adjust_m: Option<u16>,
}

/// POST /api/cockpit/jtac/action — one F10-parity JTAC command.
async fn api_cockpit_jtac_action(
    session_id: Option<Uuid>,
    query: std::collections::HashMap<std::string::String, std::string::String>,
    body: JtacActionBody,
    inst: Inst,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    let ucid = require_linked_player(&query, session_id, db.clone(), &bot_cfg, &inst).await?;
    let payload = serde_json::to_string(&body)
        .map_err(|e| anyhow::anyhow!("serialize jtac action: {e}"))?;
    use netidx::publisher::Value;
    let message = call_engine_rpc_str_for(
        &db,
        &inst,
        "jtac-action",
        vec![
            ("ucid", Value::from(ucid.to_string())),
            ("body", Value::from(payload)),
        ],
    )
    .await?;
    Ok(warp::reply::json(&serde_json::json!({ "message": message })))
}

/// GET /api/cockpit/cargo — spawnable crates / troops catalogue for the caller.
async fn api_cockpit_cargo_list(
    session_id: Option<Uuid>,
    query: std::collections::HashMap<std::string::String, std::string::String>,
    inst: Inst,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    let ucid = require_linked_player(&query, session_id, db.clone(), &bot_cfg, &inst).await?;
    use netidx::publisher::Value;
    let json = call_engine_rpc_str_for(
        &db,
        &inst,
        "cargo-list",
        vec![("ucid", Value::from(ucid.to_string()))],
    )
    .await?;
    let data: serde_json::Value = serde_json::from_str(&json)
        .map_err(|e| anyhow::anyhow!("bad cargo list from engine: {e:?}"))?;
    Ok(warp::reply::json(&data))
}

#[derive(serde::Deserialize, serde::Serialize)]
struct CargoActionBody {
    action: std::string::String,
    #[serde(default)]
    crate_name: Option<std::string::String>,
    #[serde(default)]
    troop_name: Option<std::string::String>,
    #[serde(default)]
    qty: Option<u32>,
}

/// POST /api/cockpit/cargo/action — one F10-parity cargo/troops command.
async fn api_cockpit_cargo_action(
    session_id: Option<Uuid>,
    query: std::collections::HashMap<std::string::String, std::string::String>,
    body: CargoActionBody,
    inst: Inst,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    let ucid = require_linked_player(&query, session_id, db.clone(), &bot_cfg, &inst).await?;
    let payload = serde_json::to_string(&body)
        .map_err(|e| anyhow::anyhow!("serialize cargo action: {e}"))?;
    use netidx::publisher::Value;
    let message = call_engine_rpc_str_for(
        &db,
        &inst,
        "cargo-action",
        vec![
            ("ucid", Value::from(ucid.to_string())),
            ("body", Value::from(payload)),
        ],
    )
    .await?;
    Ok(warp::reply::json(&serde_json::json!({ "message": message })))
}

/// GET /api/cockpit/info — live CFG campaign rules + DEP/troop tables (player side).
async fn api_cockpit_info(
    session_id: Option<Uuid>,
    query: std::collections::HashMap<std::string::String, std::string::String>,
    inst: Inst,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    let ucid = require_linked_player(&query, session_id, db.clone(), &bot_cfg, &inst).await?;
    use netidx::publisher::Value;
    let json = call_engine_rpc_str_for(
        &db,
        &inst,
        "info-list",
        vec![("ucid", Value::from(ucid.to_string()))],
    )
    .await?;
    let data: serde_json::Value = serde_json::from_str(&json)
        .map_err(|e| anyhow::anyhow!("bad info panel from engine: {e:?}"))?;
    Ok(warp::reply::json(&data))
}

/// GET /api/cockpit/main — identity, lives, balance, time, transfer targets.
async fn api_cockpit_main(
    session_id: Option<Uuid>,
    query: std::collections::HashMap<std::string::String, std::string::String>,
    inst: Inst,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    let ucid = require_linked_player(&query, session_id, db.clone(), &bot_cfg, &inst).await?;
    use netidx::publisher::Value;
    let json = call_engine_rpc_str_for(
        &db,
        &inst,
        "main-list",
        vec![("ucid", Value::from(ucid.to_string()))],
    )
    .await?;
    let mut data: serde_json::Value = serde_json::from_str(&json)
        .map_err(|e| anyhow::anyhow!("bad main panel from engine: {e:?}"))?;

    // Prefer DCSServerBot scheduler restart (same rule as /api/stats).
    let bot_info = fetch_bot_server_info(&bot_cfg, inst.cfg.dcs_server_name.as_deref()).await;
    if let Some(bot_restart_at) = bot_info
        .as_ref()
        .and_then(|s| s.restart_time.as_deref())
        .and_then(parse_bot_datetime)
    {
        if bot_restart_at > chrono::Utc::now() {
            data["restart_at"] = serde_json::json!(bot_restart_at.to_rfc3339());
        } else {
            data["restart_at"] = serde_json::Value::Null;
        }
    }

    Ok(warp::reply::json(&data))
}

#[derive(serde::Deserialize, serde::Serialize)]
struct MainTransferBody {
    kind: std::string::String,
    target: std::string::String,
    amount: u32,
}

/// POST /api/cockpit/transfer — points to same-side player or objective.
async fn api_cockpit_transfer(
    session_id: Option<Uuid>,
    query: std::collections::HashMap<std::string::String, std::string::String>,
    body: MainTransferBody,
    inst: Inst,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    let ucid = require_linked_player(&query, session_id, db.clone(), &bot_cfg, &inst).await?;
    let payload = serde_json::to_string(&body)
        .map_err(|e| anyhow::anyhow!("serialize transfer: {e}"))?;
    use netidx::publisher::Value;
    let message = call_engine_rpc_str_for(
        &db,
        &inst,
        "main-transfer",
        vec![
            ("ucid", Value::from(ucid.to_string())),
            ("body", Value::from(payload)),
        ],
    )
    .await?;
    Ok(warp::reply::json(&serde_json::json!({ "message": message })))
}

const ATTRITION_COCKPIT_SCRIPT: &str =
    include_str!("../../bfcockpit/Scripts/Hooks/attrition_cockpit.lua");

fn attrition_cockpit_plugin_version() -> &'static str {
    ATTRITION_COCKPIT_SCRIPT
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("local ATTRITION_COCKPIT_VERSION = \"")
                .and_then(|rest| rest.strip_suffix('"'))
        })
        .unwrap_or("unknown")
}

/// Oldest in-DCS overlay allowed to call Cockpit RPCs (forces upgrade from 1.0.32).
const MIN_COCKPIT_PLUGIN_VERSION: &str = "1.0.35";

fn parse_semver_triple(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.trim().split('.');
    let a = parts.next()?.parse().ok()?;
    let b = parts.next()?.parse().ok()?;
    let c = parts.next()?.parse().ok()?;
    Some((a, b, c))
}

fn cockpit_plugin_version_ok(plugin: &str) -> bool {
    match (
        parse_semver_triple(plugin),
        parse_semver_triple(MIN_COCKPIT_PLUGIN_VERSION),
    ) {
        (Some(have), Some(need)) => have >= need,
        _ => false,
    }
}

fn require_min_cockpit_plugin(
    query: &std::collections::HashMap<std::string::String, std::string::String>,
) -> std::result::Result<(), Error> {
    let in_dcs = query
        .get("playerid")
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let plugin = query
        .get("plugin")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    // Browser session testing (no playerid, no plugin) skips the overlay version gate.
    if !in_dcs && plugin.is_none() {
        return Ok(());
    }
    let Some(v) = plugin else {
        return Err(anyhow::anyhow!(
            "Attrition Control {MIN_COCKPIT_PLUGIN_VERSION}+ required — download the new plugin from the dashboard"
        )
        .into());
    };
    if !cockpit_plugin_version_ok(v) {
        return Err(anyhow::anyhow!(
            "Attrition Control {v} is obsolete — install {MIN_COCKPIT_PLUGIN_VERSION}+ from the dashboard Download page"
        )
        .into());
    }
    Ok(())
}

fn require_ucid_web_claimed(db: &StatsDb, ucid: &dcso3::net::Ucid) -> std::result::Result<(), Error> {
    let linked = task::block_in_place(|| db.web_auth().account_for_ucid(ucid))?
        .is_some();
    if !linked {
        return Err(anyhow::anyhow!(
            "account not linked — 1) dashboard Login → Register 2) copy claim code 3) DCS chat: -linkme <code> 4) if Control Panel stays locked, fully restart DCS and rejoin"
        )
        .into());
    }
    Ok(())
}

/// GET /api/cockpit/plugin — metadata for the downloadable Hooks overlay.
async fn api_cockpit_plugin_info() -> std::result::Result<impl warp::Reply, Error> {
    Ok(warp::reply::json(&serde_json::json!({
        "version": attrition_cockpit_plugin_version(),
        "min_version": MIN_COCKPIT_PLUGIN_VERSION,
        "filename": "attrition_cockpit.lua",
    })))
}

/// GET /api/cockpit/plugin/download — Attrition Hooks overlay script.
async fn api_cockpit_plugin_download() -> std::result::Result<impl warp::Reply, Error> {
    Ok(warp::reply::with_header(
        ATTRITION_COCKPIT_SCRIPT.to_string(),
        "Content-Disposition",
        "attachment; filename=\"attrition_cockpit.lua\"",
    ))
}

async fn require_linked_player(
    query: &std::collections::HashMap<std::string::String, std::string::String>,
    session_id: Option<Uuid>,
    db: StatsDb,
    bot_cfg: &Arc<Option<BotLinkConfig>>,
    inst: &Inst,
) -> std::result::Result<dcso3::net::Ucid, Error> {
    require_min_cockpit_plugin(query)?;
    let _ = bot_cfg; // bot Discord link is no longer used for Cockpit auth
    let ucid = if let Some(id) = query.get("playerid").and_then(|s| s.parse::<i64>().ok()) {
        resolve_by_player_id(id, &db, inst).await?
    } else {
        let Some(id) = session_id else {
            return Err(anyhow::anyhow!("not logged in").into());
        };
        let session = task::block_in_place(|| db.get_session(id))?
            .ok_or_else(|| anyhow::anyhow!("session expired"))?;
        session_ucid(&db, &session).ok_or_else(|| {
            anyhow::anyhow!(
                "account not linked — 1) dashboard Login → Register 2) copy claim code 3) DCS chat: -linkme <code> 4) if Control Panel stays locked, fully restart DCS and rejoin"
            )
        })?
    };
    require_ucid_web_claimed(&db, &ucid)?;
    if let Some(plugin) = query
        .get("plugin")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        let _ = task::block_in_place(|| {
            db.web_auth()
                .set_last_cockpit_plugin_for_ucid(&ucid, plugin)
        });
    }
    Ok(ucid)
}

/// GET /api/cockpit/whoami — plugin version + claim status for the in-DCS overlay.
async fn api_cockpit_whoami(
    session_id: Option<Uuid>,
    query: std::collections::HashMap<std::string::String, std::string::String>,
    inst: Inst,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    if let Err(e) = require_min_cockpit_plugin(&query) {
        return Ok(json_response(serde_json::to_string(&serde_json::json!({
            "ok": false,
            "plugin_ok": false,
            "claimed": false,
            "error": e.0.to_string(),
            "min_plugin": MIN_COCKPIT_PLUGIN_VERSION,
        })).map_err(anyhow::Error::from)?));
    }
    let ucid = if let Some(id) = query.get("playerid").and_then(|s| s.parse::<i64>().ok()) {
        match resolve_by_player_id(id, &db, &inst).await {
            Ok(u) => Some(u),
            Err(e) => {
                return Ok(json_response(serde_json::to_string(&serde_json::json!({
                    "ok": false,
                    "plugin_ok": true,
                    "claimed": false,
                    "error": e.0.to_string(),
                    "min_plugin": MIN_COCKPIT_PLUGIN_VERSION,
                })).map_err(anyhow::Error::from)?));
            }
        }
    } else if let Some(id) = session_id {
        task::block_in_place(|| db.get_session(id))?
            .and_then(|s| session_ucid(&db, &s))
    } else {
        None
    };
    let claimed = match &ucid {
        Some(u) => task::block_in_place(|| db.web_auth().account_for_ucid(u))?
            .is_some(),
        None => false,
    };
    if claimed {
        if let (Some(u), Some(plugin)) = (
            &ucid,
            query
                .get("plugin")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty()),
        ) {
            let _ = task::block_in_place(|| {
                db.web_auth().set_last_cockpit_plugin_for_ucid(u, plugin)
            });
        }
    }
    Ok(json_response(serde_json::to_string(&serde_json::json!({
        "ok": claimed,
        "plugin_ok": true,
        "claimed": claimed,
        "ucid": ucid.map(|u| u.to_string()),
        "min_plugin": MIN_COCKPIT_PLUGIN_VERSION,
        "error": if claimed {
            serde_json::Value::Null
        } else {
            serde_json::json!(
                "account not linked — 1) dashboard Login → Register 2) copy claim code 3) DCS chat: -linkme <code> 4) if Control Panel stays locked, fully restart DCS and rejoin"
            )
        },
    })).map_err(anyhow::Error::from)?))
}

async fn api_cockpit_ewr_report(
    session_id: Option<Uuid>,
    query: std::collections::HashMap<std::string::String, std::string::String>,
    inst: Inst,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    let ucid = require_linked_player(&query, session_id, db.clone(), &bot_cfg, &inst).await?;
    let friendly = query.get("friendly").map(|s| s == "true").unwrap_or(false);
    use netidx::publisher::Value;
    let report = call_engine_rpc_str_for(&db, &inst, "ewr-report", vec![
        ("ucid", Value::from(ucid.to_string())),
        ("friendly", Value::from(friendly)),
    ]).await?;
    Ok(warp::reply::json(&serde_json::json!({ "report": report })))
}

async fn api_cockpit_ewr_toggle(
    session_id: Option<Uuid>,
    query: std::collections::HashMap<std::string::String, std::string::String>,
    inst: Inst,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    let ucid = require_linked_player(&query, session_id, db.clone(), &bot_cfg, &inst).await?;
    use netidx::publisher::Value;
    let state = call_engine_rpc_str_for(&db, &inst, "ewr-toggle", vec![
        ("ucid", Value::from(ucid.to_string())),
    ]).await?;
    Ok(warp::reply::json(&serde_json::json!({ "state": state })))
}

#[derive(serde::Deserialize)]
struct EwrUnitsBody {
    imperial: bool,
}

async fn api_cockpit_ewr_units(
    session_id: Option<Uuid>,
    query: std::collections::HashMap<std::string::String, std::string::String>,
    body: EwrUnitsBody,
    inst: Inst,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    let ucid = require_linked_player(&query, session_id, db.clone(), &bot_cfg, &inst).await?;
    use netidx::publisher::Value;
    let units = call_engine_rpc_str_for(&db, &inst, "ewr-set-units", vec![
        ("ucid", Value::from(ucid.to_string())),
        ("imperial", Value::from(body.imperial)),
    ]).await?;
    Ok(warp::reply::json(&serde_json::json!({ "units": units })))
}

async fn api_cockpit_ewr_intel(
    session_id: Option<Uuid>,
    query: std::collections::HashMap<std::string::String, std::string::String>,
    inst: Inst,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    let ucid = require_linked_player(&query, session_id, db.clone(), &bot_cfg, &inst).await?;
    use netidx::publisher::Value;
    let report = call_engine_rpc_str_for(&db, &inst, "ewr-ground-intel", vec![
        ("ucid", Value::from(ucid.to_string())),
    ]).await?;
    Ok(warp::reply::json(&serde_json::json!({ "report": report })))
}

/// GET /api/cockpit/carp/solve?key=<mark text>&altft=<drop altitude AGL, ft>
/// Solves CARP INIT 1/5, 3/5 and 4/5 auto-fillable fields for the PI marked
/// on the F10 map with the given text -- see bflib/src/carp.rs.
async fn api_cockpit_carp_solve(
    session_id: Option<Uuid>,
    query: std::collections::HashMap<std::string::String, std::string::String>,
    inst: Inst,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    let ucid = require_linked_player(&query, session_id, db.clone(), &bot_cfg, &inst).await?;
    let key = query.get("key").cloned().ok_or_else(|| anyhow::anyhow!("missing key"))?;
    let alt_ft: f64 = query.get("altft")
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("missing or invalid altft"))?;
    use netidx::publisher::Value;
    let json = call_engine_rpc_str_for(&db, &inst, "carp-solve", vec![
        ("ucid", Value::from(ucid.to_string())),
        ("mark_key", Value::from(key)),
        ("drop_altitude_agl_ft", Value::from(alt_ft)),
    ]).await?;
    let solution: serde_json::Value = serde_json::from_str(&json)
        .map_err(|e| anyhow::anyhow!("bad carp solution from engine: {e:?}"))?;
    Ok(warp::reply::json(&solution))
}

/// GET /api/cockpit/carp/solve-latlon?lat=<>&lon=<>&altft=<drop altitude AGL, ft>
/// Same as api_cockpit_carp_solve, but for a PI given directly as lat/long
/// (e.g. a click on the dashboard's map) instead of an F10 mark's text.
async fn api_cockpit_carp_solve_latlon(
    session_id: Option<Uuid>,
    query: std::collections::HashMap<std::string::String, std::string::String>,
    inst: Inst,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    let ucid = require_linked_player(&query, session_id, db.clone(), &bot_cfg, &inst).await?;
    let lat: f64 = query.get("lat")
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("missing or invalid lat"))?;
    let lon: f64 = query.get("lon")
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("missing or invalid lon"))?;
    let alt_ft: f64 = query.get("altft")
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("missing or invalid altft"))?;
    use netidx::publisher::Value;
    let json = call_engine_rpc_str_for(&db, &inst, "carp-solve-latlon", vec![
        ("ucid", Value::from(ucid.to_string())),
        ("lat", Value::from(lat)),
        ("lon", Value::from(lon)),
        ("drop_altitude_agl_ft", Value::from(alt_ft)),
    ]).await?;
    let solution: serde_json::Value = serde_json::from_str(&json)
        .map_err(|e| anyhow::anyhow!("bad carp solution from engine: {e:?}"))?;
    Ok(warp::reply::json(&solution))
}

#[derive(serde::Deserialize)]
struct CargoSpawnBody {
    crate_name: std::string::String,
    qty: u32,
    c130: bool,
}

/// POST /api/cockpit/cargo/spawn?playerid=<> -- queue qty copies of a named
/// crate for the calling player's current slot. See bflib's
/// AdminCommand::CockpitSpawnCrate / menu/cargo.rs's spawn_crates_for_ucid,
/// the same logic the F10 "Spawn N Crates" items call.
async fn api_cockpit_cargo_spawn(
    session_id: Option<Uuid>,
    query: std::collections::HashMap<std::string::String, std::string::String>,
    body: CargoSpawnBody,
    inst: Inst,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    let ucid = require_linked_player(&query, session_id, db.clone(), &bot_cfg, &inst).await?;
    if body.qty < 1 {
        return Err(anyhow::anyhow!("qty must be at least 1").into());
    }
    use netidx::publisher::Value;
    let msg = call_engine_rpc_str_for(&db, &inst, "cargo-spawn-crate", vec![
        ("ucid", Value::from(ucid.to_string())),
        ("crate_name", Value::from(body.crate_name)),
        ("qty", Value::from(body.qty as i64)),
        ("c130", Value::from(body.c130)),
    ]).await?;
    Ok(warp::reply::json(&serde_json::json!({ "message": msg })))
}

/// GET /api/admin/sessions  — list active sessions
async fn api_admin_sessions(
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let data = task::block_in_place(|| -> Result<String> {
        let sessions = db.list_sessions()?;
        let entries: Vec<_> = sessions.iter().map(|(_, s)| {
            serde_json::json!({
                "discord_id": s.discord_id,
                "username":   s.username,
                "avatar":     s.avatar,
                "is_admin":   s.is_admin,
                "expires":    s.expires.to_rfc3339(),
            })
        }).collect();
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}

/// GET /api/admin/web-accounts — registered dashboard accounts + linkme status
async fn api_admin_web_accounts(
    session_id: Option<Uuid>,
    db: StatsDb,
    inst: Inst,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let data = task::block_in_place(|| -> Result<String> {
        let accounts = db.web_auth().list_for_admin()?;
        let online_ucids: std::collections::HashSet<String> =
            match db.resolve_round_id(&inst.id, None).ok().flatten() {
                Some(rid) => db
                    .connected_pilots(rid)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(ucid, _, _, _)| ucid)
                    .collect(),
                None => std::collections::HashSet::new(),
            };
        let banned_ucids: std::collections::HashSet<String> = db
            .list_admin_bans()
            .unwrap_or_default()
            .into_iter()
            .map(|(u, _)| u.to_string())
            .chain(
                db.session_bans_from_cfg()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(u, _, _)| u.to_string()),
            )
            .collect();

        let mut entries = Vec::with_capacity(accounts.len());
        for a in accounts {
            let control_panel_version = db
                .web_auth()
                .last_cockpit_plugin(&a.username)
                .ok()
                .flatten();
            let (id, display_name, online, banned) = match a.ucid.as_deref() {
                Some(ucid_s) => {
                    let Ok(ucid) = ucid_s.parse::<dcso3::net::Ucid>() else {
                        entries.push(serde_json::json!({
                            "username": a.username,
                            "ucid": a.ucid,
                            "id": null,
                            "display_name": null,
                            "created_at": a.created_at.to_rfc3339(),
                            "linked": a.linked,
                            "link_status": "linked",
                            "recovery_unlocked": a.recovery_unlocked,
                            "pending_claim": a.pending_claim,
                            "pending_claim_kind": a.pending_claim_kind,
                            "pending_claim_expires": a.pending_claim_expires.map(|t| t.to_rfc3339()),
                            "online": false,
                            "banned": false,
                            "control_panel_version": control_panel_version,
                        }));
                        continue;
                    };
                    (
                        db.public_id_for(&ucid).ok(),
                        db.pilot_name(&ucid),
                        online_ucids.contains(ucid_s),
                        banned_ucids.contains(ucid_s),
                    )
                }
                None => (None, None, false, false),
            };
            let link_status = if a.linked {
                if a.recovery_unlocked {
                    "recovery"
                } else {
                    "linked"
                }
            } else if a.pending_claim {
                "pending"
            } else {
                "unlinked"
            };
            entries.push(serde_json::json!({
                "username": a.username,
                "ucid": a.ucid,
                "id": id,
                "display_name": display_name,
                "created_at": a.created_at.to_rfc3339(),
                "linked": a.linked,
                "link_status": link_status,
                "recovery_unlocked": a.recovery_unlocked,
                "pending_claim": a.pending_claim,
                "pending_claim_kind": a.pending_claim_kind,
                "pending_claim_expires": a.pending_claim_expires.map(|t| t.to_rfc3339()),
                "online": online,
                "banned": banned,
                "control_panel_version": control_panel_version,
            }));
        }
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}

/// GET /api/admin/unregistered-pilots — stats pilots with no linked web account
async fn api_admin_unregistered_pilots(
    session_id: Option<Uuid>,
    db: StatsDb,
    inst: Inst,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;

    // Live free-join counters from bflib (fail-open if mission/RPC unavailable).
    let (free_joins_limit, joins_by_ucid) = match tokio::time::timeout(
        std::time::Duration::from_secs(4),
        call_engine_rpc_str_for(&db, &inst, "query-web-link-gates", vec![]),
    )
    .await
    {
        Ok(Ok(json)) => match serde_json::from_str::<serde_json::Value>(&json) {
            Ok(v) => {
                let limit = v
                    .get("free_joins_limit")
                    .and_then(|x| x.as_u64())
                    .map(|n| n as u32);
                let mut map = std::collections::HashMap::<String, u32>::new();
                if let Some(arr) = v.get("gates").and_then(|g| g.as_array()) {
                    for g in arr {
                        let Some(ucid) = g.get("ucid").and_then(|u| u.as_str()) else {
                            continue;
                        };
                        let used = g
                            .get("free_joins_used")
                            .and_then(|u| u.as_u64())
                            .unwrap_or(0) as u32;
                        map.insert(ucid.to_string(), used);
                    }
                }
                (limit, map)
            }
            Err(e) => {
                log::warn!("admin unregistered-pilots: gates JSON parse failed: {e}");
                (None, std::collections::HashMap::new())
            }
        },
        Ok(Err(e)) => {
            log::debug!("admin unregistered-pilots: query-web-link-gates: {}", e.0);
            (None, std::collections::HashMap::new())
        }
        Err(_) => {
            log::warn!("admin unregistered-pilots: query-web-link-gates timed out");
            (None, std::collections::HashMap::new())
        }
    };

    let data = task::block_in_place(|| -> Result<String> {
        let linked = db.web_auth().linked_ucids()?;
        let online_ucids: std::collections::HashSet<String> =
            match db.resolve_round_id(&inst.id, None).ok().flatten() {
                Some(rid) => db
                    .connected_pilots(rid)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(ucid, _, _, _)| ucid)
                    .collect(),
                None => std::collections::HashSet::new(),
            };
        let banned_ucids: std::collections::HashSet<String> = db
            .list_admin_bans()
            .unwrap_or_default()
            .into_iter()
            .map(|(u, _)| u.to_string())
            .chain(
                db.session_bans_from_cfg()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(u, _, _)| u.to_string()),
            )
            .collect();

        let mut entries = Vec::new();
        for (ucid, name) in db.all_pilot_names()? {
            let ucid_s = ucid.to_string();
            if linked.contains(&ucid_s) {
                continue;
            }
            let (air_kills, ground_kills, hours) = db.pilot_career_summary(&ucid)?;
            let free_joins_used = joins_by_ucid.get(&ucid_s).copied();
            let restricted = match (free_joins_used, free_joins_limit) {
                (Some(used), Some(limit)) if limit > 0 => used >= limit,
                _ => false,
            };
            entries.push(serde_json::json!({
                "id": db.public_id_for(&ucid)?,
                "name": name,
                "ucid": ucid_s.clone(),
                "air_kills": air_kills,
                "ground_kills": ground_kills,
                "hours": hours,
                "online": online_ucids.contains(&ucid_s),
                "banned": banned_ucids.contains(&ucid_s),
                "free_joins_used": free_joins_used,
                "free_joins_limit": free_joins_limit,
                "restricted": restricted,
            }));
        }
        entries.sort_by(|a, b| {
            let an = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let bn = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
            an.to_ascii_lowercase().cmp(&bn.to_ascii_lowercase())
        });
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}


/// POST /api/admin/reset  — wipe all campaign data, keep auth & Discord links
async fn api_admin_reset(
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    task::block_in_place(|| db.reset_campaign_data())?;
    log::info!("ADMIN: campaign data reset by admin");
    Ok(warp::reply::json(&serde_json::json!({"ok": true})))
}

/// GET /api/admin/empty-rounds — ended rounds with no sorties/kills/aggregates
async fn api_admin_empty_rounds(
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let data = task::block_in_place(|| -> Result<String> {
        let rounds = db.list_empty_rounds()?;
        let entries: Vec<_> = rounds
            .iter()
            .map(|(scenario, rid, round)| {
                serde_json::json!({
                    "id": rid.0,
                    "scenario": scenario.to_string(),
                    "start": round.start.to_rfc3339(),
                    "end": round.end.map(|d| d.to_rfc3339()),
                })
            })
            .collect();
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}

/// POST /api/admin/purge-empty-rounds — cascade-delete empty ended rounds
async fn api_admin_purge_empty_rounds(
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let deleted = task::block_in_place(|| db.purge_empty_rounds())?;
    log::info!(
        "ADMIN: purged {} empty round(s): {:?}",
        deleted.len(),
        deleted.iter().map(|(_, r)| r.0).collect::<Vec<_>>()
    );
    Ok(warp::reply::json(&serde_json::json!({
        "ok": true,
        "deleted": deleted.iter().map(|(s, r)| serde_json::json!({
            "id": r.0,
            "scenario": s.to_string(),
        })).collect::<Vec<_>>(),
    })))
}

#[derive(serde::Deserialize)]
struct DeleteRoundBody {
    id: u64,
}

/// POST /api/admin/delete-round — cascade-delete one ended round by id
async fn api_admin_delete_round(
    session_id: Option<Uuid>,
    body: DeleteRoundBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let (scenario, rid) =
        task::block_in_place(|| db.delete_round_by_id(db::RoundId(body.id)))?;
    log::info!(
        "ADMIN: deleted round id={} scenario={}",
        rid.0,
        scenario
    );
    Ok(warp::reply::json(&serde_json::json!({
        "ok": true,
        "deleted": { "id": rid.0, "scenario": scenario.to_string() },
    })))
}

/// POST /api/admin/rebuild-stats — wipe derived stats and re-ingest JSONL from 0
async fn api_admin_rebuild_stats(
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    task::block_in_place(|| db.request_jsonl_rebuild())?;
    log::info!("ADMIN: JSONL stats rebuild queued");
    Ok(warp::reply::json(&serde_json::json!({
        "ok": true,
        "message": "rebuild queued — JSONL reader will wipe and re-ingest on its next tick",
    })))
}

/// POST /api/admin/shutdown — flush sled and stop the HTTP server (bfsystem Q / redeploy)
async fn api_admin_shutdown(
    session_id: Option<Uuid>,
    db: StatsDb,
    shutdown: Arc<Notify>,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db).await?;
    log::info!("ADMIN: shutdown requested");
    shutdown.notify_waiters();
    Ok(warp::reply::json(&serde_json::json!({
        "ok": true,
        "message": "shutting down",
    })))
}

/// GET /api/admin/rebuild-status — queued / rebuilding / complete / idle
async fn api_admin_rebuild_status(
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let st = db.rebuild_status_snapshot();
    Ok(warp::reply::json(&serde_json::json!({
        "phase": st.phase,
        "active": st.active,
        "started_at": st.started_at.map(|t| t.to_rfc3339()),
        "finished_at": st.finished_at.map(|t| t.to_rfc3339()),
    })))
}

#[derive(serde::Deserialize)]
struct KickBody {
    player: std::string::String,
}

/// POST /api/admin/kick — live kick via bflib netidx RPC
async fn api_admin_kick(
    session_id: Option<Uuid>,
    body: KickBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let player = body.player.trim();
    if player.is_empty() {
        return Err(Error(anyhow::anyhow!("player name required")));
    }
    use netidx::publisher::Value;
    let msg = call_engine_rpc_str(
        &db,
        "kick",
        vec![("player", Value::from(player.to_string()))],
    )
    .await?;
    log::info!("ADMIN: kicked {player}: {msg}");
    Ok(warp::reply::json(&serde_json::json!({
        "ok": true,
        "message": msg,
    })))
}

#[derive(Deserialize)]
struct WebUnlinkBody {
    username: std::string::String,
}

/// POST /api/admin/web-accounts/unlink — detach UCID from web account + clear bflib gate
async fn api_admin_web_account_unlink(
    session_id: Option<Uuid>,
    body: WebUnlinkBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let username = body.username.trim().to_string();
    if username.is_empty() {
        return Err(Error(anyhow::anyhow!("username required")));
    }
    let prev_ucid = task::block_in_place(|| db.web_auth().unlink_account(&username))
        .map_err(Error)?;
    let sessions_cleared = task::block_in_place(|| {
        db.clear_session_link(&username, prev_ucid.as_deref())
    })
    .map_err(Error)?;

    let mut engine: Vec<std::string::String> = Vec::new();
    if let Some(ref ucid) = prev_ucid {
        use netidx::publisher::Value;
        for cfg in db.instances().all() {
            let id: crate::instance::InstanceId = std::sync::Arc::from(cfg.id.as_str());
            let st = db.state(&id);
            match call_engine_rpc_str_for(
                &db,
                &st,
                "clear-web-linked",
                vec![("ucid", Value::from(ucid.clone()))],
            )
            .await
            {
                Ok(msg) => engine.push(format!("{}: {msg}", cfg.id)),
                Err(e) => engine.push(format!("{}: {}", cfg.id, e.0)),
            }
        }
    }

    log::info!(
        "ADMIN: web-unlink username={username} ucid={prev_ucid:?} sessions={sessions_cleared} engine={engine:?}"
    );
    Ok(warp::reply::json(&serde_json::json!({
        "ok": true,
        "username": username,
        "ucid": prev_ucid,
        "sessions_cleared": sessions_cleared,
        "engine": engine,
    })))
}

/// GET /api/admin/ucid-aliases/download — raw aliases JSONL file
async fn api_admin_ucid_aliases_download(
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let path = db
        .aliases_path_public()
        .ok_or_else(|| Error(anyhow::anyhow!("no stats.jsonl configured")))?;
    let body = if path.exists() {
        std::fs::read_to_string(&path)
            .map_err(|e| Error(anyhow::anyhow!("read aliases: {e}")))?
    } else {
        String::new()
    };
    Ok(warp::reply::with_header(
        body,
        "Content-Disposition",
        "attachment; filename=\"stats_ucid_aliases.jsonl\"",
    ))
}

/// GET /api/admin/ucid-aliases — append-only merge/revoke log
async fn api_admin_ucid_aliases(
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let records = task::block_in_place(|| db.list_ucid_aliases())?;
    let entries: Vec<_> = records
        .iter()
        .map(|r| {
            serde_json::json!({
                "ts": r.ts.to_rfc3339(),
                "op": match r.op {
                    crate::ucid_alias::AliasOp::Merge => "merge",
                    crate::ucid_alias::AliasOp::Revoke => "revoke",
                },
                "from": r.from,
                "to": r.to,
                "note": r.note,
            })
        })
        .collect();
    Ok(json_response(
        serde_json::to_string(&entries).map_err(|e| Error(e.into()))?,
    ))
}

#[derive(serde::Deserialize)]
struct UcidMergeBody {
    from: std::string::String,
    to: std::string::String,
    #[serde(default)]
    note: std::string::String,
}

/// POST /api/admin/ucid-merge — alias from→to, ban from, queue rebuild
async fn api_admin_ucid_merge(
    session_id: Option<Uuid>,
    body: UcidMergeBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    task::block_in_place(|| db.merge_ucid(&body.from, &body.to, &body.note))?;
    log::info!("ADMIN: UCID merge {} -> {}", body.from, body.to);
    Ok(warp::reply::json(&serde_json::json!({
        "ok": true,
        "message": "merge recorded, source banned, rebuild queued",
    })))
}

#[derive(serde::Deserialize)]
struct UcidRevokeBody {
    from: std::string::String,
    #[serde(default)]
    note: std::string::String,
}

/// POST /api/admin/ucid-revoke — cut alias at now, unban from, queue rebuild
async fn api_admin_ucid_revoke(
    session_id: Option<Uuid>,
    body: UcidRevokeBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    task::block_in_place(|| db.revoke_ucid_merge(&body.from, &body.note))?;
    log::info!("ADMIN: UCID merge revoked for {}", body.from);
    Ok(warp::reply::json(&serde_json::json!({
        "ok": true,
        "message": "revoke recorded, source unbanned, rebuild queued",
    })))
}

/// GET /api/health — bfdb liveness + optional engine probe (cached 15s).
async fn api_health(db: StatsDb, inst: Inst) -> std::result::Result<impl warp::Reply, Error> {
    const CACHE_FOR: std::time::Duration = std::time::Duration::from_secs(15);
    const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

    let cached = {
        let cache = inst.health_cache.lock().unwrap();
        match &*cache {
            Some((at, ok, err)) if at.elapsed() < CACHE_FOR => {
                Some((*ok, err.clone(), at.elapsed().as_millis() as u64))
            }
            _ => None,
        }
    };

    let (engine_ok, engine_err, elapsed_ms) = match cached {
        Some((ok, err, _)) => (ok, err, 0u64),
        None => {
            let started = std::time::Instant::now();
            let probe = tokio::time::timeout(
                PROBE_TIMEOUT,
                call_engine_rpc_str_for(&db, &inst, "query-campaign-state", vec![]),
            )
            .await;
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let (ok, err) = match probe {
                Ok(Ok(_)) => (true, None),
                Ok(Err(e)) => (false, Some(e.0.to_string())),
                Err(_) => (
                    false,
                    Some(format!(
                        "engine RPC timed out after {}s",
                        PROBE_TIMEOUT.as_secs()
                    )),
                ),
            };
            if !ok {
                log::warn!(
                    "api_health: [{}] query-campaign-state probe failed after {}ms: {}",
                    inst.id,
                    elapsed_ms,
                    err.as_deref().unwrap_or("unknown")
                );
            }
            *inst.health_cache.lock().unwrap() =
                Some((std::time::Instant::now(), ok, err.clone()));
            (ok, err, elapsed_ms)
        }
    };

    let round = task::block_in_place(|| -> Result<Option<serde_json::Value>> {
        let rounds = db.latest_rounds_for(&inst.id)?;
        Ok(rounds
            .iter()
            .find(|(_, _, r)| r.end.is_none())
            .map(|(_, rid, r)| serde_json::json!({ "id": rid.0, "start": r.start.to_rfc3339() })))
    })?;

    Ok(warp::reply::json(&serde_json::json!({
        "ok": engine_ok,
        "bfdb": "ok",
        "engine": {
            "reachable": engine_ok,
            "latency_ms": if engine_ok && elapsed_ms > 0 { Some(elapsed_ms) } else { None },
            "error": engine_err,
        },
        "active_round": round,
    })))
}

/// GET /api/admin/bot/status  — current DCS server name/status via
/// DCSServerBot, so the admin panel can show state before offering actions
/// (admin only)
async fn api_admin_bot_status(
    session_id: Option<Uuid>,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let info = fetch_bot_server_info(&bot_cfg, None).await;
    Ok(warp::reply::json(&serde_json::json!({
        "configured": bot_cfg.is_some(),
        "name": info.as_ref().map(|s| s.name.clone()),
        "status": info.and_then(|s| s.status),
    })))
}

/// Shared body for the six DCSServerBot instance/mission control endpoints
/// below -- each just supplies its own admin-role check and RestAPI path.
async fn api_admin_bot_action(
    session_id: Option<Uuid>,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
    path: &'static str,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let body = bot_instance_action(&bot_cfg, path).await.map_err(Error)?;
    log::info!("ADMIN: DCSServerBot {path} triggered");
    Ok(warp::reply::json(&body))
}

/// POST /api/admin/bot/start  — DCSServerBot: start the DCS server instance
async fn api_admin_bot_start(
    session_id: Option<Uuid>,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    api_admin_bot_action(session_id, db, bot_cfg, "instance/start").await
}

/// POST /api/admin/bot/stop  — DCSServerBot: stop the DCS server instance
async fn api_admin_bot_stop(
    session_id: Option<Uuid>,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    api_admin_bot_action(session_id, db, bot_cfg, "instance/stop").await
}

/// POST /api/admin/bot/restart  — DCSServerBot: restart the DCS server instance
async fn api_admin_bot_restart(
    session_id: Option<Uuid>,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    api_admin_bot_action(session_id, db, bot_cfg, "instance/restart").await
}

/// POST /api/admin/bot/mission/restart  — DCSServerBot: restart the current mission
async fn api_admin_bot_mission_restart(
    session_id: Option<Uuid>,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    api_admin_bot_action(session_id, db, bot_cfg, "instance/mission/restart").await
}

/// POST /api/admin/bot/mission/pause  — DCSServerBot: pause the current mission
async fn api_admin_bot_mission_pause(
    session_id: Option<Uuid>,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    api_admin_bot_action(session_id, db, bot_cfg, "instance/mission/pause").await
}

/// POST /api/admin/bot/mission/unpause  — DCSServerBot: unpause the current mission
async fn api_admin_bot_mission_unpause(
    session_id: Option<Uuid>,
    db: StatsDb,
    bot_cfg: Arc<Option<BotLinkConfig>>,
) -> std::result::Result<impl warp::Reply, Error> {
    api_admin_bot_action(session_id, db, bot_cfg, "instance/mission/unpause").await
}

/// GET /api/admin/cfg  — read the current campaign engine config JSON (admin only)
async fn api_admin_cfg_get(
    session_id: Option<Uuid>,
    db: StatsDb,
    inst: Inst,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let path = inst
        .cfg
        .engine_config
        .clone()
        .ok_or_else(|| anyhow::anyhow!("engine config not configured (missing --engine-config)"))?;
    let data = task::block_in_place(|| -> Result<String> {
        std::fs::read_to_string(&path)
            .map_err(|e| anyhow::anyhow!("reading {:?}: {e}", path))
    })?;
    Ok(json_response(data))
}

/// GET /api/admin/cfg/schema  — JSON Schema generated from the real Cfg type
/// bflib actually parses, so the editor UI can never drift out of sync with
/// the engine (admin only)
async fn api_admin_cfg_schema(
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    // Fowl Cfg does not derive JsonSchema yet; schema editor is unavailable.
    Ok(warp::reply::json(&serde_json::json!({})))
}

#[derive(Deserialize)]
struct SaveCfgBody {
    cfg: serde_json::Value,
}

/// POST /api/admin/cfg  — validate and save a new campaign engine config
/// (admin only). Validation deserializes the body into the real Cfg type
/// bflib loads, so malformed edits are rejected here instead of silently
/// breaking the server at next restart. The previous file is backed up
/// alongside the new one before being overwritten. Takes effect on the next
/// mission/server restart — bflib only reads Cfg once at startup.
async fn api_admin_cfg_post(
    session_id: Option<Uuid>,
    body: SaveCfgBody,
    db: StatsDb,
    inst: Inst,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let path = inst
        .cfg
        .engine_config
        .clone()
        .ok_or_else(|| anyhow::anyhow!("engine config not configured (missing --engine-config)"))?;
    let mut cfg_json = body.cfg.clone();
    bfprotocols::cfg::migrate_legacy_setmission_cfg_json(&mut cfg_json);
    let _validated: bfprotocols::cfg::Cfg = serde_json::from_value(cfg_json.clone())
        .map_err(|e| anyhow::anyhow!("config is invalid: {e}"))?;
    let pretty = serde_json::to_string_pretty(&cfg_json)
        .map_err(|e| anyhow::anyhow!("serializing config: {e}"))?;
    task::block_in_place(|| -> Result<()> {
        if path.exists() {
            let backup = path.with_file_name(format!(
                "{}.bak.{}",
                path.file_name().and_then(|n| n.to_str()).unwrap_or("cfg"),
                chrono::Utc::now().format("%Y%m%d%H%M%S")
            ));
            std::fs::copy(&path, &backup)
                .map_err(|e| anyhow::anyhow!("backing up {:?} to {:?}: {e}", path, backup))?;
        }
        std::fs::write(&path, pretty)
            .map_err(|e| anyhow::anyhow!("writing {:?}: {e}", path))?;
        Ok(())
    })?;
    log::info!("ADMIN: engine config saved");
    Ok(warp::reply::json(&serde_json::json!({"ok": true})))
}

// ── bfwiki content API ─────────────────────────────────────────────────────

/// GET /api/wiki/pages  — list all pages (slug/title/section/order only, no
/// content) for building the sidebar. Public -- reading the wiki needs no
/// login, only editing does.
async fn api_wiki_list(db: StatsDb) -> std::result::Result<impl warp::Reply, Error> {
    let pages = task::block_in_place(|| db.wiki_list_pages())?;
    let entries: Vec<_> = pages.iter().map(|(slug, p)| {
        serde_json::json!({
            "slug": slug,
            "title": p.title,
            "section": p.section,
            "order": p.order,
        })
    }).collect();
    Ok(warp::reply::json(&entries))
}

/// GET /api/wiki/pages/<slug>  — full content of one page. Public. `<slug>`
/// is itself multi-segment (e.g. "gameplay/objectives"), so this matches on
/// the path tail rather than a single `String` segment.
async fn api_wiki_get(
    slug: warp::path::Tail,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let slug = slug.as_str();
    let page = task::block_in_place(|| db.wiki_get_page(slug))?
        .ok_or_else(|| anyhow::anyhow!("page not found"))?;
    Ok(warp::reply::json(&serde_json::json!({
        "slug": slug,
        "title": page.title,
        "section": page.section,
        "order": page.order,
        "content": page.content,
        "updated_at": page.updated_at,
        "updated_by": page.updated_by,
    })))
}

#[derive(Deserialize)]
struct SaveWikiPageBody {
    title:   std::string::String,
    section: std::string::String,
    order:   i32,
    content: std::string::String,
}

/// POST /api/wiki/pages/<slug>  — create or overwrite a page (admin only).
async fn api_wiki_save(
    slug: warp::path::Tail,
    session_id: Option<Uuid>,
    body: SaveWikiPageBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let session = require_admin(session_id, db.clone()).await?;
    let slug = slug.as_str().to_string();
    let page = WikiPage {
        title:      body.title,
        section:    body.section,
        order:      body.order,
        content:    body.content,
        updated_at: chrono::Utc::now(),
        updated_by: session.discord_id,
    };
    task::block_in_place(|| db.wiki_save_page(&slug, page))?;
    log::info!("ADMIN: wiki page '{}' saved", slug);
    Ok(warp::reply::json(&serde_json::json!({"ok": true})))
}

#[derive(Deserialize)]
struct DeleteWikiPageBody {
    slug: std::string::String,
}

/// POST /api/wiki/delete  — remove a page (admin only). Takes the slug in
/// the body rather than the path so a multi-segment slug can't collide with
/// a literal trailing path segment.
async fn api_wiki_delete(
    session_id: Option<Uuid>,
    body: DeleteWikiPageBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    task::block_in_place(|| db.wiki_delete_page(&body.slug))?;
    log::info!("ADMIN: wiki page '{}' deleted", body.slug);
    Ok(warp::reply::json(&serde_json::json!({"ok": true})))
}

const MAX_WIKI_IMAGE_BYTES: u64 = 8 * 1024 * 1024;

/// POST /api/wiki/images  — upload an image (admin only). Body is the raw
/// image bytes; the `content-type` request header determines how it's
/// served back and is validated to actually be an image type. Capped at
/// `MAX_WIKI_IMAGE_BYTES` via the route's `content_length_limit` filter.
async fn api_wiki_upload_image(
    session_id: Option<Uuid>,
    content_type: std::string::String,
    body: bytes::Bytes,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let session = require_admin(session_id, db.clone()).await?;
    if !content_type.starts_with("image/") {
        return Err(anyhow::anyhow!("only image uploads are allowed (got content-type '{content_type}')").into());
    }
    let id = Uuid::new_v4();
    let image = WikiImage {
        content_type,
        data: body.to_vec(),
        uploaded_at: chrono::Utc::now(),
        uploaded_by: session.discord_id,
    };
    task::block_in_place(|| db.wiki_save_image(id, image))?;
    log::info!("ADMIN: wiki image {id} uploaded");
    Ok(warp::reply::json(&serde_json::json!({
        "id": id.to_string(),
        "url": format!("/api/wiki/images/{id}"),
    })))
}

/// GET /api/wiki/images/<id>  — serve an uploaded image. Public -- images
/// embedded in wiki pages need to load for anonymous readers too. Cached
/// aggressively since an id's content never changes after upload.
async fn api_wiki_get_image(
    id: Uuid,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let image = task::block_in_place(|| db.wiki_get_image(&id))?
        .ok_or_else(|| anyhow::anyhow!("image not found"))?;
    Ok(warp::http::Response::builder()
        .header("content-type", image.content_type)
        .header("cache-control", "public, max-age=31536000, immutable")
        .body(image.data)
        .unwrap())
}

/// GET /api/admin/perf  — last session's DCS engine performance stats (admin only)
/// Snapshot this host's CPU/RAM/disk/GPU usage and available temperature
/// sensors. Two CPU refreshes with a short sleep in between are required
/// because CPU usage in `sysinfo` is a delta measurement -- a single refresh
/// right after process start always reads 0.
fn collect_hardware() -> serde_json::Value {
    use sysinfo::{Components, Disks, System};

    let mut sys = System::new_all();
    sys.refresh_cpu_usage();
    std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
    sys.refresh_cpu_usage();
    sys.refresh_memory();

    let cpus = sys.cpus();
    let cpu_usage: f32 = if cpus.is_empty() {
        0.
    } else {
        cpus.iter().map(|c| c.cpu_usage()).sum::<f32>() / cpus.len() as f32
    };

    let disks = Disks::new_with_refreshed_list();
    let disk_rows: Vec<serde_json::Value> = disks
        .iter()
        .map(|d| {
            let total = d.total_space();
            let avail = d.available_space();
            let used = total.saturating_sub(avail);
            serde_json::json!({
                "mount": d.mount_point().to_string_lossy(),
                "total_bytes": total,
                "used_bytes": used,
            })
        })
        .collect();

    // Best-effort: not every sensor DCS servers expose is visible to Windows,
    // so this can legitimately come back empty depending on drivers/hardware.
    let components = Components::new_with_refreshed_list();
    let temp_rows: Vec<serde_json::Value> = components
        .iter()
        .filter(|c| !c.temperature().is_nan())
        .map(|c| {
            serde_json::json!({
                "label": c.label(),
                "celsius": c.temperature(),
            })
        })
        .collect();

    let gpu = collect_gpu();

    serde_json::json!({
        "cpu_count": cpus.len(),
        "cpu_usage_pct": cpu_usage,
        "mem_total_bytes": sys.total_memory(),
        "mem_used_bytes": sys.used_memory(),
        "disks": disk_rows,
        "temps": temp_rows,
        "gpu": gpu,
    })
}

/// Best-effort NVIDIA GPU stats via NVML. Returns null if NVML isn't
/// available (no NVIDIA driver, or no GPU) rather than failing the whole
/// hardware snapshot -- this endpoint should degrade gracefully.
fn collect_gpu() -> serde_json::Value {
    use nvml_wrapper::{enum_wrappers::device::TemperatureSensor, Nvml};

    let result: anyhow::Result<serde_json::Value> = (|| {
        let nvml = Nvml::init()?;
        let device = nvml.device_by_index(0)?;
        let name = device.name()?;
        let util = device.utilization_rates()?;
        let mem = device.memory_info()?;
        let temp = device.temperature(TemperatureSensor::Gpu).ok();
        Ok(serde_json::json!({
            "available": true,
            "name": name,
            "usage_pct": util.gpu,
            "mem_usage_pct": util.memory,
            "mem_total_bytes": mem.total,
            "mem_used_bytes": mem.used,
            "celsius": temp,
        }))
    })();

    match result {
        Ok(v) => v,
        Err(e) => {
            log::warn!("GPU stats unavailable: {e:?}");
            serde_json::json!({ "available": false })
        }
    }
}

async fn api_admin_perf(
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;

    // Prefer a live snapshot from the running engine (query-perf, added
    // alongside query-objectives) over the last *completed* session's
    // stats, so this has data throughout an active round instead of only
    // after it ends. Falls back to the persisted last-session data when
    // bflib isn't reachable (no active round, mission still loading, etc.)
    // -- same degraded behavior as before this existed.
    let live: Option<SessionEnd> = match tokio::time::timeout(
        std::time::Duration::from_secs(3),
        call_engine_rpc_str(&db, "query-perf", vec![]),
    ).await {
        Ok(Ok(json)) => match serde_json::from_str(&json) {
            Ok(e) => Some(e),
            Err(e) => {
                log::warn!("api_admin_perf: query-perf returned unparseable JSON: {e}");
                None
            }
        },
        Ok(Err(e)) => {
            log::warn!("api_admin_perf: query-perf RPC failed: {}", e.0);
            None
        }
        Err(_) => None, // timed out -- engine unreachable, fall back silently
    };

    let data = task::block_in_place(|| -> Result<String> {
        let hardware = collect_hardware();
        let end = match live {
            Some(e) => Some(e),
            None => db.latest_session_end()?,
        };
        let json = match end {
            None => serde_json::json!({ "available": false, "hardware": hardware }),
            Some(e) => {
                let ps = e.engine.stat(&e.frame);
                fn row(s: &dcso3::perf::HistStat) -> serde_json::Value {
                    serde_json::json!({
                        "name":  s.name,
                        "unit":  s.unit,
                        "n":     s.n,
                        "mean":  s.mean,
                        "p50":   s.fifty,
                        "p90":   s.ninety,
                        "p99":   s.ninety_nine,
                        "p999":  s.ninety_nine_nine,
                    })
                }
                let engine_rows: Vec<serde_json::Value> = vec![
                    row(&ps.frame), row(&ps.timed_events), row(&ps.slow_timed),
                    row(&ps.dcs_events), row(&ps.dcs_hooks),
                    row(&ps.unit_positions), row(&ps.player_positions),
                    row(&ps.ewr_tracks), row(&ps.ewr_reports),
                    row(&ps.unit_culling), row(&ps.remark_objectives),
                    row(&ps.update_jtac_contacts), row(&ps.do_repairs),
                    row(&ps.spawn_queue), row(&ps.spawn), row(&ps.despawn),
                    row(&ps.advise_captured), row(&ps.advise_capturable),
                    row(&ps.jtac_target_positions), row(&ps.process_messages),
                    row(&ps.snapshot), row(&ps.logistics), row(&ps.logistics_distribute),
                    row(&ps.logistics_deliver), row(&ps.logistics_transfer),
                    row(&ps.logistics_sync_from), row(&ps.logistics_sync_to),
                ];
                use dcso3::perf::HistStat as HS;
                let a = &e.api;
                let api_rows: Vec<serde_json::Value> = vec![
                    row(&HS::new(&a.get_position, "Unit.getPosition", false)),
                    row(&HS::new(&a.get_point, "Unit.getPoint", false)),
                    row(&HS::new(&a.get_velocity, "Unit.getVelocity", false)),
                    row(&HS::new(&a.in_air, "Unit.inAir", false)),
                    row(&HS::new(&a.get_ammo, "Unit.getAmmo", false)),
                    row(&HS::new(&a.add_group, "Coalition.addGroup", false)),
                    row(&HS::new(&a.add_static_object, "Coalition.addStaticObject", false)),
                    row(&HS::new(&a.unit_is_exist, "Unit.isExist", false)),
                    row(&HS::new(&a.unit_get_by_name, "Unit.getByName", false)),
                    row(&HS::new(&a.unit_get_desc, "Unit.getDesc", false)),
                    row(&HS::new(&a.land_is_visible, "Land.isVisible", false)),
                    row(&HS::new(&a.land_get_height, "Land.getHeight", false)),
                    row(&HS::new(&a.timer_schedule_function, "Timer.scheduleFunction", false)),
                    row(&HS::new(&a.timer_remove_function, "Timer.removeFunction", false)),
                    row(&HS::new(&a.timer_get_time, "Timer.getTime", false)),
                    row(&HS::new(&a.timer_get_abs_time, "Timer.getAbsTime", false)),
                    row(&HS::new(&a.timer_get_time0, "Timer.getTime0", false)),
                ];
                let logistics_items = ps.logistics_items;
                serde_json::json!({
                    "available": true,
                    "time": e.time.to_rfc3339(),
                    "engine": engine_rows,
                    "api": api_rows,
                    "logistics_items": logistics_items,
                    "hardware": hardware,
                })
            }
        };
        Ok(serde_json::to_string(&json)?)
    })?;
    Ok(json_response(data))
}

/// GET /api/admin/banned  — combined ban list (bfdb + last session cfg)
async fn api_admin_banned(
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let data = task::block_in_place(|| -> Result<String> {
        let web_bans = db.list_admin_bans().unwrap_or_default();
        let cfg_bans = db.session_bans_from_cfg().unwrap_or_default();
        let entries: Vec<_> = web_bans.iter().map(|(ucid, rec)| serde_json::json!({
            "ucid":      ucid.to_string(),
            "name":      rec.name,
            "banned_at": rec.banned_at.to_rfc3339(),
            "until":     rec.until.map(|t| t.to_rfc3339()),
            "reason":    rec.reason,
            "source":    "web",
        })).chain(cfg_bans.iter().filter_map(|(ucid, name, until)| {
            // Don't duplicate entries already in web_bans
            if web_bans.iter().any(|(u, _)| u == ucid) { return None }
            Some(serde_json::json!({
                "ucid":      ucid.to_string(),
                "name":      name,
                "banned_at": serde_json::Value::Null,
                "until":     until.map(|t| t.to_rfc3339()),
                "reason":    "",
                "source":    "engine",
            }))
        })).collect();
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}

/// GET /api/admin/engine-errors  — recent ERROR/WARN lines from the live
/// bflib engine log (admin only). Backs the dashboard's error feed -- the
/// same underlying lines the Discord fowlengine plugin's engine log relay
/// posts as alerts, but visible without Discord and independent of whether
/// the bot is currently connected.
async fn api_admin_engine_errors(
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let lines = db.engine_error_snapshot(&db.default_state());
    Ok(json_response(serde_json::to_string(&lines).map_err(|e| Error(e.into()))?))
}

#[derive(serde::Deserialize)]
struct BanBody {
    ucid:   std::string::String,
    name:   std::string::String,
    #[serde(default)]
    reason: std::string::String,
    until:  Option<std::string::String>,   // ISO-8601 or null
}

/// POST /api/admin/ban  — add or update a ban record
async fn api_admin_ban(
    session_id: Option<Uuid>,
    body: BanBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let ucid = body.ucid.parse::<dcso3::net::Ucid>()
        .map_err(|e| Error(anyhow::anyhow!("invalid ucid: {e}")))?;
    let until = body.until.as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<chrono::DateTime<chrono::Utc>>())
        .transpose()
        .map_err(|e| Error(anyhow::anyhow!("invalid until date: {e}")))?;
    let record = crate::db::BanRecord {
        name: body.name.clone(),
        banned_at: chrono::Utc::now(),
        until,
        reason: body.reason.clone(),
    };
    task::block_in_place(|| db.ban_player(ucid, record))?;
    log::info!("ADMIN: banned {} ({})", body.name, body.ucid);
    Ok(warp::reply::json(&serde_json::json!({"ok": true})))
}

#[derive(serde::Deserialize)]
struct UnbanBody2 {
    ucid: std::string::String,
}

/// POST /api/admin/unban  — remove a ban record
async fn api_admin_unban2(
    session_id: Option<Uuid>,
    body: UnbanBody2,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let ucid = body.ucid.parse::<dcso3::net::Ucid>()
        .map_err(|e| Error(anyhow::anyhow!("invalid ucid: {e}")))?;
    let removed = task::block_in_place(|| db.unban_player(&ucid))?;
    log::info!("ADMIN: unbanned {}", body.ucid);
    Ok(warp::reply::json(&serde_json::json!({"ok": true, "was_banned": removed})))
}

#[derive(serde::Deserialize)]
struct SpawnBody {
    airbase: std::string::String,
    #[serde(rename = "type")]
    item_type: std::string::String,
}

/// POST /api/commander/spawn  — spawn logistics from dashboard.
/// Resolves the airbase name to its live DCS position + owning side via
/// bflib's query-objective RPC, then calls its spawn-deployable RPC.
async fn api_commander_spawn(
    session_id: Option<Uuid>,
    body: SpawnBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    log::info!("COMMANDER: spawning {} at {}", body.item_type, body.airbase);

    use netidx::publisher::Value;

    let details_json = call_engine_rpc_str(
        &db, "query-objective", vec![("name", Value::from(body.airbase.clone()))],
    ).await?;
    let details: bfprotocols::api::ObjectiveDetails = serde_json::from_str(&details_json)
        .map_err(|e| Error(anyhow::anyhow!("bad objective details from engine: {e}")))?;
    let (x, z) = details.info.pos;
    let side = details.info.owner;

    let spawn_json = call_engine_rpc_str(&db, "spawn-deployable", vec![
        ("side", Value::from(side.to_str())),
        ("name", Value::from(body.item_type.clone())),
        ("x", Value::from(x)),
        ("z", Value::from(z)),
        ("heading", Value::from(0.0)),
    ]).await?;
    let result: serde_json::Value = serde_json::from_str(&spawn_json)
        .unwrap_or_else(|_| serde_json::json!({"success": true}));
    Ok(warp::reply::json(&result))
}

#[derive(serde::Deserialize)]
struct PriorityBody {
    objective: std::string::String,
    priority: bool,
}

/// POST /api/admin/priority  — mark/unmark an objective as commander's-intent
/// priority (display/coordination only, see bflib's SetObjectivePriority).
async fn api_admin_priority(
    session_id: Option<Uuid>,
    body: PriorityBody,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    use netidx::publisher::Value;
    call_engine_rpc_str(&db, "set-objective-priority", vec![
        ("objective", Value::from(body.objective.clone())),
        ("priority", Value::from(body.priority)),
    ]).await?;
    log::info!("ADMIN: set priority={} on objective {}", body.priority, body.objective);
    Ok(warp::reply::json(&serde_json::json!({"ok": true, "priority": body.priority})))
}

/// GET /api/admin/perf-history  — per-session perf data for charts (admin only)
async fn api_admin_perf_history(
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    require_admin(session_id, db.clone()).await?;
    let data = task::block_in_place(|| -> Result<String> {
        let history = db.session_perf_history(50)?;
        fn row(s: &dcso3::perf::HistStat) -> serde_json::Value {
            serde_json::json!({ "name": s.name, "mean": s.mean, "p50": s.fifty, "p90": s.ninety, "p99": s.ninety_nine, "p999": s.ninety_nine_nine, "n": s.n, "unit": s.unit })
        }
        let entries: Vec<_> = history.iter().map(|e| {
            let ps = e.engine.stat(&e.frame);
            serde_json::json!({
                "time": e.time.to_rfc3339(),
                "frame":             { "mean": ps.frame.mean,             "p99": ps.frame.ninety_nine },
                "timed_events":      { "mean": ps.timed_events.mean,      "p99": ps.timed_events.ninety_nine },
                "slow_timed":        { "mean": ps.slow_timed.mean,        "p99": ps.slow_timed.ninety_nine },
                "dcs_events":        { "mean": ps.dcs_events.mean,        "p99": ps.dcs_events.ninety_nine },
                "spawn":             { "mean": ps.spawn.mean,             "p99": ps.spawn.ninety_nine },
                "despawn":           { "mean": ps.despawn.mean,           "p99": ps.despawn.ninety_nine },
                "logistics":         { "mean": ps.logistics.mean,         "p99": ps.logistics.ninety_nine },
                "logistics_deliver": { "mean": ps.logistics_deliver.mean, "p99": ps.logistics_deliver.ninety_nine },
                "unit_positions":    { "mean": ps.unit_positions.mean,    "p99": ps.unit_positions.ninety_nine },
                "ewr_tracks":        { "mean": ps.ewr_tracks.mean,        "p99": ps.ewr_tracks.ninety_nine },
                "snapshot":          { "mean": ps.snapshot.mean,          "p99": ps.snapshot.ninety_nine },
            })
        }).collect();
        // Also include per-metric rows for full detail view
        let full: Vec<_> = history.iter().map(|e| {
            let ps = e.engine.stat(&e.frame);
            let engine_rows: Vec<serde_json::Value> = vec![
                row(&ps.frame), row(&ps.timed_events), row(&ps.slow_timed),
                row(&ps.dcs_events), row(&ps.dcs_hooks),
                row(&ps.unit_positions), row(&ps.player_positions),
                row(&ps.spawn_queue), row(&ps.spawn), row(&ps.despawn),
                row(&ps.logistics), row(&ps.logistics_deliver), row(&ps.logistics_distribute),
                row(&ps.snapshot), row(&ps.ewr_tracks), row(&ps.ewr_reports),
                row(&ps.jtac_target_positions), row(&ps.update_jtac_contacts), row(&ps.do_repairs),
            ];
            serde_json::json!({ "time": e.time.to_rfc3339(), "metrics": engine_rows })
        }).collect();
        Ok(serde_json::to_string(&serde_json::json!({ "timeline": entries, "sessions": full }))?)
    })?;
    Ok(json_response(data))
}

/// GET /api/trails  — return recent trail points for the active round
async fn api_trails(db: StatsDb) -> std::result::Result<impl warp::Reply, Error> {
    let data = task::block_in_place(|| -> Result<String> {
        let rounds = db.latest_rounds()?;
        let rid = match rounds.iter().find(|(_, _, r)| r.end.is_none()) {
            Some((_, rid, _)) => *rid,
            None => match rounds.first() {
                Some((_, rid, _)) => *rid,
                None => return Ok("[]".to_string()),
            },
        };
        let points = db.get_trail_points(rid)?;
        let entries: Vec<_> = points.iter().map(|p| serde_json::json!({
            "id":  p.unit_id,
            "lat": p.lat,
            "lon": p.lon,
            "alt": p.alt,
            "hdg": p.hdg,
            "ts":  p.ts,
        })).collect();
        Ok(serde_json::to_string(&entries)?)
    })?;
    Ok(json_response(data))
}

// ── Session cookie extraction helper ────────────────────────────────

fn extract_session_cookie() -> impl Filter<Extract = (Option<Uuid>,), Error = warp::Rejection> + Clone {
    warp::header::optional::<String>("cookie").map(|cookie: Option<String>| {
        cookie.and_then(|c| {
            c.split(';').find_map(|part| {
                let part = part.trim();
                part.strip_prefix("session=").and_then(|v| v.parse::<Uuid>().ok())
            })
        })
    })
}

fn with_auth_cfg(cfg: Option<AuthConfig>) -> impl Filter<Extract = (AuthConfig,), Error = warp::Rejection> + Clone {
    warp::any()
        .map(move || cfg.clone())
        .and_then(|cfg: Option<AuthConfig>| async move {
            cfg.ok_or_else(warp::reject::not_found)
        })
}

fn with_local_admin(cfg: Option<LocalAdminConfig>) -> impl Filter<Extract = (Option<LocalAdminConfig>,), Error = std::convert::Infallible> + Clone {
    warp::any().map(move || cfg.clone())
}

// ── Live unit types (from Export.lua UDP feed) ───────────────────────

/// A single unit record from the DCS Export.lua UDP feed.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LiveUnit {
    id:   String,
    nm:   String,
    typ:  String,
    /// 1=Plane 2=Helo 3=Ground 4=Ship
    cat:  u8,
    /// 1=Red 2=Blue
    coa:  u8,
    lat:  f64,
    lon:  f64,
    alt:  f64,
    hdg:  f64,
    spd:  f64,
    /// Vertical speed m/s (positive = climbing), optional
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vspd: Option<f64>,
    /// Occupying player's name, if this unit is player-flown (absent for AI)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pilot: Option<String>,
}

/// Bullseye reference point for one coalition.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Bullseye {
    /// 1=Red 2=Blue
    side: u8,
    lat:  f64,
    lon:  f64,
}

/// One UDP message from Export.lua.
#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct ExportMsg {
    /// DCS model time
    t:    f64,
    /// Batch sequence index within this tick
    seq:  u32,
    /// True if this is the last batch for this tick
    last: bool,
    /// Total unit count for this tick (across all batches)
    n:    u32,
    /// Units in this batch
    u:    Vec<LiveUnit>,
    /// Bullseye points (only present on the last batch)
    #[serde(default)]
    bull: Vec<Bullseye>,
}

/// Message broadcast to all WebSocket clients.
#[derive(Debug, Clone, Serialize)]
struct WsUnitsMsg<'a> {
    t:     f64,
    units: &'a [LiveUnit],
    bull:  &'a [Bullseye],
}

type LiveState = Arc<tokio::sync::RwLock<(f64, Vec<LiveUnit>, Vec<Bullseye>)>>;

/// WebSocket handler for `/ws/logs` — streams real-time bfdb log lines (admin only).
async fn ws_logs_handler(
    ws: warp::ws::Ws,
    session_id: Option<Uuid>,
    db: StatsDb,
    tx: broadcast::Sender<String>,
    history: LogHistory,
) -> impl Reply {
    let authed = match session_id {
        Some(id) => task::block_in_place(|| db.get_session(id))
            .ok()
            .flatten()
            .map(|s| s.is_admin)
            .unwrap_or(false),
        None => false,
    };
    if !authed {
        return ws
            .on_upgrade(|sock| async move { drop(sock) })
            .into_response();
    }
    ws.on_upgrade(move |socket| ws_logs(socket, tx.subscribe(), history))
        .into_response()
}

async fn ws_logs(
    ws: WebSocket,
    mut rx: broadcast::Receiver<String>,
    history: LogHistory,
) {
    let (mut sink, mut stream) = ws.split();
    // Collect history without holding the lock across await points
    let snapshot: Vec<String> = history.lock().unwrap().iter().cloned().collect();
    for line in snapshot {
        if sink.send(Message::text(line)).await.is_err() {
            return;
        }
    }
    loop {
        tokio::select! {
            msg = stream.next() => {
                match msg {
                    Some(Ok(m)) if m.is_close() => break,
                    None => break,
                    _ => {}
                }
            }
            msg = rx.recv() => {
                match msg {
                    Ok(json) => { if sink.send(Message::text(json)).await.is_err() { break; } }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        }
    }
}

/// WebSocket handler for `/ws/engine-logs` — streams the live bflib engine
/// log (from the running DCS mission, via netidx) rather than bfdb's own
/// process log. No-op stream if bfdb wasn't started with --base (admin only).
async fn ws_engine_logs_handler(
    ws: warp::ws::Ws,
    session_id: Option<Uuid>,
    db: StatsDb,
) -> impl Reply {
    let authed = match session_id {
        Some(id) => task::block_in_place(|| db.get_session(id))
            .ok()
            .flatten()
            .map(|s| s.is_admin)
            .unwrap_or(false),
        None => false,
    };
    if !authed {
        return ws
            .on_upgrade(|sock| async move { drop(sock) })
            .into_response();
    }
    let (rx, history) = db.engine_log_subscribe(&db.default_state());
    ws.on_upgrade(move |socket| ws_engine_logs(socket, rx, history))
        .into_response()
}

async fn ws_engine_logs(
    ws: WebSocket,
    mut rx: broadcast::Receiver<String>,
    history: Vec<String>,
) {
    let (mut sink, mut stream) = ws.split();
    for line in history {
        if sink.send(Message::text(line)).await.is_err() {
            return;
        }
    }
    loop {
        tokio::select! {
            msg = stream.next() => {
                match msg {
                    Some(Ok(m)) if m.is_close() => break,
                    None => break,
                    _ => {}
                }
            }
            msg = rx.recv() => {
                match msg {
                    Ok(line) => { if sink.send(Message::text(line)).await.is_err() { break; } }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        }
    }
}

/// Background task: listens on UDP 42001, accumulates batches, and
/// broadcasts the full unit list to all WebSocket clients each tick.
/// Also samples unit positions every ~10s into the trail_points DB.
async fn udp_export_listener(state: LiveState, tx: broadcast::Sender<String>, db: StatsDb) {
    let sock = match tokio::net::UdpSocket::bind("0.0.0.0:42001").await {
        Ok(s) => s,
        Err(e) => {
            log::error!("Failed to bind UDP 42001 for DCS export: {e}");
            return;
        }
    };
    log::info!("DCS export listener on UDP 0.0.0.0:42001");

    let mut buf = vec![0u8; 65536];
    // Accumulate batches for one tick before broadcasting
    let mut pending:      Vec<LiveUnit> = Vec::new();
    let mut pending_bull: Vec<Bullseye> = Vec::new();
    let mut pending_t:    f64;

    loop {
        let len = match sock.recv(&mut buf).await {
            Ok(n) => n,
            Err(_) => continue,
        };
        // Strip trailing newline/whitespace
        let slice = buf[..len].iter().rposition(|&b| b > b' ')
            .map(|i| &buf[..=i]).unwrap_or(&buf[..len]);
        let msg: ExportMsg = match serde_json::from_slice(slice) {
            Ok(m) => m,
            Err(_) => continue,
        };

        pending_t = msg.t;
        pending.extend(msg.u);
        if !msg.bull.is_empty() {
            pending_bull = msg.bull;
        }

        if msg.last {
            // Full tick received — update state and broadcast
            let json = {
                let mut w = state.write().await;
                *w = (pending_t, std::mem::take(&mut pending), std::mem::take(&mut pending_bull));
                let broadcast_msg = WsUnitsMsg { t: w.0, units: &w.1, bull: &w.2 };
                serde_json::to_string(&broadcast_msg).unwrap_or_default()
            };
            let _ = tx.send(json);

            // Sample trail points every 10 seconds
            let now_secs = chrono::Utc::now().timestamp();
            if now_secs % 10 == 0 {
                let db2 = db.clone();
                let units_snapshot = {
                    let r = state.read().await;
                    r.1.clone()
                };
                task::spawn_blocking(move || {
                    let rounds = db2.latest_rounds().ok();
                    let rid = rounds.as_deref().and_then(|rs| {
                        rs.iter().find(|(_, _, r)| r.end.is_none()).map(|(_, rid, _)| *rid)
                    });
                    if let Some(rid) = rid {
                        for u in &units_snapshot {
                            let _ = db2.append_trail_point(
                                rid, &u.id, now_secs, u.lat, u.lon, u.alt, u.hdg,
                            );
                        }
                    }
                });
            }
        }
    }
}

/// WebSocket handler for `/ws/units` — streams live unit positions.
async fn ws_units_handler(ws: warp::ws::Ws, state: LiveState, tx: broadcast::Sender<String>) -> impl Reply {
    ws.on_upgrade(move |socket| ws_units(socket, state, tx.subscribe()))
}

async fn ws_units(ws: WebSocket, state: LiveState, mut rx: broadcast::Receiver<String>) {
    let (mut sink, mut stream) = ws.split();

    // Send current snapshot immediately on connect
    {
        let r = state.read().await;
        let msg = WsUnitsMsg { t: r.0, units: &r.1, bull: &r.2 };
        if let Ok(json) = serde_json::to_string(&msg) {
            if sink.send(Message::text(json)).await.is_err() {
                return;
            }
        }
    }

    // Stream updates, quit if client disconnects
    loop {
        tokio::select! {
            update = rx.recv() => {
                match update {
                    Ok(json) => {
                        if sink.send(Message::text(json)).await.is_err() { break; }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            msg = stream.next() => {
                match msg {
                    Some(Ok(m)) if m.is_close() => break,
                    None => break,
                    _ => {}
                }
            }
        }
    }
}

// ── SRS proxy ───────────────────────────────────────────────────────
// Ciribob DCS-SRS HttpServer: GET /clients, header X-API-KEY (exact match;
// missing header → 401 even when HTTP_SERVER_API_KEY is blank).

fn srs_clients_url(base: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with("/clients") {
        base.to_string()
    } else {
        format!("{base}/clients")
    }
}

fn normalize_srs_status(v: serde_json::Value) -> serde_json::Value {
    let clients = v
        .get("clients")
        .or_else(|| v.get("Clients"))
        .cloned()
        .unwrap_or_else(|| serde_json::json!([]));
    let version = v
        .get("version")
        .or_else(|| v.get("ServerVersion"))
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    serde_json::json!({ "version": version, "clients": clients })
}

async fn api_srs(inst: Inst, srs_fallback: Arc<(Option<String>, String)>) -> Response {
    let empty = warp::reply::json(&serde_json::json!({"version": null, "clients": []}));
    let url_opt = inst
        .cfg
        .srs_url
        .clone()
        .or_else(|| srs_fallback.0.clone());
    let api_key = srs_fallback.1.as_str();
    let Some(base) = url_opt.as_deref() else {
        return empty.into_response();
    };
    let url = srs_clients_url(base);
    // Bounded timeout: hang must not become a Cloudflare 524.
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build();
    let Ok(client) = client else { return empty.into_response() };
    match client.get(&url).header("X-API-KEY", api_key).send().await {
        Ok(resp) if resp.status().is_success() => match resp.json::<serde_json::Value>().await {
            Ok(json) => warp::reply::json(&normalize_srs_status(json)).into_response(),
            Err(_) => empty.into_response(),
        },
        _ => empty.into_response(),
    }
}

// Public Fowl bfdb is API-only; dashboard/site SPAs stay local (not in git).
fn api_root() -> Response {
    reply::with_status(
        "bfdb API — dashboard UI is served separately",
        warp::http::StatusCode::OK,
    )
    .into_response()
}

// ── Server setup ────────────────────────────────────────────────────

fn with_shutdown(
    shutdown: Arc<Notify>,
) -> impl Filter<Extract = (Arc<Notify>,), Error = std::convert::Infallible> + Clone {
    warp::any().map(move || shutdown.clone())
}

fn with_db(db: StatsDb) -> impl Filter<Extract = (StatsDb,), Error = std::convert::Infallible> + Clone {
    warp::any().map(move || db.clone())
}

fn inst_from_query(
    db: &StatsDb,
    q: &std::collections::HashMap<std::string::String, std::string::String>,
) -> Inst {
    let by_server = q.get("server").and_then(|name| {
        db.instances()
            .by_dcs_server_name(name)
            .map(|cfg| cfg.id.clone())
    });
    let requested = by_server
        .as_deref()
        .or_else(|| q.get("instance").map(|s| s.as_str()));
    db.resolve_state(requested)
        .unwrap_or_else(|_| db.state(db.instances().default_id()))
}

fn with_instance(db: StatsDb) -> impl Filter<Extract = (Inst,), Error = warp::Rejection> + Clone {
    warp::query::<std::collections::HashMap<std::string::String, std::string::String>>()
        .and(warp::any().map(move || db.clone()))
        .map(
            |q: std::collections::HashMap<std::string::String, std::string::String>, db: StatsDb| {
                inst_from_query(&db, &q)
            },
        )
}

fn session_is_admin(db: &StatsDb, session_id: Option<Uuid>) -> bool {
    match session_id {
        Some(id) => task::block_in_place(|| db.get_session(id))
            .ok()
            .flatten()
            .map(|s| s.is_admin)
            .unwrap_or(false),
        None => false,
    }
}

/// Turn an unknown `?instance=` / `?server=` into 400 before the SPA catch-all.
fn bad_instance_guard(
    db: StatsDb,
) -> impl Filter<Extract = (Response,), Error = warp::Rejection> + Clone {
    warp::path::full()
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(extract_session_cookie())
        .and(warp::any().map(move || db.clone()))
        .and_then(
            |full: warp::path::FullPath,
             q: std::collections::HashMap<std::string::String, std::string::String>,
             session_id: Option<Uuid>,
             db: StatsDb| async move {
                let path = full.as_str();
                if !(path.starts_with("/api/") || path.starts_with("/ws/")) {
                    return Err(warp::reject::reject());
                }
                let by_instance = q.get("instance");
                let named = q.get("server").or(by_instance);
                let Some(name) = named.map(|s| s.trim()).filter(|s| !s.is_empty()) else {
                    return Err(warp::reject::reject());
                };
                if name == "all" {
                    return Err(warp::reject::reject());
                }
                let cfg = db
                    .instances()
                    .by_dcs_server_name(name)
                    .or_else(|| db.instances().get(name))
                    .cloned();
                if let Some(cfg) = cfg {
                    let locked = !cfg.public
                        && !path.starts_with("/api/cockpit/")
                        && !session_is_admin(&db, session_id);
                    if !locked {
                        return Err(warp::reject::reject());
                    }
                    return Ok(warp::reply::with_status(
                        warp::reply::json(&serde_json::json!({
                            "error": format!("unknown instance {name:?}"),
                        })),
                        warp::http::StatusCode::NOT_FOUND,
                    )
                    .into_response());
                }
                if by_instance.is_none() && db.instances().is_single() {
                    return Err(warp::reject::reject());
                }
                let ids: Vec<&str> = db.instances().all().iter().map(|i| i.id.as_str()).collect();
                Ok(warp::reply::with_status(
                    warp::reply::json(&serde_json::json!({
                        "error": format!("unknown instance {name:?}"),
                        "instances": ids,
                    })),
                    warp::http::StatusCode::BAD_REQUEST,
                )
                .into_response())
            },
        )
}

async fn api_instances(
    session_id: Option<Uuid>,
    db: StatsDb,
) -> std::result::Result<impl warp::Reply, Error> {
    let is_admin = session_is_admin(&db, session_id);
    let default = db.instances().default_id().to_string();
    let rows: Vec<serde_json::Value> = db
        .instances()
        .all()
        .iter()
        .filter(|cfg| cfg.public || is_admin)
        .map(|cfg| {
            let id: InstanceId = Arc::from(cfg.id.as_str());
            let st = db.state(&id);
            let active = task::block_in_place(|| db.latest_rounds_for(&id))
                .ok()
                .and_then(|rounds| {
                    rounds
                        .into_iter()
                        .find(|(_, _, r)| r.end.is_none())
                        .map(|(scenario, rid, r)| {
                            serde_json::json!({
                                "id": rid.0,
                                "scenario": scenario.to_string(),
                                "start": r.start,
                            })
                        })
                });
            serde_json::json!({
                "id": cfg.id,
                "label": cfg.label(),
                "default": cfg.id == default,
                "live": cfg.base.is_some(),
                "sortie": st.live_sortie_public(),
                "active_round": active,
                "dcs_server_name": cfg.dcs_server_name,
                "server_ip": cfg.server_ip,
                "public": cfg.public,
            })
        })
        .collect();
    Ok(warp::reply::json(&serde_json::json!({
        "default": default,
        "instances": rows,
    })))
}

fn registry_from_args(args: &Args) -> Result<Registry> {
    let legacy_used = args.base.is_some()
        || args.stats_jsonl.is_some()
        || args.stats_dir.is_some()
        || args.engine_config.is_some()
        || args.srs_url.is_some();
    match &args.instances {
        Some(path) => {
            if legacy_used {
                anyhow::bail!(
                    "--instances cannot be combined with the single-server flags \
                     (--base/--stats-jsonl/--stats-dir/--engine-config/--srs-url); \
                     move those settings into the instances file"
                );
            }
            let reg = Registry::load(path)?;
            log::info!(
                "multi-instance mode: {} instance(s) from {}",
                reg.all().len(),
                path.display()
            );
            log::info!(
                "display name override UCIDs: {}",
                reg.display_name_override_ucid_count()
            );
            Ok(reg)
        }
        None => Ok(Registry::single(InstanceCfg {
            id: DEFAULT_INSTANCE.to_string(),
            label: None,
            base: args.base.clone(),
            netidx_config: None,
            sortie: None,
            stats_jsonl: args.stats_jsonl.clone(),
            stats_dir: args.stats_dir.clone(),
            export_port: Some(instance::DEFAULT_EXPORT_PORT),
            engine_config: args.engine_config.clone(),
            srs_url: args.srs_url.clone(),
            dcs_server_name: None,
            server_ip: None,
            public: true,
        })),
    }
}

fn with_bot_link_cfg(
    cfg: Arc<Option<BotLinkConfig>>,
) -> impl Filter<Extract = (Arc<Option<BotLinkConfig>>,), Error = std::convert::Infallible> + Clone {
    warp::any().map(move || cfg.clone())
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();

    if args.clear_sessions {
        let db = StatsDb::new_offline(args.db, None, None)?;
        db.clear_stale_sessions()?;
        println!("cleared the session tree -- perf history and cfg-derived ban entries are gone, round/kill/objective/pilot data is untouched");
        return Ok(());
    }

    if args.rebuild_stats {
        if args.instances.is_none() && args.stats_dir.is_none() && args.stats_jsonl.is_none() {
            eprintln!(
                "--rebuild-stats needs --stats-dir (or --stats-jsonl), or --instances, so the next start can re-ingest"
            );
            std::process::exit(2);
        }
        let reg = registry_from_args(&args)?;
        let db = StatsDb::new(&std::collections::HashMap::new(), &args.db, reg, None, None)?;
        db.rebuild_stats_from_archive()?;
        println!("wiped derived stats trees and rewound JSONL/archive cursors -- restart bfdb normally to re-ingest");
        return Ok(());
    }

    // ── Broadcast logger: forwards to env_logger + WebSocket stream ───────
    let (log_tx, _) = broadcast::channel::<String>(512);
    let log_history: LogHistory = Arc::new(Mutex::new(VecDeque::new()));
    {
        let mut builder = env_logger::Builder::from_default_env();
        // Default to Info when RUST_LOG is not set so the log viewer has useful output
        if std::env::var("RUST_LOG").is_err() {
            builder.filter_level(log::LevelFilter::Info);
        }
        if let Some(path) = &args.log_file {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // Rotate the previous run's log aside on startup (same convention as
            // bflib): foo.log -> foo<timestamp>.log, then start a fresh file, so
            // the active log doesn't grow unbounded across restarts.
            rotate_log(path);
            let file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(path)
                .map_err(|e| anyhow::anyhow!("opening --log-file {path:?}: {e}"))?;
            builder.target(env_logger::Target::Pipe(Box::new(file)));
        }
        let env_log = builder.build();
        let max_level = env_log.filter();
        let logger = BroadcastLogger {
            inner:   env_log,
            tx:      log_tx.clone(),
            history: log_history.clone(),
        };
        log::set_boxed_logger(Box::new(logger)).expect("logger already set");
        log::set_max_level(max_level);
    }
    let registry = registry_from_args(&args)?;
    let mut subscribers: std::collections::HashMap<Option<PathBuf>, _> =
        std::collections::HashMap::new();
    for cfg in registry.all() {
        if cfg.base.is_none() {
            continue;
        }
        let key = cfg.netidx_config.clone();
        if subscribers.contains_key(&key) {
            continue;
        }
        let netidx_cfg = match &key {
            Some(p) => Config::load(p)?,
            None => Config::load_default()?,
        };
        let sub = SubscriberBuilder::new().config(netidx_cfg).build()?;
        subscribers.insert(key, sub);
    }
    if subscribers.is_empty() {
        log::info!("Running in offline mode (no instance has a netidx base)");
    }
    let db = StatsDb::new(
        &subscribers,
        args.db,
        registry,
        args.include,
        args.exclude,
    )?;

    let shutdown = Arc::new(Notify::new());
    {
        let shutdown = shutdown.clone();
        task::spawn(async move {
            #[cfg(windows)]
            {
                let mut ctrl_break = match tokio::signal::windows::ctrl_break() {
                    Ok(s) => s,
                    Err(e) => {
                        log::warn!("ctrl_break unavailable: {e}");
                        let _ = tokio::signal::ctrl_c().await;
                        log::info!("shutdown signal received (ctrl_c)");
                        shutdown.notify_waiters();
                        return;
                    }
                };
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => log::info!("shutdown signal received (ctrl_c)"),
                    _ = ctrl_break.recv() => log::info!("shutdown signal received (ctrl_break)"),
                }
            }
            #[cfg(not(windows))]
            {
                let _ = tokio::signal::ctrl_c().await;
                log::info!("shutdown signal received (ctrl_c)");
            }
            shutdown.notify_waiters();
        });
    }

    let auth_cfg: Option<AuthConfig> = match (
        args.discord_client_id,
        args.discord_client_secret,
        args.discord_redirect_uri,
        args.discord_guild_id,
        args.discord_admin_role_id,
    ) {
        (Some(id), Some(secret), Some(uri), Some(guild), Some(role)) => {
            log::info!("Discord OAuth enabled (guild={guild}, admin_role={role})");
            Some(AuthConfig {
                client_id:     id,
                client_secret: secret,
                redirect_uri:  uri,
                guild_id:      guild,
                admin_role_id: role,
            })
        }
        _ => {
            log::info!("Discord OAuth disabled (pass --discord-* flags to enable)");
            None
        }
    };

    let local_admin_cfg: Option<LocalAdminConfig> = match (args.admin_username, args.admin_password) {
        (Some(u), Some(p)) => {
            log::info!("Local admin login enabled (username={u})");
            Some(LocalAdminConfig { username: u, password: p })
        }
        _ => {
            log::info!("Local admin login disabled (pass --admin-username and --admin-password to enable)");
            None
        }
    };

    let bot_link_cfg: Arc<Option<BotLinkConfig>> = Arc::new(match (args.dcsserverbot_url, args.dcsserverbot_api_key) {
        (Some(base_url), Some(api_key)) => {
            // Tolerate a trailing slash on --dcsserverbot-url -- otherwise
            // e.g. "http://host:9876/stats/" + "/servers" produces a
            // double-slash path that most web frameworks 404 on, silently
            // breaking the integration rather than erroring loudly.
            let base_url = base_url.trim_end_matches('/').to_string();
            log::info!("Discord account linking via DCSServerBot enabled ({base_url})");
            Some(BotLinkConfig { base_url, api_key })
        }
        _ => {
            log::info!("Discord account linking disabled (pass --dcsserverbot-url and --dcsserverbot-api-key to enable)");
            None
        }
    });

    // ── Load campaign config JSON (served at /api/config) ────────────────
    let (campaign_json, srs_url_from_cfg): (Arc<String>, Option<String>) = match &args.config {
        Some(path) => {
            match std::fs::read_to_string(path) {
                Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
                    Ok(v) => {
                        log::info!("Campaign config loaded from {:?}", path);
                        let srs = v.get("srsUrl").and_then(|u| u.as_str()).filter(|s| !s.is_empty()).map(|s| s.to_string());
                        (Arc::new(raw), srs)
                    }
                    Err(_) => {
                        log::warn!("--config file is not valid JSON, using empty config");
                        (Arc::new("{}".to_string()), None)
                    }
                },
                Err(e) => {
                    // Not an error worth failing startup over -- bfsystem.ps1
                    // always passes --config unconditionally, so a missing
                    // campaign.json (never created, or a fresh setup) just
                    // means "use default dashboard branding", same as
                    // --config being omitted entirely below.
                    log::warn!("Could not read --config {path:?}: {e} -- using default campaign branding");
                    (Arc::new("{}".to_string()), None)
                }
            }
        }
        None => {
            log::info!("No --config file specified; /api/config will return {{}}");
            (Arc::new("{}".to_string()), None)
        }
    };
    // CLI / campaign.json SRS fallback when an instance has no srs_url of its own.
    let effective_srs_url = args.srs_url.clone().or(srs_url_from_cfg);
    let srs_api_key = args.srs_api_key.clone().unwrap_or_default();
    if let Some(ref u) = effective_srs_url {
        log::info!("SRS proxy fallback → {u}/clients (X-API-KEY {})",
            if srs_api_key.is_empty() { "empty" } else { "set" });
    }
    for cfg in db.instances().all() {
        match &cfg.srs_url {
            Some(u) => log::info!("[{}] SRS proxy → {u}", cfg.id),
            None if effective_srs_url.is_some() => {}
            None => log::info!("[{}] no srs_url; SRS panel disabled for this instance", cfg.id),
        }
        match &cfg.engine_config {
            Some(p) => log::info!("[{}] engine config editor → {p:?}", cfg.id),
            None => log::info!(
                "[{}] no engine_config; admin CFG editor disabled for this instance",
                cfg.id
            ),
        }
    }

    let cross_origin = !args.cors_origins.is_empty();
    let allowed_login_origins: Arc<Vec<std::string::String>> = Arc::new(args.cors_origins.clone());
    let cors = warp::cors()
        .allow_methods(&[Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers(vec!["content-type"])
        .allow_credentials(true);
    let cors = if cross_origin {
        cors.allow_origins(args.cors_origins.iter().map(|s| s.as_str()))
    } else {
        cors.allow_any_origin()
    };
    if cross_origin {
        log::info!("Cross-origin mode enabled for: {:?} (cookies use SameSite=None; Secure — bfdb must be served over TLS)", args.cors_origins);
    }

    let bad_instance = bad_instance_guard(db.clone());

    let instances_route = warp::path!("api" / "instances")
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_instances);

    let rounds = warp::path!("api" / "rounds")
        .and(with_db(db.clone()))
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(with_instance(db.clone()))
        .then(api_rounds);

    // Single query extract (avoid with_instance + query — round/scope must not be dropped).
    let leaderboard = warp::path!("api" / "leaderboard")
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(warp::query::<std::collections::HashMap<String, String>>())
        .then(|session_id, db, q: std::collections::HashMap<String, String>| {
            let inst = inst_from_query(&db, &q);
            let current_only = q
                .get("scope")
                .is_some_and(|s| s.eq_ignore_ascii_case("current"));
            let round_id = q.get("round").and_then(|s| s.parse().ok());
            api_leaderboard(session_id, db, inst, round_id, current_only)
        });

    let all_pilots = warp::path!("api" / "pilots")
        .and(with_db(db.clone()))
        .and(warp::query::<std::collections::HashMap<String, String>>())
        .then(api_all_pilots);

    let objectives = warp::path!("api" / "objectives")
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .and(warp::query::<std::collections::HashMap<String, String>>())
        .then(|db, inst, q: std::collections::HashMap<String, String>| {
            let round_id = q.get("round").and_then(|s| s.parse().ok());
            api_objectives(db, inst, round_id)
        });

    let frontline = warp::path!("api" / "frontline")
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .and(warp::query::<std::collections::HashMap<String, String>>())
        .then(|db, inst, q: std::collections::HashMap<String, String>| {
            let round_id = q.get("round").and_then(|s| s.parse().ok());
            api_frontline(db, inst, round_id)
        });

    let briefing = warp::path!("api" / "briefing")
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .and(warp::query::<std::collections::HashMap<String, String>>())
        .then(|db, inst, q: std::collections::HashMap<String, String>| {
            api_briefing(db, inst, q)
        });

    let kills = warp::path!("api" / "kills")
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .and(warp::query::<std::collections::HashMap<String, String>>())
        .then(|db, inst, q: std::collections::HashMap<String, String>| {
            let round_id = q.get("round").and_then(|s| s.parse().ok());
            let limit = q.get("limit").and_then(|s| s.parse().ok());
            api_kills(db, inst, round_id, limit)
        });

    let war_losses = warp::path!("api" / "war-losses")
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .and(warp::query::<std::collections::HashMap<String, String>>())
        .then(|db, inst, q: std::collections::HashMap<String, String>| {
            let scope = q.get("scope").cloned();
            let round_id = q.get("round").and_then(|s| s.parse().ok());
            api_war_losses(db, inst, scope, round_id)
        });

    let capture_events = warp::path!("api" / "capture-events")
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .and(warp::query::<std::collections::HashMap<String, String>>())
        .then(|db, inst, q: std::collections::HashMap<String, String>| {
            let round_id = q.get("round").and_then(|s| s.parse().ok());
            let limit = q.get("limit").and_then(|s| s.parse().ok());
            api_capture_events(db, inst, round_id, limit)
        });

    let pilot = warp::path!("api" / "pilot" / String)
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .then(api_pilot);

    let pilot_sorties = warp::path!("api" / "pilot" / String / "sorties")
        .and(with_db(db.clone()))
        .then(api_pilot_sorties);

    let pilot_breakdown = warp::path!("api" / "pilot" / String / "breakdown")
        .and(with_db(db.clone()))
        .then(api_pilot_breakdown);

    let pilot_kills_route = warp::path!("api" / "pilot" / String / "kills")
        .and(with_db(db.clone()))
        .then(api_pilot_kills);

    let pilot_deploys_route = warp::path!("api" / "pilot" / String / "deploys")
        .and(with_db(db.clone()))
        .then(api_pilot_deploys);

    // Cheap liveness probe -- no DB access, no archive-replay contention.
    // Process supervisors should poll this, not /api/stats (which runs
    // several Sled queries and can be slow while the stats archive is
    // still replaying at startup). Engine probe is cached 15s inside api_health.
    let health = warp::path!("api" / "health")
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .then(api_health);

    let stats = warp::path!("api" / "stats")
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_stats);

    let units = warp::path!("api" / "units")
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .then(api_units);

    let online = warp::path!("api" / "online")
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .then(api_online);

    let points = warp::path!("api" / "points")
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .then(api_points);

    let points_economy = warp::path!("api" / "points-economy")
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .then(|db, inst, q: std::collections::HashMap<std::string::String, std::string::String>| {
            let round_id = q.get("round").and_then(|s| s.parse::<u64>().ok());
            api_points_economy(db, inst, round_id)
        });

    let captures = warp::path!("api" / "captures")
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .then(api_captures);

    let aircraft_usage = warp::path!("api" / "aircraft-usage")
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .then(api_aircraft_usage);

    // ── Live unit WebSocket ────────────────────────────────────────────
    let live_state: LiveState = Arc::new(tokio::sync::RwLock::new((0.0, Vec::new(), Vec::new())));
    let (live_tx, _) = broadcast::channel::<String>(64);

    // Spawn UDP listener
    tokio::spawn(udp_export_listener(live_state.clone(), live_tx.clone(), db.clone()));

    let ws_state = live_state.clone();
    let ws_tx    = live_tx.clone();
    let ws_units_route = warp::path!("ws" / "units")
        .and(warp::ws())
        .and(warp::any().map(move || ws_state.clone()))
        .and(warp::any().map(move || ws_tx.clone()))
        .then(ws_units_handler);

    // ── Log WebSocket (/ws/logs) — admin only ────────────────────────
    let log_tx_ws  = log_tx.clone();
    let log_hist_ws = log_history.clone();
    let ws_logs_route = warp::path!("ws" / "logs")
        .and(warp::ws())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(warp::any().map(move || log_tx_ws.clone()))
        .and(warp::any().map(move || log_hist_ws.clone()))
        .then(ws_logs_handler);

    // ── Engine log WebSocket (/ws/engine-logs) — live bflib logs, admin only ──
    let ws_engine_logs_route = warp::path!("ws" / "engine-logs")
        .and(warp::ws())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(ws_engine_logs_handler);

    // ── Auth routes ──────────────────────────────────────────────────
    let auth_login = warp::path!("api" / "auth" / "login")
        .and(warp::query::<LoginQuery>())
        .and(with_auth_cfg(auth_cfg.clone()))
        .and(with_db(db.clone()))
        .and(warp::any().map(move || allowed_login_origins.clone()))
        .then(api_auth_login);

    let auth_callback = warp::path!("api" / "auth" / "callback")
        .and(warp::query::<CallbackQuery>())
        .and(with_auth_cfg(auth_cfg.clone()))
        .and(with_db(db.clone()))
        .and(warp::any().map(move || cross_origin))
        .then(api_auth_callback);

    let auth_me = warp::path!("api" / "auth" / "me")
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_auth_me);

    let auth_logout = warp::path!("api" / "auth" / "logout")
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(warp::any().map(move || cross_origin))
        .then(api_auth_logout);

    let auth_local_login = warp::path!("api" / "auth" / "local-login")
        .and(warp::post())
        .and(warp::body::json::<LocalLoginBody>())
        .and(with_local_admin(local_admin_cfg.clone()))
        .and(with_db(db.clone()))
        .and(warp::any().map(move || cross_origin))
        .then(api_auth_local_login);

    let auth_register = warp::path!("api" / "auth" / "register")
        .and(warp::post())
        .and(warp::body::json::<RegisterBody>())
        .and(with_db(db.clone()))
        .and(warp::any().map(move || cross_origin))
        .then(api_auth_register);

    let auth_player_login = warp::path!("api" / "auth" / "player-login")
        .and(warp::post())
        .and(warp::body::json::<LocalLoginBody>())
        .and(with_db(db.clone()))
        .and(warp::any().map(move || cross_origin))
        .then(api_auth_player_login);

    let auth_forgot = warp::path!("api" / "auth" / "forgot")
        .and(warp::post())
        .and(warp::body::json::<ForgotBody>())
        .and(with_db(db.clone()))
        .then(api_auth_forgot);

    let auth_reset_password = warp::path!("api" / "auth" / "reset-password")
        .and(warp::post())
        .and(warp::body::json::<ResetPasswordBody>())
        .and(with_db(db.clone()))
        .and(warp::any().map(move || cross_origin))
        .then(api_auth_reset_password);

    let auth_claim_code = warp::path!("api" / "auth" / "claim-code")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_auth_claim_code);

    let profile = warp::path!("api" / "profile")
        .and(warp::get())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .then(api_profile);

    let profile_side_switch = warp::path!("api" / "profile" / "side-switch")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<SideSwitchBody>())
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .then(api_profile_side_switch);

    let profile_preferences = warp::path!("api" / "profile" / "preferences")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<PreferencesBody>())
        .and(with_db(db.clone()))
        .then(api_profile_preferences);

    let profile_display_name = warp::path!("api" / "profile" / "display-name")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<DisplayNameBody>())
        .and(with_db(db.clone()))
        .then(api_profile_display_name);

    let squadrons_list = warp::path!("api" / "squadrons")
        .and(warp::get())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(with_db(db.clone()))
        .then(api_squadrons_list);

    let squadron_create = warp::path!("api" / "squadrons")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<SquadronNameBody>())
        .and(with_db(db.clone()))
        .then(api_squadron_create);

    let squadron_leave = warp::path!("api" / "squadrons" / "leave")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_squadron_leave);

    let squadron_decide = warp::path!("api" / "squadrons" / "requests" / Uuid / "decide")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<JoinDecideBody>())
        .and(with_db(db.clone()))
        .then(api_squadron_decide);

    let squadron_get = warp::path!("api" / "squadrons" / Uuid)
        .and(warp::get())
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .then(api_squadron_get);

    let squadron_icon_get = warp::path!("api" / "squadrons" / Uuid / "icon.png")
        .and(warp::get())
        .and(with_db(db.clone()))
        .then(api_squadron_icon);

    let squadron_join = warp::path!("api" / "squadrons" / Uuid / "join")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_squadron_join);

    let squadron_rename = warp::path!("api" / "squadrons" / Uuid / "rename")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<SquadronNameBody>())
        .and(with_db(db.clone()))
        .then(api_squadron_rename);

    let squadron_transfer = warp::path!("api" / "squadrons" / Uuid / "transfer")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<TransferBody>())
        .and(with_db(db.clone()))
        .then(api_squadron_transfer);

    let squadron_kick = warp::path!("api" / "squadrons" / Uuid / "kick")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<TransferBody>())
        .and(with_db(db.clone()))
        .then(api_squadron_kick);

    let squadron_requests = warp::path!("api" / "squadrons" / Uuid / "requests")
        .and(warp::get())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_squadron_requests);

    let squadron_set_icon = warp::path!("api" / "squadrons" / Uuid / "icon")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::content_length_limit(50 * 1024 + 64))
        .and(warp::body::bytes())
        .and(with_db(db.clone()))
        .then(api_squadron_set_icon);

    let squadron_clear_icon = warp::path!("api" / "squadrons" / Uuid / "icon")
        .and(warp::delete())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_squadron_clear_icon);

    let squadron_stats = warp::path!("api" / "squadron-stats")
        .and(warp::get())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(with_db(db.clone()))
        .then(api_squadron_stats);

    let squadron_members = warp::path!("api" / "squadron-members")
        .and(warp::get())
        .and(with_db(db.clone()))
        .then(api_squadron_members);

    // Tells the frontend whether local admin login is available
    let local_admin_enabled = local_admin_cfg.is_some();
    let auth_local_enabled = warp::path!("api" / "auth" / "local-enabled")
        .map(move || json_response(format!(r#"{{"enabled":{}}}"#, local_admin_enabled)))
        .boxed();

    let admin_sessions = warp::path!("api" / "admin" / "sessions")
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_admin_sessions);

    let admin_web_accounts = warp::path!("api" / "admin" / "web-accounts")
        .and(warp::get())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .then(api_admin_web_accounts);

    let admin_web_account_unlink = warp::path!("api" / "admin" / "web-accounts" / "unlink")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<WebUnlinkBody>())
        .and(with_db(db.clone()))
        .then(api_admin_web_account_unlink);

    let admin_unregistered_pilots = warp::path!("api" / "admin" / "unregistered-pilots")
        .and(warp::get())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .then(api_admin_unregistered_pilots);

    let admin_reset = warp::path!("api" / "admin" / "reset")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_admin_reset);

    let admin_empty_rounds = warp::path!("api" / "admin" / "empty-rounds")
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_admin_empty_rounds);

    let admin_purge_empty_rounds = warp::path!("api" / "admin" / "purge-empty-rounds")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_admin_purge_empty_rounds);

    let admin_delete_round = warp::path!("api" / "admin" / "delete-round")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<DeleteRoundBody>())
        .and(with_db(db.clone()))
        .then(api_admin_delete_round);

    let admin_rebuild_stats = warp::path!("api" / "admin" / "rebuild-stats")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_admin_rebuild_stats);

    let admin_rebuild_status = warp::path!("api" / "admin" / "rebuild-status")
        .and(warp::get())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_admin_rebuild_status);

    let admin_shutdown = warp::path!("api" / "admin" / "shutdown")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(with_shutdown(shutdown.clone()))
        .then(api_admin_shutdown);

    let admin_kick = warp::path!("api" / "admin" / "kick")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<KickBody>())
        .and(with_db(db.clone()))
        .then(api_admin_kick);

    let admin_ucid_aliases_download = warp::path!("api" / "admin" / "ucid-aliases" / "download")
        .and(warp::get())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_admin_ucid_aliases_download);

    let admin_bot_status = warp::path!("api" / "admin" / "bot" / "status")
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_admin_bot_status);

    let admin_bot_start = warp::path!("api" / "admin" / "bot" / "start")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_admin_bot_start);

    let admin_bot_stop = warp::path!("api" / "admin" / "bot" / "stop")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_admin_bot_stop);

    let admin_bot_restart = warp::path!("api" / "admin" / "bot" / "restart")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_admin_bot_restart);

    let admin_bot_mission_restart = warp::path!("api" / "admin" / "bot" / "mission" / "restart")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_admin_bot_mission_restart);

    let admin_bot_mission_pause = warp::path!("api" / "admin" / "bot" / "mission" / "pause")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_admin_bot_mission_pause);

    let admin_bot_mission_unpause = warp::path!("api" / "admin" / "bot" / "mission" / "unpause")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_admin_bot_mission_unpause);

    let admin_perf = warp::path!("api" / "admin" / "perf")
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_admin_perf);

    let admin_perf_history = warp::path!("api" / "admin" / "perf-history")
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_admin_perf_history);

    let admin_banned = warp::path!("api" / "admin" / "banned")
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_admin_banned);

    let admin_engine_errors = warp::path!("api" / "admin" / "engine-errors")
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_admin_engine_errors);

    let admin_ban_route = warp::path!("api" / "admin" / "ban")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<BanBody>())
        .and(with_db(db.clone()))
        .then(api_admin_ban);

    let admin_unban_route = warp::path!("api" / "admin" / "unban")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<UnbanBody2>())
        .and(with_db(db.clone()))
        .then(api_admin_unban2);

    let admin_ucid_aliases = warp::path!("api" / "admin" / "ucid-aliases")
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_admin_ucid_aliases);

    let admin_ucid_merge_route = warp::path!("api" / "admin" / "ucid-merge")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<UcidMergeBody>())
        .and(with_db(db.clone()))
        .then(api_admin_ucid_merge);

    let admin_ucid_revoke_route = warp::path!("api" / "admin" / "ucid-revoke")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<UcidRevokeBody>())
        .and(with_db(db.clone()))
        .then(api_admin_ucid_revoke);

    let commander_spawn_route = warp::path!("api" / "commander" / "spawn")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<SpawnBody>())
        .and(with_db(db.clone()))
        .then(api_commander_spawn);

    let admin_priority_route = warp::path!("api" / "admin" / "priority")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<PriorityBody>())
        .and(with_db(db.clone()))
        .then(api_admin_priority);

    let cockpit_ewr_report_route = warp::path!("api" / "cockpit" / "ewr" / "report")
        .and(extract_session_cookie())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(with_instance(db.clone()))
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_cockpit_ewr_report);

    let cockpit_ewr_intel_route = warp::path!("api" / "cockpit" / "ewr" / "intel")
        .and(extract_session_cookie())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(with_instance(db.clone()))
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_cockpit_ewr_intel);

    let cockpit_ewr_toggle_route = warp::path!("api" / "cockpit" / "ewr" / "toggle")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(with_instance(db.clone()))
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_cockpit_ewr_toggle);

    let cockpit_ewr_units_route = warp::path!("api" / "cockpit" / "ewr" / "units")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(warp::body::json::<EwrUnitsBody>())
        .and(with_instance(db.clone()))
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_cockpit_ewr_units);

    let cockpit_carp_solve_route = warp::path!("api" / "cockpit" / "carp" / "solve")
        .and(extract_session_cookie())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(with_instance(db.clone()))
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_cockpit_carp_solve);

    let cockpit_carp_solve_latlon_route = warp::path!("api" / "cockpit" / "carp" / "solve-latlon")
        .and(extract_session_cookie())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(with_instance(db.clone()))
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_cockpit_carp_solve_latlon);

    let cockpit_cargo_spawn_route = warp::path!("api" / "cockpit" / "cargo" / "spawn")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(warp::body::json::<CargoSpawnBody>())
        .and(with_instance(db.clone()))
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_cockpit_cargo_spawn);

    let cockpit_whoami_route = warp::path!("api" / "cockpit" / "whoami")
        .and(warp::get())
        .and(extract_session_cookie())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(with_instance(db.clone()))
        .and(with_db(db.clone()))
        .then(api_cockpit_whoami);

    let cockpit_jtac_list_route = warp::path!("api" / "cockpit" / "jtac")
        .and(warp::get())
        .and(extract_session_cookie())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(with_instance(db.clone()))
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_cockpit_jtac_list);

    let cockpit_jtac_action_route = warp::path!("api" / "cockpit" / "jtac" / "action")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(warp::body::json::<JtacActionBody>())
        .and(with_instance(db.clone()))
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_cockpit_jtac_action);

    let cockpit_cargo_list_route = warp::path!("api" / "cockpit" / "cargo")
        .and(warp::get())
        .and(extract_session_cookie())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(with_instance(db.clone()))
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_cockpit_cargo_list);

    let cockpit_cargo_action_route = warp::path!("api" / "cockpit" / "cargo" / "action")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(warp::body::json::<CargoActionBody>())
        .and(with_instance(db.clone()))
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_cockpit_cargo_action);

    let cockpit_main_route = warp::path!("api" / "cockpit" / "main")
        .and(warp::get())
        .and(extract_session_cookie())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(with_instance(db.clone()))
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_cockpit_main);

    let cockpit_info_route = warp::path!("api" / "cockpit" / "info")
        .and(warp::get())
        .and(extract_session_cookie())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(with_instance(db.clone()))
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_cockpit_info);

    let cockpit_transfer_route = warp::path!("api" / "cockpit" / "transfer")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::query::<std::collections::HashMap<std::string::String, std::string::String>>())
        .and(warp::body::json::<MainTransferBody>())
        .and(with_instance(db.clone()))
        .and(with_db(db.clone()))
        .and(with_bot_link_cfg(bot_link_cfg.clone()))
        .then(api_cockpit_transfer);

    // Longer path first — warp matches in .or() order.
    let cockpit_plugin_download_route = warp::path!("api" / "cockpit" / "plugin" / "download")
        .and(warp::get())
        .then(api_cockpit_plugin_download);
    let cockpit_plugin_info_route = warp::path!("api" / "cockpit" / "plugin")
        .and(warp::get())
        .then(api_cockpit_plugin_info);

    let trails = warp::path!("api" / "trails")
        .and(with_db(db.clone()))
        .then(api_trails);

    let config_route = warp::path!("api" / "config")
        .and(warp::any().map(move || campaign_json.clone()))
        .then(api_config);

    let srs_cfg_arc: Arc<(Option<String>, String)> =
        Arc::new((effective_srs_url, srs_api_key));
    let srs_route = warp::path!("api" / "srs")
        .and(with_instance(db.clone()))
        .and(warp::any().map(move || srs_cfg_arc.clone()))
        .then(api_srs);

    let admin_cfg_get_route = warp::path!("api" / "admin" / "cfg")
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .then(api_admin_cfg_get);

    let admin_cfg_schema_route = warp::path!("api" / "admin" / "cfg" / "schema")
        .and(extract_session_cookie())
        .and(with_db(db.clone()))
        .then(api_admin_cfg_schema);

    let admin_cfg_post_route = warp::path!("api" / "admin" / "cfg")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<SaveCfgBody>())
        .and(with_db(db.clone()))
        .and(with_instance(db.clone()))
        .then(api_admin_cfg_post);

    let wiki_list_route = warp::path!("api" / "wiki" / "pages")
        .and(with_db(db.clone()))
        .then(api_wiki_list);

    // Not the `path!` macro here (it implicitly requires end-of-path) --
    // the slug itself is multi-segment (e.g. "gameplay/objectives"), so
    // these need `path::tail()` to actually capture it, same pattern as
    // `site_files`/`static_files` below.
    let wiki_get_route = warp::path("api")
        .and(warp::path("wiki"))
        .and(warp::path("pages"))
        .and(warp::path::tail())
        .and(with_db(db.clone()))
        .then(api_wiki_get);

    let wiki_save_route = warp::path("api")
        .and(warp::path("wiki"))
        .and(warp::path("pages"))
        .and(warp::path::tail())
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<SaveWikiPageBody>())
        .and(with_db(db.clone()))
        .then(api_wiki_save);

    let wiki_delete_route = warp::path!("api" / "wiki" / "delete")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::body::json::<DeleteWikiPageBody>())
        .and(with_db(db.clone()))
        .then(api_wiki_delete);

    let wiki_upload_image_route = warp::path!("api" / "wiki" / "images")
        .and(warp::post())
        .and(extract_session_cookie())
        .and(warp::header::<std::string::String>("content-type"))
        .and(warp::body::content_length_limit(MAX_WIKI_IMAGE_BYTES))
        .and(warp::body::bytes())
        .and(with_db(db.clone()))
        .then(api_wiki_upload_image);

    let wiki_get_image_route = warp::path!("api" / "wiki" / "images" / Uuid)
        .and(with_db(db.clone()))
        .then(api_wiki_get_image);

    let api_root_route = warp::path::end().and(warp::get()).map(api_root);

    // Box sub-chains to avoid warp filter type overflow
    let api_routes = instances_route
        .or(rounds)
        .or(health)
        .or(leaderboard)
        .or(objectives)
        .or(frontline)
        .or(briefing)
        .or(kills)
        .or(war_losses)
        .or(capture_events)
        .or(pilot_sorties)
        .or(pilot_breakdown)
        .or(pilot_kills_route)
        .or(pilot_deploys_route)
        .or(pilot)
        .or(stats)
        .or(units)
        .or(online)
        .or(points)
        .or(points_economy)
        .or(captures)
        .or(aircraft_usage)
        .or(trails)
        .or(all_pilots)
        .or(config_route)
        .or(srs_route)
        .or(cockpit_ewr_report_route)
        .or(cockpit_ewr_intel_route)
        .or(cockpit_carp_solve_route)
        .or(cockpit_carp_solve_latlon_route)
        .or(cockpit_whoami_route)
        .or(cockpit_main_route)
        .or(cockpit_info_route)
        .or(cockpit_jtac_list_route)
        .or(cockpit_cargo_list_route)
        .or(cockpit_plugin_download_route)
        .or(cockpit_plugin_info_route)
        .or(wiki_list_route)
        .or(wiki_get_route)
        .or(wiki_get_image_route)
        .boxed();

    let auth_routes = auth_login
        .or(auth_callback)
        .or(auth_me)
        .or(auth_logout)
        .or(auth_local_enabled)
        .or(profile)
        .or(squadrons_list)
        .or(squadron_stats)
        .or(squadron_members)
        .or(squadron_get)
        .or(squadron_icon_get)
        .or(squadron_requests)
        .or(admin_sessions)
        .or(admin_web_accounts)
        .or(admin_unregistered_pilots)
        .or(admin_perf)
        .or(admin_perf_history)
        .or(admin_banned)
        .or(admin_ucid_aliases_download)
        .or(admin_ucid_aliases)
        .or(admin_engine_errors)
        .or(admin_bot_status)
        .or(admin_cfg_get_route)
        .or(admin_cfg_schema_route)
        .boxed();

    let routes = warp::get()
        .and(
            api_routes
                .or(auth_routes)
                .or(ws_units_route)
                .or(ws_logs_route)
                .or(ws_engine_logs_route)
                .or(api_root_route),
        )
        .or(auth_local_login)
        .or(auth_register)
        .or(auth_player_login)
        .or(auth_forgot)
        .or(auth_reset_password)
        .or(auth_claim_code)
        .or(profile_side_switch)
        .or(profile_preferences)
        .or(profile_display_name)
        .or(squadron_create)
        .or(squadron_leave)
        .or(squadron_decide)
        .or(squadron_join)
        .or(squadron_rename)
        .or(squadron_transfer)
        .or(squadron_kick)
        .or(squadron_set_icon)
        .or(squadron_clear_icon)
        .or(admin_reset)
        .or(admin_empty_rounds)
        .or(admin_purge_empty_rounds)
        .or(admin_delete_round)
        .or(admin_rebuild_stats)
        .or(admin_rebuild_status)
        .or(admin_shutdown)
        .or(admin_kick)
        .or(admin_web_account_unlink)
        .or(admin_ban_route)
        .or(admin_unban_route)
        .or(admin_ucid_merge_route)
        .or(admin_ucid_revoke_route)
        .or(admin_cfg_post_route)
        .or(commander_spawn_route)
        .or(admin_priority_route)
        .or(cockpit_ewr_toggle_route
            .or(cockpit_ewr_units_route)
            .or(cockpit_cargo_spawn_route)
            .or(cockpit_cargo_action_route)
            .or(cockpit_jtac_action_route)
            .or(cockpit_transfer_route)
            .boxed())
        .boxed()
        .or(wiki_save_route.or(wiki_delete_route).or(wiki_upload_image_route).boxed())
        .or(admin_bot_start
            .or(admin_bot_stop)
            .or(admin_bot_restart)
            .or(admin_bot_mission_restart)
            .or(admin_bot_mission_pause)
            .or(admin_bot_mission_unpause)
            .boxed())
        .or(bad_instance)
        .with(cors);

    log::info!("API server listening on http://{}", args.listen_address);

    if args.site_address.is_some() {
        log::warn!("--site-address is deprecated and ignored (no embedded marketing site)");
    }

    let db_flush = db.clone();
    let shutdown_wait = shutdown.clone();
    let on_shutdown = async move {
        shutdown_wait.notified().await;
        log::info!("flushing sled before exit");
        match task::block_in_place(|| db_flush.flush()) {
            Ok(()) => log::info!("sled flush complete"),
            Err(e) => log::error!("sled flush failed: {e:?}"),
        }
    };

    match (&args.cert, &args.key) {
        (_, None) | (None, _) => {
            let (_addr, fut) = warp::serve(routes)
                .bind_with_graceful_shutdown(args.listen_address, on_shutdown);
            fut.await;
        }
        (Some(cert), Some(key)) => {
            let (_addr, fut) = warp::serve(routes)
                .tls()
                .cert_path(cert)
                .key_path(key)
                .bind_with_graceful_shutdown(args.listen_address, on_shutdown);
            fut.await;
        }
    }
    Ok(())
}
