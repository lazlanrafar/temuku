//! Scheduled jobs of apps: the runs that the deployer reports, the alert of an app whose job fails, and "run now".
//! The schedule itself is kept and followed by the deployer, so it runs while the hub is away.
use crate::{
    alerts,
    api::ApiError,
    auth::User,
    deploy::{self, Row},
    deployer, monitor, App, Shared,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::HashMap;
use temuku_proto::{
    cron::Schedule,
    deploy::{check, CronOutcome, CronRun},
};

/// Of each job, and of each app, so that jobs that were renamed cannot fill the table.
const KEPT_RUNS: i64 = 20;
const KEPT_RUNS_OF_APP: i64 = 200;
/// How many next runs the page shows.
const NEXT: usize = 3;

/// A run as the deployer reports it, perhaps not for the first time.
pub fn record(app: &App, server: &str, run: CronRun) -> Result<(), ApiError> {
    let CronRun { app: slug, name, started, secs, outcome, exit_code, log } = run;
    let outcome = match outcome {
        CronOutcome::Running => "running",
        CronOutcome::Ok => "ok",
        CronOutcome::Failed => "failed",
        CronOutcome::TimeLimit => "time_limit",
        CronOutcome::Skipped => "skipped",
    };
    let ended = !matches!(outcome, "running" | "skipped");
    let mut conn = app.conn();
    // An app that was deleted meanwhile.
    let Some(row) = deploy::by_slug(&conn, server, &slug)? else { return Ok(()) };
    let known: Option<String> = conn
        .prepare_cached("SELECT outcome FROM cron_runs WHERE app_id = ? AND name = ? AND started = ?")?
        .query_row(params![row.id, name, started], |r| r.get(0))
        .optional()?;
    // Only the end of a run changes a row: a deployer that connects says its last runs again.
    if !check::name(&name) || known.is_some_and(|k| k != "running" || !ended) {
        return Ok(());
    }
    let mut log = deploy::plain(&log);
    if ended && !log.is_empty() {
        log = match deploy::hidden(app, &conn, &row.id) {
            Ok(hidden) => hidden.text(&log),
            Err(_) => "The output is not shown, because the hub cannot check it for secret values.".into(),
        };
    }
    let tx = conn.transaction()?;
    tx.prepare_cached(
        "INSERT INTO cron_runs (app_id, name, started, secs, outcome, exit_code, log) VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (app_id, name, started) DO UPDATE SET secs = excluded.secs, outcome = excluded.outcome, exit_code = excluded.exit_code, log = excluded.log",
    )?
    .execute(params![row.id, name, started, secs, outcome, exit_code, log])?;
    tx.prepare_cached(
        "DELETE FROM cron_runs WHERE app_id = ?1 AND name = ?2
           AND started < (SELECT started FROM cron_runs WHERE app_id = ?1 AND name = ?2 ORDER BY started DESC LIMIT 1 OFFSET ?3)",
    )?
    .execute(params![row.id, name, KEPT_RUNS - 1])?;
    tx.prepare_cached("DELETE FROM cron_runs WHERE app_id = ?1 AND started < (SELECT started FROM cron_runs WHERE app_id = ?1 ORDER BY started DESC LIMIT 1 OFFSET ?2)")?
        .execute(params![row.id, KEPT_RUNS_OF_APP - 1])?;
    let alert = if ended { evaluate(&tx, &row, app.now())? } else { None };
    tx.commit()?;
    // The page loads the runs again when it hears of the app.
    deploy::publish(app, &conn, &row.id)?;
    if let Some(server) = alert {
        app.publish(&monitor::load_summary(&conn, server, app.now())?);
    }
    Ok(())
}

/// Opens the alert of an app when the newest end of one of its jobs failed, and resolves it when none does any more.
/// Returns the server when that changed.
pub fn evaluate(conn: &Connection, row: &Row, now: i64) -> Result<Option<monitor::Server>, ApiError> {
    let failing: Vec<(String, String, Option<i64>)> = conn
        .prepare_cached(
            "SELECT name, outcome, exit_code FROM cron_runs r WHERE app_id = ?1 AND outcome IN ('failed', 'time_limit')
               AND started = (SELECT max(started) FROM cron_runs WHERE app_id = ?1 AND name = r.name AND outcome IN ('ok', 'failed', 'time_limit'))
             ORDER BY started DESC",
        )?
        .query_map([&row.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    // A job that was taken out of the app fails no more.
    let failing = failing.into_iter().find(|(name, ..)| row.config.cron.iter().any(|j| j.name == *name));
    let open = open_alert(conn, &row.id)?;
    if failing.is_some() == open.is_some() {
        return Ok(None);
    }
    let Some(server) = monitor::servers(conn, None)?.into_iter().find(|s| s.id == row.server_id) else { return Ok(None) };
    let place = format!("{}: {}", server.name, row.title());
    match (failing, open) {
        (Some((name, outcome, code)), _) => {
            let how = match (outcome.as_str(), code) {
                ("time_limit", _) => "ran into its time limit and was ended".into(),
                (_, Some(code)) => format!("failed with exit code {code}"),
                _ => "could not run".into(),
            };
            let id = alerts::open(conn, &server, "cron", Some(&row.title()), format!("{place}: the scheduled job {name} {how}."), now)?;
            conn.prepare_cached("UPDATE deploy_apps SET cron_alert = ? WHERE id = ?")?.execute(params![id, row.id])?;
        }
        (None, Some(id)) => alerts::resolve(conn, &id, &format!("{place}: the scheduled jobs work again."), now)?,
        (None, None) => {}
    }
    Ok(Some(server))
}

fn open_alert(conn: &Connection, app: &str) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT a.id FROM deploy_apps d JOIN alerts a ON a.id = d.cron_alert WHERE d.id = ? AND a.resolved_at IS NULL")?
        .query_row([&app], |r| r.get(0))
        .optional()
}

/// The app is being removed, and its alert with it.
pub fn forget(conn: &Connection, app: &str, now: i64) -> rusqlite::Result<()> {
    open_alert(conn, app)?.map_or(Ok(()), |id| alerts::resolve_silently(conn, &id, now))
}

#[derive(Serialize)]
pub struct Job {
    name: String,
    /// Unix seconds of the next runs. The schedule is in UTC; the page shows them in the time of the browser.
    next: Vec<i64>,
    /// Newest first.
    runs: Vec<Run>,
}

#[derive(Serialize)]
pub struct Run {
    started: i64,
    secs: i64,
    outcome: String,
    exit_code: Option<i64>,
    log: String,
}

/// The saved jobs of an app with their next and last runs.
pub fn history(app: &App, user: &User, id: &str) -> Result<Vec<Job>, ApiError> {
    if !user.admin {
        return Err(ApiError::admin_only());
    }
    let conn = app.conn();
    let row = deploy::find(&conn, user, id)?;
    let mut runs: HashMap<String, Vec<Run>> = HashMap::new();
    let found = conn
        .prepare_cached("SELECT name, started, secs, outcome, exit_code, log FROM cron_runs WHERE app_id = ? ORDER BY started DESC")?
        .query_map([&row.id], |r| Ok((r.get::<_, String>(0)?, Run { started: r.get(1)?, secs: r.get(2)?, outcome: r.get(3)?, exit_code: r.get(4)?, log: r.get(5)? })))?
        .collect::<Result<Vec<_>, _>>()?;
    found.into_iter().for_each(|(name, run)| runs.entry(name).or_default().push(run));
    let minute = app.now() / 60;
    let next = |schedule: &str| -> Vec<i64> {
        let Some(s) = Schedule::parse(schedule) else { return vec![] };
        std::iter::successors(s.next(minute), |m| s.next(*m)).take(NEXT).map(|m| m * 60).collect()
    };
    Ok(row.config.cron.iter().map(|j| Job { name: j.name.clone(), next: next(&j.schedule), runs: runs.remove(&j.name).unwrap_or_default() }).collect())
}

/// Sent to the deployer, which runs it in the version that serves. Refused while a run of the job goes on.
pub fn run_now(app: &App, user: &User, id: &str, name: &str) -> Result<(), ApiError> {
    if !user.admin {
        return Err(ApiError::admin_only());
    }
    let conn = app.conn();
    let row = deploy::find(&conn, user, id)?;
    let job = row.config.cron.iter().find(|j| j.name == name).ok_or_else(|| ApiError::not_found("This app has no scheduled job of that name."))?;
    // A run whose end got lost counts until its time limit is over.
    let going = "SELECT 1 FROM cron_runs WHERE app_id = ? AND name = ? AND outcome = 'running' AND started > ?";
    if conn.prepare_cached(going)?.exists(params![row.id, name, app.now() - i64::from(job.limit_secs) - 60])? {
        return Err(ApiError::conflict("cron_running", "This job runs now. Wait until it ends."));
    }
    if deploy::outdated(&conn, &row.server_id)? {
        return Err(ApiError::conflict("deployer_outdated", "The deployer on this server is too old for scheduled jobs. Update it with its install command."));
    }
    deployer::run_cron(app, &row.server_id, row.slug.clone(), name.into())?;
    let by = deploy::actor(&conn, user)?;
    deploy::note(&conn, &row.server_id, Some(&row.title()), &by, &format!("run of the scheduled job {name} asked"), app.now())?;
    Ok(())
}

pub async fn runs(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<Vec<Job>>, ApiError> {
    app.blocking(move |app| history(app, &user, &id).map(Json)).await
}

pub async fn run(State(app): State<Shared>, Extension(user): Extension<User>, Path((id, name)): Path<(String, String)>) -> Result<StatusCode, ApiError> {
    app.blocking(move |app| run_now(app, &user, &id, &name)).await?;
    Ok(StatusCode::ACCEPTED)
}
