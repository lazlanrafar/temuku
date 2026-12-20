//! The alert log, which is also the state: each row knows whether its opening and its end were told.
//! Nothing here sends. `announce` moves what is due into the outbox, in the caller's transaction, so
//! mutes, restarts and retries all work from the same rows.
use crate::{
    api::ApiError,
    disk,
    monitor::{self, fullest_disk, label, pct, size, Server},
    notify, App,
};
use temuku_proto::Report;
use rusqlite::{params, types::Value as Sql, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::json;

/// An open alert resolves this many points below the limit, so a value on the limit sends no stream of messages.
pub const RESOLVE_MARGIN: f64 = 2.0;
const SOON_OPENS: f64 = 7.0;
const SOON_RESOLVES: f64 = 10.0;

// Values of open_state and resolve_state. 0 is waiting: a muted message stays there.
const SENT: i64 = 1;
const SKIPPED: i64 = 2;

pub fn open(conn: &Connection, server: &Server, kind: &str, subject: Option<&str>, message: String, now: i64) -> rusqlite::Result<String> {
    conn.prepare_cached("INSERT INTO alerts (server_id, kind, subject, message, opened_at, muted) VALUES (?, ?, ?, ?, ?, ?) RETURNING id")?
        .query_row(params![server.id, kind, subject, clip(message), now, server.muted_until > now], |r| r.get(0))
}

/// Ends an alert. The end is told only when the opening was.
pub fn resolve(conn: &Connection, id: &str, message: &str, now: i64) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "UPDATE alerts SET resolved_at = ?1, resolve_message = ?2,
           open_state = CASE open_state WHEN 1 THEN 1 ELSE 2 END,
           resolve_state = CASE open_state WHEN 1 THEN 0 ELSE 2 END
         WHERE id = ?3 AND resolved_at IS NULL",
    )?
    .execute(params![now, message, id])?;
    Ok(())
}

pub fn resolve_silently(conn: &Connection, id: &str, now: i64) -> rusqlite::Result<()> {
    resolve(conn, id, "", now)?;
    conn.prepare_cached("UPDATE alerts SET resolve_state = 2 WHERE id = ?")?.execute([&id])?;
    Ok(())
}

/// The open alert of a kind that a server has at most once.
pub fn find_open(conn: &Connection, server: &str, kind: &str) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT id FROM alerts WHERE server_id = ? AND kind = ? AND resolved_at IS NULL")?
        .query_row(params![server, kind], |r| r.get(0))
        .optional()
}

// ---- rules

/// Opens and resolves the cpu, mem, disk and disk_soon alerts of one server.
pub fn evaluate(conn: &Connection, server: &Server, report: &Report, now: i64, margin: f64) -> Result<(), ApiError> {
    let t = &server.thresholds;
    let disk = fullest_disk(report).map_or(0.0, |d| pct(d.used, d.total));
    for (kind, title, value, limit, hold) in [
        ("cpu", "cpu", f64::from(report.cpu_pct), t.cpu, 600),
        ("mem", "memory", pct(report.mem_used, report.mem_total), t.mem, 120),
        ("disk", "disk", disk, t.disk, 0),
    ] {
        let opened = find_open(conn, &server.id, kind)?;
        if value < limit {
            conn.prepare_cached("DELETE FROM over_limit WHERE server_id = ? AND kind = ?")?.execute(params![server.id, kind])?;
            if let Some(id) = opened.filter(|_| value < limit - margin) {
                resolve(conn, &id, &format!("{}: {title} is back to {value:.0}% (limit {limit}%).", server.name), now)?;
            }
        } else if opened.is_none() {
            conn.prepare_cached("INSERT OR IGNORE INTO over_limit (server_id, kind, since) VALUES (?, ?, ?)")?
                .execute(params![server.id, kind, now])?;
            let since: i64 = conn
                .prepare_cached("SELECT since FROM over_limit WHERE server_id = ? AND kind = ?")?
                .query_row(params![server.id, kind], |r| r.get(0))?;
            if now - since >= hold {
                let held = if hold > 0 { format!(" for {}", duration(hold)) } else { String::new() };
                let largest = largest(conn, &server.id, kind, report)?;
                open(conn, server, kind, None, format!("{}: {title} {value:.0}% used{held} (limit {limit}%).{largest}", server.name), now)?;
                conn.prepare_cached("DELETE FROM over_limit WHERE server_id = ? AND kind = ?")?.execute(params![server.id, kind])?;
            }
        }
    }
    disk_soon(conn, server, report, disk, now)
}

fn disk_soon(conn: &Connection, server: &Server, report: &Report, disk: f64, now: i64) -> Result<(), ApiError> {
    let soon = find_open(conn, &server.id, "disk_soon")?;
    if find_open(conn, &server.id, "disk")?.is_some() {
        // The disk alert says it all; "no longer about to fill up" would be wrong here.
        if let Some(id) = soon {
            resolve_silently(conn, &id, now)?;
        }
        return Ok(());
    }
    match (soon, server.disk_full_days) {
        (None, Some(days)) if days <= SOON_OPENS => {
            let left = if days < 1.5 { "a day".into() } else { format!("{days:.0} days") };
            let largest = largest(conn, &server.id, "disk", report)?;
            let text = format!("{}: disk will be full in about {left} at the recent pace ({disk:.0}% used).{largest}", server.name);
            open(conn, server, "disk_soon", None, text, now)?;
        }
        (Some(id), days) if days.is_none_or(|d| d >= SOON_RESOLVES) => {
            resolve(conn, &id, &format!("{}: disk is no longer about to fill up ({disk:.0}% used).", server.name), now)?;
        }
        _ => {}
    }
    Ok(())
}

fn largest(conn: &Connection, id: &str, kind: &str, report: &Report) -> Result<String, ApiError> {
    let name = match kind {
        "cpu" => report.groups.iter().max_by(|a, b| a.cpu_pct.total_cmp(&b.cpu_pct)).map(|g| format!("{} {:.0}%", label(g), g.cpu_pct)),
        "mem" => report.groups.iter().max_by_key(|g| g.mem_bytes).map(|g| format!("{} {}", label(g), size(g.mem_bytes))),
        _ => disk::latest(conn, id)?.and_then(|u| u.items.into_iter().max_by_key(|i| i.bytes)).map(|i| disk::describe(&i)),
    };
    Ok(name.map(|n| format!(" Largest: {n}")).unwrap_or_default())
}

/// Runs every few seconds: ends mutes, opens the offline alerts and tells what is due.
/// `app.started` is when this hub came up: agents could not report before it, so they get the full time from then on.
pub fn tick(app: &App, now: i64) -> Result<(), ApiError> {
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    let hub_mute_ended = tx.execute("UPDATE settings SET muted_until = 0 WHERE muted_until BETWEEN 1 AND ?", [&now])? > 0;
    let mut changed = Vec::new();
    for server in monitor::servers(&tx, None)? {
        let own_mute_ended = tx
            .prepare_cached("UPDATE servers SET muted_until = 0 WHERE id = ? AND muted_until BETWEEN 1 AND ?")?
            .execute(params![server.id, now])?
            > 0;
        let mut change = hub_mute_ended || own_mute_ended;
        if let Some(seen) = server.last_seen {
            if now - seen.max(app.started) >= server.thresholds.offline_secs && find_open(&tx, &server.id, "offline")?.is_none() {
                open(&tx, &server, "offline", None, format!("{}: offline, no report for {}.", server.name, duration(now - seen)), now)?;
                change = true;
            }
        }
        if change {
            changed.push(monitor::load_summary(&tx, server, now)?);
        }
    }
    announce(&tx, now)?;
    tx.commit()?;
    changed.iter().for_each(|s| app.publish(s));
    Ok(())
}

// ---- telling

struct Due {
    id: String,
    server_id: String,
    server: String,
    kind: String,
    subject: Option<String>,
    message: String,
    resolve_message: String,
    opened_at: i64,
    resolved_at: Option<i64>,
}

/// Queues every message that waits and is not muted. App alerts of one server share a message.
pub fn announce(conn: &Connection, now: i64) -> Result<(), ApiError> {
    let mut due: Vec<Due> = conn
        .prepare_cached(
            "SELECT a.id, a.server_id, s.name, a.kind, a.subject, a.message, a.resolve_message, a.opened_at, a.resolved_at
             FROM alerts a JOIN servers s ON s.id = a.server_id
             WHERE (a.open_state = 0 OR (a.resolved_at IS NOT NULL AND a.resolve_state = 0))
               AND s.muted_until <= ?1 AND (SELECT muted_until FROM settings) <= ?1
             ORDER BY coalesce(a.resolved_at, a.opened_at), a.kind <> 'offline', a.rowid",
        )?
        .query_map([&now], |r| {
            Ok(Due {
                id: r.get(0)?,
                server_id: r.get(1)?,
                server: r.get(2)?,
                kind: r.get(3)?,
                subject: r.get(4)?,
                message: r.get(5)?,
                resolve_message: r.get(6)?,
                opened_at: r.get(7)?,
                resolved_at: r.get(8)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    while !due.is_empty() {
        let first = due.remove(0);
        let mut group = Vec::new();
        if first.kind == "app" {
            (group, due) = due
                .into_iter()
                .partition(|d| d.kind == "app" && d.server_id == first.server_id && d.resolved_at.is_some() == first.resolved_at.is_some());
        }
        group.insert(0, first);
        tell(conn, &group, now)?;
    }
    Ok(())
}

fn tell(conn: &Connection, group: &[Due], now: i64) -> Result<(), ApiError> {
    let first = &group[0];
    let opened = first.resolved_at.is_none();
    let subjects: Vec<&str> = group.iter().filter_map(|d| d.subject.as_deref()).collect();
    let message = match (group.len(), opened) {
        (1, true) => first.message.clone(),
        (1, false) => first.resolve_message.clone(),
        (n, opened) => {
            let state = if opened { "down" } else { "running again" };
            let names = subjects.iter().take(10).copied().collect::<Vec<_>>().join(", ");
            let more = if n > 10 { format!(" and {} more", n - 10) } else { String::new() };
            clip(format!("{}: {n} apps are {state}: {names}{more}.", first.server))
        }
    };
    let event = json!({
        "event": if opened { "opened" } else { "resolved" },
        "kind": first.kind,
        "server": first.server,
        "subject": (!subjects.is_empty()).then(|| subjects.join(", ")),
        "message": message,
        "at": first.resolved_at.unwrap_or(first.opened_at),
    });
    let state = if notify::queue(conn, &event, None, now)? > 0 { SENT } else { SKIPPED };
    for d in group {
        if opened {
            conn.prepare_cached("UPDATE alerts SET open_state = ?, message = ? WHERE id = ?")?.execute(params![state, message, d.id])?;
        } else {
            conn.prepare_cached("UPDATE alerts SET resolve_state = ? WHERE id = ?")?.execute(params![state, d.id])?;
        }
    }
    Ok(())
}

/// Discord takes 2000 characters.
pub fn clip(text: String) -> String {
    if text.chars().count() > 1500 { text.chars().take(1500).chain(['…']).collect() } else { text }
}

pub fn duration(secs: i64) -> String {
    let (n, unit) = match secs {
        s if s < 120 => (s, "second"),
        s if s < 7200 => (s / 60, "minute"),
        s if s < 172_800 => (s / 3600, "hour"),
        s => (s / 86_400, "day"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

// ---- log

#[derive(Serialize)]
pub struct AlertEvent {
    id: String,
    server_id: String,
    server_name: String,
    kind: String,
    subject: Option<String>,
    message: String,
    opened_at: i64,
    resolved_at: Option<i64>,
    muted: bool,
}

#[derive(Serialize)]
pub struct AlertPage {
    items: Vec<AlertEvent>,
    next: Option<String>,
}

/// `viewer` limits the log to the servers that user may see.
/// The newest first. `before` is an alert of the page before.
pub fn page(conn: &Connection, viewer: Option<&str>, server: Option<&str>, open: bool, before: Option<&str>, limit: usize) -> rusqlite::Result<AlertPage> {
    let mine = if viewer.is_some() { "a.server_id IN (SELECT server_id FROM visible WHERE user_id = ?) AND" } else { "" };
    let filter = if server.is_some() { "a.server_id = ? AND" } else { "" };
    let open = if open { "a.resolved_at IS NULL AND" } else { "" };
    let ids = viewer.into_iter().chain(server).map(|id| Sql::from(id.to_string()));
    let args = ids.chain([Sql::from(before.map(String::from)), Sql::from(before.map(String::from)), Sql::from(limit as i64 + 1)]);
    let mut items: Vec<AlertEvent> = conn
        .prepare_cached(&format!(
            "SELECT a.id, a.server_id, s.name, a.kind, a.subject, a.message, a.opened_at, a.resolved_at, a.muted
             FROM alerts a JOIN servers s ON s.id = a.server_id WHERE {mine} {filter} {open}
               (? IS NULL OR (a.opened_at, a.rowid) < (SELECT opened_at, rowid FROM alerts WHERE id = ?)) ORDER BY a.opened_at DESC, a.rowid DESC LIMIT ?"
        ))?
        .query_map(rusqlite::params_from_iter(args), |r| {
            Ok(AlertEvent {
                id: r.get(0)?,
                server_id: r.get(1)?,
                server_name: r.get(2)?,
                kind: r.get(3)?,
                subject: r.get(4)?,
                message: r.get(5)?,
                opened_at: r.get(6)?,
                resolved_at: r.get(7)?,
                muted: r.get(8)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    let more = items.len() > limit;
    items.truncate(limit);
    let next = items.last().filter(|_| more).map(|e| e.id.clone());
    Ok(AlertPage { items, next })
}
