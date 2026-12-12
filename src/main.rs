//! monitor-hub: collects from monitor agents and serves the panel.
//!
//! No configuration is required to start. Everything beyond the listen address
//! and the database path is configured in the panel and stored in SQLite,
//! leaving no config file to track and no secrets in plaintext TOML.

mod agent_ws;
mod api;
mod auth;
mod backup;
mod db;
mod frontend;
mod maintenance;
mod notify;
mod offline_upgrade;
mod pairing;
mod rollout;
#[cfg(test)]
mod rollout_e2e;
mod security;
mod terminal;
mod weekly;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result};
use axum::extract::{Path, State};
use axum::http::{header, Extensions, HeaderMap, StatusCode, Version};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::Router;
use chrono::Local;
#[cfg(unix)]
use tokio::signal::unix::{signal, SignalKind};
use tower_http::compression::Predicate;
use tracing::{info, warn};

use agent_ws::Agent;
use db::Db;

pub type Shared = Arc<App>;

pub struct App {
    pub db: Db,
    /// Every connected agent: its outbound channel, the session that opened it,
    /// and its latest report. A single map, since connectivity and current
    /// figures are one fact about a node rather than two. See `agent_ws`.
    agent_limits: Mutex<agent_ws::Limits>,
    pub agents: RwLock<HashMap<i64, Agent>>,
    /// Last rendered node list per audience, `[public, admin]`, with the
    /// millisecond it was built. Shared by every browser stream so viewers do
    /// not multiply the query load. See `api::live_snapshot`.
    pub(crate) snapshot: [Mutex<api::live_delta::Snapshot>; 4],
    weekly: Mutex<Option<weekly::Cache>>,
    pub throttle: auth::Throttle,
    /// Failed agent registrations, counted separately from failed sign-ins: the
    /// two have different threat models, and a batch install run with a stale
    /// key must not lock the operator out of the panel.
    pub registrations: auth::Throttle,
    /// Browser terminal sessions waiting for output from an agent.
    pub terminals: terminal::Registry,
    pub http: reqwest::Client,
    // The release pin is embedded in the Hub. Each immutable, verified image is
    // shared by all downloads for this process and disappears on a Hub upgrade.
    agent_images: [tokio::sync::OnceCell<axum::body::Bytes>; 2],
    #[cfg(test)]
    agent_fixture_sha256: Option<String>,
    relay_slots: Arc<tokio::sync::Semaphore>,
    /// Public base URL when `--site` was given, empty otherwise. In the default
    /// case the hub is reached at whatever ip:port the browser used and the
    /// panel falls back to its own origin. Behind a reverse proxy it must be
    /// set, or a loopback listener would place 127.0.0.1 in the install commands
    /// the panel builds.
    pub site: String,
    /// Parent directory containing one folder per installed public theme.
    pub themes: PathBuf,
    /// Alerts on their way out; see `notify::send`.
    pub notes: tokio::sync::mpsc::Sender<notify::Note>,
}

impl App {
    fn new(db: Db, site: String, themes: PathBuf, notes: tokio::sync::mpsc::Sender<notify::Note>) -> Self {
        Self {
            db,
            agent_limits: Mutex::default(),
            agents: RwLock::default(),
            snapshot: Default::default(),
            weekly: Mutex::default(),
            throttle: auth::Throttle::default(),
            registrations: auth::Throttle::default(),
            terminals: terminal::Registry::default(),
            agent_images: Default::default(),
            #[cfg(test)]
            agent_fixture_sha256: None,
            relay_slots: Arc::new(tokio::sync::Semaphore::new(RELAY_SLOTS)),
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(15))
                .build()
                .expect("http client"),
            site,
            themes,
            notes,
        }
    }

    #[cfg(test)]
    pub fn for_test(db: Db) -> Self {
        // Nothing delivers in tests; `notify::send` drops into the closed channel.
        Self::new(db, String::new(), PathBuf::from("themes"), tokio::sync::mpsc::channel(1).0)
    }

    pub fn public_page(&self) -> rusqlite::Result<bool> {
        Ok(self.db.setting("public_page")?.as_deref() != Some("off"))
    }

    /// Whether a session cookie may be marked Secure. With `--site` this follows
    /// its scheme; without one the hub does not know the address it was reached
    /// on and must rely on the request: a TLS-terminating proxy sets
    /// `X-Forwarded-Proto`, while a hub answering plain HTTP directly has no such
    /// header. Marking the cookie Secure over plain HTTP would cause the browser
    /// to discard the session.
    ///
    /// The header is supplied by the trusted reverse proxy. Provisioning also
    /// checks it along with the request's Host/Origin; the listener must remain
    /// publicly unreachable so callers cannot bypass that proxy.
    pub fn secure_cookies(&self, headers: &HeaderMap) -> bool {
        if !self.site.is_empty() {
            return !self.site.starts_with("http://");
        }
        forwarded_proto(headers) == Some("https")
    }
}

/// The scheme the browser used, as reported by a reverse proxy. Chained proxies
/// append to the header, so the browser's own hop is the first value.
fn forwarded_proto(headers: &HeaderMap) -> Option<&str> {
    let chain = headers.get("x-forwarded-proto")?.to_str().ok()?;
    Some(chain.split(',').next()?.trim())
}

/// Where the agent binaries are published. Not a setting: redirecting it
/// implies a fork, which rebuilds this line anyway.
const AGENT_REPO: &str = "ClaraCora/Cagent";
const AGENT_UPDATER: &str = include_str!("../deploy/agent-updater.py");
const AGENT_PAIR: &str = include_str!("../deploy/agent-pair.py");

#[derive(serde::Deserialize)]
struct AgentPin {
    tag: String,
    sha256: HashMap<String, String>,
}

fn agent_pin() -> AgentPin {
    serde_json::from_str(include_str!("../agent.pin")).expect("valid bundled agent pin")
}

/// The one-line installer pasted onto a new VPS.
async fn install_script() -> Response {
    ([(header::CONTENT_TYPE, "text/x-shellscript")], include_str!("../install.sh")).into_response()
}

/// Where the hub fetches an agent release, behind the panel's GitHub proxy when
/// one is configured. The proxy belongs to the hub rather than to each install
/// command: a hub that cannot reach github.com cannot relay to any node, so the
/// answer is the same for all of them.
///
/// This URL is fetched on an anonymous request, so setting it redirects that
/// path. The relay bounds concurrent responses and verifies a cache miss before use.
fn release_url(app: &App, arch: &str) -> String {
    let tag = agent_pin().tag;
    proxied(
        app,
        format!(
            "https://github.com/{AGENT_REPO}/releases/download/{tag}/monitor-agent-{arch}-unknown-linux-musl"
        ),
    )
}

/// Places the panel's GitHub proxy in front of a github.com URL when one is
/// set. Shared by the agent relay and the theme updater: a hub that cannot reach
/// github.com for one cannot reach it for the other.
pub fn proxied(app: &App, url: String) -> String {
    match app.db.get("github_proxy").filter(|v| !v.trim().is_empty()) {
        Some(proxy) => format!("{}/{url}", proxy.trim().trim_end_matches('/')),
        None => url,
    }
}

/// Bound anonymous egress while allowing a normal 1 + 19 rollout. A successful
/// download populates one verified image per architecture for the life of the Hub.
const RELAY_SLOTS: usize = 32;

/// Longest a relay may hold its permit.
///
/// Deliberately generous, since a node on a slow link must still transfer
/// 1.8 MB; what it rules out is a transfer that never completes.
const RELAY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(180);

/// Holds a relay permit until the last byte has been sent. The handler returns
/// once the response head is built, so a permit dropped there would gate only
/// the fetch and leave the transfer -- the expensive part -- unbounded.
///
/// The permit is not held here, because "until the last byte" has no upper bound
/// of its own: a client that stops reading leaves hyper unable to flush, hyper
/// then stops polling this stream, and a deadline checked in `poll_next` would
/// never run -- nor would the upstream timeout on the reqwest body, which is
/// equally poll-driven. Four connections that accept the response and never read
/// it would hold all four slots for as long as they remained open, and
/// `/agent/{arch}` is the path every node installs through. The permit therefore
/// belongs to a task with its own timer, and this end of the channel -- dropped
/// with the body, whether it completed or the connection died -- releases it
/// early.
struct Metered<S> {
    inner: S,
    _done: tokio::sync::oneshot::Sender<()>,
}

/// Wraps `inner` and parks `permit` on a task that releases it when the body is
/// dropped or [`RELAY_DEADLINE`] elapses, whichever comes first.
fn metered<S>(inner: S, permit: tokio::sync::OwnedSemaphorePermit) -> Metered<S> {
    let (_done, body_gone) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        // Either arm ends the task, which drops the permit. `body_gone` resolves
        // as an error the moment the sender is dropped, which is the signal.
        let _permit = permit;
        let _ = tokio::time::timeout(RELAY_DEADLINE, body_gone).await;
    });
    Metered { inner, _done }
}

impl<S: futures_core::Stream + Unpin> futures_core::Stream for Metered<S> {
    type Item = S::Item;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::pin::Pin::new(&mut self.inner).poll_next(cx)
    }
}

/// The digest is bundled in this Hub release, independently of any download
/// proxy. Buffer under a hard limit and verify before exposing a single byte.
async fn verified_agent(app: &App, arch: &str) -> Result<Vec<u8>> {
    use sha2::Digest;
    let pin = agent_pin();
    let expected = pin.sha256.get(arch).ok_or_else(|| anyhow::anyhow!("unknown architecture"))?;
    #[cfg(test)]
    let expected = app.agent_fixture_sha256.as_ref().unwrap_or(expected);
    let mut response = app
        .http
        .get(release_url(app, arch))
        .timeout(std::time::Duration::from_secs(120))
        .send()
        .await?
        .error_for_status()?;
    const MAX_BINARY: usize = 16 * 1024 * 1024;
    anyhow::ensure!(
        response.content_length().is_none_or(|size| size <= MAX_BINARY as u64),
        "agent binary exceeds size limit"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(bytes.len() + chunk.len() <= MAX_BINARY, "agent binary exceeds size limit");
        bytes.extend_from_slice(&chunk);
    }
    anyhow::ensure!(
        hex::encode(sha2::Sha256::digest(&bytes)) == *expected,
        "Agent SHA-256 校验失败，已拒绝下载；请检查 GitHub 下载代理"
    );
    Ok(bytes)
}

async fn agent_checksum(Path(arch): Path<String>) -> Response {
    match agent_pin().sha256.get(&arch) {
        Some(hash) => ([(header::CONTENT_TYPE, "text/plain")], hash.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn agent_binary(State(app): State<Shared>, Path(arch): Path<String>) -> Response {
    let index = match arch.as_str() {
        "x86_64" => 0,
        "aarch64" => 1,
        _ => return (StatusCode::NOT_FOUND, "unknown architecture").into_response(),
    };
    let Ok(permit) = app.relay_slots.clone().try_acquire_owned() else {
        return (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "3")], "download busy")
            .into_response();
    };
    let image = app.agent_images[index]
        .get_or_try_init(|| async { verified_agent(&app, &arch).await.map(axum::body::Bytes::from) });
    match tokio::time::timeout(std::time::Duration::from_secs(120), image).await {
        Ok(Ok(bytes)) => (
            [(header::CONTENT_TYPE, "application/octet-stream"), (header::CACHE_CONTROL, "no-store")],
            axum::body::Body::from_stream(metered(
                axum::body::Body::from(bytes.clone()).into_data_stream(),
                permit,
            )),
        )
            .into_response(),
        Ok(Err(e)) => (StatusCode::BAD_GATEWAY, format!("agent download refused: {e}")).into_response(),
        Err(_) => (StatusCode::GATEWAY_TIMEOUT, "agent download timed out").into_response(),
    }
}

// ---- startup ----

struct Args {
    listen: SocketAddr,
    /// True when `--listen` was omitted, the only case where a refused v6
    /// wildcard may fall back to v4 silently: an explicitly named address is
    /// taken literally.
    listen_defaulted: bool,
    database: String,
    reset_password: bool,
    check_db: bool,
    maintenance: Option<(maintenance::Action, i64)>,
    maintenance_output: Option<PathBuf>,
    site: String,
    themes: PathBuf,
}

/// The default listen address. A v6 wildcard also accepts IPv4 through
/// v4-mapped addresses, so one socket serves both -- but only where the kernel
/// permits it: `bindv6only=1` makes it v6-only and drops every IPv4 node, and a
/// kernel booted with `ipv6.disable=1` has no `/proc/sys/net/ipv6` and cannot
/// bind the address at all.
///
/// The proc read is justified because the failure is silent at both ends: a
/// v6-only node has no route to an IPv4 address, so it simply never connects.
fn default_listen() -> &'static str {
    match std::fs::read_to_string("/proc/sys/net/ipv6/bindv6only") {
        Ok(flag) if flag.trim() == "0" => "[::]:28080",
        _ => "0.0.0.0:28080",
    }
}

fn parse_args() -> Result<Args> {
    let mut listen = None;
    let mut database = None;
    let mut maintenance = None;
    let mut maintenance_output = None;
    let mut reset_password = false;
    let mut check_db = false;
    let mut site = String::new();
    let mut themes = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().unwrap_or_default();
        match arg.as_str() {
            "--listen" => listen = Some(value()),
            "--db" => {
                anyhow::ensure!(database.is_none(), "duplicate --db");
                database = Some(value());
            }
            "--maintenance-grant" | "--maintenance-revoke" | "--maintenance-offline" => {
                anyhow::ensure!(maintenance.is_none(), "choose exactly one maintenance action and node");
                let node: i64 = value().parse().context("expected a positive node ID")?;
                anyhow::ensure!(node > 0, "expected a positive node ID");
                let action = match arg.as_str() {
                    "--maintenance-grant" => maintenance::Action::Grant,
                    "--maintenance-revoke" => maintenance::Action::Revoke,
                    _ => maintenance::Action::Offline,
                };
                maintenance = Some((action, node));
            }
            "--maintenance-output" => {
                anyhow::ensure!(maintenance_output.is_none(), "duplicate --maintenance-output");
                maintenance_output = Some(PathBuf::from(value()));
            }
            "--reset-password" => reset_password = true,
            "--check-db" => check_db = true,
            "--site" => site = value(),
            "--themes" => themes = Some(PathBuf::from(value())),
            "-h" | "--help" => {
                println!(
                    "monitor-hub {}\n\n\
                     Usage: monitor-hub [--check-db] [--reset-password] [--listen [::]:28080] [--db monitor.db] [--themes themes] [--site https://hub.example.com]\n\n\
                     Linux root: monitor-hub --db /path/monitor.db --maintenance-offline NODE_ID\n\
                     Linux root: monitor-hub --db /path/monitor.db --maintenance-revoke NODE_ID\n\
                     Linux root: monitor-hub --db /path/monitor.db --maintenance-grant NODE_ID --site https://hub.example.com --maintenance-output /root/node.json\n\n\
                     --listen defaults to [::]:28080, one socket serving IPv6 and IPv4\n\
                     both; where the kernel has no dual-stack sockets it is 0.0.0.0:28080.\n\
                     --themes defaults to a themes/ directory beside the database.\n\
                     --site is only needed behind a reverse proxy, where the address the\n\
                     panel is reached on is not the one agents should use. Left out, the\n\
                     hub answers on whatever ip:port it is asked, and the panel builds\n\
                     install commands from the address in the browser's bar.",
                    env!("CARGO_PKG_VERSION")
                );
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument: {other}"),
        }
    }
    anyhow::ensure!(
        maintenance_output.is_some() == matches!(maintenance, Some((maintenance::Action::Grant, _))),
        "--maintenance-grant requires one --maintenance-output file; other operations accept none"
    );
    if let Some((action, _)) = maintenance {
        anyhow::ensure!(
            database.as_ref().is_some_and(|path| std::path::Path::new(path).is_absolute()),
            "maintenance requires --db /absolute/path/to/existing.db"
        );
        anyhow::ensure!(
            !reset_password && !check_db && listen.is_none() && themes.is_none(),
            "maintenance cannot start the server or another operation"
        );
        anyhow::ensure!(
            action != maintenance::Action::Grant || api::https_domain(&site).is_some(),
            "signing a node requires --site https://hub.example.com"
        );
    }
    let database = database.unwrap_or_else(|| "monitor.db".to_owned());
    let listen_defaulted = listen.is_none();
    let listen: SocketAddr = listen.unwrap_or_else(|| default_listen().to_owned()).parse()?;
    let themes = themes.unwrap_or_else(|| {
        std::path::Path::new(&database).parent().unwrap_or_else(|| std::path::Path::new(".")).join("themes")
    });
    Ok(Args {
        listen,
        listen_defaulted,
        database,
        reset_password,
        check_db,
        maintenance,
        maintenance_output,
        site: site.trim_end_matches('/').to_owned(),
        themes,
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("MONITOR_LOG")
                .unwrap_or_else(|_| "monitor_hub=info,tower_http=warn".into()),
        )
        .init();

    let args = parse_args()?;
    if let Some((action, node)) = args.maintenance {
        maintenance::local_root(
            &args.database,
            action,
            node,
            &args.site,
            args.maintenance_output.as_deref(),
        )?;
        println!("Maintenance policy updated for node {node}.");
        return Ok(());
    }
    if args.check_db {
        anyhow::ensure!(std::path::Path::new(&args.database).is_file(), "database does not exist");
        let db = Db::open(&args.database)?;
        let nodes = db.nodes()?;
        db.ping_tasks()?;
        db.stats()?;
        println!("Database opens successfully: {} nodes", nodes.len());
        return Ok(());
    }
    if args.reset_password {
        anyhow::ensure!(
            std::path::Path::new(&args.database).is_file(),
            "数据库不存在；请用 --db 指定 Hub 的现有数据库"
        );
        let db = Db::open(&args.database)?;
        let password = auth::random_token()[..24].to_owned();
        db.recover_password(&auth::hash_password(&password)?)?;
        println!("应急密码登录已开启，所有旧登录已撤销。新密码仅显示一次：{password}");
        return Ok(());
    }
    std::fs::create_dir_all(&args.themes)?;
    let (notes, inbox) = tokio::sync::mpsc::channel(notify::QUEUE);
    let app = Arc::new(App::new(Db::open(&args.database)?, args.site.clone(), args.themes, notes));
    let url = advertised_url(&args.site, args.listen);
    first_run(&app, &url)?;
    if exposed_over_plain_http(&url) {
        warn!(
            "this hub answers plain HTTP at {url}; sessions and agent tokens travel in the clear. \
             Put it behind a TLS reverse proxy -- the panel builds install commands from the \
             browser's own address, so nothing here has to change -- then --listen 127.0.0.1:PORT \
             so this port is no longer reachable in the clear"
        );
    }
    // The warning above derives from --site, the address the operator
    // advertises. This one derives from the socket actually open, and the two
    // diverge in the deployment that needs it most: `--site https://...` with
    // --listen left at its wildcard default prints nothing while the port answers
    // plain HTTP to anyone who finds it. The provisioning gate in `api` and the
    // X-Forwarded-Proto cookie flag both assume the proxy cannot be bypassed.
    else if !args.listen.ip().is_loopback() {
        warn!(
            "listening on {} in the clear. If a TLS proxy fronts this hub, callers can still reach \
             this port directly and set their own X-Forwarded-Proto -- --listen 127.0.0.1:{} so the \
             proxy is the only way in",
            args.listen,
            args.listen.port()
        );
    }
    // Checked once here, because the answer is static: `provisioning_allowed`
    // measures every request against --site, so a value that is not an https
    // domain permanently refuses adding and installing nodes however the panel is
    // reached. That refusal names the browser's address and the reverse proxy,
    // both of which are correct here, while the debug line naming --site is off
    // at the default log level. A warning rather than a fatal error: the hub
    // still serves everything else, and an operator upgrading into this check
    // should not lose a running hub. `install-hub.sh` refuses the same values
    // where they are entered.
    if !args.site.is_empty() && api::https_domain(&args.site).is_none() {
        warn!(
            "--site {} is not an https domain entry, so adding and installing nodes will be refused \
             however the panel is reached: it has to be https://, a domain rather than an address, \
             and nothing after the host",
            args.site
        );
    }

    tokio::spawn(housekeeping(app.clone()));
    tokio::spawn(rollout::watch(app.clone()));
    tokio::spawn(notify::deliver(app.clone(), inbox));
    tokio::spawn(notify::watch(app.clone()));

    let router = Router::new()
        // Agents.
        .route("/api/agent/ws", get(agent_ws::handler))
        .route("/api/agent/register", get(api::registration_status).post(api::agent_register))
        .route("/install.sh", get(install_script))
        .route(
            "/agent-updater.py",
            get(|| async { ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], AGENT_UPDATER) }),
        )
        .route("/agent-updater.py/sha256", get(|| async { auth::sha256(AGENT_UPDATER) }))
        .route(
            "/agent-pair.py",
            get(|| async { ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], AGENT_PAIR) }),
        )
        .route("/api/agent/upgrade", post(rollout::poll))
        .route("/api/agent-upgrades", get(rollout::status).post(rollout::start))
        .route("/agent/{arch}", get(agent_binary))
        .route("/agent/{arch}/sha256", get(agent_checksum))
        // Read paths; the public page reaches these unauthenticated.
        .route("/healthz", get(api::healthz))
        .route("/api/me", get(api::me))
        .route("/api/auth/session", get(api::session_status))
        .route("/api/visitor", get(api::visitor))
        .route("/api/visitor-log", get(api::visitor_log).delete(api::clear_visitor_log))
        .route("/api/nodes", get(api::nodes))
        .route("/api/traffic/weekly", get(weekly::get))
        .route("/api/nodes/{id}/metrics", get(api::metrics))
        .route("/api/ws", get(api::live_ws))
        .route("/api/terminal/ws", get(terminal::handler))
        .route("/api/terminal/access", get(terminal::access))
        .route("/api/terminal/history", get(terminal::history))
        .route("/api/nodes/{id}/terminal", axum::routing::put(terminal::policy))
        // Sign-in.
        .route("/api/auth/login", post(auth::login))
        .route("/api/auth/logout", post(auth::logout))
        .route("/api/auth/github", get(auth::github_start))
        .route("/api/auth/github/callback", get(auth::github_callback))
        // Panel.
        .route("/api/nodes", post(api::create_node))
        .route("/api/register-window", post(api::open_register).delete(api::close_register))
        .route("/api/nodes/order", put(api::reorder_nodes))
        .route("/api/nodes/{id}", put(api::update_node).delete(api::delete_node))
        .route("/api/nodes/{id}/token", get(api::install_token).post(api::reset_token))
        .route("/api/nodes/{id}/maintenance", post(maintenance::policy))
        .route("/api/nodes/{id}/maintenance/pair-command", post(pairing::issue))
        .route(
            "/api/nodes/{id}/maintenance/redeem",
            post(pairing::redeem).layer(axum::extract::DefaultBodyLimit::max(4096)),
        )
        .route("/api/nodes/{id}/offline-upgrade-command", get(offline_upgrade::command))
        .route("/api/nodes/{id}/traffic", put(api::patch_traffic))
        .route("/api/ping-tasks", get(api::ping_tasks).post(api::save_ping_task))
        .route("/api/ping-tasks/{id}", delete(api::delete_ping_task))
        .route("/api/sessions", get(api::sessions))
        .route("/api/sessions/{id}", delete(api::delete_session))
        .route("/api/settings", get(api::settings).put(api::save_settings))
        .route("/api/notify/test", post(notify::test))
        .route("/api/notify/history", get(notify::history))
        .route("/api/notify/{id}/retry", post(notify::retry))
        .route("/api/themes", get(api::themes))
        .route("/api/themes/{short}", delete(api::delete_theme))
        .route("/api/themes/{short}/preview", get(api::theme_preview))
        .route("/api/themes/{short}/update", post(api::update_theme))
        .route("/api/db", get(api::db_stats))
        .route("/api/db/backup", get(api::db_backup))
        .route("/api/db/vacuum", post(api::db_vacuum))
        .fallback(frontend::serve)
        // A report is a few hundred bytes; anything larger is not a report.
        .layer(tower_http::limit::RequestBodyLimitLayer::new(64 * 1024))
        // The two chunked uploads, merged after that layer rather than beneath
        // it. They raise the ceiling on a single request -- one 4 MiB piece --
        // not on the file behind it: a 256 MiB backup arrives as 64 such
        // requests, so no reverse proxy needs to know the database size. The
        // whole-file ceilings live on `total` and are checked before the first
        // byte is sent.
        .merge(
            Router::new()
                .route("/api/db/restore", post(api::db_restore))
                .route("/api/db/restore/{id}", get(api::restore_status).delete(api::restore_cancel))
                .route("/api/db/restore/{id}/apply", post(api::restore_apply))
                .route("/api/nodes/{id}/renew", post(api::renew_node))
                .route("/api/nodes/{id}/renewals", get(api::renewals))
                .route("/api/themes", post(api::upload_theme))
                .layer(tower_http::limit::RequestBodyLimitLayer::new(api::MAX_CHUNK))
                .with_state(app.clone()),
        )
        // Excludes the agent binary and database backups: both are already
        // compressed and both are megabytes, so deflating them would consume the
        // cores argon2 and the SQLite writer share for no gain.
        .layer(
            tower_http::compression::CompressionLayer::new().compress_when(
                tower_http::compression::predicate::DefaultPredicate::new()
                    .and(tower_http::compression::predicate::NotForContentType::const_new(
                        "application/octet-stream",
                    ))
                    .and(|status: StatusCode, _: Version, _: &HeaderMap, _: &Extensions| {
                        status != StatusCode::SWITCHING_PROTOCOLS
                    }),
            ),
        )
        .layer(axum::middleware::from_fn_with_state(app.clone(), auth::browser_guard))
        .with_state(app);

    let listener = match tokio::net::TcpListener::bind(args.listen).await {
        Ok(listener) => listener,
        // A host that refuses the dual-stack wildcard must still start, and on
        // such a host IPv4 is all there is to serve.
        Err(e) if args.listen_defaulted && args.listen.is_ipv6() => {
            let v4 = SocketAddr::from(([0, 0, 0, 0], args.listen.port()));
            warn!("could not bind {} ({e}); falling back to {v4}", args.listen);
            tokio::net::TcpListener::bind(v4).await?
        }
        Err(e) => return Err(e.into()),
    };
    info!("listening on {} ({url})", listener.local_addr()?);
    axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

/// Waits for whichever stop signal arrives first. SIGTERM is the significant
/// one: it is how systemd stops a service, and without handling it a deploy
/// terminates the hub outright rather than letting it finish in-flight
/// requests.
async fn shutdown() {
    // SIGTERM can always be registered; a failure here indicates a broken
    // runtime, and falling back to Ctrl-C alone would reinstate the problem
    // described above.
    #[cfg(unix)]
    {
        let mut term = signal(SignalKind::terminate()).expect("listen for SIGTERM");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
    info!("shutting down");
}

/// The address printed at startup: `--site` when given, otherwise the listen
/// address with any wildcard resolved to a concrete one, since
/// `http://0.0.0.0:28080` cannot be opened in a browser.
fn advertised_url(site: &str, listen: SocketAddr) -> String {
    if !site.is_empty() {
        return site.to_owned();
    }
    let ip =
        if listen.ip().is_unspecified() { outbound_ip().unwrap_or_else(|| listen.ip()) } else { listen.ip() };
    format!("http://{}", SocketAddr::new(ip, listen.port()))
}

/// This host's own address on its outbound route. Asking the kernel to route a
/// datagram it never sends is the cheapest way to select one interface among
/// several, and it answers without any network traffic. Behind NAT it yields the
/// private address, since the hub cannot know its public one, which is why
/// install-hub.sh prints the address it looked up instead.
fn outbound_ip() -> Option<IpAddr> {
    [("0.0.0.0:0", "1.1.1.1:80"), ("[::]:0", "[2606:4700:4700::1111]:80")].into_iter().find_map(
        |(bind, route_to)| {
            let socket = std::net::UdpSocket::bind(bind).ok()?;
            socket.connect(route_to).ok()?;
            socket.local_addr().ok().map(|addr| addr.ip())
        },
    )
}

/// True when the hub's own address transmits cookies and tokens in the clear.
/// Plain HTTP to loopback is local development; to anything else it means the
/// session cookie is readable by every intermediate hop.
///
/// A hub behind a TLS-terminating proxy or tunnel is excluded by either route:
/// `--site` is then the https:// address even though the listener speaks plain
/// HTTP, and without one the listener is on loopback, unreachable by others.
fn exposed_over_plain_http(site: &str) -> bool {
    let Some(rest) = site.strip_prefix("http://") else {
        return false;
    };
    !host_is_loopback(rest)
}

/// Loopback test over an `authority` such as `example.com:8080` or `[::1]:8080`.
/// IPv6 literals are bracketed, so the port is not split off at the first
/// colon.
fn host_is_loopback(authority: &str) -> bool {
    let authority = authority.split('/').next().unwrap_or("");
    // RFC 3986 places userinfo before the host, so `127.0.0.1:28080@example.com`
    // reads as loopback to any check splitting at the first colon while the
    // browser resolves the name that follows -- and this decides whether the
    // plaintext warning is printed at all. `provisioning_allowed` parses --site
    // with reqwest::Url and strips it there; both must agree.
    let authority = authority.rsplit('@').next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    };
    // Parsed rather than prefix-matched: `127.example.com` is a registered name
    // resolving wherever its owner points it, and reading it as loopback would
    // suppress the only warning that the cookie travels in the clear.
    host.is_empty() || host == "localhost" || host.parse::<IpAddr>().is_ok_and(|a| a.is_loopback())
}

/// Prints a one-time admin password when the database is first created, since a
/// fresh hub is otherwise inaccessible until GitHub is configured.
fn first_run(app: &App, url: &str) -> Result<()> {
    if app.db.get("admin_password_hash").is_some() || app.db.get("password_login").as_deref() == Some("off") {
        return Ok(());
    }
    let password = auth::random_token()[..24].to_owned();
    app.db.set("admin_password_hash", &auth::hash_password(&password)?)?;
    println!(
        "\n  Monitor hub is ready.\n\n  \
         Sign in at {url}/clara\n  \
         Emergency password: {password}\n\n  \
         This is shown once. Change it, and set up GitHub sign-in, under Security.\n"
    );
    Ok(())
}

/// Expires sessions, trims history and sends the daily
/// expiry digest, once an hour.
async fn housekeeping(app: Shared) {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(3_600));
    loop {
        ticker.tick().await;
        if let Err(e) = api::cleanup_restore_uploads(&app) {
            warn!("staged upload cleanup failed: {e:#}");
        }
        let prune_app = app.clone();
        match tokio::task::spawn_blocking(move || prune_app.db.prune(prune_app.db.retention_days())).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => warn!("pruning history failed: {e:#}"),
            Err(e) => warn!("pruning task failed: {e}"),
        }
        if let Err(e) = app.db.expire_sessions() {
            warn!("expiring sessions failed: {e:#}");
        }
        match notify::expiry_digest(&app, Local::now()) {
            Ok(Some(_)) => {}
            Ok(None) => {}
            Err(e) => warn!("expiry digest failed: {e:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{StatusCode, Uri};

    #[test]
    fn restarting_never_reenables_an_explicitly_disabled_password() {
        let app = app("https://hub.example.com");
        app.db.set("password_login", "off").unwrap();
        first_run(&app, "https://hub.example.com").unwrap();
        assert!(app.db.get("admin_password_hash").is_none());
        assert_eq!(app.db.get("password_login").as_deref(), Some("off"));
    }

    fn app(site: &str) -> App {
        App::new(
            Db::open(":memory:").unwrap(),
            site.into(),
            PathBuf::from("themes"),
            tokio::sync::mpsc::channel(1).0,
        )
    }

    /// A request as a reverse proxy would forward it, or as it arrives with none
    /// in front.
    fn proto(forwarded: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(scheme) = forwarded {
            headers.insert("x-forwarded-proto", scheme.parse().unwrap());
        }
        headers
    }

    /// Whichever wildcard this kernel supports must parse and carry the default
    /// port; a typo here would surface only as a refused bind at startup.
    #[test]
    fn the_default_listener_is_a_wildcard_on_the_default_port() {
        let addr: SocketAddr = default_listen().parse().expect("the default must parse");
        assert!(addr.ip().is_unspecified(), "{addr}");
        assert_eq!(addr.port(), 28_080);
    }

    #[tokio::test]
    async fn an_unknown_api_path_is_a_404_not_the_single_page_app() {
        let app = Arc::new(app("http://localhost:8080"));
        let spa = |p: &str| {
            frontend::serve(
                State(app.clone()),
                axum::extract::ConnectInfo("127.0.0.1:80".parse().unwrap()),
                HeaderMap::new(),
                p.parse::<Uri>().unwrap(),
            )
        };

        // The case that would conceal a misconfigured OAuth callback.
        assert_eq!(spa("/api/oauth_callback?code=x").await.status(), StatusCode::NOT_FOUND);
        assert_eq!(spa("/api/nope").await.status(), StatusCode::NOT_FOUND);
        assert_eq!(spa("/api").await.status(), StatusCode::NOT_FOUND);

        // Client-side routes still fall through to the app.
        assert_eq!(spa("/clara").await.status(), StatusCode::OK);
        assert_eq!(spa("/").await.status(), StatusCode::OK);
        // A path merely beginning with "api" is not an API path.
        assert_eq!(spa("/apiary").await.status(), StatusCode::OK);
    }

    /// A build writes hashed filenames under `assets/`, so a miss there means a
    /// With the status page closed, its shell stops being served to anonymous
    /// callers at all: every theme path redirects to the panel, which is the
    /// only page left that can sign them in.
    #[tokio::test]
    async fn a_closed_status_page_redirects_anonymous_visitors_to_the_panel() {
        let app = Arc::new(app("http://localhost:8080"));
        app.db.set("public_page", "off").unwrap();
        let spa = |p: &str| {
            frontend::serve(
                State(app.clone()),
                axum::extract::ConnectInfo("127.0.0.1:80".parse().unwrap()),
                HeaderMap::new(),
                p.parse::<Uri>().unwrap(),
            )
        };

        for path in ["/", "/node/3"] {
            let response = spa(path).await;
            assert_eq!(response.status(), StatusCode::SEE_OTHER, "{path} must redirect");
            assert_eq!(response.headers()["location"], "/clara");
        }
        assert_eq!(spa("/clara").await.status(), StatusCode::OK, "the panel itself stays reachable");
        assert_eq!(spa("/api/nope").await.status(), StatusCode::NOT_FOUND, "unknown APIs still 404");
    }

    /// The visitor log counts page views: the shell, once per (address,
    /// agent) inside the window, and never the assets beneath it.
    #[tokio::test]
    async fn a_page_view_is_logged_once_per_visitor() {
        let app = Arc::new(app("http://localhost:8080"));
        let peer = axum::extract::ConnectInfo("203.0.113.9:4000".parse::<std::net::SocketAddr>().unwrap());
        let ua = |name: &str| HeaderMap::from_iter([(header::USER_AGENT, name.parse().unwrap())]);
        let serve =
            |h: HeaderMap, p: &str| frontend::serve(State(app.clone()), peer, h, p.parse::<Uri>().unwrap());

        assert_eq!(serve(ua("First/1.0"), "/").await.status(), StatusCode::OK);
        assert_eq!(app.db.visitor_log().unwrap().len(), 1);
        assert_eq!(serve(ua("First/1.0"), "/").await.status(), StatusCode::OK);
        assert_eq!(app.db.visitor_log().unwrap().len(), 1, "a refresh inside the window is the same visit");

        let miss = serve(ua("Assets/3.0"), "/assets/index-STALE.js").await;
        assert_eq!(miss.status(), StatusCode::NOT_FOUND);
        assert_eq!(app.db.visitor_log().unwrap().len(), 1, "an asset is not a page view");

        assert_eq!(serve(ua("Second/2.0"), "/").await.status(), StatusCode::OK);
        assert_eq!(app.db.visitor_log().unwrap().len(), 2, "another agent is another visitor");
        assert_eq!(app.db.visitor_log().unwrap()[0]["ip"], "203.0.113.9");
    }

    /// A build writes hashed filenames under `assets/`, so a miss there means a
    /// tab left open across a deploy. Answering with index.html would hand a
    /// script tag HTML, failing on MIME type long after the request that caused
    /// it. Both bundles share the same fallback, so both must refuse.
    #[tokio::test]
    async fn a_missing_hashed_asset_is_a_404_not_the_single_page_app() {
        let app = Arc::new(app("http://localhost:8080"));
        let spa = |p: &str| {
            frontend::serve(
                State(app.clone()),
                axum::extract::ConnectInfo("127.0.0.1:80".parse().unwrap()),
                HeaderMap::new(),
                p.parse::<Uri>().unwrap(),
            )
        };

        assert_eq!(spa("/assets/index-STALE.js").await.status(), StatusCode::NOT_FOUND);
        assert_eq!(spa("/clara/assets/index-STALE.js").await.status(), StatusCode::NOT_FOUND);
        let flag = spa("/clara/flags/hk.svg").await;
        assert_eq!(flag.status(), StatusCode::OK);
        assert_eq!(flag.headers()["content-type"], "image/svg+xml");
        assert_eq!(spa("/clara/flags/unknown.svg").await.status(), StatusCode::NOT_FOUND);

        // A route merely beginning with those letters is still a route.
        assert_eq!(spa("/assetsomething").await.status(), StatusCode::OK);
        // A deep client route still reloads into the app.
        assert_eq!(spa("/node/7").await.status(), StatusCode::OK);
    }

    /// What determines the Secure flag: `--site` when set, otherwise the proxy in
    /// front -- the default ip:port deployment, where the hub does not know its
    /// own address.
    #[test]
    fn the_cookie_flag_follows_site_when_it_is_set_and_the_proxy_when_it_is_not() {
        // Local development: no Secure flag, or the browser discards the cookie
        // entirely.
        for local in ["http://127.0.0.1:28080", "http://localhost:28080", "http://[::1]:28080"] {
            assert!(!app(local).secure_cookies(&proto(None)), "{local}");
            assert!(!exposed_over_plain_http(local), "{local} is not exposed");
        }
        // A configured --site takes precedence over the request in both
        // directions: operator configuration outranks a client-settable header.
        assert!(app("https://hub.example.com").secure_cookies(&proto(Some("http"))));
        assert!(!app("http://hub.example.com").secure_cookies(&proto(Some("https"))));
        assert!(!exposed_over_plain_http("https://m.example.com"));
        // A registered name is not an address however it begins: reading one as
        // loopback would suppress the plaintext-cookie warning.
        assert!(exposed_over_plain_http("http://127.example.com"));
        assert!(exposed_over_plain_http("http://127.0.0.1.nip.io"));
        // Nor is userinfo an address: the host follows the '@', and reading the
        // part before it as loopback suppresses the same warning.
        assert!(exposed_over_plain_http("http://127.0.0.1:28080@hub.example.com"));
        assert!(!app("http://127.0.0.1:28080@hub.example.com").secure_cookies(&proto(None)));

        // Without --site the proxy's header is the only indication of scheme.
        let bare = app("");
        assert!(!bare.secure_cookies(&proto(None)), "plain HTTP, answered directly");
        assert!(bare.secure_cookies(&proto(Some("https"))));
        // Chained proxies append, so the browser's own hop is the first value.
        assert!(bare.secure_cookies(&proto(Some("https, http"))));
        assert!(!bare.secure_cookies(&proto(Some("http, https"))));
    }

    /// A hub serving in the clear must report it, and a wildcard listener is not
    /// an address anyone can open. Both concern the URL the hub advertises, which
    /// is `--site` only when one is set.
    #[test]
    fn the_advertised_url_resolves_a_wildcard_listener_and_defers_to_site() {
        let listen = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert_eq!(
            advertised_url("https://hub.example.com", listen("127.0.0.1:28080")),
            "https://hub.example.com"
        );
        assert_eq!(advertised_url("", listen("127.0.0.1:9911")), "http://127.0.0.1:9911");
        assert_eq!(advertised_url("", listen("[::1]:9911")), "http://[::1]:9911");
        // Genuinely in the clear: warn, and still no Secure flag, which is what
        // makes the warning worth printing.
        for remote in ["http://203.0.113.10:28080", "http://hub.example.com"] {
            assert!(!app(remote).secure_cookies(&proto(None)), "{remote}");
            assert!(exposed_over_plain_http(remote), "{remote} is exposed");
        }

        let resolved = advertised_url("", listen("0.0.0.0:28080"));
        assert!(resolved.starts_with("http://") && resolved.ends_with(":28080"), "{resolved}");
        // A host with no outbound route keeps the wildcard, there being nothing
        // else to print; anywhere else the wildcard must not appear.
        if outbound_ip().is_some() {
            assert!(!resolved.contains("0.0.0.0"), "{resolved}");
            assert!(exposed_over_plain_http(&resolved), "{resolved} is exposed");
        }
    }

    #[test]
    fn the_public_page_is_on_unless_it_is_switched_off() {
        let app = app("http://x");
        assert!(app.public_page().unwrap());
        app.db.set("public_page", "off").unwrap();
        assert!(!app.public_page().unwrap());
        app.db.set("public_page", "on").unwrap();
        assert!(app.public_page().unwrap());
    }

    /// A stream that ends immediately, standing in for a release.
    struct Nothing;

    impl futures_core::Stream for Nothing {
        type Item = ();

        fn poll_next(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<()>> {
            std::task::Poll::Ready(None)
        }
    }

    /// The gate is worthless if the permit is released when the handler returns:
    /// the head is built in microseconds while the 1.8 MB behind it is the cost.
    /// The permit therefore outlives the handler, and -- since "until the last
    /// byte" is the client's decision -- no longer than RELAY_DEADLINE.
    #[tokio::test(start_paused = true)]
    async fn a_relay_permit_follows_the_body_but_not_past_the_deadline() {
        let gate = Arc::new(tokio::sync::Semaphore::new(RELAY_SLOTS));
        let queued: Vec<_> =
            (1..RELAY_SLOTS).map(|_| gate.clone().try_acquire_owned().expect("up to the limit")).collect();
        let body = metered(Nothing, gate.clone().try_acquire_owned().expect("the last slot"));
        tokio::task::yield_now().await;
        assert!(gate.clone().try_acquire_owned().is_err(), "the request past the limit must be refused");

        // A body that ends, or a connection that dies, returns the slot
        // immediately rather than waiting out the deadline.
        drop(body);
        tokio::task::yield_now().await;
        let finished = gate.clone().try_acquire_owned().expect("a finished download gives its slot back");
        drop(finished);

        // A client that accepts the response and then reads nothing never polls
        // the body, so the body cannot time itself out. Only an independent timer
        // can, which is why the permit does not travel with it.
        let stalled = metered(Nothing, gate.clone().try_acquire_owned().expect("the last slot"));
        tokio::task::yield_now().await;
        assert!(gate.clone().try_acquire_owned().is_err());
        tokio::time::advance(RELAY_DEADLINE + std::time::Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(
            gate.clone().try_acquire_owned().is_ok(),
            "a transfer that never finishes still gives its slot back"
        );
        drop((stalled, queued));
    }

    /// The proxy is a hub setting rather than an install-command argument, so
    /// this is the only place the URL is built. A trailing slash in the setting
    /// must not become a double slash the proxy will not match.
    #[test]
    fn a_github_proxy_prefixes_the_release_url_and_an_empty_one_does_not() {
        let app = app("");
        let direct = release_url(&app, "x86_64");
        assert!(direct.starts_with("https://github.com/ClaraCora/Cagent/releases/"), "{direct}");

        for set in ["https://ghfast.top", "https://ghfast.top/", "  https://ghfast.top/  "] {
            app.db.set("github_proxy", set).unwrap();
            assert_eq!(release_url(&app, "x86_64"), format!("https://ghfast.top/{direct}"), "{set:?}");
        }
        // Cleared in the panel, which stores an empty string rather than removing
        // the row.
        app.db.set("github_proxy", "").unwrap();
        assert_eq!(release_url(&app, "x86_64"), direct);
    }

    #[tokio::test]
    async fn a_proxy_cannot_replace_the_agent_installed_as_root() {
        let app = app("");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().fallback(|| async { "tampered agent binary" }))
                .await
                .unwrap();
        });
        app.db.set("github_proxy", &format!("http://{address}")).unwrap();
        let error = verified_agent(&app, "x86_64").await.unwrap_err();
        assert!(error.to_string().contains("SHA-256"));
        server.abort();
    }

    #[test]
    fn first_run_sets_a_password_once_and_leaves_it_alone_after() {
        let app = app("http://x");
        first_run(&app, "http://x").unwrap();
        let hash = app.db.get("admin_password_hash").unwrap();
        assert!(hash.starts_with("$argon2"));
        first_run(&app, "http://x").unwrap();
        assert_eq!(app.db.get("admin_password_hash").unwrap(), hash, "must not rotate on restart");
    }
}
