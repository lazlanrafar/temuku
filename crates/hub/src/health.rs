//! Alerts of apps that run but do not work: one per app, 2 minutes after its deployer first said so, until the app was well
//! for 2 minutes. An app that is stopped, removed or replaced on purpose ends it at once. The hub counts by its own clock,
//! from what is stored with the app, so its restart changes nothing. It only tells: nothing is restarted or rolled back.
use crate::{alerts, api::ApiError, deploy, deploy::Row, deployer, monitor, App};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use temuku_proto::deploy::{AppState, Failing};

/// Failing before an alert opens, and well before it ends.
const HOLD: i64 = 120;

/// Kept with an app from its first failure until it is well and no alert is open.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Watch {
    pub failing: Failing,
    /// Whose container fails.
    job: Option<String>,
    /// When the hub first heard of it, and since when the app is well again while its alert is open.
    heard: i64,
    well: Option<i64>,
}

/// What the deployer said just now, with its `status` in the words of the hub. Returns what to keep, and whether an alert
/// ended.
pub fn hear(conn: &Connection, server: &monitor::Server, row: &Row, status: &str, state: Option<&AppState>, now: i64) -> Result<(Option<Watch>, bool), ApiError> {
    let job = state.and_then(|s| s.job.as_deref()).map(String::from);
    let (mut watch, mut ended) = (row.failing.clone(), false);
    if watch.as_ref().is_some_and(|w| w.job.is_some() && job.is_some() && w.job != job) {
        ended = end(conn, server, row, "was replaced by another version", now)?;
        watch = None;
    }
    let open = watch.is_some() && open_alert(conn, &row.id)?.is_some();
    match (status, &mut watch) {
        ("failing", watch) => {
            // A deployer before 1.5.0 says only what Docker shows.
            let said = state.and_then(|s| s.failing.clone()).unwrap_or(Failing { why: "Docker starts its container again, or calls it unhealthy".into(), since: now });
            let failing = Failing { why: deploy::plain(&said.why), since: said.since.min(now) };
            match watch {
                Some(w) => {
                    let since = w.failing.since.min(failing.since);
                    (w.failing, w.well) = (Failing { since, ..failing }, None);
                }
                None => *watch = Some(Watch { failing, job, heard: now, well: None }),
            }
        }
        ("running", Some(w)) if open => w.well = w.well.or(Some(now)),
        // One that ended by itself is not well.
        ("stopped", Some(w)) if open => w.well = None,
        ("running" | "stopped", watch) => *watch = None,
        // Nobody knows.
        _ => {}
    }
    Ok((watch, ended))
}

/// Opens and ends the alerts whose time has come. What a deployer that is away said last proves nothing about now, and
/// there is an alert for a server that is away.
pub fn tick(app: &App, now: i64) -> Result<(), ApiError> {
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    let mut changed = vec![];
    for row in deploy::failing(&tx)? {
        let Some(watch) = row.failing.as_ref().filter(|_| deployer::connected(app, &row.server_id)) else { continue };
        let server = monitor::server(&tx, &row.server_id)?;
        let told = match open_alert(&tx, &row.id)? {
            Some(_) => {
                let how = match row.status.as_str() {
                    "stopped" if stopped_by_us(&tx, &row.id)? => "was stopped",
                    "running" if watch.well.is_some_and(|t| now - t >= HOLD) => "works again",
                    _ => continue,
                };
                tx.prepare_cached("UPDATE deploy_apps SET failing = 'null' WHERE id = ?")?.execute([&row.id])?;
                end(&tx, &server, &row, how, now)?
            }
            None => row.status == "failing" && now - watch.heard >= HOLD && !missing(&tx, &row)? && {
                let text = format!("{}: {} is failing for {}: {}.", server.name, row.title(), alerts::duration(HOLD), watch.failing.why);
                let id = alerts::open(&tx, &server, "health", Some(&row.title()), text, now)?;
                tx.prepare_cached("UPDATE deploy_apps SET health_alert = ? WHERE id = ?")?.execute(params![id, row.id])?;
                true
            },
        };
        if told {
            changed.push(monitor::load_summary(&tx, server, now)?);
        }
    }
    tx.commit()?;
    changed.iter().for_each(|s| app.publish(s));
    Ok(())
}

fn end(conn: &Connection, server: &monitor::Server, row: &Row, how: &str, now: i64) -> Result<bool, ApiError> {
    let Some(id) = open_alert(conn, &row.id)? else { return Ok(false) };
    alerts::resolve(conn, &id, &format!("{}: {} {how}.", server.name, row.title()), now)?;
    Ok(true)
}

fn open_alert(conn: &Connection, app: &str) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT a.id FROM deploy_apps d JOIN alerts a ON a.id = d.health_alert WHERE d.id = ? AND a.resolved_at IS NULL")?
        .query_row([&app], |r| r.get(0))
        .optional()
}

/// The app is being removed, and its alert with it.
pub fn forget(conn: &Connection, app: &str, now: i64) -> rusqlite::Result<()> {
    open_alert(conn, app)?.map_or(Ok(()), |id| alerts::resolve_silently(conn, &id, now))
}

fn stopped_by_us(conn: &Connection, app: &str) -> rusqlite::Result<bool> {
    let last: Option<String> =
        conn.prepare_cached("SELECT kind FROM deploys WHERE app_id = ? AND status = 'succeeded' ORDER BY created_at DESC, rowid DESC LIMIT 1")?.query_row([&app], |r| r.get(0)).optional()?;
    Ok(last.as_deref() == Some("stop"))
}

/// How the agent calls the containers of an app, see `apps.rs`.
const LABEL: &str = "'Temuku / ' || d.slug";

/// Whether the app watch has an open alert, because the app is missing from the reports of its server.
fn missing(conn: &Connection, row: &Row) -> rusqlite::Result<bool> {
    conn.prepare_cached(&format!("SELECT 1 FROM deploy_apps d JOIN apps a ON a.server_id = d.server_id AND a.label = {LABEL} WHERE d.id = ? AND a.alert_id IS NOT NULL"))?.exists([&row.id])
}

/// Whether an app that is missing has an open alert here.
pub fn told(conn: &Connection, server: &str, label: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached(&format!("SELECT 1 FROM deploy_apps d JOIN alerts a ON a.id = d.health_alert WHERE d.server_id = ? AND {LABEL} = ? AND a.resolved_at IS NULL"))?.exists([server, label])
}
