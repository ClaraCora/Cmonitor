//! Sessions, the local emergency password, and GitHub single sign-on.
//!
//! GitHub is the primary sign-in path. The local password exists so that a
//! broken OAuth app or an unreachable github.com cannot lock the owner out.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Json;
use chrono::Utc;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tracing::{info, warn};

use crate::App;

pub const COOKIE: &str = "monitor_session";
const STATE_COOKIE: &str = "monitor_oauth_state";
const SESSION_DAYS: i64 = 14;
/// Failed password attempts allowed per address before it is shut out.
const MAX_ATTEMPTS: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(900);

/// How many password checks may run concurrently.
///
/// argon2 is deliberately expensive: one attempt costs 19 MiB and a tenth of a
/// core-second. Unbounded, that cost becomes a lever rather than a defence --
/// the lockout below bounds attempts per address, but nothing bounds the number
/// of addresses, which on IPv6 is a /64 the caller already controls.
///
/// Fixed at one: any limit at or above what the machine can run concurrently is
/// no limit at all. argon2 saturates a core, so a gate of four on a three-core
/// hub never reached four in flight and admitted a flood untouched -- 570 MB
/// against a unit file allowing 256. At one, 633 of 640 attempts are refused.
/// Deriving it from the core count would reopen the hole on smaller machines.
///
/// Refused rather than queued: a queue admits the same flood, merely later. The
/// cost is that two simultaneous sign-ins require one to retry.
const PASSWORD_CHECKS: usize = 1;
static PASSWORD_GATE: Semaphore = Semaphore::const_new(PASSWORD_CHECKS);

pub fn sha256(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

pub fn random_token() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}

pub fn hash_password(password: &str) -> Result<String> {
    let salt =
        SaltString::encode_b64(&rand::random::<[u8; 16]>()).map_err(|e| anyhow::anyhow!("salt: {e}"))?;
    Ok(Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("hash password: {e}"))?
        .to_string())
}

fn verify_password(password: &str, stored: &str) -> bool {
    PasswordHash::new(stored)
        .map(|parsed| Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok())
        .unwrap_or(false)
}

/// Per-address failure counter for the password endpoint.
pub struct Throttle {
    seen: Mutex<HashMap<IpAddr, (u32, Instant)>>,
    sweep: Mutex<Option<Instant>>,
    /// How long a failure is remembered. A field rather than the constant so
    /// tests can observe a lockout expire without sleeping for 15 minutes.
    window: Duration,
}

impl Default for Throttle {
    fn default() -> Self {
        Self { seen: Mutex::default(), sweep: Mutex::default(), window: LOCKOUT }
    }
}

impl Throttle {
    pub(crate) fn locked(&self, ip: IpAddr) -> bool {
        let mut map = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        self.sweep_expired(&mut map);
        match map.get(&ip) {
            Some((n, since)) if since.elapsed() < self.window => *n >= MAX_ATTEMPTS,
            Some(_) => {
                map.remove(&ip);
                false
            }
            None => map.len() >= 4096,
        }
    }

    fn sweep_expired(&self, map: &mut HashMap<IpAddr, (u32, Instant)>) {
        let mut last = self.sweep.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_none_or(|t| t.elapsed() >= self.window.min(Duration::from_secs(30))) {
            map.retain(|_, (_, since)| since.elapsed() < self.window);
            *last = Some(Instant::now());
        }
    }

    pub(crate) fn record_failure(&self, ip: IpAddr) {
        let mut map = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        // Addresses past their window are dropped here rather than allowed to
        // accumulate, which also restarts the count for a returning address.
        self.sweep_expired(&mut map);
        if let Some((count, start)) = map.get_mut(&ip) {
            if start.elapsed() >= self.window {
                *start = Instant::now();
                *count = 0;
            }
            *count = count.saturating_add(1);
        } else if map.len() < 4096 {
            map.insert(ip, (1, Instant::now()));
        }
    }

    pub(crate) fn clear(&self, ip: IpAddr) {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).remove(&ip);
    }
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|part| part.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_owned())
}

/// True when the request carries a live session cookie.
pub fn authed(app: &App, headers: &HeaderMap) -> bool {
    cookie_value(headers, COOKIE).is_some_and(|token| app.db.session_valid(&sha256(&token)))
}

fn set_cookie(name: &str, value: &str, max_age: i64, secure: bool) -> String {
    let mut cookie = format!("{name}={value}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age}");
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Digest of the caller's own session, so a session list can mark it.
pub fn current_session(headers: &HeaderMap) -> Option<String> {
    cookie_value(headers, COOKIE).map(|token| sha256(&token))
}

/// When a session with this expiry was issued. `issue_session` sets the expiry
/// to the issue time plus `SESSION_DAYS`, so this is exact rather than an
/// estimate; the two move together.
pub fn issued_at(expires_at: i64) -> i64 {
    expires_at - SESSION_DAYS * 86_400
}

/// The request's headers decide the Secure flag when the hub has no `--site`;
/// see `App::secure_cookies`.
pub fn issue_session(app: &App, headers: &HeaderMap) -> Result<String> {
    let token = random_token();
    app.db.create_session(&sha256(&token), Utc::now().timestamp() + SESSION_DAYS * 86_400)?;
    Ok(set_cookie(COOKIE, &token, SESSION_DAYS * 86_400, app.secure_cookies(headers)))
}

pub fn session_expiry() -> i64 {
    Utc::now().timestamp() + SESSION_DAYS * 86_400
}

pub fn session_cookie(app: &App, headers: &HeaderMap, token: &str) -> String {
    set_cookie(COOKIE, token, SESSION_DAYS * 86_400, app.secure_cookies(headers))
}

/// WebSocket handshakes always carry Origin. Cookie-authenticated writes also
/// accept a same-origin Fetch Metadata header, which browsers cannot forge.
/// A configured public site is authoritative, never an arbitrary client Host.
pub fn same_origin(app: &App, headers: &HeaderMap, websocket: bool) -> bool {
    let expected = if app.site.is_empty() {
        let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else { return false };
        let scheme = if app.secure_cookies(headers) { "https" } else { "http" };
        format!("{scheme}://{host}")
    } else {
        app.site.clone()
    };
    let Ok(expected) = reqwest::Url::parse(&expected) else { return false };
    match headers.get(header::ORIGIN).and_then(|h| h.to_str().ok()) {
        Some(origin) => reqwest::Url::parse(origin).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
                && url.origin() == expected.origin()
        }),
        None => !websocket && headers.get("sec-fetch-site").is_some_and(|v| v == "same-origin"),
    }
}

pub async fn browser_guard(
    State(app): State<crate::Shared>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let path = request.uri().path();
    let writes = !matches!(
        *request.method(),
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    );
    // Agent registration uses a Bearer credential, never a browser cookie.
    let api = path.starts_with("/api/");
    let mut response = if writes
        && path.starts_with("/api/")
        && path != "/api/agent/register"
        && path != "/api/agent/upgrade"
        && !crate::pairing::redeem_path(path)
        && !same_origin(&app, request.headers(), false)
    {
        (StatusCode::FORBIDDEN, "请求来源不匹配，请从 Hub 后台重试").into_response()
    } else {
        next.run(request).await
    };
    // The same API URL may include node credentials for a signed-in operator.
    if api {
        response.headers_mut().insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
    }
    response.headers_mut().insert("x-content-type-options", "nosniff".parse().unwrap());
    response.headers_mut().insert("x-frame-options", "SAMEORIGIN".parse().unwrap());
    response
}

#[derive(Deserialize)]
pub struct LoginBody {
    password: String,
}

pub async fn login(
    State(app): State<crate::Shared>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Response {
    let config = match app.db.auth_config(&app.site) {
        Ok(config) => config,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if !config.password_enabled {
        return (StatusCode::FORBIDDEN, "应急密码登录已关闭，请使用 GitHub 登录").into_response();
    }
    let ip = client_ip(&headers, peer.ip());
    if app.throttle.locked(ip) {
        return (StatusCode::TOO_MANY_REQUESTS, "too many attempts, try again later").into_response();
    }
    // Held across the check below, which is its purpose.
    let Ok(_permit) = PASSWORD_GATE.try_acquire() else {
        return (StatusCode::TOO_MANY_REQUESTS, "too many attempts, try again later").into_response();
    };
    let Some(stored) = config.password_hash else {
        return (StatusCode::FORBIDDEN, "password login is disabled").into_response();
    };
    if !verify_password(&body.password, &stored) {
        app.throttle.record_failure(ip);
        return (StatusCode::UNAUTHORIZED, "invalid password").into_response();
    }
    app.throttle.clear(ip);
    let token = random_token();
    match app.db.password_session(&sha256(&token), session_expiry(), &stored) {
        Ok(()) => {
            crate::notify::signed_in(&app, "应急密码", ip);
            with_cookies(Json(serde_json::json!({"ok": true})), [session_cookie(&app, &headers, &token)])
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

pub async fn logout(State(app): State<crate::Shared>, headers: HeaderMap) -> Response {
    if let Some(token) = cookie_value(&headers, COOKIE) {
        if let Err(e) = app.db.drop_session(&sha256(&token)) {
            tracing::warn!("session revocation failed: {e:#}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "退出失败，请重试").into_response();
        }
    }
    app.terminals.revoke_invalid(&app.db);
    with_cookies(
        Json(serde_json::json!({"ok": true})),
        [set_cookie(COOKIE, "", 0, app.secure_cookies(&headers))],
    )
}

/// Step one of the OAuth exchange: issue a state nonce and redirect the browser
/// to GitHub. The nonce returns in step two and must match.
pub async fn github_start(State(app): State<crate::Shared>, headers: HeaderMap) -> Response {
    let Ok(config) = app.db.auth_config(&app.site) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if !config.github_ready() {
        return (StatusCode::PRECONDITION_FAILED, "GitHub sign-in is not configured").into_response();
    }
    let client_id = urlencode(&config.github_id);
    let state = format!("{}.{}", random_token(), config.stamp);
    let url = format!(
        "https://github.com/login/oauth/authorize?client_id={client_id}&scope=read:user&state={state}"
    );
    with_cookies(Redirect::to(&url), [set_cookie(STATE_COOKIE, &state, 600, app.secure_cookies(&headers))])
}

/// Every field is optional. With required fields axum would reject a malformed
/// callback before the handler runs, returning a bare 400 and logging nothing;
/// GitHub also reports a refusal with `error` and no `code`.
#[derive(Deserialize, Default)]
pub struct Callback {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

pub async fn github_callback(
    State(app): State<crate::Shared>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<Callback>,
) -> Response {
    // GitHub reports a refusal in the query string rather than the body.
    if let Some(error) = &query.error {
        let reason = query.error_description.as_deref().unwrap_or(error);
        return sign_in_failed(&app, &headers, &format!("GitHub returned {error}: {reason}"));
    }
    // Reject a callback the browser did not initiate.
    let state = query.state.as_deref().unwrap_or_default();
    if state.is_empty() || cookie_value(&headers, STATE_COOKIE).as_deref() != Some(state) {
        return sign_in_failed(
            &app,
            &headers,
            "state mismatch or missing; start again from the sign-in page",
        );
    }
    let Some(code) = query.code.as_deref().filter(|c| !c.is_empty()) else {
        return sign_in_failed(&app, &headers, "GitHub sent no authorization code");
    };
    let config = match app.db.auth_config(&app.site) {
        Ok(config) if state.rsplit_once('.').is_some_and(|(_, stamp)| stamp == config.stamp) => config,
        _ => return sign_in_failed(&app, &headers, "GitHub 配置已变更，请重新发起登录"),
    };
    let user = match github_login(&app, code, &config).await {
        Ok(user) => user,
        Err(e) => return sign_in_failed(&app, &headers, &e.to_string()),
    };
    let token = random_token();
    if let Err(e) = app.db.github_session(&sha256(&token), session_expiry(), &user, &config.stamp, &app.site)
    {
        return sign_in_failed(&app, &headers, &e.to_string());
    }
    let session = session_cookie(&app, &headers, &token);
    crate::notify::signed_in(&app, &format!("GitHub {user}"), client_ip(&headers, peer.ip()));
    with_cookies(Redirect::to("/admin"), [clear_state(&app, &headers), session])
}

/// Redirects the browser back to the sign-in page with the reason, rather than
/// leaving a bare 401 at a callback URL offering no way forward.
fn sign_in_failed(app: &App, headers: &HeaderMap, reason: &str) -> Response {
    // A rejected sign-in must leave a server-side record; the browser sees only
    // the redirect.
    warn!("GitHub sign-in rejected: {reason}");
    let target = format!("/admin?login_error={}", urlencode(reason));
    with_cookies(Redirect::to(&target), [clear_state(app, headers), String::new()])
}

fn clear_state(app: &App, headers: &HeaderMap) -> String {
    set_cookie(STATE_COOKIE, "", 0, app.secure_cookies(headers))
}

/// Attaches several `Set-Cookie` headers to one response. An array of header
/// tuples is unsuitable: axum applies those with `HeaderMap::insert`, so a
/// second `Set-Cookie` replaces the first. Empty entries are skipped.
pub fn with_cookies<const N: usize>(response: impl IntoResponse, cookies: [String; N]) -> Response {
    let mut response = response.into_response();
    for cookie in cookies {
        if cookie.is_empty() {
            continue;
        }
        match cookie.parse() {
            Ok(value) => {
                response.headers_mut().append(header::SET_COOKIE, value);
            }
            Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "bad cookie").into_response(),
        }
    }
    response
}

/// Percent-encodes everything outside the unreserved set, sufficient for
/// placing an arbitrary message in a query string.
fn urlencode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Exchanges the code for a token and checks the login against the allow list,
/// returning the accepted login.
async fn github_login(app: &App, code: &str, config: &crate::security::AuthConfig) -> Result<String> {
    let (id, secret) = (&config.github_id, &config.github_secret);
    let allowed = &config.github_users;
    if allowed.is_empty() {
        // Without an allow list, any GitHub account could sign in.
        bail!("no allowed GitHub users configured");
    }

    #[derive(Deserialize)]
    struct TokenResponse {
        access_token: Option<String>,
        error_description: Option<String>,
    }
    let token: TokenResponse = app
        .http
        .post("https://github.com/login/oauth/access_token")
        .header(header::ACCEPT, "application/json")
        .json(&serde_json::json!({"client_id": id, "client_secret": secret, "code": code}))
        .send()
        .await
        .context("token request")?
        .json()
        .await
        .context("token response")?;
    let Some(access) = token.access_token else {
        bail!("{}", token.error_description.unwrap_or_else(|| "no access token".into()));
    };

    #[derive(Deserialize)]
    struct GithubUser {
        login: String,
    }
    let response = app
        .http
        .get("https://api.github.com/user")
        .header(header::AUTHORIZATION, format!("Bearer {access}"))
        .header(header::USER_AGENT, "monitor-hub")
        .send()
        .await
        .context("user request")?;
    let status = response.status();
    let body = response.text().await.context("user response")?;
    // Decoding an error page into GithubUser would report "missing field login"
    // instead of GitHub's actual message.
    let user: GithubUser = serde_json::from_str(&body).with_context(|| {
        format!("user response ({status}): {}", body.chars().take(200).collect::<String>())
    })?;

    if !allowed.contains(&user.login.to_lowercase()) {
        // The list stays in the log and out of the reason, which travels back in
        // a query string: any GitHub account can reach that page, and a reason
        // carrying the allow list would disclose the accounts worth phishing.
        warn!("GitHub user {} is not on the allowed list {allowed:?}", user.login);
        bail!("GitHub user {} is not on the allowed list", user.login);
    }
    info!("GitHub sign-in accepted for {}", user.login);
    Ok(user.login)
}

/// Peer address, or the last hop in X-Forwarded-For when the request arrived
/// through a local reverse proxy. Used for throttling and for the address shown
/// beside a node, never for authorization.
///
/// The header is honoured only when the peer is itself local. Otherwise a
/// caller could mint a fresh identity per request, bypassing the lockout and
/// growing the throttle map without bound.
///
/// The last value is taken, not the first. Both documented proxies append
/// rather than replace -- nginx's `$proxy_add_x_forwarded_for`, caddy's
/// `reverse_proxy` default -- so a caller supplying its own `X-Forwarded-For`
/// leaves that value at the head while the address the proxy observed lands at
/// the tail. Reading the head would return control of the lockout to the
/// caller: rotating the header makes every attempt a fresh address, and writing
/// the operator's address locks them out of the sign-in page.
///
/// A second trusted proxy in front of the local one places its own address at
/// the tail instead. No single value in this header identifies the client, so
/// such a deployment must have its edge write the client address.
///
/// Both addresses are canonicalized: the default dual-stack `[::]` listener
/// reports IPv4 peers, 127.0.0.1 included, as `::ffff:a.b.c.d`, which no IPv6
/// range below recognizes as local.
pub fn client_ip(headers: &HeaderMap, peer: IpAddr) -> IpAddr {
    let peer = peer.to_canonical();
    if !behind_local_proxy(peer) {
        return peer;
    }
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit(',').next())
        .and_then(|v| v.trim().parse::<IpAddr>().ok())
        .map_or(peer, |ip| ip.to_canonical())
}

/// Loopback or a private network, where a reverse proxy resides.
pub(crate) fn behind_local_proxy(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        // Unique-local (fc00::/7) and link-local (fe80::/10); the stable
        // standard library provides no predicate for either.
        IpAddr::V6(v6) => {
            let head = v6.segments()[0];
            v6.is_loopback() || head & 0xfe00 == 0xfc00 || head & 0xffc0 == 0xfe80
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn api_responses_and_rejected_writes_are_never_shared_cache_entries() {
        let app = std::sync::Arc::new(App::for_test(crate::db::Db::open(":memory:").unwrap()));
        let router = axum::Router::new()
            .route("/api/private", axum::routing::get(|| async { "credential" }).post(|| async { "ok" }))
            .route("/asset.js", axum::routing::get(|| async { "script" }))
            .layer(axum::middleware::from_fn_with_state(app, browser_guard));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = reqwest::Client::new();
        for cookie in ["", "monitor_session=example"] {
            let response =
                client.get(format!("{url}/api/private")).header(header::COOKIE, cookie).send().await.unwrap();
            assert_eq!(response.headers()[header::CACHE_CONTROL], "private, no-store");
            assert_eq!(response.headers()["x-content-type-options"], "nosniff");
            assert_eq!(response.headers()["x-frame-options"], "SAMEORIGIN");
        }
        let response = client
            .post(format!("{url}/api/private"))
            .header(header::ORIGIN, "https://evil.test")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "private, no-store");
        assert!(!client
            .get(format!("{url}/asset.js"))
            .send()
            .await
            .unwrap()
            .headers()
            .contains_key(header::CACHE_CONTROL));
        server.abort();
    }

    #[test]
    fn browser_origins_are_exact_and_a_missing_websocket_origin_is_refused() {
        let mut app = App::for_test(crate::db::Db::open(":memory:").unwrap());
        app.site = "https://hub.example.com".into();
        for origin in [
            "https://evil.example.com",
            "https://hub.example.com.evil.test",
            "http://hub.example.com",
            "https://hub.example.com:8443",
            "null",
        ] {
            let headers = HeaderMap::from_iter([(header::ORIGIN, origin.parse().unwrap())]);
            assert!(!same_origin(&app, &headers, true), "{origin}");
            assert!(!same_origin(&app, &headers, false), "{origin}");
        }
        let mut headers = HeaderMap::new();
        assert!(!same_origin(&app, &headers, true));
        headers.insert("sec-fetch-site", "same-origin".parse().unwrap());
        assert!(same_origin(&app, &headers, false));
        assert!(!same_origin(&app, &headers, true));
        headers.insert(header::ORIGIN, "https://hub.example.com".parse().unwrap());
        headers.insert(header::HOST, "127.0.0.1:28080".parse().unwrap());
        assert!(same_origin(&app, &headers, true), "the public site survives a local reverse proxy");
    }

    #[test]
    fn a_password_round_trips_fails_closed_and_never_repeats_a_salt() {
        let hash = hash_password("correct horse battery staple").unwrap();
        assert!(verify_password("correct horse battery staple", &hash));
        assert!(!verify_password("Correct horse battery staple", &hash));
        assert!(!verify_password("", &hash));
        // A corrupt or empty stored hash must fail closed.
        assert!(!verify_password("anything", "not-a-hash"));
        assert!(!verify_password("anything", ""));
        // The salt is per hash, so cracking one row does not reveal every other
        // row sharing that password.
        assert_ne!(hash_password("same").unwrap(), hash_password("same").unwrap());
    }

    /// One address through the full lockout lifecycle: attempts up to the limit
    /// are allowed, the next locks the address out, the window expires on its
    /// own, and a success clears it early. The window is shortened so expiry is
    /// reachable within the test.
    #[test]
    fn a_lockout_lands_expires_on_its_own_and_clears_on_success() {
        let window = Duration::from_millis(60);
        let t = Throttle { window, ..Default::default() };
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        let other: IpAddr = "203.0.113.8".parse().unwrap();
        let stale: IpAddr = "203.0.113.9".parse().unwrap();
        let held = || t.seen.lock().unwrap().len();

        t.record_failure(stale);
        for _ in 0..MAX_ATTEMPTS {
            assert!(!t.locked(ip), "attempts up to the limit are still allowed");
            t.record_failure(ip);
        }
        assert!(t.locked(ip), "the attempt past the limit is shut out");
        assert!(!t.locked(other), "the lockout must not spread to other addresses");

        // A lockout is a delay rather than a ban: the address is readmitted
        // automatically.
        std::thread::sleep(window * 2);
        assert!(!t.locked(ip), "an expired lockout must lift on its own");

        // `stale` is never queried, so only the sweep on entry can remove it.
        // Without it the map grows by one entry per address presented, for the
        // life of the process.
        assert_eq!(held(), 0, "the sweep releases expired addresses");
        t.record_failure(other);
        assert_eq!(held(), 1, "the stale address is swept, not carried");

        // A correct password clears the count, so two typos do not make the next
        // mistake a lockout.
        t.clear(other);
        assert_eq!(held(), 0);
    }

    /// The gate must refuse rather than queue: a queue admits the same flood,
    /// and each attempt that lands costs 19 MiB which remains in a thread's
    /// arena for the life of the process.
    #[test]
    fn the_password_gate_refuses_a_flood_rather_than_queueing_it() {
        let held: Vec<_> =
            (0..PASSWORD_CHECKS).map(|_| PASSWORD_GATE.try_acquire().expect("up to the limit")).collect();
        assert!(PASSWORD_GATE.try_acquire().is_err(), "the attempt past the limit must be refused");
        drop(held);
        assert!(PASSWORD_GATE.try_acquire().is_ok(), "permits come back when the checks finish");
    }

    /// Both ends of the same redirect: every form GitHub can send must parse,
    /// or it never reaches the handler and can be neither logged nor explained,
    /// and the reason sent back must survive its query string.
    #[test]
    fn every_callback_shape_parses_and_a_failure_reason_survives_the_round_trip() {
        let parse = |q: &str| serde_urlencoded::from_str::<Callback>(q);

        let ok = parse("code=abc&state=xyz").expect("the happy path");
        assert_eq!(ok.code.as_deref(), Some("abc"));
        assert_eq!(ok.state.as_deref(), Some("xyz"));

        // GitHub reports a refusal with no code.
        let denied = parse("error=access_denied&error_description=the+user+said+no&state=xyz")
            .expect("a refusal must parse, not 400");
        assert_eq!(denied.error.as_deref(), Some("access_denied"));
        assert_eq!(denied.error_description.as_deref(), Some("the user said no"));
        assert!(denied.code.is_none());

        // Truncated or empty callbacks must still reach the handler.
        assert!(parse("state=xyz").is_ok());
        assert!(parse("").is_ok());

        // Anything that would escape the query string must be encoded, or the
        // reason arrives truncated at the first stray separator.
        assert_eq!(urlencode("a&b=c#d"), "a%26b%3Dc%23d");
        assert_eq!(urlencode("用户"), "%E7%94%A8%E6%88%B7");
        let reason = "no allowed GitHub users configured (a&b=c)";
        let back = parse(&format!("error={}", urlencode(reason))).expect("a reason must parse");
        assert_eq!(back.error.as_deref(), Some(reason), "the whole reason comes back");
    }

    /// A session cookie's round trip: the flags it is issued with, sharing a
    /// response with a second cookie, and being extracted from the single header
    /// the browser returns them in.
    #[test]
    fn a_session_cookie_goes_out_locked_down_alongside_others_and_parses_back() {
        let session = set_cookie(COOKIE, "abc123", 3_600, true);
        assert!(session.contains("HttpOnly") && session.contains("SameSite=Lax"));
        assert!(session.contains("Secure"));
        assert!(!set_cookie(COOKIE, "abc123", 3_600, false).contains("Secure"));

        // axum applies an array of header tuples with insert(), keeping only the
        // last Set-Cookie; this helper appends instead.
        let response = with_cookies(StatusCode::OK, [session, set_cookie(STATE_COOKIE, "s", 0, true)]);
        let set: Vec<_> = response.headers().get_all(header::SET_COOKIE).iter().collect();
        assert_eq!(set.len(), 2, "both cookies must reach the browser");
        // Empty entries are skipped rather than emitting a blank header.
        let response = with_cookies(StatusCode::OK, ["a=1".to_owned(), String::new()]);
        assert_eq!(response.headers().get_all(header::SET_COOKIE).iter().count(), 1);

        // And back: the browser returns them all in a single header.
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, "other=1; monitor_session=abc123; x=2".parse().unwrap());
        assert_eq!(cookie_value(&h, COOKIE).as_deref(), Some("abc123"));
        assert_eq!(cookie_value(&h, "missing"), None);
        assert_eq!(cookie_value(&HeaderMap::new(), COOKIE), None);
    }

    #[test]
    fn forwarded_header_is_trusted_only_behind_a_local_proxy() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let xff = |v: &str| {
            let mut h = HeaderMap::new();
            h.insert("x-forwarded-for", v.parse().unwrap());
            h
        };

        // Nothing arrived with the request: the proxy appended the single
        // address it observed, which is the entire header.
        assert_eq!(client_ip(&xff("198.51.100.9"), ip("127.0.0.1")).to_string(), "198.51.100.9");

        // The caller supplied a header of its own. Both documented proxies
        // append, so the fabricated value sits at the head and the proxy's
        // observation at the tail; reading the head would let a caller choose its
        // own throttle bucket each request, or claim the operator's address.
        let forged = xff("10.0.0.2, 198.51.100.9");
        for peer in ["127.0.0.1", "10.0.0.1", "::1", "fd00::1"] {
            assert_eq!(client_ip(&forged, ip(peer)).to_string(), "198.51.100.9", "{peer}");
        }

        // A dual-stack `[::]` listener reports an IPv4 proxy as `::ffff:a.b.c.d`,
        // which is the same local peer.
        assert_eq!(client_ip(&forged, ip("::ffff:172.18.0.4")).to_string(), "198.51.100.9");
        assert_eq!(client_ip(&HeaderMap::new(), ip("::ffff:203.0.113.5")), ip("203.0.113.5"));

        // Directly from the internet the entire header is caller-supplied, and
        // honouring any part of it bypasses the lockout.
        assert_eq!(client_ip(&forged, ip("203.0.113.5")), ip("203.0.113.5"));
        assert_eq!(client_ip(&forged, ip("2001:db8::5")), ip("2001:db8::5"));
        // No header at all: the peer address is used.
        assert_eq!(client_ip(&HeaderMap::new(), ip("10.0.0.1")), ip("10.0.0.1"));
    }
}
