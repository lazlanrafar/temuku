//! Who logged in, and who changed users, settings, servers and tokens. Names and addresses, never a value. What happens
//! to apps is in `deploy_activity` and not here again. Nobody can fill the disk with it, nor push out what is older: each
//! person and all strangers together have a number of entries a day, and what is beyond it is said once and left out.
use crate::{alerts::clip, api::ApiError, auth::User, db::DAY, deploy::actor, App, Shared};
use axum::{
    extract::{Query, State},
    Json,
};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

/// Of one person within 24 hours.
const MAX_A_DAY: i64 = 200;
/// Logins that failed, of all addresses together.
const MAX_FAILED_A_DAY: i64 = 100;
/// One entry says it for all that fail from an address in this time.
const QUIET: i64 = 15 * 60;
const PAGE: i64 = 100;
const KEPT: i64 = 90 * DAY;

/// Somebody who can run programs on the computer of the hub.
pub const CONSOLE: &str = "the command line";

/// Entries of the last 24 hours that count for `user`: an id, '' for strangers.
fn today(conn: &Connection, user: &str, now: i64) -> rusqlite::Result<i64> {
    conn.prepare_cached("SELECT count(*) FROM audit WHERE user_id = ? AND at > ?")?.query_row(params![user, now - DAY], |r| r.get(0))
}

/// '' when there is none, as for what the hub did by itself.
fn shown(address: Option<IpAddr>) -> String {
    match address {
        // `auth::network` left only the first half.
        Some(IpAddr::V6(ip)) => format!("{ip}/64"),
        Some(ip) => ip.to_string(),
        None => String::new(),
    }
}

fn add(conn: &Connection, user: &str, by: &str, address: &str, what: &str, now: i64) -> rusqlite::Result<()> {
    conn.prepare_cached("INSERT INTO audit (user_id, at, by, address, what) VALUES (?, ?, ?, ?, ?)")?.execute(params![user, now, by, address, clip(what.into())]).map(drop)
}

/// Call it in the transaction of the change. `user` is an id, or `CONSOLE`; `by` is what people read.
pub fn record(conn: &Connection, user: &str, by: &str, address: Option<IpAddr>, what: &str, now: i64) -> rusqlite::Result<()> {
    let address = &shown(address);
    match today(conn, user, now)? {
        n if n < MAX_A_DAY => add(conn, user, by, address, what, now),
        MAX_A_DAY => add(conn, user, by, address, "did 200 things within 24 hours; what comes after them is not listed", now),
        _ => Ok(()),
    }
}

/// As above, for whoever sends the request.
pub fn note(conn: &Connection, user: &User, what: &str, now: i64) -> rusqlite::Result<()> {
    record(conn, &user.id, &actor(conn, user)?, user.address, what, now)
}

/// Without the name that was typed: people type their password there by mistake.
pub fn login_failed(app: &App, address: IpAddr) -> Result<(), ApiError> {
    let (conn, now, address) = (app.conn(), app.now(), shown(Some(address)));
    let told = "SELECT 1 FROM audit WHERE user_id = '' AND at > ? AND address = ?";
    if conn.prepare_cached(told)?.exists(params![now - QUIET, address])? {
        return Ok(());
    }
    match today(&conn, "", now)? {
        n if n < MAX_FAILED_A_DAY => add(&conn, "", "", &address, "a login failed", now)?,
        MAX_FAILED_A_DAY => add(&conn, "", "", "", "logins failed from 100 addresses within 24 hours; what comes after them is not listed", now)?,
        _ => {}
    }
    Ok(())
}

pub fn forget_old(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM audit WHERE at < ?", [now - KEPT]).map(drop)
}

#[derive(Serialize)]
pub struct Entry {
    id: String,
    at: i64,
    by: String,
    address: String,
    what: String,
}

#[derive(Deserialize)]
pub struct Before {
    before: Option<String>,
}

/// The newest first, or those before the entry `before`.
pub async fn list(State(app): State<Shared>, Query(q): Query<Before>) -> Result<Json<Vec<Entry>>, ApiError> {
    app.blocking(move |app| {
        let conn = app.conn();
        let mut page = conn.prepare_cached(
            "SELECT id, at, by, address, what FROM audit WHERE ?1 IS NULL OR (at, rowid) < (SELECT at, rowid FROM audit WHERE id = ?1) ORDER BY at DESC, rowid DESC LIMIT ?2",
        )?;
        let entries = page.query_map(params![q.before, PAGE], |r| Ok(Entry { id: r.get(0)?, at: r.get(1)?, by: r.get(2)?, address: r.get(3)?, what: r.get(4)? }))?;
        Ok(Json(entries.collect::<Result<_, _>>()?))
    })
    .await
}
