//! Server state: ingesting reports and summaries.
use crate::{alerts, api::ApiError, apps, auth::User, disk, projects, App};
use flate2::read::GzDecoder;
use temuku_proto::{Group, Report, PROTOCOL};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, io::Read};

pub const MAX_INFLATED: u64 = 8 * 1024 * 1024;
/// Largest integer a browser reads exactly.
const MAX_INT: u64 = 1 << 53;
/// Container samples, written this often. Each container's row lands on a page of its own,
/// so every minute cost about 700 MB of WAL a day with 90 containers; the page shows live data while it is open.
const GROUP_SAMPLE_SECS: i64 = 300;
pub const MAX_GROUPS: usize = 500;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Thresholds {
    pub cpu: f64,
    pub mem: f64,
    pub disk: f64,
    pub offline_secs: i64,
}

pub struct Server {
    pub id: String,
    pub name: String,
    pub created_at: i64,
    pub last_seen: Option<i64>,
    groups_at: i64,
    pub thresholds: Thresholds,
    /// The later of the server's own mute and the hub's. In the past when nothing is muted.
    pub muted_until: i64,
    pub disk_mount: Option<String>,
    pub disk_since: i64,
    pub disk_full_days: Option<f64>,
    /// Set by the owner; '' when not.
    pub public_address: String,
    /// What the deployer found.
    found_addresses: Vec<String>,
}

impl Server {
    /// Where its DNS records point: the address the owner set, else those the deployer found.
    pub fn addresses(&self) -> Vec<String> {
        if self.public_address.is_empty() { self.found_addresses.clone() } else { vec![self.public_address.clone()] }
    }
}

const SERVER_COLUMNS: &str =
    "SELECT id, name, created_at, last_seen, groups_at, cpu_limit, mem_limit, disk_limit, offline_secs,
       max(muted_until, (SELECT muted_until FROM settings)), disk_mount, disk_since, disk_full_days, public_address,
       coalesce((SELECT addresses FROM deployers d WHERE d.server_id = servers.id), '[]') FROM servers";

fn server_row(r: &Row) -> rusqlite::Result<Server> {
    Ok(Server {
        id: r.get(0)?,
        name: r.get(1)?,
        created_at: r.get(2)?,
        last_seen: r.get(3)?,
        groups_at: r.get(4)?,
        thresholds: Thresholds { cpu: r.get(5)?, mem: r.get(6)?, disk: r.get(7)?, offline_secs: r.get(8)? },
        muted_until: r.get(9)?,
        disk_mount: r.get(10)?,
        disk_since: r.get(11)?,
        disk_full_days: r.get(12)?,
        public_address: r.get(13)?,
        found_addresses: serde_json::from_str(&r.get::<_, String>(14)?).unwrap_or_default(),
    })
}

/// Every server, or only those the viewer may see.
pub fn servers(conn: &Connection, viewer: Option<&str>) -> rusqlite::Result<Vec<Server>> {
    conn.prepare_cached(&format!(
        "{SERVER_COLUMNS} WHERE ?1 IS NULL OR id IN (SELECT server_id FROM visible WHERE user_id = ?1) ORDER BY name COLLATE NOCASE, rowid"
    ))?
    .query_map([&viewer], server_row)?
    .collect()
}

/// For the paths a viewer can call. A server they may not see answers like one that does not exist.
pub fn server_for(conn: &Connection, user: &User, id: &str) -> Result<Server, ApiError> {
    if let Some(viewer) = user.viewer() {
        if !conn.prepare_cached("SELECT 1 FROM visible WHERE user_id = ? AND server_id = ?")?.exists([&viewer, &id])? {
            return Err(no_server());
        }
    }
    server(conn, id)
}

fn no_server() -> ApiError {
    ApiError::not_found("This server does not exist. It may have been deleted.")
}

pub fn server(conn: &Connection, id: &str) -> Result<Server, ApiError> {
    conn.prepare_cached(&format!("{SERVER_COLUMNS} WHERE id = ?"))?
        .query_row([&id], server_row)
        .optional()?
        .ok_or_else(no_server)
}

pub fn server_by_token(conn: &Connection, hash: &[u8; 32]) -> Result<Server, ApiError> {
    conn.prepare_cached(&format!("{SERVER_COLUMNS} WHERE token_hash = ?"))?
        .query_row(params![hash], server_row)
        .optional()?
        .ok_or_else(|| ApiError::unauthorized("invalid_token", "The agent token is unknown or revoked. Run the install command from the hub again."))
}

pub fn stored<T: serde::de::DeserializeOwned>(conn: &Connection, sql: &str, id: &str) -> Result<Option<T>, ApiError> {
    let json: Option<String> = conn.prepare_cached(sql)?.query_row([&id], |r| r.get(0)).optional()?;
    json.map(|j| serde_json::from_str(&j)).transpose().map_err(|e| ApiError::internal("stored report", e))
}

pub fn latest_report(conn: &Connection, id: &str) -> Result<Option<Report>, ApiError> {
    stored(conn, "SELECT json FROM latest_report WHERE server_id = ?", id)
}

// ---- summary

#[derive(Serialize)]
pub struct Top {
    name: String,
    cpu_pct: f32,
    mem_bytes: u64,
}

#[derive(Serialize)]
pub struct Summary {
    pub id: String,
    pub name: String,
    pub status: &'static str,
    last_seen: Option<i64>,
    created_at: i64,
    agent_version: Option<String>,
    outdated: bool,
    cpu_pct: Option<f32>,
    mem_used: Option<u64>,
    mem_total: Option<u64>,
    disk_used: Option<u64>,
    disk_total: Option<u64>,
    top: Option<Top>,
    pub alerts: Vec<String>,
    apps_down: Vec<String>,
    disk_full_days: Option<f64>,
    muted_until: Option<i64>,
    pub thresholds: Thresholds,
    /// Where DNS records of its domains point.
    addresses: Vec<String>,
    /// The address the owner set, '' when the found ones count.
    public_address: String,
}

pub fn summary(conn: &Connection, server: Server, report: Option<&Report>, now: i64) -> Result<Summary, ApiError> {
    let alerts: Vec<String> = conn
        .prepare_cached("SELECT DISTINCT kind FROM alerts WHERE server_id = ? AND resolved_at IS NULL ORDER BY kind")?
        .query_map([&server.id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let apps_down: Vec<String> = conn
        .prepare_cached("SELECT subject FROM alerts WHERE server_id = ? AND kind = 'app' AND resolved_at IS NULL ORDER BY subject")?
        .query_map([&server.id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    // Offline is exactly the open alert, so the status, the event and the message never disagree.
    let status = match server.last_seen {
        None => "pending",
        Some(_) if alerts.iter().any(|a| a == "offline") => "offline",
        Some(_) => "online",
    };
    let disk = report.and_then(fullest_disk);
    let addresses = server.addresses();
    Ok(Summary {
        id: server.id.to_string(),
        name: server.name,
        status,
        last_seen: server.last_seen,
        created_at: server.created_at,
        outdated: report.is_some_and(|r| older(&r.agent_version, crate::VERSION)),
        agent_version: report.map(|r| r.agent_version.clone()),
        cpu_pct: report.map(|r| r.cpu_pct),
        mem_used: report.map(|r| r.mem_used),
        mem_total: report.map(|r| r.mem_total),
        disk_used: disk.map(|d| d.used),
        disk_total: disk.map(|d| d.total),
        top: report.and_then(top),
        alerts,
        apps_down,
        disk_full_days: server.disk_full_days,
        muted_until: Some(server.muted_until).filter(|t| *t > now),
        addresses,
        thresholds: server.thresholds,
        public_address: server.public_address,
    })
}

/// The largest memory user.
pub fn top(r: &Report) -> Option<Top> {
    let g = r.groups.iter().max_by_key(|g| g.mem_bytes)?;
    Some(Top { name: label(g).into(), cpu_pct: g.cpu_pct, mem_bytes: g.mem_bytes })
}

pub fn load_summary(conn: &Connection, server: Server, now: i64) -> Result<Summary, ApiError> {
    let report = latest_report(conn, &server.id)?;
    summary(conn, server, report.as_ref(), now)
}

pub fn older(version: &str, than: &str) -> bool {
    let parse = |v: &str| v.split(['.', '-']).take(3).map(|n| n.parse().unwrap_or(0)).collect::<Vec<u32>>();
    parse(version) < parse(than)
}

/// Coolify container names carry a random suffix; the app name is the one people know.
pub fn label(g: &Group) -> &str {
    g.app.as_deref().unwrap_or(&g.name)
}

pub fn pct(used: u64, total: u64) -> f64 {
    if total == 0 { 0.0 } else { (used as f64 / total as f64 * 100.0).min(100.0) }
}

pub fn fullest_disk(r: &Report) -> Option<&temuku_proto::Disk> {
    r.disks.iter().max_by(|a, b| pct(a.used, a.total).total_cmp(&pct(b.used, b.total)))
}

// ---- ingest

pub fn inflate(gz: &[u8]) -> Result<Report, ApiError> {
    let mut json = Vec::new();
    GzDecoder::new(gz)
        .take(MAX_INFLATED + 1)
        .read_to_end(&mut json)
        .map_err(|_| ApiError::bad("invalid_report", "The body is not valid gzip."))?;
    if json.len() as u64 > MAX_INFLATED {
        return Err(ApiError::too_large("The report is larger than 8 MB after decompression."));
    }
    let mut report: Report = serde_json::from_slice(&json)
        .map_err(|e| ApiError::bad("invalid_report", format!("The report is not valid: {e}.")))?;
    clean(&mut report)?;
    Ok(report)
}

/// Bounds what one server can make the hub store. Long lists and names are cut, not refused:
/// an odd container name must not take a server offline.
fn clean(r: &mut Report) -> Result<(), ApiError> {
    if r.v == 0 || r.v > PROTOCOL {
        return Err(ApiError::bad("unsupported_protocol", "The agent is newer than the hub. Update the hub."));
    }
    r.groups.truncate(MAX_GROUPS);
    r.procs.truncate(100);
    r.disks.truncate(64);
    let floats = [&mut r.cpu_pct]
        .into_iter()
        .chain(r.groups.iter_mut().map(|g| &mut g.cpu_pct))
        .chain(r.procs.iter_mut().map(|p| &mut p.cpu_pct));
    for f in floats {
        if !f.is_finite() {
            return Err(ApiError::bad("invalid_report", "The report holds a number that is not finite."));
        }
        *f = f.clamp(0.0, 100.0);
    }
    if r.load.iter().any(|f| !f.is_finite()) {
        return Err(ApiError::bad("invalid_report", "The report holds a number that is not finite."));
    }
    for n in [&mut r.uptime_secs, &mut r.mem_total, &mut r.mem_used, &mut r.swap_total, &mut r.swap_used, &mut r.net_rx_bps, &mut r.net_tx_bps]
        .into_iter()
        .chain(r.disks.iter_mut().flat_map(|d| [&mut d.total, &mut d.used]))
        .chain(r.groups.iter_mut().map(|g| &mut g.mem_bytes))
        .chain(r.procs.iter_mut().map(|p| &mut p.mem_bytes))
        .chain(r.disk_usage.iter_mut().flat_map(|d| d.items.iter_mut().map(|i| &mut i.bytes)))
    {
        *n = (*n).min(MAX_INT);
    }
    if let Some(d) = &mut r.disk_usage {
        d.items.sort_by_key(|i| std::cmp::Reverse(i.bytes));
        d.items.truncate(500);
    }
    for s in [&mut r.agent_version, &mut r.hostname, &mut r.os, &mut r.arch, &mut r.kernel]
        .into_iter()
        .chain(r.disks.iter_mut().flat_map(|d| [&mut d.mount, &mut d.fs]))
        .chain(r.groups.iter_mut().flat_map(|g| [Some(&mut g.name), g.project.as_mut(), g.app.as_mut()]).flatten())
        .chain(r.procs.iter_mut().map(|p| &mut p.name))
        .chain(r.disk_usage.iter_mut().flat_map(|d| d.items.iter_mut().map(|i| &mut i.name)))
    {
        if s.len() > 256 || s.contains(char::is_control) {
            *s = s.chars().filter(|c| !c.is_control()).take(256).collect();
        }
    }
    let mut seen = HashSet::new();
    r.groups.retain(|g| seen.insert(g.name.clone()));
    Ok(())
}

/// Stores one report and returns the summary to publish. The token is checked again here, in the
/// transaction: it may have been revoked while the body was on its way.
pub fn ingest(app: &App, token_hash: &[u8; 32], mut report: Report, now: i64) -> Result<(), ApiError> {
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    let mut server = server_by_token(&tx, token_hash)?;
    let id = server.id.clone();
    if let Some(mut usage) = report.disk_usage.take() {
        usage.scanned_at = now;
        disk::save(&tx, &id, &usage)?;
    }
    // About 20 KB, so once a minute: readers other than the live page take a report up to a minute old.
    if server.last_seen.is_none_or(|seen| seen / 60 != now / 60) {
        tx.prepare_cached("INSERT OR REPLACE INTO latest_report VALUES (?, ?)")?.execute(params![id, to_json(&report)?])?;
    }
    let fullest = fullest_disk(&report);
    disk::track(&mut server, &report, fullest, now);
    let disk = fullest.map_or(0.0, |d| pct(d.used, d.total));
    tx.prepare_cached("INSERT OR REPLACE INTO samples (server_id, t, cpu, mem, disk, rx, tx) VALUES (?, ?, ?, ?, ?, ?, ?)")?.execute(
        params![id, now, report.cpu_pct, pct(report.mem_used, report.mem_total), disk, report.net_rx_bps as f64, report.net_tx_bps as f64],
    )?;
    if now - server.groups_at >= GROUP_SAMPLE_SECS || now < server.groups_at {
        server.groups_at = now;
        for g in &report.groups {
            let known = tx
                .prepare_cached("SELECT id FROM groups WHERE server_id = ? AND name = ?")?
                .query_row(params![id, g.name], |r| r.get::<_, String>(0))
                .optional()?;
            let group = match known {
                Some(group) => group,
                None => tx.prepare_cached("INSERT INTO groups (server_id, name) VALUES (?, ?) RETURNING id")?.query_row(params![id, g.name], |r| r.get::<_, String>(0))?,
            };
            tx.prepare_cached("INSERT OR REPLACE INTO group_samples (group_id, t, cpu, mem) VALUES (?, ?, ?, ?)")?
                .execute(params![group, now, g.cpu_pct, g.mem_bytes as f64])?;
        }
    }
    let mut fresh = server.last_seen.is_none_or(|seen| now - seen > server.thresholds.offline_secs);
    if let Some(offline) = alerts::find_open(&tx, &id, "offline")? {
        fresh = true;
        let away = alerts::duration(now - server.last_seen.unwrap_or(now));
        alerts::resolve(&tx, &offline, &format!("{}: online again after {away}.", server.name), now)?;
    }
    if fresh {
        // Nothing was measured in the gap, so "over the limit for 10 minutes" starts again.
        tx.prepare_cached("DELETE FROM over_limit WHERE server_id = ?")?.execute([&id])?;
    }
    alerts::evaluate(&tx, &server, &report, now, alerts::RESOLVE_MARGIN)?;
    apps::update(&tx, &server, &report, now, fresh)?;
    alerts::announce(&tx, now)?;
    server.last_seen = Some(now);
    tx.prepare_cached("UPDATE servers SET last_seen = ?, groups_at = ?, disk_mount = ?, disk_since = ?, disk_full_days = ? WHERE id = ?")?
        .execute(params![now, server.groups_at, server.disk_mount, server.disk_since, server.disk_full_days, id])?;
    let projects = projects::watch(&tx, &id, &report)?;
    let summary = summary(&tx, server, Some(&report), now)?;
    tx.commit()?;
    app.publish(&summary);
    projects.into_iter().for_each(|project| projects::changed(app, &id, &project));
    Ok(())
}

pub fn to_json(value: &impl Serialize) -> Result<String, ApiError> {
    serde_json::to_string(value).map_err(|e| ApiError::internal("encode", e))
}

/// 1 KB is 1024 bytes, like the web app, `free -h` and `docker stats`.
pub fn size(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    match bytes as f64 / MB {
        mb if mb >= 1024.0 => format!("{:.1} GB", mb / 1024.0),
        mb => format!("{mb:.0} MB"),
    }
}
