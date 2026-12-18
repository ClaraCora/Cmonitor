//! SQLite storage. Short operations share one writer. Long history scans use a
//! separate WAL reader on file-backed databases so reports can keep committing.

pub(crate) mod billing;
mod restore_credentials;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use anyhow::{Context, Result};
use chrono::{Datelike, Local, NaiveDate, Utc};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use tracing::info;

pub struct Db {
    writer: Mutex<Connection>,
    history: Option<Mutex<Connection>>,
}

#[derive(Default, Serialize)]
pub struct PingHistory {
    pub ping: Vec<PingPoint>,
    pub loss: serde_json::Map<String, serde_json::Value>,
    pub stats: serde_json::Map<String, serde_json::Value>,
}

// Thousands of points can be returned together. Serialize their fixed fields
// directly, avoiding a JSON object and heap-allocated keys for every point.
#[derive(Serialize)]
pub struct PingPoint {
    #[serde(skip_serializing_if = "Option::is_none")]
    band: Option<[i64; 2]>,
    pub latency: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loss: Option<i64>,
    pub task_id: i64,
    ts: i64,
}

#[derive(Default)]
struct ProbeWindow {
    answered: Vec<i64>,
    lost: usize,
    errors: usize,
    sum: f64,
    previous: Option<i64>,
    delta: f64,
    pairs: usize,
}

impl ProbeWindow {
    fn record(&mut self, latency: i64) {
        match latency {
            value if value >= 0 => {
                if let Some(previous) = self.previous {
                    self.delta += (value - previous).abs() as f64;
                    self.pairs += 1;
                }
                self.previous = Some(value);
                self.sum += value as f64;
                self.answered.push(value);
            }
            value => {
                if value == -1 {
                    self.lost += 1;
                } else {
                    self.errors += 1;
                }
                self.previous = None;
            }
        }
    }

    fn finish(mut self, task: i64, history: &mut PingHistory) {
        let n = self.answered.len();
        let total = n + self.lost;
        let loss = (total > 0).then(|| 100.0 * self.lost as f64 / total as f64);
        let task = task.to_string();
        if self.lost > 0 {
            history.loss.insert(task.clone(), serde_json::json!(loss));
        }
        let percentiles = (n > 0).then(|| {
            // Only these two nearest ranks are exposed. Partitioning the lower
            // slice again leaves p95 intact and avoids sorting a whole window.
            let mid = n.div_ceil(2) - 1;
            let high = (n as f64 * 0.95).ceil() as usize - 1;
            let (lower, p95, _) = self.answered.select_nth_unstable(high);
            let p50 = if mid == high { *p95 } else { *lower.select_nth_unstable(mid).1 };
            (p50, *p95)
        });
        history.stats.insert(
            task,
            serde_json::json!({
                "avg_ms": (n > 0).then(|| self.sum / n as f64),
                "p50_ms": percentiles.map(|p| p.0), "p95_ms": percentiles.map(|p| p.1),
                "success_count": n, "loss_count": self.lost, "error_count": self.errors,
                "loss_pct": loss, "jitter_ms": (self.pairs > 0).then(|| self.delta / self.pairs as f64)
            }),
        );
    }
}

pub struct SessionIdentity {
    pub kind: String,
    identity: String,
    pub issued_at: i64,
}

impl SessionIdentity {
    pub fn actor(&self) -> String {
        format!("{}:{}", self.kind, if self.identity.is_empty() { "local" } else { &self.identity })
    }
}

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
-- 8 MiB of page cache. The whole working set of a few hundred nodes fits, so
-- the read paths stop going back to the filesystem.
PRAGMA cache_size = -8192;
-- Without these the WAL grows to whatever the busiest minute needed and never
-- gives the space back: a hub is a long-running process on a small VPS.
PRAGMA wal_autocheckpoint = 256;
PRAGMA journal_size_limit = 1048576;

CREATE TABLE IF NOT EXISTS setting (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS node (
  id            INTEGER PRIMARY KEY,
  name          TEXT    NOT NULL,
  -- The agent's credential, in the clear: the panel shows a node's install
  -- command whenever it is asked, so it has to be able to read it back.
  token         TEXT    NOT NULL UNIQUE,
  sort          INTEGER NOT NULL DEFAULT 0,
  public        INTEGER NOT NULL DEFAULT 1,
  price         REAL    NOT NULL DEFAULT 0,
  currency      TEXT    NOT NULL DEFAULT 'USD',
  billing_cycle TEXT    NOT NULL DEFAULT 'monthly',
  expires_at    TEXT,
  remark        TEXT    NOT NULL DEFAULT '',
  tags          TEXT    NOT NULL DEFAULT '',
  website       TEXT    NOT NULL DEFAULT '',
  permanent INTEGER NOT NULL DEFAULT 0,
  muted_until INTEGER NOT NULL DEFAULT 0,
  traffic_limit INTEGER NOT NULL DEFAULT 0,
  traffic_mode  TEXT    NOT NULL DEFAULT 'sum',
  traffic_reset_day INTEGER NOT NULL DEFAULT 1,
  traffic_timezone TEXT NOT NULL DEFAULT '',
  traffic_reset_time TEXT NOT NULL DEFAULT '00:00:00',
  traffic_base INTEGER NOT NULL DEFAULT 1024,
  hostname TEXT NOT NULL DEFAULT '', os TEXT NOT NULL DEFAULT '',
  kernel   TEXT NOT NULL DEFAULT '', arch TEXT NOT NULL DEFAULT '',
  virt     TEXT NOT NULL DEFAULT '', cpu_name TEXT NOT NULL DEFAULT '',
  cpu_cores INTEGER NOT NULL DEFAULT 0, mem_total INTEGER NOT NULL DEFAULT 0,
  swap_total INTEGER NOT NULL DEFAULT 0, disk_total INTEGER NOT NULL DEFAULT 0,
  agent_version TEXT NOT NULL DEFAULT '', ip TEXT NOT NULL DEFAULT '',
  ipv4 TEXT NOT NULL DEFAULT '', ipv6 TEXT NOT NULL DEFAULT '',
  -- ISO 3166-1 alpha-2, looked up from `ip` once per address. Empty until the
  -- lookup answers, and empty is what a node whose country nobody could tell
  -- stays: the public page just leaves the badge off.
  country TEXT NOT NULL DEFAULT '',
  -- A manual display/grouping choice independent of IP geolocation.
  country_override TEXT NOT NULL DEFAULT '',
  -- Survives the disconnection it describes, unlike the in-memory live entry:
  -- an offline node's page is exactly where "since when" is worth reading.
  last_seen INTEGER NOT NULL DEFAULT 0,
  -- Opt-in, as the operator decides which machines are worth an alert.
  notify INTEGER NOT NULL DEFAULT 0,
  -- `last_seen` as of the offline alert, zero while none is outstanding. Stored
  -- rather than held in memory so that a hub restart neither repeats the alert
  -- nor loses the recovery that pairs with it.
  down_since INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL
);

-- Monotonic byte counters that survive both agent reboots and hub restarts.
CREATE TABLE IF NOT EXISTS traffic (
  node_id  INTEGER PRIMARY KEY REFERENCES node(id) ON DELETE CASCADE,
  boot_id  TEXT    NOT NULL DEFAULT '',
  last_rx  INTEGER NOT NULL DEFAULT 0,
  last_tx  INTEGER NOT NULL DEFAULT 0,
  total_rx INTEGER NOT NULL DEFAULT 0,
  total_tx INTEGER NOT NULL DEFAULT 0,
  month_rx INTEGER NOT NULL DEFAULT 0,
  month_tx INTEGER NOT NULL DEFAULT 0,
  month_start TEXT NOT NULL DEFAULT '',
  day_rx INTEGER NOT NULL DEFAULT 0,
  day_tx INTEGER NOT NULL DEFAULT 0,
  day_start TEXT NOT NULL DEFAULT '',
  history_since TEXT NOT NULL DEFAULT '',
  period_incomplete INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS metric (
  node_id INTEGER NOT NULL REFERENCES node(id) ON DELETE CASCADE,
  ts      INTEGER NOT NULL,
  cpu REAL NOT NULL,
  mem_used INTEGER NOT NULL, swap_used INTEGER NOT NULL, disk_used INTEGER NOT NULL,
  net_rx INTEGER NOT NULL, net_tx INTEGER NOT NULL,
  tcp INTEGER NOT NULL, udp INTEGER NOT NULL, procs INTEGER NOT NULL,
  PRIMARY KEY (node_id, ts)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS ping_task (
  id       INTEGER PRIMARY KEY,
  name     TEXT    NOT NULL,
  target   TEXT    NOT NULL,
  interval INTEGER NOT NULL DEFAULT 60
);

CREATE TABLE IF NOT EXISTS ping_node (
  task_id INTEGER NOT NULL REFERENCES ping_task(id) ON DELETE CASCADE,
  node_id INTEGER NOT NULL REFERENCES node(id) ON DELETE CASCADE,
  PRIMARY KEY (task_id, node_id)
);

-- Key order follows the only query there is: one node, one time window,
-- every probe. With task_id ahead of ts SQLite can seek to the node and no
-- further, then scans every record it ever kept -- see the migration in open().
CREATE TABLE IF NOT EXISTS ping_record (
  node_id INTEGER NOT NULL, task_id INTEGER NOT NULL,
  ts INTEGER NOT NULL, latency INTEGER NOT NULL,
  PRIMARY KEY (node_id, ts, task_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS session (
  token_hash TEXT    PRIMARY KEY,
  expires_at INTEGER NOT NULL,
  kind TEXT NOT NULL DEFAULT 'legacy',
  identity TEXT NOT NULL DEFAULT ''
);

-- The last hundred status-page views. Geo columns stay empty until the
-- lookup behind the log answers, or forever for an address that has none.
CREATE TABLE IF NOT EXISTS visitor_log (
  id      INTEGER PRIMARY KEY,
  ts      INTEGER NOT NULL,
  ip      TEXT NOT NULL,
  ua      TEXT NOT NULL DEFAULT '',
  city    TEXT NOT NULL DEFAULT '',
  region  TEXT NOT NULL DEFAULT '',
  country TEXT NOT NULL DEFAULT '',
  org     TEXT NOT NULL DEFAULT ''
);
"#;

const EXTRA_SCHEMA: &str = r#"
-- A target change starts a distinct series. Late Agent results still carry the retired ID.
CREATE TABLE IF NOT EXISTS ping_segment (
  id INTEGER PRIMARY KEY,
  current_id INTEGER NOT NULL REFERENCES ping_task(id) ON DELETE CASCADE,
  name TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS ping_segment_current ON ping_segment(current_id);


CREATE TABLE IF NOT EXISTS report_token_history (digest TEXT PRIMARY KEY, node INTEGER NOT NULL REFERENCES node(id) ON DELETE CASCADE);
CREATE TABLE IF NOT EXISTS upgrade_batch (
 id INTEGER PRIMARY KEY AUTOINCREMENT, epoch TEXT NOT NULL, target TEXT NOT NULL, created INTEGER NOT NULL,
 status TEXT NOT NULL DEFAULT 'running', reason TEXT NOT NULL DEFAULT ''
);
CREATE UNIQUE INDEX IF NOT EXISTS one_running_upgrade ON upgrade_batch(status) WHERE status='running';
CREATE TABLE IF NOT EXISTS upgrade_item (
 batch INTEGER NOT NULL REFERENCES upgrade_batch(id) ON DELETE CASCADE, pos INTEGER NOT NULL, node INTEGER NOT NULL,
 status TEXT NOT NULL DEFAULT 'queued', previous_session TEXT NOT NULL DEFAULT '', deadline INTEGER NOT NULL DEFAULT 0,
 attempt TEXT NOT NULL DEFAULT '', reason TEXT NOT NULL DEFAULT '', updated_at INTEGER NOT NULL DEFAULT 0,
 receipt_order INTEGER NOT NULL DEFAULT 0,
 PRIMARY KEY(batch,pos), UNIQUE(batch,node)
);
CREATE TABLE IF NOT EXISTS node_maintenance (
 node INTEGER PRIMARY KEY REFERENCES node(id) ON DELETE CASCADE,
 offline_only INTEGER NOT NULL DEFAULT 0 CHECK(offline_only IN (0,1)),
 key_hash TEXT UNIQUE, CHECK(offline_only=0 OR key_hash IS NULL)
);
CREATE TABLE IF NOT EXISTS upgrade_worker (
 node INTEGER PRIMARY KEY REFERENCES node(id) ON DELETE CASCADE,
 protocol INTEGER NOT NULL, last_seen INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS traffic_daily (
 node_id INTEGER NOT NULL REFERENCES node(id) ON DELETE CASCADE,
 day TEXT NOT NULL, rx INTEGER NOT NULL DEFAULT 0, tx INTEGER NOT NULL DEFAULT 0,
 PRIMARY KEY(node_id,day)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS renewal_history (
 id INTEGER PRIMARY KEY, node_id INTEGER NOT NULL REFERENCES node(id) ON DELETE CASCADE,
 old_date TEXT NOT NULL, new_date TEXT NOT NULL, created_at INTEGER NOT NULL,
 actor TEXT NOT NULL DEFAULT 'admin'
);
CREATE TABLE IF NOT EXISTS notification_event (
 id TEXT PRIMARY KEY, created_at INTEGER NOT NULL, payload TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS notification_delivery (
 event_id TEXT NOT NULL REFERENCES notification_event(id) ON DELETE CASCADE,
 channel TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'pending', attempts INTEGER NOT NULL DEFAULT 0,
 next_attempt_at INTEGER NOT NULL, last_error TEXT NOT NULL DEFAULT '', delivered_at INTEGER,
 PRIMARY KEY(event_id,channel)
);
CREATE INDEX IF NOT EXISTS notification_due ON notification_delivery(status,next_attempt_at);
CREATE TABLE IF NOT EXISTS terminal_audit (
 id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, actor TEXT NOT NULL,
 node_id INTEGER NOT NULL, action TEXT NOT NULL, correlation TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS alert_state (
 key TEXT PRIMARY KEY, value INTEGER NOT NULL
);
"#;
const EXTRA_TABLES: [&str; 12] = [
    "ping_segment",
    "report_token_history",
    "node_maintenance",
    "upgrade_worker",
    "upgrade_batch",
    "upgrade_item",
    "traffic_daily",
    "renewal_history",
    "notification_event",
    "notification_delivery",
    "alert_state",
    "terminal_audit",
];

/// Schema revision this build expects, stamped into `PRAGMA user_version`.
/// Increment it and add a `migrate_to_N` when the schema changes under a
/// database already in service.
pub(crate) const SCHEMA_VERSION: i64 = 14;

/// Adds a column older databases lack. A duplicate column indicates the
/// migration has already run; every other error must propagate.
fn add_column(conn: &Connection, table: &str, column: &str) -> Result<()> {
    match conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {column}"), []) {
        Ok(_) => Ok(()),
        Err(e) if e.to_string().contains("duplicate column name") => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// True when `table`'s stored DDL contains `needle`, which is how a migration
/// determines the shape of the database it inherited.
fn schema_mentions(conn: &Connection, table: &str, needle: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name=?1 AND sql LIKE ?2",
        params![table, format!("%{needle}%")],
        |r| r.get::<_, i64>(0),
    )? > 0)
}

/// One table's column names. `table` is always a [`TABLES`] entry rather than
/// caller-supplied, which is why it can be formatted into the pragma.
fn columns_of(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt.query_map([], |r| r.get::<_, String>(1))?;
    Ok(names.collect::<Result<_, _>>()?)
}

/// Everything accumulated before a version was recorded. Runs once, on a
/// database predating the stamp.
fn migrate_to_1(conn: &Connection) -> Result<()> {
    for column in [
        "day_rx INTEGER NOT NULL DEFAULT 0",
        "day_tx INTEGER NOT NULL DEFAULT 0",
        "day_start TEXT NOT NULL DEFAULT ''",
    ] {
        add_column(conn, "traffic", column)?;
    }
    for column in [
        "ipv4 TEXT NOT NULL DEFAULT ''",
        "ipv6 TEXT NOT NULL DEFAULT ''",
        "last_seen INTEGER NOT NULL DEFAULT 0",
    ] {
        add_column(conn, "node", column)?;
    }
    // The column held a sha256 of the token and now holds the token itself.
    // Databases predating the change retain digests no agent can present, so
    // those nodes require a new token issued from the panel.
    if schema_mentions(conn, "node", "token_hash")? {
        conn.execute("ALTER TABLE node RENAME COLUMN token_hash TO token", [])?;
        info!("renamed node.token_hash to node.token; existing nodes need a fresh token");
    }
    // Reordering a key requires rebuilding the table; CREATE TABLE IF NOT EXISTS
    // leaves an existing one untouched. The old order placed task_id between the
    // node and the timestamp, so the chart query scanned a node's entire history
    // to answer for one hour of it: 42 ms against 0.8 ms at a month of
    // retention.
    if schema_mentions(conn, "ping_record", "(node_id, task_id, ts)")? {
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE ping_record_rekeyed (
               node_id INTEGER NOT NULL, task_id INTEGER NOT NULL,
               ts INTEGER NOT NULL, latency INTEGER NOT NULL,
               PRIMARY KEY (node_id, ts, task_id)
             ) WITHOUT ROWID;
             INSERT INTO ping_record_rekeyed SELECT * FROM ping_record;
             DROP TABLE ping_record;
             ALTER TABLE ping_record_rekeyed RENAME TO ping_record;
             COMMIT;",
        )?;
        info!("rebuilt ping_record on a key the latency chart can seek");
    }
    Ok(())
}

/// `metric.load1` was written on every history row and read by nothing: the card
/// draws the live `load` array from the report, and no chart draws load from
/// history. Dropping it recovers 21% of what the five unread columns cost, and
/// it is the only one the hub can lose without also losing a figure the UI
/// displays.
///
/// The column is `NOT NULL` with no default, so this migration is mandatory:
/// without it every metric insert this build makes violates the constraint.
fn migrate_to_2(conn: &Connection) -> Result<()> {
    if schema_mentions(conn, "metric", "load1")? {
        conn.execute("ALTER TABLE metric DROP COLUMN load1", [])?;
        info!("dropped metric.load1; nothing read it");
    }
    Ok(())
}

fn migrate_to_3(conn: &Connection) -> Result<()> {
    add_column(conn, "node", "country TEXT NOT NULL DEFAULT ''")
}

fn migrate_to_4(conn: &Connection) -> Result<()> {
    add_column(conn, "node", "notify INTEGER NOT NULL DEFAULT 0")?;
    add_column(conn, "node", "down_since INTEGER NOT NULL DEFAULT 0")
}

/// Brings a database already in service up to `SCHEMA_VERSION` and stamps it.
/// `from` is its current version, so a fresh file passes `SCHEMA_VERSION` and
/// receives only the stamp.
///
/// Restoring a backup also arrives here: the copy carries its own version and
/// requires the same migrations a restart would have run.
fn migrate(conn: &Connection, from: i64) -> Result<()> {
    if from < 1 {
        migrate_to_1(conn)?;
    }
    if from < 2 {
        migrate_to_2(conn)?;
    }
    if from < 3 {
        migrate_to_3(conn)?;
    }
    if from < 4 {
        migrate_to_4(conn)?;
    }
    if from < 5 {
        add_column(conn, "session", "kind TEXT NOT NULL DEFAULT 'legacy'")?;
        add_column(conn, "session", "identity TEXT NOT NULL DEFAULT ''")?;
    }
    if from < 6 {
        add_column(conn, "node", "tags TEXT NOT NULL DEFAULT ''")?;
    }
    if from < 7 {
        add_column(conn, "node", "website TEXT NOT NULL DEFAULT ''")?;
    }
    if from < 8 {
        add_column(conn, "node", "permanent INTEGER NOT NULL DEFAULT 0")?;
        add_column(conn, "node", "muted_until INTEGER NOT NULL DEFAULT 0")?;
        add_column(conn, "traffic", "history_since TEXT NOT NULL DEFAULT ''")?;
        add_column(conn, "traffic", "period_incomplete INTEGER NOT NULL DEFAULT 0")?;
        conn.execute(
            "UPDATE traffic SET history_since=?1 WHERE history_since=''",
            [(Local::now().date_naive() + chrono::Days::new(1)).to_string()],
        )?;
    }
    conn.execute_batch(EXTRA_SCHEMA)?;
    if from < 11 {
        for column in [
            "attempt TEXT NOT NULL DEFAULT ''",
            "reason TEXT NOT NULL DEFAULT ''",
            "updated_at INTEGER NOT NULL DEFAULT 0",
        ] {
            add_column(conn, "upgrade_item", column)?;
        }
        conn.execute("UPDATE upgrade_item SET deadline=0 WHERE status IN ('verified','skipped','failed','unconfirmed')", [])?;
    }
    if from < 12 {
        add_column(conn, "upgrade_item", "receipt_order INTEGER NOT NULL DEFAULT 0")?;
        // Every legacy heartbeat was authenticated by a reporting token.
        // Neither it nor a registration window opened before dual credentials
        // existed can grant a new maintenance identity.
        conn.execute("DELETE FROM upgrade_worker", [])?;
        conn.execute("DELETE FROM setting WHERE key IN ('register_key','register_until')", [])?;
    }
    if from < 13 {
        add_column(conn, "node", "traffic_timezone TEXT NOT NULL DEFAULT ''")?;
        add_column(conn, "node", "traffic_reset_time TEXT NOT NULL DEFAULT '00:00:00'")?;
        add_column(conn, "node", "traffic_base INTEGER NOT NULL DEFAULT 1024")?;
    }
    if from < 14 {
        add_column(conn, "node", "country_override TEXT NOT NULL DEFAULT ''")?;
    }
    conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
    Ok(())
}

// Bind pre-upgrade retries to the original chat before the administrator can add recipients.
fn bind_legacy_telegram(conn: &Connection) -> Result<()> {
    let legacy_chat = conn
        .query_row(
            "SELECT value FROM setting WHERE key='notify_telegram_chat'
             AND EXISTS (SELECT 1 FROM notification_delivery WHERE channel='telegram' AND status IN ('pending','failed'))",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if let Some(chat) = legacy_chat.as_deref().and_then(crate::notify::telegram_chat) {
        conn.execute(
            "UPDATE OR IGNORE notification_delivery SET channel=?1 WHERE channel='telegram' AND status IN ('pending','failed')",
            [format!("telegram:{chat}")],
        )?;
    }
    Ok(())
}

/// Every table a backup must carry before this build will restore it.
const TABLES: [&str; 9] = [
    "setting",
    "node",
    "traffic",
    "metric",
    "ping_task",
    "ping_node",
    "ping_record",
    "session",
    "visitor_log",
];

/// One node's stored configuration and last known facts.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Node {
    #[serde(default)]
    pub id: i64,
    pub name: String,
    #[serde(default = "yes")]
    pub public: bool,
    #[serde(default)]
    pub sort: i64,
    #[serde(default)]
    pub price: f64,
    #[serde(default = "usd")]
    pub currency: String,
    #[serde(default = "monthly")]
    pub billing_cycle: String,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub remark: String,
    /// Public labels, separated with semicolons. Themes may interpret a trailing
    /// `<color>` on each label using the Radix Themes color names.
    #[serde(default)]
    pub tags: String,
    /// Provider website, included only in authenticated views.
    #[serde(default)]
    pub website: String,
    #[serde(default)]
    pub permanent: bool,
    #[serde(default)]
    pub muted_until: i64,
    /// Monthly allowance in bytes; 0 means unmetered.
    #[serde(default)]
    pub traffic_limit: i64,
    /// How the allowance is counted: sum, max, up or down.
    #[serde(default = "sum")]
    pub traffic_mode: String,
    #[serde(default = "one")]
    pub traffic_reset_day: u32,
    #[serde(default)]
    pub traffic_timezone: String,
    #[serde(default = "midnight")]
    pub traffic_reset_time: String,
    #[serde(default = "binary_base")]
    pub traffic_base: u16,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub kernel: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub virt: String,
    #[serde(default)]
    pub cpu_name: String,
    #[serde(default)]
    pub cpu_cores: i64,
    #[serde(default)]
    pub mem_total: i64,
    #[serde(default)]
    pub swap_total: i64,
    #[serde(default)]
    pub disk_total: i64,
    #[serde(default)]
    pub agent_version: String,
    #[serde(default)]
    pub ip: String,
    /// Reported by the agent from its own interfaces, unlike `ip`, which is
    /// merely the address the agent's connection originated from.
    #[serde(default)]
    pub ipv4: String,
    #[serde(default)]
    pub ipv6: String,
    /// Region inferred from `ip`, uppercase or empty when unknown.
    #[serde(default)]
    pub country: String,
    /// Operator-selected region. An empty value uses the IP lookup.
    #[serde(default)]
    pub country_override: String,
    /// Unix seconds of the node's last report, written once a minute alongside
    /// the metric row. Zero for a node that has never reported.
    #[serde(default)]
    pub last_seen: i64,
    /// Whether going offline and coming back are announced. See `notify`.
    #[serde(default)]
    pub notify: bool,
    #[serde(default)]
    pub down_since: i64,
}

fn midnight() -> String {
    "00:00:00".into()
}
fn binary_base() -> u16 {
    1024
}

fn yes() -> bool {
    true
}

/// Omitted settings stay unchanged. An explicit null clears the expiry date.
#[derive(Deserialize, Default)]
pub struct NodePatch {
    pub name: Option<String>,
    pub sort: Option<i64>,
    pub public: Option<bool>,
    pub price: Option<f64>,
    pub currency: Option<String>,
    pub billing_cycle: Option<String>,
    #[serde(default, deserialize_with = "expiry_patch")]
    pub expires_at: Option<Option<String>>,
    pub remark: Option<String>,
    pub tags: Option<String>,
    pub website: Option<String>,
    pub country_override: Option<String>,
    pub permanent: Option<bool>,
    pub muted_until: Option<i64>,
    pub traffic_correction: Option<TrafficPatch>,
    pub traffic_limit: Option<i64>,
    pub traffic_mode: Option<String>,
    pub traffic_reset_day: Option<u32>,
    pub traffic_timezone: Option<String>,
    pub traffic_reset_time: Option<String>,
    pub traffic_base: Option<u16>,
    pub notify: Option<bool>,
}

fn expiry_patch<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

#[derive(Deserialize, Default)]
pub struct TrafficPatch {
    pub total_rx: Option<i64>,
    pub total_tx: Option<i64>,
    pub month_rx: Option<i64>,
    pub month_tx: Option<i64>,
}
fn usd() -> String {
    "USD".into()
}
fn monthly() -> String {
    "monthly".into()
}
fn sum() -> String {
    "sum".into()
}
fn one() -> u32 {
    1
}

#[derive(Serialize, Debug, Clone, Default)]
pub struct Traffic {
    pub total_rx: i64,
    pub total_tx: i64,
    pub month_rx: i64,
    pub month_tx: i64,
    pub month_start: String,
    pub traffic_incomplete: bool,
    pub day_rx: i64,
    pub day_tx: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PingTask {
    #[serde(default)]
    pub id: i64,
    pub name: String,
    pub target: String,
    #[serde(default)]
    pub interval: i64,
    #[serde(default)]
    pub nodes: Vec<i64>,
}

/// Restricts the database to its owner.
///
/// It is the credential store: node tokens in the clear, the GitHub client
/// secret, the password hash. SQLite creates it under the umask, which at a
/// default 022 is world-readable, and the WAL and shm files hold the same rows.
///
/// Best effort: a filesystem without Unix modes still works.
fn restrict(path: &str) {
    for file in [path.to_owned(), format!("{path}-wal"), format!("{path}-shm")] {
        own_only(&file);
    }
}

/// One file, owner-only. Also applied to the backup copy `VACUUM INTO` writes,
/// which is the entire credential store in one portable file, created under the
/// umask like any other.
fn own_only(file: &str) {
    #[cfg(not(unix))]
    let _ = file;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600));
    }
}

/// The `main` database's path as SQLite reports it, empty for `:memory:`.
/// Queried rather than cached so there is a single answer to which file is
/// open.
fn main_file(conn: &Connection) -> String {
    conn.query_row("PRAGMA database_list", [], |r| r.get(2)).unwrap_or_default()
}

// Both history tables are ordered by (node_id, ts, ...). Seek directly to the
// next populated node prefix, including records left by deleted probes. Then
// a node's oldest timestamp or its expired range is another primary-key seek.
// Only called with the two fixed table names below.
fn history_nodes(table: &str) -> String {
    format!(
        "WITH RECURSIVE nodes(id) AS (
             SELECT MIN(node_id) FROM {table}
             UNION ALL
             SELECT (SELECT MIN(node_id) FROM {table} WHERE node_id > nodes.id)
             FROM nodes WHERE id IS NOT NULL
         )"
    )
}

fn bytes_of(file: &str) -> i64 {
    std::fs::metadata(file).map(|m| m.len() as i64).unwrap_or(0)
}

/// Bytes the database occupies. The WAL is included: committed rows remain there
/// until a checkpoint folds them into the main file, so the two together are what
/// an operator sees on disk.
fn on_disk(file: &str) -> i64 {
    bytes_of(file) + bytes_of(&format!("{file}-wal"))
}

/// The rows behind the latency chart: one node's probe results over a window,
/// bucketed and in time order. Everything the chart draws is folded out of them
/// in [`close_bucket`].
///
/// The key is `(node_id, ts, task_id)`, so this is a seek and the rows emerge
/// sorted without a sorter, which is what allows the fold to hold one bucket at
/// a time. Asking SQLite for the summary instead cost three sorts of the whole
/// window -- two window passes and a GROUP BY -- against this single scan: on a
/// week of four probes, 284 ms against 54 ms, all of it holding the connection
/// the agents write through.
///
/// A constant because the query plan is asserted against it in
/// `rekeying_ping_record_keeps_the_rows_and_lets_the_chart_query_seek`.
const PING_ROWS: &str = "SELECT ts/?3, task_id, latency FROM ping_record
     WHERE node_id=?1 AND ts>=?2
           AND task_id IN (SELECT task_id FROM ping_node WHERE node_id=?1
             UNION ALL SELECT s.id FROM ping_segment s JOIN ping_node n ON n.task_id=s.current_id WHERE n.node_id=?1)
     ORDER BY ts";

impl Db {
    pub fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path)?;
        // Queried before CREATE TABLE runs: a file with no tables receives the
        // current schema directly rather than the history of how it was reached.
        let fresh = conn
            .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table'", [], |r| r.get::<_, i64>(0))?
            == 0;
        conn.execute_batch(SCHEMA)?;
        restrict(path);

        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        migrate(&conn, if fresh { SCHEMA_VERSION } else { version })?;
        bind_legacy_telegram(&conn)?;
        // Ask SQLite for the backing file. Anonymous temporary databases and
        // memory URIs also report an empty name and must keep their one handle.
        let file = main_file(&conn);
        let history = if file.is_empty() {
            None
        } else {
            let reader = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            reader.busy_timeout(std::time::Duration::from_secs(5))?;
            Some(Mutex::new(reader))
        };
        Ok(Self { writer: Mutex::new(conn), history })
    }

    pub(crate) fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.writer.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn history_conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.history.as_ref().unwrap_or(&self.writer).lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---- settings ----

    pub fn get(&self, key: &str) -> Option<String> {
        self.setting(key).ok().flatten()
    }

    pub fn setting(&self, key: &str) -> rusqlite::Result<Option<String>> {
        self.conn()
            .prepare_cached("SELECT value FROM setting WHERE key = ?1")?
            .query_row([key], |r| r.get(0))
            .optional()
    }

    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO setting (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    // ---- the visitor log ----

    /// One page view: when, from where, with what. Geo arrives later, via
    /// [`set_visitor_geo`]; the log keeps the newest hundred rows, the number
    /// the panel page draws.
    pub fn log_visit(&self, ts: i64, ip: &str, ua: &str) -> Result<i64> {
        let conn = self.conn();
        conn.execute("INSERT INTO visitor_log (ts, ip, ua) VALUES (?1, ?2, ?3)", params![ts, ip, ua])?;
        let id = conn.last_insert_rowid();
        conn.execute(
            "DELETE FROM visitor_log WHERE id NOT IN (SELECT id FROM visitor_log ORDER BY id DESC LIMIT 100)",
            [],
        )?;
        Ok(id)
    }

    pub fn set_visitor_geo(&self, id: i64, city: &str, region: &str, country: &str, org: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE visitor_log SET city=?2, region=?3, country=?4, org=?5 WHERE id=?1",
            params![id, city, region, country, org],
        )?;
        Ok(())
    }

    pub fn visitor_log(&self) -> Result<Vec<serde_json::Value>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, ts, ip, ua, city, region, country, org FROM visitor_log ORDER BY id DESC LIMIT 100",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(serde_json::json!({
                "id": r.get::<_, i64>(0)?,
                "ts": r.get::<_, i64>(1)?,
                "ip": r.get::<_, String>(2)?,
                "ua": r.get::<_, String>(3)?,
                "city": r.get::<_, String>(4)?,
                "region": r.get::<_, String>(5)?,
                "country": r.get::<_, String>(6)?,
                "org": r.get::<_, String>(7)?,
            }))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn clear_visitor_log(&self) -> Result<()> {
        self.conn().execute("DELETE FROM visitor_log", [])?;
        Ok(())
    }

    // ---- nodes ----

    pub fn nodes(&self) -> Result<Vec<Node>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT * FROM node ORDER BY sort, id")?;
        let rows = stmt.query_map([], |r| Ok(row_to_node(r)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn node(&self, id: i64) -> Result<Option<Node>> {
        Ok(self
            .conn()
            .query_row("SELECT * FROM node WHERE id = ?1", [id], |r| Ok(row_to_node(r)))
            .optional()?)
    }

    /// Creates a node and returns its id.
    ///
    /// Both rows or neither: `accumulate` reads the `traffic` row on every
    /// report, so a node lacking one cannot report.
    pub fn create_node(&self, n: &Node, token: &str) -> Result<i64> {
        self.create_node_with(n, token, None).map(|id| id.expect("unrestricted creation"))
    }

    /// Validate the administrator's registration window again inside the write
    /// transaction, including its quota. Registration can only create a new
    /// identity; it cannot grant maintenance on an existing node.
    pub(crate) fn create_node_with(
        &self,
        n: &Node,
        token: &str,
        window: Option<(&str, i64, i64, Option<&str>)>,
    ) -> Result<Option<i64>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if let Some((key, duration, limit, _)) = window {
            let until: i64 = tx.query_row(
                "SELECT COALESCE((SELECT CAST(value AS INTEGER) FROM setting WHERE key='register_until'),0)",
                [],
                |r| r.get(0),
            )?;
            let valid:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM setting WHERE key='register_key' AND value=?) AND (SELECT count(*) FROM node WHERE created_at>=?)<?", (key,until-duration,limit),|r|r.get(0))?;
            if !valid || until <= Utc::now().timestamp() {
                return Ok(None);
            }
        }
        tx.execute(
            // A new node belongs at the end. The caller sends sort 0, which would
            // tie with whatever the last reorder placed first.
            "INSERT INTO node (name, token, sort, public, price, currency, billing_cycle,
                               expires_at, remark, tags, traffic_limit, traffic_mode, traffic_reset_day, website, created_at, traffic_timezone, traffic_reset_time, traffic_base)
             VALUES (?1,?2,(SELECT COALESCE(MAX(sort),-1)+1 FROM node),?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
            params![
                n.name,
                token,
                n.public,
                n.price,
                n.currency,
                n.billing_cycle,
                n.expires_at,
                n.remark,
                n.tags,
                n.traffic_limit,
                n.traffic_mode,
                n.traffic_reset_day,
                n.website,
                Utc::now().timestamp(),
                n.traffic_timezone,
                if n.traffic_reset_time.is_empty() { "00:00:00" } else { &n.traffic_reset_time },
                if n.traffic_base == 0 { 1024 } else { n.traffic_base }
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO traffic (node_id,history_since) VALUES (?1,?2)",
            params![id, Local::now().date_naive().to_string()],
        )?;
        if let Some((_, _, _, Some(hash))) = window {
            tx.execute("INSERT INTO node_maintenance(node,key_hash) VALUES(?,?)", (id, hash))?;
        }
        tx.commit()?;
        Ok(Some(id))
    }

    /// How many nodes were created at or after `ts`. Bounds what one registration
    /// window can add; see `api::REGISTER_LIMIT`.
    pub fn nodes_created_since(&self, ts: i64) -> Result<i64> {
        Ok(self.conn().query_row("SELECT COUNT(*) FROM node WHERE created_at >= ?1", [ts], |r| r.get(0))?)
    }

    /// Records that the node reported. Written on the same cadence as the metric
    /// row, so it costs one update per minute rather than one per report.
    pub fn touch_seen(&self, id: i64, ts: i64) -> Result<()> {
        Self::write_seen(&self.conn(), id, ts)
    }

    fn write_seen(conn: &Connection, id: i64, ts: i64) -> Result<()> {
        conn.prepare_cached("UPDATE node SET last_seen=?2 WHERE id=?1")?.execute(params![id, ts])?;
        Ok(())
    }

    /// False when no node has this id.
    pub fn update_node(&self, id: i64, n: &NodePatch) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let old = tx
            .query_row(
                "SELECT traffic_reset_day,traffic_reset_time,traffic_timezone FROM node WHERE id=?1",
                [id],
                |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
            )
            .optional()?;
        let found = tx.execute(
            "UPDATE node SET name=COALESCE(?2,name), sort=COALESCE(?3,sort), public=COALESCE(?4,public),
                             price=COALESCE(?5,price), currency=COALESCE(?6,currency),
                             billing_cycle=COALESCE(?7,billing_cycle),
                             expires_at=CASE WHEN ?8 THEN ?9 ELSE expires_at END,
                             remark=COALESCE(?10,remark), tags=COALESCE(?11,tags),
                             traffic_limit=COALESCE(?12,traffic_limit),
                             traffic_mode=COALESCE(?13,traffic_mode),
                             traffic_reset_day=COALESCE(?14,traffic_reset_day),
                             notify=COALESCE(?15,notify), website=COALESCE(?16,website),
                             permanent=COALESCE(?17,permanent), muted_until=COALESCE(?18,muted_until),
                             traffic_timezone=COALESCE(?19,traffic_timezone), traffic_reset_time=COALESCE(?20,traffic_reset_time),
                             traffic_base=COALESCE(?21,traffic_base), country_override=COALESCE(?22,country_override)
             WHERE id=?1",
            params![
                id,
                n.name,
                n.sort,
                n.public,
                n.price,
                n.currency,
                n.billing_cycle,
                n.expires_at.is_some(),
                n.expires_at.as_ref().and_then(|v| v.as_deref()),
                n.remark,
                n.tags,
                n.traffic_limit,
                n.traffic_mode,
                n.traffic_reset_day,
                n.notify,
                n.website,
                n.permanent,
                n.muted_until, n.traffic_timezone, n.traffic_reset_time, n.traffic_base, n.country_override
            ],
        )?;
        if found > 0 {
            if let Some((old_day, old_clock, old_zone)) = old {
                let (day, clock, zone) = (
                    n.traffic_reset_day.unwrap_or(old_day),
                    n.traffic_reset_time.as_deref().unwrap_or(&old_clock),
                    n.traffic_timezone.as_deref().unwrap_or(&old_zone),
                );
                if (old_day, old_clock.as_str(), old_zone.as_str()) != (day, clock, zone) {
                    let now = Utc::now();
                    let period = billing::period(now, day, clock, zone);
                    let previous = billing::period(now, old_day, &old_clock, &old_zone);
                    if previous.start == period.start {
                        // Same instant in a different calendar: preserve totals and any manual calibration.
                        tx.execute(
                            "UPDATE traffic SET month_start=?3 WHERE node_id=?1 AND month_start=?2",
                            params![id, previous.date.to_string(), period.date.to_string()],
                        )?;
                    } else {
                        // Only complete Hub-local daily buckets can be safely reconstructed.
                        let first = period.start.date_naive();
                        let partial = period.start.time() != chrono::NaiveTime::MIN;
                        let from =
                            if partial { first.succ_opt().context("invalid ledger start")? } else { first };
                        tx.execute("UPDATE traffic SET month_rx=(SELECT COALESCE(SUM(rx),0) FROM traffic_daily WHERE node_id=?1 AND day>=?2),
                            month_tx=(SELECT COALESCE(SUM(tx),0) FROM traffic_daily WHERE node_id=?1 AND day>=?2),
                            month_start=?3, period_incomplete=(?4 OR history_since='' OR history_since>?5) WHERE node_id=?1",
                            params![id, from.to_string(), period.date.to_string(), partial, first.to_string()])?;
                    }
                }
            }
            if let Some(p) = &n.traffic_correction {
                apply_traffic(&tx, id, p)?;
            }
        }
        tx.commit()?;
        Ok(found > 0)
    }

    /// Event insertion and trigger state changes commit together. Payloads contain no channel credentials.
    pub fn queue_notifications(
        &self,
        notes: &[crate::notify::Note],
        channels: &[&str],
        down: &[(i64, i64)],
        state: &[(String, i64)],
        digest: Option<&str>,
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for note in notes {
            tx.execute(
                "INSERT OR IGNORE INTO notification_event(id,created_at,payload) VALUES(?1,?2,?3)",
                params![note.id, note.time, serde_json::to_string(note)?],
            )?;
            for channel in channels {
                tx.execute("INSERT OR IGNORE INTO notification_delivery(event_id,channel,next_attempt_at) VALUES(?1,?2,?3)", params![note.id,channel,note.time])?;
            }
        }
        for (id, since) in down {
            tx.execute("UPDATE node SET down_since=?2 WHERE id=?1", params![id, since])?;
        }
        if !state.is_empty() {
            let mut upsert = tx.prepare_cached(
                "INSERT INTO alert_state(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            )?;
            for (key, value) in state {
                upsert.execute((key, value))?;
            }
        }
        if let Some(date) = digest {
            tx.execute("INSERT OR REPLACE INTO setting(key,value) VALUES('notify_expiry_sent',?1)", [date])?;
        }
        tx.commit()?;
        Ok(())
    }

    #[cfg(test)]
    pub fn due_notifications(&self, now: i64) -> Result<Vec<(String, String, String, i64)>> {
        let mut all = self.due_channel(now, "telegram")?;
        all.extend(self.due_channel(now, "webhook")?);
        Ok(all)
    }
    pub fn due_channel(&self, now: i64, channel: &str) -> Result<Vec<(String, String, String, i64)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT e.id,d.channel,e.payload,d.attempts FROM notification_delivery d
             JOIN notification_event e ON e.id=d.event_id
             WHERE d.status='pending' AND d.next_attempt_at<=?1
               AND (d.channel=?2 OR (?2='telegram' AND d.channel GLOB 'telegram:*'))
             ORDER BY d.next_attempt_at,e.created_at,e.rowid LIMIT 16",
        )?;
        let rows =
            stmt.query_map(params![now, channel], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn finish_notification(
        &self,
        id: &str,
        channel: &str,
        status: &str,
        error: &str,
        next: i64,
    ) -> Result<()> {
        self.conn().execute("UPDATE notification_delivery SET status=?3,attempts=attempts+1,last_error=?4,next_attempt_at=?5,delivered_at=CASE WHEN ?3='delivered' THEN ?6 ELSE NULL END WHERE event_id=?1 AND channel=?2", params![id,channel,status,error,next,Utc::now().timestamp()])?;
        Ok(())
    }

    pub fn notification_history(&self) -> Result<Vec<serde_json::Value>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT e.id,e.created_at,e.payload,d.channel,d.status,d.attempts,d.last_error,d.next_attempt_at FROM notification_event e JOIN notification_delivery d ON d.event_id=e.id ORDER BY e.created_at DESC,e.id DESC,d.channel LIMIT 100")?;
        let rows = stmt.query_map([], |r| {
            let payload: String = r.get(2)?;
            let payload: serde_json::Value = serde_json::from_str(&payload).unwrap_or_default();
            let key: String = r.get(3)?;
            let recipient = key.strip_prefix("telegram:");
            let channel = if recipient.is_some() { "telegram" } else { &key };
            Ok(serde_json::json!({"id":r.get::<_,String>(0)?,"created_at":r.get::<_,i64>(1)?,"title":payload["title"],"channel":channel,"recipient":recipient,"status":r.get::<_,String>(4)?,"attempts":r.get::<_,i64>(5)?,"last_error":r.get::<_,String>(6)?,"next_attempt_at":r.get::<_,i64>(7)?}))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn retry_notification(&self, id: &str) -> Result<usize> {
        Ok(self.conn().execute("UPDATE notification_delivery SET status='pending',attempts=0,next_attempt_at=?2,last_error='' WHERE event_id=?1 AND status='failed'", params![id,Utc::now().timestamp()])?)
    }

    pub fn alert_value(&self, key: &str) -> Option<i64> {
        self.conn()
            .prepare_cached("SELECT value FROM alert_state WHERE key=?1")
            .ok()
            .and_then(|mut query| query.query_row([key], |r| r.get(0)).ok())
    }

    pub fn renew_node(&self, id: i64, expected: &str) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let row: Option<(Option<String>, String)> = tx
            .query_row("SELECT expires_at,billing_cycle FROM node WHERE id=?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((Some(old), cycle)) = row else {
            anyhow::bail!("请先设置到期日");
        };
        if old != expected {
            anyhow::bail!("到期日已变化，请刷新后确认");
        }
        let months = match cycle.as_str() {
            "monthly" => 1,
            "quarterly" => 3,
            "semiannual" => 6,
            "yearly" => 12,
            "biennial" => 24,
            "triennial" => 36,
            _ => anyhow::bail!("当前付款周期不支持续费"),
        };
        let next = old
            .parse::<NaiveDate>()?
            .checked_add_months(chrono::Months::new(months))
            .context("到期日期超出范围")?
            .to_string();
        tx.execute("UPDATE node SET expires_at=?2,permanent=0 WHERE id=?1", params![id, next])?;
        tx.execute(
            "INSERT INTO renewal_history(node_id,old_date,new_date,created_at) VALUES(?1,?2,?3,?4)",
            params![id, old, next, Utc::now().timestamp()],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn renewals(&self, id: i64) -> Result<Vec<serde_json::Value>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT old_date,new_date,created_at,actor FROM renewal_history WHERE node_id=?1 ORDER BY id DESC LIMIT 20")?;
        let rows = stmt.query_map([id], |r| Ok(serde_json::json!({"old_date":r.get::<_,String>(0)?,"new_date":r.get::<_,String>(1)?,"created_at":r.get::<_,i64>(2)?,"actor":r.get::<_,String>(3)?})))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    #[cfg(test)]
    pub fn set_expiry(&self, id: i64, date: &str) -> Result<()> {
        self.conn().execute("UPDATE node SET expires_at=?2 WHERE id=?1", params![id, date])?;
        Ok(())
    }

    pub fn reorder_nodes(&self, ids: &[i64]) -> Result<()> {
        let unique: HashSet<_> = ids.iter().collect();
        if unique.len() != ids.len() {
            anyhow::bail!("node order contains duplicates");
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM node", [], |r| r.get(0))?;
        if count as usize != ids.len() {
            anyhow::bail!("node order must include every node");
        }
        for (sort, id) in ids.iter().enumerate() {
            if tx.execute("UPDATE node SET sort=?2 WHERE id=?1", params![id, sort as i64])? != 1 {
                anyhow::bail!("node order contains an unknown node");
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// False when no node has this id.
    pub fn delete_node(&self, id: i64) -> Result<bool> {
        let mut writer = self.conn();
        let conn = writer.transaction()?;
        if !conn.query_row("SELECT EXISTS(SELECT 1 FROM node WHERE id=?)", [id], |r| r.get::<_, bool>(0))? {
            return Ok(false);
        }
        crate::rollout::revoke_node(&conn, id)?;
        conn.execute("DELETE FROM setting WHERE key=?", [format!("terminal_node_{id}")])?;
        conn.execute("INSERT OR IGNORE INTO setting VALUES('report_identity_established','1')", [])?;
        crate::pairing::clear_ticket(&conn, id)?;
        // `ping_record` carries no foreign key -- it is WITHOUT ROWID and keyed
        // for the chart query -- so it is cleared explicitly. SQLite reassigns a
        // deleted node's id to the next node created, which would otherwise
        // inherit the removed machine's latency chart.
        conn.execute("DELETE FROM ping_record WHERE node_id = ?1", [id])?;
        for prefix in ["disk", "disk-active", "disk-last"] {
            conn.execute("DELETE FROM alert_state WHERE key=?1", [format!("{prefix}:{id}")])?;
        }
        for prefix in ["traffic", "probe", "probe-last", "probe-missing"] {
            conn.execute("DELETE FROM alert_state WHERE key LIKE ?1", [format!("{prefix}:{id}:%")])?;
        }
        conn.execute("DELETE FROM node WHERE id = ?1", [id])?;
        conn.commit()?;
        Ok(true)
    }

    /// Only the installation dialog needs the credential. Keep it out of Node.
    pub fn node_token(&self, id: i64) -> Result<Option<String>> {
        Ok(self.conn().query_row("SELECT token FROM node WHERE id=?", [id], |r| r.get(0)).optional()?)
    }

    /// Replaces a node's token, which immediately locks out the old one. False
    /// when no node has this id.
    pub fn reset_token(&self, id: i64, token: &str) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let old: Option<String> =
            tx.query_row("SELECT token FROM node WHERE id=?", [id], |r| r.get(0)).optional()?;
        if let Some(old) = old {
            tx.execute(
                "INSERT OR IGNORE INTO report_token_history VALUES(?,?)",
                params![crate::auth::sha256(&old), id],
            )?;
        }
        let updated = tx.execute("UPDATE node SET token=?2 WHERE id=?1", params![id, token])? > 0;
        crate::maintenance::revoke(&tx, id, false)?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn node_by_token(&self, token: &str) -> Result<Option<i64>> {
        Ok(self.conn().query_row("SELECT id FROM node WHERE token = ?1", [token], |r| r.get(0)).optional()?)
    }

    /// Stores the slow-changing facts an agent sends on connect, and reports
    /// whether the node still requires a country lookup.
    ///
    /// A new address invalidates the previous country, so the two move together in
    /// one statement: `SET` reads the row as it was, so the comparison is against
    /// the stored address rather than the one being written.
    pub fn save_facts(&self, id: i64, f: &serde_json::Value, ip: &str) -> Result<bool> {
        // The same rule `api::agent_register` applies to the name it receives:
        // these values come from an unvouched machine, control characters break
        // the panel's rows, and the length must be bounded. Six of them -- os,
        // kernel, arch, virt, cpu_name, agent_version -- go straight into the
        // anonymous public frame, which is rebuilt and pushed to every viewer
        // every two seconds, so without a ceiling one node would determine that
        // frame's size. 128 rather than 64: a real PRETTY_NAME runs to about 60
        // characters and a CPU model to about 50.
        let s = |k: &str| {
            f.get(k)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .chars()
                .filter(|c| !c.is_control())
                .take(128)
                .collect::<String>()
        };
        let n = |k: &str| f.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
        let conn = self.conn();
        conn.execute(
            "UPDATE node SET hostname=?2, os=?3, kernel=?4, arch=?5, virt=?6, cpu_name=?7,
                             cpu_cores=?8, mem_total=?9, swap_total=?10, disk_total=?11,
                             agent_version=?12, ip=?13, ipv4=?14, ipv6=?15,
                             country=CASE WHEN ip=?13 THEN country ELSE '' END
             WHERE id=?1",
            params![
                id,
                s("hostname"),
                s("os"),
                s("kernel"),
                s("arch"),
                s("virt"),
                s("cpu_name"),
                n("cpu_cores"),
                n("mem_total"),
                n("swap_total"),
                n("disk_total"),
                s("agent_version"),
                ip,
                s("ipv4"),
                s("ipv6")
            ],
        )?;
        Ok(conn.query_row("SELECT country = '' FROM node WHERE id=?1", [id], |r| r.get(0))?)
    }

    /// Records the country a lookup returned, unless the node moved to another
    /// address while the lookup was outstanding. This is the same rule
    /// `save_facts` encodes in its `CASE`: the country belongs to the address it
    /// was asked about, so a late answer for an address the node has left is not
    /// an answer about the node. Kept apart from the panel's own writes:
    /// `update_node` never touches this column.
    pub fn set_country(&self, id: i64, cc: &str, ip: &str) -> Result<()> {
        self.conn().execute("UPDATE node SET country=?2 WHERE id=?1 AND ip=?3", params![id, cc, ip])?;
        Ok(())
    }

    // ---- traffic ----

    /// Every node's counters in one query, because the node list renders a row per
    /// node and a query per node would queue the agents' writes behind it.
    ///
    /// The period counters are gated on the period they were written for. They
    /// restart lazily in `accumulate`, on the node's next report, so a node
    /// offline since before a boundary still holds the previous period's bytes on
    /// disk. This is the only reader, so the rule lives in one place.
    pub fn all_traffic(&self) -> rusqlite::Result<HashMap<i64, Traffic>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT t.node_id, t.total_rx, t.total_tx, t.month_rx, t.month_tx, t.month_start,
                    t.day_rx, t.day_tx, t.day_start, n.traffic_reset_day, t.period_incomplete, t.history_since, n.traffic_reset_time, n.traffic_timezone
                 FROM traffic t JOIN node n ON n.id = t.node_id",
        )?;
        let now = Utc::now();
        let day = now.with_timezone(&Local).date_naive().to_string();
        let rows = stmt.query_map([], |r| {
            // Zero rather than absent: a theme drawing a meter requires a
            // number.
            let current = |stored: String, now: &str, rx: i64, tx: i64| {
                if stored == now {
                    (rx, tx)
                } else {
                    (0, 0)
                }
            };
            let cycle = billing::period(now, r.get(9)?, r.get_ref(12)?.as_str()?, r.get_ref(13)?.as_str()?);
            let period = cycle.date.to_string();
            let (month_rx, month_tx) = current(r.get(5)?, &period, r.get(3)?, r.get(4)?);
            let (day_rx, day_tx) = current(r.get(8)?, &day, r.get(6)?, r.get(7)?);
            Ok((
                r.get::<_, i64>(0)?,
                Traffic {
                    total_rx: r.get(1)?,
                    total_tx: r.get(2)?,
                    month_rx,
                    month_tx,
                    traffic_incomplete: if r.get::<_, String>(5)? == period {
                        r.get(10)?
                    } else {
                        {
                            let since: String = r.get(11)?;
                            since.is_empty() || since > cycle.start.date_naive().to_string()
                        }
                    },
                    month_start: period,
                    day_rx,
                    day_tx,
                },
            ))
        })?;
        rows.collect()
    }

    #[cfg(test)]
    pub fn accumulate(&self, node_id: i64, boot_id: &str, counters: Option<(i64, i64)>) -> Result<Traffic> {
        self.accumulate_if_current(node_id, boot_id, counters, || true)?.context("test session retired")
    }

    /// Folds one live session's raw kernel counters into the node's running totals.
    ///
    /// A changed boot_id, or a counter that moved backwards, means the kernel
    /// restarted its counting; the total must not follow it downward. `None`
    /// denotes a report carrying no readable counters at all -- see below.
    ///
    /// The billing reset day is read here rather than passed in: it is one join
    /// from a row this already reads, and fetching it separately would cost every
    /// report a second acquisition of the single write connection.
    pub(crate) fn accumulate_if_current(
        &self,
        node_id: i64,
        boot_id: &str,
        counters: Option<(i64, i64)>,
        is_current: impl FnOnce() -> bool,
    ) -> Result<Option<Traffic>> {
        let mut connection = self.conn();
        // A reconnect may have replaced this session while it waited for SQLite.
        // Once past this check, the successor's reading cannot book until we commit.
        if !is_current() {
            return Ok(None);
        }
        let conn = connection.transaction()?;
        // Daily history stays on the Hub calendar even when the provider cycle uses another zone.
        let now = Utc::now();
        let date = now.with_timezone(&Local).date_naive();
        let today = date.to_string();
        let (mut traffic, has_baseline, same_boot, last_rx, last_tx, same_month, same_day) = conn
            .prepare_cached(
                "SELECT t.boot_id, t.last_rx, t.last_tx, t.total_rx, t.total_tx, t.month_rx, t.month_tx,
                    t.month_start, t.day_rx, t.day_tx, t.day_start, n.traffic_reset_day, t.history_since, t.period_incomplete, n.traffic_reset_time, n.traffic_timezone
                 FROM traffic t JOIN node n ON n.id = t.node_id WHERE t.node_id=?1",
            )?
            .query_row([node_id], |row| {
                // These strings belong to the current SQLite row. Compare them
                // before stepping the statement so no per-frame copies are needed.
                let previous_boot = row.get_ref(0)?.as_str()?;
                let cycle = billing::period(now, row.get(11)?, row.get_ref(14)?.as_str()?, row.get_ref(15)?.as_str()?);
                let period = cycle.date.to_string();
                let same_month = row.get_ref(7)?.as_str()? == period;
                let same_day = row.get_ref(10)?.as_str()? == today;
                let traffic_incomplete = if same_month {
                    row.get(13)?
                } else {
                    let since = row.get_ref(12)?.as_str()?;
                    since.is_empty() || since > cycle.start.date_naive().to_string().as_str()
                };
                let traffic = Traffic {
                    total_rx: row.get(3)?,
                    total_tx: row.get(4)?,
                    month_rx: if same_month { row.get(5)? } else { 0 },
                    month_tx: if same_month { row.get(6)? } else { 0 },
                    month_start: period,
                    traffic_incomplete,
                    day_rx: if same_day { row.get(8)? } else { 0 },
                    day_tx: if same_day { row.get(9)? } else { 0 },
                };
                Ok((traffic, !previous_boot.is_empty(), previous_boot == boot_id,
                    row.get::<_, i64>(1)?, row.get::<_, i64>(2)?, same_month, same_day))
            })?;

        // Only bytes this hub observed a counter climb through are booked.
        // Without a baseline under this exact boot there is nothing to subtract
        // from, and a bare reading represents the machine's entire history.
        //
        // The baseline can be missing in three ways, all handled identically. A
        // first report has none. A reading that shrank under the same boot lost
        // one -- an interface included in the sum has disappeared -- so the
        // reading is the remainder of that history and booking it would count it
        // twice. A changed boot_id means the counters restarted or,
        // indistinguishably from here, that a second machine shares the token.
        // Realigning costs the seconds since the reboot; the alternative costs
        // hundreds of gigabytes against a total that only increases.
        //
        // A fourth case: no reading at all. The row is left exactly as it was,
        // since writing zero would realign the baseline to zero and book the next
        // report's lifetime counter as a single delta.
        let (d_rx, d_tx) = match counters {
            None => (0, 0),
            Some(_) if !has_baseline || !same_boot => {
                // Logged in either case: on a healthy node this is a reboot,
                // while one every few seconds indicates two machines sharing a
                // token.
                if has_baseline {
                    info!("node {node_id} reports a new boot; re-aligning");
                }
                (0, 0)
            }
            Some((rx, tx)) => ((rx.saturating_sub(last_rx)).max(0), (tx.saturating_sub(last_tx)).max(0)),
        };
        // Saturating rather than a plain `+`: the release profile disables
        // overflow checks, so a total near i64::MAX would wrap to a large
        // negative -- a lifetime figure that has decreased. Two paths reach this
        // column: a node's own counters, which arrive from another repository's
        // binary, and `set_traffic`, through which the panel writes corrections.
        // Clamping here covers both rather than each caller separately.
        traffic.total_rx = traffic.total_rx.saturating_add(d_rx);
        traffic.total_tx = traffic.total_tx.saturating_add(d_tx);
        traffic.month_rx = traffic.month_rx.saturating_add(d_rx);
        traffic.month_tx = traffic.month_tx.saturating_add(d_tx);
        traffic.day_rx = traffic.day_rx.saturating_add(d_rx);
        traffic.day_tx = traffic.day_tx.saturating_add(d_tx);

        if let Some((rx, tx)) = counters {
            if !same_boot || rx != last_rx || tx != last_tx || !same_month || !same_day {
                conn.prepare_cached(
                    "UPDATE traffic SET boot_id=?2, last_rx=?3, last_tx=?4, total_rx=?5, total_tx=?6,
                                    month_rx=?7, month_tx=?8, month_start=?9, day_rx=?10, day_tx=?11,
                                    day_start=?12, period_incomplete=?13 WHERE node_id=?1",
                )?
                .execute(params![
                    node_id,
                    boot_id,
                    rx,
                    tx,
                    traffic.total_rx,
                    traffic.total_tx,
                    traffic.month_rx,
                    traffic.month_tx,
                    traffic.month_start,
                    traffic.day_rx,
                    traffic.day_tx,
                    today,
                    traffic.traffic_incomplete
                ])?;
            }
            // A missing reading must not turn an unobserved day into a measured zero.
            conn.prepare_cached(
                "INSERT INTO traffic_daily(node_id,day,rx,tx) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(node_id,day) DO UPDATE SET
                    rx=MIN(9223372036854775807,rx+excluded.rx),
                    tx=MIN(9223372036854775807,tx+excluded.tx)",
            )?
            .execute(params![node_id, today, d_rx, d_tx])?;
        }
        conn.commit()?;
        Ok(Some(traffic))
    }

    /// Allows the panel to correct a total, for example after moving a node to
    /// new hardware.
    ///
    /// The corrected month figures are stamped with the current period; otherwise
    /// they would belong to whichever period the row still held, `all_traffic`
    /// would read them back as zero, and the node's next report would restart the
    /// counter and discard the correction.
    ///
    /// False when no node has this id.
    pub fn set_traffic(&self, node_id: i64, p: &TrafficPatch) -> Result<bool> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let found = apply_traffic(&tx, node_id, p)?;
        tx.commit()?;
        Ok(found)
    }

    // ---- metrics ----

    /// The history row and the corresponding offline timestamp describe one report.
    pub fn record_minute(&self, node_id: i64, seen: i64, m: &serde_json::Value) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        Self::write_metric(&tx, node_id, seen / 60 * 60, m)?;
        Self::write_seen(&tx, node_id, seen)?;
        tx.commit()?;
        Ok(())
    }

    #[cfg(test)]
    pub fn insert_metric(&self, node_id: i64, ts: i64, m: &serde_json::Value) -> Result<()> {
        Self::write_metric(&self.conn(), node_id, ts, m)
    }

    fn write_metric(conn: &Connection, node_id: i64, ts: i64, m: &serde_json::Value) -> Result<()> {
        let f = |k: &str| m.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
        let n = |k: &str| m.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
        conn.prepare_cached(
            "INSERT OR REPLACE INTO metric
               (node_id, ts, cpu, mem_used, swap_used, disk_used, net_rx, net_tx, tcp, udp, procs)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        )?
        .execute(params![
            node_id,
            ts,
            f("cpu"),
            n("mem_used"),
            n("swap_used"),
            n("disk_used"),
            n("net_rx"),
            n("net_tx"),
            n("tcp"),
            n("udp"),
            n("procs")
        ])?;
        Ok(())
    }

    /// History for one node, thinned to one sample every `step` seconds.
    ///
    /// Bucketed rather than filtered on a multiple of `step`: rows normally land
    /// on the minute, but nothing enforces it, and a filter would return nothing
    /// for a stamp falling between grid lines.
    ///
    /// Averaged over the bucket rather than sampled from it. Keeping one row per
    /// bucket would reintroduce the 1/60 sampling the write side already rejects:
    /// the seven-day window integrated to 53.69 GB against the 27.52 GB the
    /// minutes hold, while averaging gives 28.02 GB, matching the accumulator.
    ///
    /// `swap_used`, `tcp`, `udp` and `procs` are stored but not returned, as
    /// nothing draws them from history. The columns are retained deliberately;
    /// `load1` was the fifth and has been removed, see `migrate_to_2`.
    ///
    /// The stamp is the bucket's start rather than a row inside it, so every
    /// series lands on one grid and the probe rows below can be shared.
    pub fn metrics(&self, node_id: i64, since: i64, step: i64) -> Result<Vec<serde_json::Value>> {
        let conn = self.history_conn();
        let mut stmt = conn.prepare_cached(
            "SELECT (MIN(ts)/?3)*?3, AVG(cpu), CAST(AVG(mem_used) AS INTEGER),
                    CAST(AVG(disk_used) AS INTEGER),
                    CAST(AVG(net_rx) AS INTEGER), CAST(AVG(net_tx) AS INTEGER)
             FROM metric WHERE node_id=?1 AND ts>=?2 GROUP BY ts/?3 ORDER BY ts/?3",
        )?;
        let rows = stmt.query_map(params![node_id, since, step], |r| {
            Ok(serde_json::json!({
                "ts": r.get::<_, i64>(0)?, "cpu": r.get::<_, f64>(1)?,
                "mem_used": r.get::<_, i64>(2)?, "disk_used": r.get::<_, i64>(3)?,
                "net_rx": r.get::<_, i64>(4)?, "net_tx": r.get::<_, i64>(5)?,
            }))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Drops history beyond the retention window. Traffic totals live in their
    /// own table precisely so history can be pruned freely.
    pub fn prune(&self, keep_days: i64) -> Result<usize> {
        let cutoff = Utc::now().timestamp() - keep_days * 86_400;
        let conn = self.conn();
        let mut removed = 0;
        for table in ["metric", "ping_record"] {
            let query = format!(
                "{} DELETE FROM {table} WHERE node_id IN (SELECT id FROM nodes) AND ts < ?1",
                history_nodes(table)
            );
            removed += conn.execute(&query, [cutoff])?;
        }
        conn.execute(
            "DELETE FROM traffic_daily WHERE day < ?1",
            [(Local::now().date_naive() - chrono::Days::new(400)).to_string()],
        )?;
        conn.execute("DELETE FROM notification_event WHERE created_at < ?1 AND NOT EXISTS(SELECT 1 FROM notification_delivery d WHERE d.event_id=notification_event.id AND d.status!='delivered')", [Utc::now().timestamp()-30*86400])?;
        Ok(removed)
    }

    // ---- ping ----

    pub fn ping_tasks(&self) -> Result<Vec<PingTask>> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT t.id, t.name, t.target, t.interval, a.node_id
             FROM ping_task t LEFT JOIN ping_node a ON a.task_id=t.id
             ORDER BY t.id, a.node_id",
        )?;
        let mut rows = stmt.query([])?;
        let mut tasks: Vec<PingTask> = Vec::new();
        while let Some(row) = rows.next()? {
            let id = row.get(0)?;
            if tasks.last().is_none_or(|t| t.id != id) {
                tasks.push(PingTask {
                    id,
                    name: row.get(1)?,
                    target: row.get(2)?,
                    interval: row.get(3)?,
                    nodes: Vec::new(),
                });
            }
            if let Some(node) = row.get::<_, Option<i64>>(4)? {
                tasks.last_mut().expect("task just read").nodes.push(node);
            }
        }
        Ok(tasks)
    }

    /// The maximum number of probes one node may be assigned.
    ///
    /// The agent enforces the same limit: `MAX_PING_TASKS` in that repository
    /// caps the list it will run, since a compromised or buggy hub could
    /// otherwise ask a node for hundreds of outbound connects per second. That
    /// cap is a defence and remains, but on its own it truncates silently,
    /// leaving one line in the node's journal while the hub continues pushing
    /// probes that never run and drawing charts that stay empty.
    ///
    /// The hub knows the total, so the hub issues the refusal. The two must stay
    /// in step; the agent's copy is the backstop rather than the message.
    const MAX_PROBES_PER_NODE: i64 = 64;

    /// The assignments are replaced wholesale, so they run in one transaction:
    /// failing between the delete and the inserts would unassign every node from
    /// a probe the panel still lists them under.
    pub fn save_ping_task(&self, t: &PingTask) -> Result<i64> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let old = if t.id > 0 {
            Some(tx.query_row("SELECT target,name FROM ping_task WHERE id=?", [t.id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?)
        } else {
            None
        };
        let changed = old.as_ref().is_some_and(|(target, _)| target != &t.target);
        let id = if t.id > 0 && !changed {
            tx.execute(
                "UPDATE ping_task SET name=?2, target=?3, interval=?4 WHERE id=?1",
                params![t.id, t.name, t.target, t.interval],
            )?;
            t.id
        } else {
            tx.execute(
                "INSERT INTO ping_task (id,name,target,interval) SELECT MAX(
                   COALESCE((SELECT MAX(id) FROM ping_task),0),COALESCE((SELECT MAX(id) FROM ping_segment),0)
                 )+1,?1,?2,?3",
                params![t.name, t.target, t.interval],
            )?;
            tx.last_insert_rowid()
        };
        if let Some((_, name)) = old.filter(|_| changed) {
            tx.execute("UPDATE ping_segment SET current_id=? WHERE current_id=?", (id, t.id))?;
            tx.execute("INSERT INTO ping_segment(id,current_id,name) VALUES(?,?,?)", (t.id, id, name))?;
            tx.execute("DELETE FROM ping_task WHERE id=?", [t.id])?;
            Self::clear_probe_alerts(&tx, t.id)?;
        }
        tx.execute("DELETE FROM ping_node WHERE task_id=?1", [id])?;
        for node in &t.nodes {
            // The foreign key is the check; naming the node turns SQLite's
            // "FOREIGN KEY constraint failed" into something the panel can show.
            tx.execute("INSERT INTO ping_node (task_id, node_id) VALUES (?1,?2)", params![id, node])
                .with_context(|| format!("节点 {node} 不存在"))?;
        }
        // Queried from the table after the rows are in rather than counted from
        // the request: an update replaces this task's own assignments, so
        // arithmetic on the way in would have to subtract them again. The
        // transaction makes this atomic with the write, and bailing here rolls it
        // back.
        let crowded: Option<i64> = tx
            .query_row(
                "SELECT node_id FROM ping_node GROUP BY node_id HAVING COUNT(*) > ?1 LIMIT 1",
                [Self::MAX_PROBES_PER_NODE],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(node) = crowded {
            anyhow::bail!(
                "节点 {node} 会被分配超过 {} 个探测任务，agent 最多只跑这么多，多出来的会被静默丢掉",
                Self::MAX_PROBES_PER_NODE
            );
        }
        tx.commit()?;
        Ok(id)
    }

    /// Deletes a probe and the results filed under it.
    ///
    /// `ping_record` carries no foreign key -- it is WITHOUT ROWID and keyed for
    /// the chart query -- so it is cleared explicitly, as in `delete_node`.
    /// SQLite reassigns a deleted probe's id to the next one created, and the
    /// chart selects on `task_id IN (assignments for this node)`: without this
    /// the new probe would draw the removed one's latency under its own name,
    /// with its timeouts folded into the loss figure.
    ///
    /// The delete is a scan -- the key begins at `node_id` -- comparable in cost
    /// to `prune`, for an action taken manually a few times a year.
    pub fn delete_ping_task(&self, id: i64) -> Result<()> {
        let mut writer = self.conn();
        let tx = writer.transaction()?;
        tx.execute("DELETE FROM ping_record WHERE task_id=?1 OR task_id IN (SELECT id FROM ping_segment WHERE current_id=?1)", [id])?;
        tx.execute("DELETE FROM ping_task WHERE id=?1", [id])?;
        Self::clear_probe_alerts(&tx, id)?;
        tx.commit()?;
        Ok(())
    }

    fn clear_probe_alerts(conn: &Connection, id: i64) -> Result<()> {
        for prefix in ["probe", "probe-last", "probe-missing"] {
            conn.execute("DELETE FROM alert_state WHERE key LIKE ?1", [format!("{prefix}:%:{id}")])?;
        }
        Ok(())
    }

    /// The task list pushed to one agent.
    ///
    /// Ordered, because the agent keeps the first [`Self::MAX_PROBES_PER_NODE`]
    /// as its backstop against a hub requesting hundreds. Unordered, a list at
    /// that boundary could yield a different subset on each push, restarting half
    /// the timers each time; `save_ping_task` prevents reaching that boundary,
    /// and this makes the backstop deterministic should a database arrive there
    /// by another route.
    pub fn ping_tasks_for(&self, node_id: i64) -> Result<Vec<serde_json::Value>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT t.id, t.target, t.interval FROM ping_task t
             JOIN ping_node n ON n.task_id = t.id WHERE n.node_id = ?1 ORDER BY t.id",
        )?;
        let rows = stmt.query_map([node_id], |r| {
            Ok(serde_json::json!({
                "id": r.get::<_, i64>(0)?, "target": r.get::<_, String>(1)?,
                "interval": r.get::<_, i64>(2)?
            }))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Probe names keyed by id, for labelling one node's latency chart. Names
    /// only: targets and node assignments remain behind `Admin`.
    ///
    /// Restricted to the probes assigned to that node, the only ones its chart
    /// has samples to label. A probe name is operator-supplied text that
    /// routinely carries a hostname or a customer, and the rest of the table
    /// belongs to nodes this caller may not be able to see.
    pub fn ping_task_names(&self, node_id: i64) -> Result<serde_json::Value> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, name FROM ping_task WHERE id IN (SELECT task_id FROM ping_node WHERE node_id=?1)
             UNION ALL SELECT s.id,s.name || '（历史）' FROM ping_segment s JOIN ping_node n ON n.task_id=s.current_id
             WHERE n.node_id=?1 AND EXISTS(SELECT 1 FROM ping_record r WHERE r.node_id=?1 AND r.task_id=s.id)",
        )?;
        let rows = stmt.query_map([node_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        let mut names = serde_json::Map::new();
        for row in rows {
            let (id, name) = row?;
            names.insert(id.to_string(), serde_json::json!(name));
        }
        Ok(serde_json::Value::Object(names))
    }

    /// Files one probe result, and only under a probe this node is assigned. A
    /// result for anything else is dropped rather than treated as an error, since
    /// the agent can do nothing useful with the distinction.
    ///
    /// The assignment is tested inside the statement because that is the only
    /// place it is atomic with the write: `ping_record` carries no foreign key,
    /// being WITHOUT ROWID and keyed for the chart query. Two cases arrive
    /// without an assignment. A result already in flight when the panel deleted
    /// its probe, which would otherwise land after `delete_ping_task` swept the
    /// history and be inherited by whichever probe SQLite assigns the id to next.
    /// And a node token in the wrong hands: every other write an agent can cause
    /// is bounded -- one `metric` row per node per minute, one `traffic` row per
    /// node -- while `task_id` is chosen by the reporter, making this the one
    /// write whose row count would otherwise be unbounded.
    ///
    /// The chart's `task_id IN (assignments)` filter hides both afterwards, but
    /// does not prevent the write, its storage, or the id being reused.
    pub fn insert_ping(&self, node_id: i64, task_id: i64, ts: i64, latency: i64) -> Result<bool> {
        let inserted = self
            .conn()
            .prepare_cached(
                "INSERT OR REPLACE INTO ping_record (node_id, task_id, ts, latency)
             SELECT ?1, ?2, ?3, ?4
             WHERE EXISTS (SELECT 1 FROM ping_node WHERE task_id = ?2 AND node_id = ?1)",
            )?
            .execute(params![node_id, task_id, ts, latency])?;
        Ok(inserted > 0)
    }

    /// Probe results for one node, one sample per probe per `step` seconds: the
    /// bucket's median round trip, its range, and the proportion lost.
    ///
    /// These stamps fall wherever the probe finished rather than on a minute, so
    /// the thinning buckets them instead of matching a multiple, as in `metrics`
    /// above. This is the larger half of that response, since a probe reports far
    /// more often than once a minute.
    ///
    /// [`PING_ROWS`] returns rows in time order, so a bucket is complete the
    /// moment the next opens and only one is held at a time -- at most the probes
    /// assigned to the node times the results one bucket spans.
    ///
    /// The same scan also feeds each probe's window loss, percentiles and
    /// jitter. Local probe errors break a jitter sequence but do not count as
    /// packet loss. Bucketing never changes the window statistics.
    pub fn ping_records(&self, node_id: i64, since: i64, step: i64) -> Result<PingHistory> {
        let mut history = PingHistory::default();
        let mut probes: HashMap<i64, ProbeWindow> = HashMap::new();
        let mut open: Vec<(i64, Vec<i64>, i64)> = Vec::new();
        let mut bucket = 0;
        {
            let conn = self.history_conn();
            let mut stmt = conn.prepare_cached(PING_ROWS)?;
            let mut rows = stmt.query(params![node_id, since, step])?;
            while let Some(row) = rows.next()? {
                let (b, task, latency) =
                    (row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?);
                if b != bucket {
                    close_bucket(&mut history.ping, &mut open, bucket * step);
                    bucket = b;
                }
                probes.entry(task).or_default().record(latency);
                if latency < -1 {
                    continue;
                }
                let probe = match open.iter().position(|(id, ..)| *id == task) {
                    Some(at) => &mut open[at],
                    None => {
                        open.push((task, Vec::new(), 0));
                        open.last_mut().expect("just pushed")
                    }
                };
                if latency == -1 {
                    probe.2 += 1;
                } else {
                    probe.1.push(latency);
                }
            }
        } // Release the snapshot and the reader before calculating the percentiles.
        close_bucket(&mut history.ping, &mut open, bucket * step);
        for (task, window) in probes {
            window.finish(task, &mut history);
        }
        Ok(history)
    }

    // ---- the database file itself ----

    /// The file this connection is open on, empty for `:memory:`.
    pub fn file(&self) -> String {
        main_file(&self.conn())
    }

    /// The retention window used by both `prune` and the data page. Stored as
    /// text by the settings form, so a missing or unparsable value falls back to
    /// the default rather than erroring.
    pub fn retention_days(&self) -> i64 {
        self.get("retention_days").and_then(|v| v.parse::<i64>().ok()).unwrap_or(7).clamp(1, 3_650)
    }

    /// What the panel's data page reads: how much space the file occupies, how
    /// much of that is free pages awaiting a `VACUUM`, and how far back the
    /// history actually reaches.
    ///
    /// `oldest` against `retention` is the one pair here that can indicate a
    /// fault: history older than the window means `prune` has not been running.
    pub fn stats(&self) -> Result<serde_json::Value> {
        // Before acquiring the connection: `conn()` returns a guard on a plain
        // Mutex, and `retention_days` acquires the same one.
        let retention = self.retention_days();
        let backup_success = self.get("backup_last_success");
        let backup_error = self.get("backup_last_error");
        let mut reader = self.history_conn();
        let conn = reader.transaction()?;
        let file = main_file(&conn);
        let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let free_pages: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        let mut oldest: Option<i64> = None;
        for table in ["metric", "ping_record"] {
            let query = format!(
                "{} SELECT MIN((SELECT MIN(ts) FROM {table} WHERE node_id=nodes.id)) FROM nodes",
                history_nodes(table)
            );
            if let Some(ts) = conn.query_row(&query, [], |r| r.get::<_, Option<i64>>(0))? {
                oldest = Some(oldest.map_or(ts, |prior| prior.min(ts)));
            }
        }
        let mut rows = serde_json::Map::new();
        for table in TABLES {
            let n: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?;
            rows.insert(table.to_owned(), serde_json::json!(n));
        }
        conn.commit()?;
        drop(reader);
        Ok(serde_json::json!({
            "path": file,
            "size": bytes_of(&file),
            "wal": bytes_of(&format!("{file}-wal")),
            "free": free_pages * page_size,
            "oldest": oldest,
            "retention": retention,
            "backup_success": backup_success,
            "backup_error": backup_error,
            "rows": rows,
        }))
    }

    /// Writes a consistent copy of the live database to `dest`, which must not
    /// already exist.
    ///
    /// `VACUUM INTO` is SQLite's own mechanism for this: one statement, a single
    /// read transaction, and a compacted copy with free pages already dropped. It
    /// reads the whole file, so the caller runs it off the runtime -- every other
    /// statement here is sub-millisecond, this one is not.
    pub fn backup_into(&self, dest: &str) -> Result<()> {
        // A second connection to the same file. `VACUUM INTO` only reads, and WAL
        // allows it to read a consistent snapshot while the agents continue
        // writing through the first -- exporting is the one heavy operation here
        // that need not block them. A fresh connection inherits none of the
        // PRAGMAs in SCHEMA, so the busy timeout must be set again or a
        // checkpoint racing this read returns SQLITE_BUSY immediately.
        let reader = Connection::open(self.file())?;
        reader.busy_timeout(std::time::Duration::from_secs(5))?;
        reader.execute("VACUUM INTO ?1", [dest])?;
        // The copy is the credential store in one portable file: node tokens in
        // the clear, the GitHub secret, the password hash. SQLite creates it
        // under the umask, which at the usual 022 is world-readable.
        own_only(dest);
        Ok(())
    }

    /// Rebuilds the file, reclaiming the pages deleted history left behind.
    /// Returns the bytes recovered.
    ///
    /// SQLite's constraints on `VACUUM`, and why they hold here: it cannot run
    /// inside a transaction or with a live statement on the connection (there is
    /// one connection, and this call owns it); it requires roughly as much free
    /// disk as the database itself, and a failure rolls back leaving the original
    /// untouched; and it can renumber rowids, which nothing here keys on, since
    /// `metric` and `ping_record` are WITHOUT ROWID and every other table
    /// declares its own primary key.
    ///
    /// In WAL mode the rewrite lands in the WAL first, so without the checkpoint
    /// the file on disk grows rather than shrinking.
    pub fn vacuum(&self) -> Result<i64> {
        let conn = self.conn();
        let file = main_file(&conn);
        let before = on_disk(&file);
        conn.execute_batch("VACUUM")?;
        // Best effort: the space is already reclaimed within the database, and a
        // checkpoint that cannot run now does not constitute a failed vacuum.
        let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        Ok((before - on_disk(&file)).max(0))
    }

    /// What a file must satisfy before a single page of it is copied over the
    /// live database. Restore is the one operation here that destroys data, and
    /// the file behind it originates from a disk this hub knows nothing about.
    ///
    /// **Writes to `src`.** The migrations an older backup requires run here, on
    /// the upload, rather than after copying: everything that can fail does so
    /// while the live database is still untouched. The caller owns that file and
    /// deletes it in either case.
    pub fn check_backup(&self, src: &str) -> Result<()> {
        // Read-write rather than read-only: a plain copy of a running hub's
        // database is in WAL mode, and SQLite cannot open such a file read-only
        // without its -shm companion.
        let candidate = Connection::open(src)?;
        let health: String = candidate
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .map_err(|e| anyhow::anyhow!("not a readable SQLite database: {e}"))?;
        if health != "ok" {
            anyhow::bail!("the file is a damaged database: {health}");
        }
        // Pages are copied verbatim, so whatever schema the file carries becomes
        // the schema this hub runs its statements against. A view or trigger
        // where a table belongs would route every subsequent write through
        // externally supplied code.
        let plotted: i64 = candidate.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type IN ('view', 'trigger')",
            [],
            |r| r.get(0),
        )?;
        if plotted > 0 {
            anyhow::bail!("the file carries views or triggers, which a hub backup never does");
        }
        for table in TABLES {
            let found: i64 = candidate.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |r| r.get(0),
            )?;
            if found == 0 {
                anyhow::bail!("the file is not a hub backup: no {table} table");
            }
        }
        let version: i64 = candidate.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            anyhow::bail!(
                "the backup is from a newer hub (schema {version}, this one reads {SCHEMA_VERSION}); upgrade first"
            );
        }
        // The online backup API refuses a page size change while the destination
        // is in WAL mode; an explicit message is clearer than SQLITE_READONLY.
        let theirs: i64 = candidate.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let ours: i64 = self.conn().query_row("PRAGMA page_size", [], |r| r.get(0))?;
        if theirs != ours {
            anyhow::bail!("the backup uses a {theirs}-byte page, this database uses {ours}");
        }
        // Brought up to this build's schema here, on the upload. Run after the
        // copy instead, a failed migration would leave the hub on a database it
        // could not use while reporting a failure to the panel -- the one
        // arrangement in which the restore has failed and the original data is
        // also gone.
        migrate(&candidate, version)?;
        // The migration lands in a -wal beside a backup taken from a running hub.
        // Checkpointed here so the copy below reads a single file.
        let _ = candidate.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));

        // Table names are not a schema. Pages are copied verbatim, so the columns
        // the file carries become the ones this hub's statements run against, and
        // eight correctly named tables holding the wrong columns pass every gate
        // above while leaving the database unusable.
        //
        // Compared against a database this build creates for itself, so there is
        // no second column list to keep in step with `SCHEMA`. Names are compared
        // as sets rather than as stored DDL: a migrated old backup reaches the
        // same columns through `ALTER TABLE`, whose text never matches a fresh
        // `CREATE TABLE`. Extra columns are ignored.
        let reference = Connection::open_in_memory()?;
        reference.execute_batch(SCHEMA)?;
        migrate(&reference, SCHEMA_VERSION)?;
        for table in TABLES.iter().chain(EXTRA_TABLES.iter()) {
            let want = columns_of(&reference, table)?;
            let got = columns_of(&candidate, table)?;
            let mut missing: Vec<&str> = want.difference(&got).map(String::as_str).collect();
            if !missing.is_empty() {
                missing.sort_unstable();
                anyhow::bail!("the file's {table} table is missing {}", missing.join(", "));
            }
        }
        Ok(())
    }

    /// Copies a checked backup over the live database page by page through
    /// SQLite's online backup API: the destination retains its file, permissions
    /// and journal mode, and a partial failure rolls back rather than leaving
    /// half a database behind.
    ///
    /// Call [`Db::check_backup`] first, as it is what brings `src` to this
    /// build's schema; the copy is then the last step and nothing after it can
    /// fail. Like the other two, this reads and writes the whole file and belongs
    /// off the runtime.
    pub fn restore_from(&self, src: &str) -> Result<()> {
        // Keep legacy numeric batch IDs from being reused when a backup rewinds
        // sqlite_sequence. The live connection remains locked through the copy.
        // If there is a separate reader, let its snapshot finish first. No
        // ordinary read needs the writer while it owns this guard.
        let _reader = self.history.as_ref().map(|reader| reader.lock().unwrap_or_else(|e| e.into_inner()));
        let mut conn = self.conn();
        let sequence: i64 = conn.query_row(
            "SELECT coalesce(max(seq),0) FROM sqlite_sequence WHERE name='upgrade_batch'",
            [],
            |r| r.get(0),
        )?;
        let mut candidate = Connection::open(src)?;
        let tx = candidate.transaction()?;
        bind_legacy_telegram(&tx)?;
        tx.execute("DELETE FROM session", [])?;
        tx.execute("DELETE FROM upgrade_worker", [])?;
        tx.execute("UPDATE node_maintenance SET key_hash=NULL", [])?;
        tx.execute("DELETE FROM setting WHERE key GLOB 'maintenance-pair:*'", [])?;
        tx.execute("DELETE FROM setting WHERE key IN ('register_key','register_until')", [])?;
        restore_credentials::preserve_login(&conn, &tx)?;
        restore_credentials::reconcile(&conn, &tx)?;
        crate::rollout::invalidate_running(
            &tx,
            "数据库已恢复，请核对节点版本后重试",
            chrono::Utc::now().timestamp(),
        )?;
        if sequence > 0
            && tx
                .execute("UPDATE sqlite_sequence SET seq=max(seq,?) WHERE name='upgrade_batch'", [sequence])?
                == 0
        {
            tx.execute("INSERT INTO sqlite_sequence(name,seq) VALUES('upgrade_batch',?)", [sequence])?;
        }
        tx.commit()?;
        candidate.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        drop(candidate);
        conn.restore(rusqlite::MAIN_DB, src, None::<fn(rusqlite::backup::Progress)>)?;
        Ok(())
    }

    pub fn session_identity(&self, hash: &str) -> Option<SessionIdentity> {
        self.conn()
            .query_row(
                "SELECT kind,identity,expires_at FROM session WHERE token_hash=?1 AND expires_at>?2",
                params![hash, Utc::now().timestamp()],
                |r| {
                    Ok(SessionIdentity {
                        kind: r.get(0)?,
                        identity: r.get(1)?,
                        issued_at: crate::auth::issued_at(r.get(2)?),
                    })
                },
            )
            .ok()
    }
    pub fn terminal_audit(&self, actor: &str, node: i64, action: &str, correlation: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO terminal_audit(ts,actor,node_id,action,correlation) VALUES(?1,?2,?3,?4,?5)",
            params![Utc::now().timestamp(), actor, node, action, correlation],
        )?;
        conn.execute(
            "DELETE FROM terminal_audit WHERE id <= (SELECT COALESCE(MAX(id),0)-2000 FROM terminal_audit)",
            [],
        )?;
        Ok(())
    }
    pub fn terminal_history(&self) -> Result<Vec<serde_json::Value>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT ts,actor,node_id,action,correlation FROM terminal_audit ORDER BY id DESC LIMIT 100",
        )?;
        let rows = stmt.query_map([], |r| Ok(serde_json::json!({"ts":r.get::<_,i64>(0)?, "actor":r.get::<_,String>(1)?, "node_id":r.get::<_,i64>(2)?, "action":r.get::<_,String>(3)?, "correlation":r.get::<_,String>(4)?})))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    // ---- sessions ----

    pub fn create_session(&self, token_hash: &str, expires_at: i64) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO session (token_hash, expires_at) VALUES (?1, ?2)",
            params![token_hash, expires_at],
        )?;
        Ok(())
    }

    pub fn session_valid(&self, token_hash: &str) -> bool {
        // Cache only the compiled statement. Check expiry and revocation on every live tick.
        let conn = self.conn();
        let Ok(mut stmt) =
            conn.prepare_cached("SELECT 1 FROM session WHERE token_hash=?1 AND expires_at > ?2")
        else {
            return false;
        };
        stmt.exists(params![token_hash, Utc::now().timestamp()]).unwrap_or(false)
    }

    /// Live sessions, newest first. Expired rows are filtered here rather than
    /// left to `expire_sessions`, which sweeps only once an hour.
    pub fn sessions(&self) -> Result<Vec<(String, i64)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT token_hash, expires_at FROM session WHERE expires_at > ?1 ORDER BY expires_at DESC",
        )?;
        let rows = stmt
            .query_map([Utc::now().timestamp()], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    pub fn drop_session(&self, token_hash: &str) -> Result<()> {
        self.conn().execute("DELETE FROM session WHERE token_hash=?1", [token_hash])?;
        Ok(())
    }

    /// Invalidates every login. Used when the admin password changes.
    pub fn drop_all_sessions(&self) -> Result<()> {
        self.conn().execute("DELETE FROM session", [])?;
        Ok(())
    }

    pub fn expire_sessions(&self) -> Result<()> {
        self.conn().execute("DELETE FROM session WHERE expires_at <= ?1", [Utc::now().timestamp()])?;
        Ok(())
    }
}

/// Turns one finished bucket into a row per probe, stamped with the bucket's
/// start so every series lands on the same grid.
///
/// Median rather than mean: one SYN retransmit is tens of milliseconds and would
/// drag a mean, and it is the reading that is wrong rather than the link.
///
/// `latency` is null when an entire bucket timed out. `loss` is the percentage
/// that did, included only when non-zero -- a healthy day is 2,880 rows, and
/// `"loss":0` on each would add 29 kB of nothing. Rounded up, so that the absence
/// of a `loss` key means no timeouts occurred: truncating would report a bucket
/// that lost 1 of 180 as clean.
fn close_bucket(out: &mut Vec<PingPoint>, open: &mut Vec<(i64, Vec<i64>, i64)>, ts: i64) {
    // Ordered by probe rather than by which answered first in this bucket, since
    // the chart shades its lines by arrival order.
    open.sort_unstable_by_key(|(task, ..)| *task);
    for (task, mut answered, lost) in open.drain(..) {
        answered.sort_unstable();
        let middle = match answered.len() {
            0 => None,
            n if n % 2 == 1 => Some(answered[n / 2]),
            n => Some((answered[n / 2 - 1] + answered[n / 2]) / 2),
        };
        let band = answered.first().zip(answered.last()).and_then(|(&lo, &hi)| (hi > lo).then_some([lo, hi]));
        let loss = (lost > 0).then(|| {
            let total = answered.len() as i64 + lost;
            (100 * lost + total - 1) / total
        });
        out.push(PingPoint { band, latency: middle, loss, task_id: task, ts });
    }
}

fn row_to_node(r: &rusqlite::Row<'_>) -> Node {
    let s = |i: &str| r.get::<_, String>(i).unwrap_or_default();
    let n = |i: &str| r.get::<_, i64>(i).unwrap_or(0);
    Node {
        id: n("id"),
        name: s("name"),
        public: r.get::<_, bool>("public").unwrap_or(true),
        sort: n("sort"),
        price: r.get::<_, f64>("price").unwrap_or(0.0),
        currency: s("currency"),
        billing_cycle: s("billing_cycle"),
        expires_at: r.get::<_, Option<String>>("expires_at").unwrap_or(None),
        remark: s("remark"),
        tags: s("tags"),
        website: s("website"),
        permanent: n("permanent") != 0,
        muted_until: n("muted_until"),
        traffic_limit: n("traffic_limit"),
        traffic_mode: s("traffic_mode"),
        traffic_reset_day: n("traffic_reset_day") as u32,
        traffic_timezone: s("traffic_timezone"),
        traffic_reset_time: s("traffic_reset_time"),
        traffic_base: r.get("traffic_base").unwrap_or(1024),
        hostname: s("hostname"),
        os: s("os"),
        kernel: s("kernel"),
        arch: s("arch"),
        virt: s("virt"),
        cpu_name: s("cpu_name"),
        cpu_cores: n("cpu_cores"),
        mem_total: n("mem_total"),
        swap_total: n("swap_total"),
        disk_total: n("disk_total"),
        agent_version: s("agent_version"),
        ip: s("ip"),
        ipv4: s("ipv4"),
        ipv6: s("ipv6"),
        country: s("country"),
        country_override: s("country_override"),
        last_seen: n("last_seen"),
        notify: n("notify") != 0,
        down_since: n("down_since"),
    }
}

fn apply_traffic(conn: &Connection, node_id: i64, p: &TrafficPatch) -> Result<bool> {
    if [p.total_rx, p.total_tx, p.month_rx, p.month_tx].into_iter().flatten().any(|v| v < 0) {
        anyhow::bail!("traffic must be non-negative");
    }
    let Some((day, clock, zone)) = conn
        .query_row(
            "SELECT traffic_reset_day,traffic_reset_time,traffic_timezone FROM node WHERE id=?1",
            [node_id],
            |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
        )
        .optional()?
    else {
        return Ok(false);
    };
    let cycle = billing::period(Utc::now(), day, &clock, &zone);
    let period = cycle.date.to_string();
    conn.execute(
            "UPDATE traffic SET total_rx=COALESCE(?2,total_rx), total_tx=COALESCE(?3,total_tx),
                 month_rx=COALESCE(?4,CASE WHEN month_start=?6 THEN month_rx ELSE 0 END),
                 month_tx=COALESCE(?5,CASE WHEN month_start=?6 THEN month_tx ELSE 0 END), month_start=?6,
                 period_incomplete=CASE WHEN ?4 IS NOT NULL AND ?5 IS NOT NULL THEN 0 WHEN month_start=?6 THEN period_incomplete ELSE (history_since='' OR history_since>?7) END
             WHERE node_id=?1",
            params![node_id, p.total_rx, p.total_tx, p.month_rx, p.month_tx, period, cycle.start.date_naive().to_string()],
        )?;
    if p.month_rx.is_some() || p.month_tx.is_some() {
        conn.execute(
            "UPDATE traffic SET history_since=?2 WHERE node_id=?1",
            params![node_id, (Local::now().date_naive() + chrono::Days::new(1)).to_string()],
        )?;
    }
    Ok(true)
}

/// Start of the billing period containing `today`, given a reset day of month.
/// A reset day past the end of a short month lands on that month's last day.
pub fn period_start(today: NaiveDate, reset_day: u32) -> NaiveDate {
    let day = reset_day.clamp(1, 31);
    let clamped = |y: i32, m: u32| {
        let last =
            NaiveDate::from_ymd_opt(if m == 12 { y + 1 } else { y }, if m == 12 { 1 } else { m + 1 }, 1)
                .unwrap()
                .pred_opt()
                .unwrap()
                .day();
        NaiveDate::from_ymd_opt(y, m, day.min(last)).unwrap()
    };
    let this = clamped(today.year(), today.month());
    if today >= this {
        this
    } else if today.month() == 1 {
        clamped(today.year() - 1, 12)
    } else {
        clamped(today.year(), today.month() - 1)
    }
}

#[cfg(test)]
mod tests {
    mod maintenance_bench;
    use super::*;

    fn db() -> Db {
        Db::open(":memory:").unwrap()
    }

    #[test]
    fn version_ten_upgrade_rows_keep_history_and_clear_finished_deadlines() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute_batch("CREATE TABLE upgrade_item (
            batch INTEGER NOT NULL,pos INTEGER NOT NULL,node INTEGER NOT NULL,status TEXT NOT NULL DEFAULT 'queued',
            previous_session TEXT NOT NULL DEFAULT '',deadline INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY(batch,pos),UNIQUE(batch,node));
            INSERT INTO upgrade_item(batch,pos,node,status,deadline) VALUES(3,0,2,'verified',12345);").unwrap();
        migrate(&conn, 10).unwrap();
        let row = conn
            .query_row(
                "SELECT node,status,deadline,reason,updated_at,attempt FROM upgrade_item WHERE batch=3",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(row, (2, "verified".into(), 0, String::new(), 0, String::new()));
    }

    #[test]
    fn a_bad_correction_rolls_back_metadata_and_period_changes() {
        let db = db();
        let id = db
            .create_node(
                &Node { name: "original".into(), traffic_reset_day: 1, ..Default::default() },
                "atomic",
            )
            .unwrap();
        let result = db.update_node(
            id,
            &NodePatch {
                name: Some("changed".into()),
                traffic_reset_day: Some(5),
                traffic_correction: Some(TrafficPatch { month_rx: Some(-1), ..Default::default() }),
                ..Default::default()
            },
        );
        assert!(result.is_err());
        let node = db.node(id).unwrap().unwrap();
        assert_eq!(node.name, "original");
        assert_eq!(node.traffic_reset_day, 1);
    }

    #[test]
    fn changing_periods_uses_daily_evidence_and_marks_missing_history() {
        let db = db();
        let today = Local::now().date_naive();
        let day = if today.day() > 1 { today.day() } else { 31 };
        let period = period_start(today, day).to_string();
        let id = db
            .create_node(&Node { name: "meter".into(), traffic_reset_day: 1, ..Default::default() }, "daily")
            .unwrap();
        db.accumulate(id, "boot", Some((0, 0))).unwrap();
        db.accumulate(id, "boot", Some((123, 456))).unwrap();
        db.conn().execute("UPDATE traffic SET history_since='9999-01-01' WHERE node_id=?1", [id]).unwrap();
        db.update_node(id, &NodePatch { traffic_reset_day: Some(day), ..Default::default() }).unwrap();
        let t = &db.all_traffic().unwrap()[&id];
        assert_eq!((t.total_rx, t.total_tx, t.month_rx, t.month_tx), (123, 456, 123, 456));
        assert_eq!(t.month_start, period);
        assert!(t.traffic_incomplete);
        db.set_traffic(id, &TrafficPatch { month_rx: Some(200), month_tx: Some(500), ..Default::default() })
            .unwrap();
        assert!(!db.all_traffic().unwrap()[&id].traffic_incomplete);
        db.accumulate(id, "boot", Some((124, 457))).unwrap();
        assert_eq!(db.all_traffic().unwrap()[&id].month_rx, 201);
        assert_eq!(db.all_traffic().unwrap()[&id].total_rx, 124);
    }

    #[test]
    fn provider_partial_first_day_is_not_charged_and_calibration_survives_base_only_edit() {
        let db = db();
        let id = db
            .create_node(
                &Node { name: "meter".into(), traffic_reset_day: 1, ..Default::default() },
                "provider",
            )
            .unwrap();
        let date = Local::now().date_naive();
        let clock = "12:34:56";
        let previous_day = date.pred_opt().unwrap().day();
        let cycle = billing::period(Utc::now(), previous_day, clock, "");
        let boundary_day = cycle.start.date_naive();
        db.conn()
            .execute(
                "INSERT INTO traffic_daily(node_id,day,rx,tx) VALUES(?,?,5000,7000),(?,?,250,750)",
                params![id, boundary_day.to_string(), id, boundary_day.succ_opt().unwrap().to_string()],
            )
            .unwrap();
        let patch = |v| serde_json::from_value::<NodePatch>(v).unwrap();
        db.update_node(
            id,
            &patch(serde_json::json!({"traffic_reset_day":previous_day,"traffic_reset_time":clock})),
        )
        .unwrap();
        let t = db.all_traffic().unwrap().remove(&id).unwrap();
        assert_eq!((t.month_rx, t.month_tx, t.traffic_incomplete), (250, 750, true));
        db.set_traffic(id, &TrafficPatch { month_rx: Some(670), month_tx: Some(890), ..Default::default() })
            .unwrap();
        db.update_node(id, &patch(serde_json::json!({"traffic_base":1000}))).unwrap();
        let t = db.all_traffic().unwrap().remove(&id).unwrap();
        assert_eq!((t.month_rx, t.month_tx, t.traffic_incomplete), (670, 890, false));
        let node = db.node(id).unwrap().unwrap();
        assert_eq!(node.traffic_base, 1000);
        assert_eq!(node.traffic_reset_time, clock);
        db.accumulate(id, "boot", Some((20, 60))).unwrap();
        let t = db.accumulate(id, "boot", Some((27, 66))).unwrap();
        assert_eq!((t.month_rx, t.month_tx, t.day_rx, t.day_tx), (677, 896, 7, 6));
    }

    #[test]
    fn v12_migration_preserves_old_ledger_and_merchant_defaults() {
        let db = db();
        let id = db
            .create_node(
                &Node { name: "legacy".into(), traffic_reset_day: 1, ..Default::default() },
                "legacy",
            )
            .unwrap();
        db.set_traffic(
            id,
            &TrafficPatch { month_rx: Some(7123), month_tx: Some(8910), ..Default::default() },
        )
        .unwrap();
        {
            let conn = db.conn();
            conn.execute_batch("ALTER TABLE node DROP COLUMN traffic_timezone;
                ALTER TABLE node DROP COLUMN traffic_reset_time; ALTER TABLE node DROP COLUMN traffic_base; PRAGMA user_version=12;").unwrap();
            migrate(&conn, 12).unwrap();
        }
        let t = db.all_traffic().unwrap().remove(&id).unwrap();
        assert_eq!((t.month_rx, t.month_tx), (7123, 8910));
        let n = db.node(id).unwrap().unwrap();
        assert_eq!(
            (n.traffic_base, n.traffic_reset_time.as_str(), n.traffic_timezone.as_str()),
            (1024, "00:00:00", "")
        );
    }

    #[test]
    fn v13_migration_keeps_automatic_geolocation() {
        let db = db();
        let id = node(&db, 1);
        db.save_facts(id, &serde_json::json!({}), "198.51.100.9").unwrap();
        db.set_country(id, "GB", "198.51.100.9").unwrap();
        let conn = db.conn();
        conn.execute_batch("ALTER TABLE node DROP COLUMN country_override; PRAGMA user_version=13;").unwrap();
        migrate(&conn, 13).unwrap();
        drop(conn);
        let n = db.node(id).unwrap().unwrap();
        assert_eq!(n.country, "GB");
        assert!(n.country_override.is_empty());
    }

    #[test]
    fn renewal_is_explicit_logged_and_rejects_repeated_submission() {
        let db = db();
        let id = db
            .create_node(
                &Node {
                    name: "billing".into(),
                    expires_at: Some("2026-01-31".into()),
                    billing_cycle: "monthly".into(),
                    ..Default::default()
                },
                "renew",
            )
            .unwrap();
        db.renew_node(id, "2026-01-31").unwrap();
        assert_eq!(db.node(id).unwrap().unwrap().expires_at.as_deref(), Some("2026-02-28"));
        assert!(db.renew_node(id, "2026-01-31").is_err());
        assert_eq!(db.renewals(id).unwrap().len(), 1);
    }

    #[test]
    fn old_telegram_queue_stays_with_its_original_chat_after_expansion() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        db.set("notify_telegram_chat", "@Original").unwrap();
        let old = crate::notify::Note { id: "old".into(), time: 10, ..Default::default() };
        db.queue_notifications(&[old], &["telegram"], &[], &[], None).unwrap();
        db.finish_notification("old", "telegram", "pending", "timeout", 30).unwrap();
        drop(db);
        let db = Db::open(&scratch.0).unwrap();
        db.set("notify_telegram_chat", "42\n@original").unwrap();
        drop(db);
        let db = Db::open(&scratch.0).unwrap();
        assert!(db.due_notifications(29).unwrap().is_empty());
        let due = db.due_notifications(30).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].1, "telegram:@original");
        assert_eq!(due[0].3, 1);
    }

    #[test]
    fn outbox_and_trigger_state_survive_restart_and_commit_together() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let id = db.create_node(&Node { name: "outbox".into(), ..Default::default() }, "outbox").unwrap();
        let note = crate::notify::Note {
            id: "durable-event".into(),
            event: "offline".into(),
            time: 1,
            title: "test".into(),
            ..Default::default()
        };
        db.queue_notifications(std::slice::from_ref(&note), &["webhook"], &[(id, 99)], &[], None).unwrap();
        drop(db);
        let db = Db::open(&scratch.0).unwrap();
        assert_eq!(db.due_notifications(10).unwrap().len(), 1);
        assert_eq!(db.node(id).unwrap().unwrap().down_since, 99);
        db.conn().execute_batch("CREATE TRIGGER reject_delivery BEFORE INSERT ON notification_delivery BEGIN SELECT RAISE(ABORT,'test'); END").unwrap();
        let second = crate::notify::Note { id: "rejected".into(), ..note };
        assert!(db.queue_notifications(&[second], &["webhook"], &[(id, 123)], &[], None).is_err());
        assert_eq!(db.node(id).unwrap().unwrap().down_since, 99);
        assert_eq!(db.notification_history().unwrap().len(), 1);
        db.finish_notification("durable-event", "webhook", "delivered", "", 0).unwrap();
        assert!(db.due_notifications(10).unwrap().is_empty());
        assert_eq!(db.retry_notification("durable-event").unwrap(), 0);
    }

    /// PRAGMA settings are per connection, so a value read through any other
    /// handle proves nothing about the one the hub writes through.
    #[test]
    fn the_tuning_pragmas_reach_the_connection_the_hub_uses() {
        let db = db();
        let conn = db.conn();
        let read = |p: &str| conn.query_row(&format!("PRAGMA {p}"), [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(read("cache_size"), -8192, "8 MiB of page cache");
        assert_eq!(read("wal_autocheckpoint"), 256);
        assert_eq!(read("journal_size_limit"), 1_048_576);
        assert_eq!(read("busy_timeout"), 5_000);
    }

    /// A real file, since these three tests exist to exercise what happens to
    /// one. Removed by the test that created it.
    struct Scratch(String);

    impl Scratch {
        fn new() -> Self {
            Self(
                std::env::temp_dir()
                    .join(format!("monitor-test-{}.db", rand::random::<u64>()))
                    .to_string_lossy()
                    .into_owned(),
            )
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm", ".copy"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0));
            }
        }
    }

    #[test]
    fn an_open_history_snapshot_allows_reports_and_then_sees_the_commit() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let id = node(&db, 1);
        let mut reader = db.history_conn();
        assert!(reader.is_readonly(rusqlite::MAIN_DB).unwrap());
        let tx = reader.transaction().unwrap();
        let count = || tx.query_row("SELECT count(*) FROM metric", [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(count(), 0);
        db.insert_metric(id, 120, &serde_json::json!({"cpu": 1.0})).unwrap();
        assert_eq!(count(), 0, "the chart should keep a consistent snapshot");
        tx.commit().unwrap();
        drop(reader);
        assert_eq!(db.metrics(id, 0, 60).unwrap().len(), 1, "the next read sees the report");

        let memory = Db::open("file:history-fallback?mode=memory&cache=shared").unwrap();
        assert!(memory.history.is_none());
        let id = node(&memory, 1);
        memory.insert_metric(id, 120, &serde_json::json!({"cpu": 1.0})).unwrap();
        assert_eq!(memory.metrics(id, 0, 60).unwrap().len(), 1);
    }

    /// Backup and restore are the two operations that can lose every row in the
    /// database, so this exercises the whole path: take a copy, modify the live
    /// database, restore the copy, and confirm the change is gone.
    #[test]
    fn restore_preserves_rotations_and_allows_fresh_host_recovery() {
        let scratch = Scratch::new();
        let copy = format!("{}.copy", scratch.0);
        let db = Db::open(&scratch.0).unwrap();
        let id = db.create_node(&Node { name: "one".into(), ..Default::default() }, "old").unwrap();
        db.set("admin_password_hash", "retired-hash").unwrap();
        db.set("github_allowed_users", "removed-user").unwrap();
        db.backup_into(&copy).unwrap();
        db.reset_token(id, "rotated").unwrap();
        db.reset_token(id, "current").unwrap();
        db.set("admin_password_hash", "current-hash").unwrap();
        db.set("password_login", "off").unwrap();
        db.conn().execute("DELETE FROM setting WHERE key='github_allowed_users'", []).unwrap();
        db.conn().execute("INSERT INTO node_maintenance(node,key_hash) VALUES(?,?) ON CONFLICT(node) DO UPDATE SET key_hash=excluded.key_hash",(id,"test-grant")).unwrap();
        assert_eq!(db.restore_preview(&copy).unwrap().1, vec![id]);
        assert!(db.restore_preview(&copy).unwrap().0.is_empty());
        db.check_backup(&copy).unwrap();
        let fresh = Db::open(":memory:").unwrap();
        fresh.restore_from(&copy).unwrap();
        assert_eq!(fresh.node_by_token("old").unwrap(), Some(id));
        assert_eq!(fresh.get("admin_password_hash").as_deref(), Some("retired-hash"));
        db.restore_from(&copy).unwrap();
        assert_eq!(db.get("admin_password_hash").as_deref(), Some("current-hash"));
        assert_eq!(db.get("password_login").as_deref(), Some("off"));
        assert_eq!(db.get("github_allowed_users"), None);
        assert!(db.node_by_token("old").unwrap().is_none());
        assert_eq!(db.node_by_token("current").unwrap(), Some(id));
    }

    #[test]
    fn a_backup_restores_the_database_it_was_taken_from() {
        let scratch = Scratch::new();
        let copy = format!("{}.copy", scratch.0);
        let db = Db::open(&scratch.0).unwrap();
        let kept =
            db.create_node(&Node { name: "backed-up".into(), ..Default::default() }, "token-kept").unwrap();
        db.insert_metric(kept, 120, &serde_json::json!({"cpu": 7.0})).unwrap();
        db.backup_into(&copy).unwrap();

        // Everything after the copy must disappear on restore, including a node
        // that reclaimed the deleted one's id.
        db.delete_node(kept).unwrap();
        db.create_node(&Node { name: "after".into(), ..Default::default() }, "token-after").unwrap();

        assert_eq!(db.restore_preview(&copy).unwrap().0, vec![kept]);
        assert!(db.metrics(kept, 0, 60).unwrap().is_empty());
        db.check_backup(&copy).unwrap();
        db.restore_from(&copy).unwrap();
        assert_eq!(db.metrics(kept, 0, 60).unwrap()[0]["cpu"], 7.0, "the reader sees the restored file");
        let back = db.nodes().unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].name, "backed-up");
        assert!(db.node_by_token("token-kept").unwrap().is_none(), "deleted credential stays revoked");
        assert!(db.node_by_token("token-after").unwrap().is_none(), "the row made after the copy is gone");

        // The connection remains the hub's: it can write, it is on the schema this
        // build expects, and it retains the journal mode the hub opened with --
        // the copy `VACUUM INTO` wrote is not in WAL mode.
        node(&db, 1);
        let conn = db.conn();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(),
            SCHEMA_VERSION
        );
        assert_eq!(conn.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0)).unwrap(), "wal");
        drop(conn);
        let _ = std::fs::remove_file(&copy);
    }

    /// The upload behind restore is an externally supplied file. Each case here
    /// is a way for it not to be a hub backup, and every one must be caught
    /// before a single page is copied over live data.
    #[test]
    fn restore_refuses_anything_that_is_not_a_backup_of_this_hub() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let bad = format!("{}.copy", scratch.0);

        std::fs::write(&bad, b"this is not a database at all").unwrap();
        assert!(db.check_backup(&bad).is_err(), "not SQLite");

        let _ = std::fs::remove_file(&bad);
        let empty = Connection::open(&bad).unwrap();
        empty.execute_batch("CREATE TABLE unrelated (a)").unwrap();
        assert!(db.check_backup(&bad).is_err(), "SQLite, but not this schema");

        // A file carrying its own code where a table belongs: the restore copies
        // pages, so that schema would become the one the hub runs every statement
        // against.
        empty.execute_batch(&SCHEMA.replace("PRAGMA journal_mode = WAL;", "")).unwrap();
        empty
            .execute_batch(
                "DROP TABLE session; CREATE VIEW session AS SELECT 1 AS token_hash, 2 AS expires_at",
            )
            .unwrap();
        assert!(db.check_backup(&bad).is_err(), "a view where a table belongs");

        // Eight tables with the right names and none of the right columns. Every
        // gate above passes: it is a healthy SQLite file, it carries no view or
        // trigger, all eight names are present, it stamps itself with this build's
        // version and uses the same page size. Restoring copies pages, so those
        // columns would become the ones the hub runs every statement against,
        // leaving the panel reporting a failed restore over a database already
        // replaced.
        let _ = std::fs::remove_file(&bad);
        drop(empty);
        let _ = std::fs::remove_file(&bad);
        let shaped = Connection::open(&bad).unwrap();
        for table in TABLES {
            shaped.execute_batch(&format!("CREATE TABLE {table} (x TEXT)")).unwrap();
        }
        shaped.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}")).unwrap();
        // Which table fails first follows the order of TABLES and is incidental;
        // naming the table and the columns is what matters.
        let refused = db.check_backup(&bad).unwrap_err().to_string();
        assert!(refused.contains("table is missing"), "{refused}");

        // From a hub carrying a schema this build has never seen.
        let _ = std::fs::remove_file(&bad);
        drop(shaped);
        let _ = std::fs::remove_file(&bad);
        let newer = Connection::open(&bad).unwrap();
        newer.execute_batch(SCHEMA).unwrap();
        newer.execute_batch(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1)).unwrap();
        assert!(db.check_backup(&bad).is_err(), "from a newer hub");

        newer.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}")).unwrap();
        db.check_backup(&bad).unwrap();
    }

    /// `oldest` is what the data page compares against the retention window, so it
    /// must span both pruned tables rather than whichever happens to have rows.
    #[test]
    fn stats_report_the_earliest_history_row_and_the_window_it_is_kept_for() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let id = node(&db, 1);
        let now = Utc::now().timestamp();

        assert_eq!(db.stats().unwrap()["oldest"], serde_json::Value::Null, "no history, no start");
        assert_eq!(db.stats().unwrap()["retention"], 7, "an unset window is the default");

        db.insert_metric(id, now - 3 * 86_400, &serde_json::json!({"cpu": 1.0})).unwrap();
        assert_eq!(db.stats().unwrap()["oldest"], now - 3 * 86_400);

        // Older, and in the other table: the earlier of the two prevails. The probe
        // must be assigned, or the result is not this node's to file.
        let task = db
            .save_ping_task(&PingTask {
                id: 0,
                name: "p".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes: vec![id],
            })
            .unwrap();
        db.insert_ping(id, task, now - 9 * 86_400, 12).unwrap();
        assert_eq!(db.stats().unwrap()["oldest"], now - 9 * 86_400);

        // Legacy ping records can lack a corresponding node. Their keys may
        // be sparse and must still participate in oldest and in retention.
        db.conn().execute("INSERT INTO ping_record VALUES(9001,1,?1,42)", [now - 10 * 86_400]).unwrap();
        assert_eq!(db.stats().unwrap()["oldest"], now - 10 * 86_400);
        assert_eq!(db.prune(7).unwrap(), 2);
        let after = db.stats().unwrap();
        assert_eq!(after["oldest"], now - 3 * 86_400);
        assert_eq!(after["rows"]["ping_record"], 0);
        assert_eq!(after["rows"]["metric"], 1);

        db.set("retention_days", "9999").unwrap();
        assert_eq!(db.stats().unwrap()["retention"], 3_650, "a stored window is still clamped");
    }

    /// Deleted rows leave free pages behind; only a rebuild returns them to the
    /// filesystem, and in WAL mode only after the checkpoint.
    #[test]
    fn vacuum_gives_the_deleted_pages_back_to_the_filesystem() {
        let scratch = Scratch::new();
        let db = Db::open(&scratch.0).unwrap();
        let id = node(&db, 1);
        let now = Utc::now().timestamp();
        let sample = serde_json::json!({"cpu": 1.0, "mem_used": 1, "swap_used": 1, "disk_used": 1,
            "net_rx": 1, "net_tx": 1, "tcp": 1, "udp": 1, "procs": 1});
        // Every row strictly before `now`: `prune(0)` cuts at its own `Utc::now()`,
        // and `ts < cutoff` would spare a row stamped in the same second the prune
        // runs.
        for i in 1..=20_000 {
            db.insert_metric(id, now - i, &sample).unwrap();
        }
        let _ = db.conn().query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        let fat = on_disk(&scratch.0);
        db.prune(0).unwrap();

        let freed = db.vacuum().unwrap();
        assert!(freed > 0, "a vacuum after deleting 20 000 rows has to return space");
        assert!(on_disk(&scratch.0) < fat);
        assert_eq!(db.stats().unwrap()["rows"]["metric"], 0);
        assert_eq!(db.nodes().unwrap().len(), 1, "vacuum keeps the rows that are left");
    }

    fn node(db: &Db, reset_day: u32) -> i64 {
        let token = format!("token-{}", rand::random::<u32>());
        db.create_node(&Node { name: "n".into(), traffic_reset_day: reset_day, ..Default::default() }, &token)
            .unwrap()
    }

    /// The country is derived from the address, so it must be dropped the moment
    /// the address no longer matches -- and only then, or every reconnect would
    /// spend an outbound request repeating a settled lookup.
    #[test]
    fn a_country_outlives_a_reconnect_and_dies_with_the_address_it_came_from() {
        let db = db();
        let id = node(&db, 1);
        let facts = serde_json::json!({"hostname": "h"});
        let save = |ip: &str| db.save_facts(id, &facts, ip).unwrap();
        let stored = || db.node(id).unwrap().unwrap().country;

        assert!(save("198.51.100.4"), "a node with no country is owed a lookup");
        db.set_country(id, "US", "198.51.100.4").unwrap();
        assert!(!save("198.51.100.4"), "the same address asks nothing a second time");
        assert_eq!(stored(), "US");
        assert!(save("203.0.113.9"), "a new address is a new question");
        assert_eq!(stored(), "", "and the answer to the old one is gone");

        // A lookup issued for the old address, arriving after the move.
        db.set_country(id, "US", "198.51.100.4").unwrap();
        assert_eq!(stored(), "", "an answer about an address the node has left is dropped");
        db.set_country(id, "JP", "203.0.113.9").unwrap();
        assert_eq!(stored(), "JP", "the answer about the address it is at now lands");
    }

    #[test]
    fn idle_reading_backfills_a_missing_day_and_a_failed_ledger_write_can_be_retried() {
        let db = db();
        let id = node(&db, 1);
        db.accumulate(id, "boot", Some((300, 200))).unwrap();
        db.conn().execute("DELETE FROM traffic_daily WHERE node_id=?1", [id]).unwrap();
        let ledger = || {
            db.conn()
                .query_row("SELECT rx,tx FROM traffic_daily WHERE node_id=?1", [id], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                })
                .optional()
                .unwrap()
        };
        db.accumulate(id, "boot", None).unwrap();
        assert_eq!(ledger(), None);
        db.accumulate(id, "boot", Some((300, 200))).unwrap();
        assert_eq!(ledger(), Some((0, 0)));
        db.conn().execute_batch(
            "CREATE TRIGGER broken_ledger BEFORE UPDATE ON traffic_daily BEGIN SELECT RAISE(ABORT,'unavailable'); END",
        ).unwrap();
        assert!(db.accumulate(id, "boot", Some((700, 900))).is_err());
        assert_eq!(db.all_traffic().unwrap()[&id].total_rx, 0);
        assert_eq!(ledger(), Some((0, 0)));
        db.conn().execute_batch("DROP TRIGGER broken_ledger").unwrap();
        let traffic = db.accumulate(id, "boot", Some((700, 900))).unwrap();
        assert_eq!((traffic.total_rx, traffic.total_tx), (400, 700));
        assert_eq!(ledger(), Some((400, 700)));
    }

    #[test]
    fn traffic_survives_a_reboot_instead_of_resetting() {
        let db = db();
        let id = node(&db, 1);

        // The first report only establishes the baseline.
        let t = db.accumulate(id, "boot-a", Some((5_000, 3_000))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (0, 0));

        let t = db.accumulate(id, "boot-a", Some((9_000, 6_000))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (4_000, 3_000));

        // Reboot: a new boot_id with counters restarting near zero. The total must
        // not fall back to the fresh value, and the 700 bytes moved before the
        // first report are not booked, nothing having measured them.
        let t = db.accumulate(id, "boot-b", Some((700, 400))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (4_000, 3_000), "a reboot must not reset the total");

        // Counting resumes from the new baseline.
        let t = db.accumulate(id, "boot-b", Some((1_700, 900))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (5_000, 3_500));
        assert_eq!((t.month_rx, t.month_tx), (5_000, 3_500));
    }

    /// One install command pasted onto a second machine: both agents answer for
    /// the same node and evict each other, so the hub sees two boot_ids
    /// alternating, each with its own lifetime counter. Booking those would add
    /// roughly 180 GB per swap to a total that only increases.
    #[test]
    fn two_machines_sharing_one_token_cannot_inflate_the_total() {
        let db = db();
        let id = node(&db, 1);
        let (a, b) = (100_000_000_000, 80_000_000_000); // two lifetime counters

        db.accumulate(id, "boot-a", Some((a, a))).unwrap();
        let t = db.accumulate(id, "boot-a", Some((a + 1_000, a + 1_000))).unwrap();
        assert_eq!(t.total_rx, 1_000, "the real machine's own traffic still counts");

        // Every swap presents a boot_id with no baseline, so every swap books
        // nothing.
        for round in 0..3 {
            db.accumulate(id, "boot-b", Some((b + round, b + round))).unwrap();
            db.accumulate(id, "boot-a", Some((a + 1_000 + round, a + 1_000 + round))).unwrap();
        }
        let t = db.all_traffic().unwrap()[&id].clone();
        assert!(t.total_rx < 10_000, "six swaps booked {} bytes, not a lifetime counter", t.total_rx);
    }

    #[test]
    fn a_shrinking_reading_re_aligns_instead_of_re_counting_history() {
        let db = db();
        let id = node(&db, 1);
        db.accumulate(id, "boot-a", Some((10_000, 10_000))).unwrap();
        let t = db.accumulate(id, "boot-a", Some((12_000, 12_000))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (2_000, 2_000));

        // The same boot with a reduced reading: an interface included in the sum
        // has gone, so this is the remainder of the machine's history rather than
        // new bytes.
        let t = db.accumulate(id, "boot-a", Some((500, 500))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (2_000, 2_000));

        // Aligned to the smaller baseline, counting resumes from there.
        let t = db.accumulate(id, "boot-a", Some((900, 900))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (2_400, 2_400));

        // A new boot realigns identically, for the same reason: it has no baseline
        // either.
        let t = db.accumulate(id, "boot-b", Some((300, 300))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (2_400, 2_400));

        // One direction shrinking does not deprive the other of its increment.
        let t = db.accumulate(id, "boot-b", Some((100, 900))).unwrap();
        assert_eq!((t.total_rx, t.total_tx), (2_400, 3_000));
    }

    /// The two counters that restart on their own schedules, against a total that
    /// never does. Each derives from its own stored date, so a rollover must leave
    /// the other untouched.
    #[test]
    fn day_and_month_restart_independently_while_the_total_keeps_climbing() {
        let db = db();
        let id = node(&db, 1);
        db.accumulate(id, "boot-a", Some((0, 0))).unwrap();
        let t = db.accumulate(id, "boot-a", Some((8_000, 4_000))).unwrap();
        assert_eq!((t.day_rx, t.day_tx), (8_000, 4_000));
        assert_eq!((t.month_rx, t.month_tx), (8_000, 4_000));

        // Midnight passes, forced through the stored date the rollover reads.
        db.conn().execute("UPDATE traffic SET day_start='1999-01-01' WHERE node_id=?1", [id]).unwrap();
        let t = db.accumulate(id, "boot-a", Some((9_500, 4_600))).unwrap();
        assert_eq!((t.day_rx, t.day_tx), (1_500, 600), "a new day counts only this report's delta");
        assert_eq!(t.month_rx, 9_500, "the month is not a day");
        assert_eq!(t.total_rx, 9_500, "and the total is neither");

        // The billing period then rolls over, partway through that same day.
        db.conn().execute("UPDATE traffic SET month_start='1999-01-01' WHERE node_id=?1", [id]).unwrap();
        let t = db.accumulate(id, "boot-a", Some((10_000, 4_700))).unwrap();
        assert_eq!((t.month_rx, t.month_tx), (500, 100), "a new period counts only this report's delta");
        assert_eq!((t.day_rx, t.day_tx), (2_000, 700), "the day carries on across a billing rollover");
        assert_eq!(t.total_rx, 10_000, "lifetime total is untouched by either rollover");
    }

    /// The other half of the rollover: the counters restart on the node's next
    /// report, so a node silent since before a boundary still holds the previous
    /// period's bytes on disk. The read side must not return those.
    #[test]
    fn a_node_that_went_quiet_before_a_boundary_reads_as_zero_this_period() {
        let db = db();
        let id = node(&db, 1);
        db.accumulate(id, "boot-a", Some((0, 0))).unwrap();
        db.accumulate(id, "boot-a", Some((8_000, 4_000))).unwrap();
        assert_eq!(db.all_traffic().unwrap()[&id].day_rx, 8_000, "still today, so it still counts");

        // Offline across both boundaries, with no report to restart either.
        db.conn()
            .execute(
                "UPDATE traffic SET day_start='1999-01-01', month_start='1999-01-01' WHERE node_id=?1",
                [id],
            )
            .unwrap();
        let t = db.all_traffic().unwrap()[&id].clone();
        assert_eq!((t.day_rx, t.day_tx), (0, 0), "yesterday's bytes are not today's");
        assert_eq!((t.month_rx, t.month_tx), (0, 0), "last period's bytes are not this period's");
        assert_eq!(t.month_start, period_start(Local::now().date_naive(), 1).to_string());
        assert_eq!((t.total_rx, t.total_tx), (8_000, 4_000), "the lifetime total never resets");
    }

    #[test]
    fn period_start_handles_short_months_and_wraparound() {
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();
        // Reset on the 15th, today the 20th: the current month.
        assert_eq!(period_start(d(2026, 3, 20), 15), d(2026, 3, 15));
        // The reset day itself counts as the start of the new period.
        assert_eq!(period_start(d(2026, 3, 15), 15), d(2026, 3, 15));
        // Before the reset day the period began in the previous month.
        assert_eq!(period_start(d(2026, 3, 10), 15), d(2026, 2, 15));
        // January rolls back into the previous year.
        assert_eq!(period_start(d(2026, 1, 10), 15), d(2025, 12, 15));
        // Day 31 in February clamps to the 28th; 2028 is a leap year.
        assert_eq!(period_start(d(2026, 2, 28), 31), d(2026, 2, 28));
        assert_eq!(period_start(d(2028, 2, 29), 31), d(2028, 2, 29));
    }

    #[test]
    fn deleting_a_node_takes_its_data_with_it() {
        let db = db();
        let id = node(&db, 1);
        let probe =
            |nodes| PingTask { id: 0, name: "cm".into(), target: "1.1.1.1:443".into(), interval: 60, nodes };
        let task = db.save_ping_task(&probe(vec![id])).unwrap();
        db.accumulate(id, "b", Some((10, 10))).unwrap();
        db.insert_metric(id, 1, &serde_json::json!({"cpu": 1.0})).unwrap();
        db.insert_ping(id, task, 1, 42).unwrap();
        db.delete_node(id).unwrap();
        assert!(db.node(id).unwrap().is_none());
        assert_eq!(db.metrics(id, 0, 60).unwrap().len(), 0);
        assert!(!db.all_traffic().unwrap().contains_key(&id));

        // `ping_record` has no foreign key to cascade through, and SQLite reassigns
        // the deleted id to the next node created: without the sweep in
        // `delete_node` the new machine would draw the old one's chart.
        let fresh = node(&db, 1);
        assert_eq!(fresh, id, "the id is reused, which is what makes this reachable");
        db.save_ping_task(&PingTask { id: task, nodes: vec![fresh], ..probe(vec![]) }).unwrap();
        assert!(db.ping_records(fresh, 0, 60).unwrap().ping.is_empty(), "and it starts with no history");
    }

    /// The mirror of the sweep above, on the other key of the same table. SQLite
    /// reuses a deleted probe's id as well, and the chart selects on a node's
    /// assignments, so the removed probe's samples would reappear under the new
    /// probe's name with its timeouts folded into the new loss figure.
    #[test]
    fn deleting_a_probe_takes_its_history_with_it() {
        let db = db();
        let id = node(&db, 1);
        let probe = |name: &str| PingTask {
            id: 0,
            name: name.into(),
            target: "1.1.1.1:443".into(),
            interval: 60,
            nodes: vec![id],
        };
        let old = db.save_ping_task(&probe("tokyo")).unwrap();
        db.insert_ping(id, old, 1, 999).unwrap();
        db.delete_ping_task(old).unwrap();

        let fresh = db.save_ping_task(&probe("singapore")).unwrap();
        assert_eq!(fresh, old, "the id is reused, which is what makes this reachable");
        assert!(db.ping_records(id, 0, 60).unwrap().ping.is_empty(), "and it starts with no history");
    }

    #[test]
    fn probe_retarget_separates_history_and_failed_delete_preserves_both_series() {
        let db = db();
        let id = node(&db, 1);
        let mut task =
            PingTask { id: 0, name: "first".into(), target: "a:443".into(), interval: 60, nodes: vec![id] };
        task.id = db.save_ping_task(&task).unwrap();
        let old = task.id;
        assert!(db.insert_ping(id, old, 100, 40).unwrap());
        task.name = "rename".into();
        assert_eq!(db.save_ping_task(&task).unwrap(), old);
        task.target = "b:443".into();
        let new = db.save_ping_task(&task).unwrap();
        assert_ne!(new, old);
        assert!(!db.insert_ping(id, old, 110, 666).unwrap());
        assert!(db.insert_ping(id, new, 110, 2).unwrap());
        assert_eq!(db.ping_task_names(id).unwrap()[old.to_string()], "rename（历史）");
        db.conn().execute_batch("CREATE TRIGGER interrupted BEFORE DELETE ON ping_task BEGIN SELECT RAISE(ABORT,'disk error'); END;").unwrap();
        assert!(db.delete_ping_task(new).is_err());
        assert_eq!(db.ping_records(id, 0, 60).unwrap().stats.len(), 2);
        assert_eq!(db.ping_tasks_for(id).unwrap().len(), 1);
    }

    /// Counted directly from the table rather than read back through
    /// `ping_records`: that query filters on the node's assignments, so a row
    /// written under a probe it does not have is invisible to it. An assertion
    /// made through it therefore could not fail for the write this test exists to
    /// prevent.
    #[test]
    fn a_result_for_a_probe_this_node_does_not_have_is_not_stored() {
        let db = db();
        let mine = node(&db, 1);
        let other = node(&db, 1);
        let rows = || db.conn().query_row("SELECT COUNT(*) FROM ping_record", [], |r| r.get::<_, i64>(0));
        let task = db
            .save_ping_task(&PingTask {
                id: 0,
                name: "p".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes: vec![mine],
            })
            .unwrap();

        db.insert_ping(mine, task, 1, 42).unwrap();
        assert_eq!(rows().unwrap(), 1, "the node the probe is assigned to files its own result");

        // A probe that exists but belongs to another node, and ids naming no probe
        // at all: what a node token can place on the wire.
        db.insert_ping(other, task, 1, 42).unwrap();
        for invented in [7, 999_999, i64::from(i32::MAX) + 1] {
            db.insert_ping(mine, invented, 1, 42).unwrap();
        }
        assert_eq!(rows().unwrap(), 1, "nothing else reaches the table");

        // Deleting the probe also ends its node's results, so one already in flight
        // cannot land after the sweep and be inherited by the next probe to take
        // the id.
        db.delete_ping_task(task).unwrap();
        db.insert_ping(mine, task, 2, 42).unwrap();
        assert_eq!(rows().unwrap(), 0, "a late result for a deleted probe is dropped");
    }

    /// The strings in a `hello` come from an unvouched machine, and six of them go
    /// straight into the frame pushed to the public page every two seconds, so
    /// their length cannot be the node's to choose. `api` enforces the same bound
    /// on the one string `agent_register` accepts.
    #[test]
    fn facts_from_an_unvouched_machine_cannot_choose_their_own_length() {
        let db = db();
        let id = node(&db, 1);
        db.save_facts(id, &serde_json::json!({"os": "A".repeat(10_000), "hostname": "x\u{7}y"}), "ip")
            .unwrap();
        let stored = db.node(id).unwrap().unwrap();
        assert_eq!(stored.os.chars().count(), 128);
        assert_eq!(stored.hostname, "xy", "control characters break the panel's rows");
    }

    /// A correction must survive the node's return. `all_traffic` gates the month
    /// figures on the period they were written for, and `accumulate` restarts the
    /// counter when the stored period is stale, so a correction left under the
    /// previous period would read as zero and then be discarded.
    #[test]
    fn a_month_correction_is_stamped_with_the_period_it_was_made_in() {
        let db = db();
        let id = node(&db, 1);
        db.accumulate(id, "boot-a", Some((0, 0))).unwrap();
        // A node silent since before its reset day still holds the old period.
        db.conn().execute("UPDATE traffic SET month_start='1999-01-01' WHERE node_id=?1", [id]).unwrap();

        db.set_traffic(
            id,
            &TrafficPatch {
                total_rx: Some(4_000),
                total_tx: Some(2_000),
                month_rx: Some(300),
                month_tx: Some(100),
            },
        )
        .unwrap();
        let t = db.all_traffic().unwrap().remove(&id).unwrap();
        assert_eq!((t.month_rx, t.month_tx), (300, 100), "the correction reads back as this period's");

        let t = db.accumulate(id, "boot-a", Some((500, 50))).unwrap();
        assert_eq!((t.month_rx, t.month_tx), (800, 150), "and the next report adds to it");
        assert_eq!((t.total_rx, t.total_tx), (4_500, 2_050));
    }

    #[test]
    fn partial_edits_keep_other_settings_and_live_counters() {
        let db = db();
        let id = node(&db, 1);
        let patch = |v| serde_json::from_value::<NodePatch>(v).unwrap();
        db.update_node(
            id,
            &patch(serde_json::json!({
                "public": false,
                "remark": "private",
                "tags": "二网精品;1Gbps<green>",
                "website": "https://provider.example/plans",
                "expires_at": "2030-01-01"
            })),
        )
        .unwrap();
        db.update_node(id, &patch(serde_json::json!({"price":20}))).unwrap();
        let n = db.node(id).unwrap().unwrap();
        assert!(!n.public);
        assert_eq!(n.remark, "private");
        assert_eq!(n.tags, "二网精品;1Gbps<green>");
        assert_eq!(n.website, "https://provider.example/plans");
        assert_eq!(n.expires_at.as_deref(), Some("2030-01-01"));
        db.update_node(id, &patch(serde_json::json!({"price":0,"expires_at":null}))).unwrap();
        let n = db.node(id).unwrap().unwrap();
        assert_eq!(n.price, 0.0);
        assert_eq!(n.expires_at, None);

        db.accumulate(id, "boot", Some((0, 0))).unwrap();
        db.accumulate(id, "boot", Some((120_000, 10_000))).unwrap();
        db.set_traffic(id, &TrafficPatch { month_tx: Some(3_000), ..Default::default() }).unwrap();
        let t = db.all_traffic().unwrap().remove(&id).unwrap();
        assert_eq!((t.total_rx, t.total_tx, t.month_rx, t.month_tx), (120_000, 10_000, 120_000, 3_000));

        db.update_node(id, &patch(serde_json::json!({"traffic_reset_day":2}))).unwrap();
        db.set_traffic(id, &TrafficPatch { month_rx: Some(7_000), ..Default::default() }).unwrap();
        let t = db.all_traffic().unwrap().remove(&id).unwrap();
        assert_eq!((t.month_rx, t.month_tx), (7_000, 10_000));
        // Correcting only a lifetime total cannot revive the previous month's
        // bytes.
        db.conn()
            .execute("UPDATE traffic SET month_start='1999-01-01',month_tx=999 WHERE node_id=?1", [id])
            .unwrap();
        db.set_traffic(id, &TrafficPatch { total_rx: Some(130_000), ..Default::default() }).unwrap();
        assert_eq!(db.all_traffic().unwrap()[&id].month_tx, 0);
    }

    #[test]
    fn schema_eleven_cannot_promote_legacy_workers_or_registration_windows() {
        let scratch = Scratch::new();
        {
            let old = Db::open(&scratch.0).unwrap();
            let node = old.create_node(&Default::default(), "legacy-report").unwrap();
            old.set("register_key", "legacy-window").unwrap();
            old.set("register_until", "10000000000").unwrap();
            old.conn()
                .execute("INSERT INTO upgrade_worker(node,protocol,last_seen) VALUES(?,2,1)", [node])
                .unwrap();
            old.conn().execute_batch("DROP TABLE node_maintenance; ALTER TABLE upgrade_item DROP COLUMN receipt_order; PRAGMA user_version=11").unwrap();
        }
        let db = Db::open(&scratch.0).unwrap();
        assert!(db.node_by_token("legacy-report").unwrap().is_some());
        assert!(db.get("register_key").is_none());
        assert!(db.get("register_until").is_none());
        let rows: i64 = db
            .conn()
            .query_row(
                "SELECT (SELECT count(*) FROM upgrade_worker)+(SELECT count(*) FROM node_maintenance)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn schema_five_gains_the_public_tags_column() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE node (id INTEGER PRIMARY KEY); PRAGMA user_version = 5;").unwrap();

        conn.execute_batch(SCHEMA).unwrap();
        migrate(&conn, 5).unwrap();

        assert!(columns_of(&conn, "node").unwrap().contains("tags"));
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0)).unwrap(),
            SCHEMA_VERSION
        );
    }

    #[test]
    fn schema_six_gains_an_empty_website_without_changing_existing_nodes() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE node (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             INSERT INTO node VALUES (1, 'existing'); PRAGMA user_version = 6;",
        )
        .unwrap();

        conn.execute_batch(SCHEMA).unwrap();
        migrate(&conn, 6).unwrap();
        migrate(&conn, SCHEMA_VERSION).unwrap();

        let (name, website): (String, String) = conn
            .query_row("SELECT name, website FROM node WHERE id=1", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(name, "existing");
        assert_eq!(website, "");
    }

    #[test]
    fn a_website_is_stored_when_a_node_is_created() {
        let db = db();
        let id = db
            .create_node(
                &Node {
                    name: "provider".into(),
                    website: "https://provider.example/".into(),
                    ..Default::default()
                },
                "website-token",
            )
            .unwrap();
        assert_eq!(db.node(id).unwrap().unwrap().website, "https://provider.example/");
    }

    #[test]
    fn a_token_is_readable_and_rotation_retires_the_old_one() {
        let db = db();
        let id = db.create_node(&Node { name: "n".into(), ..Default::default() }, "first-token").unwrap();

        // Readable, so the panel can display the install command without issuing a
        // new token.
        assert_eq!(db.node_token(id).unwrap().as_deref(), Some("first-token"));
        assert_eq!(db.node_by_token("first-token").unwrap(), Some(id));

        db.reset_token(id, "second-token").unwrap();
        assert_eq!(db.node_token(id).unwrap().as_deref(), Some("second-token"));
        assert_eq!(db.node_by_token("second-token").unwrap(), Some(id));
        assert_eq!(db.node_by_token("first-token").unwrap(), None, "the old token stops working");
    }

    #[test]
    fn nodes_can_be_reordered_atomically() {
        let db = db();
        let (a, b, c) = (node(&db, 1), node(&db, 1), node(&db, 1));
        let order = || db.nodes().unwrap().iter().map(|n| n.id).collect::<Vec<_>>();
        db.reorder_nodes(&[c, a, b]).unwrap();
        assert_eq!(order(), vec![c, a, b]);

        // Every rejected input leaves the existing order intact. The partial list
        // matters most: a stale tab would otherwise renumber around a node it never
        // saw.
        assert!(db.reorder_nodes(&[a, a, c]).is_err(), "duplicates");
        assert!(db.reorder_nodes(&[a, b]).is_err(), "a node left out");
        assert!(db.reorder_nodes(&[a, b, 9999]).is_err(), "an id that is not a node");
        assert_eq!(order(), vec![c, a, b]);
        // A node added afterwards goes to the end rather than wherever sort 0
        // places it.
        let d = node(&db, 1);
        assert_eq!(db.nodes().unwrap().iter().map(|n| n.id).collect::<Vec<_>>(), vec![c, a, b, d]);
    }

    #[test]
    fn prune_drops_history_but_never_traffic_totals() {
        let db = db();
        let id = node(&db, 1);
        db.accumulate(id, "b", Some((100, 100))).unwrap();
        db.accumulate(id, "b", Some((900, 900))).unwrap();
        let old = Utc::now().timestamp() - 40 * 86_400;
        db.insert_metric(id, old, &serde_json::json!({"cpu": 1.0})).unwrap();
        db.insert_metric(id, Utc::now().timestamp(), &serde_json::json!({"cpu": 2.0})).unwrap();

        db.prune(30).unwrap();
        assert_eq!(db.metrics(id, 0, 60).unwrap().len(), 1);
        assert_eq!(db.all_traffic().unwrap()[&id].total_rx, 800);
    }

    /// The rekeying in `open()`: rows must survive it, and the chart's query must
    /// emerge able to seek. A migration that leaves every row on the old key fails
    /// silently, and stays silent while the query it exists for scans a node's
    /// entire history.
    #[test]
    fn rekeying_ping_record_keeps_the_rows_and_lets_the_chart_query_seek() {
        let file = std::env::temp_dir().join(format!("monitor-rekey-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let path = file.to_str().unwrap();

        // A database as an older hub left it.
        let old = Connection::open(path).unwrap();
        old.execute_batch(
            "CREATE TABLE ping_record (
               node_id INTEGER NOT NULL, task_id INTEGER NOT NULL,
               ts INTEGER NOT NULL, latency INTEGER NOT NULL,
               PRIMARY KEY (node_id, task_id, ts)
             ) WITHOUT ROWID;
             INSERT INTO ping_record VALUES (1,7,100,12),(1,8,100,34),(1,7,200,56),(2,7,100,78);",
        )
        .unwrap();
        drop(old);

        let db = Db::open(path).unwrap();
        let conn = db.conn();
        let rows: Vec<(i64, i64, i64, i64)> = conn
            .prepare("SELECT node_id, task_id, ts, latency FROM ping_record ORDER BY node_id, ts, task_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows, vec![(1, 7, 100, 12), (1, 8, 100, 34), (1, 7, 200, 56), (2, 7, 100, 78)]);

        // Without the timestamp second in the key the plan stops at `node_id=?`
        // and scans everything beneath it, and the fold in `ping_records` requires
        // rows in time order, which only the seek provides without a sorter.
        let plan: String = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {PING_ROWS}"))
            .unwrap()
            .query_map(params![1, 0, 60], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" | ");
        assert!(plan.contains("node_id=? AND ts>?"), "the window has to be a seek, not a scan: {plan}");
        assert!(!plan.contains("ORDER BY"), "the time order has to come off the key, not a sorter: {plan}");

        // Opening again must not rebuild a table that is already correct.
        drop(conn);
        drop(db);
        assert!(Db::open(path).is_ok());
        let _ = std::fs::remove_file(&file);
    }

    /// Dropping `metric.load1` under a database in service. The column is
    /// `NOT NULL` with no default, so a migration that silently failed to run
    /// would not merely leave a stale column: it would prevent every history row
    /// from being written.
    #[test]
    fn dropping_load1_keeps_the_history_and_lets_new_rows_in() {
        let file = std::env::temp_dir().join(format!("monitor-load1-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let path = file.to_str().unwrap();

        // A database as a hub predating this build left it: one metric row
        // carrying a load average, stamped with the schema version of the time.
        let old = Connection::open(path).unwrap();
        old.execute_batch(
            "CREATE TABLE metric (
               node_id INTEGER NOT NULL, ts INTEGER NOT NULL,
               cpu REAL NOT NULL, load1 REAL NOT NULL,
               mem_used INTEGER NOT NULL, swap_used INTEGER NOT NULL, disk_used INTEGER NOT NULL,
               net_rx INTEGER NOT NULL, net_tx INTEGER NOT NULL,
               tcp INTEGER NOT NULL, udp INTEGER NOT NULL, procs INTEGER NOT NULL,
               PRIMARY KEY (node_id, ts)
             ) WITHOUT ROWID;
             INSERT INTO metric VALUES (1,60,12.5,0.75,100,0,0,0,0,0,0,0);
             PRAGMA user_version = 1;",
        )
        .unwrap();
        drop(old);

        let db = Db::open(path).unwrap();
        assert!(!schema_mentions(&db.conn(), "metric", "load1").unwrap(), "the column has to be gone");
        // The row remains, along with everything else it carried.
        let kept = &db.metrics(1, 0, 60).unwrap()[0];
        assert_eq!((kept["ts"].as_i64(), kept["cpu"].as_f64()), (Some(60), Some(12.5)));
        // The shape this build inserts now fits the table.
        db.insert_metric(1, 120, &serde_json::json!({"cpu": 2.0, "load": [0.5, 0.4, 0.3]})).unwrap();
        assert_eq!(db.metrics(1, 0, 60).unwrap().len(), 2);

        // Opening again must not attempt to drop a column already removed.
        drop(db);
        assert!(Db::open(path).is_ok());
        let _ = std::fs::remove_file(&file);
    }

    /// Removing a node from a probe must remove the probe from that node's chart.
    /// `ping_record` carries no foreign key to the assignment that produced it, so
    /// the rows outlive it until retention; the window query is what must stop
    /// drawing them, and immediately rather than at the next hourly sweep.
    #[test]
    fn a_probe_taken_off_a_node_stops_appearing_in_its_history() {
        let db = db();
        let id = node(&db, 1);
        let probe = |nodes: Vec<i64>, task| {
            db.save_ping_task(&PingTask {
                id: task,
                name: "cm".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes,
            })
            .unwrap()
        };
        let task = probe(vec![id], 0);
        db.insert_ping(id, task, 100, 42).unwrap();
        assert_eq!(db.ping_records(id, 0, 60).unwrap().ping.len(), 1, "an assigned probe draws");

        probe(vec![], task);
        let hidden = db.ping_records(id, 0, 60).unwrap();
        assert!(hidden.ping.is_empty() && hidden.stats.is_empty() && hidden.loss.is_empty());

        // The rows remain: reassigning restores the history rather than starting
        // over.
        probe(vec![id], task);
        assert_eq!(db.ping_records(id, 0, 60).unwrap().ping.len(), 1, "and it comes back with its history");

        // The names accompany those samples and follow the same filter: a probe
        // name is operator-supplied text that routinely carries a hostname or a
        // customer.
        assert_eq!(db.ping_task_names(id).unwrap()[&task.to_string()], "cm");
        let other = node(&db, 1);
        assert!(
            db.ping_task_names(other).unwrap().as_object().is_some_and(|m| m.is_empty()),
            "a node the probe was never assigned to must not learn its name"
        );
    }

    #[test]
    fn ping_tasks_round_trip_with_their_node_assignments() {
        let db = db();
        let (a, b) = (node(&db, 1), node(&db, 1));
        let id = db
            .save_ping_task(&PingTask {
                id: 0,
                name: "cf".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes: vec![a, b],
            })
            .unwrap();
        assert_eq!(db.ping_tasks_for(a).unwrap().len(), 1);

        // Reassigning to one node must drop the other's copy.
        db.save_ping_task(&PingTask {
            id,
            name: "cf".into(),
            target: "1.1.1.1:443".into(),
            interval: 30,
            nodes: vec![a],
        })
        .unwrap();
        assert_eq!(db.ping_tasks_for(b).unwrap().len(), 0);
        assert_eq!(db.ping_tasks().unwrap()[0].interval, 30);
    }

    /// The agent caps the probe list it will run and drops the remainder with
    /// nothing but a line in its own journal. The hub knows the total, so the hub
    /// issues the refusal; otherwise the panel lists probes that never ran and
    /// charts that stay empty, with the only record on the node.
    #[test]
    fn a_node_cannot_be_given_more_probes_than_the_agent_will_run() {
        let db = db();
        let id = node(&db, 1);
        let save = |task: i64, nodes: Vec<i64>| {
            db.save_ping_task(&PingTask {
                id: task,
                name: "p".into(),
                target: "1.1.1.1:443".into(),
                interval: 60,
                nodes,
            })
        };
        for _ in 0..Db::MAX_PROBES_PER_NODE {
            save(0, vec![id]).unwrap();
        }
        assert_eq!(db.ping_tasks_for(id).unwrap().len() as i64, Db::MAX_PROBES_PER_NODE);

        let refused = save(0, vec![id]).expect_err("one past the cap must be refused");
        assert!(refused.to_string().contains("探测任务"), "{refused}");
        // Rolled back entirely: the probe must not survive its assignment being
        // rejected, or the panel accumulates one that never runs.
        assert_eq!(db.ping_tasks().unwrap().len() as i64, Db::MAX_PROBES_PER_NODE);
        assert_eq!(db.ping_tasks_for(id).unwrap().len() as i64, Db::MAX_PROBES_PER_NODE);

        // Editing an existing probe does not count as adding one.
        let first = db.ping_tasks().unwrap()[0].id;
        save(first, vec![id]).expect("an existing probe can still be edited at the cap");
    }

    #[test]
    fn the_visitor_log_keeps_the_newest_hundred() {
        let db = Db::open(":memory:").unwrap();
        let now = 1_758_000_000;
        for i in 0..105 {
            db.log_visit(now + i, "203.0.113.9", "Agent/1.0").unwrap();
        }
        let rows = db.visitor_log().unwrap();
        assert_eq!(rows.len(), 100);
        assert_eq!(rows[0]["ts"], now + 104, "newest first");
        assert_eq!(rows[99]["ts"], now + 5, "the oldest five fell off");

        db.set_visitor_geo(rows[0]["id"].as_i64().unwrap(), "Hong Kong", "", "HK", "AS4760 HKT").unwrap();
        let row = db.visitor_log().unwrap().remove(0);
        assert_eq!(row["city"], "Hong Kong");
        assert_eq!(row["org"], "AS4760 HKT");

        db.clear_visitor_log().unwrap();
        assert!(db.visitor_log().unwrap().is_empty());
    }
}
