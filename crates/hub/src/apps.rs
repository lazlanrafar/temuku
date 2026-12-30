//! App watch: which apps a server runs, and an alert when a watched one goes missing.
use crate::{
    alerts::{self, duration},
    api::ApiError,
    health,
    monitor::{Server, MAX_GROUPS},
};
use temuku_proto::{Group, GroupKind, Report};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::HashMap;

/// Seconds an app must be missing from reports.
const DOWN_AFTER: i64 = 300;
/// Seconds a Coolify app must be there before it is watched by itself.
const WATCH_AFTER: i64 = 1800;
pub const MAX_APPS: usize = 500;

struct Row {
    id: String,
    label: String,
    /// None: nobody decided yet.
    watched: Option<bool>,
    last_seen: i64,
    up_since: i64,
    /// None while it runs. Stops counting at DOWN_AFTER.
    missing_secs: Option<i64>,
    alert_id: Option<String>,
}

/// A Coolify app keeps its key over deploys, its container gets a new name each time.
/// Every Coolify key has a slash and no container or unit name does, so the two never mix.
fn identity(g: &Group) -> (String, String) {
    match (g.kind, g.app.as_deref().filter(|a| !a.is_empty())) {
        (GroupKind::Coolify, Some(app)) => match g.project.as_deref().filter(|p| !p.is_empty()) {
            Some(project) => (format!("{project}/{app}"), format!("{project} / {app}")),
            None => (format!("/{app}"), app.into()),
        },
        _ => (g.name.clone(), g.name.clone()),
    }
}

fn kind_name(kind: GroupKind) -> &'static str {
    match kind {
        GroupKind::Coolify => "coolify",
        GroupKind::Container => "container",
        GroupKind::Service => "service",
    }
}

/// The agent sends the short id of a container that Docker has not named yet.
fn unnamed(g: &Group) -> bool {
    g.kind == GroupKind::Container && g.name.len() == 12 && g.name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Takes in one report. `server.last_seen` is still the time of the report before it;
/// `fresh` says the server was away, so every count starts again.
pub fn update(conn: &Connection, server: &Server, report: &Report, now: i64, fresh: bool) -> Result<(), ApiError> {
    if fresh {
        conn.prepare_cached("UPDATE apps SET missing_secs = 0 WHERE server_id = ? AND missing_secs IS NOT NULL AND alert_id IS NULL")?
            .execute([server.id.clone()])?;
        conn.prepare_cached("UPDATE apps SET up_since = ? WHERE server_id = ? AND missing_secs IS NULL")?.execute(params![now, server.id])?;
    }
    let present: HashMap<String, (&'static str, String)> = report
        .groups
        .iter()
        .filter(|g| !unnamed(g))
        .map(|g| {
            let (key, label) = identity(g);
            (key, (kind_name(g.kind), label))
        })
        .collect();
    // A missing app proves nothing when the report itself may have left it out.
    let complete = !report.groups.is_empty() && report.groups.len() < MAX_GROUPS && !report.groups.iter().any(unnamed);
    let known: HashMap<String, Row> = conn
        .prepare_cached("SELECT key, id, label, watched, last_seen, up_since, missing_secs, alert_id FROM apps WHERE server_id = ?")?
        .query_map([server.id.clone()], |r| {
            let row = Row {
                id: r.get(1)?,
                label: r.get(2)?,
                watched: r.get(3)?,
                last_seen: r.get(4)?,
                up_since: r.get(5)?,
                missing_secs: r.get(6)?,
                alert_id: r.get(7)?,
            };
            Ok((r.get(0)?, row))
        })?
        .collect::<Result<_, _>>()?;

    for (key, app) in &known {
        let Some((kind, _)) = present.get(key) else { continue };
        if let Some(missing) = app.missing_secs {
            if let Some(ref alert) = app.alert_id {
                let text = format!("{}: {} is running again after {}.", server.name, app.label, duration(now - app.last_seen));
                alerts::resolve(conn, alert, &text, now)?;
            }
            // A short gap, such as a deploy, does not restart the 30 minutes.
            let up_since = if missing >= DOWN_AFTER || fresh { now } else { app.up_since };
            conn.prepare_cached("UPDATE apps SET missing_secs = NULL, alert_id = NULL, last_seen = ?, up_since = ? WHERE id = ?")?
                .execute(params![now, up_since, app.id])?;
        } else if *kind == "coolify" && app.watched.is_none() && now - app.up_since >= WATCH_AFTER {
            conn.prepare_cached("UPDATE apps SET watched = 1 WHERE id = ?")?.execute([app.id.clone()])?;
        }
    }
    if complete {
        let gap = now - server.last_seen.unwrap_or(now);
        let usual = (3 * i64::from(report.interval_secs)).clamp(30, server.thresholds.offline_secs.max(30));
        let step = if fresh || gap > usual { 0 } else { gap.max(0) };
        let mut missing: Vec<&Row> = known.iter().filter(|(key, _)| !present.contains_key(*key)).map(|(_, app)| app).collect();
        missing.sort_by(|a, b| a.label.cmp(&b.label));
        for app in missing {
            count_missing(conn, server, app, step, now)?;
        }
    }
    // Last, so that a full list can make room with what this report showed to be gone.
    let mut count = known.len();
    for (key, (kind, label)) in present.iter().filter(|(key, _)| !known.contains_key(*key)) {
        if count < MAX_APPS {
            count += 1;
        } else if !forget_oldest(conn, &server.id)? {
            break;
        }
        conn.prepare_cached("INSERT INTO apps (server_id, key, kind, label, last_seen, up_since) VALUES (?, ?, ?, ?, ?, ?)")?
            .execute(params![server.id, key, kind, label, now, now])?;
    }
    Ok(())
}

fn count_missing(conn: &Connection, server: &Server, app: &Row, step: i64, now: i64) -> Result<(), ApiError> {
    let secs = match app.missing_secs {
        None => {
            let last_seen = server.last_seen.unwrap_or(now);
            conn.prepare_cached("UPDATE apps SET missing_secs = 0, last_seen = ? WHERE id = ?")?.execute(params![last_seen, app.id])?;
            0
        }
        Some(DOWN_AFTER) => DOWN_AFTER,
        Some(secs) => {
            let secs = (secs + step).min(DOWN_AFTER);
            conn.prepare_cached("UPDATE apps SET missing_secs = ? WHERE id = ?")?.execute(params![secs, app.id])?;
            secs
        }
    };
    // One that kept stopping until Docker gave up has an alert already.
    if secs >= DOWN_AFTER && app.watched == Some(true) && app.alert_id.is_none() && !health::told(conn, &server.id, &app.label)? {
        let text = format!("{}: {} is down, missing from reports for {}.", server.name, app.label, duration(DOWN_AFTER));
        let alert = alerts::open(conn, server, "app", Some(&app.label), text, now)?;
        conn.prepare_cached("UPDATE apps SET alert_id = ? WHERE id = ?")?.execute(params![alert, app.id])?;
    }
    Ok(())
}

/// One-off containers fill the list, so the one that is gone the longest makes room.
fn forget_oldest(conn: &Connection, server: &str) -> rusqlite::Result<bool> {
    let forgotten = conn
        .prepare_cached(
            "DELETE FROM apps WHERE id = (SELECT id FROM apps WHERE server_id = ? AND watched IS NOT 1 AND missing_secs IS NOT NULL
             ORDER BY last_seen LIMIT 1)",
        )?
        .execute([&server])?;
    Ok(forgotten > 0)
}

#[derive(Serialize)]
pub struct WatchedApp {
    key: String,
    kind: String,
    label: String,
    running: bool,
    watched: bool,
    last_seen: i64,
    /// Set while its alert is open.
    down_since: Option<i64>,
}

pub fn list(conn: &Connection, server: &Server) -> rusqlite::Result<Vec<WatchedApp>> {
    let mut apps: Vec<WatchedApp> = conn
        .prepare_cached("SELECT key, kind, label, missing_secs IS NULL, watched IS 1, last_seen, alert_id IS NOT NULL FROM apps WHERE server_id = ?")?
        .query_map([server.id.clone()], |r| {
            let (running, seen): (bool, i64) = (r.get(3)?, r.get(5)?);
            Ok(WatchedApp {
                key: r.get(0)?,
                kind: r.get(1)?,
                label: r.get(2)?,
                running,
                watched: r.get(4)?,
                // The row is written only when something changes.
                last_seen: if running { server.last_seen.unwrap_or(seen) } else { seen },
                down_since: r.get::<_, bool>(6)?.then_some(seen),
            })
        })?
        .collect::<Result<_, _>>()?;
    apps.sort_by_cached_key(|a| (a.down_since.is_none(), a.label.to_lowercase(), a.key.clone()));
    Ok(apps)
}

pub fn watch(conn: &Connection, server: &Server, key: &str, watched: bool, now: i64) -> Result<(), ApiError> {
    let (id, before, alert): (String, Option<bool>, Option<String>) = conn
        .prepare_cached("SELECT id, watched, alert_id FROM apps WHERE server_id = ? AND key = ?")?
        .query_row(params![server.id, key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?
        .ok_or_else(|| ApiError::not_found("This app is not known on this server. Reload the list."))?;
    if before == Some(watched) {
        return Ok(());
    }
    if let Some(alert) = alert {
        alerts::resolve_silently(conn, &alert, now)?;
    }
    // An app that is already gone gets the full 5 minutes from here.
    conn.execute(
        "UPDATE apps SET watched = ?, alert_id = NULL, missing_secs = iif(missing_secs IS NULL, NULL, 0) WHERE id = ?",
        params![watched, id],
    )?;
    Ok(())
}
