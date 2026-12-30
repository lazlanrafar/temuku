//! Connections made through the browser, for clients that cannot hold a token. The contract is docs/architecture/oauth.md.
//! Strangers may call most of this: it writes nothing for them and keeps nothing of them except a bounded count.
use crate::{
    api::{with_body, ApiError, Body},
    auth::{self, User},
    connections::{self, NewConnection, Right},
    db, deploy, monitor, App, Shared,
};
use axum::{
    extract::{Query, Request, State},
    http::{header, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Extension, Json,
};
use rusqlite::{params, Connection as Db, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, Ipv4Addr},
};

const CODE_SECS: i64 = 60;
const CODES_PER_USER: usize = 5;
const ACCESS_SECS: i64 = 3600;
const REFRESH_SECS: i64 = 30 * db::DAY;
const REQUESTS_A_MINUTE: u32 = 30;
const MAX_ADDRESSES: usize = 10_000;
const MAX_QUERY: usize = 16 * 1024;
const SCOPES: [(&str, Right); 4] = [("read", Right::Read), ("logs", Right::Logs), ("deploy", Right::Deploy), ("propose", Right::Propose)];

/// HUB in the contract. Over plain http a token could be read on the way, so there is nothing here then.
fn hub(app: &App) -> Result<&str, ApiError> {
    let url = app.config.public_url.as_str();
    let local = || place(url).is_some_and(|place| place.loopback);
    if url.starts_with("https://") || local() {
        return Ok(url);
    }
    Err(ApiError::not_found("This hub connects no programs through the browser. It needs TEMUKU_PUBLIC_URL with https."))
}

/// Tells a client without a valid token where to get one.
pub fn challenge(app: &App) -> HeaderValue {
    let text = hub(app).map(|hub| format!("Bearer resource_metadata=\"{hub}/.well-known/oauth-protected-resource/mcp\", scope=\"read\""));
    text.ok().and_then(|text| text.parse().ok()).unwrap_or(HeaderValue::from_static("Bearer"))
}

pub async fn resource(State(app): State<Shared>) -> Result<Json<Value>, ApiError> {
    let hub = hub(&app)?;
    Ok(Json(json!({
        "resource": format!("{hub}/mcp"), "authorization_servers": [hub], "scopes_supported": SCOPES.map(|s| s.0),
        "bearer_methods_supported": ["header"], "resource_name": "Temuku",
    })))
}

pub async fn server(State(app): State<Shared>) -> Result<Json<Value>, ApiError> {
    let hub = hub(&app)?;
    Ok(Json(json!({
        "issuer": hub, "authorization_endpoint": format!("{hub}/oauth/authorize"), "token_endpoint": format!("{hub}/oauth/token"),
        "registration_endpoint": format!("{hub}/oauth/register"), "revocation_endpoint": format!("{hub}/oauth/revoke"),
        "response_types_supported": ["code"], "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"], "token_endpoint_auth_methods_supported": ["none"],
        "revocation_endpoint_auth_methods_supported": ["none"], "authorization_response_iss_parameter_supported": true, "scopes_supported": SCOPES.map(|s| s.0),
    })))
}

/// The consent page is a page of the web app.
pub async fn page(State(app): State<Shared>, method: Method, uri: Uri) -> Response {
    match hub(&app) {
        Ok(_) => crate::api::web(method, uri).await,
        Err(e) => e.into_response(),
    }
}

// ---- clients

/// Everything the hub knows about a client stands in its id. Anybody can write one, so it is checked whenever it comes.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Client {
    name: String,
    redirect_uris: Vec<String>,
}

/// Where a redirect address leads.
struct Place {
    /// With the port, if one is named.
    address: String,
    loopback: bool,
}

/// Reads an address only when every browser reads the same host in it. None for everything else.
fn place(uri: &str) -> Option<Place> {
    let odd = |b: u8| !b.is_ascii_graphic() || b"\\\"<>^`{|}#".contains(&b);
    if uri.len() > 500 || uri.bytes().any(odd) {
        return None;
    }
    let (secure, rest) = match uri.split_once("://")? {
        ("https", rest) => (true, rest),
        ("http", rest) => (false, rest),
        _ => return None,
    };
    let address = rest.split(['/', '?']).next()?;
    let (host, port) = match address.strip_prefix("[::1]") {
        Some(port) => ("[::1]", port),
        None => address.split_at(address.find(':').unwrap_or(address.len())),
    };
    if !port.is_empty() && !port.strip_prefix(':').is_some_and(|p| p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok_and(|p| p > 0)) {
        return None;
    }
    let labels = || host.split('.');
    let named = labels().all(|l| !l.is_empty() && l.len() <= 63 && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'));
    // Browsers read a host whose last part is a number as an IPv4 address, also 1, 0x7f.1 and 017700000001.
    let number = labels().next_back().is_some_and(|l| l.starts_with(|c: char| c.is_ascii_digit()));
    if host != "[::1]" && !(named && host.len() <= 253 && (!number || host.parse::<Ipv4Addr>().is_ok())) {
        return None;
    }
    let loopback = ["localhost", "127.0.0.1", "[::1]"].contains(&host);
    (secure || loopback).then(|| Place { address: address.into(), loopback })
}

impl Client {
    fn check(&self) -> Result<(), (&'static str, &'static str)> {
        if !(1..=5).contains(&self.redirect_uris.len()) {
            return Err(("invalid_redirect_uri", "Send 1 to 5 redirect_uris."));
        }
        if self.redirect_uris.iter().any(|uri| place(uri).is_none()) {
            return Err((
                "invalid_redirect_uri",
                "A redirect address starts with https, or with http on localhost, 127.0.0.1 or [::1]. It has at most 500 characters, a host in small letters, and no user and no fragment.",
            ));
        }
        Ok(())
    }

    fn read(id: &str) -> Option<Client> {
        let client: Client = serde_json::from_slice(&unbase64(id.strip_prefix("tmc_")?)?).ok()?;
        client.check().is_ok().then(|| Client { name: shown_name(&client.name), ..client })
    }
}

/// What a program calls itself, under the rule for names of connections. A program is never refused for its name.
fn shown_name(name: &str) -> String {
    let name = connections::plain_name(name).split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = name.chars().take(100).collect();
    if name.is_empty() { "A program without a name".into() } else { name }
}

const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub fn base64(bytes: &[u8]) -> String {
    let three = |c: &[u8]| (0..3).fold(0, |n, i| n << 8 | u32::from(c.get(i).copied().unwrap_or(0)));
    bytes.chunks(3).flat_map(|c| (0..=c.len()).map(move |i| LETTERS[(three(c) >> (18 - 6 * i) & 63) as usize] as char)).collect()
}

pub fn unbase64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    for c in text.as_bytes().chunks(4) {
        let mut n = 0;
        for i in 0..4 {
            n = n << 6 | c.get(i).map_or(Some(0), |b| LETTERS.iter().position(|l| l == b))? as u32;
        }
        out.extend(&n.to_be_bytes()[1..c.len()]);
    }
    Some(out)
}

#[derive(Deserialize)]
struct Registration {
    client_name: Option<String>,
    redirect_uris: Vec<String>,
}

pub async fn register(State(app): State<Shared>, req: Request) -> Result<Response, ApiError> {
    hub(&app)?;
    let body = with_body(req).await?.into_body();
    let body = axum::body::to_bytes(body, usize::MAX).await.map_err(|e| ApiError::internal("body", e))?;
    let refused = |(error, why)| Ok(refuse(StatusCode::BAD_REQUEST, error, why));
    let Ok(asked) = serde_json::from_slice::<Registration>(&body) else {
        return refused(("invalid_client_metadata", "Send JSON with client_name and redirect_uris."));
    };
    let client = Client { name: shown_name(&asked.client_name.unwrap_or_default()), redirect_uris: asked.redirect_uris };
    if let Err(e) = client.check() {
        return refused(e);
    }
    let id = format!("tmc_{}", base64(monitor::to_json(&client)?.as_bytes()));
    let answer = json!({
        "client_id": id, "client_name": client.name, "redirect_uris": client.redirect_uris, "token_endpoint_auth_method": "none",
        "grant_types": ["authorization_code", "refresh_token"], "response_types": ["code"],
    });
    Ok((StatusCode::CREATED, [(header::CACHE_CONTROL, "no-store")], Json(answer)).into_response())
}

// ---- consent

/// The fields of a query or a form. None when it is too long or not one.
fn fields(text: &str) -> Option<Vec<(String, String)>> {
    let uri: Uri = format!("/?{text}").parse().ok().filter(|_| text.len() <= MAX_QUERY && !text.contains('#'))?;
    Query::try_from_uri(&uri).ok().map(|Query(all)| all)
}

/// None when a name comes twice: two readers could take different ones.
fn once(all: Vec<(String, String)>) -> Option<HashMap<String, String>> {
    let count = all.len();
    Some(all.into_iter().collect::<HashMap<_, _>>()).filter(|map| map.len() == count)
}

struct Asked {
    id: String,
    client: Client,
    place: Place,
    redirect: String,
    challenge: String,
    state: Option<String>,
    rights: Vec<Right>,
}

impl Asked {
    /// Nothing is ever sent on for a query with an error: the person reads it on our page.
    fn read(app: &App, query: &str) -> Result<Asked, ApiError> {
        let hub = hub(app)?;
        let wrong = |why: &str| ApiError::bad("invalid_request", format!("{why} Start again in the program you came from."));
        let mut all = fields(query).and_then(once).ok_or_else(|| wrong("This address is not complete or too long."))?;
        let id = all.remove("client_id").unwrap_or_default();
        let client = Client::read(&id).ok_or_else(|| wrong("Temuku does not know this program."))?;
        let redirect = all.remove("redirect_uri").unwrap_or_default();
        let place = place(&redirect).filter(|_| client.redirect_uris.contains(&redirect)).ok_or_else(|| wrong("The program did not register the address to go back to."))?;
        let is = |name: &str, value: &str| all.get(name).is_some_and(|v| v == value);
        if !is("response_type", "code") {
            return Err(wrong("The program asks for something else than a code."));
        }
        let challenge = all.get("code_challenge").filter(|c| c.len() == 43 && unbase64(c).is_some()).cloned();
        let challenge = challenge.filter(|_| is("code_challenge_method", "S256")).ok_or_else(|| wrong("The program does not protect its request with PKCE (S256)."))?;
        if !for_us(hub, &all) {
            return Err(wrong("The program asks for access to another server."));
        }
        let scope = all.get("scope").map(String::as_str).unwrap_or_default();
        let rights = SCOPES.iter().filter(|(name, _)| scope.split(' ').any(|s| s == *name)).map(|s| s.1).collect();
        Ok(Asked { id, client, place, redirect, challenge, state: all.remove("state"), rights })
    }

    /// The address that the browser goes to.
    fn back(&self, hub: &str, name: &str, value: &str) -> String {
        let mut to = self.redirect.clone();
        let mut sign = if to.contains('?') { '&' } else { '?' };
        for (name, value) in [(name, Some(value)), ("state", self.state.as_deref()), ("iss", Some(hub))] {
            let Some(value) = value else { continue };
            to.extend([&sign.to_string(), name, "="]);
            for b in value.bytes() {
                match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => to.push(b as char),
                    _ => to += &format!("%{b:02X}"),
                }
            }
            sign = '&';
        }
        to
    }
}

fn for_us(hub: &str, all: &HashMap<String, String>) -> bool {
    all.get("resource").is_none_or(|r| r.strip_prefix(hub) == Some("/mcp"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    query: String,
}

pub async fn check(State(app): State<Shared>, Body(body): Body<Question>) -> Result<Json<Value>, ApiError> {
    let asked = Asked::read(&app, &body.query)?;
    Ok(Json(json!({ "client": asked.client.name, "address": asked.place.address, "asks": asked.rights, "loopback": asked.place.loopback })))
}

pub async fn deny(State(app): State<Shared>, Body(body): Body<Question>) -> Result<Json<Value>, ApiError> {
    let asked = Asked::read(&app, &body.query)?;
    Ok(Json(json!({ "redirect": asked.back(hub(&app)?, "error", "access_denied") })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    query: String,
    name: String,
    rights: Vec<Right>,
    servers: Option<Vec<String>>,
    days: i64,
}

/// What a person allowed, until the client fetches it.
pub struct Code {
    user: String,
    /// A new password in between voids the code, also when it was set on the command line.
    password: String,
    client_id: String,
    client: String,
    redirect: String,
    challenge: String,
    new: NewConnection,
    ends: i64,
}

/// By the hash of the code. Lost when the hub restarts: the person then connects again.
pub type Codes = HashMap<[u8; 32], Code>;

pub async fn approve(State(app): State<Shared>, Extension(user): Extension<User>, Body(body): Body<Approval>) -> Result<Json<Value>, ApiError> {
    app.blocking(move |app| {
        let asked = Asked::read(app, &body.query)?;
        let new = NewConnection { name: body.name, rights: body.rights, servers: body.servers, days: body.days }.clean()?;
        let client = format!("{} ({})", asked.client.name, asked.place.address);
        let now = app.now();
        let mut conn = app.conn();
        // Ends without a commit: the person hears now what would fail when the client comes.
        let trial = conn.transaction()?;
        let user = auth::user_of(&trial, user.session)?.ok_or_else(|| ApiError::unauthorized("unauthenticated", "Log in to continue."))?;
        connections::add(&trial, &user, &new, "", Some(&client), now)?;
        let password = trial.query_row("SELECT password_hash FROM users WHERE id = ?", [&user.id], |r| r.get(0))?;
        drop(trial);

        let code = auth::random_hex(32);
        let redirect = asked.back(hub(app)?, "code", &code);
        let mut codes = crate::lock(&app.codes);
        codes.retain(|_, code| code.ends > now);
        while codes.values().filter(|code| code.user == user.id).count() >= CODES_PER_USER {
            let oldest = codes.iter().filter(|(_, code)| code.user == user.id).min_by_key(|(_, code)| code.ends).map(|(hash, _)| *hash);
            oldest.and_then(|hash| codes.remove(&hash));
        }
        let code_of = Code { user: user.id, password, client_id: asked.id, client, redirect: asked.redirect, challenge: asked.challenge, new, ends: now + CODE_SECS };
        codes.insert(auth::sha256(&code), code_of);
        Ok(Json(json!({ "redirect": redirect })))
    })
    .await
}

// ---- tokens

/// An error in the form of RFC 6749.
fn refuse(status: StatusCode, error: &str, why: &str) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(json!({ "error": error, "error_description": why }))).into_response()
}

/// Error and description. The status follows from the error.
type Refused = (&'static str, String);

fn grant(why: &str) -> Refused {
    ("invalid_grant", why.into())
}

fn failed(e: ApiError) -> Refused {
    if e.status == StatusCode::INTERNAL_SERVER_ERROR { ("server_error", e.message) } else { ("invalid_grant", e.message) }
}

/// Requests of this minute by address that named nothing known. Only against load: nobody guesses 256 bits.
#[derive(Default)]
pub struct Requests {
    minute: i64,
    by: BTreeMap<IpAddr, u32>,
}

impl Requests {
    fn take(&mut self, from: IpAddr, now: i64) -> bool {
        // Starting over when it is full keeps the hub small and lets nobody lock out others.
        if self.minute != now / 60 || self.by.len() >= MAX_ADDRESSES {
            *self = Requests { minute: now / 60, by: BTreeMap::new() };
        }
        let count = self.by.entry(from).or_default();
        *count += 1;
        *count <= REQUESTS_A_MINUTE
    }
}

async fn form(req: Request) -> Option<Vec<(String, String)>> {
    let kind = req.headers().get(header::CONTENT_TYPE)?.to_str().ok()?.split(';').next()?.trim().to_ascii_lowercase();
    let body = with_body(req).await.ok().filter(|_| kind == "application/x-www-form-urlencoded")?.into_body();
    fields(std::str::from_utf8(&axum::body::to_bytes(body, usize::MAX).await.ok()?).ok()?)
}

pub async fn token(State(app): State<Shared>, req: Request) -> Response {
    if let Err(e) = hub(&app) {
        return e.into_response();
    }
    let from = auth::caller_ip(&app, req.headers(), req.extensions());
    let form = form(req).await;
    let done = app.blocking(move |app| Ok(answer(app, from, form))).await.unwrap_or_else(|e| Err(failed(e)));
    match done {
        Ok(tokens) => ([(header::CACHE_CONTROL, "no-store")], Json(tokens)).into_response(),
        Err(("temporarily_unavailable", why)) => {
            let mut res = refuse(StatusCode::TOO_MANY_REQUESTS, "temporarily_unavailable", &why);
            res.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
            res
        }
        Err((error, why)) => refuse(if error == "server_error" { StatusCode::INTERNAL_SERVER_ERROR } else { StatusCode::BAD_REQUEST }, error, &why),
    }
}

fn answer(app: &App, from: IpAddr, form: Option<Vec<(String, String)>>) -> Result<Value, Refused> {
    let invalid = |why: &str| ("invalid_request", why.to_owned());
    let all = |name: &'static str| form.iter().flatten().filter(move |field| field.0 == name).map(|field| field.1.as_str());
    // Before anything else is looked at: every code is gone after the first try, right or wrong.
    let mut codes: Vec<Code> = {
        let mut known = crate::lock(&app.codes);
        all("code").filter(|code| code.len() == 64).filter_map(|code| known.remove(&auth::sha256(code))).collect()
    };
    // Only strangers are counted: many people can share an address, and junk from one of them must not stop the others.
    let known = !codes.is_empty() || all("refresh_token").next().is_some_and(|token| known_family(app, token));
    if !known && !crate::lock(&app.token_requests).take(from, app.now()) {
        return Err(("temporarily_unavailable", "More than 30 requests in one minute. Wait a minute.".into()));
    }
    let code = codes.pop();
    let form = form.ok_or_else(|| invalid("Send a form (application/x-www-form-urlencoded) of at most 16 KB."))?;
    let form = once(form).ok_or_else(|| invalid("A field is there twice."))?;
    let field = |name: &str| form.get(name).map(String::as_str).unwrap_or_default();
    if !for_us(hub(app).map_err(failed)?, &form) {
        return Err(("invalid_target", "resource must be the address of the MCP server.".into()));
    }
    match field("grant_type") {
        "authorization_code" => {
            let code = code.filter(|code| code.ends > app.now()).ok_or_else(|| grant("The code is unknown, used or older than 60 seconds."))?;
            let verifier = field("code_verifier");
            let fits = (43..=128).contains(&verifier.len()) && base64(&auth::sha256(verifier)) == code.challenge;
            if code.client_id != field("client_id") || code.redirect != field("redirect_uri") || !fits {
                return Err(grant("client_id, redirect_uri or code_verifier do not belong to this code. The code is used up now."));
            }
            exchange(app, code).map_err(failed)
        }
        "refresh_token" => refresh(app, field("refresh_token"), field("client_id")),
        _ => Err(("unsupported_grant_type", "Use authorization_code or refresh_token.".into())),
    }
}

fn exchange(app: &App, code: Code) -> Result<Value, ApiError> {
    let now = app.now();
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    let admin: Option<bool> =
        tx.query_row("SELECT admin FROM users WHERE id = ? AND password_hash = ?", params![code.user, code.password], |r| r.get(0)).optional()?;
    let admin = admin.ok_or_else(|| ApiError::bad("changed", "The account of the person changed in the meantime. Connect again."))?;
    let mut new = code.new;
    // Rights that the person lost in between.
    new.rights.retain(|right| admin || *right == Right::Read);
    let user = User { id: code.user, admin, session: [0; 32], connection: None, address: None };
    let id = connections::add(&tx, &user, &new, "", Some(&code.client), now)?;
    let tokens = issue(&tx, &id, &code.client_id, &auth::random_hex(16), now)?;
    tx.commit()?;
    Ok(tokens)
}

/// `tmf_`, 32 characters that all refresh tokens of a connection share, and 64 of its own. So an old one is known
/// as such without a list of them.
fn family(token: &str) -> Option<&str> {
    let hex = token.strip_prefix("tmf_").filter(|t| t.len() == 96 && t.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))?;
    Some(&hex[..32])
}

/// Whether a refresh token, also an old one, belongs to a connection.
fn known_family(app: &App, token: &str) -> bool {
    let look = |family: &str| app.conn().prepare_cached("SELECT 1 FROM connections WHERE refresh_family = ?")?.exists([auth::sha256(family)]);
    family(token).is_some_and(|family| look(family).unwrap_or(false))
}

/// Replaces both tokens of a connection.
fn issue(conn: &Db, id: &str, client_id: &str, family: &str, now: i64) -> Result<Value, ApiError> {
    let (access, refresh) = (format!("tma_{}", auth::random_hex(32)), format!("tmf_{family}{}", auth::random_hex(32)));
    let hash = |text: &str| auth::sha256(text);
    let (access_ends, rights): (i64, Vec<Right>) = conn
        .prepare_cached(
            "UPDATE connections SET token_hash = ?1, access_ends = min(expires_at, ?2), refresh_family = ?3, refresh_hash = ?4, refresh_ends = min(expires_at, ?5), client_hash = ?6
             WHERE id = ?7 RETURNING access_ends, iif((SELECT admin FROM users WHERE id = user_id), rights, '[\"read\"]')",
        )?
        .query_row(params![hash(&access), now + ACCESS_SECS, hash(family), hash(&refresh), now + REFRESH_SECS, hash(client_id), id], |r| {
            Ok((r.get(0)?, deploy::parsed(r, 1)?))
        })?;
    let scope: Vec<&str> = SCOPES.iter().filter(|s| rights.contains(&s.1)).map(|s| s.0).collect();
    Ok(json!({ "access_token": access, "token_type": "Bearer", "expires_in": access_ends - now, "refresh_token": refresh, "scope": scope.join(" ") }))
}

fn refresh(app: &App, token: &str, client_id: &str) -> Result<Value, Refused> {
    let unknown = || grant("The refresh token is unknown, used or expired. Connect again.");
    let family = family(token).ok_or_else(unknown)?;
    let now = app.now();
    let mut conn = app.conn();
    let tx = conn.transaction().map_err(|e| failed(e.into()))?;
    let known = tx
        .query_row(
            "SELECT id, refresh_hash = ?, client_hash = ? FROM connections WHERE refresh_family = ? AND refresh_ends > ?",
            params![auth::sha256(token), auth::sha256(client_id), auth::sha256(family), now],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional();
    let (id, newest, same_client): (String, bool, bool) = known.map_err(|e| failed(e.into()))?.ok_or_else(unknown)?;
    let done = if !newest {
        // One of two holders stole it, and nobody can tell which one asks.
        let why = "an old token of it came back, so somebody may have stolen it. Connect again only if you know why";
        connections::end(&tx, &id, "Temuku", None, why, true, now).map_err(ApiError::from).map(Err)
    } else if !same_client {
        return Err(grant("This refresh token belongs to another client_id."));
    } else {
        issue(&tx, &id, client_id, family, now).map(Ok)
    };
    let tokens = done.map_err(failed)?;
    tx.commit().map_err(|e| failed(e.into()))?;
    tokens.or_else(|apps| {
        connections::ended(app, &conn, &apps).map_err(failed)?;
        Err(grant("This refresh token was used before, so the connection was ended. Connect again."))
    })
}

/// Says the same whether the token was known or not.
pub async fn revoke(State(app): State<Shared>, req: Request) -> Result<Response, ApiError> {
    hub(&app)?;
    let token = form(req).await.and_then(once).and_then(|mut form| form.remove("token")).unwrap_or_default();
    app.blocking(move |app| {
        let (column, secret) = match family(&token) {
            Some(family) => ("refresh_family", family),
            None if token.starts_with("tma_") => ("token_hash", token.as_str()),
            None => return Ok(()),
        };
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let known = format!("SELECT id, client FROM connections WHERE {column} = ?");
        let Some((id, client)) = tx.query_row(&known, [auth::sha256(secret)], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).optional()? else { return Ok(()) };
        let apps = connections::end_by_program(&tx, &id, &client, app.now())?;
        tx.commit()?;
        connections::ended(app, &conn, &apps)
    })
    .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(json!({}))).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_that_every_browser_reads_the_same() {
        for (uri, address, loopback) in [
            ("https://claude.ai/api/mcp/auth_callback", "claude.ai", false),
            ("https://xn--clude-vra.ai:8443?x=1", "xn--clude-vra.ai:8443", false),
            ("https://10.0.0.1/cb", "10.0.0.1", false),
            ("http://localhost:3118/callback", "localhost:3118", true),
            ("http://127.0.0.1/", "127.0.0.1", true),
            ("http://[::1]:80", "[::1]:80", true),
        ] {
            let place = place(uri).expect(uri);
            assert_eq!((place.address.as_str(), place.loopback), (address, loopback), "{uri}");
        }
        for uri in [
            "", "https://", "https:///x", "//claude.ai", "claude.ai", "javascript://localhost/%0aalert(1)", "data:text/html,x", "ftp://localhost/", "HTTPS://claude.ai",
            "http://claude.ai/", "http://localhost.evil.test/", "http://127.0.0.2/", "http://evil.test#localhost", "http://0.0.0.0/", "http://[::]/", "http://[::ffff:127.0.0.1]/",
            "https://claude.ai@evil.test/", "https://a:b@claude.ai/", "https://claude.ai:80@evil.test/", "https://claude.ai\\@evil.test/", "https://claude.ai\\.evil.test/", "https:\\\\claude.ai",
            "https://claude.ai/#x", "https://claude.ai/ x", "https://claude.ai/\t", "https://claude.ai/\r\nSet-Cookie:a", "https://claude\u{202e}.ai/", "https://cl\u{430}ude.ai/", "https://claude.ai\u{3002}evil.test/",
            "https://claude%2eai/", "https://Claude.ai/", "https://claude.ai./", "https://.claude.ai/", "https://claude..ai/", "https://claude.ai:/", "https://claude.ai:0/", "https://claude.ai:99999/", "https://claude.ai:+80/", "https://claude.ai:8o/",
            "http://2130706433/", "https://2130706433/", "https://0x7f.1/", "https://127.1/", "https://0177.0.0.1/", "https://1.2.3.4.5/", "https://[fe80::1]/", "https://[::1", "https://[::1]evil.test/", "https://a_b.test/",
        ] {
            assert!(place(uri).is_none(), "{uri:?}");
        }
        assert!(place(&format!("https://a.test/{}", "x".repeat(485))).is_some() && place(&format!("https://a.test/{}", "x".repeat(486))).is_none());
    }

    #[test]
    fn base64url_there_and_back() {
        // printf 'ab>?\\xff' | base64 | tr '+/' '-_'
        for (bytes, text) in [(&b""[..], ""), (b"a", "YQ"), (b"ab", "YWI"), (b"ab>", "YWI-"), (b"\xff\xff", "__8")] {
            assert_eq!((base64(bytes).as_str(), unbase64(text).as_deref()), (text, Some(bytes)));
        }
        assert!(unbase64("YQ==").is_none() && unbase64("a+b/").is_none() && unbase64("\u{e9}").is_none());
        // The example of RFC 7636.
        assert_eq!(base64(&auth::sha256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk")), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn strangers_cannot_fill_the_memory() {
        let mut all = Requests::default();
        assert!((0..30).all(|_| all.take(Ipv4Addr::LOCALHOST.into(), 60)) && !all.take(Ipv4Addr::LOCALHOST.into(), 119));
        assert!(all.take(Ipv4Addr::LOCALHOST.into(), 120));
        for n in 0..50_000u32 {
            assert!(all.take(Ipv4Addr::from(n).into(), 120));
            assert!(all.by.len() <= MAX_ADDRESSES);
        }
    }
}
