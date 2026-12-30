//! Backups of what the apps keep: the databases and roles of a Postgres that Temuku runs, the data of a Redis, and the
//! volumes of any other app (D42, D45, D46). Every 1, 6, 12 or 24 hours, counted from 03:00 UTC. The hub keeps the schedule,
//! makes the GitHub release of the day and deletes those past the kept days: metadata only. The deployer dumps, encrypts and
//! uploads, to GitHub and to the bucket of the second copy, so no byte of a database passes through the hub. A failed
//! backup, or none that worked for two intervals, opens a `backup` alert.
//!
//! Restores and the weekly test (D43, D44) are runs of the same kind: the hub finds the file on GitHub and hands the
//! deployer the private key for that job; the deployer restores into a new database or into the volume, keeping what was
//! there, or for the test into a Postgres of its own that it removes. A failed test opens the same alert.
use crate::{
    alerts,
    api::{ApiError, Body},
    auth::User,
    backups::{self, Target},
    bucket,
    deploy::{self, Row},
    deployer, github_app, managed, monitor, tenants, App, Shared,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, time::Duration};
use temuku_age::Zeroizing;
use temuku_proto::{
    cron::ymd,
    deploy::{check::TEST_DATABASE, Archive, ArchivedVolume, Backup, Bucket, Dump, Dumped, Restore, Sandbox},
};

pub const DAY: i64 = 86_400;
/// 03:00 UTC, like the weekly cleanup.
const AT: i64 = 3 * 3600;
const HOUR: i64 = 3600;
/// After a run of the schedule that failed or could not start.
const AGAIN: i64 = HOUR;
/// Runs that the hub keeps of a service. Those that worked stay longer, because retention counts their days.
const KEPT_RUNS: i64 = 100;
const MAX_KEEP: i64 = 90;
/// Runs on a page.
const SHOWN_RUNS: i64 = 100;
/// Of the releases of one service that the hub reads; more is left alone.
const MAX_TAGS: usize = 1000;
/// The first deployer that takes a token of the GitHub App (`ghs_`).
const APP_TOKENS_SINCE: &str = "0.7.4";
/// The first deployer that also dumps the databases Temuku did not make (`others`). An older one names them only.
const OTHERS_SINCE: &str = "1.0.3";
/// The first deployer that backs up volumes, Redis and the roles, writes the second copy and tests in a sandbox.
const ARCHIVES_SINCE: &str = "1.5.0";

/// The newest time at or before `now` that is 03:00 UTC or a multiple of `hours` after it.
pub fn due_since(now: i64, hours: i64) -> i64 {
    now - (now - AT).rem_euclid(hours * HOUR)
}

/// Without a backup that worked for this long something is wrong: two intervals and time to run, at least 8 hours.
fn late(hours: i64) -> i64 {
    (2 * hours * HOUR + 2 * HOUR).max(8 * HOUR)
}

/// What of a service is backed up.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Postgres,
    Redis,
    Volumes,
}

fn kind(row: &Row) -> Option<Kind> {
    match row.managed.as_deref() {
        Some(managed::POSTGRES) => Some(Kind::Postgres),
        Some(managed::REDIS) => Some(Kind::Redis),
        Some(_) => None,
        None => (!row.config.volumes.is_empty()).then_some(Kind::Volumes),
    }
}

/// `kind` in SQL, of `deploy_apps`.
const BACKED_UP: &str = "(managed IN ('postgres', 'redis') OR (managed IS NULL AND json_array_length(config, '$.volumes') > 0))";

/// The volumes of the version that serves. One that waits for the next deploy holds nothing yet.
fn volumes(app: &App, conn: &Connection, row: &Row) -> Result<Vec<String>, ApiError> {
    let stored = row.current_id.as_deref().map(|id| deploy::stored(app, conn, id)).transpose()?.flatten();
    Ok(stored.map(|s| s.spec.volumes.iter().map(|v| v.name.clone()).collect()).unwrap_or_default())
}

pub fn date(at: i64) -> String {
    let (y, m, d) = ymd(at.div_euclid(DAY));
    format!("{y:04}-{m:02}-{d:02}")
}

/// `backup/KEY8/PROJECT-SERVICE-ID/`: the slug is unique on its server only, the id on the hub, and both servers may back
/// up into one repository. ID is the old number of an app from before the ids were CUID2s, so its backups keep their
/// place. KEY8, the first 8 characters of the hub's public key after `age1`, keeps the backups of two hubs on one
/// repository apart, like a reinstalled hub whose old numbers started again at 1. A slug ends in a letter or digit and
/// the id is the last part, so no prefix holds another.
fn prefix(recipient: &str, row: &Row) -> String {
    format!("backup/{}/{}-{}/", recipient.get(4..12).unwrap_or_default(), row.slug, row.named_as)
}

/// The mark of a project role as a backup run keeps it: hashed, because the run is shown and the mark is kept sealed.
fn hashed(mark: &str) -> String {
    format!("{:x}", Sha256::digest(mark.as_bytes()))
}

/// The mark of the role now, when it is the one the backup was made with. Another mark is a role of the same name that a
/// later project got, which must never own an old project's data.
fn same_role(app: &App, conn: &Connection, db: &str, role: &str, kept: Option<&str>) -> Result<Option<String>, ApiError> {
    Ok(tenants::mark_of(app, conn, db, role)?.filter(|mark| kept == Some(hashed(mark).as_str())))
}

/// `YYYY-MM-DD`, the only tags that retention ever deletes, below the prefix of their own service.
pub fn is_date(s: &str) -> bool {
    s.len() == 10 && s.bytes().enumerate().all(|(i, b)| if i == 4 || i == 7 { b == b'-' } else { b.is_ascii_digit() })
}

// ---- one backup

/// What a run needs. The token is dropped with it.
pub struct Plan {
    id: String,
    row: Row,
    target: Target,
    tag: String,
    kind: Kind,
    /// Each database, with its owner role when that is not its name, and the hashed mark of that role. Or each volume, or
    /// `redis`.
    databases: Vec<(String, Option<String>, Option<String>)>,
    keep: i64,
    started: i64,
    /// The deployer also dumps the other databases.
    others: bool,
    /// The deployer knows roles, volumes, Redis and the bucket.
    new: bool,
    /// Where the second copy goes, when one is set.
    copy: Option<Bucket>,
    /// An earlier run of the day may have written its names into the bucket, where nothing is replaced.
    again: bool,
}

/// Notes a run as started and returns what it needs.
pub fn begin(app: &App, id: &str, by: Option<&str>) -> Result<Plan, ApiError> {
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    let started = app.now();
    let tag = |row: &Row, target: &Target| format!("{}{}", prefix(&target.recipient, row), date(started));
    let (row, target, run) = claim(app, &tx, id, "backup", &tag, by)?;
    let kind = kind(&row).ok_or_else(nothing)?;
    let mut databases = vec![];
    match kind {
        Kind::Redis => databases.push(("redis".to_string(), None, None)),
        Kind::Volumes => databases.extend(volumes(app, &tx, &row)?.into_iter().map(|v| (v, None, None))),
        Kind::Postgres => {
            // A restored copy of `postgres` stays out: only the superuser could dump it.
            databases.push(("postgres".to_string(), None, None));
            let made = "SELECT name, role FROM tenants WHERE app_id = ? AND name IS NOT NULL AND done >= 1 AND coalesce(role, '') <> 'postgres' ORDER BY name";
            for (name, role) in tx.prepare_cached(made)?.query_map([&id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?.collect::<Result<Vec<_>, _>>()? {
                let mark = tenants::mark_of(app, &tx, id, role.as_deref().unwrap_or(&name))?.map(|m| hashed(&m));
                databases.push((name, role, mark));
            }
        }
    }
    if databases.is_empty() {
        return Err(ApiError::conflict("not_deployed", "The volumes of this app are not deployed yet."));
    }
    let keep: i64 = tx.query_row("SELECT backup_keep FROM deploy_apps WHERE id = ?", [id], |r| r.get(0))?;
    let tag = tag(&row, &target);
    let (others, new) = (!deploy::older_than(&tx, &row.server_id, OTHERS_SINCE)?, !deploy::older_than(&tx, &row.server_id, ARCHIVES_SINCE)?);
    let copy = bucket::target(app, &tx, &tag)?;
    let again = copy.is_some() && tx.prepare_cached("SELECT 1 FROM backups WHERE app_id = ? AND kind = 'backup' AND tag = ? AND id <> ?")?.exists(params![id, tag, run])?;
    tx.commit()?;
    deploy::publish(app, &conn, id)?;
    Ok(Plan { id: run, row, target, tag, kind, databases, keep, started, others, new, copy, again })
}

fn nothing() -> ApiError {
    ApiError::not_found("Only a Postgres or a Redis that Temuku runs and an app with volumes have backups.")
}

/// What every run checks before it starts, then the run noted as started. One at a time per server, so no two dumps or
/// restores share its disk and line.
fn claim(app: &App, tx: &Connection, id: &str, kind: &str, tag: &dyn Fn(&Row, &Target) -> String, by: Option<&str>) -> Result<(Row, Target, String), ApiError> {
    let row = deploy::by_id(tx, id)?.ok_or_else(|| ApiError::not_found("This app does not exist. It may have been deleted."))?;
    let what = self::kind(&row).ok_or_else(nothing)?;
    let target = backups::target(app, tx)?.ok_or_else(|| ApiError::conflict("backups_not_set", "Connect a GitHub repository for backups in the hub settings first."))?;
    if row.current_id.is_none() {
        return Err(ApiError::conflict("not_deployed", "This service was not deployed yet."));
    }
    if deploy::outdated(tx, &row.server_id)? || (what != Kind::Postgres && deploy::older_than(tx, &row.server_id, ARCHIVES_SINCE)?) {
        return Err(ApiError::conflict("deployer_outdated", "The deployer on this server is too old for backups. Update it with its install command."));
    }
    if target.app.is_some() && deploy::older_than(tx, &row.server_id, APP_TOKENS_SINCE)? {
        return Err(ApiError::conflict("deployer_outdated", "The deployer on this server is too old for backups through the GitHub App. Update it with its install command."));
    }
    if !deployer::connected(app, &row.server_id) {
        return Err(deployer::offline());
    }
    let busy = "SELECT 1 FROM backups b JOIN deploy_apps a ON a.id = b.app_id WHERE a.server_id = ? AND b.outcome = 'running'";
    if tx.prepare_cached(busy)?.exists([&row.server_id])? {
        return Err(ApiError::conflict("backup_running", "A backup runs on this server. Try again when it ends."));
    }
    let insert = "INSERT INTO backups (app_id, started, outcome, tag, by, kind) VALUES (?, ?, 'running', ?, ?, ?) RETURNING id";
    let run = tx.prepare_cached(insert)?.query_row(params![id, app.now(), tag(&row, &target), by, kind], |r| r.get(0))?;
    Ok((row, target, run))
}

/// Release, upload and retention. Every way it ends is noted, and the alert follows. When GitHub makes no release the
/// files still go to the bucket, and the run failed all the same.
pub async fn run(app: Shared, plan: Plan) {
    let Plan { id, row, mut target, tag, kind, databases, keep, started, others, new, copy, again } = plan;
    let about = format!("{} on {}", row.title(), date(started));
    let marks: BTreeMap<String, String> = databases.iter().filter_map(|(d, _, mark)| Some((d.clone(), mark.clone()?))).collect();
    let made = match github_app::ready(&app, &mut target, true).await {
        Ok(()) => {
            let (repository, token) = (target.repository.clone(), target.token.clone());
            app.blocking(move |app| Ok(day(app, &repository, &token, &tag, &about))).await.unwrap_or_else(|e| Err(e.message))
        }
        Err(e) => Err(e),
    };
    let old_copy = copy.is_some() && !new;
    let copy = copy.filter(|_| new);
    let (made, github) = match made {
        Ok(made) => (Ok(made), None),
        Err(e) if copy.is_some() => (Ok((0, vec![])), Some(e)),
        Err(e) => (Err(e), None),
    };
    let copies = copy.is_some() || old_copy;
    let result = match made {
        Ok((release, assets)) => {
            let names = Names { assets, again, time: time(started) };
            // shortcut: one token for the whole job, and one of the App lasts an hour, so dumps that take longer fail to
            // upload; make one per database when a server's dumps take that long.
            let (recipient, repository, token) = (target.recipient.clone(), target.repository.clone(), target.token.to_string());
            let dumps = |end: &str| databases.iter().map(|(d, owner, _)| Dump { database: d.clone(), asset: names.free(d, end), owner: owner.clone() }).collect::<Vec<_>>();
            match kind {
                Kind::Postgres => {
                    let asked = dumps(".dump.age");
                    let backup = Backup { recipient, repository, release, token, dumps: asked.clone(), others: others.then(|| names.others()), globals: new.then(|| names.free("globals", ROLES)), copy };
                    deployer::backup(&app, &row.server_id, row.slug.clone(), backup).await.map(|(done, others)| (asked, done, others))
                }
                Kind::Volumes => {
                    let asked = dumps(".tar.gz.age");
                    let volumes = asked.iter().map(|d| ArchivedVolume { name: d.database.clone(), asset: d.asset.clone() }).collect();
                    let archive = Archive { recipient, repository, release, token, copy, volumes, redis: None };
                    deployer::archive(&app, &row.server_id, row.slug.clone(), archive).await.map(|done| (asked, done, vec![]))
                }
                Kind::Redis => {
                    let asked = vec![Dump { database: "redis".into(), asset: names.free("dump", ".rdb.age"), owner: None }];
                    let archive = Archive { recipient, repository, release, token, copy, volumes: vec![], redis: Some(asked[0].asset.clone()) };
                    deployer::archive(&app, &row.server_id, row.slug.clone(), archive).await.map(|done| (asked, done, vec![]))
                }
            }
        }
        Err(e) => Err(e),
    };
    if result.is_ok() {
        // The upload may have outlived the token of the App: the old days are deleted with a new one, or tried with the old.
        let _ = github_app::ready(&app, &mut target, true).await;
    }
    let ended = Ended { result, github, copies, old_copy };
    let _ = app.blocking(move |app| finish(app, &id, &row, (&target, keep), ended, &marks)).await;
}

/// The end of the name of the file with the roles of a Postgres.
const ROLES: &str = ".sql.age";

/// Names for the files of a run that no file of the day has yet, here or in the bucket.
struct Names {
    assets: Vec<Asset>,
    again: bool,
    time: String,
}

impl Names {
    /// `NAME{end}`, or with the time of this run for another backup of the same day, so an earlier one is never replaced.
    fn free(&self, name: &str, end: &str) -> String {
        let first = format!("{name}{end}");
        match self.again || self.assets.iter().any(|(_, n, uploaded)| *n == first && *uploaded) {
            true => format!("{name}.{}{end}", self.time),
            false => first,
        }
    }

    /// What goes between the name of each other database and `.dump.age`: the time once the release holds any file, since
    /// the hub does not know their names.
    fn others(&self) -> String {
        if self.again || self.assets.iter().any(|(_, _, uploaded)| *uploaded) { format!(".{}", self.time) } else { String::new() }
    }
}

/// Of a file of a release: id, name and whether it is uploaded.
type Asset = (u64, String, bool);

/// Finds or makes the release of the day: its id and its files. Every asset that an upload left unfinished is deleted,
/// because GitHub keeps its name.
pub fn day(app: &App, repository: &str, token: &str, tag: &str, about: &str) -> Result<(u64, Vec<Asset>), String> {
    let github = |method: &str, path: &str, body: Option<&Value>| (app.github)(method, &format!("/repos/{repository}{path}"), token, body);
    let (status, mut found) = github("GET", &format!("/releases/tags/{tag}"), None)?;
    if status == 404 {
        let body = json!({ "tag_name": tag, "name": tag, "body": format!("Backup of {about} (UTC) by Temuku, encrypted with age."), "make_latest": "true" });
        let (status, made) = github("POST", "/releases", Some(&body))?;
        found = match status {
            201 => made,
            422 => return Err(format!("GitHub refused to make the release {tag}. A repository needs one commit for that: add a README on GitHub.")),
            _ => return Err(github_said(status)),
        };
    } else if status != 200 {
        return Err(github_said(status));
    }
    let release = found["id"].as_u64().ok_or("GitHub's answer about the release cannot be read.")?;
    let assets = assets_of(&found);
    for (asset, _, _) in assets.iter().filter(|(_, _, uploaded)| !uploaded) {
        let (status, _) = github("DELETE", &format!("/releases/assets/{asset}"), None)?;
        if !matches!(status, 204 | 404) {
            return Err(github_said(status));
        }
    }
    Ok((release, assets))
}

/// `HHMMSS`, in the name of a file of another backup of the same day.
pub fn time(at: i64) -> String {
    format!("{:02}{:02}{:02}", at.rem_euclid(DAY) / 3600, at.rem_euclid(3600) / 60, at.rem_euclid(60))
}

fn assets_of(release: &Value) -> Vec<Asset> {
    release["assets"].as_array().into_iter().flatten().filter_map(|a| Some((a["id"].as_u64()?, a["name"].as_str()?.to_owned(), a["state"] == "uploaded"))).collect()
}

/// Never GitHub's own words: an answer is not shown.
pub fn github_said(status: u16) -> String {
    match status {
        401 => "GitHub does not accept the backup token any more. Save the repository with a new token, or connect GitHub again, in the hub settings.".into(),
        403 | 404 => format!("GitHub refused it (HTTP {status}). Check that the backup token or the GitHub App may still write to the repository."),
        _ => format!("GitHub answered with HTTP {status}. The next backup tries again."),
    }
}

/// Deletes the releases of this service, with their tags, of each day that has `keep` newer days whose backup worked
/// (`good`, as the hub noted them). A release is made before the upload, so a day that failed has one too: counting only
/// the good days keeps failing days from pushing out the good ones, and the newest good day always stays. Only tags below
/// its own prefix that are a date are ever looked at. Returns how many went.
pub fn prune(app: &App, target: &Target, prefix: &str, keep: i64, good: &[String]) -> Result<usize, String> {
    let github = |method: &str, path: &str| (app.github)(method, &format!("/repos/{}{path}", target.repository), &target.token, None);
    let (status, refs) = github("GET", &format!("/git/matching-refs/tags/{prefix}"))?;
    if status != 200 {
        return Err(github_said(status));
    }
    let mut dates: Vec<&str> = refs.as_array().into_iter().flatten().take(MAX_TAGS).filter_map(|r| r["ref"].as_str()?.strip_prefix("refs/tags/")?.strip_prefix(prefix)).filter(|d| is_date(d)).collect();
    dates.sort_unstable();
    dates.dedup();
    let old: Vec<&str> = dates.into_iter().filter(|d| good.iter().filter(|g| g.as_str() > *d).count() >= keep.max(1) as usize).collect();
    for date in &old {
        let tag = format!("{prefix}{date}");
        let (status, release) = github("GET", &format!("/releases/tags/{tag}"))?;
        match (status, release["id"].as_u64()) {
            (200, Some(id)) => match github("DELETE", &format!("/releases/{id}"))?.0 {
                204 | 404 => {}
                status => return Err(github_said(status)),
            },
            // A tag whose release is already gone.
            (404, _) => {}
            (status, _) => return Err(github_said(status)),
        }
        match github("DELETE", &format!("/git/refs/tags/{tag}"))?.0 {
            204 | 404 | 422 => {}
            status => return Err(github_said(status)),
        }
    }
    Ok(old.len())
}

#[derive(Serialize, Deserialize, Default)]
struct Database {
    database: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    asset: String,
    #[serde(default)]
    bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// The role it was dumped as, when that is not its name, and always for a database that Temuku did not make.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    /// Of a test or a restore that worked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tables: Option<u64>,
    /// The new database of a restore.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restored: Option<String>,
    /// Of a file that was uploaded: its id on GitHub and the hex SHA-256 that the deployer saw, which a restore checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    asset_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    /// The hashed mark of the owner role, for a database of a project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mark: Option<String>,
    /// Why the second copy of this file, in the bucket, failed. The backup itself worked all the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    copy_error: Option<String>,
    /// Why a database was left out, which is no failure: one that Temuku does not know, or a test whose role is gone. After
    /// the restore of a volume, where what was in it is now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    /// Temuku did not make it and keeps no role of it: dumped as its owner, restored only by hand.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    foreign: bool,
}

impl Database {
    fn owner(&self) -> String {
        self.owner.clone().unwrap_or_else(|| self.database.clone())
    }

    /// Not a database, but the roles of all of them.
    fn is_roles(&self) -> bool {
        self.asset.ends_with(ROLES)
    }
}

/// What was asked of the deployer, its answer and the other databases of Postgres, or why there is none.
type Answered = Result<(Vec<Dump>, Vec<Dumped>, Vec<String>), String>;

struct Ended {
    result: Answered,
    /// Why GitHub made no release, so that the files are only in the bucket.
    github: Option<String>,
    /// A bucket is set.
    copies: bool,
    /// But the deployer is too old to write to it.
    old_copy: bool,
}

/// The end of the reason that the deployer gives for a file that only GitHub refused.
const COPY_WORKED: &str = "The copy in the bucket worked.";
const OLD_COPY: &str = "The deployer on this server is too old for a second copy. Update it with its install command.";

/// `target` and `keep`: where the older backups are deleted after one that worked, and how many days stay. `marks`: the
/// hashed mark of the owner of each database of a project.
fn finish(app: &App, id: &str, row: &Row, (target, keep): (&Target, i64), ended: Ended, marks: &BTreeMap<String, String>) -> Result<(), ApiError> {
    let Ended { result, github, copies, old_copy } = ended;
    let (databases, mut message) = match result {
        Ok((asked, done, others)) => {
            let copy_error = |x: &Dumped| x.copy_error.as_deref().map(deploy::plain).or(old_copy.then(|| OLD_COPY.into()));
            let roles = |x: &Dumped| x.owner.is_none() && x.asset.as_deref().is_some_and(|a| a.starts_with("globals.") && a.ends_with(ROLES));
            let mut databases: Vec<Database> = asked
                .into_iter()
                .map(|d| {
                    let got = done.iter().find(|x| x.database == d.database && !roles(x));
                    let error = got.map_or(Some("The deployer did not say what became of it.".into()), |x| x.error.clone().map(|e| deploy::plain(&e)));
                    let uploaded = got.filter(|x| x.error.is_none());
                    let (asset_id, sha256) = (uploaded.and_then(|x| x.asset_id), uploaded.and_then(|x| x.sha256.clone()));
                    Database { bytes: got.map_or(0, |x| x.bytes), mark: marks.get(&d.database).cloned(), database: d.database, asset: d.asset, error, owner: d.owner, asset_id, sha256, copy_error: got.and_then(copy_error), ..Default::default() }
                })
                .collect();
            // The roles, and what Postgres has and Temuku did not make, dumped as its owner by a deployer that was asked to.
            let named = databases.len();
            for x in done.into_iter().filter(|x| roles(x) || !databases[..named].iter().any(|d| d.database == x.database)).collect::<Vec<_>>() {
                let uploaded = x.error.is_none();
                let (foreign, copy_error) = (!roles(&x), copy_error(&x));
                let (asset_id, sha256) = (x.asset_id.filter(|_| uploaded), x.sha256.filter(|_| uploaded));
                let asset = x.asset.map(|a| deploy::plain(&a)).unwrap_or_default();
                databases.push(Database { database: deploy::plain(&x.database), asset, bytes: x.bytes, error: x.error.map(|e| deploy::plain(&e)), owner: x.owner.map(|o| deploy::plain(&o)), asset_id, sha256, foreign, copy_error, ..Default::default() });
            }
            // An older deployer only names them: said with the run, which still worked.
            let known = "SELECT 1 FROM tenants WHERE app_id = ? AND name = ?";
            for name in others.into_iter().take(100) {
                if name != TEST_DATABASE && !app.conn().prepare_cached(known)?.exists(params![row.id, name])? {
                    databases.push(Database { database: deploy::plain(&name), note: Some("Not backed up: Temuku did not make this database.".into()), ..Default::default() });
                }
            }
            let failed: Vec<String> = databases.iter().filter_map(|d| Some(format!("{}: {}", d.database, d.error.as_ref()?))).collect();
            if copies {
                let failed = databases.iter().find_map(|d| d.copy_error.as_deref());
                // A file that was never made says nothing about the bucket.
                let tried = |d: &Database| d.error.is_none() && d.note.is_none() || d.error.as_deref().is_some_and(|e| e.ends_with(COPY_WORKED));
                if failed.is_some() || databases.iter().any(tried) {
                    bucket::noted(&app.conn(), failed, app.now())?;
                }
            }
            // Each file only says that it is not on GitHub.
            let message = github.map_or(failed.join(" "), |why| format!("{why} What the deployer could back up is in the bucket only."));
            (databases, message)
        }
        Err(e) => (vec![], github.map_or(e.clone(), |why| format!("{why} {e}"))),
    };
    // Only after a backup that worked, and counting only the days whose backup worked, this one included.
    if message.is_empty() {
        let prefix = prefix(&target.recipient, row);
        let sql = "SELECT DISTINCT tag FROM backups WHERE app_id = ? AND kind = 'backup' AND (outcome = 'ok' OR id = ?)";
        let tags = app.conn().prepare_cached(sql)?.query_map(params![row.id, id], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        let good: Vec<String> = tags.iter().filter_map(|t| t.strip_prefix(&prefix)).filter(|d| is_date(d)).map(str::to_owned).collect();
        if let Err(e) = prune(app, target, &prefix, keep, &good) {
            message = format!("Older backups could not be deleted: {e}");
        }
    }
    record(app, id, row, "backup", databases, message)
}

/// Notes how a run ended. After a backup or a test, the alert is open while the newest of either failed.
fn record(app: &App, id: &str, row: &Row, kind: &str, databases: Vec<Database>, message: String) -> Result<(), ApiError> {
    let (now, ok) = (app.now(), message.is_empty());
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    tx.prepare_cached("UPDATE backups SET ended = ?, outcome = ?, message = ?, databases = ? WHERE id = ?")?
        .execute(params![now, if ok { "ok" } else { "failed" }, alerts::clip(message), monitor::to_json(&databases)?, id])?;
    tx.prepare_cached(
        "DELETE FROM backups WHERE app_id = ?1 AND started < (SELECT started FROM backups WHERE app_id = ?1 ORDER BY started DESC, rowid DESC LIMIT 1 OFFSET ?2)
           AND (kind <> 'backup' OR outcome <> 'ok' OR started < ?3)",
    )?
    .execute(params![row.id, KEPT_RUNS - 1, now - (MAX_KEEP + 10) * DAY])?;
    let changed = match kind {
        "restore" => None,
        _ => evaluate(&tx, row, failing(&tx, &row.id, now)?, now)?,
    };
    tx.commit()?;
    deploy::publish(app, &conn, &row.id)?;
    if let Some(server) = changed {
        app.publish(&monitor::load_summary(&conn, server, now)?);
    }
    Ok(())
}

// ---- alert

/// Why the backups of the app do not work now: the newest backup or the newest weekly test that ended, and failed, or the
/// second copies of a whole day.
fn failing(conn: &Connection, app: &str, now: i64) -> rusqlite::Result<Option<String>> {
    let newest = "SELECT outcome = 'failed', message FROM backups WHERE app_id = ? AND kind = ? AND outcome <> 'running' ORDER BY started DESC, rowid DESC LIMIT 1";
    for (kind, why) in [("backup", "the backup failed."), ("test", "the weekly restore test failed.")] {
        if let Some((true, message)) = conn.prepare_cached(newest)?.query_row(params![app, kind], |r| Ok((r.get::<_, bool>(0)?, r.get::<_, String>(1)?))).optional()? {
            return Ok(Some(format!("{why} {message}")));
        }
    }
    if !conn.query_row("SELECT bucket_name <> '' FROM settings", [], |r| r.get(0))? {
        return Ok(None);
    }
    // Back from the newest run until one whose copies all worked.
    let mut query = conn.prepare_cached("SELECT started, databases FROM backups WHERE app_id = ? AND kind = 'backup' AND outcome <> 'running' ORDER BY started DESC, rowid DESC")?;
    let mut rows = query.query([app])?;
    let (mut why, mut since) = (None, now);
    while let Some(r) = rows.next()? {
        let databases: Vec<Database> = deploy::parsed(r, 1)?;
        match databases.into_iter().find_map(|d| Some(format!("{}: {}", d.database, d.copy_error?))) {
            Some(error) => (why, since) = (why.or(Some(error)), r.get(0)?),
            None => break,
        }
    }
    // An hour less, because no two daily runs are exactly a day apart.
    Ok(why.filter(|_| now - since >= DAY - HOUR).map(|e| format!("the copies in the bucket fail for a day. {e}")))
}

/// Opens the alert of the app with `failing` as its reason, or resolves it when that is None. Returns the server when that
/// changed. A second failure while it is open changes nothing.
fn evaluate(conn: &Connection, row: &Row, failing: Option<String>, now: i64) -> Result<Option<monitor::Server>, ApiError> {
    let open = open_alert(conn, &row.id)?;
    if failing.is_some() == open.is_some() {
        return Ok(None);
    }
    let Some(server) = monitor::servers(conn, None)?.into_iter().find(|s| s.id == row.server_id) else { return Ok(None) };
    let place = format!("{}: {}", server.name, row.title());
    match (failing, open) {
        (Some(why), _) => {
            let id = alerts::open(conn, &server, "backup", Some(&row.title()), format!("{place}: {why}"), now)?;
            conn.prepare_cached("UPDATE deploy_apps SET backup_alert = ? WHERE id = ?")?.execute(params![id, row.id])?;
        }
        (None, Some(id)) => alerts::resolve(conn, &id, &format!("{place}: the backups work again."), now)?,
        (None, None) => {}
    }
    Ok(Some(server))
}

fn open_alert(conn: &Connection, app: &str) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT a.id FROM deploy_apps d JOIN alerts a ON a.id = d.backup_alert WHERE d.id = ? AND a.resolved_at IS NULL")?
        .query_row([&app], |r| r.get(0))
        .optional()
}

/// The app is being removed or its backups are turned off, and its alert goes with them.
pub fn forget(conn: &Connection, app: &str, now: i64) -> rusqlite::Result<()> {
    open_alert(conn, app)?.map_or(Ok(()), |id| alerts::resolve_silently(conn, &id, now))
}

// ---- schedule

/// Runs as long as the hub.
pub async fn schedule(app: Shared) {
    let _ = app.blocking(restarted).await;
    // The deployers connect again first: a backup that is due would count as failed without them, and open an alert.
    tokio::time::sleep(Duration::from_secs(180)).await;
    let mut every = tokio::time::interval(Duration::from_secs(60));
    loop {
        every.tick().await;
        if let Err(e) = tick(&app).await {
            eprintln!("backups: {}", e.message);
        }
    }
}

/// A run that the hub did not see end is over: its answer is lost. The database of a restore stays as the hub keeps it,
/// left over and not ready, because the deployer may have finished it: an admin drops it by its name.
pub fn restarted(app: &App) -> Result<(), ApiError> {
    let backup = "The hub restarted during the backup. The next one tries again.";
    let restore = "The hub restarted during the restore. Its new database is left over: drop it under Other projects when it is not needed.";
    let volume = "The hub restarted during the restore. The deployer went on: the volume holds the backup, or all of what was in it before.";
    let sql = "UPDATE backups SET outcome = 'failed', ended = ?, message = CASE WHEN kind <> 'restore' THEN ? WHEN (SELECT managed IS NULL FROM deploy_apps WHERE id = app_id) THEN ? ELSE ? END
               WHERE outcome = 'running'";
    app.conn().execute(sql, params![app.now(), backup, volume, restore])?;
    Ok(())
}

/// Starts the backups and weekly tests that are due and opens the alert of a service whose last backup that worked is too
/// long ago.
pub async fn tick(app: &Shared) -> Result<(), ApiError> {
    let (backups, tests) = app.blocking(due).await?;
    for id in backups {
        let key = id.clone();
        match app.blocking(move |app| begin(app, &key, None)).await {
            Ok(plan) => drop(tokio::spawn(run(app.clone(), plan))),
            // The next minute tries again.
            Err(e) if e.code == "backup_running" => {}
            // Counts as a run, so that the alert says why, and is tried again after an hour.
            Err(e) => app.blocking(move |app| refused(app, &id, "backup", &e.message)).await?,
        }
    }
    for id in tests {
        let key = id.clone();
        match app.blocking(move |app| begin_test(app, &key)).await {
            Ok(plan) => drop(tokio::spawn(restore(app.clone(), plan))),
            Err(e) if e.code == "backup_running" => {}
            Err(e) => app.blocking(move |app| refused(app, &id, "test", &e.message)).await?,
        }
    }
    Ok(())
}

/// From 03:00 UTC on Sunday, as the weekly cleanup, for a day.
fn sunday(now: i64) -> bool {
    ((now - AT).div_euclid(DAY) + 4).rem_euclid(7) == 0
}

/// The services whose backup is due and has not started yet or failed an hour ago (volumes wait for their next time), and on Sundays those whose first
/// backup of the day ended and whose weekly test has not worked yet. Nothing without backup settings.
fn due(app: &App) -> Result<(Vec<String>, Vec<String>), ApiError> {
    if !backups::load(&app.conn())?.set {
        return Ok((vec![], vec![]));
    }
    let now = app.now();
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    tx.prepare_cached(&format!("UPDATE deploy_apps SET backup_since = ? WHERE {BACKED_UP} AND backup_off = 0 AND backup_since IS NULL"))?.execute([&now])?;
    // id, since, hours, last start, whether that failed, last end of one that worked, whether one runs.
    type Seen = (String, i64, i64, Option<i64>, Option<bool>, Option<i64>, bool);
    let found: Vec<Seen> = tx
        .prepare_cached(&format!(
            "SELECT a.id, a.backup_since, a.backup_hours, (SELECT max(started) FROM backups WHERE app_id = a.id AND kind = 'backup'),
               (SELECT outcome = 'failed' FROM backups WHERE app_id = a.id AND kind = 'backup' ORDER BY started DESC, rowid DESC LIMIT 1),
               (SELECT max(ended) FROM backups WHERE app_id = a.id AND kind = 'backup' AND outcome = 'ok'),
               EXISTS (SELECT 1 FROM backups WHERE app_id = a.id AND outcome = 'running')
             FROM deploy_apps a WHERE {BACKED_UP} AND a.backup_off = 0 AND a.current_id IS NOT NULL"
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?
        .collect::<Result<_, _>>()?;
    let (mut due, mut changed) = (vec![], vec![]);
    for (id, since, hours, last, failed, worked, running) in found {
        // Backups that were turned on count as a run, so the first one comes at the next time too. A run that is due decides
        // the alert itself.
        let last = last.unwrap_or(0);
        let is_new = last.max(since) < due_since(now, hours);
        let is_again = failed == Some(true) && last >= since && now - last >= AGAIN;
        let is_late = now - since.max(worked.unwrap_or(0)) > late(hours);
        if running || !(is_new || is_again || is_late) {
            continue;
        }
        let Some(row) = deploy::by_id(&tx, &id)? else { continue };
        // An app stands still for a backup of its volumes: one that always fails must not do that every hour.
        let is_due = is_new || (is_again && kind(&row) != Some(Kind::Volumes));
        // Volumes and Redis wait quietly for a deployer that knows them, and a volume for its first deploy.
        if kind(&row) != Some(Kind::Postgres) && (deploy::older_than(&tx, &row.server_id, ARCHIVES_SINCE)? || (kind(&row) == Some(Kind::Volumes) && volumes(app, &tx, &row)?.is_empty())) {
            continue;
        }
        match is_due {
            true => due.push(id),
            false if !is_late => {}
            false => changed.extend(evaluate(&tx, &row, Some(format!("no backup worked for {} hours.", late(hours) / HOUR)), now)?),
        }
    }
    let tests = match sunday(now) {
        false => vec![],
        // After the first backup of the day, with one that worked to test. One that failed is tried again after an hour.
        true => tx
            .prepare_cached(&format!(
                "SELECT a.id FROM deploy_apps a WHERE {BACKED_UP} AND a.managed IS NOT 'redis' AND a.backup_off = 0 AND a.current_id IS NOT NULL
                   AND EXISTS (SELECT 1 FROM backups WHERE app_id = a.id AND kind = 'backup' AND started >= ?1)
                   AND NOT EXISTS (SELECT 1 FROM backups WHERE app_id = a.id AND outcome = 'running')
                   AND NOT EXISTS (SELECT 1 FROM backups WHERE app_id = a.id AND kind = 'test' AND started >= ?1 AND (outcome <> 'failed' OR started > ?2))
                   AND EXISTS (SELECT 1 FROM backups WHERE app_id = a.id AND kind = 'backup' AND outcome = 'ok')"
            ))?
            .query_map([due_since(now, 24), now - AGAIN], |r| r.get(0))?
            .collect::<Result<_, _>>()?,
    };
    tx.commit()?;
    for server in changed {
        app.publish(&monitor::load_summary(&conn, server, now)?);
    }
    Ok((due, tests))
}

/// A backup of the schedule or a weekly test that could not start, noted as failed.
fn refused(app: &App, id: &str, kind: &str, why: &str) -> Result<(), ApiError> {
    let Some(row) = deploy::by_id(&app.conn(), id)? else { return Ok(()) };
    let now = app.now();
    let recipient = backups::load(&app.conn())?.public_key.unwrap_or_default();
    let tag = format!("{}{}", prefix(&recipient, &row), date(now));
    let run: String = app
        .conn()
        .prepare_cached("INSERT INTO backups (app_id, started, outcome, tag, kind) VALUES (?, ?, 'running', ?, ?) RETURNING id")?
        .query_row(params![id, now, tag, kind], |r| r.get(0))?;
    record(app, &run, &row, kind, vec![], why.into())
}

// ---- restores and the weekly test

/// One file to restore: into a new database kept as `tenant`, into its volume, or for the test into a temporary place. A
/// test leaves out one with `skip`, the reason.
struct Item {
    database: String,
    asset: String,
    asset_id: u64,
    sha256: String,
    owner: String,
    mark: String,
    into: Option<(String, String)>,
    skip: Option<String>,
    volume: bool,
    /// Of the test: a Postgres of its own with these roles, or for a volume that nothing is written.
    sandbox: Option<Sandbox>,
}

/// What a restore or a test needs. The token and the private key are dropped with it.
pub struct Restoring {
    id: String,
    kind: &'static str,
    row: Row,
    target: Target,
    identity: Zeroizing<String>,
    items: Vec<Item>,
}

/// The id on GitHub and the SHA-256 of a file of a backup. Every backup keeps them; without them nothing proves that the
/// file on GitHub is the one uploaded.
fn checked(d: &Database) -> Result<(u64, String), ApiError> {
    match (d.asset_id, &d.sha256) {
        (Some(id), Some(sha256)) => Ok((id, sha256.clone())),
        _ => Err(ApiError::conflict("no_checksum", "This backup holds no checksum of its files, so a file on GitHub cannot be told from one put in its place. Back up now and restore the new one.")),
    }
}

/// The backup `run` of the app, or its newest one that worked: the release and what it holds.
fn newest(conn: &Connection, app: &str, run: Option<&str>) -> Result<Option<(String, Vec<Database>)>, ApiError> {
    let sql = match run {
        Some(_) => "SELECT tag, databases FROM backups WHERE app_id = ?1 AND kind = 'backup' AND id = ?2",
        None => "SELECT tag, databases FROM backups WHERE app_id = ?1 AND kind = 'backup' AND outcome = 'ok' AND ?2 IS NULL ORDER BY started DESC, rowid DESC LIMIT 1",
    };
    Ok(conn.prepare_cached(sql)?.query_row(params![app, run], |r| Ok((r.get(0)?, deploy::parsed(r, 1)?))).optional()?)
}

/// The weekly test: each database of the newest backup that worked goes into a Postgres of its own with the roles of that
/// backup, and each volume is read to its end.
///
/// A deployer before 1.5.0 restores into a temporary database of the real Postgres, so one whose role is no longer the one it
/// was backed up with is left out with a note: its project and its data are gone, and a role of the same name of another
/// project must never own them. So is one that Temuku did not make.
pub fn begin_test(app: &App, id: &str) -> Result<Restoring, ApiError> {
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    let (tag, databases) = newest(&tx, id, None)?.ok_or_else(|| ApiError::conflict("no_backup", "No backup worked yet, so there is nothing to test."))?;
    let (row, target, run) = claim(app, &tx, id, "test", &|_, _| tag.clone(), None)?;
    let volume = kind(&row) == Some(Kind::Volumes);
    let roles = databases.iter().find(|d| d.is_roles());
    let sandbox = match deploy::older_than(&tx, &row.server_id, ARCHIVES_SINCE)? {
        true => None,
        false => Some(Sandbox { globals: roles.map(checked).transpose()? }),
    };
    let mut items = vec![];
    for d in databases.into_iter().filter(|d| d.error.is_none() && d.note.is_none() && !d.is_roles()) {
        let (asset_id, sha256) = checked(&d)?;
        let owner = if volume { String::new() } else { d.owner() };
        let (mark, skip) = match owner.as_str() {
            _ if sandbox.is_some() => (None, None),
            _ if d.foreign => (None, Some(format!("Not tested: Temuku did not make this database and keeps no role of {owner}, so it is restored by hand only."))),
            "postgres" => (Some(String::new()), None),
            role => match same_role(app, &tx, id, role, d.mark.as_deref())? {
                Some(mark) => (Some(mark), None),
                None => (None, Some(format!("Not tested: the role {role} that owned it was dropped, or its name now belongs to another project."))),
            },
        };
        items.push(Item { database: d.database, asset: d.asset, asset_id, sha256, owner, mark: mark.unwrap_or_default(), into: None, skip, volume, sandbox: sandbox.clone() });
    }
    let identity = backups::identity(app, &tx)?;
    tx.commit()?;
    deploy::publish(app, &conn, id)?;
    Ok(Restoring { id: run, kind: "test", row, target, identity, items })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Asked {
    /// The backup run.
    run: String,
    database: String,
}

/// A restore that an admin asked for: one file of a backup into `DATABASE_restored_YYYYMMDD`, a new database of the owner
/// of the one that was backed up. Nothing that exists is overwritten.
pub fn begin_restore(app: &App, user: &User, id: &str, asked: &Asked) -> Result<Restoring, ApiError> {
    let mut conn = app.conn();
    let row = backed_up(&conn, user, id)?;
    if kind(&row) != Some(Kind::Postgres) {
        return Err(ApiError::not_found("Only the databases of a Postgres that Temuku runs are restored here."));
    }
    let tx = conn.transaction()?;
    let missing = || ApiError::not_found("This backup holds no file of that database that worked. It may be past the kept backups.");
    let (tag, databases) = newest(&tx, &row.id, Some(&asked.run))?.ok_or_else(missing)?;
    let d = databases.into_iter().find(|d| d.database == asked.database && d.error.is_none() && d.note.is_none() && !d.is_roles()).ok_or_else(missing)?;
    if d.foreign {
        let how = format!("Temuku did not make {} and keeps no role of it, so it is restored by hand: download {} from the release {tag} on GitHub, decrypt it with the private key from the hub settings (age -d -i key.txt -o {0}.dump {1}), then make a new database owned by {} and run pg_restore -d NEW_DATABASE {0}.dump as that role.", d.database, d.asset, d.owner());
        return Err(ApiError::conflict("restore_by_hand", &how));
    }
    let (asset_id, sha256) = checked(&d)?;
    let owner = d.owner();
    let mark = match owner.as_str() {
        "postgres" => String::new(),
        role => same_role(app, &tx, &row.id, role, d.mark.as_deref())?
            .ok_or_else(|| ApiError::conflict("role_gone", &format!("The role {role} that owned this database was dropped, or its name now belongs to another project, so nothing can own a copy of it.")))?,
    };
    let by = deploy::actor(&tx, user)?;
    let (row, target, run) = claim(app, &tx, &row.id, "restore", &|_, _| tag.clone(), Some(&by))?;
    let name = tenants::restored_name(&tx, &row.id, &d.database, &date(app.now()).replace('-', ""))?;
    let tenant = tenants::keep_restored(app, &tx, &row.id, &name, &owner, &mark)?;
    deploy::note(&tx, &row.server_id, Some(&row.title()), &by, &format!("restore of {} from {tag} into {name} asked", d.database), app.now())?;
    let identity = backups::identity(app, &tx)?;
    tx.commit()?;
    deploy::publish(app, &conn, &row.id)?;
    let item = Item { database: d.database, asset: d.asset, asset_id, sha256, owner, mark, into: Some((name, tenant)), skip: None, volume: false, sandbox: None };
    Ok(Restoring { id: run, kind: "restore", row, target, identity, items: vec![item] })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskedVolume {
    /// The backup run.
    run: String,
    volume: String,
    /// The name of the app, typed, because the app stops and its data is replaced.
    name: String,
}

/// One backup of a volume put back into it. What is in it now is kept beside it on the server.
pub fn begin_restore_volume(app: &App, user: &User, id: &str, asked: &AskedVolume) -> Result<Restoring, ApiError> {
    let mut conn = app.conn();
    let row = backed_up(&conn, user, id)?;
    if kind(&row) != Some(Kind::Volumes) {
        return Err(ApiError::not_found("Only the volumes of an app are restored here."));
    }
    if asked.name != row.name {
        return Err(ApiError::bad("wrong_name", "Type the name of the app to replace the data in its volume."));
    }
    let tx = conn.transaction()?;
    let missing = || ApiError::not_found("This backup holds no file of that volume that worked. It may be past the kept backups.");
    let (tag, files) = newest(&tx, &row.id, Some(&asked.run))?.ok_or_else(missing)?;
    let d = files.into_iter().find(|d| d.database == asked.volume && d.error.is_none()).ok_or_else(missing)?;
    if !volumes(app, &tx, &row)?.contains(&d.database) {
        return Err(ApiError::conflict("volume_gone", "The version that runs does not have this volume. Deploy one that has it first."));
    }
    let (asset_id, sha256) = checked(&d)?;
    let by = deploy::actor(&tx, user)?;
    let (row, target, run) = claim(app, &tx, &row.id, "restore", &|_, _| tag.clone(), Some(&by))?;
    deploy::note(&tx, &row.server_id, Some(&row.title()), &by, &format!("restore of the volume {} from {tag} asked", d.database), app.now())?;
    let identity = backups::identity(app, &tx)?;
    tx.commit()?;
    deploy::publish(app, &conn, &row.id)?;
    let item = Item { database: d.database, asset: d.asset, asset_id, sha256, owner: String::new(), mark: String::new(), into: None, skip: None, volume: true, sandbox: None };
    Ok(Restoring { id: run, kind: "restore", row, target, identity, items: vec![item] })
}

/// One file after the other: the deployer downloads the file by the id that GitHub gave it at the upload, checks it
/// against the SHA-256 of the upload, decrypts and restores it. Every way it ends is noted; a restored database is kept
/// when it worked, forgotten when the deployer says it failed, and left over when nobody knows.
pub async fn restore(app: Shared, plan: Restoring) {
    let Restoring { id, kind, row, mut target, identity, items } = plan;
    let (mut databases, mut failed) = (vec![], vec![]);
    for item in items {
        if let Some(note) = item.skip {
            databases.push(Database { database: item.database, asset: item.asset, note: Some(note), ..Default::default() });
            continue;
        }
        // One token of the App per file, which only downloads: a token lasts an hour.
        let ready = github_app::ready(&app, &mut target, false).await;
        let restore = Restore {
            repository: target.repository.clone(),
            asset: item.asset_id,
            token: target.token.to_string(),
            identity: identity.to_string(),
            owner: item.owner.clone(),
            mark: item.mark.clone(),
            database: item.into.as_ref().map(|(name, _)| name.clone()),
            sha256: item.sha256.clone(),
            sandbox: item.sandbox.clone(),
        };
        let volume = item.volume.then(|| item.database.clone());
        let mut result = match ready {
            Ok(()) => deployer::restore(&app, &row.server_id, row.slug.clone(), volume, restore).await,
            Err(e) => Err((e, false)),
        };
        if let Some((name, tenant)) = item.into.clone() {
            match &mut result {
                Err((why, true)) => *why += &format!(" The database {name} is left over: drop it under Other projects when it is not needed."),
                done => {
                    let ok = done.is_ok();
                    let _ = app.blocking(move |app| Ok(tenants::restored(&app.conn(), &tenant, ok)?)).await;
                }
            }
        }
        let (tables, error) = match result {
            Ok(tables) => (Some(tables), None),
            Err((e, _)) => (None, Some(e)),
        };
        failed.extend(error.as_ref().map(|e| format!("{}: {e}", item.database)));
        let kept = item.volume && item.sandbox.is_none() && error.is_none();
        let note = kept.then(|| format!("What was in it before is in the volume temuku-{}-{}-before-DATE on the server. Delete that by hand when it is not needed: docker volume ls, then docker volume rm.", row.slug, item.database));
        databases.push(Database { database: item.database, asset: item.asset, error, tables, restored: item.into.map(|(name, _)| name), note, ..Default::default() });
    }
    let _ = app.blocking(move |app| record(app, &id, &row, kind, databases, failed.join(" "))).await;
}

// ---- routes

#[derive(Serialize)]
pub struct View {
    /// The hub has backup settings.
    available: bool,
    repository: Option<String>,
    on: bool,
    keep: i64,
    /// Between two backups: 1, 6, 12 or 24.
    hours: i64,
    /// Unix seconds of the next backup, while they are on.
    next: Option<i64>,
    /// Newest first: backups, weekly tests and restores.
    runs: Vec<Run>,
    /// The newest weekly test.
    test: Option<Run>,
    /// Restored databases that no project uses yet.
    restored: Vec<tenants::Restored>,
    /// The name that a restore of each database of the runs gets now.
    targets: BTreeMap<String, String>,
}

#[derive(Serialize)]
pub struct Run {
    id: String,
    /// backup, test or restore.
    kind: String,
    started: i64,
    ended: Option<i64>,
    outcome: String,
    message: String,
    /// GitHub release.
    tag: String,
    databases: Value,
    by: Option<String>,
}

pub fn view(app: &App, user: &User, id: &str) -> Result<View, ApiError> {
    let conn = app.conn();
    let row = backed_up(&conn, user, id)?;
    let (off, keep, hours): (bool, i64, i64) = conn.query_row("SELECT backup_off, backup_keep, backup_hours FROM deploy_apps WHERE id = ?", [&row.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let settings = backups::load(&conn)?;
    let runs = |filter: &str, limit: i64| -> rusqlite::Result<Vec<Run>> {
        let sql = format!("SELECT id, started, ended, outcome, message, tag, databases, by, kind FROM backups WHERE app_id = ? {filter} ORDER BY started DESC, rowid DESC LIMIT ?");
        conn.prepare_cached(&sql)?
            .query_map(params![row.id, limit], |r| {
                Ok(Run { id: r.get(0)?, kind: r.get(8)?, started: r.get(1)?, ended: r.get(2)?, outcome: r.get(3)?, message: r.get(4)?, tag: r.get(5)?, databases: deploy::parsed(r, 6)?, by: r.get(7)? })
            })?
            .collect()
    };
    let (test, runs) = (runs("AND kind = 'test'", 1)?.pop(), runs("", SHOWN_RUNS)?);
    let day = date(app.now()).replace('-', "");
    let mut targets = BTreeMap::new();
    for database in runs.iter().filter(|r| r.kind == "backup" && kind(&row) == Some(Kind::Postgres)).flat_map(|r| r.databases.as_array().into_iter().flatten()).filter(|d| !d["asset"].as_str().is_some_and(|a| a.ends_with(ROLES))).filter_map(|d| d["database"].as_str()) {
        if !targets.contains_key(database) {
            targets.insert(database.to_string(), tenants::restored_name(&conn, &row.id, database, &day)?);
        }
    }
    let next = (settings.set && !off).then(|| due_since(app.now(), hours) + hours * HOUR);
    Ok(View { available: settings.set, repository: settings.repository, on: !off, keep, hours, next, runs, test, restored: tenants::restored_list(&conn, &row.id)?, targets })
}

/// A service that has backups, seen by an admin.
fn backed_up(conn: &Connection, user: &User, id: &str) -> Result<Row, ApiError> {
    if !user.admin {
        return Err(ApiError::admin_only());
    }
    let row = deploy::find(conn, user, id)?;
    if kind(&row).is_some() { Ok(row) } else { Err(nothing()) }
}

pub async fn get(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<View>, ApiError> {
    app.blocking(move |app| view(app, &user, &id).map(Json)).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    on: Option<bool>,
    keep: Option<i64>,
    hours: Option<i64>,
}

pub async fn update(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(change): Body<Change>) -> Result<Json<View>, ApiError> {
    if change.keep.is_some_and(|k| !(1..=MAX_KEEP).contains(&k)) {
        return Err(ApiError::bad("invalid_keep", "Keep the backups of 1 to 90 days."));
    }
    if change.hours.is_some_and(|h| ![1, 6, 12, 24].contains(&h)) {
        return Err(ApiError::bad("invalid_hours", "Back up every 1, 6, 12 or 24 hours."));
    }
    app.blocking(move |app| {
        let now = app.now();
        let mut conn = app.conn();
        let row = backed_up(&conn, &user, &id)?;
        let tx = conn.transaction()?;
        let mut what = vec![];
        if let Some(keep) = change.keep {
            tx.execute("UPDATE deploy_apps SET backup_keep = ? WHERE id = ?", params![keep, row.id])?;
            what.push(format!("backups keep {keep} days"));
        }
        if let Some(hours) = change.hours {
            tx.execute("UPDATE deploy_apps SET backup_hours = ? WHERE id = ?", params![hours, row.id])?;
            what.push(if hours == 1 { "a backup every hour".into() } else { format!("a backup every {hours} hours") });
        }
        match change.on {
            Some(true) => {
                // Turned on now, so the time without a backup counts from now.
                tx.execute("UPDATE deploy_apps SET backup_off = 0, backup_since = ? WHERE id = ? AND backup_off = 1", params![now, row.id])?;
                what.push("backups on".into());
            }
            Some(false) => {
                tx.execute("UPDATE deploy_apps SET backup_off = 1 WHERE id = ?", [&row.id])?;
                forget(&tx, &row.id, now)?;
                what.push("backups off".into());
            }
            None => {}
        }
        if !what.is_empty() {
            deploy::note(&tx, &row.server_id, Some(&row.title()), &deploy::actor(&tx, &user)?, &what.join(", "), now)?;
        }
        tx.commit()?;
        drop(conn);
        view(app, &user, &id).map(Json)
    })
    .await
}

/// "Restore": starts at once and answers 202; the page follows the run in the list and then lists the new database.
pub async fn restore_now(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(asked): Body<Asked>) -> Result<StatusCode, ApiError> {
    let plan = app.blocking(move |app| begin_restore(app, &user, &id, &asked)).await?;
    tokio::spawn(restore(app, plan));
    Ok(StatusCode::ACCEPTED)
}

/// "Restore" of a volume, as above. The app stops meanwhile.
pub async fn restore_volume_now(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(asked): Body<AskedVolume>) -> Result<StatusCode, ApiError> {
    let plan = app.blocking(move |app| begin_restore_volume(app, &user, &id, &asked)).await?;
    tokio::spawn(restore(app, plan));
    Ok(StatusCode::ACCEPTED)
}

/// "Back up now": starts at once and answers 202; the page follows the run in the list.
pub async fn start(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let plan = app
        .blocking(move |app| {
            let row = backed_up(&app.conn(), &user, &id)?;
            let by = deploy::actor(&app.conn(), &user)?;
            let plan = begin(app, &row.id, Some(&by))?;
            deploy::note(&app.conn(), &row.server_id, Some(&row.title()), &by, "backup asked", app.now())?;
            Ok(plan)
        })
        .await?;
    tokio::spawn(run(app, plan));
    Ok(StatusCode::ACCEPTED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_and_tags() {
        // 2026-12-19 02:59:59 and 03:00:00 UTC.
        let three = 1_797_649_200;
        assert_eq!(date(three), "2026-12-19");
        assert_eq!(due_since(three, 24), three);
        assert_eq!(due_since(three - 1, 24), three - DAY);
        assert_eq!(due_since(three + DAY - 1, 24), three);
        // At 03:00, 09:00, 15:00 and 21:00, at 03:00 and 15:00, and at every whole hour.
        assert_eq!([0, 6, 12, 18].map(|h| due_since(three + h * HOUR + 1, 6)), [0, 6, 12, 18].map(|h| three + h * HOUR));
        assert_eq!((due_since(three + 6 * HOUR - 1, 6), due_since(three - 1, 12)), (three, three - 12 * HOUR));
        assert_eq!(due_since(three + 90 * 60, 1), three + HOUR);
        assert_eq!([1, 6, 12, 24].map(|h| late(h) / HOUR), [8, 14, 26, 50]);
        // 2026-12-20 is a Sunday: from 03:00 for a day.
        assert_eq!([three, three + DAY - 1, three + DAY, three + 2 * DAY - 1, three + 2 * DAY].map(sunday), [false, false, true, true, false]);
        assert!(is_date("2026-12-19"));
        for bad in ["2026-12-1", "2026-12-190", "2026/12/19", "x026-12-19", "2026-12-19/x", ""] {
            assert!(!is_date(bad), "{bad}");
        }
    }
}
