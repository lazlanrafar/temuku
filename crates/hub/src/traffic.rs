//! Requests of each app, as the deployer reads them from the metrics of the proxy: per minute for a day, per hour for 30 days.
use crate::{api::ApiError, auth::User, db, deploy, App, Shared};
use axum::{
    extract::{rejection::QueryRejection, Path, Query, State},
    Extension, Json,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use temuku_proto::deploy::Traffic;

/// Beyond this a number of a deployer is wrong: requests of a minute, and milliseconds.
const MOST: u64 = 1_000_000_000;
const SLOWEST: u32 = 3_600_000;
/// How far the clock of a server may be off before its time is not used.
const SKEW: i64 = 300;

/// One minute of every app of a server. An app that the hub does not know there is left out.
pub fn store(app: &App, server: &str, at: i64, mut apps: Vec<Traffic>) -> Result<(), ApiError> {
    apps.truncate(2 * deploy::MAX_APPS);
    let now = app.now();
    let t = if (now - at).abs() <= SKEW { at } else { now - 60 }.div_euclid(60) * 60;
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    for a in apps {
        let requests = a.requests.min(MOST);
        let client_errors = a.client_errors.min(requests);
        let time = |ms: Option<u32>| ms.filter(|_| requests > 0).map(|ms| ms.min(SLOWEST));
        tx.prepare_cached(
            "INSERT OR REPLACE INTO app_traffic (app_id, t, requests, client_errors, server_errors, p50, p95)
             SELECT id, ?3, ?4, ?5, ?6, ?7, ?8 FROM deploy_apps WHERE server_id = ?1 AND slug = ?2",
        )?
        .execute(params![server, a.app, t, requests as i64, client_errors as i64, a.server_errors.min(requests - client_errors) as i64, time(a.p50), time(a.p95)])?;
    }
    Ok(tx.commit()?)
}

/// The hours of the apps of a server from their minutes, from the last stored hour on, and what is past its time goes.
/// The response time of an hour is the average of its minutes, each counted by its requests.
pub fn rollup(conn: &Connection, server: &str, day: i64, month: i64, ahead: i64) -> rusqlite::Result<()> {
    let apps: Vec<String> = conn.prepare_cached("SELECT id FROM deploy_apps WHERE server_id = ?")?.query_map([server], |r| r.get(0))?.collect::<Result<_, _>>()?;
    for id in apps {
        conn.prepare_cached(
            "INSERT OR REPLACE INTO app_traffic_hourly
             SELECT app_id, t / 3600 * 3600, sum(requests), sum(client_errors), sum(server_errors),
               CAST(round(sum(p50 * requests) * 1.0 / nullif(sum(requests) FILTER (WHERE p50 IS NOT NULL), 0)) AS INTEGER),
               CAST(round(sum(p95 * requests) * 1.0 / nullif(sum(requests) FILTER (WHERE p95 IS NOT NULL), 0)) AS INTEGER)
             FROM app_traffic WHERE app_id = ?1 AND t >= coalesce((SELECT max(t) FROM app_traffic_hourly WHERE app_id = ?1), 0)
             GROUP BY t / 3600",
        )?
        .execute([&id])?;
        db::keep(conn, "app_traffic", "app_id", &id, day, ahead)?;
        db::keep(conn, "app_traffic_hourly", "app_id", &id, month, ahead)?;
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct Asked {
    #[serde(default)]
    range: String,
}

#[derive(Serialize)]
pub struct Shown {
    /// Whether the proxy of its server reported in the last minutes, whatever the app.
    metrics: bool,
    points: Vec<Point>,
}

/// A minute, or an hour for more than a day. Without a row nothing was reported.
#[derive(Serialize)]
struct Point {
    t: i64,
    requests: i64,
    client_errors: i64,
    server_errors: i64,
    p50: Option<i64>,
    p95: Option<i64>,
}

pub async fn get(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, query: Result<Query<Asked>, QueryRejection>) -> Result<Json<Shown>, ApiError> {
    let bad = || ApiError::bad("invalid_range", "Use a range of 24h, 7d or 30d.");
    let Query(asked) = query.map_err(|_| bad())?;
    let (range, table) = match asked.range.as_str() {
        "" | "24h" => (db::DAY, "app_traffic"),
        "7d" => (7 * db::DAY, "app_traffic_hourly"),
        "30d" => (30 * db::DAY, "app_traffic_hourly"),
        _ => return Err(bad()),
    };
    app.blocking(move |app| {
        let conn = app.conn();
        let row = deploy::find(&conn, &user, &id)?;
        let metrics = conn
            .prepare_cached("SELECT 1 FROM deploy_apps a JOIN app_traffic m ON m.app_id = a.id WHERE a.server_id = ? AND m.t > ? LIMIT 1")?
            .query_row(params![row.server_id, app.now() - 600], |_| Ok(()))
            .optional()?
            .is_some();
        let points = conn
            .prepare_cached(&format!("SELECT t, requests, client_errors, server_errors, p50, p95 FROM {table} WHERE app_id = ? AND t >= ? ORDER BY t"))?
            .query_map(params![row.id, app.now() - range], |r| {
                Ok(Point { t: r.get(0)?, requests: r.get(1)?, client_errors: r.get(2)?, server_errors: r.get(3)?, p50: r.get(4)?, p95: r.get(5)? })
            })?
            .collect::<Result<_, _>>()?;
        Ok(Json(Shown { metrics, points }))
    })
    .await
}
