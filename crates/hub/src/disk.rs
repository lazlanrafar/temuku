//! Disk usage scans: the newest one, what grew since an older one, and when the disk will be full.
use crate::{
    api::ApiError,
    db::DAY,
    monitor::{pct, size, stored, to_json, Server},
};
use temuku_proto::{Disk, DiskItem, DiskKind, DiskUsage, Report};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::HashMap;

pub fn latest(conn: &Connection, id: &str) -> Result<Option<DiskUsage>, ApiError> {
    stored(conn, "SELECT json FROM latest_disk_usage WHERE server_id = ?", id)
}

/// Keeps the newest scan, and the first one of each day for the growth view.
pub fn save(conn: &Connection, server: &str, usage: &DiskUsage) -> Result<(), ApiError> {
    let json = to_json(usage)?;
    conn.prepare_cached("INSERT OR REPLACE INTO latest_disk_usage (server_id, json) VALUES (?, ?)")?.execute(params![server, json])?;
    conn.prepare_cached("INSERT OR IGNORE INTO disk_snapshots (server_id, day, json) VALUES (?, ?, ?)")?
        .execute(params![server, usage.scanned_at / DAY, json])?;
    Ok(())
}

fn kind_name(kind: DiskKind) -> &'static str {
    match kind {
        DiskKind::Image => "image",
        DiskKind::Volume => "volume",
        DiskKind::BuildCache => "build cache",
        DiskKind::Container => "container",
        DiskKind::Log => "log",
        DiskKind::Folder => "folder",
    }
}

pub fn describe(i: &DiskItem) -> String {
    match i.kind {
        DiskKind::BuildCache => format!("build cache {}", size(i.bytes)),
        kind => format!("{} {} {}", i.name, kind_name(kind), size(i.bytes)),
    }
}

// ---- growth

#[derive(Serialize)]
pub struct Change {
    kind: DiskKind,
    name: String,
    bytes: u64,
    change: i64,
    added: bool,
}

#[derive(Serialize, Default)]
pub struct Growth {
    since: Option<i64>,
    items: Vec<Change>,
}

/// Compares the newest scan with the one `days` before it, or with the oldest one there is.
/// Items that are gone have 0 bytes; unchanged ones are left out.
pub fn growth(conn: &Connection, server: &str, days: i64) -> Result<Growth, ApiError> {
    let Some(new) = latest(conn, server)? else { return Ok(Growth::default()) };
    let json: Option<String> = conn
        .prepare_cached("SELECT json FROM disk_snapshots WHERE server_id = ?1 ORDER BY day > ?2, abs(day - ?2) LIMIT 1")?
        .query_row(params![server, new.scanned_at / DAY - days], |r| r.get(0))
        .optional()?;
    let old: Option<DiskUsage> = json.map(|j| serde_json::from_str(&j)).transpose().map_err(|e| ApiError::internal("stored scan", e))?;
    let Some(old) = old.filter(|o| o.scanned_at < new.scanned_at) else { return Ok(Growth::default()) };
    let mut before: HashMap<(&str, &str), u64> = HashMap::new();
    for i in &old.items {
        *before.entry((kind_name(i.kind), &i.name)).or_default() += i.bytes;
    }
    let mut items = Vec::new();
    for i in &new.items {
        let was = before.remove(&(kind_name(i.kind), i.name.as_str()));
        let change = i.bytes as i64 - was.unwrap_or(0) as i64;
        items.push(Change { kind: i.kind, name: i.name.clone(), bytes: i.bytes, change, added: was.is_none() });
    }
    for i in &old.items {
        if let Some(was) = before.remove(&(kind_name(i.kind), i.name.as_str())) {
            items.push(Change { kind: i.kind, name: i.name.clone(), bytes: 0, change: -(was as i64), added: false });
        }
    }
    // Agents send only their largest folders, so one found in a single scan may just have entered or left that list.
    items.retain(|c| c.change != 0 && (c.kind != DiskKind::Folder || (!c.added && c.bytes > 0)));
    items.sort_by(|a, b| b.change.cmp(&a.change).then_with(|| a.name.cmp(&b.name)));
    Ok(Growth { since: Some(old.scanned_at), items })
}

// ---- forecast

/// Notes which disk the samples are about. When another one becomes the fullest, its samples say
/// nothing about the old one's pace, so the forecast starts again. Two disks within a point of
/// each other do not take turns.
pub fn track(server: &mut Server, report: &Report, fullest: Option<&Disk>, now: i64) {
    let Some(fullest) = fullest else { return };
    if let Some(mount) = &server.disk_mount {
        let tracked = report.disks.iter().find(|d| d.mount == *mount).map(|d| pct(d.used, d.total));
        if tracked.is_some_and(|p| p >= pct(fullest.used, fullest.total) - 1.0) {
            return;
        }
        server.disk_since = now;
        server.disk_full_days = None;
    }
    server.disk_mount = Some(fullest.mount.clone());
}

/// Recomputes the stored forecast of one server from its hourly averages.
pub fn refresh_forecast(conn: &Connection, server: &str, now: i64) -> rusqlite::Result<()> {
    let hours: Vec<(i64, f64)> = conn
        .prepare_cached(
            "SELECT t, disk FROM samples_hourly WHERE server_id = ?1 AND t >= max(?2, (SELECT disk_since FROM servers WHERE id = ?1)) ORDER BY t",
        )?
        .query_map(params![server, now - 14 * DAY], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    conn.prepare_cached("UPDATE servers SET disk_full_days = ? WHERE id = ?")?.execute(params![forecast(&hours), server])?;
    Ok(())
}

/// A fall of this many points below the level of the last day is a cleanup.
const CLEAR_DROP: f64 = 2.0;

fn median(mut v: Vec<f64>) -> f64 {
    let mid = v.len() / 2;
    *v.select_nth_unstable_by(mid, f64::total_cmp).1
}

/// Days until 100%, from (hour, percent used). The pace is the median slope over all pairs of hours
/// (Theil-Sen), so a nightly backup file or one large upload does not set it.
fn forecast(hours: &[(i64, f64)]) -> Option<f64> {
    let mut start = 0;
    for i in 1..hours.len() {
        // The median of the day before, not the last value: the end of a short spike is no cleanup.
        let level = median(hours[start.max(i.saturating_sub(24))..i].iter().map(|h| h.1).collect());
        if hours[i].1 <= level - CLEAR_DROP {
            start = i;
        }
    }
    let hours = hours.get(start..)?;
    let (first, last) = (hours.first()?, hours.last()?);
    let day = |t: i64| (t - first.0) as f64 / DAY as f64;
    let span = day(last.0);
    // With fewer points than half of the hours, the line says little.
    if span < 3.0 || hours.len() < 36 {
        return None;
    }
    let mut slopes = Vec::with_capacity(hours.len() * hours.len() / 2);
    for (i, a) in hours.iter().enumerate() {
        slopes.extend(hours[i + 1..].iter().map(|b| (b.1 - a.1) / (day(b.0) - day(a.0))));
    }
    let slope = median(slopes);
    let base = median(hours.iter().map(|h| h.1 - slope * day(h.0)).collect());
    let noise = median(hours.iter().map(|h| (h.1 - slope * day(h.0) - base).abs()).collect());
    if slope <= 0.0 || slope * span <= 3.0 * noise {
        return None;
    }
    let days = ((100.0 - (base + slope * span)) / slope).max(0.0);
    (days <= 365.0).then_some((days * 10.0).round() / 10.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(days: i64, f: impl Fn(f64) -> f64) -> Vec<(i64, f64)> {
        (0..=days * 24).map(|h| (h * 3600, f(h as f64 / 24.0))).collect()
    }
    /// Repeatable noise between -1 and 1.
    fn noise(d: f64) -> f64 {
        ((d * 24.0).round() * 12.9898).sin() * 43758.5453 % 1.0
    }

    #[test]
    fn forecast_rules() {
        assert_eq!(forecast(&line(10, |d| 50.0 + 2.0 * d)), Some(15.0));
        assert_eq!(forecast(&line(2, |d| 50.0 + 2.0 * d)), None, "too little history");
        assert_eq!(forecast(&[]), None);
        assert_eq!(forecast(&line(10, |_| 50.0)), None, "flat");
        assert_eq!(forecast(&line(10, |d| 50.0 - d)), None, "shrinking");
        assert_eq!(forecast(&line(10, |d| 50.0 + 0.1 * d)), None, "over a year");
        for days in 3..14 {
            assert_eq!(forecast(&line(days, |d| 84.0 + noise(d))), None, "noise over {days} days");
        }
        let noisy = forecast(&line(10, |d| 50.0 + 2.0 * d + noise(d))).unwrap();
        assert!((14.0..16.0).contains(&noisy), "{noisy}");
        let nightly = forecast(&line(10, |d| 50.0 + 2.0 * d + if d.fract() < 0.1 { 6.0 } else { 0.0 })).unwrap();
        assert!((14.0..16.0).contains(&nightly), "a nightly backup file is no cleanup: {nightly}");
    }

    #[test]
    fn forecast_starts_at_the_last_cleanup() {
        let cleaned = |at: f64| move |d: f64| if d < at { 60.0 + 5.0 * d } else { 40.0 + (d - at) };
        assert_eq!(forecast(&line(10, cleaned(5.0))), Some(55.0));
        assert_eq!(forecast(&line(10, cleaned(8.0))), None, "two days since the cleanup");
    }
}
