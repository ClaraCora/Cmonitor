//! Outbound alerts through a Telegram bot, a webhook with a JSON body template,
//! or both. Channels are read from the settings at send time, so a panel edit
//! applies to the next alert.
//!
//! Events: a node going offline and returning, a billing period's traffic
//! crossing the threshold and the full allowance, expiry dates approaching or
//! resource/probe failures and recovery, and a sign-in to the panel.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Result;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Local, TimeZone, Timelike, Utc};
use futures_util::future::join_all;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tracing::warn;

use crate::api::Admin;
use crate::{App, Shared};

/// One alert. `node` lists the node names it concerns, comma-separated, and is
/// empty for a sign-in.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Note {
    pub event: String,
    #[serde(default)]
    pub id: String,
    pub node: String,
    pub title: String,
    pub message: String,
    /// Unix seconds, stamped when queued: delivery can trail the event by minutes
    /// while a channel is retried.
    pub time: i64,
}

/// Bounded wakeup hints. Events and per-channel attempts live in SQLite; losing
/// a wakeup cannot lose an event because the worker also checks every two seconds.
pub const QUEUE: usize = 64;
const ATTEMPTS: i64 = 6;
const MAX_TELEGRAM_CHATS: usize = 16;

/// Nodes listed in one alert before the rest are only counted. Discord rejects a
/// message over 2000 characters and WeCom one over 2048 bytes, and an outage on
/// the hub's side names every node at once; twenty lines of typical names stay
/// within both.
const LISTED: usize = 20;

/// Time between the end of a sweep and the next observation.
const SWEEP: Duration = Duration::from_secs(30);

/// A node that returned from an absence longer than the grace period within
/// `FLAP_WINDOW` of going away again is flapping, and that absence is reported
/// only once it lasts `FLAP_GRACE`. Simulated over an hour at the default grace,
/// a node up for one minute and down for four otherwise sends 23 alerts.
const FLAP_WINDOW: i64 = 3_600;
const FLAP_GRACE: i64 = 1_800;

pub const DEFAULT_BODY: &str =
    r#"{"event":"{{event}}","node":"{{node}}","title":"{{title}}","message":"{{message}}"}"#;
pub const DEFAULT_TEXT: &str = "{{title}}\n{{message}}";

/// Numeric settings as `(key, min, max, default)`.
const NUMBERS: [(&str, i64, i64, i64); 7] = [
    // Minutes a node may stay away before it is reported. Agents reconnect within
    // seconds of a network or hub interruption, which one minute already covers.
    // Capped at FLAP_GRACE: a longer grace would outwait a flapping node too, and
    // the absence clock, kept in memory, restarts with the hub, so every restart
    // during an outage would delay its alert by up to one more grace period.
    // Nodes expected to stay down for hours have their alerts switched off.
    ("notify_grace", 1, FLAP_GRACE / 60, 3),
    // Percent of the allowance that raises the first traffic alert; 0 disables
    // traffic alerts.
    ("notify_traffic", 0, 100, 80),
    // Days ahead an expiry is listed; 0 disables both expiry reminders and
    // renewal notices.
    ("notify_expiry", 0, 365, 7),
    ("notify_disk_percent", 0, 100, 90),
    ("notify_disk_minutes", 1, 120, 10),
    ("notify_ping_failures", 0, 20, 3),
    ("notify_cooldown", 1, 1440, 60),
];

/// Credentials, reported to the panel only as set or unset. A webhook URL is
/// commonly the credential itself (Discord, Slack, DingTalk, WeCom, Bark).
const SECRETS: [&str; 3] = ["notify_telegram_token", "notify_webhook_url", "notify_webhook_headers"];

fn number(app: &App, key: &str) -> i64 {
    let (_, min, max, default) =
        NUMBERS.iter().copied().find(|(k, ..)| *k == key).expect("a numeric setting");
    app.db.get(key).and_then(|v| v.parse().ok()).filter(|n| (min..=max).contains(n)).unwrap_or(default)
}

fn setting(app: &App, key: &str) -> Option<String> {
    app.db.get(key).filter(|v| !v.is_empty())
}

/// A template setting, where empty means `default`.
fn template(app: &App, key: &str, default: &str) -> String {
    setting(app, key).unwrap_or_else(|| default.into())
}

/// The notification half of `GET /api/settings`, defaults filled in so that the
/// panel can echo every value back unchanged.
pub fn settings(app: &App, out: &mut serde_json::Map<String, Value>) {
    for (key, ..) in NUMBERS {
        out.insert(key.into(), json!(number(app, key).to_string()));
    }
    let login = if app.db.get("notify_login").as_deref() == Some("off") { "off" } else { "on" };
    out.insert("notify_login".into(), json!(login));
    out.insert(
        "notify_webhook_kind".into(),
        json!(setting(app, "notify_webhook_kind").unwrap_or_else(|| "auto".into())),
    );
    out.insert(
        "notify_webhook_success_path".into(),
        json!(setting(app, "notify_webhook_success_path").unwrap_or_default()),
    );
    out.insert(
        "notify_webhook_success_value".into(),
        json!(setting(app, "notify_webhook_success_value").unwrap_or_else(|| "0".into())),
    );
    out.insert("notify_telegram_chat".into(), json!(app.db.get("notify_telegram_chat").unwrap_or_default()));
    out.insert("notify_telegram_text".into(), json!(template(app, "notify_telegram_text", DEFAULT_TEXT)));
    out.insert("notify_webhook_body".into(), json!(template(app, "notify_webhook_body", DEFAULT_BODY)));
    for key in SECRETS {
        out.insert(format!("{key}_set"), json!(setting(app, key).is_some()));
    }
}

pub(crate) fn telegram_chat(raw: &str) -> Option<String> {
    if let Some(name) = raw.strip_prefix('@') {
        return ((1..=64).contains(&name.len())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .then(|| raw.to_ascii_lowercase());
    }
    let id = raw.parse::<i64>().ok()?;
    (id != 0 && !raw.starts_with('+')).then(|| id.to_string())
}

pub fn telegram_chats(value: &str) -> Result<Vec<String>, String> {
    let mut chats = Vec::new();
    let entries = value.split([',', '，', ';', '；', '\r', '\n']).map(str::trim).filter(|s| !s.is_empty());
    for (index, raw) in entries.enumerate() {
        let chat = telegram_chat(raw)
            .ok_or_else(|| format!("第 {} 个 Chat ID 无效，请填写数字 ID 或 @频道名", index + 1))?;
        if !chats.contains(&chat) {
            chats.push(chat);
            if chats.len() > MAX_TELEGRAM_CHATS {
                return Err(format!("最多可设置 {MAX_TELEGRAM_CHATS} 个 Telegram 接收方"));
            }
        }
    }
    if chats.is_empty() && !value.trim().is_empty() {
        return Err("请填写 Chat ID，或清空此项以停止接收通知".into());
    }
    Ok(chats)
}

/// Why a notification setting cannot be stored, or `None` when it can.
pub fn setting_error(key: &str, value: &str) -> Option<String> {
    if let Some((_, min, max, _)) = NUMBERS.iter().find(|(k, ..)| *k == key) {
        let fits = value.parse::<i64>().is_ok_and(|n| (*min..=*max).contains(&n));
        return (!fits).then(|| format!("{key} must be a number from {min} to {max}"));
    }
    let only = |s: &str, extra: &[u8]| {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let problem = match key {
        "notify_login" => (!matches!(value, "on" | "off")).then_some("notify_login must be on or off"),
        "notify_webhook_kind" => (!matches!(value, "auto" | "http" | "wecom" | "dingtalk" | "feishu"))
            .then_some("unknown webhook channel type"),
        "notify_webhook_success_path" => (!value.is_empty() && !value.starts_with('/'))
            .then_some("success path must be a JSON pointer, e.g. /code"),
        "notify_webhook_success_value" => {
            serde_json::from_str::<Value>(value).is_err().then_some("success value must be valid JSON")
        }
        "notify_webhook_headers" => return parse_headers(value).err(),
        // Empty clears a channel's field, or restores a template's default.
        "notify_telegram_token"
        | "notify_telegram_chat"
        | "notify_webhook_url"
        | "notify_telegram_text"
        | "notify_webhook_body"
            if value.is_empty() =>
        {
            None
        }
        "notify_telegram_text" => None,
        // Interpolated into the request path, so only the shape BotFather issues
        // is accepted.
        "notify_telegram_token" => {
            (!value.split_once(':').is_some_and(|(id, secret)| digits(id) && only(secret, b"_-")))
                .then_some("Telegram bot token must look like 123456:ABC-DEF")
        }
        "notify_telegram_chat" => return telegram_chats(value).err(),
        // Plain http is accepted: a relay on the hub's own host or network is a
        // common target, and only an admin can set this.
        "notify_webhook_url" => (!reqwest::Url::parse(value)
            .is_ok_and(|u| matches!(u.scheme(), "http" | "https")))
        .then_some("webhook URL must start with http:// or https://"),
        "notify_webhook_body" => serde_json::from_str::<Value>(&render(value, &sample(), r#"s"i\te"#, true))
            .is_err()
            .then_some("webhook body must be valid JSON once filled in; keep each placeholder inside quotes"),
        _ => return Some(format!("unknown setting: {key}")),
    };
    problem.map(Into::into)
}

/// Values that exercise every escape the body template must survive.
fn sample() -> Note {
    Note {
        event: "test".into(),
        node: r#"a"b\c"#.into(),
        title: "{{message}}".into(),
        message: "line\nline".into(),
        ..Default::default()
    }
}

/// `Name: value`, one per line. Values are never echoed in an error: they are
/// typically the credential.
fn parse_headers(text: &str) -> Result<Vec<(HeaderName, HeaderValue)>, String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (name, value) =
                line.split_once(':').ok_or("every webhook header line must read Name: value")?;
            let name = HeaderName::try_from(name.trim())
                .map_err(|_| format!("invalid header name {:?}", name.trim()))?;
            let value = HeaderValue::try_from(value.trim())
                .map_err(|_| format!("invalid value for header {name}"))?;
            Ok((name, value))
        })
        .collect()
}

/// Substitutes the placeholders in a single pass, JSON-escaping each value when
/// `json` is set so it is valid inside a string literal. A second pass would also
/// substitute placeholders contained in the inserted values, such as a node name.
fn render(template: &str, note: &Note, site: &str, json: bool) -> String {
    let time = clock(note.time);
    let fields = [
        ("{{event}}", note.event.as_str()),
        ("{{node}}", note.node.as_str()),
        ("{{title}}", note.title.as_str()),
        ("{{message}}", note.message.as_str()),
        ("{{site}}", site),
        ("{{time}}", time.as_str()),
        ("{{id}}", note.id.as_str()),
    ];
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(at) = rest.find("{{") {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        match fields.iter().find(|(key, _)| rest.starts_with(key)) {
            Some((key, value)) => {
                if json {
                    let quoted = Value::from(*value).to_string();
                    out.push_str(&quoted[1..quoted.len() - 1]);
                } else {
                    out.push_str(value);
                }
                rest = &rest[key.len()..];
            }
            None => {
                out.push_str("{{");
                rest = &rest[2..];
            }
        }
    }
    out.push_str(rest);
    out
}

enum Channel {
    Telegram {
        token: Arc<str>,
        chat: String,
        text: Arc<str>,
    },
    Webhook {
        url: String,
        headers: String,
        body: String,
        kind: String,
        success_path: String,
        success_value: Value,
    },
}

type Channels = BTreeMap<String, Channel>;

fn channels(app: &App) -> Channels {
    let mut out = Channels::new();
    if let (Some(token), Some(value)) =
        (setting(app, "notify_telegram_token"), setting(app, "notify_telegram_chat"))
    {
        let token: Arc<str> = token.into();
        let text: Arc<str> = template(app, "notify_telegram_text", DEFAULT_TEXT).into();
        match telegram_chats(&value) {
            Ok(chats) => {
                for chat in chats {
                    out.insert(
                        format!("telegram:{chat}"),
                        Channel::Telegram { token: token.clone(), chat, text: text.clone() },
                    );
                }
            }
            Err(problem) => warn!("invalid Telegram configuration: {problem}"),
        }
    }
    if let Some(url) = setting(app, "notify_webhook_url") {
        let headers = app.db.get("notify_webhook_headers").unwrap_or_default();
        let selected = setting(app, "notify_webhook_kind").unwrap_or_else(|| "auto".into());
        let kind = if selected == "auto" { webhook_kind(&url).into() } else { selected };
        out.insert(
            "webhook".into(),
            Channel::Webhook {
                url,
                headers,
                body: template(app, "notify_webhook_body", DEFAULT_BODY),
                kind,
                success_path: setting(app, "notify_webhook_success_path").unwrap_or_default(),
                success_value: setting(app, "notify_webhook_success_value")
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or(json!(0)),
            },
        );
    }
    out
}

fn delivery_keys(configured: &Channels) -> Vec<&str> {
    configured.keys().map(String::as_str).collect()
}

/// Why a delivery failed, and whether another attempt could change that. A
/// refused credential or a malformed request fails identically every time, and
/// retrying it would hold the queue for 20 s per alert.
#[derive(Debug)]
struct Failure {
    retry: bool,
    reason: String,
}

/// The client alerts are sent with, separate from `App::http` because it must not
/// follow redirects. reqwest resends a POST answered with 301 or 302 as a GET
/// without its body, which the far end typically accepts: the panel would report
/// success while nothing arrives. A redirect to another host also withholds only
/// `Authorization` and cookies, so a credential header such as `X-Gotify-Key`
/// would follow it. Built on first use, so a hub without channels never
/// allocates it.
fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("http client")
    })
}

async fn post(app: &App, channel: &Channel, note: &Note) -> Result<(), Failure> {
    let site = site_name(app);
    let request = match channel {
        // Plain text: under a parse mode Telegram rejects a message whose node
        // name happens to contain markup.
        Channel::Telegram { token, chat, text } => {
            let url = format!("https://api.telegram.org/bot{token}/sendMessage");
            #[cfg(test)]
            let url = app.db.get("test_telegram_url").unwrap_or(url);
            client().post(url).json(&json!({"chat_id": chat, "text": render(text, note, &site, false)}))
        }
        Channel::Webhook { url, headers, body, .. } => {
            // `insert` into one map: `RequestBuilder::header` and `HeaderMap::extend`
            // both append, which would send a configured Content-Type alongside the
            // default instead of in its place.
            let mut map = HeaderMap::new();
            map.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            for (name, value) in parse_headers(headers).map_err(|reason| Failure { retry: false, reason })? {
                map.insert(name, value);
            }
            client().post(url).headers(map).body(render(body, note, &site, true))
        }
    };
    // The URL is stripped from the error: Telegram's carries the bot token and a
    // webhook's is often the credential, and the error reaches both the journal
    // and the panel.
    let mut response = request.header("X-Cmonitor-Event-Id", &note.id).send().await.map_err(|e| Failure {
        retry: true,
        reason: format!("{:#}", anyhow::Error::from(e.without_url())),
    })?;
    let status = response.status();
    if !status.is_success() {
        return Err(Failure {
            retry: status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS,
            reason: if status.is_redirection() {
                format!("{status}: URL redirects; configure the final URL")
            } else {
                format!("receiver returned HTTP {status}")
            },
        });
    }
    let (kind, path, expected) = match channel {
        Channel::Telegram { .. } => ("telegram", "", &Value::Null),
        Channel::Webhook { kind, success_path, success_value, .. } => {
            (kind.as_str(), success_path.as_str(), success_value)
        }
    };
    if kind == "http" && path.is_empty() {
        return Ok(());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| Failure { retry: true, reason: "cannot read channel acknowledgement".into() })?
    {
        if bytes.len() + chunk.len() > 65_536 {
            return Err(Failure { retry: false, reason: "channel acknowledgement exceeds 64 KiB".into() });
        }
        bytes.extend_from_slice(&chunk);
    }
    validate_ack(kind, path, expected, &bytes)
}

/// Known webhook hosts keep existing configurations safe without re-entry.
fn webhook_kind(url: &str) -> &'static str {
    match reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)).as_deref() {
        Some("qyapi.weixin.qq.com") => "wecom",
        Some("oapi.dingtalk.com") => "dingtalk",
        Some("open.feishu.cn" | "open.larksuite.com") => "feishu",
        _ => "http",
    }
}

/// Persist only a numeric code or fixed explanation, never a response body that
/// could echo the URL, custom credentials, message or request headers.
fn validate_ack(kind: &str, path: &str, expected: &Value, bytes: &[u8]) -> Result<(), Failure> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| Failure {
        retry: false,
        reason: "channel requires a valid JSON acknowledgement".into(),
    })?;
    if !path.is_empty() {
        return if value.pointer(path) == Some(expected) {
            Ok(())
        } else {
            Err(Failure { retry: false, reason: "configured JSON acknowledgement did not match".into() })
        };
    }
    if kind == "telegram" {
        return if value.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(())
        } else {
            Err(Failure {
                retry: value.get("error_code").and_then(Value::as_i64).is_some_and(|v| v == 429 || v >= 500),
                reason: "Telegram rejected the request or omitted ok=true".into(),
            })
        };
    }
    let code = match kind {
        "wecom" | "dingtalk" => value.get("errcode"),
        "feishu" => value.get("code").or_else(|| value.get("StatusCode")),
        _ => return Ok(()),
    }
    .and_then(Value::as_i64)
    .ok_or_else(|| Failure {
        retry: false,
        reason: "channel acknowledgement is missing its numeric success code".into(),
    })?;
    if code == 0 {
        Ok(())
    } else {
        Err(Failure {
            retry: matches!(code, -1 | 45009 | 45011 | 130101 | 9499 | 99991400 | 99991663),
            reason: format!("channel rejected request: business code {code}"),
        })
    }
}

/// Queues an alert without waiting, so that sign-in and housekeeping never
/// stall behind a slow channel.
fn stamp(note: &mut Note, now: i64) {
    note.time = now;
    if note.id.is_empty() {
        note.id = format!("{:032x}", rand::random::<u128>());
    }
}

pub fn send(app: &App, mut note: Note) {
    stamp(&mut note, Utc::now().timestamp());
    let configured = channels(app);
    if let Err(e) =
        app.db.queue_notifications(std::slice::from_ref(&note), &delivery_keys(&configured), &[], &[], None)
    {
        warn!("could not persist notification: {e:#}");
        return;
    }
    // Only a wakeup hint. A full or closed inbox cannot lose the persisted event.
    let _ = app.notes.try_send(note);
}

pub async fn deliver(app: Shared, mut inbox: mpsc::Receiver<Note>) {
    let wake = tokio::sync::Notify::new();
    let app_ref = &app;
    let wake_ref = &wake;
    let lane = |name| async move {
        loop {
            let wait = match deliver_channel(app_ref, name).await {
                Ok(wait) => wait,
                Err(e) => {
                    warn!("notification delivery failed: {e:#}");
                    2
                }
            };
            if wait > 2 {
                tokio::time::sleep(Duration::from_secs(wait)).await;
            } else {
                tokio::select! { _=wake_ref.notified()=>{}, _=tokio::time::sleep(Duration::from_secs(2))=>{} }
            }
        }
    };
    tokio::select! { _=lane("telegram")=>{}, _=lane("webhook")=>{},
    _=async { while inbox.recv().await.is_some() { wake.notify_waiters(); } }=>{} }
}

#[cfg(test)]
async fn deliver_due(app: &App) -> Result<()> {
    tokio::try_join!(deliver_channel(app, "telegram"), deliver_channel(app, "webhook"))?;
    Ok(())
}

async fn deliver_channel(app: &App, name: &str) -> Result<u64> {
    let due = app.db.due_channel(Utc::now().timestamp(), name)?;
    if due.is_empty() {
        return Ok(2);
    }
    let mut batches = BTreeMap::new();
    for (id, key, payload, attempts) in due {
        batches.entry(key).or_insert_with(Vec::new).push((id, payload, attempts));
    }
    let configured = channels(app);
    // Preserve ordering within a chat, without making other chats wait for its retries.
    let deliveries = batches.iter().map(|(key, batch)| deliver_batch(app, key, configured.get(key), batch));
    let mut wait = 2;
    for result in join_all(deliveries).await {
        let delay = result?;
        if name == "webhook" {
            wait = delay;
        }
    }
    Ok(wait)
}

async fn deliver_batch(
    app: &App,
    name: &str,
    channel: Option<&Channel>,
    batch: &[(String, String, i64)],
) -> Result<u64> {
    for (id, payload, attempts) in batch {
        let Ok(note) = serde_json::from_str::<Note>(payload) else {
            app.db.finish_notification(id, name, "failed", "已存通知格式错误", 0)?;
            continue;
        };
        let Some(channel) = channel else {
            app.db.finish_notification(id, name, "failed", "接收方已移除或未配置，请检查后重试", 0)?;
            continue;
        };
        match post(app, channel, &note).await {
            Ok(()) => app.db.finish_notification(id, name, "delivered", "", 0)?,
            Err(f) => {
                // post() constructs redacted summaries and never returns remote bodies.
                let reason = f.reason.chars().take(300).collect::<String>();
                let status = if !f.retry || attempts + 1 >= ATTEMPTS { "failed" } else { "pending" };
                let next =
                    Utc::now().timestamp() + (10_i64 * 2_i64.pow((*attempts).clamp(0, 8) as u32)).min(3600);
                app.db.finish_notification(id, name, status, &reason, next)?;
                if f.retry {
                    return Ok((next - Utc::now().timestamp()).clamp(2, 60) as u64);
                }
            }
        }
    }
    Ok(2)
}

pub async fn history(_: Admin, State(app): State<Shared>) -> Response {
    match app.db.notification_history() {
        Ok(items) => Json(json!({"items":items})).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
pub async fn retry(
    _: Admin,
    State(app): State<Shared>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    match app.db.retry_notification(&id) {
        Ok(count) => Json(json!({"retried":count})).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// `POST /api/notify/test`: one alert through every configured channel, past the
/// queue and its retries, so each channel's own error reaches the panel.
pub async fn test(_: Admin, State(app): State<Shared>) -> Response {
    let channels = channels(&app);
    if channels.is_empty() {
        return (StatusCode::BAD_REQUEST, "no notification channel is configured").into_response();
    }
    let note = Note {
        event: "test".into(),
        title: "✅ 测试通知".into(),
        message: "收到这条说明通知渠道可用".into(),
        time: Utc::now().timestamp(),
        ..Default::default()
    };
    let results = join_all(channels.values().map(|channel| post(&app, channel, &note))).await;
    let failed: Vec<_> = channels
        .keys()
        .zip(results)
        .filter_map(|(key, result)| result.err().map(|f| format!("{key}: {}", f.reason)))
        .collect();
    if failed.is_empty() {
        let mut sent = Vec::new();
        if channels.values().any(|c| matches!(c, Channel::Telegram { .. })) {
            sent.push("telegram");
        }
        if channels.contains_key("webhook") {
            sent.push("webhook");
        }
        Json(json!({"sent": sent, "recipients": channels.len()})).into_response()
    } else {
        (
            StatusCode::BAD_GATEWAY,
            format!("{} 个接收方中 {} 个失败。{}", channels.len(), failed.len(), failed.join("；")),
        )
            .into_response()
    }
}

pub fn signed_in(app: &App, how: &str, ip: IpAddr) {
    if app.db.get("notify_login").as_deref() != Some("off") {
        let message = format!("{how} · 来自 {ip}");
        send(app, Note { event: "login".into(), title: "🔑 面板登录".into(), message, ..Default::default() });
    }
}

/// Once a day from 09:00 hub time, the nodes expiring within the configured
/// window. The date is stored once sent, so a restart does not repeat it, and
/// not while no channel is configured, so one configured later that day still
/// receives the digest.
pub fn expiry_digest(app: &App, now: DateTime<Local>) -> Result<Option<Note>> {
    let days = number(app, "notify_expiry");
    let today = now.date_naive();
    if days == 0
        || now.hour() < 9
        || app.db.get("notify_expiry_sent") == Some(today.to_string())
        || channels(app).is_empty()
    {
        return Ok(None);
    }
    let mut soon: Vec<_> = app
        .db
        .nodes()?
        .into_iter()
        .filter_map(|n| {
            let left = crate::db::billing::expiry(&n, now).days?;
            (0..=days).contains(&left).then_some((left, n.expires_at?, n.name))
        })
        .collect();
    soon.sort();

    let items = soon
        .iter()
        .map(|(left, date, name)| {
            let left = match left {
                0 => "今天到期".into(),
                d => format!("还剩 {d} 天"),
            };
            (name.as_str(), format!("{date} {left}"))
        })
        .collect();
    let mut note = batch("expiry", "⏳", "即将到期", items);
    if let Some(note) = &mut note {
        stamp(note, now.timestamp());
    }
    let configured = channels(app);
    app.db.queue_notifications(
        &note.clone().into_iter().collect::<Vec<_>>(),
        &delivery_keys(&configured),
        &[],
        &[],
        Some(&today.to_string()),
    )?;
    Ok(note)
}

/// One alert for any number of nodes: a list in the message, the names in
/// `node`. `None` when there is nothing to say.
fn batch(event: &'static str, mark: &str, what: &str, items: Vec<(&str, String)>) -> Option<Note> {
    let (title, message) = match items.as_slice() {
        [] => return None,
        [(name, detail)] => (format!("{mark} {name} {what}"), detail.clone()),
        _ => {
            let mut lines: Vec<String> =
                items.iter().take(LISTED).map(|(name, detail)| format!("{name} · {detail}")).collect();
            if items.len() > LISTED {
                lines.push(format!("……另外 {} 台", items.len() - LISTED));
            }
            (format!("{mark} {} 台节点{what}", items.len()), lines.join("\n"))
        }
    };
    let node = items.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", ");
    Some(Note { event: event.into(), node, title, message, ..Default::default() })
}

#[derive(Clone, Copy)]
struct Absence {
    /// Successful observation time, independent of wall-clock changes.
    observed_at: i64,
    /// Age of the last known report at the first observation (can span restarts).
    age_at_start: i64,
}

impl Absence {
    fn duration(self, steady: i64) -> i64 {
        self.age_at_start.saturating_add(steady - self.observed_at)
    }
}

/// Sweep state that need not outlive the process.
#[derive(Default, Clone)]
pub struct Watch {
    /// Set after the first sweep, which records the traffic steps already reached
    /// without announcing them again after a restart.
    primed: bool,
    /// Per node, the billing period and the traffic step last announced in it.
    traffic: HashMap<i64, (String, i64)>,
    /// Per absent node, when a sweep first found it absent. Absence is measured
    /// from here rather than from `last_seen`, which an agent reporting every few
    /// minutes leaves minutes old: measured from that, a restart of such an agent
    /// caught by a single sweep would already be past the grace period. After a
    /// hub restart the first sweep finds every node absent, which also gives each
    /// agent the whole grace period to reconnect.
    absent: HashMap<i64, Absence>,
    /// Per node, when it last returned from an absence longer than the grace
    /// period. Absences shorter than that, such as an agent restart, do not count.
    returned: HashMap<i64, i64>,
}

pub async fn watch(app: Shared) {
    let mut watch = Watch::default();
    // Only successful observations advance the grace clock. Database stalls,
    // failed reads and runtime scheduling delays are time in which the Hub
    // cannot observe an outage reliably. Never replay missed ticks on release.
    let mut steady = 0;
    loop {
        match tokio::task::block_in_place(|| sweep_at(&app, &mut watch, Utc::now().timestamp(), steady)) {
            Ok(_) => steady += SWEEP.as_secs() as i64,
            Err(e) => warn!("notification sweep failed: {e:#}"),
        }
        tokio::time::sleep(SWEEP).await;
    }
}

/// One pass over every node. Nodes going offline, nodes returning and traffic
/// crossings are each gathered into one alert per pass. An outage on the hub's
/// side, which drops every agent within about 30 s, therefore produces one or
/// two alerts rather than one per node (two for 40 nodes in simulation), and the
/// rate stays below the 20 messages a minute that Telegram groups, DingTalk and
/// WeCom accept.
///
/// A return is announced only after an offline alert, whether or not the node
/// still has alerts enabled: brief disconnections within the grace period stay
/// silent in both directions. Nothing is recorded as announced while no channel
/// is configured, so configuring one afterwards still reports nodes already down
/// and traffic already past a step.
fn sweep_at(app: &App, watch: &mut Watch, now: i64, steady: i64) -> Result<Vec<Note>> {
    let mut next = watch.clone();
    let notes = sweep_inner(app, &mut next, now, steady)?;
    *watch = next;
    Ok(notes)
}
fn sweep_inner(app: &App, watch: &mut Watch, now: i64, steady: i64) -> Result<Vec<Note>> {
    let nodes = app.db.nodes()?;
    // Node ids are rowids, which SQLite hands to the next node created once the
    // newest is deleted; state kept under a deleted id would pass that node's
    // absence, return and traffic step to the new one.
    // ponytail: a delete and a create within one SWEEP still inherit; key by
    // creation time if that ever matters.
    let ids: HashSet<i64> = nodes.iter().map(|n| n.id).collect();
    watch.absent.retain(|id, _| ids.contains(id));
    watch.returned.retain(|id, _| ids.contains(id));
    watch.traffic.retain(|id, _| ids.contains(id));
    let grace = number(app, "notify_grace") * 60;
    let armed = !channels(app).is_empty();
    // Read live connectivity after the database work above. Connections may have
    // resumed while SQLite was busy servicing backups or maintenance.
    let online: HashSet<i64> = app
        .agents
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(_, a)| a.report_state() == "fresh")
        .map(|(&id, _)| id)
        .collect();
    let (mut down, mut up) = (Vec::new(), Vec::new());
    let mut down_changes = Vec::new();
    let mut state_changes = Vec::new();
    for node in &nodes {
        if online.contains(&node.id) {
            let absence = watch.absent.remove(&node.id);
            if absence.is_some_and(|a| steady - a.observed_at >= grace) {
                watch.returned.insert(node.id, steady);
            }
            if armed && node.down_since > 0 {
                down_changes.push((node.id, 0));
                if node.muted_until <= now {
                    // A restart may have already regained the node before its first sweep.
                    let duration =
                        absence.map_or_else(|| now.saturating_sub(node.down_since), |a| a.duration(steady));
                    up.push((node.name.as_str(), format!("离线 {}", span(duration))));
                }
            }
            continue;
        }
        // A node that has never reported cannot be announced, and tracking its
        // absence would count its first connection as a return from an outage.
        if node.last_seen == 0 {
            continue;
        }
        let last = if node.down_since > 0 { node.down_since } else { node.last_seen };
        let since = watch
            .absent
            .entry(node.id)
            .or_insert_with(|| Absence { observed_at: steady, age_at_start: now.saturating_sub(last).max(0) })
            .observed_at;
        let flapping = watch.returned.get(&node.id).is_some_and(|back| since - back < FLAP_WINDOW);
        let wait = if flapping { FLAP_GRACE } else { grace };
        if armed && node.notify && node.muted_until <= now && node.down_since == 0 && steady - since >= wait {
            let last = node.last_seen.min(now);
            down_changes.push((node.id, last));
            down.push((node.name.as_str(), format!("最后上报 {}", clock(last))));
        }
    }
    let mut notes: Vec<Note> = [batch("offline", "🔴", "离线", down), batch("online", "🟢", "恢复在线", up)]
        .into_iter()
        .flatten()
        .collect();

    let percent = number(app, "notify_traffic");
    let mut metered = Vec::new();
    let traffic = if percent > 0 && armed { app.db.all_traffic()? } else { HashMap::new() };
    for node in nodes.iter().filter(|n| n.traffic_limit > 0) {
        if node.muted_until > now {
            continue;
        }
        let Some(t) = traffic.get(&node.id) else { continue };
        let used = match node.traffic_mode.as_str() {
            "up" => t.month_tx,
            "down" => t.month_rx,
            "max" => t.month_rx.max(t.month_tx),
            _ => t.month_rx.saturating_add(t.month_tx),
        };
        // i128: 100 × a limit near i64::MAX would overflow.
        let reached = |p: i64| used as i128 * 100 >= node.traffic_limit as i128 * p as i128;
        let step = if reached(100) {
            100
        } else if reached(percent) {
            percent
        } else {
            0
        };
        // A step below the one recorded is a manual correction; storing it lets the
        // same crossing be announced again.
        let key = format!("traffic:{}:{}", node.id, t.month_start);
        let persisted = app.db.alert_value(&key);
        let last = watch.traffic.insert(node.id, (t.month_start.clone(), step));
        state_changes.push((key, step));
        let told = last.is_some_and(|(period, last)| period == t.month_start && last >= step);
        if step == 0 || told || persisted.is_some_and(|p| p >= step) || (!watch.primed && persisted.is_none())
        {
            continue;
        }
        let mode = match node.traffic_mode.as_str() {
            "up" => "仅上行",
            "down" => "仅下行",
            "max" => "取较大值",
            _ => "上下行相加",
        };
        let share = used as i128 * 100 / node.traffic_limit as i128;
        let qualifier = if t.traffic_incomplete { "已记录至少" } else { "已用" };
        let detail = format!(
            "{qualifier} {share}%，{} / {}（{mode}），本期自 {} 起",
            provider_gb(used, node.traffic_base),
            provider_gb(node.traffic_limit, node.traffic_base),
            t.month_start
        );
        metered.push((node.name.as_str(), detail));
    }
    notes.extend(batch("traffic", "⚠️", "流量提醒", metered));
    // Resource and probe rules share the node's opt-in and maintenance pause.
    // Persisted alarm state and deliveries commit in the same transaction below.
    if armed {
        // Rules apply to the whole pass. Read them before locking the live
        // agents so a large fleet doesn't repeat the same settings queries.
        let threshold = number(app, "notify_disk_percent");
        let disk_minutes = number(app, "notify_disk_minutes");
        let failures = number(app, "notify_ping_failures") as usize;
        let cooldown = number(app, "notify_cooldown") * 60;
        let tasks = if failures > 0 { app.db.ping_tasks()? } else { Vec::new() };
        for node in &nodes {
            if !node.notify || node.muted_until > now {
                state_changes.push((format!("disk:{}", node.id), 0));
                continue;
            }
            // The state queries below may block on SQLite. Copy only this node's
            // alert observations before releasing the read lock so reports and
            // reconnects can continue while those queries run.
            let observation = {
                let agents = app.agents.read().unwrap_or_else(|e| e.into_inner());
                agents.get(&node.id).map(|agent| {
                    let probes = tasks
                        .iter()
                        .filter(|task| task.nodes.contains(&node.id))
                        .map(|task| {
                            let reading = agent.pings.get(&task.id).cloned();
                            let last = reading.as_ref().map_or(agent.probe_since(task.id), |r| r.updated_at);
                            (task, reading, last)
                        })
                        .collect::<Vec<_>>();
                    (
                        agent.metrics["disk_total"].as_f64().unwrap_or(0.0),
                        agent.metrics["disk_used"].as_f64().unwrap_or(0.0),
                        agent.metrics["disk_sample_complete"].as_bool().unwrap_or(true),
                        agent.metrics["disk_sample_age"].as_i64().unwrap_or(0),
                        agent.last_seen,
                        probes,
                    )
                })
            };
            let Some((total, used, sample_complete, sample_age, last_seen, probes)) = observation else {
                state_changes.push((format!("disk:{}", node.id), 0));
                continue;
            };
            // Agent 1.2.5 keeps the last complete sample while a mount is
            // unavailable. Older agents have no completeness flag, so their
            // established behavior remains unchanged.
            if threshold > 0 && total > 0.0 && sample_complete && sample_age <= 120 && now - last_seen <= 120
            {
                let percent = used / total * 100.0;
                let key = format!("disk:{}", node.id);
                let active_key = format!("disk-active:{}", node.id);
                let last_key = format!("disk-last:{}", node.id);
                let active = app.db.alert_value(&active_key).unwrap_or(0) != 0;
                let since = if watch.primed {
                    app.db.alert_value(&key).filter(|v| *v > 0).unwrap_or(now)
                } else {
                    now
                };
                if percent >= threshold as f64 {
                    state_changes.push((key, since));
                    let cooled = now - app.db.alert_value(&last_key).unwrap_or(0) >= cooldown;
                    if !active && cooled && now - since >= disk_minutes * 60 {
                        notes.push(Note {
                            event: "disk".into(),
                            node: node.name.clone(),
                            title: format!("磁盘空间告警 · {}", node.name),
                            message: format!("磁盘已用 {percent:.1}%，持续 {disk_minutes} 分钟"),
                            ..Default::default()
                        });
                        state_changes.push((active_key, 1));
                        state_changes.push((last_key, now));
                    }
                } else {
                    state_changes.push((key, 0));
                    if active && percent <= (threshold - 5).max(0) as f64 {
                        notes.push(Note {
                            event: "disk_recovery".into(),
                            node: node.name.clone(),
                            title: format!("磁盘空间恢复 · {}", node.name),
                            message: format!("磁盘已用 {percent:.1}%"),
                            ..Default::default()
                        });
                        state_changes.push((active_key, 0));
                    }
                }
            } else {
                // Missing or stale observations cannot prove a continuous breach.
                state_changes.push((format!("disk:{}", node.id), 0));
            }
            if failures == 0 {
                continue;
            }
            for (task, reading, last) in probes {
                let stale = now - last > task.interval * 2 + 30;
                let missing_key = format!("probe-missing:{}:{}", node.id, task.id);
                let missing_active = app.db.alert_value(&missing_key).unwrap_or(0) != 0;
                if stale && !missing_active {
                    notes.push(Note {
                        event: "probe_missing".into(),
                        node: node.name.clone(),
                        title: format!("探测采样中断 · {}", node.name),
                        message: format!(
                            "{} 超过 {} 秒没有新观测，不能据此判断线路健康",
                            task.name,
                            task.interval * 2 + 30
                        ),
                        ..Default::default()
                    });
                    state_changes.push((missing_key.clone(), 1));
                } else if !stale && missing_active && reading.is_some() {
                    notes.push(Note {
                        event: "probe_sampling_recovery".into(),
                        node: node.name.clone(),
                        title: format!("探测采样恢复 · {}", node.name),
                        message: format!("{} 已收到新观测", task.name),
                        ..Default::default()
                    });
                    state_changes.push((missing_key, 0));
                }
                if stale {
                    continue;
                }
                let Some(reading) = reading else { continue };
                let key = format!("probe:{}:{}", node.id, task.id);
                let last_key = format!("probe-last:{}:{}", node.id, task.id);
                let active = app.db.alert_value(&key).unwrap_or(0) != 0;
                let bad = reading.samples.len() >= failures
                    && reading.samples.iter().rev().take(failures).all(|v| *v < 0);
                let cooled = now - app.db.alert_value(&last_key).unwrap_or(0) >= cooldown;
                if bad && !active && cooled {
                    notes.push(Note {
                        event: "probe".into(),
                        node: node.name.clone(),
                        title: format!("TCP 探测异常 · {}", node.name),
                        message: format!(
                            "{} 连续 {failures} 次失败；最近原因：{}",
                            task.name,
                            match reading.latency {
                                -2 => "DNS 解析超时",
                                -3 => "DNS 解析失败",
                                _ => "TCP 连接失败或超时",
                            }
                        ),
                        ..Default::default()
                    });
                    state_changes.push((key, 1));
                    state_changes.push((last_key, now));
                } else if active && reading.latency >= 0 {
                    notes.push(Note {
                        event: "probe_recovery".into(),
                        node: node.name.clone(),
                        title: format!("TCP 探测恢复 · {}", node.name),
                        message: format!("{} 当前 {} ms", task.name, reading.latency),
                        ..Default::default()
                    });
                    state_changes.push((key, 0));
                }
            }
        }
    }
    for note in &mut notes {
        stamp(note, now);
    }
    let configured = if notes.is_empty() { Channels::new() } else { channels(app) };
    app.db.queue_notifications(&notes, &delivery_keys(&configured), &down_changes, &state_changes, None)?;
    watch.primed = true;
    Ok(notes)
}

fn span(seconds: i64) -> String {
    let minutes = seconds.max(0) / 60;
    match (minutes / 1_440, minutes / 60 % 24, minutes % 60) {
        (0, 0, m) => format!("{m} 分钟"),
        (0, h, m) => format!("{h} 小时 {m} 分钟"),
        (d, h, _) => format!("{d} 天 {h} 小时"),
    }
}

fn site_name(app: &App) -> String {
    setting(app, "site_name").unwrap_or_else(|| "Monitor".into())
}

/// Hub-local time with its offset: a hub in a container commonly runs on UTC
/// while its operator reads local time.
fn clock(ts: i64) -> String {
    Local.timestamp_opt(ts, 0).single().map(|t| t.format("%m-%d %H:%M %:z").to_string()).unwrap_or_default()
}

fn provider_gb(bytes: i64, base: u16) -> String {
    let unit = if base == 1000 { 1_000_000_000 } else { 1 << 30 };
    format!("{:.2} GB", bytes as f64 / f64::from(unit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_ws::Agent;
    use crate::db::{Db, Node, NodePatch, TrafficPatch};

    fn app() -> App {
        App::for_test(Db::open(":memory:").unwrap())
    }

    fn sweep(app: &App, watch: &mut Watch, now: i64) -> Result<Vec<Note>> {
        sweep_at(app, watch, now, now)
    }

    fn node(app: &App, name: &str, notify: bool, last_seen: i64) -> i64 {
        let id = app
            .db
            .create_node(&Node { name: name.into(), traffic_reset_day: 1, ..Default::default() }, name)
            .unwrap();
        app.db.update_node(id, &NodePatch { notify: Some(notify), ..Default::default() }).unwrap();
        app.db.touch_seen(id, last_seen).unwrap();
        id
    }

    fn connect(app: &App, id: i64) {
        let (tx, _) = mpsc::channel(1);
        let mut agent = Agent::new(1, tx);
        agent.record_valid_report(std::time::Instant::now());
        app.agents.write().unwrap().insert(id, agent);
    }

    #[test]
    fn socket_alone_cannot_announce_recovery() {
        let app = app();
        with_channel(&app);
        let now = Utc::now().timestamp();
        let id = node(&app, "review", true, now - 900);
        app.db.conn().execute("UPDATE node SET down_since=? WHERE id=?", (now - 900, id)).unwrap();
        let (tx, _) = mpsc::channel(1);
        app.agents.write().unwrap().insert(id, Agent::new(2, tx));
        let mut watch = Watch::default();
        assert!(!sweep(&app, &mut watch, now).unwrap().iter().any(|n| n.event == "online"));
        app.agents.write().unwrap().get_mut(&id).unwrap().record_valid_report(std::time::Instant::now());
        assert!(sweep(&app, &mut watch, now + 1).unwrap().iter().any(|n| n.event == "online"));
    }
    /// Offline alerts are only marked while a channel exists to carry them.
    fn with_channel(app: &App) {
        app.db.set("notify_webhook_url", "http://127.0.0.1:9/").unwrap();
    }

    #[tokio::test]
    async fn telegram_fanout_retries_only_the_failed_recipients() {
        use std::sync::Mutex;
        let calls = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
        let seen = calls.clone();
        let router = axum::Router::new().route(
            "/",
            axum::routing::post(move |Json(body): Json<Value>| {
                let chat = body["chat_id"].as_str().unwrap();
                assert_eq!(body["text"], "节点告警");
                let mut counts = seen.lock().unwrap();
                let count = counts.entry(chat.to_string()).or_default();
                *count += 1;
                let status = match (chat, *count) {
                    ("-1001", 1) => StatusCode::TOO_MANY_REQUESTS,
                    ("@alerts", 1) => StatusCode::FORBIDDEN,
                    _ => StatusCode::OK,
                };
                async move { (status, Json(json!({"ok":status.is_success()}))) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let app = app();
        app.db.set("test_telegram_url", &format!("http://{addr}/")).unwrap();
        app.db.set("notify_telegram_token", "123:fake").unwrap();
        app.db.set("notify_telegram_chat", "42\n-1001\n@Alerts,42,@alerts").unwrap();
        app.db.set("notify_telegram_text", "{{title}}").unwrap();
        send(&app, Note { title: "节点告警".into(), ..Default::default() });
        deliver_due(&app).await.unwrap();
        let history = app.db.notification_history().unwrap();
        assert_eq!(history.len(), 3);
        let status = |chat: &str| &history.iter().find(|row| row["recipient"] == chat).unwrap()["status"];
        assert_eq!(status("42"), "delivered");
        assert_eq!(status("-1001"), "pending");
        assert_eq!(status("@alerts"), "failed");
        assert!(history.iter().all(|row| row["channel"] == "telegram" && row["id"] == history[0]["id"]));
        assert!(app.db.due_notifications(Utc::now().timestamp()).unwrap().is_empty());
        app.db
            .conn()
            .execute("UPDATE notification_delivery SET next_attempt_at=0 WHERE status='pending'", [])
            .unwrap();
        deliver_due(&app).await.unwrap();
        assert_eq!(app.db.retry_notification(history[0]["id"].as_str().unwrap()).unwrap(), 1);
        deliver_due(&app).await.unwrap();
        assert!(app.db.notification_history().unwrap().iter().all(|r| r["status"] == "delivered"));
        assert_eq!(
            *calls.lock().unwrap(),
            HashMap::from([("42".into(), 1), ("-1001".into(), 2), ("@alerts".into(), 2)])
        );
        server.abort();
    }

    #[tokio::test]
    async fn telegram_test_reports_partial_failure_and_removed_chats_do_not_redirect() {
        let (tx, mut received) = mpsc::unbounded_channel();
        let router = axum::Router::new().route(
            "/",
            axum::routing::post(move |Json(body): Json<Value>| {
                let chat = body["chat_id"].as_str().unwrap();
                tx.send(chat.to_owned()).unwrap();
                let ok = chat != "-1001";
                async move { Json(json!({"ok":ok, "description":"private response"})) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let app = Arc::new(app());
        app.db.set("test_telegram_url", &format!("http://{addr}/")).unwrap();
        app.db.set("notify_telegram_token", "123:fake").unwrap();
        app.db.set("notify_telegram_chat", "42,-1001").unwrap();
        let response = test(Admin, State(app.clone())).await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let bytes = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
        let error = std::str::from_utf8(&bytes).unwrap();
        assert!(
            error.contains("-1001") && !error.contains("private response") && !error.contains("123:fake")
        );
        let mut chats = [received.try_recv().unwrap(), received.try_recv().unwrap()];
        chats.sort();
        assert_eq!(chats, ["-1001", "42"]);
        send(&app, Note::default());
        app.db.set("notify_telegram_chat", "42,99").unwrap();
        deliver_due(&app).await.unwrap();
        assert_eq!(received.try_recv().unwrap(), "42");
        assert!(received.try_recv().is_err());
        assert!(app
            .db
            .notification_history()
            .unwrap()
            .iter()
            .any(|r| r["recipient"] == "-1001" && r["status"] == "failed"));
        let response = test(Admin, State(app.clone())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"sent":["telegram"], "recipients":2})
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_failed_channel_is_visible_and_manual_retry_delivers_only_that_channel() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let router = axum::Router::new().route(
            "/",
            axum::routing::post(move |headers: axum::http::HeaderMap| {
                let count = seen.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert!(headers.contains_key("x-cmonitor-event-id"));
                    if count == 0 {
                        StatusCode::BAD_REQUEST
                    } else {
                        StatusCode::OK
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let app = app();
        app.db.set("notify_webhook_url", &format!("http://{addr}/")).unwrap();
        send(&app, Note { event: "test".into(), title: "local only".into(), ..Default::default() });
        deliver_due(&app).await.unwrap();
        let row = app.db.notification_history().unwrap().remove(0);
        assert_eq!(row["status"], "failed");
        assert_eq!(row["attempts"], 1);
        assert_eq!(app.db.retry_notification(row["id"].as_str().unwrap()).unwrap(), 1);
        deliver_due(&app).await.unwrap();
        deliver_due(&app).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(app.db.notification_history().unwrap()[0]["status"], "delivered");
        server.abort();
    }

    #[test]
    fn disk_alarm_requires_duration_recovers_with_hysteresis_and_obeys_maintenance() {
        let app = app();
        with_channel(&app);
        let now = 1_000_000;
        let id = node(&app, "disk", true, now);
        connect(&app, id);
        let report = |used, ts| {
            let mut agents = app.agents.write().unwrap();
            let agent = agents.get_mut(&id).unwrap();
            agent.last_seen = ts;
            agent.metrics = json!({"disk_total":100,"disk_used":used});
        };
        let mut watch = Watch::default();
        report(95, now);
        assert!(sweep(&app, &mut watch, now).unwrap().is_empty());
        report(95, now + 599);
        assert!(sweep(&app, &mut watch, now + 599).unwrap().is_empty());
        report(95, now + 600);
        assert_eq!(sweep(&app, &mut watch, now + 600).unwrap()[0].event, "disk");
        report(88, now + 630);
        assert!(sweep(&app, &mut watch, now + 630).unwrap().is_empty());
        report(80, now + 660);
        assert_eq!(sweep(&app, &mut watch, now + 660).unwrap()[0].event, "disk_recovery");
        app.db.update_node(id, &NodePatch { muted_until: Some(now + 10000), ..Default::default() }).unwrap();
        report(99, now + 5000);
        assert!(sweep(&app, &mut watch, now + 5000).unwrap().is_empty());
    }

    #[test]
    fn stale_observations_restart_the_disk_duration() {
        let app = app();
        with_channel(&app);
        let now = 1_000_000;
        let id = node(&app, "disk-gap", true, now);
        connect(&app, id);
        let report = |ts| {
            let mut agents = app.agents.write().unwrap();
            let agent = agents.get_mut(&id).unwrap();
            agent.last_seen = ts;
            agent.metrics = json!({"disk_total":100,"disk_used":95});
        };
        let mut watch = Watch::default();
        report(now);
        assert!(sweep(&app, &mut watch, now).unwrap().is_empty());
        assert!(sweep(&app, &mut watch, now + 300).unwrap().is_empty(), "stale metrics break continuity");
        report(now + 900);
        assert!(sweep(&app, &mut watch, now + 900).unwrap().is_empty(), "the unobserved gap is not counted");
        report(now + 1500);
        assert_eq!(sweep(&app, &mut watch, now + 1500).unwrap()[0].event, "disk");
    }

    #[test]
    fn probe_alarm_requires_consecutive_failures_and_recovers_after_maintenance() {
        use crate::agent_ws::PingReading;
        use crate::db::PingTask;
        let app = app();
        with_channel(&app);
        let now = 1_000_000;
        let id = node(&app, "tcp", true, now);
        connect(&app, id);
        let task = app
            .db
            .save_ping_task(&PingTask {
                id: 0,
                name: "service".into(),
                target: "127.0.0.1:443".into(),
                interval: 60,
                nodes: vec![id],
            })
            .unwrap();
        let reading = |samples: &[i64], ts| {
            app.agents.write().unwrap().get_mut(&id).unwrap().pings.insert(
                task,
                PingReading {
                    latency: *samples.last().unwrap(),
                    updated_at: ts,
                    samples: samples.iter().copied().collect(),
                },
            );
        };
        let mut watch = Watch::default();
        reading(&[-1, 20, -1], now);
        assert!(sweep(&app, &mut watch, now).unwrap().is_empty());
        reading(&[-1, -1, -1], now + 30);
        assert_eq!(sweep(&app, &mut watch, now + 30).unwrap()[0].event, "probe");
        assert!(sweep(&app, &mut watch, now + 60).unwrap().is_empty(), "one alarm per incident");
        app.db.update_node(id, &NodePatch { muted_until: Some(now + 300), ..Default::default() }).unwrap();
        reading(&[20], now + 90);
        assert!(sweep(&app, &mut watch, now + 90).unwrap().is_empty(), "maintenance is quiet");
        reading(&[20], now + 300);
        assert_eq!(sweep(&app, &mut watch, now + 300).unwrap()[0].event, "probe_recovery");
    }

    #[test]
    fn a_rendered_body_stays_json_whatever_the_values_contain() {
        let body = render(
            r#"{"t":"{{title}}","m":"{{message}}","n":"{{node}}","s":"{{site}}","x":"{{other}}"}"#,
            &sample(),
            r#"my "hub""#,
            true,
        );
        let parsed: Value = serde_json::from_str(&body).unwrap();
        // Single pass: the title's own "{{message}}" is text, not a placeholder.
        assert_eq!(parsed["t"], "{{message}}");
        assert_eq!(parsed["m"], "line\nline");
        assert_eq!(parsed["n"], r#"a"b\c"#);
        assert_eq!(parsed["s"], r#"my "hub""#);
        assert_eq!(parsed["x"], "{{other}}", "an unknown placeholder is left as written");
        // Telegram's text is not JSON: the same values arrive unescaped.
        assert_eq!(
            render("[{{site}}] {{node}}\n{{message}}", &sample(), "hub", false),
            "[hub] a\"b\\c\nline\nline"
        );

        assert_eq!(setting_error("notify_webhook_body", DEFAULT_BODY), None);
        assert!(setting_error("notify_webhook_body", r#"{"content": {{title}}}"#).is_some(), "unquoted");
        assert!(setting_error("notify_webhook_headers", "Authorization Bearer x").is_some());
        assert_eq!(setting_error("notify_webhook_headers", "Authorization: Bearer x\n\nX-Id: 1"), None);
        assert!(setting_error("notify_telegram_token", "123:abc/../x").is_some(), "goes into the path");
        assert_eq!(setting_error("notify_telegram_token", "123456:AA-b_c"), None);
        for chat in ["-1001234", "42", "@my_channel", ""] {
            assert_eq!(setting_error("notify_telegram_chat", chat), None, "{chat}");
        }
        for invalid in ["-", "0", "42, @", "42，oops", "@group name", " ,; ", "42\n+123"] {
            assert!(setting_error("notify_telegram_chat", invalid).is_some(), "{invalid}");
        }
        let full = (1..=MAX_TELEGRAM_CHATS).map(|n| n.to_string()).collect::<Vec<_>>().join(",");
        assert!(telegram_chats(&format!("{full},1")).is_ok());
        assert!(telegram_chats(&format!("{full},-1")).is_err());
        assert!(setting_error("notify_webhook_url", "ftp://x").is_some());
        assert!(
            setting_error("notify_expiry_sent", "2026-01-01").is_some(),
            "internal state is not a setting"
        );
        assert!(setting_error("notify_unknown", "").is_some(), "an empty value does not make a key known");

        // A long list is cut to what Discord and WeCom accept; `node` stays whole.
        let names: Vec<String> = (0..60).map(|i| format!("n{i}")).collect();
        let note =
            batch("offline", "🔴", "离线", names.iter().map(|n| (n.as_str(), "d".into())).collect()).unwrap();
        assert_eq!(note.title, "🔴 60 台节点离线");
        assert_eq!(note.message.lines().count(), LISTED + 1);
        assert!(note.message.ends_with("……另外 40 台"));
        assert_eq!(note.node.split(", ").count(), 60);
    }

    #[test]
    fn clock_steps_and_stalled_sweeps_cannot_skip_or_extend_the_offline_grace() {
        let app = app();
        with_channel(&app);
        let wall = 1_000_000;
        let id = node(&app, "clock", true, wall);
        let mut watch = Watch::default();
        assert!(sweep_at(&app, &mut watch, wall, 0).unwrap().is_empty());
        // SQLite or a stalled scheduler can skip many minutes. The next pass gets
        // one observation, and a subsequent forward NTP step does not add time.
        assert!(sweep_at(&app, &mut watch, wall + 600, 30).unwrap().is_empty());
        assert!(sweep_at(&app, &mut watch, wall + 8 * 3600, 60).unwrap().is_empty());
        // Even after setting the clock backwards, a genuinely absent node is
        // reported once after the three minutes the Hub actually observed.
        assert!(sweep_at(&app, &mut watch, wall - 3600, 150).unwrap().is_empty());
        let notes = sweep_at(&app, &mut watch, wall - 3570, 180).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].event, "offline");
        assert_eq!(notes[0].message, format!("最后上报 {}", clock(wall - 3570)));
        assert!(sweep_at(&app, &mut watch, wall - 3540, 210).unwrap().is_empty());

        connect(&app, id);
        let notes = sweep_at(&app, &mut watch, wall + 24 * 3600, 240).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].event, "online");
        assert_eq!(notes[0].message, "离线 4 分钟");
        assert!(sweep_at(&app, &mut watch, wall + 24 * 3600, 270).unwrap().is_empty());
    }

    #[test]
    fn a_stall_followed_by_a_valid_report_publishes_no_outage() {
        let app = app();
        with_channel(&app);
        let wall = 1_000_000;
        let id = node(&app, "healthy", true, wall);
        let mut watch = Watch::default();
        assert!(sweep_at(&app, &mut watch, wall, 0).unwrap().is_empty());
        assert!(sweep_at(&app, &mut watch, wall + 600, 30).unwrap().is_empty());
        connect(&app, id);
        for offset in 2..10 {
            assert!(sweep_at(&app, &mut watch, wall + 600 + 86400, 30 * offset).unwrap().is_empty());
        }
        assert_eq!(app.db.node(id).unwrap().unwrap().down_since, 0);
    }

    #[test]
    fn offline_is_announced_once_after_the_grace_period_and_paired_with_the_return() {
        let app = app();
        let now = 1_000_000;
        let a = node(&app, "a", true, now - 600);
        node(&app, "b", true, now - 600);
        let quiet = node(&app, "quiet", false, now - 600);
        let brief = node(&app, "brief", true, now - 600);
        let mut watch = Watch { primed: true, ..Default::default() };

        // Nothing is marked while no channel could carry the alert, so the nodes
        // are still reported once one is configured.
        assert!(sweep(&app, &mut watch, now).unwrap().is_empty(), "the grace period starts when seen absent");
        assert!(sweep(&app, &mut watch, now + 180).unwrap().is_empty(), "no channel");
        with_channel(&app);
        connect(&app, brief);
        let notes = sweep(&app, &mut watch, now + 210).unwrap();
        assert_eq!(notes.len(), 1, "two nodes down in one sweep are one alert");
        assert_eq!(notes[0].title, "🔴 2 台节点离线");
        assert_eq!(notes[0].node, "a, b", "not the opted-out node, nor one back within the grace period");
        assert!(sweep(&app, &mut watch, now + 240).unwrap().is_empty(), "announced once");

        // A restart forgets nothing that was announced: the state is in the row.
        let mut restarted = Watch::default();
        assert!(sweep(&app, &mut restarted, now + 300).unwrap().is_empty());
        assert!(sweep(&app, &mut restarted, now + 900).unwrap().is_empty());

        connect(&app, a);
        connect(&app, quiet);
        let notes = sweep(&app, &mut restarted, now + 900).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].event, "online");
        assert_eq!(notes[0].title, "🟢 a 恢复在线", "only the node whose absence was announced");
        assert_eq!(notes[0].message, "离线 25 分钟");
        assert!(sweep(&app, &mut restarted, now + 930).unwrap().is_empty());
    }

    /// `last_seen` is written once a minute at best, and once per report for an
    /// agent reporting less often. Measured from it, a restart of an agent on a
    /// five-minute interval would be past the grace period the moment a sweep
    /// caught it.
    #[test]
    fn a_restart_is_not_an_outage_however_old_the_last_report_is() {
        let app = app();
        with_channel(&app);
        let now = 1_000_000;
        let id = node(&app, "slow", true, now - 240);
        connect(&app, id);
        let mut watch = Watch { primed: true, ..Default::default() };
        assert!(sweep(&app, &mut watch, now).unwrap().is_empty());
        app.agents.write().unwrap().remove(&id);
        assert!(sweep(&app, &mut watch, now + 30).unwrap().is_empty(), "absent for one sweep");
        connect(&app, id);
        assert!(sweep(&app, &mut watch, now + 60).unwrap().is_empty());
    }

    #[test]
    fn a_flapping_node_is_reported_only_once_an_absence_outlasts_half_an_hour() {
        let app = app();
        let t = 1_000_000;
        with_channel(&app);
        let id = node(&app, "flappy", true, t);
        let mut watch = Watch { primed: true, ..Default::default() };
        let mut at = |now: i64| -> Vec<String> {
            sweep(&app, &mut watch, now).unwrap().into_iter().map(|n| n.event).collect()
        };
        let back = |now| {
            connect(&app, id);
            app.db.touch_seen(id, now).unwrap();
        };
        let gone = |last_seen| {
            app.agents.write().unwrap().remove(&id);
            app.db.touch_seen(id, last_seen).unwrap();
        };

        // A five-minute absence is an ordinary outage.
        assert!(at(t).is_empty());
        assert_eq!(at(t + 300), ["offline"]);
        back(t + 330);
        assert_eq!(at(t + 330), ["online"]);
        // Gone again ten minutes later: flapping, so ten minutes pass in silence,
        // but an absence that reaches half an hour is still reported.
        gone(t + 900);
        assert!(at(t + 900).is_empty());
        assert!(at(t + 1_500).is_empty());
        assert_eq!(at(t + 2_700), ["offline"]);
        back(t + 2_730);
        assert_eq!(at(t + 2_730), ["online"]);

        // An hour online restores the ordinary grace period.
        gone(t + 2_730 + 3_600);
        assert!(at(t + 2_730 + 3_600).is_empty());
        assert_eq!(at(t + 2_730 + 3_600 + 180), ["offline"]);
        back(t + 6_600);
        at(t + 6_600);

        // A 30-second absence, an agent restart, is not a flap.
        gone(t + 10_800);
        at(t + 10_830);
        back(t + 10_860);
        at(t + 10_860);
        gone(t + 11_000);
        assert!(at(t + 11_000).is_empty());
        assert_eq!(at(t + 11_180), ["offline"], "the next absence keeps the ordinary grace period");
    }

    /// A deleted node's id goes to the next node created, and a node's first
    /// connection is not a return from an outage: either would put a new node on
    /// the flapping grace period or suppress its first traffic alert.
    #[test]
    fn a_new_node_starts_with_no_absence_return_or_traffic_step() {
        let app = app();
        with_channel(&app);
        let (t, gb) = (1_000_000, 1i64 << 30);
        let metered = |id: i64| {
            app.db
                .update_node(id, &NodePatch { traffic_limit: Some(100 * gb), ..Default::default() })
                .unwrap();
            let patch = TrafficPatch { month_rx: Some(90 * gb), month_tx: Some(0), ..Default::default() };
            app.db.set_traffic(id, &patch).unwrap();
        };
        let mut watch = Watch { primed: true, ..Default::default() };
        let mut at = |now: i64| -> Vec<String> {
            sweep(&app, &mut watch, now).unwrap().into_iter().map(|n| n.event).collect()
        };

        let old = node(&app, "old", false, t);
        metered(old);
        assert_eq!(at(t), ["traffic"]);
        app.db.delete_node(old).unwrap();
        assert!(at(t + 30).is_empty());

        let new = node(&app, "new", true, 0);
        assert_eq!(new, old, "the id is reused");
        metered(new);
        assert_eq!(at(t + 60), ["traffic"]);
        connect(&app, new);
        app.db.touch_seen(new, t + 600).unwrap();
        assert!(at(t + 600).is_empty());
        app.agents.write().unwrap().remove(&new);
        assert!(at(t + 630).is_empty());
        assert_eq!(at(t + 810), ["offline"], "the ordinary grace period");
    }

    #[test]
    fn traffic_is_announced_at_the_threshold_and_at_the_allowance_once_each() {
        let app = app();
        let id = node(&app, "t", false, 0);
        let gb = 1i64 << 30;
        app.db.update_node(id, &NodePatch { traffic_limit: Some(100 * gb), ..Default::default() }).unwrap();
        let mut watch = Watch::default();
        let used = |month_rx: i64| {
            app.db.set_traffic(
                id,
                &TrafficPatch { month_rx: Some(month_rx), month_tx: Some(0), ..Default::default() },
            )
        };
        let titles = |watch: &mut Watch| -> Vec<String> {
            let notes = sweep(&app, watch, 0).unwrap().into_iter().filter(|n| n.event == "traffic");
            notes.map(|n| format!("{} {}", n.title, n.message.split('，').next().unwrap())).collect()
        };

        used(85 * gb).unwrap();
        assert!(titles(&mut watch).is_empty());
        assert!(titles(&mut watch).is_empty(), "no channel");
        with_channel(&app);
        assert_eq!(
            titles(&mut watch),
            ["⚠️ t 流量提醒 已用 85%"],
            "a crossing made before the channel existed"
        );
        let mut watch = Watch::default();
        assert!(titles(&mut watch).is_empty(), "the first sweep after a start records, it does not repeat");
        used(10 * gb).unwrap();
        assert!(titles(&mut watch).is_empty(), "below the threshold");
        used(81 * gb).unwrap();
        assert_eq!(
            titles(&mut watch),
            ["⚠️ t 流量提醒 已用 81%"],
            "a correction downward re-arms the crossing"
        );
        used(95 * gb).unwrap();
        assert!(titles(&mut watch).is_empty(), "no alert per percent between the two steps");
        used(100 * gb).unwrap();
        assert_eq!(titles(&mut watch), ["⚠️ t 流量提醒 已用 100%"]);
        assert!(titles(&mut watch).is_empty());
    }

    #[test]
    fn the_expiry_digest_is_sent_once_a_day_from_nine() {
        let app = app();
        let at = |h| Local.with_ymd_and_hms(2026, 9, 15, h, 0, 0).unwrap();
        for (name, date) in
            [("later", "2026-09-30"), ("soon", "2026-09-20"), ("today", "2026-09-15"), ("gone", "2026-09-14")]
        {
            let id = node(&app, name, false, 0);
            app.db.set_expiry(id, date).unwrap();
        }
        assert!(expiry_digest(&app, at(8)).unwrap().is_none(), "not before nine");
        assert!(expiry_digest(&app, at(9)).unwrap().is_none(), "no channel, and the day is not spent");
        with_channel(&app);
        let note = expiry_digest(&app, at(9)).unwrap().unwrap();
        assert_eq!(note.title, "⏳ 2 台节点即将到期");
        assert_eq!(note.message, "today · 2026-09-15 今天到期\nsoon · 2026-09-20 还剩 5 天");
        assert!(expiry_digest(&app, at(10)).unwrap().is_none(), "once per day");
    }
    #[test]
    fn expiry_digest_uses_each_merchants_today() {
        let app = app();
        with_channel(&app);
        // Noon in the Hub's zone always passes the scheduling gate. The two
        // merchants are 26 hours apart, hence their dates cannot be the same.
        let now = Local.with_ymd_and_hms(2026, 9, 15, 12, 0, 0).unwrap();
        let east = now.with_timezone(&chrono_tz::Pacific::Kiritimati).date_naive();
        let west = now.with_timezone(&chrono_tz::Etc::GMTPlus12).date_naive();
        for (name, zone) in [("east", "Pacific/Kiritimati"), ("west", "Etc/GMT+12")] {
            let id = node(&app, name, false, 0);
            app.db
                .conn()
                .execute(
                    "UPDATE node SET expires_at=?1,traffic_timezone=?2 WHERE id=?3",
                    (&east.to_string(), zone, id),
                )
                .unwrap();
        }
        let message = expiry_digest(&app, now).unwrap().unwrap().message;
        assert_eq!(
            message,
            format!("east · {east} 今天到期\nwest · {east} 还剩 {} 天", (east - west).num_days())
        );
    }

    #[test]
    fn business_acknowledgements_are_checked_without_echoing_credentials() {
        for kind in ["wecom", "dingtalk"] {
            assert!(validate_ack(kind, "", &Value::Null, br#"{"errcode":0}"#).is_ok());
            let failure =
                validate_ack(kind, "", &Value::Null, br#"{"errcode":40001,"errmsg":"secret-token"}"#)
                    .unwrap_err();
            assert!(!failure.retry);
            assert!(!failure.reason.contains("secret-token"));
            assert!(validate_ack(kind, "", &Value::Null, b"{}").is_err());
            assert!(validate_ack(kind, "", &Value::Null, br#"{"errcode":45009}"#).unwrap_err().retry);
        }
        assert!(validate_ack("feishu", "", &Value::Null, br#"{"code":0}"#).is_ok());
        assert!(validate_ack("feishu", "", &Value::Null, br#"{"StatusCode":0}"#).is_ok());
        assert!(validate_ack("telegram", "", &Value::Null, br#"{"ok":false}"#).is_err());
        assert!(validate_ack("http", "/result/code", &json!("ok"), br#"{"result":{"code":"ok"}}"#).is_ok());
    }
    #[tokio::test]
    async fn http_200_business_rejection_is_a_failed_delivery() {
        let app = app();
        let router =
            axum::Router::new().route("/", axum::routing::post(|| async { Json(json!({"errcode":40001})) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        app.db.set("notify_webhook_url", &format!("http://{addr}/")).unwrap();
        app.db.set("notify_webhook_kind", "wecom").unwrap();
        send(&app, Note { event: "test".into(), ..Default::default() });
        deliver_due(&app).await.unwrap();
        let history = app.db.notification_history().unwrap();
        assert_eq!(history[0]["status"], "failed");
        assert!(history[0]["last_error"].as_str().unwrap().contains("40001"));
        server.abort();
    }
    #[test]
    fn missing_samples_alert_once_and_recover_only_with_new_observations() {
        let app = app();
        with_channel(&app);
        let now = Utc::now().timestamp();
        let id = node(&app, "missing", true, now);
        connect(&app, id);
        let probe = app
            .db
            .save_ping_task(&crate::db::PingTask {
                id: 0,
                name: "dns".into(),
                target: "a:443".into(),
                interval: 60,
                nodes: vec![id],
            })
            .unwrap();
        let mut watch = Watch::default();
        assert!(sweep(&app, &mut watch, now).unwrap().is_empty());
        assert_eq!(sweep(&app, &mut watch, now + 151).unwrap()[0].event, "probe_missing");
        assert!(sweep(&app, &mut watch, now + 180).unwrap().is_empty());
        app.agents
            .write()
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .pings
            .insert(probe, crate::agent_ws::PingReading::new(5, now + 181));
        assert_eq!(sweep(&app, &mut watch, now + 181).unwrap()[0].event, "probe_sampling_recovery");
    }
}
