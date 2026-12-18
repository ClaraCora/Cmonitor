//! The panel and public-status HTTP surface.

pub(crate) mod live_delta;
use live_delta::{Audience, Format};

use axum::extract::rejection::JsonRejection;
use axum::extract::ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Local, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use tracing::debug;

use crate::agent_ws::Agent;
use crate::auth::{
    authed, client_ip, current_session, hash_password, issue_session, issued_at, random_token, with_cookies,
};
use crate::db::{Node, NodePatch, PingHistory, PingTask, Traffic, TrafficPatch};
use crate::{agent_ws, App, Shared};

/// Where the visitor card's geo answers are kept between page loads. Fetching
/// hub-side means the visitor's browser talks to nobody but the hub, and the
/// cache means a busy status page costs ipinfo one call per address per six
/// hours rather than one per view.
static VISITOR_GEO: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<std::net::IpAddr, (std::time::Instant, Value)>>,
> = std::sync::OnceLock::new();
const VISITOR_GEO_TTL: std::time::Duration = std::time::Duration::from_secs(6 * 3_600);
// Keep validation and the editor's options in sync. ISO 3166-1 alpha-2 plus XK.
const NODE_REGION_CODES: &str = include_str!("../web-admin/src/lib/region-codes.txt");

/// Present only on requests carrying a valid session. Handlers taking it cannot
/// be reached unauthenticated, so the check cannot be omitted.
pub struct Admin;

impl FromRequestParts<Shared> for Admin {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, app: &Shared) -> Result<Self, Self::Rejection> {
        if authed(app, &parts.headers) {
            Ok(Admin)
        } else {
            Err(StatusCode::UNAUTHORIZED)
        }
    }
}

fn fail(e: impl std::fmt::Display) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
}

fn bad(message: &str) -> Response {
    (StatusCode::BAD_REQUEST, message.to_owned()).into_response()
}

fn no_such_node() -> Response {
    (StatusCode::NOT_FOUND, "no such node").into_response()
}

// ---- read paths, shared between the panel and the public page ----

/// Everything a report may expose under `metrics` on the public page: the agent
/// contract minus the raw kernel counters, which are a wire-protocol detail
/// disclosing a machine's entire lifetime traffic, plus the four figures the hub
/// folds in itself. The panel sees the report as it arrived.
pub(crate) const PUBLIC_METRICS: [&str; 18] = [
    "uptime",
    "cpu",
    "load",
    "mem_total",
    "mem_used",
    "swap_total",
    "swap_used",
    "disk_total",
    "disk_used",
    "net_rx",
    "net_tx",
    "tcp",
    "udp",
    "procs",
    "total_rx",
    "total_tx",
    "month_rx",
    "month_tx",
];

/// One node as the UI consumes it: stored config, live metrics and the hub's
/// accumulated traffic in a single object.
fn node_view(
    node: &Node,
    current: Option<&Agent>,
    traffic: &Traffic,
    tasks: &[&PingTask],
    audience: Audience,
    now: DateTime<Local>,
) -> Value {
    let expiry = crate::db::billing::expiry(node, now);
    let now = now.timestamp();
    // The three capacities arrive twice: once in `Facts`, sent at the handshake
    // and stored, and again in every `Metrics`. A machine that gains a disk while
    // the agent is running -- the agent re-reads its mount table every sample so
    // that it appears -- then has a stored figure that is stale until the next
    // reconnect, possibly days away. Using the report while a node is connected
    // keeps every consumer of this view on one number: the card reads the live
    // metrics and the detail page reads these, and they previously showed the
    // same machine two different capacities. Offline, the stored figure is all
    // there is. No floor is applied: a host whose swap has just been disabled
    // reports zero and means it. A node connected but not yet reporting holds
    // `Null`, where `get` returns nothing and the stored figure stands.
    let live = |key: &str, stored: i64| {
        current.and_then(|a| a.metrics.get(key).and_then(serde_json::Value::as_i64)).unwrap_or(stored)
    };
    let full = audience.is_admin();
    let pings = tasks.iter().map(|task| {
            let reading = current.and_then(|agent| agent.pings.get(&task.id));
            let fresh = reading.filter(|v| now - v.updated_at <= task.interval * 2 + 30);
            let mut ping = json!({
                "id": task.id,
                "name": task.name,
                "latency": fresh.map(|v| v.latency),
                "last_latency": reading.map(|v| v.latency),
                "interval_sec": task.interval,
                "status": match reading {
                    Some(_) if fresh.is_none() => "stale",
                    Some(v) if v.latency >= 0 => "ok",
                    Some(_) => "failed",
                    None if current.is_some_and(|a| now - a.probe_since(task.id) > task.interval * 2 + 30) => "stale",
                    None => "pending",
                },
                "reason": reading.and_then(|v| match v.latency { -2 => Some("dns_timeout"), -3 => Some("dns_error"), -1 => Some("tcp_timeout"), _ => None }),
                "updated_at": reading.map(|value| value.updated_at),
            });
            ping["samples"] = Value::Array(reading.into_iter().flat_map(|r| r.samples.iter().copied()).map(Value::from).collect());
            ping
        }).collect::<Vec<_>>();
    let mut view = json!({
        "id": node.id,
        "name": node.name,
        // Themes use this field for the flag, region filter and map.
        "country": if node.country_override.is_empty() { &node.country } else { &node.country_override },
        "sort": node.sort,
        "public": node.public,
        "online": current.is_some_and(|a|a.report_state()=="fresh"),
        "report_state": current.map_or("offline", |a|a.report_state()),
        // The live entry while connected, the stored one afterwards. Zero means
        // connected but not yet reporting, which is not a timestamp, so it falls
        // back to the stored value and "offline since" survives the gap.
        "last_seen": current.map(|a| a.last_seen).filter(|t| *t > 0).unwrap_or(node.last_seen),
        "os": node.os,
        "kernel": node.kernel,
        "arch": node.arch,
        "virt": node.virt,
        "cpu_name": node.cpu_name,
        "cpu_cores": node.cpu_cores,
        "mem_total": live("mem_total", node.mem_total),
        "swap_total": live("swap_total", node.swap_total),
        "disk_total": live("disk_total", node.disk_total),
        "agent_version": node.agent_version,
        "price": node.price,
        "currency": node.currency,
        "billing_cycle": node.billing_cycle,
        "expires_at": node.expires_at,
        "valuation_at": now,
        "billing_timezone": expiry.offset,
        "expires_in": expiry.days,
        "expires_at_epoch": expiry.end,
        "billing_period_start_epoch": expiry.start,
        "tags": node.tags,
        "traffic_limit": node.traffic_limit,
        "traffic_mode": node.traffic_mode,
        "traffic_reset_day": node.traffic_reset_day,
        "traffic_timezone": node.traffic_timezone,
        "traffic_reset_time": node.traffic_reset_time,
        "traffic_base": node.traffic_base,
        "total_rx": traffic.total_rx,
        "total_tx": traffic.total_tx,
        "month_rx": traffic.month_rx,
        "month_tx": traffic.month_tx,
        "month_start": traffic.month_start,
        // Of the same nature as the month and lifetime figures beside it, which
        // the public page already shows, so this one is public as well.
        "day_rx": traffic.day_rx,
        "day_tx": traffic.day_tx,
    });
    // Move the probe windows into the object. Passing an existing JSON tree as
    // an expression to json! would serialize it to a second owned tree.
    view["pings"] = Value::Array(pings);
    // An allowlist rather than a denylist: the agent ships from its own
    // repository, so a field added there would otherwise reach anonymous visitors
    // the day it is released. No address, hostname or note may ever do so.
    view["permanent"] = json!(node.permanent);
    view["traffic_incomplete"] = json!(traffic.traffic_incomplete);
    view["metrics"] = match current.map(|a| &a.metrics) {
        _ if audience == Audience::Inventory => Value::Null,
        Some(Value::Object(m)) if !full => Value::Object(
            m.iter()
                .filter(|(k, _)| PUBLIC_METRICS.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ),
        Some(v) => v.clone(),
        None => Value::Null,
    };
    if full {
        view["country_override"] = json!(node.country_override);
        view["country_detected"] = json!(node.country);
        view["hostname"] = json!(node.hostname);
        view["ip"] = json!(node.ip);
        view["ipv4"] = json!(node.ipv4);
        view["ipv6"] = json!(node.ipv6);
        view["remark"] = json!(node.remark);
        view["notify"] = json!(node.notify);
        view["muted_until"] = json!(node.muted_until);
        view["website"] = json!(node.website);
        view["terminal_capable"] = json!(current.is_some_and(|a| a.terminal_enabled));
        view["terminal_reason"] = json!(current.map(|a| a.terminal_reason).unwrap_or("offline"));
        view["network_interfaces"] = json!(current.map(|a| &a.network_interfaces));
    }
    view
}

fn visible_nodes(app: &App, audience: Audience) -> Result<Vec<Value>, anyhow::Error> {
    let full = audience.is_admin();
    let nodes = app.db.nodes()?;
    let traffic = app.db.all_traffic()?;
    // Node management uses billing counters and connection state; charts and
    // probe windows are only consumed by other views.
    let tasks = if audience == Audience::Inventory { Vec::new() } else { app.db.ping_tasks()? };
    let mut by_node: HashMap<i64, Vec<&PingTask>> = HashMap::new();
    for task in &tasks {
        for id in &task.nodes {
            by_node.entry(*id).or_default().push(task);
        }
    }
    // Only exceptions are needed. An absent entry uses the default policy.
    // Fetch them before reading live agents so a database wait never holds up
    // an agent updating its metrics.
    let disabled = if full {
        let conn = app.db.conn();
        let mut query = conn.prepare_cached(
            "SELECT n.id, COALESCE(m.offline_only, 0) FROM node n
             LEFT JOIN node_maintenance m ON m.node = n.id
             LEFT JOIN setting s ON s.key = ('terminal_node_' || n.id)
             WHERE m.offline_only = 1 OR s.value = 'off'",
        )?;
        let rows = query.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)))?;
        rows.collect::<rusqlite::Result<HashMap<_, _>>>()?
    } else {
        HashMap::new()
    };
    let time = Local::now();
    let none = Traffic::default();
    Ok(nodes
        .iter()
        .filter(|n| full || n.public)
        .map(|n| {
            // Release the lock between nodes so new agent reports can progress
            // even while a large fleet's snapshot is being assembled.
            let mut view = {
                let agents = app.agents.read().unwrap_or_else(|e| e.into_inner());
                node_view(
                    n,
                    agents.get(&n.id),
                    traffic.get(&n.id).unwrap_or(&none),
                    by_node.get(&n.id).map(Vec::as_slice).unwrap_or_default(),
                    audience,
                    time,
                )
            };
            if audience == Audience::SignedStatus {
                // These are the only additional fields the signed-in theme renders.
                view["website"] = json!(n.website);
                view["remark"] = json!(n.remark);
            }
            if full {
                let offline = disabled.get(&n.id) == Some(&true);
                view["offline_only"] = json!(offline);
                view["terminal_enabled"] = json!(!disabled.contains_key(&n.id));
                if offline {
                    view["terminal_capable"] = json!(false);
                    view["terminal_reason"] = json!("plaintext");
                }
            }
            view
        })
        .collect())
}

pub async fn nodes(
    State(app): State<Shared>,
    Query(options): Query<LiveOptions>,
    headers: HeaderMap,
) -> Response {
    let authenticated = authed(&app, &headers);
    if !authenticated {
        match app.public_page() {
            Ok(true) => (),
            Ok(false) => return (StatusCode::UNAUTHORIZED, "sign-in required").into_response(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
    // The same rendered frame the browser streams receive, for the same reason:
    // otherwise every visitor would rebuild every node's row against the
    // connection the agents write through.
    match live_snapshot(&app, options.audience(authenticated)) {
        Ok(frame) => {
            ([(header::CONTENT_TYPE, "application/json")], axum::body::Bytes::from(frame)).into_response()
        }
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "节点数据暂不可用").into_response(),
    }
}

#[derive(Deserialize)]
pub struct Window {
    #[serde(default = "default_hours")]
    hours: i64,
    /// How many points the caller can draw. Absent means the full budget.
    points: Option<i64>,
    /// Which half the caller will draw, `metrics` or `ping`. Each tab draws one,
    /// and the other accounted for a third to two thirds of every response. Absent
    /// means both.
    series: Option<String>,
}

fn default_hours() -> i64 {
    6
}

/// One disk reader serializes scans while each request also holds original
/// samples for percentiles and builds its response. Bound that work and refuse
/// excess requests rather than building an unbounded queue on popular nodes.
const HISTORY_SLOTS: usize = 4;
static HISTORY_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(HISTORY_SLOTS);

pub async fn metrics(
    State(app): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Query(w): Query<Window>,
) -> Response {
    let full = authed(&app, &headers);
    match readable(&app, full, id) {
        Ok(true) => (),
        Ok(false) => return (StatusCode::UNAUTHORIZED, "sign-in required").into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    // After the two point lookups above, so an unauthorised caller is told so
    // rather than asked to retry later.
    let Ok(permit) = HISTORY_GATE.try_acquire() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "too many history queries in flight, try again")
            .into_response();
    };
    let hours = w.hours.clamp(1, if full { ADMIN_HOURS } else { PUBLIC_HOURS });
    let since = Utc::now().timestamp() - hours * 3_600;
    let step = sample_step(hours, w.points);
    let wants = |name: &str| w.series.as_deref().is_none_or(|s| s == name);
    let (want_metrics, want_ping) = (wants("metrics"), wants("ping"));
    let built = tokio::task::spawn_blocking(move || {
        // Dropping a disconnected request cannot cancel this blocking job.
        // Keep its permit until the scan and response encoding actually finish.
        let _permit = permit;
        // Probe names accompany the samples they label, so the page needs no
        // second request. Names only: targets and assignments remain behind
        // `Admin`. Skipped when probes were not requested, since the resources tab
        // has nothing to label and this costs a turn at the write connection.
        let probes =
            if want_ping { app.db.ping_task_names(id).unwrap_or_else(|_| json!({})) } else { json!({}) };
        let metrics = if want_metrics { app.db.metrics(id, since, step)? } else { vec![] };
        let history = if want_ping { app.db.ping_records(id, since, step)? } else { PingHistory::default() };
        #[derive(serde::Serialize)]
        struct HistoryResponse {
            metrics: Vec<Value>,
            probes: Value,
            #[serde(flatten)]
            history: PingHistory,
        }
        anyhow::Ok(Json(HistoryResponse { metrics, probes, history }).into_response())
    })
    .await;
    match built.map_err(|e| anyhow::anyhow!(e)).and_then(|r| r) {
        Ok(response) => response,
        Err(e) => fail(e),
    }
}

/// Widest history window each audience may request.
///
/// The thinning below bounds the response, not the scan behind it: `hours=2160`
/// returns a bounded chart after reading every probe result the node has retained.
///
/// The public ceiling is a week because that is the widest chart the themes
/// draw, so nothing in use is lost. The panel retains the quarter year, being
/// one signed-in operator rather than an anonymous caller.
const PUBLIC_HOURS: i64 = 24 * 7;
const ADMIN_HOURS: i64 = 24 * 90;

/// Seconds between the samples a window is drawn from.
///
/// Thinning exists for what the screen cannot draw rather than as a convention:
/// where the samples fit, every one is sent. A chart of a hundred points reads
/// as a hundred samples taken, which for a probe is a claim about the network.
/// Whole minutes, matching the grid the metric rows sit on.
///
/// `points` is what the caller reports it can draw, and can only lower the
/// budget: `SAMPLES` is the hub's ceiling rather than the caller's, set at a day
/// of minutes so the widest charted probe window returns intact.
// ponytail: the budget is per series, so a response is SAMPLES × (1 + probes) --
// bounded by how many probes the admin created, not by the caller. Four probes
// at a day is ~90 kB gzipped; if that list ever grows long, scale SAMPLES by
// the probe count.
fn sample_step(hours: i64, points: Option<i64>) -> i64 {
    const SAMPLES: i64 = 1_440;
    let budget = points.unwrap_or(SAMPLES).clamp(60, SAMPLES);
    // Rounded up, or the budget would not be one: a window that does not divide
    // evenly would keep the finer step and exceed it. `i64::div_ceil` is still
    // unstable, and both operands are positive here.
    60 * ((hours * 60 + budget - 1) / budget).max(1)
}

/// Guards a per-node read: the panel sees everything, while the public page sees
/// only nodes explicitly published. `full` is the caller's own `authed`, passed
/// in because the handler also needs it for the window ceiling.
fn readable(app: &App, full: bool, id: i64) -> anyhow::Result<bool> {
    Ok(full || (app.public_page()? && app.db.node(id)?.is_some_and(|n| n.public)))
}

/// Per-connection read buffer for both WebSocket surfaces. The 128 KiB default
/// would be tens of megabytes across a few hundred agents, for frames a few
/// hundred bytes long.
pub const SOCKET_BUFFER: usize = 4 * 1024;

/// Largest frame either socket accepts, matching the 64 KiB cap on the HTTP
/// body. That limit is a tower layer and never applies here, where the default
/// ceiling is 64 MiB -- reachable with a node's own token, for content that is
/// stored and then served to every viewer of the public page.
pub const MAX_FRAME: usize = 64 * 1024;

/// How long one rendered snapshot is reused. Just under the push interval, so
/// every tick rebuilds once and no viewer receives a stale frame twice.
const SNAPSHOT_TTL_MS: i64 = 1_900;

/// The payload every browser stream sends, built at most once per tick however
/// many tabs are watching: the public page is anonymous, so a per-connection
/// build would make viewer count a multiplier on database work. Keep a separate
/// slot for each audience so cached private fields cannot cross views.
fn live_snapshot(app: &App, audience: Audience) -> anyhow::Result<Utf8Bytes> {
    match live_frame(app, audience, Format::Legacy)?.1 {
        Some(Message::Text(text)) => Ok(text),
        _ => unreachable!("the legacy format always sends uncompressed JSON"),
    }
}

fn live_frame(app: &App, audience: Audience, format: Format) -> anyhow::Result<(u64, Option<Message>)> {
    let mut cache = app.snapshot[audience as usize].lock().unwrap_or_else(|e| e.into_inner());
    cache.read(audience, Utc::now().timestamp_millis(), format, || visible_nodes(app, audience))
}

/// Drops the cached frames so the next push rebuilds. Without it a node just
/// added in the panel would disappear from the list until the frame expires.
fn invalidate_snapshot(app: &App) {
    *app.weekly.lock().unwrap_or_else(|e| e.into_inner()) = None;
    for slot in &app.snapshot {
        slot.lock().unwrap_or_else(|e| e.into_inner()).stamp = 0;
    }
}

/// What one tick of a browser stream may send: the admin frame while the session
/// that opened it remains live, the public frame while the status page remains
/// open to anonymous callers, and nothing once either ceases to hold.
///
/// Both are checked every tick rather than at the handshake alone, because a
/// socket outlives both answers. Private inventory should stop streaming when
/// the administrator signs out. The public frame is what an operator withdraws by
/// switching the status page off, and a socket opened a minute earlier would
/// continue sending it for as long as the tab stayed open: `live_ws` refuses new
/// anonymous connections from that moment and `nodes` answers them 401, leaving
/// this the only remaining route. Whatever the handshake tested must be tested
/// here as well.
fn stream_audience(app: &App, session: Option<&str>) -> Option<bool> {
    match session {
        Some(hash) => app.db.session_valid(hash).then_some(true),
        None => app.public_page().ok().filter(|open| *open).map(|_| false),
    }
}

#[derive(Default, Deserialize)]
pub struct LiveOptions {
    format: Option<String>,
    gzip: Option<String>,
    view: Option<String>,
}

impl LiveOptions {
    // The status theme displays public nodes even when the operator is signed in.
    // Keep its operator-only notes separate from both anonymous and panel frames.
    fn audience(&self, authenticated: bool) -> Audience {
        match (authenticated, self.view.as_deref()) {
            (false, _) => Audience::Public,
            (true, Some("public")) => Audience::SignedStatus,
            (true, Some("inventory")) => Audience::Inventory,
            (true, _) => Audience::Admin,
        }
    }
}

/// Live stream for the browser. Each connection runs its own timer -- simpler to
/// reason about than a fan-out channel -- over a shared snapshot, so a timer
/// costs no more than a send.
pub async fn live_ws(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    Query(options): Query<LiveOptions>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if !crate::auth::same_origin(&app, &headers, true) {
        return StatusCode::FORBIDDEN.into_response();
    }
    // The digest rather than the result: signing out must reach a stream already
    // running, and only the row it names can report whether it has.
    let session = current_session(&headers).filter(|hash| app.db.session_valid(hash));
    if session.is_none() {
        match app.public_page() {
            Ok(true) => (),
            Ok(false) => return (StatusCode::UNAUTHORIZED, "sign-in required").into_response(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
    // Public viewers must not exhaust the panel's separate connection budget.
    let gate = if session.is_some() { &ADMIN_STREAMS } else { &PUBLIC_STREAMS };
    let Ok(permit) = gate.try_acquire() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "too many live connections, try again").into_response();
    };
    let source = if session.is_none() {
        let Some(slot) = PublicViewer::acquire(client_ip(&headers, peer.ip())) else {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        };
        Some(slot)
    } else {
        None
    };
    upgrade.read_buffer_size(SOCKET_BUFFER).max_message_size(MAX_FRAME).max_frame_size(MAX_FRAME).on_upgrade(
        move |socket| async move {
            let _source = source;
            let _permit = permit;
            stream_live(app, socket, session, options).await;
        },
    )
}

struct PublicViewer(std::net::IpAddr);
static VIEWERS: std::sync::LazyLock<std::sync::Mutex<HashMap<std::net::IpAddr, u16>>> =
    std::sync::LazyLock::new(Default::default);
impl PublicViewer {
    fn acquire(ip: std::net::IpAddr) -> Option<Self> {
        let mut viewers = VIEWERS.lock().unwrap_or_else(|e| e.into_inner());
        let count = viewers.entry(ip).or_default();
        if *count >= 24 {
            return None;
        }
        *count += 1;
        Some(Self(ip))
    }
}
impl Drop for PublicViewer {
    fn drop(&mut self) {
        let mut viewers = VIEWERS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = viewers.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                viewers.remove(&self.0);
            }
        }
    }
}

static PUBLIC_STREAMS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(128);
static ADMIN_STREAMS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);
const STREAM_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

async fn stream_live(app: Shared, mut socket: WebSocket, session: Option<String>, options: LiveOptions) {
    let delta = options.format.as_deref() == Some("delta-v1");
    let gzip = options.gzip.as_deref() == Some("1");
    let mut after = None;
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(2));
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let Some(authenticated) = stream_audience(&app, session.as_deref()) else { break };
                let format = if delta { Format::Delta { after, gzip } } else { Format::Legacy };
                let Ok((seq, frame)) = live_frame(&app, options.audience(authenticated), format) else { break };
                if let Some(frame) = frame {
                    if !matches!(tokio::time::timeout(
                        STREAM_WRITE_TIMEOUT, socket.send(frame),
                    ).await, Ok(Ok(()))) { break; }
                    after = Some(seq);
                }
            }
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(Message::Ping(data))) => {
                    if !matches!(tokio::time::timeout(
                        STREAM_WRITE_TIMEOUT, socket.send(Message::Pong(data)),
                    ).await, Ok(Ok(()))) { break; }
                }
                _ => {}
            }
        }
    }
}

// ---- panel write paths ----

/// Names all three causes. A reverse proxy that does not preserve Host forwards
/// its own upstream address, which is an IP and therefore never an https domain
/// entry, while the admin reading this is already on the domain -- so the first
/// clause alone would point them in the wrong direction. The third is `--site`,
/// the one input to this decision that nothing about the request reveals: a hub
/// started with `--site https://198.51.100.7` refuses every provisioning call
/// from an otherwise valid https domain entry. `main` warns about that at
/// startup; this is for whoever reads the panel rather than the journal.
const PROVISIONING_DENIED: &str = "请通过 HTTPS 域名访问面板后添加或安装节点；\
     如果已经是域名访问，检查反向代理是否透传了 Host 与 X-Forwarded-Proto（见 README 的反代配置）；\
     两者都没问题就检查 hub 的启动参数 --site，它必须是 https:// 加域名，不能是 IP、不能带路径";

pub(crate) fn https_domain(site: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(site).ok()?;
    (url.scheme() == "https"
        && url.domain().is_some_and(|d| d != "localhost" && !d.ends_with(".localhost"))
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

/// Host and the proxy's scheme describe this request; --site must not turn an IP
/// entry point into a domain entry point. The listener remains behind the trusted
/// reverse proxy, which must preserve Host and set X-Forwarded-Proto.
///
/// Every refusal names which half failed. Without that, a proxy configured with a
/// bare `proxy_pass` -- nginx then forwards `Host: 127.0.0.1:28080`, as does
/// Apache under its default `ProxyPreserveHost Off` -- is indistinguishable from
/// a genuine IP entry point: provisioning stops working across an upgrade, the
/// message implicates the address bar, and nothing records the header actually
/// responsible.
pub(crate) fn provisioning_allowed(app: &App, headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        debug!("provisioning refused: the request carries no readable Host header");
        return false;
    };
    let forwarded = crate::forwarded_proto(headers);
    let https = forwarded.map_or_else(|| app.site.starts_with("https://"), |scheme| scheme == "https");
    if !https || (!app.site.is_empty() && https_domain(&app.site).is_none()) {
        debug!(
            "provisioning refused: not an https domain entry (X-Forwarded-Proto={forwarded:?}, --site={:?}); \
             a TLS-terminating proxy has to send X-Forwarded-Proto: https",
            app.site
        );
        return false;
    }
    let Some(url) = https_domain(&format!("https://{host}")) else {
        debug!(
            "provisioning refused: Host {host:?} is not an https domain entry; a reverse proxy that does \
             not preserve Host sends its own upstream address here -- nginx needs \
             `proxy_set_header Host $host`, Apache `ProxyPreserveHost On`"
        );
        return false;
    };
    let expected = url.origin().ascii_serialization();
    let allowed =
        headers.get(header::ORIGIN).is_none_or(|origin| origin.to_str().ok() == Some(expected.as_str()));
    if !allowed {
        debug!("provisioning refused: Origin {:?} is not {expected}", headers.get(header::ORIGIN));
    }
    allowed
}

/// Range and sign limits every stored node must satisfy, or the reason it does
/// not. Shared because both writers must enforce them: the create path formerly
/// accepted a whole `Node` unchecked, leaving the values the update path refuses
/// reachable by another route, and an out-of-range reset day remained harmless
/// only because `period_start` clamps what it reads.
fn node_limits(reset_day: Option<u32>, price: Option<f64>, limit: Option<i64>) -> Option<&'static str> {
    if reset_day.is_some_and(|d| !(1..=31).contains(&d)) {
        return Some("reset day must be from 1 to 31");
    }
    if price.is_some_and(|v| !v.is_finite() || v < 0.0) || limit.is_some_and(|v| v < 0) {
        return Some("price and traffic limit must be non-negative");
    }
    None
}

/// Tags are copied into every public snapshot. Bound that repeated payload and
/// keep control characters out of the one-line editor format.
fn normalize_tags(tags: &mut String) -> Option<&'static str> {
    *tags = tags.trim().to_owned();
    if tags.chars().any(char::is_control) {
        return Some("tags must not contain control characters");
    }
    if tags.chars().count() > 512 {
        return Some("tags must not exceed 512 characters");
    }
    None
}

fn normalize_website(website: &mut String) -> Option<&'static str> {
    *website = website.trim().to_owned();
    if website.is_empty() {
        return None;
    }
    if website.len() > 2048 || website.chars().any(char::is_whitespace) {
        return Some("官网地址不能包含空白字符，且不能超过 2048 字节");
    }
    let Ok(url) = reqwest::Url::parse(website) else {
        return Some("请填写完整的官网地址，例如 https://example.com");
    };
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || website.chars().any(char::is_control)
    {
        return Some("官网地址仅支持不含用户名和密码的 HTTP 或 HTTPS 链接");
    }
    *website = url.to_string();
    None
}

/// Lightweight unauthenticated probe for an external monitor. It does not expose
/// node names, credentials, or settings, and succeeds only while the Hub can
/// answer requests and read its database.
pub async fn healthz(State(app): State<Shared>) -> impl IntoResponse {
    let readable =
        app.db.conn().query_row("SELECT COUNT(*) FROM setting WHERE key='site_name'", [], |_| Ok(())).is_ok();
    if readable {
        (StatusCode::OK, Json(json!({ "status": "ok" })))
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "status": "unavailable" })))
    }
}

// The panel also checks revocation on pages without a node stream. Avoid
// loading settings, parsing theme manifests and reading the theme directory.
pub async fn session_status(_: Admin) -> impl IntoResponse {
    (StatusCode::NO_CONTENT, [(header::CACHE_CONTROL, "no-store")])
}

pub async fn me(State(app): State<Shared>, headers: HeaderMap) -> Json<Value> {
    let authenticated = authed(&app, &headers);
    let config = app.db.auth_config(&app.site).ok();
    Json(json!({
        "authed": authenticated,
        "hub_version": authenticated.then_some(env!("CARGO_PKG_VERSION")),
        "embedded_theme_version": authenticated.then(|| serde_json::from_str::<Value>(include_str!("../target/theme/theme.json")).ok().and_then(|v| v.get("version").cloned())),
        "active_theme_version": authenticated.then(|| crate::frontend::themes(&app).ok().and_then(|themes| themes.into_iter().find(|t| t.selected).map(|t| t.version))),
        // Where the panel lives, told only to callers already inside it: the
        // status page's public bundle may not carry the path, so it cannot be
        // a constant there.
        "admin_url": authenticated.then_some("/clara/"),
        "password_login": config.as_ref().is_some_and(|c| c.password_enabled),
        "github": config.as_ref().is_some_and(|c| c.github_ready()),
        "site_name": app.db.get("site_name").unwrap_or_else(|| "Monitor".into()),
        "public_page": app.public_page().unwrap_or(false),
        "visitor_card": app.db.get("visitor_card").as_deref() != Some("off"),
        "preset_tag": app.db.get("preset_tag").unwrap_or_default(),
        "can_provision": provisioning_allowed(&app, &headers),
        // The hub's own public URL when one was given, which is what belongs in an
        // install command and in the OAuth callback -- not whichever address this
        // browser used, which behind a proxy may be a loopback port. Empty by
        // default, in which case the browser's address is the only one available
        // and the panel falls back to its own origin.
        "site": app.site,
    }))
}

/// The address a request really came from, with the IPv4-mapped form of a v6
/// socket folded back into v4 so private-space rules only exist once.
fn visitor_ip(headers: &HeaderMap, peer: std::net::IpAddr) -> std::net::IpAddr {
    let ip = client_ip(headers, peer);
    match ip {
        std::net::IpAddr::V6(v6) => {
            v6.to_ipv4_mapped().map(std::net::IpAddr::V4).unwrap_or(std::net::IpAddr::V6(v6))
        }
        v4 => v4,
    }
}

/// Private space has no public answer, and asking for one would describe the
/// hub's own network to ipinfo.
fn unlisted_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_private() || v4.is_loopback() || v4.is_link_local() || v4.is_unspecified()
        }
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.segments()[0] & 0xffc0 == 0xfe80
        }
    }
}

/// One ipinfo answer, reduced to the four fields the hub keeps. `None` is any
/// failure at all: the caller already has the address, which is the part it
/// cannot do without.
async fn lookup_geo(app: &App, ip: std::net::IpAddr) -> Option<serde_json::Map<String, Value>> {
    // Shared by page views and the visitor endpoint, refused rather than queued.
    let _permit = GEO_LOOKUPS.try_acquire().ok()?;
    let body = app.http.get(format!("https://ipinfo.io/{ip}/json")).send().await.ok()?;
    let found = body.error_for_status().ok()?.json::<Value>().await.ok()?;
    let mut geo = serde_json::Map::new();
    for key in ["city", "region", "country", "org"] {
        if let Some(value) = found.get(key).and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            geo.insert(key.into(), value.into());
        }
    }
    Some(geo)
}

static GEO_LOOKUPS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// The one thing the status page's visitor card may learn about its caller:
/// the address it connected from, plus whatever ipinfo says about it. The
/// lookup happens here rather than in the visitor's browser, so a public page
/// sends nobody to a third party.
pub async fn visitor(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
) -> Response {
    // Switched off in the panel: nothing to greet with, so there is nothing
    // here at all.
    if app.db.get("visitor_card").as_deref() == Some("off") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let ip = visitor_ip(&headers, peer.ip());
    if unlisted_ip(ip) {
        return Json(json!({ "ip": ip.to_string() })).into_response();
    }
    let cache = VISITOR_GEO.get_or_init(Default::default);
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, hit)) = guard.get(&ip) {
            if at.elapsed() < VISITOR_GEO_TTL {
                return Json(hit.clone()).into_response();
            }
        }
    }
    let mut geo = json!({ "ip": ip.to_string() });
    if let Some(found) = lookup_geo(&app, ip).await {
        geo.as_object_mut().expect("an object literal").extend(found);
    }
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    // An address-rotating bot must not grow this without bound; at this size a
    // full flush costs each real visitor one refetch.
    if guard.len() >= 512 {
        guard.clear();
    }
    guard.insert(ip, (std::time::Instant::now(), geo.clone()));
    Json(geo).into_response()
}

/// When one (address, agent) pair was last written to the log. Thirty minutes
/// of quiet makes the next load a new visit, so a refresher does not become a
/// hundred rows of one person.
static VISITS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<(String, String), std::time::Instant>>,
> = std::sync::OnceLock::new();
const VISIT_WINDOW: std::time::Duration = std::time::Duration::from_secs(1_800);

/// One status-page view: noted synchronously, geo filled in behind it. The
/// operator reading their own page is not a visitor, and an agent string
/// nobody sent is not one either.
pub fn log_visit(app: &Shared, headers: &HeaderMap, peer: std::net::IpAddr) {
    if authed(app, headers) {
        return;
    }
    let Some(ua) = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()) else { return };
    let ua = &ua[..ua.len().min(512)];
    let ip = visitor_ip(headers, peer);
    {
        let mut seen = VISITS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        if seen.get(&(ip.to_string(), ua.to_owned())).is_some_and(|at| at.elapsed() < VISIT_WINDOW) {
            return;
        }
        if seen.len() >= 4_096 {
            seen.clear();
        }
        seen.insert((ip.to_string(), ua.to_owned()), std::time::Instant::now());
    }
    let Ok(id) = app.db.log_visit(Utc::now().timestamp(), &ip.to_string(), ua) else { return };
    if unlisted_ip(ip) {
        return;
    }
    let app = app.clone();
    tokio::spawn(async move {
        if let Some(geo) = lookup_geo(&app, ip).await {
            let at = |key: &str| geo.get(key).and_then(|v| v.as_str()).unwrap_or("");
            if let Err(e) = app.db.set_visitor_geo(id, at("city"), at("region"), at("country"), at("org")) {
                debug!("visitor {ip}: storing geo failed: {e:#}");
            }
        }
    });
}

/// The panel's page of it, newest first.
pub async fn visitor_log(_: Admin, State(app): State<Shared>) -> Response {
    match app.db.visitor_log() {
        Ok(rows) => Json(json!({"visits": rows})).into_response(),
        Err(e) => fail(e),
    }
}

pub async fn clear_visitor_log(_: Admin, State(app): State<Shared>) -> Response {
    match app.db.clear_visitor_log() {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => fail(e),
    }
}

pub async fn create_node(
    _: Admin,
    State(app): State<Shared>,
    headers: HeaderMap,
    body: Result<Json<Node>, JsonRejection>,
) -> Response {
    if !provisioning_allowed(&app, &headers) {
        return (StatusCode::FORBIDDEN, PROVISIONING_DENIED).into_response();
    }
    let Ok(Json(mut node)) = body else { return bad("invalid node") };
    if node.name.trim().is_empty() {
        return bad("name is required");
    }
    if let Some(message) =
        node_limits(Some(node.traffic_reset_day), Some(node.price), Some(node.traffic_limit))
    {
        return bad(message);
    }
    if let Some(message) = crate::db::billing::validate(
        Some(&node.traffic_timezone),
        Some(&node.traffic_reset_time),
        Some(node.traffic_base),
    ) {
        return bad(message);
    }
    node.name = node.name.trim().to_owned();
    if let Some(message) = normalize_tags(&mut node.tags) {
        return bad(message);
    }
    if let Some(message) = normalize_website(&mut node.website) {
        return bad(message);
    }
    let token = random_token();
    match app.db.create_node(&node, &token) {
        Ok(id) => {
            invalidate_snapshot(&app);
            Json(json!({"id": id})).into_response()
        }
        Err(e) => fail(e),
    }
}

// ---- automatic registration ----

/// How long a registration window stays open.
///
/// Provisioning a batch of machines takes minutes, and the window expires on its
/// own rather than depending on someone returning to close it.
const REGISTER_WINDOW: i64 = 3600;

/// How many nodes one window may register.
///
/// Without it, whoever holds the key for the hour could fill the node table. A
/// hundred is well beyond a plausible batch and well short of a problem.
const REGISTER_LIMIT: i64 = 100;

/// Read-only check for an installer's saved reporting token. This also works
/// after the registration window closes and never opens an Agent connection.
pub async fn registration_status(State(app): State<Shared>, headers: HeaderMap) -> Response {
    if !provisioning_allowed(&app, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(token) = agent_ws::bearer(&headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    match app.db.node_by_token(token) {
        Ok(Some(_)) => "registered".into_response(),
        Ok(None) => "unregistered".into_response(),
        Err(e) => fail(e),
    }
}

/// Exchanges a registration key for a node token, so a batch of machines can be
/// installed with one command rather than one panel visit each.
///
/// No session stands behind this route: the caller is `install.sh` on a machine
/// that has never contacted the hub. A key issued by the panel, valid only within
/// [`REGISTER_WINDOW`], serves in place of a session.
///
/// One request costs two setting reads, a `COUNT` and an `INSERT`. It makes no
/// outbound request, and the router's 64 KiB body limit bounds the name.
pub async fn agent_register(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    // Plain text in, plain text out. The caller is a shell script, as with this
    // route's neighbours: `/install.sh` and `/agent/{arch}` return a script and a
    // binary. A bare token is one `$(curl ...)` away, requiring no JSON parser in
    // a POSIX `sh`.
    name: String,
) -> Response {
    if !provisioning_allowed(&app, &headers) {
        return (StatusCode::FORBIDDEN, PROVISIONING_DENIED).into_response();
    }
    let ip = client_ip(&headers, peer.ip());
    // Counted separately from the sign-in page: a batch install started with a
    // stale key is a misconfigured deploy rather than an attack on the panel, and
    // a shared counter would lock the operator out of their own hub for LOCKOUT.
    if app.registrations.locked(ip) {
        return (StatusCode::TOO_MANY_REQUESTS, "too many attempts, try again later").into_response();
    }
    // One answer for both "no window is open" and "that key is wrong": the
    // difference is only useful to someone who has neither.
    let closed = || (StatusCode::FORBIDDEN, "registration is closed").into_response();
    let until = app.db.get("register_until").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
    let Some(key) = app.db.get("register_key").filter(|k| !k.is_empty() && Utc::now().timestamp() < until)
    else {
        return closed();
    };
    if agent_ws::bearer(&headers) != Some(key.as_str()) {
        // Only an incorrect key counts against the address. With the window
        // closed there is no secret to guess, and counting then would let anyone
        // lock an address they name in `X-Forwarded-For` out of the sign-in page.
        app.registrations.record_failure(ip);
        return closed();
    }
    match app.db.nodes_created_since(until - REGISTER_WINDOW) {
        Ok(n) if n >= REGISTER_LIMIT => {
            return (StatusCode::FORBIDDEN, "this window has registered enough nodes").into_response()
        }
        Err(e) => return fail(e),
        Ok(_) => {}
    }

    // The name comes from a machine not yet vouched for: control characters would
    // break the panel's rows, and the length must be bounded. `chars()` rather
    // than bytes, so the cut falls on a character boundary.
    let name: String = name.trim().chars().filter(|c| !c.is_control()).take(64).collect();
    let name = if name.is_empty() { "unnamed".to_owned() } else { name };
    // Field defaults live in `Node`'s serde attributes and nowhere else.
    // `Node::default()` is a different set of values -- private, reset day 0 --
    // and a node registered here must match one added through the panel.
    let node = match serde_json::from_value::<Node>(json!({ "name": name })) {
        Ok(node) => node,
        Err(e) => return fail(e),
    };
    let token = random_token();
    const PAIRED: &str = "application/vnd.cmonitor.agent-registration+text";
    let wants_grant = headers.get(header::ACCEPT).is_some_and(|v| v == PAIRED);
    if wants_grant && crate::forwarded_proto(&headers) != Some("https") {
        return StatusCode::FORBIDDEN.into_response();
    }
    let credential = wants_grant.then(|| format!("cmu_{}", random_token()));
    let hash = credential.as_deref().map(crate::auth::sha256);
    match app.db.create_node_with(
        &node,
        &token,
        Some((&key, REGISTER_WINDOW, REGISTER_LIMIT, hash.as_deref())),
    ) {
        Ok(Some(id)) => {
            app.registrations.clear(ip);
            invalidate_snapshot(&app);
            if let Some(key) = credential {
                let grant = crate::maintenance::grant_file(
                    &crate::maintenance::server(&app, &headers),
                    id,
                    &token,
                    &key,
                );
                (
                    [(header::CACHE_CONTROL, "no-store"), (header::CONTENT_TYPE, PAIRED)],
                    format!("{token}\n{grant}\n"),
                )
                    .into_response()
            } else {
                ([(header::CACHE_CONTROL, "no-store")], token).into_response()
            }
        }
        Ok(None) => closed(),
        Err(e) => fail(e),
    }
}

/// Opens a registration window with a fresh key. Any previous key stops working
/// the moment this returns.
pub async fn open_register(_: Admin, State(app): State<Shared>, headers: HeaderMap) -> Response {
    if !provisioning_allowed(&app, &headers) {
        return (StatusCode::FORBIDDEN, PROVISIONING_DENIED).into_response();
    }
    let key = random_token();
    let until = (Utc::now().timestamp() + REGISTER_WINDOW).to_string();
    match app.db.set("register_key", &key).and_then(|()| app.db.set("register_until", &until)) {
        Ok(()) => Json(json!({"register_key": key, "register_until": until})).into_response(),
        Err(e) => fail(e),
    }
}

/// Closes the window early, before the hour elapses.
pub async fn close_register(_: Admin, State(app): State<Shared>) -> Response {
    match app.db.set("register_key", "").and_then(|()| app.db.set("register_until", "0")) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => fail(e),
    }
}

pub async fn update_node(
    _: Admin,
    State(app): State<Shared>,
    Path(id): Path<i64>,
    body: Result<Json<NodePatch>, JsonRejection>,
) -> Response {
    let Ok(Json(mut node)) = body else { return bad("invalid node") };
    if let Some(name) = &mut node.name {
        *name = name.trim().to_owned();
        if name.is_empty() {
            return bad("name is required");
        }
    }
    if let Some(tags) = &mut node.tags {
        if let Some(message) = normalize_tags(tags) {
            return bad(message);
        }
    }
    if let Some(website) = &mut node.website {
        if let Some(message) = normalize_website(website) {
            return bad(message);
        }
    }
    if let Some(region) = &mut node.country_override {
        *region = region.trim().to_ascii_uppercase();
        if !region.is_empty()
            && (region.len() != 2 || !NODE_REGION_CODES.split_ascii_whitespace().any(|code| code == region))
        {
            return bad("请选择有效的所属地区");
        }
    }
    if let Some(message) = crate::db::billing::validate(
        node.traffic_timezone.as_deref(),
        node.traffic_reset_time.as_deref(),
        node.traffic_base,
    ) {
        return bad(message);
    }
    if let Some(message) = node_limits(node.traffic_reset_day, node.price, node.traffic_limit) {
        return bad(message);
    }
    if let Some(p) = &node.traffic_correction {
        if [p.total_rx, p.total_tx, p.month_rx, p.month_tx].into_iter().flatten().any(|v| v < 0) {
            return bad("traffic must be non-negative");
        }
    }
    if let Some(Some(date)) = &node.expires_at {
        if date.parse::<chrono::NaiveDate>().is_err() {
            return bad("invalid expiry date");
        }
    }
    if node.permanent == Some(true) {
        node.expires_at = Some(None);
    } else if node.expires_at.as_ref().is_some_and(Option::is_some) {
        node.permanent = Some(false);
    }
    match app.db.update_node(id, &node) {
        Ok(true) => {
            invalidate_snapshot(&app);
            Json(json!({"ok": true})).into_response()
        }
        Ok(false) => no_such_node(),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
pub struct Renewal {
    expected_expiry: String,
}
pub async fn renew_node(
    _: Admin,
    State(app): State<Shared>,
    Path(id): Path<i64>,
    Json(body): Json<Renewal>,
) -> Response {
    match app.db.renew_node(id, &body.expected_expiry) {
        Ok(_) => {
            invalidate_snapshot(&app);
            Json(json!({"ok":true})).into_response()
        }
        Err(e) => bad(&e.to_string()),
    }
}
pub async fn renewals(_: Admin, State(app): State<Shared>, Path(id): Path<i64>) -> Response {
    match app.db.renewals(id) {
        Ok(history) => Json(json!({"history":history})).into_response(),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
pub struct NodeOrder {
    ids: Vec<i64>,
}

/// The list must name every node exactly once, checked inside the transaction
/// that renumbers rather than here: re-reading the node list first would only
/// race the write it guards.
pub async fn reorder_nodes(_: Admin, State(app): State<Shared>, Json(order): Json<NodeOrder>) -> Response {
    match app.db.reorder_nodes(&order.ids) {
        Ok(()) => {
            invalidate_snapshot(&app);
            Json(json!({"ok": true})).into_response()
        }
        // Every failure here indicates a malformed list from the caller.
        Err(e) => bad(&e.to_string()),
    }
}

pub async fn delete_node(_: Admin, State(app): State<Shared>, Path(id): Path<i64>) -> Response {
    match app.db.delete_node(id) {
        Ok(true) => {}
        Ok(false) => return no_such_node(),
        Err(e) => return fail(e),
    }
    // The token is checked only at the handshake, so deleting the row does not
    // end a connection already open on it; dropping the sender does. Without
    // this the agent would keep reporting under an id SQLite reassigns to the
    // next node created, which would then appear online on another node's
    // metrics. Dropped after the delete, so the reconnect that follows finds no
    // token to accept. The same reasoning applies in `reset_token` below.
    app.agents.write().unwrap_or_else(|e| e.into_inner()).remove(&id);
    app.terminals.disconnect_node(id);
    invalidate_snapshot(&app);
    Json(json!({"ok": true})).into_response()
}

fn token_response(token: String) -> Response {
    ([(header::CACHE_CONTROL, "private, no-store")], Json(json!({"token": token}))).into_response()
}

pub async fn install_token(
    _: Admin,
    State(app): State<Shared>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Response {
    if !provisioning_allowed(&app, &headers) {
        return (StatusCode::FORBIDDEN, PROVISIONING_DENIED).into_response();
    }
    match app.db.node_token(id) {
        Ok(Some(token)) => token_response(token),
        Ok(None) => no_such_node(),
        Err(e) => fail(e),
    }
}

/// Issues a fresh token, invalidating the old one immediately.
///
/// Always an explicit action: rotate a token believed to have leaked, then
/// reinstall the agent. Reading the install command does not pass through here.
pub async fn reset_token(_: Admin, State(app): State<Shared>, Path(id): Path<i64>) -> Response {
    let token = random_token();
    match app.db.reset_token(id, &token) {
        Ok(true) => {}
        Ok(false) => return no_such_node(),
        Err(e) => return fail(e),
    }
    // The token is checked only at the handshake, so a session opened with the
    // old one would continue reporting. Dropping the sender ends that loop; the
    // agent reconnects and is refused. Its own teardown leaves the entry
    // untouched, because the session tag no longer matches.
    app.agents.write().unwrap_or_else(|e| e.into_inner()).remove(&id);
    app.terminals.disconnect_node(id);
    // The node is now disconnected.
    invalidate_snapshot(&app);
    token_response(token)
}

pub async fn patch_traffic(
    _: Admin,
    State(app): State<Shared>,
    Path(id): Path<i64>,
    Json(p): Json<TrafficPatch>,
) -> Response {
    if [p.total_rx, p.total_tx, p.month_rx, p.month_tx].into_iter().flatten().any(|v| v < 0) {
        return bad("traffic must be non-negative");
    }
    match app.db.set_traffic(id, &p) {
        Ok(true) => {
            invalidate_snapshot(&app);
            Json(json!({"ok": true})).into_response()
        }
        Ok(false) => no_such_node(),
        Err(e) => fail(e),
    }
}

pub async fn ping_tasks(_: Admin, State(app): State<Shared>) -> Response {
    match app.db.ping_tasks() {
        Ok(tasks) => Json(json!({"tasks": tasks})).into_response(),
        Err(e) => fail(e),
    }
}

/// A probe target the agent can resolve: `host:port`, with an IPv6 literal
/// bracketed as a URL writes one.
///
/// A bare `contains(':')` admitted three forms that never connect: a bare IPv6
/// address, which is all colons; `:443` with no host; and `host:` with no port.
/// The agent's `lookup_host` errors on each, `tcp_ping` returns -1, and the chart
/// draws a probe at 100% loss indefinitely with nothing in any log identifying
/// the target as the cause.
fn valid_target(target: &str) -> bool {
    let (host, port) = match target.strip_prefix('[') {
        Some(rest) => match rest.split_once("]:") {
            Some(pair) => pair,
            None => return false,
        },
        // Unbracketed, so the last colon is the port separator; anything still
        // containing a colon is an IPv6 address that required brackets.
        None => match target.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (host, port),
            _ => return false,
        },
    };
    !host.is_empty() && port.parse::<u16>().is_ok_and(|p| p > 0)
}

pub async fn save_ping_task(_: Admin, State(app): State<Shared>, Json(mut task): Json<PingTask>) -> Response {
    // Trimmed into the stored value rather than a discarded copy: what reaches
    // the agent is `task.target`, and a trailing space from a paste passes
    // `valid_target` while `lookup_host` rejects the stored string outright,
    // leaving the probe reporting -1 indefinitely. The name is trimmed for the
    // same reason, as it travels to the public page as a chart label.
    task.name = task.name.trim().to_owned();
    task.target = task.target.trim().to_owned();
    if task.name.is_empty() || task.target.is_empty() {
        return bad("name and target are required");
    }
    // A TCP probe requires an explicit port; a bare host would silently never
    // connect.
    if !valid_target(&task.target) {
        return bad("target must be host:port, for example 1.1.1.1:443 or [2606:4700:4700::1111]:443");
    }
    // Refused rather than clamped, for the reason `setting_error` gives for
    // `retention_days`: the agent clamps this again on arrival, so an
    // out-of-range value never fails but silently becomes a different number
    // while the panel still displays what was entered. Below the floor that
    // number is 5 seconds, the fastest probe available, run by every node the
    // task is assigned to; the panel reaches 0 simply by having its interval
    // field cleared.
    if !(5..=3_600).contains(&task.interval) {
        return bad("interval must be from 5 to 3600 seconds");
    }
    match app.db.save_ping_task(&task) {
        Ok(id) => {
            agent_ws::push_ping_tasks(&app);
            Json(json!({"id": id})).into_response()
        }
        // Every failure here originates with the caller: a node id that does not
        // exist, or more probes on one node than the agent will run. The same
        // reasoning as `reorder_nodes`.
        Err(e) => bad(&e.to_string()),
    }
}

pub async fn delete_ping_task(_: Admin, State(app): State<Shared>, Path(id): Path<i64>) -> Response {
    match app.db.delete_ping_task(id) {
        Ok(()) => {
            agent_ws::push_ping_tasks(&app);
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => fail(e),
    }
}

/// Settings the panel may read. Secrets are deliberately excluded: the client can
/// set the GitHub secret but never read it back.
const READABLE_SETTINGS: &[&str] = &[
    "site_name",
    "public_page",
    "visitor_card",
    "preset_tag",
    "github_client_id",
    "github_allowed_users",
    "retention_days",
    "theme",
    "github_proxy",
];

// ---- the database itself ----

/// The largest single request the two upload routes accept, and the reason they
/// sit outside the router's 64 KiB body limit. It is twice the 4 MiB the panel
/// sends, so the chunk size remains the panel's concern alone and requires no
/// negotiated handshake.
///
/// **This, not the two ceilings below, is what a reverse proxy must pass.** A
/// backup of any size arrives 4 MiB at a time, so `client_max_body_size` no
/// longer tracks the size of the database.
pub const MAX_CHUNK: usize = 8 * 1024 * 1024;

/// Whole-file ceilings, one per route, checked against the declared `total` on
/// the first request rather than by counting bytes as they arrive, so an
/// oversized upload is refused before a byte is sent.
///
/// The backup ceiling is set where it is because restoring holds the connection
/// every read and write passes through: at the measured ~40 MB/s that is roughly
/// 6.5 seconds during which the panel and the public page also wait. Database
/// sizes reachable with a few hundred nodes sit two orders of magnitude below
/// it.
pub const MAX_RESTORE: u64 = 256 * 1024 * 1024;
pub const MAX_THEME: u64 = 32 * 1024 * 1024;

/// One request of an upload: `total` is the whole file, `offset` where this piece
/// belongs within it.
///
/// There is no upload id, session or server-side bookkeeping: the state of an
/// upload is the length of the file on disk. A piece continues an upload only if
/// it begins exactly where the last ended, `offset = 0` truncates whatever an
/// interrupted attempt left behind, and nothing is ever left to collect.
#[derive(Deserialize)]
pub struct Chunk {
    offset: u64,
    total: u64,
}

/// Appends one piece to `path`, returning the file's length afterwards; the
/// caller compares that against `total` to determine completion.
///
/// A piece lands whole or not at all -- a failure truncates back to where it
/// began -- so retrying one always aligns on the same offset.
///
/// ponytail: strictly sequential, one round trip per chunk. Concurrent pieces
/// would require pwrite, a commit step and a hash to prove there are no gaps,
/// and would save about a second on a 6.7 MB backup.
async fn receive(path: &str, chunk: &Chunk, max: u64, body: axum::body::Body) -> Result<u64, anyhow::Error> {
    if chunk.total == 0 || chunk.total > max {
        anyhow::bail!("文件必须在 1 字节到 {} MiB 之间", max / 1024 / 1024);
    }
    if chunk.offset > chunk.total {
        anyhow::bail!("分片位置越过了文件末尾");
    }

    let mut options = std::fs::OpenOptions::new();
    // Only the first piece may create the file, and it truncates: whatever an
    // interrupted upload left behind is overwritten rather than accumulated.
    if chunk.offset == 0 {
        options.write(true).create(true).truncate(true);
    } else {
        options.append(true);
    }
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            anyhow::bail!("这次上传已经不在了，请从头开始")
        }
        Err(e) => return Err(e.into()),
    };

    let already = file.metadata()?.len();
    if already != chunk.offset {
        anyhow::bail!("分片接不上：已经收到 {already} 字节，这一片却从 {} 开始", chunk.offset);
    }

    match append(&mut file, chunk, body).await {
        Ok(received) => Ok(chunk.offset + received),
        Err(e) => {
            // Undo a partially written piece so a retry aligns again.
            let _ = file.set_len(chunk.offset);
            Err(e)
        }
    }
}

/// Streams one request body onto the end of `file`. The byte count is checked
/// here as well as by the route's body limit: these are the only paths on the hub
/// that write a caller's bytes to disk, so they do not depend on a layer that
/// could be reordered away.
async fn append(
    file: &mut std::fs::File,
    chunk: &Chunk,
    body: axum::body::Body,
) -> Result<u64, anyhow::Error> {
    use std::io::Write;
    use std::pin::Pin;

    let mut stream = body.into_data_stream();
    let mut received = 0u64;
    while let Some(piece) =
        std::future::poll_fn(|cx| futures_core::Stream::poll_next(Pin::new(&mut stream), cx)).await
    {
        let piece = piece?;
        received += piece.len() as u64;
        if chunk.offset + received > chunk.total {
            anyhow::bail!("这一片超出了声明的文件大小");
        }
        file.write_all(&piece)?;
    }
    Ok(received)
}

/// A scratch file beside the database, so the copy lands on the same filesystem
/// the database has room on. The random component keeps two concurrent calls
/// apart, since `VACUUM INTO` refuses an existing file.
fn scratch_path(app: &App, kind: &str) -> String {
    format!("{}.{kind}-{}.tmp", app.db.file(), &random_token()[..16])
}

/// The data page's figures.
///
/// Counting large history tables can still take time. Keep the scan off the
/// runtime and on the separate WAL reader used by historical charts.
pub async fn db_stats(_: Admin, State(app): State<Shared>) -> Response {
    match tokio::task::spawn_blocking(move || {
        let mut stats = app.db.stats()?;
        stats["scheduled_backup"] = crate::backup::status(&app.db);
        Ok::<_, anyhow::Error>(stats)
    })
    .await
    {
        Ok(Ok(stats)) => Json(stats).into_response(),
        Ok(Err(e)) => fail(e),
        Err(e) => fail(anyhow::anyhow!(e)),
    }
}

/// Returns a compact copy of the whole database.
///
/// The copy is written beside the live file and then unlinked while still open,
/// so it exists only for the duration of this response: a client that
/// disconnects partway through leaves nothing behind, and nothing on disk
/// outlives the download.
pub async fn db_backup(_: Admin, State(app): State<Shared>) -> Response {
    let path = scratch_path(&app, "backup");
    // Off the runtime: this reads the entire database while holding the
    // connection the agents write through.
    let copied = {
        let (app, path) = (app.clone(), path.clone());
        tokio::task::spawn_blocking(move || app.db.backup_into(&path)).await
    };
    if let Err(e) = copied.map_err(|e| anyhow::anyhow!(e)).and_then(|r| r) {
        let _ = std::fs::remove_file(&path);
        return fail(e);
    }
    let opened = tokio::fs::File::open(&path).await;
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let _ = std::fs::remove_file(&path);
    match opened {
        Ok(file) => (
            [
                (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                (header::CONTENT_LENGTH, size.to_string()),
                // The entire credential store: no shared cache may retain a copy.
                (header::CACHE_CONTROL, "no-store".to_owned()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"monitor-{}.db\"", Local::now().format("%Y%m%d-%H%M%S")),
                ),
            ],
            axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(file)),
        )
            .into_response(),
        Err(e) => fail(e),
    }
}

/// Replaces the live database with an uploaded backup, one chunk per request.
///
/// The upload streams to a file beside the database and is validated in full
/// before a single page is copied; see `Db::check_backup`. Afterwards every
/// session in the restored file is dropped and the caller is issued a new one: a
/// backup carries the session rows it held when taken, and restoring it must not
/// revive logged-out sessions.
pub async fn db_restore(
    _: Admin,
    State(app): State<Shared>,
    Query(chunk): Query<Chunk>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    // New clients stage under an unpredictable operation id and apply separately.
    // The legacy fixed-path protocol remains compatible with existing clients.
    let operation = headers.get("x-cmonitor-restore-id").and_then(|h| h.to_str().ok());
    if operation.is_some_and(|id| !valid_operation(id)) {
        return bad("invalid restore id");
    }
    let path = operation
        .map(|id| format!("{}.upload-{id}", app.db.file()))
        .unwrap_or_else(|| format!("{}.upload", app.db.file()));
    let received = match receive(&path, &chunk, MAX_RESTORE, body).await {
        Ok(received) => received,
        Err(e) => return bad(&format!("{e:#}")),
    };
    if received < chunk.total {
        return Json(json!({"received": received})).into_response();
    }

    if let Some(id) = operation {
        if headers.contains_key("x-cmonitor-identity-preview") {
            let db = app.clone();
            return match tokio::task::spawn_blocking(move || db.db.restore_preview(&path)).await {
                Ok(Ok((ids, re_pair))) => {
                    Json(json!({"operation":id,"phase":"uploaded","unmatched":ids, "re_pair":re_pair}))
                        .into_response()
                }
                _ => bad("无法读取备份中的节点身份"),
            };
        }
        return Json(json!({"operation":id,"phase":"uploaded"})).into_response();
    }

    let Ok(_permit) = RESTORE_GATE.try_acquire() else {
        return (StatusCode::CONFLICT, "已有恢复正在执行").into_response();
    };

    // Moved off the upload name before a byte is read. Splicing costs an upload;
    // what it must not cost is the live database, which without this it could:
    // the other upload would continue appending through its own handle while
    // `check_backup` reads the file and the page copy follows, and SQLite cannot
    // observe a write it did not make. A file that passed every gate would then
    // be copied over in a different state. Afterwards the other upload's next
    // chunk finds nothing and is told to restart, which is the error it already
    // has for an upload that disappeared.
    //
    // ponytail: the rename itself is not covered by a test. What it changes is
    // which path is open during the read, and reaching that would require a
    // second upload landing inside the copy. What is verified afterwards is that
    // neither name is left behind, in
    // `a_finished_restore_leaves_no_scratch_file_behind`.
    let source = scratch_path(&app, "restoring");
    if let Err(e) = std::fs::rename(&path, &source) {
        let _ = std::fs::remove_file(&path);
        return bad(&format!("上传收齐了却取不到文件：{e}"));
    }

    let outcome = restore(&app, &source).await;
    // SQLite writes a -wal and a -shm beside any file it opens in WAL mode, and a
    // plain copy of a running hub's database is exactly that. They are removed
    // when the connection closes cleanly; these three lines cover the case where
    // it does not.
    for leftover in [source.clone(), format!("{source}-wal"), format!("{source}-shm")] {
        let _ = std::fs::remove_file(leftover);
    }
    match outcome {
        Ok(()) => {
            let cookie = match app.db.drop_all_sessions().and_then(|()| issue_session(&app, &headers)) {
                Ok(cookie) => cookie,
                Err(e) => return fail(e),
            };
            with_cookies(Json(json!({"ok": true})), [cookie])
        }
        Err(e) => bad(&format!("{e:#}")),
    }
}

/// The SQLite copy commits atomically, with old logins already removed. Retire
/// in-memory sessions immediately after commit, before any fallible cleanup.
fn apply_checked_backup(app: &App, source: &str) -> anyhow::Result<()> {
    app.db.restore_from(source)?;
    app.agents.write().unwrap_or_else(|e| e.into_inner()).clear();
    app.terminals.disconnect_all();
    invalidate_snapshot(app);
    Ok(())
}

async fn restore(app: &Shared, path: &str) -> Result<(), anyhow::Error> {
    // Both halves read the whole file, off the runtime: `PRAGMA integrity_check`
    // on a 256 MiB upload is not runtime work, and the copy that follows holds
    // the connection the agents write through.
    let (app, source) = (app.clone(), path.to_owned());
    tokio::task::spawn_blocking(move || {
        app.db.check_backup(&source)?;
        let safety = format!("{}.before-restore-{}.db", app.db.file(), &random_token()[..16]);
        app.db.backup_into(&safety)?;
        apply_checked_backup(&app, &source)
    })
    .await?
}

// A random operation id is a capability to read only this restore's phase. It never issues a session.
static RESTORE_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
fn valid_operation(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}
fn restore_run() -> &'static str {
    static RUN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    RUN.get_or_init(random_token)
}
fn restore_status_path(app: &App, id: &str) -> String {
    format!("{}.restore-{id}.json", app.db.file())
}
fn record_restore(app: &App, id: &str, phase: &str) -> anyhow::Result<()> {
    let path = restore_status_path(app, id);
    let temp = format!("{path}.tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    use std::io::Write;
    let mut file = options.open(&temp)?;
    file.write_all(serde_json::to_string(&json!({"phase":phase,"run":restore_run()}))?.as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(temp, path)?;
    Ok(())
}
pub async fn restore_status(State(app): State<Shared>, Path(id): Path<String>) -> Response {
    if !valid_operation(&id) {
        return bad("invalid restore id");
    }
    let value = std::fs::read(restore_status_path(&app, &id))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    match value {
        Some(value) => {
            let phase = value["phase"].as_str().unwrap_or("unknown");
            let phase = if matches!(phase, "validating" | "applying") && value["run"] != restore_run() {
                "interrupted"
            } else {
                phase
            };
            Json(json!({"phase":phase})).into_response()
        }
        None => (StatusCode::NOT_FOUND, "尚未确认恢复操作，请检查结果后重试").into_response(),
    }
}
pub async fn restore_cancel(_: Admin, State(app): State<Shared>, Path(id): Path<String>) -> Response {
    if !valid_operation(&id) {
        return bad("invalid restore id");
    }
    if std::path::Path::new(&restore_status_path(&app, &id)).exists() {
        return (StatusCode::CONFLICT, "恢复已提交，请查询结果").into_response();
    }
    match std::fs::remove_file(format!("{}.upload-{id}", app.db.file())) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => StatusCode::NO_CONTENT.into_response(),
        Err(e) => fail(e),
    }
}

/// Collect abandoned staged uploads after two days; intentional rollback copies are retained.
pub fn cleanup_restore_uploads(app: &App) -> anyhow::Result<()> {
    let file = std::path::PathBuf::from(app.db.file());
    let Some(name) = file.file_name().and_then(|n| n.to_str()) else { return Ok(()) };
    let prefix = format!("{name}.upload-");
    for entry in std::fs::read_dir(file.parent().unwrap_or(std::path::Path::new(".")))? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !entry.file_type()?.is_file() || !name.strip_prefix(&prefix).is_some_and(valid_operation) {
            continue;
        }
        if entry.metadata()?.modified()?.elapsed().is_ok_and(|age| age.as_secs() > 2 * 86400) {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

pub async fn restore_apply(_: Admin, State(app): State<Shared>, Path(id): Path<String>) -> Response {
    if !valid_operation(&id) {
        return bad("invalid restore id");
    }
    let Ok(permit) = RESTORE_GATE.try_acquire() else {
        return (StatusCode::CONFLICT, "已有恢复正在执行").into_response();
    };
    if std::path::Path::new(&restore_status_path(&app, &id)).exists() {
        return (StatusCode::CONFLICT, "该恢复已提交，请查询结果").into_response();
    }
    let upload = format!("{}.upload-{id}", app.db.file());
    let source = scratch_path(&app, "restoring");
    if let Err(e) = std::fs::rename(upload, &source) {
        return bad(&format!("上传文件不可用：{e}"));
    }
    if let Err(e) = record_restore(&app, &id, "validating") {
        let _ = std::fs::rename(&source, format!("{}.upload-{id}", app.db.file()));
        return fail(e);
    }
    tokio::spawn(async move {
        let worker = app.clone();
        let operation = id.clone();
        let cleanup = source.clone();
        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            worker.db.check_backup(&source)?;
            let safety = format!("{}.before-restore-{operation}.db", worker.db.file());
            worker.db.backup_into(&safety)?;
            record_restore(&worker, &operation, "applying")?;
            apply_checked_backup(&worker, &source)
        })
        .await;
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{cleanup}{suffix}"));
        }
        let phase = if matches!(result, Ok(Ok(()))) {
            "complete"
        } else {
            tracing::warn!("restore {id} failed: {result:?}");
            "failed"
        };
        if let Err(e) = record_restore(&app, &id, phase) {
            tracing::warn!("restore status write failed: {e:#}");
        }
        drop(permit);
    });
    (StatusCode::ACCEPTED, Json(json!({"phase":"validating"}))).into_response()
}

/// Drops history beyond the retention window and rebuilds the file around what
/// remains, which is the only way SQLite returns the space to the filesystem.
pub async fn db_vacuum(_: Admin, State(app): State<Shared>) -> Response {
    let keep = app.db.retention_days();
    let app = app.clone();
    // A rebuild of the whole file, holding the connection the agents write
    // through, so it belongs on a blocking thread.
    let done = tokio::task::spawn_blocking(move || {
        let pruned = app.db.prune(keep)?;
        app.db.vacuum().map(|freed| json!({"pruned": pruned, "freed": freed}))
    })
    .await;
    match done.map_err(|e| anyhow::anyhow!(e)).and_then(|r| r) {
        Ok(result) => Json(result).into_response(),
        Err(e) => fail(e),
    }
}

/// Installs an uploaded theme archive, one chunk per request.
///
/// The archive lands in the themes directory under a name `valid_short` rejects,
/// so a partial upload is invisible to both the theme list and the public page.
/// Installation is performed by `frontend::install`, which unpacks to a staging
/// directory and publishes with a rename: the switch is atomic, and the page is
/// never served from a partially written directory.
pub async fn upload_theme(
    _: Admin,
    State(app): State<Shared>,
    Query(chunk): Query<Chunk>,
    body: axum::body::Body,
) -> Response {
    let path = app.themes.join(".upload.tar.gz");
    let name = path.to_string_lossy().into_owned();
    let received = match receive(&name, &chunk, MAX_THEME, body).await {
        Ok(received) => received,
        Err(e) => return bad(&format!("{e:#}")),
    };
    if received < chunk.total {
        return Json(json!({"received": received})).into_response();
    }

    // Moved off the shared upload name for the same reason as the restore path: a
    // second upload landing on it could continue writing while this archive is
    // read, leaving the unpacker reading a file changed beneath it. Named so
    // `valid_short` still rejects it, keeping a partial archive out of the theme
    // list.
    let source = app.themes.join(format!(".installing-{}.tar.gz", &random_token()[..16]));
    if let Err(e) = std::fs::rename(&path, &source) {
        let _ = std::fs::remove_file(&path);
        return bad(&format!("上传收齐了却取不到文件：{e}"));
    }

    // Off the runtime: gunzip plus a few thousand small writes.
    let installed = {
        let (app, path) = (app.clone(), source.clone());
        tokio::task::spawn_blocking(move || {
            crate::frontend::install(&app.themes, std::fs::File::open(&path)?, None)
        })
        .await
    };
    let _ = std::fs::remove_file(&source);
    match installed.map_err(|e| anyhow::anyhow!(e)).and_then(|r| r) {
        Ok(theme) => Json(json!({"theme": theme})).into_response(),
        Err(e) => bad(&format!("{e:#}")),
    }
}

/// The asset a theme repository publishes, and the only name the hub fetches: the
/// same `theme.tar.gz` the upload button accepts.
const ARCHIVE: &str = "theme.tar.gz";

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    #[serde(default)]
    digest: Option<String>,
}

fn theme_digest(asset: &Asset) -> anyhow::Result<&str> {
    let digest = asset.digest.as_deref().and_then(|d| d.strip_prefix("sha256:"));
    digest
        .filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| anyhow::anyhow!("GitHub 未提供有效的主题 SHA-256，请核对来源后手动上传"))
}

async fn verified_theme(mut response: reqwest::Response, expected: &str) -> anyhow::Result<Vec<u8>> {
    use sha2::Digest;
    anyhow::ensure!(response.content_length().is_none_or(|size| size <= MAX_THEME), "主题包超过大小上限");
    let mut archive = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(archive.len() as u64 + chunk.len() as u64 <= MAX_THEME, "主题包超过大小上限");
        archive.extend_from_slice(&chunk);
    }
    anyhow::ensure!(
        hex::encode(sha2::Sha256::digest(&archive)).eq_ignore_ascii_case(expected),
        "主题 SHA-256 校验失败，已拒绝安装；请检查 GitHub 下载代理"
    );
    Ok(archive)
}

/// The `<owner>/<repo>` a theme's `url` names, where it names a GitHub repository
/// at all.
///
/// An allowlist rather than a filter. Every address the update path fetches is
/// constructed from these two strings, so nothing in a manifest can direct the
/// hub at a host it did not choose, which is why no private-address check is
/// needed here. The only host that is not github.com is the GitHub proxy in the
/// panel's settings, configured by the operator and already used by the agent
/// relay.
fn github_repo(url: &str) -> Option<(&str, &str)> {
    let (owner, rest) = url.strip_prefix("https://github.com/")?.split_once('/')?;
    // A link to a branch or a file is still a link to the repository.
    let repo = rest.split('/').next()?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    (path_segment(owner) && path_segment(repo)).then_some((owner, repo))
}

/// One URL path segment the hub will build a github.com address from: nothing
/// that opens a new segment, and nothing that escapes the current one.
fn path_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

/// Reinstalls one theme from the latest GitHub release of the repository its
/// manifest names.
///
/// The manifest supplies `<owner>/<repo>` and nothing more: the release is read
/// from api.github.com and the archive from github.com, both at addresses the hub
/// constructs itself, so no URL from the theme is ever followed. The installed
/// version is compared against the release tag first, which is all most
/// invocations do, making this also the check-for-updates action.
pub async fn update_theme(_: Admin, State(app): State<Shared>, Path(short): Path<String>) -> Response {
    match update(&app, &short).await {
        Ok((updated, version)) => Json(json!({"updated": updated, "version": version})).into_response(),
        Err(e) => bad(&format!("{e:#}")),
    }
}

async fn update(app: &App, short: &str) -> Result<(bool, String), anyhow::Error> {
    use anyhow::{bail, Context};

    let installed = crate::frontend::themes(app)?
        .into_iter()
        .find(|theme| theme.short == short)
        .context("没有这个主题")?;
    let (owner, repo) = github_repo(&installed.url)
        .context("这个主题的 url 不是 https://github.com/<owner>/<repo>，只能手动上传新包")?;

    // Unauthenticated: 60 requests per hour from this address, ample for a manual
    // action. GitHub returns 403 without a User-Agent.
    let release: Release = app
        .http
        .get(format!("https://api.github.com/repos/{owner}/{repo}/releases/latest"))
        .header(header::USER_AGENT, "monitor-hub")
        .send()
        .await?
        .error_for_status()
        .with_context(|| format!("读不到 {owner}/{repo} 的最新 release"))?
        .json()
        .await?;

    // Tags read `v1.2.3` while manifests carry `1.2.3`. Equal means up to date;
    // anything else is installed, including a deliberate downgrade, since the
    // release is what the author published.
    let tag = &release.tag_name;
    if tag.strip_prefix('v').unwrap_or(tag) == installed.version {
        return Ok((false, installed.version));
    }
    if !path_segment(tag) {
        bail!("release 的 tag {tag:?} 不能出现在下载地址里");
    }
    // Checked here rather than by downloading and reading a 404: the asset name is
    // the contract, and stating so is the entire error message.
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == ARCHIVE)
        .with_context(|| format!("release {tag} 里没有 {ARCHIVE}"))?;
    // The API is fetched directly; a download proxy cannot choose this digest.
    let expected = theme_digest(asset)?;

    // Through the panel's GitHub proxy when one is configured, the archive being
    // the part a blocked network cannot reach. The API call above is not proxied:
    // most proxies front only releases, and a hub that cannot read the tag still
    // has the upload path.
    let url =
        crate::proxied(app, format!("https://github.com/{owner}/{repo}/releases/download/{tag}/{ARCHIVE}"));
    let response =
        app.http.get(url).timeout(std::time::Duration::from_secs(120)).send().await?.error_for_status()?;
    let archive = verified_theme(response, expected).await?;

    // The same unpacking, validation and atomic replace an upload undergoes,
    // constrained to the theme it may replace. The built-in theme has no
    // directory until this runs: updating it writes one, which then serves in
    // place of the embedded copy until it is deleted.
    let (themes, short) = (app.themes.clone(), short.to_owned());
    let theme = tokio::task::spawn_blocking(move || {
        crate::frontend::install(&themes, std::io::Cursor::new(archive), Some(&short))
    })
    .await??;
    Ok((true, theme.version))
}

/// The thumbnail the theme list displays, where the theme provides one. A theme
/// without one returns 404, on which the panel hides the image, so nothing need
/// report whether a preview exists.
pub async fn theme_preview(_: Admin, State(app): State<Shared>, Path(short): Path<String>) -> Response {
    match crate::frontend::preview(&app.themes, &short) {
        // Not cached: reinstalling a theme under the same name also replaces the
        // image, and this is a panel-only request for a local file.
        Some(png) => {
            ([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "no-cache")], png).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Deletes an installed theme. Deleting the one in use is permitted: the public
/// page falls back to the built-in theme from the next request, the same path a
/// broken theme already takes, and leaving the setting intact means reinstalling
/// the theme restores it.
pub async fn delete_theme(_: Admin, State(app): State<Shared>, Path(short): Path<String>) -> Response {
    match crate::frontend::remove(&app.themes, &short) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => bad(&format!("{e:#}")),
    }
}

pub async fn themes(_: Admin, State(app): State<Shared>) -> Response {
    match crate::frontend::themes(&app) {
        Ok(themes) => Json(json!({"themes": themes})).into_response(),
        Err(e) => fail(e),
    }
}

/// Every live session, with the caller's own marked.
///
/// `id` is the stored SHA-256 of the session token rather than the token itself:
/// it identifies a row without being presentable as a cookie.
pub async fn sessions(_: Admin, State(app): State<Shared>, headers: HeaderMap) -> Response {
    let mine = current_session(&headers);
    match app.db.sessions() {
        Ok(rows) => Json(
            rows.into_iter()
                .map(|(hash, expires_at)| {
                    json!({
                        "current": mine.as_deref() == Some(hash.as_str()),
                        "created_at": issued_at(expires_at),
                        "id": hash,
                    })
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => fail(e),
    }
}

/// Deleting a row that no longer exists is not an error: two panels open on the
/// same list both achieve the requested sign-out.
pub async fn delete_session(_: Admin, State(app): State<Shared>, Path(id): Path<String>) -> Response {
    match app.db.drop_session(&id) {
        Ok(()) => {
            app.terminals.revoke_invalid(&app.db);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => fail(e),
    }
}

pub async fn settings(_: Admin, State(app): State<Shared>) -> Json<Value> {
    let mut out = serde_json::Map::new();
    for key in READABLE_SETTINGS {
        out.insert((*key).to_owned(), json!(app.db.get(key).unwrap_or_default()));
    }
    // The one readable key with a default that also rejects the empty string:
    // `setting_error` below refuses "" and `save_settings` writes nothing when any
    // key fails, so a hub where this was never set returned "" here and then
    // rejected the entire settings form, naming a field that was never edited.
    // `retention_days()` already holds the default `prune` and the data page read,
    // so it answers here as well.
    out.insert("retention_days".into(), json!(app.db.retention_days().to_string()));
    out.insert(
        "github_secret_set".into(),
        json!(app.db.get("github_client_secret").is_some_and(|v| !v.is_empty())),
    );
    // Read-only here. A window is opened and closed through its own route, so the
    // key is always one the hub generated, and `save_settings` continues to refuse
    // both names.
    for key in ["register_key", "register_until"] {
        out.insert(key.into(), json!(app.db.get(key).unwrap_or_default()));
    }
    if let Ok(config) = app.db.auth_config(&app.site) {
        out.insert("password_login".into(), json!(if config.password_enabled { "on" } else { "off" }));
        out.insert("github_ready".into(), json!(config.github_ready()));
        out.insert("github_verified".into(), json!(config.github_ready() && config.verified));
    }
    crate::notify::settings(&app, &mut out);
    Json(Value::Object(out))
}

/// Why one setting cannot be stored, or `None` when it can.
///
/// Separate from the write below because every key is validated before any is
/// written: changing the password drops every session, and a 400 raised
/// afterwards -- on a later key, in whatever order the map iterates -- carries no
/// Set-Cookie, signing the admin out of every device through a password change
/// the UI reported as rejected.
fn setting_error(app: &App, key: &str, value: &Value) -> Option<String> {
    // Settings are stored as text. A caller sending the natural JSON type --
    // `{"public_page": false}`, `{"retention_days": 7}` -- was formerly skipped by
    // a bare `continue`, so nothing was written while the response reported
    // success.
    let Some(value) = value.as_str() else { return Some(format!("{key} must be a string")) };
    match key {
        "theme" if !crate::frontend::selectable(app, value) => Some("theme is not installed".into()),
        // Housekeeping clamps whatever it reads, so an unparsable value would be
        // stored, echoed back, and silently mean 7 days indefinitely.
        "retention_days" if !value.parse::<i64>().is_ok_and(|d| (1..=3_650).contains(&d)) => {
            Some("retention days must be a number from 1 to 3650".into())
        }
        // The hub fetches this URL itself, so it must be one: a scheme it cannot
        // speak turns every agent download into a 502 that says nothing about the
        // setting responsible.
        //
        // https only. What returns from this host is the agent binary, which
        // `install.sh` writes to /opt/monitor and starts on every node provisioned
        // here; over http:// anyone on the path between the hub and the mirror
        // chooses that binary, while the node still sees a valid TLS connection to
        // the hub.
        "github_proxy" if !(value.is_empty() || value.starts_with("https://")) => {
            Some("GitHub proxy must start with https://: the agent binary is fetched through it and installed on every node".into())
        }
        "password_login" if !matches!(value, "on" | "off") => Some("password_login must be on or off".into()),
        "password_login" => None,
        "visitor_card" if !matches!(value, "on" | "off") => Some("visitor_card must be on or off".into()),
        "preset_tag" => normalize_preset_tags(value).err().map(str::to_owned),
        "admin_password" if value.len() < 12 => Some("password must be at least 12 characters".into()),
        "admin_password" => None,
        k if k.starts_with("notify_") => crate::notify::setting_error(k, value),
        k if READABLE_SETTINGS.contains(&k) || k == "github_client_secret" => None,
        _ => Some(format!("unknown setting: {key}")),
    }
}

// Keep the existing setting key so a single saved label survives this upgrade.
// Store one canonical delimiter; the panel also accepts pasted, multiline lists.
fn normalize_preset_tags(value: &str) -> Result<String, &'static str> {
    let mut tags = Vec::new();
    for tag in value.split([';', '；', '\n', '\r']).map(str::trim).filter(|s| !s.is_empty()) {
        if tag.chars().count() > 32 || tag.chars().any(char::is_control) {
            return Err("每个预设筛选标签最多 32 个字符，不能包含控制字符");
        }
        if !tags.contains(&tag) {
            tags.push(tag);
            if tags.len() > 12 {
                return Err("预设筛选标签最多设置 12 个，请减少后重试");
            }
        }
    }
    Ok(tags.join(";"))
}

pub async fn save_settings(
    _: Admin,
    State(app): State<Shared>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    let Some(map) = body.as_object_mut() else { return bad("expected an object") };
    for (key, value) in map.iter() {
        if let Some(message) = setting_error(&app, key, value) {
            return bad(&message);
        }
    }
    if let Some(Value::String(tag)) = map.get_mut("preset_tag") {
        *tag = normalize_preset_tags(tag).expect("preset tags were validated above");
    }
    if let Some(Value::String(chats)) = map.get_mut("notify_telegram_chat") {
        *chats =
            crate::notify::telegram_chats(chats).expect("Telegram chats were validated above").join("\n");
    }
    let password_hash = match map.get("admin_password").and_then(Value::as_str).map(hash_password).transpose()
    {
        Ok(hash) => hash,
        Err(e) => return fail(e),
    };
    let replacement = password_hash.as_ref().map(|_| random_token());
    let replacement_hash = replacement.as_ref().map(|token| crate::auth::sha256(token));
    let actor = current_session(&headers);
    if let Err(e) = app.db.save_settings_atomic(
        map,
        password_hash.as_deref(),
        &app.site,
        actor.as_deref(),
        replacement_hash.as_deref().map(|hash| (hash, crate::auth::session_expiry())),
    ) {
        return bad(&e.to_string());
    }
    app.terminals.revoke_invalid(&app.db);
    let active = replacement_hash.as_ref().or(actor.as_ref());
    let reauth = active.is_some_and(|hash| !app.db.session_valid(hash));
    let cookie = replacement
        .as_ref()
        .filter(|_| !reauth)
        .map(|token| crate::auth::session_cookie(&app, &headers, token))
        .unwrap_or_default();
    with_cookies(Json(json!({"ok": true, "reauth_required": reauth})), [cookie])
}

#[cfg(test)]
mod tests {
    mod snapshot_bench;

    use super::*;
    // Sessions remain hashed; only node tokens are stored in the clear.
    use crate::auth::sha256;
    use crate::db::Db;

    // The two restore integration tests share the process-wide restore permit.
    static RESTORE_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn domain_headers() -> HeaderMap {
        HeaderMap::from_iter([
            (header::HOST, "monitor.example.com".parse().unwrap()),
            (header::HeaderName::from_static("x-forwarded-proto"), "https".parse().unwrap()),
        ])
    }

    #[test]
    fn public_stream_capacity_is_shared_fairly_and_separate_from_admin() {
        let viewers: Vec<_> = (0..128)
            .map(|index| {
                let ip = std::net::Ipv4Addr::new(192, 0, 2, 1 + index / 24).into();
                (PUBLIC_STREAMS.try_acquire().unwrap(), PublicViewer::acquire(ip).unwrap())
            })
            .collect();
        assert!(PUBLIC_STREAMS.try_acquire().is_err());
        assert!(PublicViewer::acquire(std::net::Ipv4Addr::new(192, 0, 2, 1).into()).is_none());
        assert!(ADMIN_STREAMS.try_acquire().is_ok());
        drop(viewers);
        assert!(PUBLIC_STREAMS.try_acquire().is_ok());
        assert!(PublicViewer::acquire(std::net::Ipv4Addr::new(192, 0, 2, 1).into()).is_some());
    }

    fn app() -> App {
        App::for_test(Db::open(":memory:").unwrap())
    }

    #[tokio::test]
    async fn provisioning_requires_the_current_https_domain_entry() {
        let no_site = app();
        let mut state = app();
        state.site = "https://monitor.example.com".into();
        let app = std::sync::Arc::new(state);
        let good = domain_headers();
        assert!(provisioning_allowed(&app, &good));
        let mut plain = good.clone();
        plain.insert("x-forwarded-proto", "http".parse().unwrap());
        assert!(
            !provisioning_allowed(&app, &plain),
            "--site cannot override an explicitly plaintext request"
        );
        for host in ["127.0.0.1:9911", "[::1]:9911", "198.51.100.1", "2130706433", "localhost"] {
            let mut headers = good.clone();
            headers.insert(header::HOST, host.parse().unwrap());
            let node = serde_json::from_value(json!({"name":"blocked"})).unwrap();
            assert_eq!(
                create_node(Admin, State(app.clone()), headers.clone(), Ok(Json(node))).await.status(),
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                open_register(Admin, State(app.clone()), headers.clone()).await.status(),
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                agent_register(
                    State(app.clone()),
                    ConnectInfo("127.0.0.1:1".parse().unwrap()),
                    headers,
                    "blocked".into()
                )
                .await
                .status(),
                StatusCode::FORBIDDEN
            );
        }
        let mut headers = good.clone();
        headers.insert(header::ORIGIN, "http://127.0.0.1:9911".parse().unwrap());
        assert!(!provisioning_allowed(&app, &headers));
        assert!(app.db.nodes().unwrap().is_empty());
        assert!(app.db.get("register_key").is_none());
        headers = good;
        headers.remove("x-forwarded-proto");
        assert!(!provisioning_allowed(&no_site, &headers));
        for site in [
            "http://monitor.example.com",
            "https://198.51.100.1",
            "https://user@monitor.example.com",
            "https://monitor.example.com/path",
        ] {
            assert!(https_domain(site).is_none());
        }
    }

    /// Whatever this accepts is pushed to every assigned agent and passed directly
    /// to `lookup_host`. Forms it cannot resolve return -1 indefinitely, which the
    /// chart draws as a probe losing every packet, so the check must match what
    /// the error message claims.
    #[test]
    fn a_probe_target_must_be_something_the_agent_can_resolve() {
        // Each of these causes `lookup_host` to return an error, verified against
        // it: a bare IPv6 address is all colons, and the other two omit the half
        // the message requires.
        for bad in
            ["2606:4700:4700::1111", ":443", "example.com:", "1.1.1.1", "1.1.1.1:0", "[::1]:x", "[::1]"]
        {
            assert!(!valid_target(bad), "{bad}");
        }
        for good in ["1.1.1.1:443", "[2606:4700:4700::1111]:443", "example.com:80", "[::1]:1"] {
            assert!(valid_target(good), "{good}");
        }
    }

    /// The check above is meaningful only if it runs on the stored string: what
    /// reaches the agent is the stored value, and `lookup_host` rejects
    /// `"1.1.1.1:443 "` outright -- the permanent -1 `valid_target` exists to
    /// prevent, reachable through a check that passed.
    #[tokio::test]
    async fn a_probe_target_is_stored_as_the_string_that_was_checked() {
        let app = std::sync::Arc::new(app());
        let save = |name: &str, target: &str| {
            let task = PingTask {
                id: 0,
                name: name.to_owned(),
                target: target.to_owned(),
                interval: 60,
                nodes: vec![],
            };
            save_ping_task(Admin, State(app.clone()), Json(task))
        };
        assert_eq!(save(" 探测 ", "1.1.1.1:443 ").await.status(), StatusCode::OK);
        let stored = &app.db.ping_tasks().unwrap()[0];
        assert_eq!(stored.target, "1.1.1.1:443", "the agent gets this string, not the one that was checked");
        assert_eq!(stored.name, "探测", "and it labels an anonymous chart");
        // Trimming must not turn a blank entry into a saved row.
        assert_eq!(save("   ", "   ").await.status(), StatusCode::BAD_REQUEST);
        assert_eq!(app.db.ping_tasks().unwrap().len(), 1);
    }

    /// The same rule as `retention_days`, applied to the other value this hub
    /// clamps downstream: an out-of-range value must fail, or it silently becomes
    /// a different one. Below the floor that value is 5 seconds, the fastest probe
    /// available, and the panel reaches 0 simply by clearing its interval field,
    /// since `Number("")` is 0.
    #[tokio::test]
    async fn a_probe_interval_out_of_range_is_refused_rather_than_clamped() {
        let app = std::sync::Arc::new(app());
        let save = |interval| {
            let task = PingTask {
                id: 0,
                name: "probe".into(),
                target: "1.1.1.1:443".into(),
                interval,
                nodes: vec![],
            };
            save_ping_task(Admin, State(app.clone()), Json(task))
        };
        for refused in [0, -1, 4, 3_601, i64::MAX] {
            assert_eq!(save(refused).await.status(), StatusCode::BAD_REQUEST, "{refused}");
        }
        assert!(app.db.ping_tasks().unwrap().is_empty(), "a refused interval must not store a probe");

        // Both ends of the range still save, storing exactly what was sent.
        for ok in [5, 60, 3_600] {
            assert_eq!(save(ok).await.status(), StatusCode::OK, "{ok}");
        }
        let stored: Vec<i64> = app.db.ping_tasks().unwrap().iter().map(|t| t.interval).collect();
        assert_eq!(stored, vec![5, 60, 3_600]);
    }

    /// The update path follows a manifest's `url` to build a download address, so
    /// what counts as a GitHub repository constitutes the entire trust boundary:
    /// whatever this accepts, the hub will fetch.
    #[test]
    fn only_a_github_repository_url_can_name_a_release_to_download() {
        assert_eq!(github_repo("https://github.com/ClaraCora/Cmonitor"), Some(("ClaraCora", "Cmonitor")));
        // A link to the repository, in whatever form the author wrote it.
        assert_eq!(github_repo("https://github.com/a/b.git"), Some(("a", "b")));
        assert_eq!(github_repo("https://github.com/a/b/tree/main"), Some(("a", "b")));
        assert_eq!(github_repo("https://github.com/a/b/"), Some(("a", "b")));

        for hostile in [
            "",
            // Not github.com, however much of it appears in the string.
            "http://github.com/a/b",
            "https://github.com.evil.test/a/b",
            "https://github.com@evil.test/a/b",
            "https://evil.test/https://github.com/a/b",
            // On github.com, but naming no repository to fetch from.
            "https://github.com/a",
            "https://github.com//b",
            "https://github.com/../../etc/passwd",
            "https://github.com/a/..",
            // Anything that could open a segment of its own in the URL built from
            // it, whether encoded, queried or fragmented.
            "https://github.com/a/b%2f..%2fc",
            "https://github.com/a/b?x=1",
            "https://github.com/a b",
        ] {
            assert_eq!(github_repo(hostile), None, "{hostile} must not name a download");
        }

        // The release tag also lands in that URL, arriving from the API rather
        // than the manifest.
        assert!(path_segment("v0.1.15") && path_segment("2024.1"));
        assert!(!path_segment("release/1.0") && !path_segment("..") && !path_segment(""));
    }

    /// The entire chunked-upload protocol: an upload is only ever as long as what
    /// has landed, so a piece continues it, restarts it, or is refused.
    #[tokio::test]
    async fn a_chunk_continues_an_upload_only_where_the_last_one_ended() {
        let path = std::env::temp_dir().join(format!("monitor-chunk-{}", std::process::id()));
        let path = path.to_str().unwrap();
        let piece = |offset, total| Chunk { offset, total };
        let body = |bytes: &'static [u8]| axum::body::Body::from(bytes);

        // Two pieces in order, with the length indicating where the next begins.
        assert_eq!(receive(path, &piece(0, 6), 1024, body(b"abc")).await.unwrap(), 3);
        assert_eq!(receive(path, &piece(3, 6), 1024, body(b"def")).await.unwrap(), 6);
        assert_eq!(std::fs::read(path).unwrap(), b"abcdef");

        // A gap, a rewind and an overshoot all produce the same refusal.
        assert!(receive(path, &piece(9, 12), 1024, body(b"xyz")).await.is_err());
        assert!(receive(path, &piece(3, 12), 1024, body(b"xyz")).await.is_err());
        assert!(receive(path, &piece(6, 7), 1024, body(b"toolong")).await.is_err());
        // None of them modified the file, so the upload can continue.
        assert_eq!(std::fs::metadata(path).unwrap().len(), 6);

        // The ceiling is checked against the declared total, before any bytes
        // arrive.
        assert!(receive(path, &piece(0, 4096), 1024, body(b"a")).await.is_err());
        assert!(receive(path, &piece(0, 0), 1024, body(b"")).await.is_err());

        // Starting over truncates whatever an interrupted attempt left behind.
        assert_eq!(receive(path, &piece(0, 2), 1024, body(b"hi")).await.unwrap(), 2);
        assert_eq!(std::fs::read(path).unwrap(), b"hi");
        std::fs::remove_file(path).unwrap();
    }

    /// Both scratch names a restore uses sit beside the live database, and one left
    /// behind is what the next upload fails on: `receive` refuses a first chunk
    /// that does not align with an existing file.
    ///
    /// This does not cover the rename in `db_restore`, which changes which path is
    /// open during the copy and would require a second upload landing inside it.
    /// It covers the part that outlives the request, which is what a later edit
    /// could silently drop.
    #[tokio::test]
    async fn a_finished_restore_leaves_no_scratch_file_behind() {
        let _restore = RESTORE_TESTS.lock().await;
        let dir = std::env::temp_dir().join(format!("monitor-restore-{}", &random_token()[..16]));
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.db").to_string_lossy().into_owned();
        let app = std::sync::Arc::new(App::for_test(Db::open(&live).unwrap()));
        node(&app, "kept", true);

        // What a restore actually receives: a backup of a hub database.
        let copy = format!("{live}.copy");
        app.db.backup_into(&copy).unwrap();
        let bytes = std::fs::read(&copy).unwrap();
        std::fs::remove_file(&copy).unwrap();

        let done = db_restore(
            Admin,
            State(app.clone()),
            Query(Chunk { offset: 0, total: bytes.len() as u64 }),
            HeaderMap::new(),
            axum::body::Body::from(bytes),
        )
        .await;
        assert_eq!(done.status(), StatusCode::OK);
        assert_eq!(app.db.nodes().unwrap().len(), 1, "the backup went in");

        // Temporary files are removed; the intentional rollback copy remains.
        let left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .filter(|name| !matches!(name.as_str(), "live.db" | "live.db-wal" | "live.db-shm"))
            .collect();
        assert_eq!(left.len(), 1, "left beside the database: {left:?}");
        assert!(left[0].starts_with("live.db.before-restore-") && left[0].ends_with(".db"));
        app.db.check_backup(&dir.join(&left[0]).to_string_lossy()).unwrap();
        drop(app);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    async fn wait_restore(app: &Shared, id: &str, expected: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let status = restore_status(State(app.clone()), Path(id.into())).await;
                let bytes = axum::body::to_bytes(status.into_body(), 1024).await.unwrap();
                let result: Value = serde_json::from_slice(&bytes).unwrap();
                if matches!(result["phase"].as_str(), Some("complete" | "failed")) {
                    assert_eq!(result["phase"], expected);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("restore did not finish");
    }

    #[tokio::test]
    async fn staged_restore_never_applies_until_commit_and_exposes_a_durable_result() {
        let _restore = RESTORE_TESTS.lock().await;
        let dir = std::env::temp_dir().join(format!("monitor-staged-{}", random_token()));
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.db").to_string_lossy().into_owned();
        let app = std::sync::Arc::new(App::for_test(Db::open(&live).unwrap()));
        let before = node(&app, "before", true);
        app.db.create_session("revoked-from-backup", chrono::Utc::now().timestamp() + 3600).unwrap();
        let copy = dir.join("copy.db").to_string_lossy().into_owned();
        app.db.backup_into(&copy).unwrap();
        node(&app, "after", true);
        let mut agent = connect(&app, before, json!({}));
        let terminal = app.terminals.connect_for_restore_test(before, "revoked-from-backup");
        // Neither validation nor a safety-copy failure commits the staged database.
        for valid in [false, true] {
            let failed_id = &random_token()[..32];
            let upload = format!("{live}.upload-{failed_id}");
            if valid {
                std::fs::copy(&copy, &upload).unwrap();
                std::fs::create_dir(format!("{live}.before-restore-{failed_id}.db")).unwrap();
            } else {
                std::fs::write(upload, b"invalid backup").unwrap();
            }
            assert_eq!(
                restore_apply(Admin, State(app.clone()), Path(failed_id.into())).await.status(),
                StatusCode::ACCEPTED
            );
            wait_restore(&app, failed_id, "failed").await;
            assert_eq!(app.db.nodes().unwrap().len(), 2);
            assert!(app.db.session_valid("revoked-from-backup"));
            assert!(!terminal.has_changed().unwrap());
            assert_eq!(agent.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty));
        }
        let bytes = std::fs::read(&copy).unwrap();
        let id = &random_token()[..32];
        let mut headers = HeaderMap::new();
        headers.insert("x-cmonitor-restore-id", id.parse().unwrap());
        let uploaded = db_restore(
            Admin,
            State(app.clone()),
            Query(Chunk { offset: 0, total: bytes.len() as u64 }),
            headers,
            axum::body::Body::from(bytes),
        )
        .await;
        assert_eq!(uploaded.status(), StatusCode::OK);
        assert_eq!(app.db.nodes().unwrap().len(), 2, "upload alone cannot replace data");
        let applied = restore_apply(Admin, State(app.clone()), Path(id.to_string())).await;
        assert_eq!(applied.status(), StatusCode::ACCEPTED);
        wait_restore(&app, id, "complete").await;
        assert!(terminal.has_changed().is_err());
        assert!(agent.recv().await.is_none());
        assert_eq!(app.db.nodes().unwrap().len(), 1);
        assert!(!app.db.session_valid("revoked-from-backup"));
        assert!(std::path::Path::new(&format!("{live}.before-restore-{id}.db")).is_file());
        assert_eq!(
            restore_apply(Admin, State(app.clone()), Path(id.to_string())).await.status(),
            StatusCode::CONFLICT
        );
        drop(app);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A connected agent holding one report. The receiver is returned because
    /// dropping it closes the channel, which is the signal `reset_token` is tested
    /// for.
    fn connect(app: &App, id: i64, metrics: Value) -> tokio::sync::mpsc::Receiver<String> {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let mut agent = crate::agent_ws::Agent::new(7, tx);
        agent.metrics = metrics;
        agent.last_seen = Utc::now().timestamp();
        app.agents.write().unwrap().insert(id, agent);
        rx
    }

    /// A probe assigned to `nodes`. The window query draws only a node's current
    /// assignments, so a fixture holding ping records requires one.
    fn task(app: &App, nodes: Vec<i64>) -> i64 {
        app.db
            .save_ping_task(&PingTask {
                id: 0,
                name: "probe".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes,
            })
            .unwrap()
    }

    fn node(app: &App, name: &str, public: bool) -> i64 {
        app.db
            .create_node(
                &Node { name: name.into(), public, remark: "secret note".into(), ..Default::default() },
                &format!("token-of-{name}"),
            )
            .unwrap()
    }

    /// A chart request costs roughly the same whatever it spans. This path
    /// requires no session, so an unbounded window would be megabytes of JSON any
    /// caller could have the hub build on the connection the agents report
    /// through.
    #[test]
    fn a_history_window_costs_the_same_however_wide_it_is() {
        let app = app();
        let id = node(&app, "n", true);
        let now = Utc::now().timestamp();
        // A month of history at the rate the hub writes it. Two probes, because
        // the budget is per series and a single-probe fixture would conceal that.
        const PROBES: i64 = 2;
        for _ in 0..PROBES {
            task(&app, vec![id]);
        }
        for i in 0..30 * 1440 {
            app.db.insert_metric(id, now - i * 60, &json!({"cpu": 1.0})).unwrap();
            for task in 1..=PROBES {
                app.db.insert_ping(id, task, now - i * 20, 42).unwrap();
            }
        }

        // Including windows that do not divide evenly, which are where a step
        // rounded the wrong way overruns.
        for hours in [1, 6, 13, 23, 24, 168, 2_160] {
            let step = sample_step(hours, None);
            let since = now - hours * 3_600;
            let metrics = app.db.metrics(id, since, step).unwrap();
            let ping = app.db.ping_records(id, since, step).unwrap().ping;
            // Against the budget itself rather than whatever the step produced:
            // derived from the step, this would only demonstrate that division
            // works. One bucket of slack, as the window rarely divides evenly.
            let cap = 1_441;
            assert!(metrics.len() <= cap, "{hours}h returned {} metric rows", metrics.len());
            assert!(
                ping.len() <= cap * PROBES as usize,
                "{hours}h returned {} ping rows for {PROBES} probes",
                ping.len()
            );
            // Thinned, but neither empty nor reaching outside the window.
            assert!(!metrics.is_empty() && !ping.is_empty(), "{hours}h returned nothing");
            // A bucket the window opens partway through begins before it.
            assert!(
                metrics.iter().all(|m| m["ts"].as_i64().unwrap() >= since - step),
                "{hours}h reached back too far"
            );
        }
        // The widest window costs no more than a narrow one: unthinned, a month of
        // history is 43,200 rows.
        assert!(app.db.metrics(id, now - 2_160 * 3_600, sample_step(2_160, None)).unwrap().len() <= 1_441);

        // A day returns every minute it holds: thinning exists only for what the
        // screen cannot draw.
        assert_eq!(sample_step(24, Some(2_000)), 60, "a day of minutes fits under the ceiling");
        assert_eq!(sample_step(6, Some(2_000)), 60, "and so does six hours");

        // A caller may request less than the budget, never more: the ceiling
        // belongs to the hub, since this path takes no credentials.
        assert!(sample_step(24, Some(390)) > sample_step(24, None));
        assert_eq!(sample_step(24, Some(100_000)), sample_step(24, None));
        assert_eq!(sample_step(24, Some(0)), sample_step(24, Some(60)));

        // Requesting one half leaves the other empty rather than sending it: on
        // the day window that half was two thirds of the response.
        let series = |q: &str| serde_urlencoded::from_str::<Window>(q).unwrap().series;
        assert_eq!(series("hours=24&series=ping").as_deref(), Some("ping"));
        assert!(series("hours=24").is_none(), "no series means both, which is what curl gets");
    }

    /// What a thinned bucket may return. Keeping one row and discarding the rest
    /// made the seven-day chart integrate to twice the traffic the minutes hold,
    /// and drew a probe losing half its packets as an unbroken line.
    #[test]
    fn a_thinned_bucket_answers_with_its_mean_and_says_what_it_lost() {
        let app = app();
        let id = node(&app, "n", true);
        // Anchored on a bucket boundary, one whole bucket in the past. Anchored on
        // `now`, the rows would straddle the boundary depending on the second the
        // suite runs at.
        let base = Utc::now().timestamp() / 120 * 120 - 120;
        // One bucket: a quiet minute and a busy one, then a probe that answered
        // once and timed out three times.
        app.db.insert_metric(id, base + 10, &json!({"cpu": 0.0, "net_rx": 0})).unwrap();
        app.db.insert_metric(id, base + 70, &json!({"cpu": 40.0, "net_rx": 1_000})).unwrap();
        for _ in 0..3 {
            task(&app, vec![id]);
        }
        for (i, latency) in [30, -1, -1, -1].into_iter().enumerate() {
            app.db.insert_ping(id, 1, base + 10 + i as i64 * 20, latency).unwrap();
        }
        // A second probe that never answered, and a third that answered cleanly.
        app.db.insert_ping(id, 2, base + 10, -1).unwrap();
        app.db.insert_ping(id, 3, base + 10, 12).unwrap();

        let m = &app.db.metrics(id, base, 120).unwrap()[0];
        assert_eq!(m["cpu"], 20.0, "the bucket is its mean, not one row of it");
        assert_eq!(m["net_rx"], 500);
        assert_eq!(m["ts"], base, "stamped with the bucket, so every series shares a grid");

        // Keyed by task rather than index: the rows share a timestamp, so
        // `ORDER BY ts` leaves their order to SQLite.
        let PingHistory { ping: rows, loss: window_loss, .. } = app.db.ping_records(id, base, 120).unwrap();
        let rows: Vec<Value> = rows.into_iter().map(|r| serde_json::to_value(r).unwrap()).collect();
        let probe = |task: i64| {
            rows.iter().find(|r| r["task_id"] == task).unwrap_or_else(|| panic!("no probe {task}"))
        };
        assert_eq!(probe(1)["latency"], 30, "the median of what answered, not of the timeouts");
        assert_eq!(probe(1)["loss"], 75);
        assert_eq!(probe(2)["latency"], json!(null), "a bucket that was all timeout has no latency");
        assert_eq!(probe(2)["loss"], 100);
        // One answer, so there is nothing for a band to span.
        assert!(probe(1).get("band").is_none(), "{:?}", probe(1));
        // A clean bucket carries no loss key, which is why the percentage rounds
        // up: the key's absence denotes no loss, so no loss must be the only way
        // to produce it.
        assert!(probe(3).get("loss").is_none(), "{:?}", probe(3));
        // Each probe has one bucket here, so the window and bucket figures agree
        // -- precisely the fixture shape that concealed the difference between
        // them. The test below separates the two.
        assert_eq!(window_loss["2"], 100.0);
        assert!(window_loss.get("3").is_none(), "a probe that lost nothing is left out");

        // One timeout in a bucket too large for it to reach a whole percent:
        // truncating would report the same as a clean bucket.
        let wide = node(&app, "wide", true);
        let wide_probe = task(&app, vec![wide]);
        let wide_base = base / 180 * 180;
        for i in 0..180 {
            app.db.insert_ping(wide, wide_probe, wide_base + i, if i == 0 { -1 } else { 20 }).unwrap();
        }
        let rows = app.db.ping_records(wide, wide_base, 180).unwrap().ping;
        assert_eq!(rows.len(), 1, "the fixture has to be one bucket for this to mean anything");
        let row = serde_json::to_value(&rows[0]).unwrap();
        assert_eq!(row["loss"], 1, "a bucket that lost one of 180 has not lost none");

        // What the band conveys: the median reading and the two extremes the
        // bucket reached. Drawing 20 alone would render a 40 ms swing as a flat
        // point.
        let jitter = node(&app, "jitter", true);
        let jitter_probe = task(&app, vec![jitter]);
        for (i, latency) in [10, 20, 50, 20, 20].into_iter().enumerate() {
            app.db.insert_ping(jitter, jitter_probe, wide_base + i as i64, latency).unwrap();
        }
        let row =
            serde_json::to_value(&app.db.ping_records(jitter, wide_base, 180).unwrap().ping[0]).unwrap();
        assert_eq!(row["latency"], 20, "the middle answer, not the mean of 24");
        assert_eq!(row["band"], json!([10, 50]));

        // An even count has no single middle value, so it is the mean of the two
        // straddling it. Every neighbouring pair differs, so selecting one rank
        // either way would yield 20 or 30 rather than 25.
        let even = node(&app, "even", true);
        let even_probe = task(&app, vec![even]);
        for (i, latency) in [40, 10, 30, 20].into_iter().enumerate() {
            app.db.insert_ping(even, even_probe, wide_base + i as i64, latency).unwrap();
        }
        assert_eq!(app.db.ping_records(even, wide_base, 180).unwrap().ping[0].latency, Some(25));
    }

    /// What a window lost is the proportion of its samples lost, and only the hub
    /// can determine it: `close_bucket` divides within each bucket and keeps the
    /// quotient, so the denominators are gone by the time a reader sees the rows.
    /// Averaging the bucket percentages would weight a bucket holding one sample
    /// equally with one holding twelve, and unequal buckets are the ordinary case
    /// rather than an edge one. The window's first and last are partial by
    /// construction, and a probe that starts, stops, loses its node or skips a
    /// round on a slow resolver produces more.
    #[test]
    fn a_probe_reports_the_share_of_the_window_it_lost_not_the_mean_of_its_buckets() {
        let app = app();
        let id = node(&app, "n", true);
        let probe = task(&app, vec![id]);
        let base = Utc::now().timestamp() / 60 * 60 - 120;
        // A full minute at five seconds per round with no loss, then a minute
        // holding one sample, which was lost, before the probe stopped.
        for i in 0..12 {
            app.db.insert_ping(id, probe, base + i * 5, 20).unwrap();
        }
        app.db.insert_ping(id, probe, base + 60, -1).unwrap();

        let PingHistory { ping: rows, loss, .. } = app.db.ping_records(id, base, 60).unwrap();
        let per_bucket: Vec<i64> = rows.iter().map(|r| r.loss.unwrap_or(0)).collect();
        assert_eq!(per_bucket, vec![0, 100], "the buckets are right about themselves");

        // Their mean is 50%, while one round of thirteen did not answer.
        let window = loss.get(&probe.to_string()).and_then(|v| v.as_f64()).expect("this probe lost one");
        assert!((window - 100.0 / 13.0).abs() < 1e-9, "{window}");
        assert!(window < 8.0, "the window lost {window}%, not the 50% its buckets average to");
    }

    #[test]
    fn bulk_snapshot_preserves_terminal_policy_and_per_node_probe_order() {
        let app = app();
        let normal = node(&app, "default", true);
        let disabled = node(&app, "disabled", true);
        let offline = node(&app, "offline-only", true);
        app.db.set(&format!("terminal_node_{disabled}"), "off").unwrap();
        app.db.set(&format!("terminal_node_{offline}"), "on").unwrap();
        crate::maintenance::observe_http(&app.db, offline).unwrap();
        let _held = connect(&app, offline, Value::Null);
        app.agents.write().unwrap().get_mut(&offline).unwrap().terminal_enabled = true;
        let shared = task(&app, vec![disabled, normal]);
        let only_normal = task(&app, vec![normal]);
        let unassigned = task(&app, vec![]);
        assert!(app.db.ping_tasks().unwrap().iter().any(|t| t.id == unassigned && t.nodes.is_empty()));

        let views = visible_nodes(&app, Audience::Admin).unwrap();
        assert_eq!(views[0]["terminal_enabled"], true);
        assert_eq!(views[1]["terminal_enabled"], false);
        assert_eq!(views[1]["offline_only"], false);
        assert_eq!(views[2]["offline_only"], true);
        assert_eq!(views[2]["terminal_enabled"], false);
        assert_eq!(views[2]["terminal_capable"], false);
        assert_eq!(views[2]["terminal_reason"], "plaintext");
        let tasks = |v: &Value| -> Vec<i64> {
            v["pings"].as_array().unwrap().iter().map(|p| p["id"].as_i64().unwrap()).collect()
        };
        assert_eq!(tasks(&views[0]), vec![shared, only_normal]);
        assert_eq!(tasks(&views[1]), vec![shared]);
        assert!(tasks(&views[2]).is_empty());
        for view in visible_nodes(&app, Audience::Public).unwrap() {
            for field in ["offline_only", "terminal_enabled", "terminal_capable", "terminal_reason"] {
                assert!(view.get(field).is_none());
            }
        }
    }

    #[test]
    fn the_public_view_hides_private_nodes_and_sensitive_fields() {
        let app = app();
        let open = node(&app, "open", true);
        node(&app, "hidden", false);
        app.db.save_facts(open, &json!({"hostname": "vps-1"}), "198.51.100.9").unwrap();
        app.db
            .update_node(
                open,
                &NodePatch {
                    tags: Some("二网精品;1Gbps<green>".into()),
                    website: Some("https://provider.example/".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let probe = task(&app, vec![open]);

        // A live report, so the public view has metrics to strip. `hostname` is
        // what a node token in the wrong hands can insert, and what the agent
        // repository could add to the contract.
        let _held = connect(
            &app,
            open,
            json!({"boot_id": "abc", "net_rx_total": 134_000_000_000i64, "cpu": 1.0,
                   "hostname": "db-prod-01", "ip": "203.0.113.7"}),
        );
        app.agents
            .write()
            .unwrap()
            .get_mut(&open)
            .unwrap()
            .pings
            .insert(probe, crate::agent_ws::PingReading::new(7, Utc::now().timestamp()));

        let public = visible_nodes(&app, Audience::Public).unwrap();
        assert_eq!(public.len(), 1, "a node marked private must not be listed");
        assert_eq!(public[0]["name"], "open");
        assert_eq!(public[0]["tags"], "二网精品;1Gbps<green>");
        assert_eq!(public[0]["pings"][0]["name"], "probe");
        assert_eq!(public[0]["pings"][0]["latency"], 7);
        assert_eq!(public[0]["pings"][0]["samples"], json!([7]));
        // Disclosing the token would let any visitor impersonate the node.
        for hidden in ["ip", "remark", "hostname", "token", "website"] {
            assert!(public[0].get(hidden).is_none(), "{hidden} must not be public");
        }
        assert!(
            !serde_json::to_string(&public).unwrap().contains("token-of-open"),
            "no node's token may appear anywhere in a public payload"
        );
        // Raw kernel counters would disclose the machine's lifetime traffic, and
        // anything the contract does not name is not published at all, the report
        // coming from a machine holding one node's token.
        for hidden in ["boot_id", "net_rx_total", "net_tx_total", "hostname", "ip"] {
            assert!(public[0]["metrics"].get(hidden).is_none(), "{hidden} must not be public");
        }
        assert_eq!(public[0]["metrics"]["cpu"], 1.0, "the rest of the report still goes out");

        let admin = visible_nodes(&app, Audience::Admin).unwrap();
        assert_eq!(admin.len(), 2);
        assert_eq!(admin[0]["ip"], "198.51.100.9");
        assert_eq!(admin[0]["remark"], "secret note");
        assert_eq!(admin[0]["website"], "https://provider.example/");
    }

    #[tokio::test]
    async fn a_manual_region_survives_new_ip_lookups_and_can_be_cleared() {
        let app = std::sync::Arc::new(app());
        let id = node(&app, "region", true);
        let patch = |value: Value| {
            update_node(
                Admin,
                State(app.clone()),
                Path(id),
                Ok(Json(serde_json::from_value::<NodePatch>(value).unwrap())),
            )
        };
        let read = |audience| {
            let data: Value = serde_json::from_str(&live_snapshot(&app, audience).unwrap()).unwrap();
            data["nodes"][0].clone()
        };
        app.db.save_facts(id, &json!({}), "198.51.100.9").unwrap();
        app.db.set_country(id, "GB", "198.51.100.9").unwrap();
        assert_eq!(read(Audience::Public)["country"], "GB");
        assert_eq!(patch(json!({"country_override":" hk "})).await.status(), StatusCode::OK);
        let public = read(Audience::Public);
        assert_eq!(public["country"], "HK");
        assert!(!public.as_object().unwrap().contains_key("country_override"));
        assert!(!public.as_object().unwrap().contains_key("country_detected"));
        let editor = read(Audience::Inventory);
        assert_eq!(editor["country_override"], "HK");
        assert_eq!(editor["country_detected"], "GB");

        app.db.save_facts(id, &json!({}), "203.0.113.7").unwrap();
        app.db.set_country(id, "JP", "203.0.113.7").unwrap();
        assert_eq!(patch(json!({"name":"renamed"})).await.status(), StatusCode::OK);
        assert_eq!(patch(json!({"country_override":"ZZ"})).await.status(), StatusCode::BAD_REQUEST);
        assert_eq!(read(Audience::Public)["country"], "HK");
        assert_eq!(read(Audience::Inventory)["country_detected"], "JP");

        assert_eq!(patch(json!({"country_override":""})).await.status(), StatusCode::OK);
        assert_eq!(read(Audience::Inventory)["country_override"], "");
        assert_eq!(read(Audience::Public)["country"], "JP");
    }

    #[tokio::test]
    async fn websites_can_be_saved_cleared_and_only_use_web_links() {
        let app = std::sync::Arc::new(app());
        let id = node(&app, "provider", true);
        let patch = |website: &str| {
            update_node(
                Admin,
                State(app.clone()),
                Path(id),
                Ok(Json(NodePatch { website: Some(website.into()), ..Default::default() })),
            )
        };
        // Warm the same snapshots the HTTP and WebSocket paths send.
        let _ = live_snapshot(&app, Audience::Admin).unwrap();
        assert_eq!(patch("  https://provider.example/plans?ref=monitor  ").await.status(), StatusCode::OK);
        let website = "https://provider.example/plans?ref=monitor";
        assert_eq!(app.db.node(id).unwrap().unwrap().website, website);
        assert!(live_snapshot(&app, Audience::Admin).unwrap().contains(website));
        assert!(!live_snapshot(&app, Audience::Public).unwrap().contains(website));

        for bad in [
            "javascript:alert(1)",
            "data:text/html,test",
            "ftp://provider.example/",
            "provider.example",
            "/relative",
            "https://user:password@provider.example/",
            "https://provider.example/with space",
            "https://provider.example/\u{0000}",
        ] {
            assert_eq!(patch(bad).await.status(), StatusCode::BAD_REQUEST, "{bad}");
            assert_eq!(app.db.node(id).unwrap().unwrap().website, website);
        }
        assert_eq!(
            patch(&format!("https://provider.example/{}", "x".repeat(2048))).await.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(patch("http://provider.example/").await.status(), StatusCode::OK);
        assert_eq!(patch("  ").await.status(), StatusCode::OK);
        assert_eq!(app.db.node(id).unwrap().unwrap().website, "");
        assert!(!live_snapshot(&app, Audience::Admin).unwrap().contains("provider.example"));
    }

    #[test]
    fn public_tags_are_trimmed_bounded_and_single_line() {
        let mut valid = format!("  {}  ", "标".repeat(512));
        assert_eq!(normalize_tags(&mut valid), None);
        assert_eq!(valid.chars().count(), 512);

        let mut too_long = "x".repeat(513);
        assert!(normalize_tags(&mut too_long).is_some());
        let mut multiline = "one\ntwo".to_owned();
        assert!(normalize_tags(&mut multiline).is_some());
    }

    #[tokio::test]
    async fn reading_an_install_token_is_scoped_noncacheable_and_preserves_the_agent() {
        let app = std::sync::Arc::new(app());
        let id = node(&app, "first", true);
        node(&app, "second", true);
        let mut rx = connect(&app, id, json!({}));
        let read = |id, headers| install_token(Admin, State(app.clone()), Path(id), headers);
        assert_eq!(read(id, HeaderMap::new()).await.status(), StatusCode::FORBIDDEN);
        assert_eq!(read(999, domain_headers()).await.status(), StatusCode::NOT_FOUND);
        let response = read(id, domain_headers()).await;
        assert_eq!(response.headers()[header::CACHE_CONTROL], "private, no-store");
        let bytes = axum::body::to_bytes(response.into_body(), 2048).await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), json!({"token":"token-of-first"}));
        assert_eq!(app.db.node_by_token("token-of-first").unwrap(), Some(id));
        assert_eq!(rx.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty));
    }

    #[tokio::test]
    async fn rotating_a_token_closes_the_session_the_old_one_opened() {
        let app = std::sync::Arc::new(app());
        let id = node(&app, "n", true);
        let mut rx = connect(&app, id, Value::Null);

        let response = reset_token(Admin, axum::extract::State(app.clone()), Path(id)).await;
        assert_eq!(response.status(), StatusCode::OK);
        // The agent loop selects on this receiver, so a closed channel is how it
        // learns to stop. `try_recv`, because `recv().await` on a channel
        // incorrectly left open would hang the suite rather than fail it.
        assert!(
            matches!(rx.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)),
            "the old agent's channel must be closed"
        );
        assert!(app.agents.read().unwrap().is_empty(), "the node must read as offline at once");
    }

    /// A write naming a node that no longer exists, such as one deleted from
    /// another tab, is refused rather than reported as saved.
    #[tokio::test]
    async fn writes_to_a_missing_node_are_not_found() {
        let app = std::sync::Arc::new(app());
        let state = || axum::extract::State(app.clone());
        let patch = Ok(Json(NodePatch { notify: Some(true), ..Default::default() }));
        assert_eq!(update_node(Admin, state(), Path(9), patch).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(delete_node(Admin, state(), Path(9)).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(reset_token(Admin, state(), Path(9)).await.status(), StatusCode::NOT_FOUND);
        let traffic = Json(TrafficPatch { total_rx: Some(1), ..Default::default() });
        assert_eq!(patch_traffic(Admin, state(), Path(9), traffic).await.status(), StatusCode::NOT_FOUND);
    }

    /// Deleting a node must reach the connection it opened, for the same reason
    /// rotating its token does, and more urgently: SQLite reassigns the freed id
    /// to the next node created. Left connected, the old machine reports under
    /// that id, so an undeployed node appears online with another machine's
    /// metrics, and its traffic and history are booked to it.
    #[tokio::test]
    async fn deleting_a_node_closes_its_session_so_the_next_id_does_not_inherit_it() {
        let app = std::sync::Arc::new(app());
        let old = node(&app, "old", true);
        let mut rx = connect(&app, old, json!({"cpu": 42.0}));

        assert_eq!(
            delete_node(Admin, axum::extract::State(app.clone()), Path(old)).await.status(),
            StatusCode::OK
        );
        assert!(
            matches!(rx.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)),
            "the deleted node's agent must be told to go"
        );

        // SQLite reuses the id; nothing of the old machine may accompany it.
        let fresh = node(&app, "fresh", true);
        assert_eq!(fresh, old, "the fixture only means anything if the id is reused");
        let nodes = visible_nodes(&app, Audience::Admin).unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0]["online"], json!(false), "a node nobody deployed is not online");
        assert_eq!(nodes[0]["metrics"], Value::Null, "and it has nobody else's metrics");
    }

    /// Both writers enforce the same limits. The create path formerly accepted a
    /// whole `Node` unchecked, leaving everything the update path refuses
    /// reachable by another route.
    #[tokio::test]
    async fn both_write_paths_refuse_the_same_out_of_range_values() {
        let app = std::sync::Arc::new(app());
        let id = node(&app, "n", true);
        for bad in [
            json!({"name": "x", "traffic_reset_day": 99}),
            json!({"name": "x", "price": -5.0}),
            json!({"name": "x", "traffic_limit": -1}),
        ] {
            let created = create_node(
                Admin,
                axum::extract::State(app.clone()),
                domain_headers(),
                Ok(Json(serde_json::from_value(bad.clone()).unwrap())),
            )
            .await;
            assert_eq!(created.status(), StatusCode::BAD_REQUEST, "create accepted {bad}");
            let updated = update_node(
                Admin,
                axum::extract::State(app.clone()),
                Path(id),
                Ok(Json(serde_json::from_value(bad.clone()).unwrap())),
            )
            .await;
            assert_eq!(updated.status(), StatusCode::BAD_REQUEST, "update accepted {bad}");
        }
        assert_eq!(app.db.nodes().unwrap().len(), 1, "nothing was created");
    }

    /// A stream outlives the request that opened it, so everything the handshake
    /// tested must be re-read rather than captured -- both answers, not one. The
    /// admin frame carries private inventory, and the public frame
    /// is what switching the status page off is meant to withdraw; a socket
    /// surviving either decision would continue sending what was withdrawn.
    #[test]
    fn a_stream_re_reads_both_answers_its_handshake_tested() {
        let app = app();
        let hash = sha256("live-token");
        app.db.create_session(&hash, Utc::now().timestamp() + 3_600).unwrap();

        assert_eq!(stream_audience(&app, Some(&hash)), Some(true), "a live session gets the admin frame");
        assert_eq!(stream_audience(&app, None), Some(false), "an anonymous stream gets the public one");

        // Signing out, another device revoking this one, a password change and a
        // restore all manifest as this row disappearing.
        app.db.drop_session(&hash).unwrap();
        assert_eq!(stream_audience(&app, Some(&hash)), None, "a revoked session must end its stream");

        // The other half. `live_ws` refuses a new anonymous connection from here
        // and `nodes` answers 401, so a stream that continued was the only
        // remaining route, for as long as the tab stayed open.
        app.db.create_session(&hash, Utc::now().timestamp() + 3_600).unwrap();
        app.db.set("public_page", "off").unwrap();
        assert_eq!(stream_audience(&app, None), None, "closing the status page must end anonymous streams");
        assert_eq!(stream_audience(&app, Some(&hash)), Some(true), "a signed-in operator still gets theirs");
    }

    #[test]
    fn the_shared_snapshot_keeps_the_two_audiences_apart() {
        let app = app();
        let open = node(&app, "open", true);
        node(&app, "hidden", false);
        app.db.save_facts(open, &json!({"hostname": "vps-1"}), "198.51.100.9").unwrap();

        let public = live_snapshot(&app, Audience::Public).unwrap();
        let admin = live_snapshot(&app, Audience::Admin).unwrap();
        // Caching must never let one audience's payload reach the other.
        assert!(!public.as_str().contains("198.51.100.9"), "the public frame must carry no address");
        assert!(!public.as_str().contains("hidden"), "the public frame must carry no private node");
        assert!(admin.as_str().contains("198.51.100.9") && admin.as_str().contains("hidden"));

        // Two reads over unchanged data prove nothing, since a rebuild returns the
        // same bytes, so the data is modified first.
        node(&app, "late", true);
        assert_eq!(
            live_snapshot(&app, Audience::Public).unwrap(),
            public,
            "the frame is reused, not rebuilt per viewer"
        );
    }

    #[test]
    fn inventory_keeps_panel_fields_but_skips_live_chart_series() {
        let app = app();
        let id = node(&app, "private-node", false);
        let _session = connect(&app, id, json!({"cpu":21,"mem_total":1024}));
        task(&app, vec![id]);
        let inventory = LiveOptions { view: Some("inventory".into()), ..Default::default() };
        let read = |audience| serde_json::from_str::<Value>(&live_snapshot(&app, audience).unwrap()).unwrap();
        let panel = read(inventory.audience(true));
        assert_eq!(panel["admin"], true);
        let row = &panel["nodes"][0];
        assert_eq!(row["name"], "private-node");
        assert_eq!(row["mem_total"], 1024);
        assert!(row.get("token").is_none() && row["metrics"].is_null());
        assert_eq!(row["pings"], json!([]));
        let full = read(Audience::Admin);
        assert!(full["nodes"][0].get("token").is_none());
        assert_eq!(full["nodes"][0]["metrics"]["cpu"], 21);
        assert_eq!(full["nodes"][0]["pings"].as_array().unwrap().len(), 1);
        let public = read(inventory.audience(false));
        assert_eq!(public["admin"], false);
        assert_eq!(public["nodes"], json!([]));
    }

    #[tokio::test]
    async fn signed_in_status_page_uses_public_fields_even_when_sign_in_is_required() {
        let app = std::sync::Arc::new(app());
        let shown = node(&app, "visible", true);
        node(&app, "hidden", false);
        app.db.conn().execute(
            "UPDATE node SET website = 'https://provider.example', remark = 'operator note' WHERE id = ?1",
            [shown],
        ).unwrap();
        app.db.set("public_page", "off").unwrap();
        app.db.create_session(&sha256("test-session"), Utc::now().timestamp() + 3600).unwrap();
        let cookie =
            HeaderMap::from_iter([(header::COOKIE, "monitor_session=test-session".parse().unwrap())]);
        let public = || LiveOptions { view: Some("public".into()), ..Default::default() };

        let list = |options, headers| nodes(State(app.clone()), Query(options), headers);
        let read = |res: Response| async move {
            assert_eq!(res.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(res.into_body(), 128 * 1024).await.unwrap();
            serde_json::from_slice::<Value>(&bytes).unwrap()
        };
        let frame = read(list(public(), cookie.clone()).await).await;
        assert_eq!(frame["admin"], false);
        assert_eq!(frame["nodes"].as_array().unwrap().len(), 1);
        assert_eq!(frame["nodes"][0]["id"], shown);
        assert!(frame["nodes"][0].get("token").is_none());
        assert!(frame["nodes"][0].get("ip").is_none());
        assert_eq!(frame["nodes"][0]["website"], "https://provider.example");
        assert_eq!(frame["nodes"][0]["remark"], "operator note");
        let panel = read(list(LiveOptions::default(), cookie.clone()).await).await;
        assert_eq!(panel["admin"], true);
        assert_eq!(panel["nodes"].as_array().unwrap().len(), 2);
        let session = current_session(&cookie);
        assert_eq!(
            stream_audience(&app, session.as_deref()).map(|signed| public().audience(signed)),
            Some(Audience::SignedStatus)
        );
        app.db.drop_session(&sha256("test-session")).unwrap();
        assert_eq!(stream_audience(&app, session.as_deref()), None);
        assert_eq!(list(public(), cookie).await.status(), StatusCode::UNAUTHORIZED);
        app.db.set("public_page", "on").unwrap();
        let anonymous = read(list(public(), HeaderMap::new()).await).await;
        assert!(anonymous["nodes"][0].get("website").is_none());
        assert!(anonymous["nodes"][0].get("remark").is_none());
    }

    #[tokio::test]
    async fn database_failure_cannot_open_private_page_or_publish_empty_inventory() {
        let app = std::sync::Arc::new(app());
        let id = node(&app, "kept", true);
        let old = live_frame(&app, Audience::Public, Format::Legacy).unwrap().0;
        app.db.conn().execute_batch("ALTER TABLE ping_task RENAME TO unavailable_tasks").unwrap();
        invalidate_snapshot(&app);
        let request = || nodes(State(app.clone()), Query(LiveOptions::default()), HeaderMap::new());
        assert_eq!(request().await.status(), StatusCode::SERVICE_UNAVAILABLE);
        app.db.conn().execute_batch("ALTER TABLE unavailable_tasks RENAME TO ping_task").unwrap();
        let restored =
            live_frame(&app, Audience::Public, Format::Delta { after: Some(old), gzip: false }).unwrap();
        assert_eq!(restored.0, old + 1);
        app.db.set("public_page", "off").unwrap();
        assert_eq!(request().await.status(), StatusCode::UNAUTHORIZED);
        app.db.conn().execute_batch("ALTER TABLE setting RENAME TO unavailable_settings").unwrap();
        assert_eq!(request().await.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(stream_audience(&app, None).is_none());
        assert!(readable(&app, false, id).is_err());
    }

    #[test]
    fn a_public_delta_removes_a_newly_private_node_without_sending_its_fields() {
        let app = app();
        let stays = node(&app, "public", true);
        let hidden = node(&app, "removed", true);
        let read = |admin, after| {
            let Ok((seq, Some(Message::Text(frame)))) = live_frame(
                &app,
                if admin { Audience::Admin } else { Audience::Public },
                Format::Delta { after, gzip: false },
            ) else {
                panic!("expected an uncompressed update")
            };
            (seq, serde_json::from_str::<Value>(&frame).unwrap())
        };
        let (seq, _) = read(false, None);
        let (admin_seq, initial) = read(true, None);
        assert!(!initial.to_string().contains("token-of-"));
        node(&app, "new", false); // Force a whole node into the administrator delta.
        app.db
            .update_node(
                hidden,
                &NodePatch { public: Some(false), name: Some("private name".into()), ..Default::default() },
            )
            .unwrap();
        app.db.save_facts(stays, &json!({"hostname":"admin-only-host"}), "192.0.2.44").unwrap();
        invalidate_snapshot(&app);
        let (_, public) = read(false, Some(seq));
        assert_eq!(public["drop"], json!([hidden]));
        assert_eq!(public["order"], json!([stays]));
        let text = public.to_string();
        for private in ["private name", "admin-only-host", "192.0.2.44", "token-of-"] {
            assert!(!text.contains(private));
        }
        let (_, admin) = read(true, Some(admin_seq));
        assert!(admin.to_string().contains("admin-only-host"));
        assert!(admin.to_string().contains("private name"));
        assert!(!admin.to_string().contains("token-of-"));
    }

    #[test]
    fn a_clock_stepping_backwards_does_not_pin_a_stale_frame() {
        let app = app();
        node(&app, "first", true);
        live_snapshot(&app, Audience::Public).unwrap();

        // NTP correcting a fresh boot leaves the cached stamp in the future, which
        // does not constitute a young frame.
        app.snapshot[0].lock().unwrap().stamp = Utc::now().timestamp_millis() + 60_000;
        node(&app, "added-after", true);
        assert!(live_snapshot(&app, Audience::Public).unwrap().as_str().contains("added-after"));
    }

    /// The panel sends only a name, and expects the node just added to appear in
    /// the frame it is already streaming.
    #[tokio::test]
    async fn a_node_added_from_the_panel_needs_only_a_name_and_shows_up_at_once() {
        let app = std::sync::Arc::new(app());
        node(&app, "existing", true);
        assert!(!live_snapshot(&app, Audience::Admin).unwrap().as_str().contains("added"));

        let added: Node = serde_json::from_value(json!({"name": "added"})).unwrap();
        // The defaults the panel relies on by omitting them, `public` above all:
        // the alternative would publish a node that was never published.
        assert!(added.public);
        assert_eq!(added.billing_cycle, "monthly");
        assert_eq!(added.traffic_reset_day, 1);

        let created = create_node(Admin, State(app.clone()), domain_headers(), Ok(Json(added))).await;
        assert_eq!(created.status(), StatusCode::OK);
        // Frames are cached for nearly two seconds, so without dropping the cache
        // the node just added would disappear from the list.
        assert!(live_snapshot(&app, Audience::Admin).unwrap().as_str().contains("added"));

        // A name consisting only of spaces is refused and leaves no node behind.
        let blank = Json(serde_json::from_value::<Node>(json!({"name": "   "})).unwrap());
        let refused = create_node(Admin, State(app.clone()), domain_headers(), Ok(blank)).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert_eq!(app.db.nodes().unwrap().len(), 2);
    }

    /// Every gate on the anonymous route, in the order a batch install encounters
    /// them: closed, wrong key, open, expired, closed manually.
    #[tokio::test]
    async fn registration_only_works_inside_a_window_the_panel_opened() {
        let app = std::sync::Arc::new(app());
        let register = |key: Option<&str>, name: &str| {
            let mut headers = domain_headers();
            if let Some(key) = key {
                headers.insert("authorization", format!("Bearer {key}").parse().unwrap());
            }
            agent_register(
                State(app.clone()),
                ConnectInfo("198.51.100.7:40000".parse().unwrap()),
                headers,
                name.to_owned(),
            )
        };

        // Nothing was opened, so no key is correct.
        assert_eq!(register(Some("guess"), "a").await.status(), StatusCode::FORBIDDEN);
        assert!(app.db.nodes().unwrap().is_empty());

        assert_eq!(open_register(Admin, State(app.clone()), domain_headers()).await.status(), StatusCode::OK);
        let key = app.db.get("register_key").unwrap();
        assert_eq!(register(Some("guess"), "a").await.status(), StatusCode::FORBIDDEN);
        assert_eq!(register(None, "a").await.status(), StatusCode::FORBIDDEN);
        assert!(app.db.nodes().unwrap().is_empty());

        let issued = register(Some(&key), "  web-01\n").await;
        assert_eq!(issued.status(), StatusCode::OK);
        let token = axum::body::to_bytes(issued.into_body(), usize::MAX).await.unwrap().to_vec();
        let token = String::from_utf8(token).unwrap();
        // The purpose of the route: what returned is a token an agent can connect
        // with, not merely a 200.
        let id = app.db.node_by_token(&token).unwrap().expect("token opens a node");
        let node = app.db.nodes().unwrap().into_iter().find(|n| n.id == id).unwrap();
        assert_eq!(node.name, "web-01");
        // Registered nodes take the panel's defaults rather than `Node::default()`.
        assert!(node.public);
        assert_eq!(node.traffic_reset_day, 1);

        // An hour later the same key is worthless, which is what makes leaving the
        // window open harmless.
        app.db.set("register_until", &(Utc::now().timestamp() - 1).to_string()).unwrap();
        assert_eq!(register(Some(&key), "b").await.status(), StatusCode::FORBIDDEN);

        // Reopened, then closed manually: the key from the open window stops
        // working.
        open_register(Admin, State(app.clone()), domain_headers()).await;
        let key = app.db.get("register_key").unwrap();
        assert_eq!(close_register(Admin, State(app.clone())).await.status(), StatusCode::NO_CONTENT);
        assert_eq!(register(Some(&key), "c").await.status(), StatusCode::FORBIDDEN);
        assert_eq!(app.db.nodes().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn cached_registration_is_valid_only_while_the_node_exists() {
        let app = std::sync::Arc::new(app());
        let node = app.db.create_node(&Node::default(), "cached-report").unwrap();
        let mut headers = domain_headers();
        assert_eq!(
            registration_status(State(app.clone()), headers.clone()).await.status(),
            StatusCode::UNAUTHORIZED
        );
        headers.insert(header::AUTHORIZATION, "Bearer cached-report".parse().unwrap());
        let check = || registration_status(State(app.clone()), headers.clone());
        assert_eq!(
            axum::body::to_bytes(check().await.into_body(), 64).await.unwrap().as_ref(),
            b"registered"
        );
        app.db.delete_node(node).unwrap();
        assert_eq!(
            axum::body::to_bytes(check().await.into_body(), 64).await.unwrap().as_ref(),
            b"unregistered"
        );
        assert!(app.db.nodes().unwrap().is_empty());
    }

    /// The ceiling on the anonymous route: a leaked key cannot fill the table.
    #[tokio::test]
    async fn one_window_stops_registering_at_the_limit() {
        let app = std::sync::Arc::new(app());
        open_register(Admin, State(app.clone()), domain_headers()).await;
        let key = app.db.get("register_key").unwrap();
        for i in 0..REGISTER_LIMIT {
            node(&app, &format!("n{i}"), true);
        }
        let mut headers = domain_headers();
        headers.insert("authorization", format!("Bearer {key}").parse().unwrap());
        let refused = agent_register(
            State(app.clone()),
            ConnectInfo("198.51.100.7:40000".parse().unwrap()),
            headers,
            "one-too-many".to_owned(),
        )
        .await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(app.db.nodes().unwrap().len() as i64, REGISTER_LIMIT);
    }

    #[test]
    fn a_node_view_carries_traffic_even_while_offline() {
        let app = app();
        let id = node(&app, "n", true);
        app.db.accumulate(id, "b", Some((100, 100))).unwrap();
        app.db.accumulate(id, "b", Some((900, 500))).unwrap();
        app.db.touch_seen(id, 1_700_000_000).unwrap();

        let view = &visible_nodes(&app, Audience::Admin).unwrap()[0];
        assert_eq!(view["online"], false);
        assert_eq!(view["metrics"], Value::Null);
        assert_eq!(view["total_rx"], 800, "traffic is stored, not derived from the live state");
        assert_eq!(view["total_tx"], 400);
        // The live entry went with the connection, so "offline since" must come
        // from the node row.
        assert_eq!(view["last_seen"], 1_700_000_000);
    }

    /// A capacity arrives twice -- once in the facts stored at the handshake, and
    /// again in every report -- and the two diverge as soon as a disk is mounted
    /// on a running machine, which the agent detects by re-reading its mount table
    /// every sample. Drawn from the stored copy, the card and the detail page
    /// showed the same host two different sizes until it reconnected.
    #[test]
    fn a_capacity_that_changed_since_the_handshake_is_the_reported_one() {
        let app = app();
        let id = node(&app, "n", true);
        // What the handshake stored: 30 GB of disk, 1 GB of swap.
        app.db
            .save_facts(
                id,
                &json!({"mem_total": 1_000, "swap_total": 1i64 << 30, "disk_total": 30i64 << 30}),
                "ip",
            )
            .unwrap();

        let offline = &visible_nodes(&app, Audience::Admin).unwrap()[0];
        assert_eq!(
            offline["disk_total"],
            30i64 << 30,
            "with nobody connected the stored facts are all there is"
        );

        // A 5 GB volume is mounted and swap is disabled. The same session, with no
        // second hello, so the stored facts do not change.
        let _held = connect(
            &app,
            id,
            json!({"mem_total": 1_000, "swap_total": 0, "disk_total": 35i64 << 30, "cpu": 1.0}),
        );
        let live = &visible_nodes(&app, Audience::Admin).unwrap()[0];
        assert_eq!(live["disk_total"], 35i64 << 30, "the report is the truth while the agent is connected");
        assert_eq!(live["swap_total"], 0, "swapoff means zero, not the gigabyte that was there at connect");
        assert_eq!(live["disk_total"], live["metrics"]["disk_total"], "one number, not two");
        assert_eq!(app.db.node(id).unwrap().unwrap().disk_total, 30i64 << 30, "and no extra write to get it");
    }

    /// `PUBLIC_HOURS` bounds one window; this bounds how many are built
    /// concurrently. Each holds the connection the agents report through for its
    /// entire scan, and the path takes no credentials -- the same arrangement
    /// `RELAY_GATE` and `PASSWORD_GATE` enforce on the other two anonymous paths
    /// that make this process work hard.
    #[tokio::test]
    async fn history_queries_past_the_gate_are_refused_rather_than_queued() {
        let app = std::sync::Arc::new(app());
        let id = node(&app, "n", true);
        let ask = || {
            metrics(
                State(app.clone()),
                HeaderMap::new(),
                Path(id),
                Query(Window { hours: 1, points: None, series: None }),
            )
        };

        let held: Vec<_> =
            (0..HISTORY_SLOTS).map(|_| HISTORY_GATE.try_acquire().expect("up to the limit")).collect();
        assert_eq!(ask().await.status(), StatusCode::SERVICE_UNAVAILABLE);
        drop(held);
        assert_eq!(ask().await.status(), StatusCode::OK, "a finished query gives its slot back");

        // An unauthorised caller is told so rather than asked to retry later: the
        // gate sits behind the visibility check deliberately.
        app.db.set("public_page", "off").unwrap();
        let held: Vec<_> =
            (0..HISTORY_SLOTS).map(|_| HISTORY_GATE.try_acquire().expect("up to the limit")).collect();
        assert_eq!(ask().await.status(), StatusCode::UNAUTHORIZED);
        drop(held);
    }

    /// A settings write lands whole or not at all. Changing the password drops
    /// every session and places the replacement cookie on the response, so a 400
    /// raised afterwards -- on a later key, in whatever order the map iterates --
    /// would sign the admin out of every device without explanation.
    #[tokio::test]
    async fn a_settings_write_is_all_or_nothing() {
        let app = std::sync::Arc::new(app());
        app.db.set("admin_password_hash", "the-old-hash").unwrap();
        let save = |body: Value| save_settings(Admin, State(app.clone()), HeaderMap::new(), Json(body));

        // BTreeMap order places the password first, which is the failing case.
        let refused = save(json!({"admin_password": "a-long-enough-one", "retention_days": "abc"})).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert_eq!(app.db.get("admin_password_hash").as_deref(), Some("the-old-hash"));

        // A correctly named key carrying the wrong type is refused rather than
        // discarded while the response reports success.
        let refused = save(json!({"public_page": false})).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert_eq!(app.db.get("public_page"), None);

        let saved = save(json!({"public_page": "off", "retention_days": "7"})).await;
        assert_eq!(saved.status(), StatusCode::OK);
        assert_eq!(app.db.get("retention_days").as_deref(), Some("7"));
    }

    #[tokio::test]
    async fn preset_tag_settings_are_validated_and_publicly_readable() {
        let app = std::sync::Arc::new(app());
        let save = |body: Value| save_settings(Admin, State(app.clone()), HeaderMap::new(), Json(body));
        let Json(initial) = me(State(app.clone()), HeaderMap::new()).await;
        assert_eq!(initial["preset_tag"], "");

        let saved = save(json!({"preset_tag": "  游走  "})).await;
        assert_eq!(saved.status(), StatusCode::OK);
        let Json(public) = me(State(app.clone()), HeaderMap::new()).await;
        assert_eq!(public["preset_tag"], "游走");
        assert_eq!(public["authed"], false);
        let Json(admin) = settings(Admin, State(app.clone())).await;
        assert_eq!(admin["preset_tag"], "游走");

        let saved = save(json!({"preset_tag": " 游走 ; 主力\r\n备用；游走;; 主力\n "})).await;
        assert_eq!(saved.status(), StatusCode::OK);
        let Json(public) = me(State(app.clone()), HeaderMap::new()).await;
        assert_eq!(public["preset_tag"], "游走;主力;备用", "normalize, deduplicate and keep order");
        let Json(admin) = settings(Admin, State(app.clone())).await;
        assert_eq!(admin["preset_tag"], public["preset_tag"]);

        let twelve = (1..=12).map(|n| format!("标签{n}")).collect::<Vec<_>>().join(";");
        for invalid in [
            json!(format!("{twelve};第十三个")),
            json!("游\t走"),
            json!("游\u{0}走"),
            json!("主".repeat(33)),
            json!(true),
            json!(["游走", "备用"]),
        ] {
            let refused = save(json!({"preset_tag": invalid, "site_name": "must-not-change"})).await;
            assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
            assert_eq!(app.db.get("preset_tag").as_deref(), Some("游走;主力;备用"));
            assert_eq!(app.db.get("site_name"), None, "invalid presets reject the entire write");
        }
        assert_eq!(save(json!({"preset_tag": format!("{twelve};标签1")})).await.status(), StatusCode::OK);
        assert_eq!(app.db.get("preset_tag").as_deref(), Some(twelve.as_str()));
        assert_eq!(save(json!({"preset_tag": "主".repeat(32)})).await.status(), StatusCode::OK);
        assert_eq!(save(json!({"preset_tag": " ;；\n\r "})).await.status(), StatusCode::OK);
        let Json(cleared) = me(State(app), HeaderMap::new()).await;
        assert_eq!(cleared["preset_tag"], "", "clearing the setting hides the preset");
    }

    /// The install script and the sign-in page keep separate counters: five
    /// machines started with a stale key is a misconfigured deploy, and a shared
    /// counter would lock the operator out of the panel for the lockout window.
    #[tokio::test]
    async fn a_wrong_registration_key_does_not_lock_the_sign_in_page() {
        let app = std::sync::Arc::new(app());
        app.db.set("register_key", "the-key").unwrap();
        app.db.set("register_until", &(Utc::now().timestamp() + 60).to_string()).unwrap();
        let mut headers = domain_headers();
        headers.insert("authorization", "Bearer wrong".parse().unwrap());
        let peer: std::net::SocketAddr = "198.51.100.7:9000".parse().unwrap();

        // The attempt after the last permitted one answers 429 rather than 403.
        for _ in 0..5 {
            let refused =
                agent_register(State(app.clone()), ConnectInfo(peer), headers.clone(), "n".into()).await;
            assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        }
        assert!(app.registrations.locked(peer.ip()), "the register route counts its own failures");
        assert!(!app.throttle.locked(peer.ip()), "and the panel's sign-in page is not one of them");
    }

    #[test]
    fn per_node_reads_follow_the_public_flag_and_the_public_page_switch() {
        let app = app();
        let open = node(&app, "open", true);
        let hidden = node(&app, "hidden", false);

        assert!(readable(&app, false, open).unwrap(), "a published node is readable by anyone");
        assert!(!readable(&app, false, hidden).unwrap(), "a private node is not");
        assert!(!readable(&app, false, 9999).unwrap(), "an unknown id is not");
        assert!(readable(&app, true, hidden).unwrap(), "the panel sees a private node");

        // Switching the public page off closes even a published node.
        app.db.set("public_page", "off").unwrap();
        assert!(!readable(&app, false, open).unwrap());
        assert!(readable(&app, true, open).unwrap(), "and never closes it for the panel");
    }

    /// The window ceiling is a scan bound rather than a response bound: the
    /// thinning already limits the row count, while a quarter-year still reads
    /// every row behind it holding the write connection.
    #[tokio::test]
    async fn an_anonymous_history_window_stops_at_a_week() {
        let app = std::sync::Arc::new(app());
        let id = node(&app, "n", true);
        let now = Utc::now().timestamp();
        // One sample per day for a month, so a row's presence identifies its
        // window. The minute of slack keeps day seven clear of the 168-hour cutoff:
        // exactly on the boundary, a second elapsing between these inserts and the
        // query below would drop it and leave the count one short.
        for day in 0..30 {
            app.db.insert_metric(id, now - day * 86_400 + 60, &json!({"cpu": 1.0})).unwrap();
        }
        let ask = |hours| {
            let query = format!("hours={hours}&series=metrics");
            metrics(
                State(app.clone()),
                HeaderMap::new(),
                Path(id),
                Query(serde_urlencoded::from_str::<Window>(&query).unwrap()),
            )
        };
        let rows =
            |body: &str| serde_json::from_str::<Value>(body).unwrap()["metrics"].as_array().unwrap().len();

        let week = axum::body::to_bytes(ask(168).await.into_body(), usize::MAX).await.unwrap();
        assert_eq!(rows(std::str::from_utf8(&week).unwrap()), 8, "a week reaches back seven days");

        // Requesting the quarter year formerly available to an anonymous caller
        // returns the week: the extra rows exist, and reading them is the cost.
        let quarter = axum::body::to_bytes(ask(2_160).await.into_body(), usize::MAX).await.unwrap();
        assert_eq!(quarter, week, "an anonymous window past a week is clamped to one");
    }

    #[tokio::test]
    async fn changing_the_password_kills_other_sessions_but_not_the_caller() {
        let app = std::sync::Arc::new(app());
        let stale = random_token();
        app.db.create_session(&sha256(&stale), Utc::now().timestamp() + 3_600).unwrap();

        let body = Json(json!({"admin_password": "a-long-enough-password"}));
        let response = save_settings(Admin, axum::extract::State(app.clone()), HeaderMap::new(), body).await;

        assert!(!app.db.session_valid(&sha256(&stale)), "sessions must not outlive the old password");

        // The caller receives a replacement rather than being logged out by its
        // own password change.
        let cookie = response
            .headers()
            .get(axum::http::header::SET_COOKIE)
            .expect("a replacement session")
            .to_str()
            .unwrap();
        let token = cookie.split(';').next().unwrap().split('=').nth(1).unwrap();
        assert!(app.db.session_valid(&sha256(token)), "the replacement session must work");
    }

    /// The panel hides the delete button on the caller's own row, so the mark is
    /// all that prevents an admin from signing themselves out.
    #[tokio::test]
    async fn the_session_list_marks_the_caller_and_hides_expired_rows() {
        let app = std::sync::Arc::new(app());
        let (mine, theirs, stale) = (random_token(), random_token(), random_token());
        let now = Utc::now().timestamp();
        app.db.create_session(&sha256(&mine), now + 3_600).unwrap();
        app.db.create_session(&sha256(&theirs), now + 7_200).unwrap();
        app.db.create_session(&sha256(&stale), now - 1).unwrap();

        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, format!("monitor_session={mine}").parse().unwrap());
        let body = axum::body::to_bytes(
            sessions(Admin, axum::extract::State(app.clone()), headers).await.into_body(),
            usize::MAX,
        )
        .await
        .unwrap();
        let rows: Vec<Value> = serde_json::from_slice(&body).unwrap();

        assert_eq!(rows.len(), 2, "an expired session is not a session");
        assert_eq!(rows[0]["id"], sha256(&theirs), "newest first");
        assert_eq!(rows[0]["current"], false);
        assert_eq!(rows[1]["id"], sha256(&mine));
        assert_eq!(rows[1]["current"], true, "the caller's own row must be marked");
        assert_eq!(rows[1]["created_at"].as_i64().unwrap(), now + 3_600 - 14 * 86_400);

        delete_session(Admin, axum::extract::State(app.clone()), Path(sha256(&theirs))).await;
        assert!(!app.db.session_valid(&sha256(&theirs)), "the deleted device is signed out");
        assert!(app.db.session_valid(&sha256(&mine)), "and nobody else is");
    }

    #[tokio::test]
    async fn a_short_password_is_refused_and_changes_nothing() {
        let app = std::sync::Arc::new(app());
        let live = random_token();
        app.db.create_session(&sha256(&live), Utc::now().timestamp() + 3_600).unwrap();

        let body = Json(json!({"admin_password": "short"}));
        let response = save_settings(Admin, axum::extract::State(app.clone()), HeaderMap::new(), body).await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(app.db.get("admin_password_hash").is_none(), "the password must not have changed");
        assert!(app.db.session_valid(&sha256(&live)), "a rejected change must not log anyone out");
    }

    /// Housekeeping clamps whatever it finds, so an unparsable value is not an
    /// error downstream: it silently means 7 days, in a field still displaying
    /// what was entered.
    #[tokio::test]
    async fn a_retention_window_that_would_never_apply_is_refused() {
        let app = std::sync::Arc::new(app());
        let put = |v: &str| {
            save_settings(
                Admin,
                State(app.clone()),
                HeaderMap::new(),
                Json(json!({"retention_days": v.to_owned()})),
            )
        };
        for junk in ["", "abc", "0", "-1", "9999"] {
            assert_eq!(put(junk).await.status(), StatusCode::BAD_REQUEST, "{junk:?}");
        }
        assert!(app.db.get("retention_days").is_none(), "a refused window must not be stored");
        assert_eq!(put("7").await.status(), StatusCode::OK);
        assert_eq!(app.db.get("retention_days").as_deref(), Some("7"));
    }

    /// What `settings` returns must be what `save_settings` accepts. The panel
    /// echoes the whole form back and the write is all-or-nothing, so one key
    /// returned in a form the write refuses fails the entire page, naming a field
    /// that was never edited.
    #[tokio::test]
    async fn a_fresh_hub_answers_settings_that_it_will_take_back() {
        let app = std::sync::Arc::new(app());
        let Json(read) = settings(Admin, State(app.clone())).await;
        assert_eq!(read["retention_days"], "7", "the default belongs in the answer, not in each caller");

        // Exactly what the panel sends, on a hub where nothing was ever set.
        let echoed = json!({
            "site_name": read["site_name"],
            "preset_tag": read["preset_tag"],
            "retention_days": read["retention_days"],
            "github_proxy": read["github_proxy"],
            "public_page": "on",
            "notify_grace": read["notify_grace"],
            "notify_traffic": read["notify_traffic"],
            "notify_expiry": read["notify_expiry"],
            "notify_login": read["notify_login"],
            "notify_telegram_chat": read["notify_telegram_chat"],
            "notify_telegram_text": read["notify_telegram_text"],
            "notify_webhook_body": read["notify_webhook_body"],
        });
        assert_eq!(
            save_settings(Admin, State(app.clone()), HeaderMap::new(), Json(echoed)).await.status(),
            StatusCode::OK,
            "a fresh hub's own settings must survive a round trip"
        );
        assert_eq!(app.db.retention_days(), 7, "and the stored window is the one that was shown");
    }

    #[tokio::test]
    async fn telegram_recipients_are_validated_and_saved_together() {
        let app = std::sync::Arc::new(app());
        let put = |value| save_settings(Admin, State(app.clone()), HeaderMap::new(), Json(value));
        app.db.set("notify_telegram_token", "123:existing").unwrap();
        app.db.set("notify_telegram_chat", "42").unwrap();
        let bad = json!({"notify_telegram_token":"123:replacement", "notify_telegram_chat":"42,garbage,123"});
        assert_eq!(put(bad).await.status(), StatusCode::BAD_REQUEST);
        assert_eq!(app.db.get("notify_telegram_token").as_deref(), Some("123:existing"));
        assert_eq!(app.db.get("notify_telegram_chat").as_deref(), Some("42"));
        let chats = " 42, -1001234，@My_Channel\r\n 42；@my_channel; 0042\n";
        assert_eq!(put(json!({"notify_telegram_chat": chats})).await.status(), StatusCode::OK);
        let Json(read) = settings(Admin, State(app.clone())).await;
        assert_eq!(read["notify_telegram_chat"], "42\n-1001234\n@my_channel");
        assert_eq!(read["notify_telegram_token_set"], true);
        assert_eq!(put(json!({"notify_telegram_chat": ""})).await.status(), StatusCode::OK);
        assert_eq!(app.db.get("notify_telegram_chat").unwrap_or_default(), "");
    }

    #[tokio::test]
    async fn settings_never_hand_back_a_secret() {
        let app = app();
        app.db.set("github_client_secret", "super-secret").unwrap();
        app.db.set("github_client_id", "public-id").unwrap();
        app.db.set("notify_telegram_token", "123:bot-secret").unwrap();
        app.db.set("notify_webhook_url", "https://hooks.example/url-secret").unwrap();
        app.db.set("notify_webhook_headers", "Authorization: header-secret").unwrap();

        let Json(body) = settings(Admin, axum::extract::State(std::sync::Arc::new(app))).await;
        assert_eq!(body["github_client_id"], "public-id");
        assert_eq!(body["github_secret_set"], true);
        assert_eq!(body["notify_webhook_url_set"], true);
        assert!(body.get("github_client_secret").is_none());
        for secret in ["super-secret", "bot-secret", "url-secret", "header-secret"] {
            assert!(!body.to_string().contains(secret), "{secret}");
        }
    }

    /// Private callers get their address back alone: no external lookup is
    /// owed, and none may happen -- this test makes no network available to
    /// prove it.
    #[tokio::test]
    async fn theme_downloads_reject_tampering_missing_digests_and_streamed_oversize() {
        use sha2::Digest;
        let trusted = b"trusted theme archive";
        let digest = hex::encode(sha2::Sha256::digest(trusted));
        let asset = Asset { name: ARCHIVE.into(), digest: Some(format!("sha256:{digest}")) };
        assert_eq!(theme_digest(&asset).unwrap(), digest);
        for invalid in [None, Some(String::new()), Some("md5:1234".into()), Some("sha256:bad".into())] {
            assert!(theme_digest(&Asset { name: ARCHIVE.into(), digest: invalid }).is_err());
        }
        let response = |bytes: Vec<u8>| reqwest::Response::from(axum::http::Response::new(bytes));
        assert_eq!(verified_theme(response(trusted.to_vec()), &digest).await.unwrap(), trusted);
        assert!(verified_theme(response(b"proxy substituted a script".to_vec()), &digest).await.is_err());
        // A chunked response has no Content-Length; its actual bytes are bounded.
        let oversized = std::io::Cursor::new(vec![0u8; MAX_THEME as usize + 1]);
        let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(oversized));
        let response = reqwest::Response::from(axum::http::Response::new(body));
        assert!(verified_theme(response, &digest).await.unwrap_err().to_string().contains("大小上限"));
    }

    #[tokio::test]
    async fn exhausted_geo_budget_returns_without_an_outbound_request() {
        let held: Vec<_> = (0..4).map(|_| GEO_LOOKUPS.try_acquire().unwrap()).collect();
        let app = app();
        assert!(lookup_geo(&app, "203.0.113.7".parse().unwrap()).await.is_none());
        drop(held);
        assert_eq!(GEO_LOOKUPS.available_permits(), 4);
    }

    #[tokio::test]
    async fn a_private_visitor_gets_no_geo_lookup() {
        let app = std::sync::Arc::new(app());
        for ip in ["127.0.0.1", "10.0.0.8", "192.168.1.1"] {
            let peer: std::net::SocketAddr = format!("{ip}:4000").parse().unwrap();
            let body = axum::body::to_bytes(
                visitor(State(app.clone()), ConnectInfo(peer), HeaderMap::new()).await.into_body(),
                usize::MAX,
            )
            .await
            .unwrap();
            let body = String::from_utf8(body.to_vec()).unwrap();
            assert!(body.contains(ip), "{body}");
            assert!(!body.contains("city"), "{body}");
        }
    }
    #[test]
    fn a_stale_probe_does_not_claim_a_current_latency() {
        let app = app();
        let id = node(&app, "freshness", true);
        let probe = task(&app, vec![id]);
        let _held = connect(&app, id, json!({}));
        app.agents
            .write()
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .pings
            .insert(probe, crate::agent_ws::PingReading::new(7, Utc::now().timestamp() - 3600));
        let view = visible_nodes(&app, Audience::Public).unwrap();
        let p = &view[0]["pings"][0];
        assert_eq!(p["status"], "stale");
        assert!(p["latency"].is_null());
        assert_eq!(p["last_latency"], 7);
    }
    #[test]
    fn probe_window_stats_use_original_samples_and_dns_is_not_packet_loss() {
        let app = app();
        let id = node(&app, "stats", true);
        let probe = task(&app, vec![id]);
        let now = Utc::now().timestamp() - 400;
        for (i, v) in [10, 10, 10, 100, -2, -3, 80, -1, 10].into_iter().enumerate() {
            app.db.insert_ping(id, probe, now + i as i64 * 20, v).unwrap();
        }
        let errors = task(&app, vec![id]);
        app.db.insert_ping(id, errors, now, -2).unwrap();
        let lost = task(&app, vec![id]);
        app.db.insert_ping(id, lost, now, -1).unwrap();

        for step in [1, 60, 120] {
            let history = app.db.ping_records(id, now, step).unwrap();
            let s = &history.stats[&probe.to_string()];
            assert_eq!(s["avg_ms"], 220.0 / 6.0);
            assert_eq!(s["p50_ms"], 10);
            assert_eq!(s["p95_ms"], 100);
            assert_eq!(s["jitter_ms"], 30.0, "errors and lost samples break adjacent pairs");
            assert_eq!(s["success_count"], 6);
            assert_eq!(s["loss_count"], 1);
            assert_eq!(s["error_count"], 2);
            assert_eq!(s["loss_pct"], 100.0 / 7.0);
            assert_eq!(history.loss[&probe.to_string()], s["loss_pct"]);
            let err = &history.stats[&errors.to_string()];
            assert_eq!(err["error_count"], 1);
            assert!(err["p95_ms"].is_null() && err["jitter_ms"].is_null() && err["loss_pct"].is_null());
            assert!(!history.loss.contains_key(&errors.to_string()));
            assert!(history.ping.iter().all(|row| row.task_id != errors));
            assert_eq!(history.loss[&lost.to_string()], 100.0);
            assert!(history.stats[&lost.to_string()]["avg_ms"].is_null());
        }
        let empty = app.db.ping_records(id, now + 200, 60).unwrap();
        assert!(empty.ping.is_empty() && empty.stats.is_empty() && empty.loss.is_empty());
    }
}
