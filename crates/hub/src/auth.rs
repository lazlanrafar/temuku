//! Passwords, sessions, TOTP, links and the attempt limiter.
use crate::{
    api::{with_body, ApiError, Body},
    audit, connections, notify, now, users, vault, App, Shared,
};
use argon2::{password_hash::SaltString, Algorithm, Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier, Version};
use axum::{
    extract::{ConnectInfo, Request, State},
    http::{header, request::Parts, Extensions, HeaderMap, StatusCode},
    middleware::Next,
    response::{AppendHeaders, IntoResponse, Response},
    Extension, Json,
};
use hmac::{Hmac, Mac};
use rusqlite::{params, types::Value as Sql, Connection, OptionalExtension};
use serde::Deserialize;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};
use tokio::{
    sync::{Semaphore, SemaphorePermit},
    time::timeout,
};

const SESSION_SECS: i64 = 30 * crate::db::DAY;
const DEVICE_SECS: i64 = 365 * crate::db::DAY;
pub const MIN_PASSWORD: usize = 10;

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("the system has no random source");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256(s: &str) -> [u8; 32] {
    Sha256::digest(s.as_bytes()).into()
}

/// What a password hash costs: 19 MB and 2 passes, what OWASP recommends for argon2id. The hub itself uses 10 MB, and more
/// here would be memory that anybody can make it take. Old hashes carry their own cost: whoever raises this also has to
/// hash a password again when its user logs in, and to change NO_PASSWORD.
const COST: Params = match Params::new(19 * 1024, 2, 1, None) {
    Ok(cost) => cost,
    Err(_) => panic!("these are valid"),
};

fn argon2() -> Argon2<'static> {
    Argon2::new(Algorithm::Argon2id, Version::V0x13, COST)
}

pub fn hash_password(password: &str) -> Result<String, ApiError> {
    if password.chars().count() < MIN_PASSWORD {
        return Err(ApiError::bad("weak_password", "Use a password of at least 10 characters."));
    }
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).expect("the system has no random source");
    SaltString::encode_b64(&salt)
        .and_then(|salt| argon2().hash_password(password.as_bytes(), &salt).map(|h| h.to_string()))
        .map_err(|e| ApiError::internal("hash password", e))
}

// ---- attempt limiter

const WINDOW: i64 = 15 * 60;
/// Per address, or per browser that logged in before.
const PER_IP: usize = 10;
const GLOBAL: usize = 100;
/// Wrong codes of the second step from browsers that are not known, whatever their address: more only helps somebody who
/// found out the password.
const MAX_CODES: usize = 5;
/// So many of them are no slip any more: the owner hears of it.
const TELL_AT: usize = 3;
/// Addresses and browsers with failures that the hub remembers, below 1 MB.
const MAX_WHO: usize = 4096;
/// A check that cannot begin by then is refused: whoever waits longer has left.
/// A debug build takes about 20 times as long for each.
const WAIT: Duration = Duration::from_secs(if cfg!(test) { 300 } else { 10 });

/// Whose failures are counted. A browser has its own count for the user it logged in as before, so strangers
/// cannot lock that user out, not even from behind a shared address such as a CDN edge.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Who {
    Ip(IpAddr),
    Device(String),
}

/// Counts the failed attempts of the last 15 minutes. The global cap covers unknown browsers only. It leaves out checks
/// that a guessed password cannot pass (a passkey, or an account with two-step login), so a flood of guesses never locks
/// those out. Restarting the hub clears the counts.
#[derive(Default)]
pub struct Limiter {
    /// When the attempts under the global cap failed.
    total: Vec<i64>,
    /// When those of one address or browser did.
    failed: HashMap<Who, Vec<i64>>,
    /// By password hash, so that a new password starts with none and a stranger cannot use up the count of the owner any
    /// more. Apart from those above, which many addresses can push out. Only a right password makes an entry.
    codes: HashMap<String, Codes>,
    /// Checks in the queue per user. Right ones are not counted above, and each login makes a new browser.
    waiting: HashMap<Queue, u32>,
}

/// When wrong codes came, and when the owner was told.
#[derive(Default)]
struct Codes {
    wrong: Vec<i64>,
    told: Vec<i64>,
}

const MAX_WAITING: u32 = 5;
/// Of the 4 that a server shows at once, so that admins always get one.
const MAX_AGENT_LOGS: u32 = 2;

/// Who shares the places of held requests. Agents have their own, so that they cannot take those of others.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum Queue {
    User(String),
    /// Waits for a deploy of one app.
    Ci(String),
    Agents(String),
    /// Log windows of one server.
    AgentLogs(String),
}

/// Leaves only the attempts of the last 15 minutes, and none from a clock that was ahead. Returns how many that are.
fn recent(times: &mut Vec<i64>, now: i64) -> usize {
    times.retain(|t| (now - WINDOW + 1..=now).contains(t));
    times.len()
}

impl Limiter {
    /// Counts the attempt before it runs, so parallel guesses cannot pass the limit.
    fn take(&mut self, who: &Who, now: i64, capped: bool) -> Result<(), ApiError> {
        let capped = capped && matches!(who, Who::Ip(_));
        let own = self.failed.get_mut(who).map_or(0, |times| recent(times, now));
        if (capped && recent(&mut self.total, now) >= GLOBAL) || own >= PER_IP {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_attempts",
                "Too many failed attempts. Wait 15 minutes, then try again.",
            ));
        }
        if capped {
            self.total.push(now);
        }
        if self.failed.len() >= MAX_WHO && !self.failed.contains_key(who) {
            self.failed.retain(|_, times| recent(times, now) > 0);
            if self.failed.len() >= MAX_WHO {
                // The one that has been quiet for the longest time.
                let quiet = self.failed.iter().min_by_key(|(_, times)| times.last().copied()).map(|(who, _)| who.clone());
                quiet.and_then(|who| self.failed.remove(&who));
            }
        }
        self.failed.entry(who.clone()).or_default().push(now);
        Ok(())
    }

    /// Takes back an attempt that `take` counted at `at` and that did not fail.
    fn refund(&mut self, who: &Who, at: i64, capped: bool) {
        let forget = |times: &mut Vec<i64>| {
            if let Some(n) = times.iter().rposition(|t| *t == at) {
                times.remove(n);
            }
        };
        if capped && matches!(who, Who::Ip(_)) {
            forget(&mut self.total);
        }
        if let Some(times) = self.failed.get_mut(who) {
            forget(times);
            if times.is_empty() {
                self.failed.remove(who);
            }
        }
    }

    /// Refuses a code for this password before it is looked at, so the answer does not tell whether it is right.
    fn may_try_code(&mut self, hash: &str, now: i64) -> Result<(), ApiError> {
        self.codes.retain(|_, c| recent(&mut c.wrong, now) + recent(&mut c.told, now) > 0);
        if self.codes.get(hash).is_some_and(|c| c.wrong.len() >= MAX_CODES) {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_codes",
                "Too many wrong codes for this account. Use a passkey or a browser that you logged in with before, or wait 15 minutes.",
            ));
        }
        Ok(())
    }

    /// Counts a wrong code. True when the owner should hear of it, once in 15 minutes.
    fn wrong_code(&mut self, hash: &str, now: i64) -> bool {
        let codes = self.codes.entry(hash.into()).or_default();
        codes.wrong.push(now);
        let tell = codes.wrong.len() >= TELL_AT && codes.told.is_empty();
        if tell {
            codes.told.push(now);
        }
        tell
    }
}

/// A place in one queue. Dropping it frees the place, also when the browser hangs up.
pub struct Place<'a>(&'a App, Queue);

impl<'a> Place<'a> {
    pub fn take(app: &'a App, queue: Queue) -> Result<Self, ApiError> {
        let mut limiter = crate::lock(&app.limiter);
        let waiting = limiter.waiting.entry(queue.clone()).or_default();
        if *waiting >= if matches!(queue, Queue::AgentLogs(_)) { MAX_AGENT_LOGS } else { MAX_WAITING } {
            return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy", "Too many requests at once. Try again in a moment."));
        }
        *waiting += 1;
        Ok(Self(app, queue))
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        let waiting = &mut crate::lock(&self.0.limiter).waiting;
        if let Some(n) = waiting.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                waiting.remove(&self.1);
            }
        }
    }
}

/// Signed with the stored password hash, so it needs no table and a new password voids it.
fn sign_device(password_hash: &str, id: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(password_hash.as_bytes()).expect("HMAC takes any key length");
    mac.update(b"temuku device ");
    mac.update(id.as_bytes());
    let sig: String = mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect();
    format!("{id}.{sig}")
}

/// The id in the request's device cookie, when this hub signed it for this account. It opens nothing by itself.
/// A cookie of somebody else does not count: every login makes a new one, so its owner could guess without a limit.
fn known_device(app: &App, account: &Account, headers: &HeaderMap) -> Option<String> {
    let value = cookie(app, headers, "temuku_device")?;
    let id = value.split('.').next()?;
    (sha256(&sign_device(account.password_hash.as_deref()?, id)) == sha256(value)).then(|| id.to_owned())
}

/// The address of a browser that the user of this account did not log in with before. None for one that is known.
fn stranger(app: &App, parts: &Parts, account: &Account) -> Option<IpAddr> {
    known_device(app, account, &parts.headers).is_none().then(|| caller_ip(app, &parts.headers, &parts.extensions))
}

/// The address attempts are counted under. X-Forwarded-For is read only when a reverse proxy is declared and the direct
/// peer has a private or loopback address, and only its last entry, the one that proxy added: everything before it comes
/// from the client and can be forged. The address of the peer alone would not do: a hub published without a proxy sees
/// Docker's gateway there.
fn client_ip(behind_proxy: bool, peer: Option<IpAddr>, headers: &HeaderMap) -> IpAddr {
    let peer = peer.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)).to_canonical();
    let proxied = behind_proxy
        && match peer {
            IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
            IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
        };
    let last_hop = headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit(',').next())
        .and_then(|v| v.trim().parse::<IpAddr>().ok())
        .map(|ip| ip.to_canonical());
    network(last_hop.filter(|_| proxied).unwrap_or(peer))
}

/// One IPv6 customer holds a whole /64, and computers there change the rest all the time.
pub fn network(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(ip) => IpAddr::V6(Ipv6Addr::from(u128::from(ip) >> 64 << 64)),
        ip => ip,
    }
}

pub fn caller_ip(app: &App, headers: &HeaderMap, extensions: &Extensions) -> IpAddr {
    client_ip(app.config.behind_proxy, extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip()), headers)
}

/// Waits for the turn to hash a password.
async fn turn(queue: &Semaphore) -> Result<SemaphorePermit<'_>, ApiError> {
    let busy = |_| ApiError::new(StatusCode::TOO_MANY_REQUESTS, "busy", "Too many logins at once. Try again in a moment, or use a passkey.");
    timeout(WAIT, queue.acquire()).await.map_err(busy)?.map_err(|e| ApiError::internal("hashing queue", e))
}

/// Runs one password or code check: counted against the limits, and in turn for its cost. `account` is the one the check
/// is about, if there is one. `passkey` says that a signature is checked, not a password: that costs nothing, so it never
/// waits.
pub async fn attempt<T: Send + 'static>(
    app: &Shared,
    parts: &Parts,
    account: Option<&Account>,
    passkey: bool,
    f: impl FnOnce(&App) -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    let device = account.and_then(|account| known_device(app, account, &parts.headers));
    let from = caller_ip(app, &parts.headers, &parts.extensions);
    let logged_in = parts.extensions.get::<User>().is_some();
    // A browser the user logged in with, or is logged in with now. Strangers could fill the places of others.
    let known = device.is_some() || logged_in;
    let _place = account.filter(|_| known).map(|account| Place::take(app, Queue::User(account.id.clone()))).transpose()?;
    let who = device.map_or_else(|| Who::Ip(from), Who::Device);
    let capped = !account.is_some_and(|a| passkey || a.totp_secret.is_some());
    let now = app.now();
    crate::lock(&app.limiter).take(&who, now, capped)?;
    let run = async {
        let _turn = if passkey { None } else { Some(turn(if known { &app.hashing } else { &app.hashing_strangers }).await?) };
        app.blocking(f).await
    };
    let result = run.await;
    if !matches!(&result, Err(e) if e.counts_as_failed_attempt()) {
        crate::lock(&app.limiter).refund(&who, now, capped);
    } else if !logged_in {
        // Its own failure is in the log of the hub and must not change the answer.
        let _ = app.blocking(move |app| audit::login_failed(app, from)).await;
    }
    result
}

// ---- TOTP, RFC 6238: SHA-1, 30 seconds, 6 digits

fn totp(secret: &[u8], step: i64) -> String {
    let mut mac = Hmac::<Sha1>::new_from_slice(secret).expect("HMAC takes any key length");
    mac.update(&step.to_be_bytes());
    let h = mac.finalize().into_bytes();
    let at = (h[19] & 15) as usize;
    let n = u32::from_be_bytes([h[at] & 127, h[at + 1], h[at + 2], h[at + 3]]);
    format!("{:06}", n % 1_000_000)
}

/// Accepts one step of clock skew. A step at or before `last_step` was already used.
fn check_code(secret: &[u8], code: &str, last_step: i64, now: i64) -> Result<i64, ApiError> {
    let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    let step = now / 30;
    (step - 1..=step + 1)
        // Hashed first, so the time does not tell how much of the code is right.
        .find(|s| *s > last_step && sha256(&totp(secret, *s)) == sha256(&code))
        .ok_or_else(|| ApiError::unauthorized("invalid_code", "The code is wrong or was already used. Enter the next code from your app."))
}

fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let bits: String = bytes.iter().map(|b| format!("{b:08b}")).collect();
    bits.as_bytes()
        .chunks(5)
        .map(|c| {
            let n = c.iter().fold(0, |n, b| n << 1 | (b - b'0') as usize) << (5 - c.len());
            ALPHABET[n] as char
        })
        .collect()
}

// ---- accounts and sessions

#[derive(Clone)]
pub struct Account {
    id: String,
    pub username: String,
    /// None until the invitation is accepted.
    pub password_hash: Option<String>,
    /// As stored: see `totp_open`.
    totp_secret: Option<Sql>,
    totp_pending: Option<Sql>,
    totp_last_step: i64,
}

fn account_where(conn: &Connection, column: &str, value: impl rusqlite::ToSql) -> Result<Option<Account>, ApiError> {
    Ok(conn
        .prepare_cached(&format!("SELECT id, username, password_hash, totp_secret, totp_pending, totp_last_step FROM users WHERE {column} = ?"))?
        .query_row([&value], |r| {
            Ok(Account {
                id: r.get(0)?,
                username: r.get(1)?,
                password_hash: r.get(2)?,
                totp_secret: r.get(3)?,
                totp_pending: r.get(4)?,
                totp_last_step: r.get(5)?,
            })
        })
        .optional()?)
}

pub fn account(conn: &Connection, id: &str) -> Result<Option<Account>, ApiError> {
    account_where(conn, "id", id)
}

async fn own_account(app: &Shared, user: &User) -> Result<Account, ApiError> {
    let id = user.id.clone();
    app.blocking(move |app| account_where(&app.conn(), "id", &id)?.ok_or_else(|| ApiError::unauthorized("unauthenticated", "Log in to continue."))).await
}

/// A hash with the usual cost that no password fits. Checked for unknown users, so the time tells nothing.
const NO_PASSWORD: &str = "$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

fn password_fits(hash: Option<&str>, password: &str) -> Result<bool, ApiError> {
    let hash = PasswordHash::new(hash.unwrap_or(NO_PASSWORD)).map_err(|e| ApiError::internal("stored password", e))?;
    Ok(argon2().verify_password(password.as_bytes(), &hash).is_ok())
}

fn check_password(account: &Account, password: &str) -> Result<(), ApiError> {
    match password_fits(account.password_hash.as_deref(), password)? {
        true => Ok(()),
        false => Err(ApiError::unauthorized("invalid_password", "The password is wrong. Try again.")),
    }
}

const MAX_SESSIONS: i64 = 50;

/// Ends the oldest session of a user with too many. Nothing when the password changed since `hash` was read: whoever changed it ended all sessions.
pub fn new_session(conn: &Connection, user: &str, hash: &str) -> Result<Option<String>, ApiError> {
    conn.execute(
        "DELETE FROM user_sessions WHERE user_id = ?1 AND token_hash NOT IN (SELECT token_hash FROM user_sessions WHERE user_id = ?1 ORDER BY expires_at DESC LIMIT ?2)",
        params![user, MAX_SESSIONS - 1],
    )?;
    let token = random_hex(32);
    let added = conn.execute(
        "INSERT INTO user_sessions (token_hash, user_id, expires_at) SELECT ?, id, ? FROM users WHERE id = ? AND password_hash = ?",
        params![sha256(&token), now() + SESSION_SECS, user, hash],
    )?;
    Ok((added == 1).then_some(token))
}

/// `__Host-` cookies cannot be set by an app on a sibling subdomain, with Domain= the parent. Browsers take the prefix over https only.
fn prefix(app: &App) -> &'static str {
    if app.config.public_url.starts_with("https://") { "__Host-" } else { "" }
}

fn cookie<'a>(app: &App, headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let name_and_equals = format!("{}{name}=", prefix(app));
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(name_and_equals.as_str()))
}

fn set_cookie(app: &App, name: &str, value: &str, max_age: i64) -> (header::HeaderName, String) {
    let prefix = prefix(app);
    let secure = if prefix.is_empty() { "" } else { "; Secure" };
    (header::SET_COOKIE, format!("{prefix}{name}={value}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{secure}"))
}

pub fn logged_in(app: &App, token: &str, password_hash: &str) -> impl IntoResponse + use<> {
    let cookies = [set_cookie(app, "temuku_session", token, SESSION_SECS), device_cookie(app, password_hash)];
    (StatusCode::NO_CONTENT, AppendHeaders(cookies))
}

fn device_cookie(app: &App, password_hash: &str) -> (header::HeaderName, String) {
    set_cookie(app, "temuku_device", &sign_device(password_hash, &random_hex(16)), DEVICE_SECS)
}

/// Who sends a request. Handlers below `require_session` get it as an extension.
#[derive(Clone, PartialEq)]
pub struct User {
    pub id: String,
    pub admin: bool,
    /// The hash of the session, or of the token of the connection.
    pub session: [u8; 32],
    /// The AI agent that asks for this user.
    pub connection: Option<String>,
    /// Where the request came from, for the audit log.
    pub address: Option<IpAddr>,
}

impl User {
    /// The id to filter by in `visible`, or None for an admin in the web app, who sees everything.
    pub fn viewer(&self) -> Option<&str> {
        match &self.connection {
            Some(connection) => Some(connection),
            None => (!self.admin).then_some(&self.id),
        }
    }
}

pub fn user_of(conn: &Connection, session: [u8; 32]) -> rusqlite::Result<Option<User>> {
    conn.prepare_cached("SELECT u.id, u.admin FROM user_sessions s JOIN users u ON u.id = s.user_id WHERE s.token_hash = ? AND s.expires_at > ?")?
        .query_row(params![session, now()], |r| Ok(User { id: r.get(0)?, admin: r.get(1)?, session, connection: None, address: None }))
        .optional()
}

async fn user(app: &Shared, headers: &HeaderMap) -> Result<Option<User>, ApiError> {
    let Some(session) = cookie(app, headers, "temuku_session").map(sha256) else { return Ok(None) };
    app.blocking(move |app| Ok(user_of(&app.conn(), session)?)).await
}

pub async fn require_session(State(app): State<Shared>, req: Request, next: Next) -> Response {
    let mut req = match with_body(req).await {
        Ok(req) => req,
        Err(e) => return e.into_response(),
    };
    match user(&app, req.headers()).await {
        Ok(Some(user)) => {
            let address = Some(caller_ip(&app, req.headers(), req.extensions()));
            req.extensions_mut().insert(User { address, ..user });
            next.run(req).await
        }
        Ok(None) => ApiError::unauthorized("unauthenticated", "Log in to continue.").into_response(),
        Err(e) => e.into_response(),
    }
}

/// Runs after `require_session`.
pub async fn require_admin(req: Request, next: Next) -> Response {
    if req.extensions().get::<User>().is_some_and(|user| user.admin) {
        return next.run(req).await;
    }
    ApiError::admin_only().into_response()
}

// ---- handlers

pub async fn me(State(app): State<Shared>, headers: HeaderMap) -> Result<Json<serde_json::Value>, ApiError> {
    let user = user(&app, &headers).await?;
    app.blocking(move |app| {
        let conn = app.conn();
        let me = user.map(|user| {
            conn.query_row("SELECT username, email, totp_secret IS NOT NULL FROM users WHERE id = ?", [&user.id], |r| {
                let role = if user.admin { users::Role::Admin } else { users::Role::Viewer };
                let me = serde_json::json!({ "id": user.id, "username": r.get::<_, String>(0)?, "email": r.get::<_, Option<String>>(1)?, "role": role });
                Ok((me, r.get::<_, bool>(2)?))
            })
        });
        let me = me.transpose()?;
        Ok(Json(serde_json::json!({
            "setup_required": no_user_yet(&conn)?,
            "authenticated": me.is_some(),
            // Told only after login: it would help someone who guesses.
            "totp_enabled": me.as_ref().is_some_and(|(_, totp)| *totp),
            "user": me.map(|(me, _)| me),
            "version": crate::VERSION,
        })))
    })
    .await
}

fn no_user_yet(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row("SELECT NOT EXISTS (SELECT 1 FROM users)", [], |r| r.get(0))
}

/// No I, O, 0 or 1, which look alike. 32 of them, so that each is as likely.
const SETUP_LETTERS: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
pub const SETUP_CODE_FILE: &str = "setup-code";

/// The code the first account needs: bots that see a new hub in the certificate logs could else become its admin.
/// Kept in the data folder (mode 0600), so a restart keeps it; setup removes it.
pub fn setup_code(data_dir: &Path) -> std::io::Result<String> {
    let file = data_dir.join(SETUP_CODE_FILE);
    match fs::read_to_string(&file) {
        Ok(code) if !code.trim().is_empty() => return Ok(code.trim().to_owned()),
        Ok(_) => fs::remove_file(&file)?, // a write that was cut short
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut bytes = [0u8; 10];
    getrandom::fill(&mut bytes).expect("the system has no random source");
    let code: String = bytes.iter().map(|b| SETUP_LETTERS[usize::from(b % 32)] as char).collect();
    OpenOptions::new().write(true).create_new(true).mode(0o600).open(&file).and_then(|mut f| writeln!(f, "{code}").and_then(|()| f.sync_all()))?;
    Ok(code)
}

#[derive(Deserialize)]
pub struct Setup {
    code: String,
    username: String,
    email: Option<String>,
    password: String,
}

/// The first visitor with the setup code becomes the admin. After that this path only says no.
pub async fn setup(State(app): State<Shared>, parts: Parts, Body(body): Body<Setup>) -> Result<impl IntoResponse, ApiError> {
    let done = || ApiError::conflict("already_set_up", "Temuku is already set up. Log in instead.");
    let from = caller_ip(&app, &parts.headers, &parts.extensions);
    let (token, hash) = attempt(&app, &parts, None, false, move |app| {
        if !no_user_yet(&app.conn())? {
            return Err(done());
        }
        let code = setup_code(&app.config.data_dir).map_err(|e| ApiError::internal("setup code", e))?;
        let given: String = body.code.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_uppercase();
        // Hashed first, so the time does not tell how much of the code is right.
        if sha256(&given) != sha256(&code) {
            return Err(ApiError::unauthorized("invalid_setup_code", "The setup code is wrong. The hub prints it in its log at the start."));
        }
        let (username, email) = (users::clean_username(&body.username)?, users::clean_email(body.email.as_deref())?);
        let hash = hash_password(&body.password)?;
        let conn = app.conn();
        // Two visitors at once: one statement decides who was first.
        let first: Option<String> = conn
            .query_row(
                "INSERT INTO users (username, email, admin, password_hash) SELECT ?, ?, 1, ? WHERE NOT EXISTS (SELECT 1 FROM users) RETURNING id",
                params![username, email, hash],
                |r| r.get(0),
            )
            .optional()?;
        let Some(first) = first else { return Err(done()) };
        if let Err(e) = fs::remove_file(app.config.data_dir.join(SETUP_CODE_FILE)) {
            eprintln!("remove the setup code: {e}");
        }
        audit::record(&conn, &first, &username, Some(from), "made the first account", app.now())?;
        Ok((new_session(&conn, &first, &hash)?.ok_or_else(done)?, hash))
    })
    .await?;
    Ok(logged_in(&app, &token, &hash))
}

#[derive(Deserialize)]
pub struct Login {
    /// A username or an email. A username never holds an @.
    login: String,
    password: String,
    code: Option<String>,
}

pub async fn login(State(app): State<Shared>, parts: Parts, Body(body): Body<Login>) -> Result<impl IntoResponse, ApiError> {
    let name = body.login.trim().to_owned();
    let account = app
        .blocking(move |app| {
            let conn = app.conn();
            if name.contains('@') { account_where(&conn, "email", name) } else { account_where(&conn, "username", name.to_ascii_lowercase()) }
        })
        .await?;
    let found = account.clone();
    let from = caller_ip(&app, &parts.headers, &parts.extensions);
    let stranger = account.as_ref().and_then(|account| stranger(&app, &parts, account));
    let (token, hash) = attempt(&app, &parts, account.as_ref(), false, move |app| {
        let wrong = || ApiError::unauthorized("invalid_login", "The username or the password is wrong. Try again.");
        let fits = password_fits(found.as_ref().and_then(|a| a.password_hash.as_deref()), &body.password)?;
        let (Some(account @ Account { password_hash: Some(hash), .. }), true) = (&found, fits) else { return Err(wrong()) };
        let conn = app.conn();
        if account.totp_secret.is_some() {
            let Some(code) = body.code.filter(|c| !c.trim().is_empty()) else {
                return Err(ApiError::unauthorized("totp_required", "Enter the code from your authenticator app."));
            };
            use_code(app, &conn, account, &code, stranger)?;
        }
        let token = new_session(&conn, &account.id, hash)?.ok_or_else(wrong)?;
        audit::record(&conn, &account.id, &account.username, Some(from), "logged in with a password", app.now())?;
        Ok((token, hash.clone()))
    })
    .await?;
    Ok(logged_in(&app, &token, &hash))
}

/// Checks a code after the right password and marks its step as used, under the one database lock, so that guesses at the
/// same time cannot pass the limit. `stranger` is the address of a browser that is not known: only those have a count
/// together, so nobody who knows the password can lock the owner out of a known browser.
fn use_code(app: &App, conn: &Connection, account: &Account, code: &str, stranger: Option<IpAddr>) -> Result<(), ApiError> {
    let (Some(stored), Some(hash)) = (&account.totp_secret, &account.password_hash) else {
        return Err(ApiError::internal("two-factor secret", "it is gone"));
    };
    let now = app.now();
    if stranger.is_some() {
        crate::lock(&app.limiter).may_try_code(hash, now)?;
    }
    let secret = totp_open(app, conn, &account.id, SECRET, stored)?;
    let last: i64 = conn.query_row("SELECT totp_last_step FROM users WHERE id = ?", [&account.id], |r| r.get(0))?;
    let step = check_code(&secret, code, last, now).inspect_err(|_| {
        if let Some(from) = stranger.filter(|_| crate::lock(&app.limiter).wrong_code(hash, now)) {
            // Its own failure is in the log of the hub and must not change the answer.
            let _ = password_is_out(conn, account, from, now).map_err(ApiError::from);
        }
    })?;
    conn.execute("UPDATE users SET totp_last_step = ? WHERE id = ?", params![step, account.id])?;
    Ok(())
}

/// Tells the owner, as an alert: nothing goes before it and it is never left out.
fn password_is_out(conn: &Connection, account: &Account, from: IpAddr, now: i64) -> rusqlite::Result<()> {
    let what = format!("somebody has the password of \"{}\" and enters wrong codes of the two-step login", account.username);
    audit::record(conn, &account.id, "", Some(from), &what, now)?;
    let message = format!("Login: {what}, the last one from {from}. If that was not you, change the password now. If you cannot log in, use a passkey or set a new password with temuku-hub reset-password on the server.");
    notify::queue(conn, &serde_json::json!({ "event": "login", "kind": null, "server": null, "subject": account.username, "message": message, "at": now }), None, now).map(drop)
}

pub async fn logout(State(app): State<Shared>, Extension(user): Extension<User>) -> Result<impl IntoResponse, ApiError> {
    app.blocking(move |app| {
        app.conn().execute("DELETE FROM user_sessions WHERE token_hash = ?", params![user.session])?;
        app.access_changed();
        Ok(())
    })
    .await?;
    Ok((StatusCode::NO_CONTENT, [set_cookie(&app, "temuku_session", "", 0)]))
}

#[derive(Deserialize)]
pub struct NewPassword {
    current: String,
    password: String,
}

pub async fn change_password(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    parts: Parts,
    Body(body): Body<NewPassword>,
) -> Result<impl IntoResponse, ApiError> {
    let account = own_account(&app, &user).await?;
    let own = account.clone();
    let hash = attempt(&app, &parts, Some(&account), false, move |app| {
        check_password(&own, &body.current)?;
        let hash = hash_password(&body.password)?;
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        // The old hash again: a reset while this one waited in the queue must win. A reset link stays valid for the
        // same reason, else somebody who knows the old password could void every link an admin makes.
        if tx.execute("UPDATE users SET password_hash = ? WHERE id = ? AND password_hash = ?", params![hash, user.id, own.password_hash])? == 0 {
            return Err(ApiError::conflict("password_changed", "The password was changed at the same time. Log in again."));
        }
        tx.execute("DELETE FROM user_sessions WHERE user_id = ? AND token_hash <> ?", params![user.id, user.session])?;
        audit::note(&tx, &user, "changed the own password, which ended the other sessions", app.now())?;
        tx.commit()?;
        app.access_changed();
        Ok(hash)
    })
    .await
    .map_err(not_a_logout)?;
    Ok((StatusCode::NO_CONTENT, [device_cookie(&app, &hash)]))
}

// ---- links: invitations and password resets

#[derive(Deserialize)]
pub struct Link {
    token: String,
}

fn bad_link() -> ApiError {
    ApiError::bad("invalid_link", "This link is wrong, already used or too old. Ask an admin for a new one.")
}

/// The user a link is for. The token is 256 random bits, so guesses need no limit.
fn linked(conn: &Connection, token: &str, now: i64) -> Result<Account, ApiError> {
    let id: Option<String> = conn
        .prepare_cached("SELECT user_id FROM user_links WHERE token_hash = ? AND expires_at > ?")?
        .query_row(params![sha256(token), now], |r| r.get(0))
        .optional()?;
    account_where(conn, "id", id.ok_or_else(bad_link)?)?.ok_or_else(bad_link)
}

pub async fn check_link(State(app): State<Shared>, Body(body): Body<Link>) -> Result<Json<serde_json::Value>, ApiError> {
    app.blocking(move |app| {
        let conn = app.conn();
        let account = linked(&conn, &body.token, app.now())?;
        let email: Option<String> = conn.query_row("SELECT email FROM users WHERE id = ?", [&account.id], |r| r.get(0))?;
        let kind = if account.password_hash.is_some() { "reset" } else { "invite" };
        Ok(Json(serde_json::json!({ "kind": kind, "username": account.username, "email": email })))
    })
    .await
}

#[derive(Deserialize)]
pub struct Accept {
    token: String,
    username: Option<String>,
    email: Option<String>,
    password: String,
}

pub async fn accept_link(State(app): State<Shared>, parts: Parts, Body(body): Body<Accept>) -> Result<impl IntoResponse, ApiError> {
    let from = caller_ip(&app, &parts.headers, &parts.extensions);
    // Outside the attempt limits, so that strangers who use them up cannot block invitations. The token is the
    // protection, and it is checked before anything costly.
    let found = {
        let token = body.token.clone();
        app.blocking(move |app| linked(&app.conn(), &token, app.now())).await?
    };
    let _place = Place::take(&app, Queue::User(found.id.clone()))?;
    let _turn = turn(&app.hashing).await?;
    let (token, hash) = app
        .blocking(move |app| {
            let hash = hash_password(&body.password)?;
            let mut conn = app.conn();
            let tx = conn.transaction()?;
            let account = linked(&tx, &body.token, app.now())?;
            if account.password_hash.is_none() {
                let username = users::clean_username(body.username.as_deref().unwrap_or(&account.username))?;
                let email = users::clean_email(body.email.as_deref())?;
                tx.execute("UPDATE users SET username = ?, email = ? WHERE id = ?", params![username, email, account.id]).map_err(users::constraint)?;
            }
            let apps = set_password(&tx, &account.id, &hash, app.now())?;
            let name: String = tx.query_row("SELECT username FROM users WHERE id = ?", [&account.id], |r| r.get(0))?;
            let what = if account.password_hash.is_some() { "set a new password with a reset link" } else { "accepted the invitation" };
            audit::record(&tx, &account.id, &name, Some(from), what, app.now())?;
            let token = new_session(&tx, &account.id, &hash)?.ok_or_else(bad_link)?;
            tx.commit()?;
            connections::ended(app, &conn, &apps)?;
            Ok((token, hash))
        })
        .await?;
    Ok(logged_in(&app, &token, &hash))
}

/// Links of a lost admin account may be in wrong hands, so all of them end: anyone could hold one.
pub fn void_links(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute("DELETE FROM user_links", [])
}

/// For someone who lost the old password, and maybe the phone too: turns two-factor login off, removes the passkeys and ends
/// every session and every connection, because whoever took the account over may have made some. Returns the apps for `ended`.
fn set_password(conn: &Connection, user: &str, hash: &str, now: i64) -> rusqlite::Result<Vec<String>> {
    if conn.query_row("SELECT admin AND password_hash IS NOT NULL FROM users WHERE id = ?", [user], |r| r.get(0))? {
        void_links(conn)?;
    }
    conn.execute("UPDATE users SET password_hash = ?, totp_secret = NULL, totp_pending = NULL WHERE id = ?", params![hash, user])?;
    conn.execute("DELETE FROM user_sessions WHERE user_id = ?", [&user])?;
    conn.execute("DELETE FROM passkeys WHERE user_id = ?", [&user])?;
    conn.execute("DELETE FROM user_links WHERE user_id = ?", [&user])?;
    connections::end_all(conn, user, "Temuku", "the password was reset", now)
}

// ---- two-factor login

const SECRET: &str = "totp_secret";
const PENDING: &str = "totp_pending";

fn totp_place(user: &str, column: &str) -> String {
    format!("users/{user}/{column}")
}

/// The secret in one of the two columns: sealed, or the hex of one from before 1.5.0.
fn totp_open(app: &App, conn: &Connection, user: &str, column: &str, stored: &Sql) -> Result<Vec<u8>, ApiError> {
    match stored {
        Sql::Blob(sealed) => vault::open(app, conn, &totp_place(user, column), sealed),
        Sql::Text(hex) => vault::decode_hex(hex).ok_or_else(|| ApiError::internal("two-factor secret", "it is damaged")),
        _ => Err(ApiError::internal("two-factor secret", "it is neither sealed nor text")),
    }
}

/// Seals what an older hub stored as it is.
pub fn seal_totp(app: &App) -> Result<(), ApiError> {
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    for column in [SECRET, PENDING] {
        let old: Vec<(String, Sql)> =
            tx.prepare(&format!("SELECT id, {column} FROM users WHERE typeof({column}) = 'text'"))?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        for (user, stored) in old {
            let plain = totp_open(app, &tx, &user, column, &stored)?;
            tx.execute(&format!("UPDATE users SET {column} = ? WHERE id = ?"), params![vault::seal(app, &tx, &totp_place(&user, column), &plain)?, user])?;
        }
    }
    Ok(tx.commit()?)
}

pub async fn totp_start(State(app): State<Shared>, Extension(user): Extension<User>) -> Result<Json<serde_json::Value>, ApiError> {
    let account = own_account(&app, &user).await?;
    app.blocking(move |app| {
        if account.totp_secret.is_some() {
            return Err(already_enabled());
        }
        let mut secret = [0u8; 20];
        getrandom::fill(&mut secret).map_err(|e| ApiError::internal("random", e))?;
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let sealed = vault::seal(app, &tx, &totp_place(&user.id, PENDING), &secret)?;
        tx.execute("UPDATE users SET totp_pending = ? WHERE id = ?", params![sealed, user.id])?;
        tx.commit()?;
        let secret = base32(&secret);
        let url = format!("otpauth://totp/Temuku:{}?secret={secret}&issuer=Temuku", account.username);
        Ok(Json(serde_json::json!({ "secret": secret, "otpauth_url": url })))
    })
    .await
}

fn already_enabled() -> ApiError {
    ApiError::conflict("totp_enabled", "Two-factor login is already on. Turn it off first.")
}

/// The session is fine when only a code or password is wrong; a 401 would send the browser to the login page.
pub fn not_a_logout(mut e: ApiError) -> ApiError {
    if e.status == StatusCode::UNAUTHORIZED {
        e.status = StatusCode::BAD_REQUEST;
    }
    e
}

#[derive(Deserialize)]
pub struct TotpEnable {
    code: String,
    password: String,
}

pub async fn totp_enable(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    parts: Parts,
    Body(body): Body<TotpEnable>,
) -> Result<StatusCode, ApiError> {
    let account = own_account(&app, &user).await?;
    let own = account.clone();
    attempt(&app, &parts, Some(&account), false, move |app| {
        if own.totp_secret.is_some() {
            return Err(already_enabled());
        }
        let Some(pending) = own.totp_pending.clone() else {
            return Err(ApiError::conflict("totp_not_started", "Start the two-factor setup first."));
        };
        // A session left open on another computer must not lock its owner out with a phone of somebody else.
        check_password(&own, &body.password)?;
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let secret = totp_open(app, &tx, &user.id, PENDING, &pending)?;
        let step = check_code(&secret, &body.code, own.totp_last_step, app.now())?;
        let done = tx.execute(
            "UPDATE users SET totp_secret = ?, totp_pending = NULL, totp_last_step = ? WHERE id = ? AND totp_pending = ?",
            params![vault::seal(app, &tx, &totp_place(&user.id, SECRET), &secret)?, step, user.id, pending],
        )?;
        if done == 0 {
            return Err(ApiError::conflict("totp_not_started", "Start the two-factor setup again."));
        }
        audit::note(&tx, &user, "turned two-step login on", app.now())?;
        tx.commit()?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(not_a_logout)
}

#[derive(Deserialize)]
pub struct TotpDisable {
    password: String,
    code: String,
}

pub async fn totp_disable(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    parts: Parts,
    Body(body): Body<TotpDisable>,
) -> Result<StatusCode, ApiError> {
    let account = own_account(&app, &user).await?;
    let (own, stranger) = (account.clone(), stranger(&app, &parts, &account));
    attempt(&app, &parts, Some(&account), false, move |app| {
        if own.totp_secret.is_none() {
            return Err(ApiError::conflict("totp_not_enabled", "Two-factor login is already off."));
        }
        check_password(&own, &body.password)?;
        let conn = app.conn();
        use_code(app, &conn, &own, &body.code, stranger)?;
        conn.execute("UPDATE users SET totp_secret = NULL, totp_pending = NULL WHERE id = ?", [&user.id])?;
        audit::note(&conn, &user, "turned two-step login off", app.now())?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(not_a_logout)
}

/// For `temuku-hub reset-password`: whoever can run it owns the data anyway. Returns the username.
/// Without a name it takes the only admin, and makes one when the hub has no user yet.
pub fn reset_password(conn: &mut Connection, username: Option<&str>, password: &str) -> Result<String, ApiError> {
    let hash = hash_password(password)?;
    let tx = conn.transaction()?;
    tx.execute("INSERT INTO users (username, admin) SELECT 'admin', 1 WHERE NOT EXISTS (SELECT 1 FROM users)", [])?;
    let name = match username {
        Some(name) => name.to_ascii_lowercase(),
        None => {
            let admins: Vec<String> = tx.prepare("SELECT username FROM users WHERE admin ORDER BY rowid")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
            match <[String; 1]>::try_from(admins) {
                Ok([name]) => name,
                Err(names) => return Err(ApiError::bad("which_user", format!("There are several admins. Add a username: {}.", names.join(", ")))),
            }
        }
    };
    let account = account_where(&tx, "username", name)?.ok_or_else(|| ApiError::not_found("There is no user with this name."))?;
    set_password(&tx, &account.id, &hash, now())?;
    audit::record(&tx, audit::CONSOLE, audit::CONSOLE, None, &format!("set a new password for \"{}\"", account.username), now())?;
    tx.commit()?;
    Ok(account.username)
}

#[cfg(test)]
pub fn current_code(secret_base32: &str, step_offset: i64, now: i64) -> String {
    let bits: String = secret_base32
        .bytes()
        .map(|c| format!("{:05b}", if c.is_ascii_uppercase() { c - b'A' } else { c - b'2' + 26 }))
        .collect();
    let secret: Vec<u8> = bits.as_bytes().chunks(8).filter(|b| b.len() == 8).map(|b| b.iter().fold(0, |n, b| n << 1 | (b - b'0'))).collect();
    totp(&secret, now / 30 + step_offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(n: usize) -> Who {
        Who::Ip(IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + n as u32)))
    }

    /// A cheaper or dearer hash would tell in how long the answer takes whether a user exists.
    #[test]
    fn an_unknown_user_costs_as_much_as_a_wrong_password() {
        let cost = |hash: &str| hash.rsplitn(3, '$').last().unwrap().to_owned();
        let real = hash_password("long enough").ok().unwrap();
        assert_eq!(cost(NO_PASSWORD), cost(&real));
        assert_eq!(NO_PASSWORD.len(), real.len());
        assert!(!password_fits(None, "long enough").ok().unwrap());
    }

    #[test]
    fn a_flood_of_guesses_does_not_lock_out_passkeys_and_two_step_logins() {
        let mut limiter = Limiter::default();
        for n in 0..GLOBAL {
            limiter.take(&ip(n), 0, true).ok().unwrap();
        }
        assert!(limiter.take(&ip(GLOBAL), 0, true).is_err(), "the global cap holds for a password alone");
        assert!(limiter.take(&ip(GLOBAL), 0, false).is_ok());
        for _ in 0..PER_IP {
            limiter.take(&ip(GLOBAL + 1), 0, false).ok().unwrap();
        }
        assert!(limiter.take(&ip(GLOBAL + 1), 0, false).is_err(), "the limit per address still holds");
    }

    #[test]
    fn failures_count_for_15_minutes_and_not_until_the_next_quarter_of_an_hour() {
        let mut limiter = Limiter::default();
        let at = |t: i64, limiter: &mut Limiter| limiter.take(&ip(1), t, true).is_ok();
        assert!((0..PER_IP).all(|_| at(WINDOW - 1, &mut limiter)));
        for t in [WINDOW - 1, WINDOW + 1, 2 * WINDOW - 2] {
            assert!(!at(t, &mut limiter), "{t}");
        }
        assert!(at(2 * WINDOW - 1, &mut limiter));
        // A right one that ran for a second gives back its own place, not that of a guess after it.
        let mut limiter = Limiter::default();
        assert!(at(5, &mut limiter) && at(6, &mut limiter));
        limiter.refund(&ip(1), 5, true);
        assert_eq!((&limiter.failed[&ip(1)], &limiter.total), (&vec![6], &vec![6]));
        limiter.refund(&ip(1), 6, true);
        assert!(limiter.failed.is_empty() && limiter.total.is_empty());
        // The clock was an hour ahead.
        assert!((0..PER_IP).all(|_| at(3600, &mut limiter)) && at(0, &mut limiter));
    }

    #[test]
    fn many_addresses_do_not_fill_the_memory() {
        let mut limiter = Limiter::default();
        for n in 0..3 * MAX_WHO {
            limiter.take(&ip(n), n as i64 / 100, false).ok().unwrap();
            assert!(limiter.failed.len() <= MAX_WHO);
        }
        assert!(limiter.failed.contains_key(&ip(3 * MAX_WHO - 1)) && !limiter.failed.contains_key(&ip(0)), "the oldest go first");
    }

    #[test]
    fn totp_matches_rfc_6238() {
        let secret = b"12345678901234567890";
        assert_eq!(totp(secret, 59 / 30), "287082");
        assert_eq!(totp(secret, 1111111109 / 30), "081804");
        assert_eq!(base32(secret), "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
        assert_eq!(check_code(secret, "287 082", 0, 89).ok(), Some(1), "one step late");
        assert!(check_code(secret, "287082", 1, 59).is_err(), "used");
        assert!(check_code(secret, "287082", 0, 121).is_err(), "too old");
    }

    #[test]
    fn forwarded_for_counts_only_the_last_hop_of_a_proxy() {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", "1.1.1.1, 2.2.2.2".parse().unwrap());
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        assert_eq!(client_ip(true, ip("172.18.0.2"), &h), ip("2.2.2.2").unwrap());
        assert_eq!(client_ip(true, ip("9.9.9.9"), &h), ip("9.9.9.9").unwrap());
        assert_eq!(client_ip(true, ip("2001:db8::5"), &h), ip("2001:db8::").unwrap());
        // Docker's gateway in front of a hub that nobody put a proxy before.
        assert_eq!(client_ip(false, ip("172.18.0.1"), &h), ip("172.18.0.1").unwrap());
    }
}
