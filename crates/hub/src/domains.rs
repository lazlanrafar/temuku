//! Alerts of domains: one per domain that has led to its server once and stopped for 10 minutes, or whose certificate was
//! not renewed. A domain that never worked, such as one whose DNS record is not set yet, opens none.
use crate::{alerts, api::ApiError, deploy::Row, monitor};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::BTreeMap;
use temuku_proto::{
    cron::ymd,
    deploy::{DomainCheck, DomainState},
};

/// How long a domain that worked may fail before it is an alert: a DNS change or a restart of the proxy passes sooner.
pub const BROKEN_AFTER: i64 = 600;
/// Let's Encrypt renews 30 days before the end; a certificate this close to it was not renewed.
pub const RENEW_LATE: i64 = 14 * 86_400;

/// Looks at what the deployer saw of the domains of one app now. Each domain that worked once is in `domain_watch`, with
/// the time it started to fail, or 0. Returns true when an alert opened or ended.
pub fn watch(conn: &Connection, server: &monitor::Server, row: &Row, seen: &[DomainState], now: i64) -> Result<bool, ApiError> {
    let stored: String = conn.prepare_cached("SELECT domain_watch FROM deploy_apps WHERE id = ?")?.query_row([&row.id], |r| r.get(0))?;
    let before: BTreeMap<String, i64> = serde_json::from_str(&stored).unwrap_or_default();
    let mut watched = before.clone();
    watched.retain(|d, _| row.config.domains.contains(d));
    let mut changed = false;
    for domain in &row.config.domains {
        // Not looked at yet, for example right after the deployer started: nothing changes.
        let Some(state) = seen.iter().find(|s| s.domain == *domain) else { continue };
        if state.state == DomainCheck::Ready {
            watched.insert(domain.clone(), 0);
        } else if let Some(since) = watched.get_mut(domain).filter(|since| **since == 0) {
            *since = now;
        }
        let failing = watched.get(domain).is_some_and(|since| *since > 0 && now - since >= BROKEN_AFTER);
        // Failing for less than BROKEN_AFTER, or never worked: an open alert neither ends nor opens.
        if state.state != DomainCheck::Ready && !failing {
            continue;
        }
        let late = state.state == DomainCheck::Ready && state.expires.is_some_and(|end| end - now < RENEW_LATE);
        let place = format!("{}: {}", server.name, row.title());
        let reason = match (failing, state.expires) {
            (true, _) => Some(format!("{place}: {domain} no longer leads to this server. Look at its DNS record.")),
            (false, Some(end)) if late => Some(format!("{place}: the certificate of {domain} ends on {} and was not renewed.", day(end))),
            _ => None,
        };
        match (reason, open(conn, &server.id, domain)?) {
            (Some(why), None) => {
                alerts::open(conn, server, "domain", Some(domain), why, now)?;
                changed = true;
            }
            (None, Some(id)) => {
                alerts::resolve(conn, &id, &format!("{place}: {domain} works again."), now)?;
                changed = true;
            }
            _ => {}
        }
    }
    if watched != before {
        conn.prepare_cached("UPDATE deploy_apps SET domain_watch = ? WHERE id = ?")?.execute(params![monitor::to_json(&watched)?, row.id])?;
    }
    Ok(changed)
}

/// Ends without a message the alerts of domains that no app of the server has any more.
pub fn sweep(conn: &Connection, server: &str, domains: &[&String], now: i64) -> Result<bool, ApiError> {
    let open: Vec<(String, String)> = conn
        .prepare_cached("SELECT id, subject FROM alerts WHERE server_id = ? AND kind = 'domain' AND resolved_at IS NULL")?
        .query_map([&server], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let gone: Vec<&String> = open.iter().filter(|(_, subject)| !domains.contains(&subject)).map(|(id, _)| id).collect();
    for id in &gone {
        alerts::resolve_silently(conn, id, now)?;
    }
    Ok(!gone.is_empty())
}

fn open(conn: &Connection, server: &str, domain: &str) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT id FROM alerts WHERE server_id = ? AND kind = 'domain' AND subject = ? AND resolved_at IS NULL")?
        .query_row(params![server, domain], |r| r.get(0))
        .optional()
}

/// `2027-03-20`, in UTC.
fn day(t: i64) -> String {
    let (y, m, d) = ymd(t.div_euclid(86_400));
    format!("{y}-{m:02}-{d:02}")
}
