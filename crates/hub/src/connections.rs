//! Connections of AI agents: who may have one, what each may do, and how much. The contract is docs/features/mcp.md.
use crate::{
    alerts::clip,
    api::{clean_name, parse_id, ApiError, Body},
    audit,
    auth::{self, User},
    db,
    deploy::{self, Row},
    monitor, notify, proposals, App, Shared,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};
use rusqlite::{params, Connection as Db, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::net::IpAddr;

const MAX_PER_USER: i64 = 20;
/// Deploys, rollbacks and restarts of one connection.
const STARTS_AN_HOUR: usize = 10;
const MAX_FAILURES: i64 = 3;
/// About the connections of one user.
const MESSAGES_AN_HOUR: usize = 10;
const CALLS_A_MINUTE: u32 = 120;
const CALLS_AT_ONCE: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Right {
    Read,
    Logs,
    Deploy,
    Propose,
}

/// An agent at work: its user, and what it may do now.
#[derive(Clone)]
pub struct Caller {
    pub user: User,
    pub id: String,
    rights: Vec<Right>,
}

impl Caller {
    /// Reading is what a connection is: one that may not even do that has no use, so it cannot be left out, and what it can
    /// read is limited by its servers. A user who is no longer an admin leaves their agents with reading.
    pub fn may(&self, right: Right) -> bool {
        right == Right::Read || self.user.admin && self.rights.contains(&right)
    }

    pub fn need(self, right: Right) -> Result<Self, ApiError> {
        if self.may(right) {
            return Ok(self);
        }
        Err(ApiError::new(StatusCode::FORBIDDEN, "not_allowed", "This connection may not do that. Tell your user: a connection with this right is made on the page AI agents, by an admin."))
    }
}

/// The one way in for an agent. Wrong, ended and expired tokens get the same answer.
/// Whatever changes something calls it again in its transaction, so that nothing happens after the end of a connection.
pub fn enter(conn: &Db, token: &[u8; 32], now: i64) -> Result<Caller, ApiError> {
    let known = "SELECT c.id, u.id, u.admin, c.rights FROM connections c JOIN users u ON u.id = c.user_id WHERE c.token_hash = ? AND coalesce(c.access_ends, c.expires_at) > ?";
    conn.prepare_cached(known)?
        .query_row(params![token, now], |r| {
            let id: String = r.get(0)?;
            let user = User { id: r.get(1)?, admin: r.get(2)?, session: *token, connection: Some(id.clone()), address: None };
            Ok(Caller { user, id, rights: deploy::parsed(r, 3)? })
        })
        .optional()?
        .ok_or_else(|| ApiError::unauthorized("invalid_token", "The token of this connection is unknown, ended or expired. Make a new one on the page AI agents."))
}

/// Once a minute is enough for the page.
pub fn used(conn: &Db, id: &str, now: i64) -> rusqlite::Result<()> {
    conn.prepare_cached("UPDATE connections SET last_used = ?1 WHERE id = ?2 AND coalesce(last_used, 0) <= ?1 - 60")?.execute(params![now, id]).map(drop)
}

/// Counts a deploy, rollback or restart of an agent, or refuses it. Call it in the transaction that starts it.
pub fn start(conn: &Db, user: &User, app: &Row, now: i64) -> Result<(), ApiError> {
    let caller = enter(conn, &user.session, now)?.need(Right::Deploy)?;
    if app.agent_failures >= MAX_FAILURES {
        return Err(ApiError::conflict(
            "needs_a_person",
            "Three attempts of agents on this app failed in a row. Stop, tell your user what failed and what you would change. It works again after a person deployed the app or changed its settings.",
        ));
    }
    let mut starts: Vec<i64> = conn.prepare_cached("SELECT starts FROM connections WHERE id = ?")?.query_row([&caller.id], |r| deploy::parsed(r, 0))?;
    // A clock that was set back must not lock an agent out for longer than an hour.
    starts.retain(|at| (now - 3600..=now).contains(at));
    if starts.len() >= STARTS_AN_HOUR {
        let wait = starts[0] + 3600 - now;
        let message = format!("This connection started 10 deploys, rollbacks and restarts within an hour. The next one is possible in {} minutes.", wait / 60 + 1);
        return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too_many_deploys", message));
    }
    starts.push(now);
    conn.prepare_cached("UPDATE connections SET starts = ? WHERE id = ?")?.execute(params![monitor::to_json(&starts)?, caller.id])?;
    Ok(())
}

/// A person took care of the app, so agents may try again.
pub fn trust(conn: &Db, app: &str) -> rusqlite::Result<()> {
    conn.prepare_cached("UPDATE deploy_apps SET agent_failures = 0 WHERE id = ?")?.execute([&app]).map(drop)
}

/// Requests of one connection in this minute and right now.
#[derive(Default)]
pub struct Calls {
    minute: i64,
    count: u32,
    open: u32,
}

/// The place of one request. Dropping it frees it.
pub struct Slot(Shared, String);

impl Slot {
    pub fn take(app: &Shared, connection: &str) -> Result<Self, ApiError> {
        let minute = app.now() / 60;
        let mut all = crate::lock(&app.calls);
        all.retain(|_, calls| calls.open > 0 || calls.minute == minute);
        let calls = all.entry(connection.into()).or_default();
        if calls.minute != minute {
            (calls.minute, calls.count) = (minute, 0);
        }
        let too_many = |message| Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too_many_calls", message));
        if calls.open >= CALLS_AT_ONCE {
            return too_many("This connection already has 4 calls open. Wait for their answers first.");
        }
        if calls.count >= CALLS_A_MINUTE {
            return too_many("This connection made 120 calls in this minute. Wait a minute, and use wait in get_deploy in place of asking again.");
        }
        calls.count += 1;
        calls.open += 1;
        Ok(Slot(app.clone(), connection.into()))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(calls) = crate::lock(&self.0.calls).get_mut(&self.1) {
            calls.open -= 1;
        }
    }
}

// ---- routes

#[derive(Serialize)]
pub struct Connection {
    id: String,
    user: String,
    name: String,
    rights: Vec<Right>,
    servers: Option<Vec<String>>,
    created_at: i64,
    expires_at: i64,
    last_used: Option<i64>,
    mine: bool,
    kind: &'static str,
    client: Option<String>,
}

fn load(conn: &Db, user: &User, id: Option<&str>) -> rusqlite::Result<Vec<Connection>> {
    conn.prepare_cached(
        "SELECT c.id, u.username, c.name, c.rights, c.all_servers, (SELECT json_group_array(server_id) FROM connection_servers WHERE connection_id = c.id),
           c.created_at, c.expires_at, c.last_used, c.user_id = ?1, c.client
         FROM connections c JOIN users u ON u.id = c.user_id WHERE (?2 OR c.user_id = ?1) AND (?3 IS NULL OR c.id = ?3) ORDER BY c.created_at DESC, c.rowid DESC",
    )?
    .query_map(params![user.id, user.admin, id], |r| {
        let client: Option<String> = r.get(10)?;
        Ok(Connection {
            id: r.get::<_, String>(0)?,
            user: r.get(1)?,
            name: r.get(2)?,
            rights: deploy::parsed(r, 3)?,
            servers: if r.get(4)? { None } else { Some(deploy::parsed(r, 5)?) },
            created_at: r.get(6)?,
            expires_at: r.get(7)?,
            last_used: r.get(8)?,
            mine: r.get(9)?,
            kind: if client.is_some() { "oauth" } else { "token" },
            client,
        })
    })?
    .collect()
}

pub async fn list(State(app): State<Shared>, Extension(user): Extension<User>) -> Result<Json<Vec<Connection>>, ApiError> {
    app.blocking(move |app| Ok(Json(load(&app.conn(), &user, None)?))).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewConnection {
    pub name: String,
    pub rights: Vec<Right>,
    pub servers: Option<Vec<String>>,
    pub days: i64,
}

#[derive(Serialize)]
pub struct Shown {
    connection: Connection,
    token: String,
}

/// A name with a space for everything that it may not hold. Names go into the history and into messages, where they must
/// not end their quote, call anybody or become a link: letters and digits of any script, spaces and `-_.()`.
pub fn plain_name(name: &str) -> String {
    let all: Vec<char> = name.chars().collect();
    // The standard library escapes a combining mark that stands alone.
    let mark = |c: char| !c.is_ascii() && c != '\u{fe0f}' && c.escape_debug().count() > 1;
    // Some of the letters that modify others look like quotes.
    let letter = |c: char| c.is_alphanumeric() && !matches!(c, '\u{2b0}'..='\u{2ff}' | '\u{ff9e}' | '\u{ff9f}');
    let word = |c: &char| !proposals::misleads(&c.to_string()) && (mark(*c) || letter(*c));
    let fits = |i: usize, c: char| {
        let behind_word = i > 0 && word(&all[i - 1]);
        match c {
            ' ' | '-' | '_' | '(' | ')' => true,
            // v1.2 stays, example.com would be a link.
            '.' => !(behind_word && all.get(i + 1).is_some_and(|next| word(next) && !next.is_numeric())),
            _ => word(&c) && (behind_word || !mark(c)),
        }
    };
    all.iter().enumerate().map(|(i, c)| if fits(i, *c) { *c } else { ' ' }).collect()
}

impl NewConnection {
    /// Checks what needs no database. Reading is always on.
    pub fn clean(mut self) -> Result<Self, ApiError> {
        self.name = clean_name(&self.name)?;
        if plain_name(&self.name) != self.name {
            return Err(ApiError::bad("invalid_name", "Use letters, digits, spaces and - _ . ( ) for the name, and no address such as example.com."));
        }
        if !(1..=365).contains(&self.days) {
            return Err(ApiError::bad("invalid_days", "Use 1 to 365 days."));
        }
        self.rights.push(Right::Read);
        self.rights.sort();
        self.rights.dedup();
        Ok(self)
    }
}

/// Makes a connection for this user and says so. Call it in a transaction, with what `clean` returned.
/// `client` names the program of a connection made through the browser.
pub fn add(conn: &Db, user: &User, new: &NewConnection, token: &str, client: Option<&str>, now: i64) -> Result<String, ApiError> {
    if !user.admin && new.rights.len() > 1 {
        return Err(ApiError::admin_only());
    }
    conn.execute("DELETE FROM connections WHERE user_id = ? AND name = ? AND coalesce(refresh_ends, expires_at) <= ?", params![user.id, new.name, now])?;
    let count: i64 = conn.query_row("SELECT count(*) FROM connections WHERE user_id = ? AND coalesce(refresh_ends, expires_at) > ?", params![user.id, now], |r| r.get(0))?;
    if count >= MAX_PER_USER {
        return Err(ApiError::conflict("too_many_connections", "You can have at most 20 connections. End one that you no longer use."));
    }
    let id: String = conn
        .prepare_cached("INSERT INTO connections (user_id, name, token_hash, rights, all_servers, created_at, expires_at, client) VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id")?
        .query_row(params![user.id, new.name, auth::sha256(token), monitor::to_json(&new.rights)?, new.servers.is_none(), now, now + new.days * db::DAY, client], |r| r.get(0))
        .map_err(|e| match deploy::taken(&e) {
            true => ApiError::conflict("name_taken", "You already have a connection with this name. End that one first, or use another name."),
            false => e.into(),
        })?;
    let mut names = Vec::new();
    if let Some(servers) = &new.servers {
        if servers.is_empty() {
            return Err(ApiError::bad("no_servers", "Choose at least one server, or all."));
        }
        for server in servers {
            let server = monitor::server_for(conn, user, &parse_id(server)?)?;
            conn.prepare_cached("INSERT OR IGNORE INTO connection_servers (connection_id, server_id) VALUES (?, ?)")?.execute([&id, &server.id])?;
            names.push(server.name);
        }
    }
    let rights = monitor::to_json(&new.rights)?.replace(['[', ']', '"'], "").replace(',', ", ");
    let servers = if new.servers.is_none() { "all servers that this user sees".into() } else { names.join(", ") };
    let client = client.map_or(String::new(), |client| format!(", made in the browser by \"{client}\""));
    let what = format!("new connection \"{}\" for {} days: {rights} on {servers}{client}", new.name, new.days);
    let by = deploy::actor(conn, user)?;
    tell(conn, &id, &by, &what, "new", new.rights.len() > 1, now)?;
    audit::note(conn, user, &what, now)?;
    Ok(id)
}

/// Ends a connection and says why. Its open proposals go too: `proposals::settle` ends them after the commit.
/// So do its orders that wait. Returns their apps for `ended`. For `always` see `tell`. `address` is that of a person who does it.
pub fn end(conn: &Db, id: &str, by: &str, address: Option<IpAddr>, why: &str, always: bool, now: i64) -> rusqlite::Result<Vec<String>> {
    let known = "SELECT c.name, u.username, coalesce(c.refresh_ends, c.expires_at) > ?, u.id FROM connections c JOIN users u ON u.id = c.user_id WHERE c.id = ?";
    let (name, user, running, owner): (String, String, bool, String) = conn.query_row(known, params![now, id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    if running {
        let what = format!("connection \"{name}\" of {user} ended: {why}");
        tell(conn, id, by, &what, "ended", always, now)?;
        audit::record(conn, &owner, by, address, &what, now)?;
    }
    conn.execute("UPDATE proposals SET user_id = NULL WHERE connection_id = ? AND status = 'open'", [&id])?;
    let apps = deploy::drop_orders(conn, id, now)?;
    conn.execute("DELETE FROM connections WHERE id = ?", [&id])?;
    Ok(apps)
}

/// Like `end`, when the program did it. The owner answers for it, and `client` is only what it calls itself.
pub fn end_by_program(conn: &Db, id: &str, client: &str, now: i64) -> rusqlite::Result<Vec<String>> {
    let owner: String = conn.query_row("SELECT username FROM users WHERE id = (SELECT user_id FROM connections WHERE id = ?)", [id], |r| r.get(0))?;
    end(conn, id, &owner, None, &format!("the program \"{client}\" ended it itself"), false, now)
}

fn all_of(conn: &Db, user: &str) -> rusqlite::Result<Vec<String>> {
    conn.prepare("SELECT id FROM connections WHERE user_id = ?")?.query_map([&user], |r| r.get(0))?.collect()
}

/// For somebody who is no longer an admin: the connections stay, and can only read.
pub fn demote(conn: &Db, user: &str, now: i64) -> rusqlite::Result<Vec<String>> {
    let mut apps = Vec::new();
    for id in all_of(conn, user)? {
        apps.extend(deploy::drop_orders(conn, &id, now)?);
    }
    Ok(apps)
}

/// Ends all that one user has, and the proposals of earlier ones.
pub fn end_all(conn: &Db, user: &str, by: &str, why: &str, now: i64) -> rusqlite::Result<Vec<String>> {
    let mut apps = Vec::new();
    for id in all_of(conn, user)? {
        apps.extend(end(conn, &id, by, None, why, false, now)?);
    }
    conn.execute("UPDATE proposals SET user_id = NULL WHERE user_id = ? AND status = 'open'", [&user])?;
    Ok(apps)
}

/// For browsers and requests that are held: call it after the commit, with the apps that lost an order.
pub fn ended(app: &App, conn: &Db, apps: &[String]) -> Result<(), ApiError> {
    app.access_changed();
    apps.iter().try_for_each(|id| deploy::publish(app, conn, id))?;
    app.deployed.send_replace(());
    proposals::settle(app, conn)
}

/// Puts what happened to a connection into the history of each of its servers, and sends one message.
/// `always`: also when the messages of this hour are used up, and no other message that waits takes its place.
pub fn tell(conn: &Db, id: &str, by: &str, what: &str, kind: &str, always: bool, now: i64) -> rusqlite::Result<()> {
    let mut servers = conn.prepare_cached("SELECT server_id FROM visible WHERE user_id = ?")?;
    for server in servers.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()? {
        deploy::note(conn, &server, None, by, what, now)?;
    }
    let queue = |message: String, who: &str| {
        notify::queue(conn, &json!({ "event": "connection", "kind": kind, "server": null, "subject": null, "message": message, "at": now }), Some(who), now).map(drop)
    };
    // The owner stands first, where no text of a program can come before it.
    let message = clip(format!("AI agents: {by}: {what}"));
    // Also a viewer can make and end them in a loop.
    let (user, mut told): (String, Vec<i64>) =
        conn.query_row("SELECT id, told FROM users WHERE id = (SELECT user_id FROM connections WHERE id = ?)", [id], |r| Ok((r.get(0)?, deploy::parsed(r, 1)?)))?;
    if always {
        return queue(message, &format!("connections of {user}"));
    }
    told.retain(|at| (now - 3600..=now).contains(at));
    if told.len() >= MESSAGES_AN_HOUR {
        return Ok(());
    }
    told.push(now);
    let more = if told.len() == MESSAGES_AN_HOUR { " More of this hour is only in the history." } else { "" };
    conn.execute("UPDATE users SET told = ? WHERE id = ?", params![json!(told).to_string(), user])?;
    queue(message + more, by)
}

pub async fn create(State(app): State<Shared>, Extension(user): Extension<User>, Body(body): Body<NewConnection>) -> Result<Json<Shown>, ApiError> {
    let new = body.clean()?;
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        // The body may have taken its time.
        let now = auth::user_of(&tx, user.session)?.ok_or_else(|| ApiError::unauthorized("unauthenticated", "Log in to continue."))?;
        let user = User { address: user.address, ..now };
        let token = format!("tmm_{}", auth::random_hex(32));
        let id = add(&tx, &user, &new, &token, None, app.now())?;
        let connection = load(&tx, &user, Some(&id))?.pop().ok_or_else(|| ApiError::internal("connection", "the new one is gone"))?;
        tx.commit()?;
        Ok(Json(Shown { connection, token }))
    })
    .await
}

pub async fn delete(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        if !tx.prepare_cached("SELECT 1 FROM connections WHERE id = ? AND (? OR user_id = ?)")?.exists(params![id, user.admin, user.id])? {
            return Err(ApiError::not_found("This connection does not exist. It may have been ended."));
        }
        let apps = end(&tx, &id, &deploy::actor(&tx, &user)?, user.address, "somebody ended it on the page AI agents", false, app.now())?;
        tx.commit()?;
        ended(app, &conn, &apps)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}
