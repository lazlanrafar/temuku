//! The backup of the hub itself, every 6 hours: a copy of its database and the key file that opens the sealed values in it, each
//! encrypted with age for the public key of the backups, in a release of the same repository and in the bucket of the second
//! copy. The two together are every
//! project, env value and login, so they leave this computer only encrypted. An alert belongs to a server, so a failure
//! is told on the channels instead and shown in the settings.
use crate::{
    api::ApiError,
    alerts,
    backup_runs::{date, day, due_since, github_said, is_date, prune, time, DAY},
    backups::{self, Target},
    bucket, db, deploy, github_app, notify, vault, App, Shared,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Seek},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::Duration,
};
use temuku_age::{encrypt, Recipient};

const KEEP: i64 = 14;
const HOURS: i64 = 6;
const KEPT_RUNS: i64 = 100;
/// After one that failed.
const AGAIN: i64 = 3600;

/// The newest one that ended.
#[derive(Serialize)]
pub struct Newest {
    at: i64,
    ok: bool,
    message: String,
    bytes: i64,
    /// GitHub release.
    tag: String,
    /// End of the newest one that worked.
    worked_at: Option<i64>,
}

pub fn newest(conn: &Connection) -> rusqlite::Result<Option<Newest>> {
    let sql = "SELECT ended, ok, message, bytes, tag, (SELECT max(ended) FROM hub_backups WHERE ok = 1) FROM hub_backups WHERE ok IS NOT NULL ORDER BY rowid DESC LIMIT 1";
    conn.query_row(sql, [], |r| Ok(Newest { at: r.get(0)?, ok: r.get(1)?, message: r.get(2)?, bytes: r.get(3)?, tag: r.get(4)?, worked_at: r.get(5)? })).optional()
}

/// Runs as long as the hub.
pub async fn schedule(app: Shared) {
    let mut every = tokio::time::interval(Duration::from_secs(60));
    loop {
        every.tick().await;
        if let Err(e) = tick(&app).await {
            eprintln!("backup of the hub: {}", e.message);
        }
    }
}

/// Backs up when none worked since the last time that one was due, so the first one comes at once.
pub async fn tick(app: &Shared) -> Result<(), ApiError> {
    let Some((run, tag, started)) = app.blocking(begin).await? else { return Ok(()) };
    let release = tag.clone();
    let result = match app.blocking(|app| backups::target(app, &app.conn())).await {
        Ok(Some(mut target)) => {
            // Without GitHub the copy still goes to the bucket.
            let ready = github_app::ready(app, &mut target, true).await;
            app.blocking(move |app| Ok(back_up(app, &target, ready, &release, started))).await.unwrap_or_else(|e| Err(e.message))
        }
        Ok(None) => Err("The backup settings were removed.".into()),
        Err(e) => Err(e.message),
    };
    app.blocking(move |app| finish(app, run, result)).await
}

/// Notes the run before it starts: one that takes the hub down with it is not tried again at once.
fn begin(app: &App) -> Result<Option<(i64, String, i64)>, ApiError> {
    let (conn, now) = (app.conn(), app.now());
    let settings = backups::load(&conn)?;
    let (tried, worked): (Option<i64>, Option<i64>) =
        conn.query_row("SELECT max(started), max(started) FILTER (WHERE ok = 1) FROM hub_backups", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let waits = tried.is_some_and(|t| (now - t).abs() < AGAIN);
    let Some(recipient) = settings.public_key.filter(|_| settings.set && !waits && worked.unwrap_or(0) < due_since(now, HOURS)) else { return Ok(None) };
    let tag = format!("{}{}", prefix(&recipient), date(now));
    let run = conn.query_row("INSERT INTO hub_backups (started, tag) VALUES (?, ?) RETURNING rowid", params![now, tag], |r| r.get(0))?;
    Ok(Some((run, tag, now)))
}

/// Beside the services of `backup_runs`, whose part always holds a `-`.
fn prefix(recipient: &str) -> String {
    format!("backup/{}/hub/", recipient.get(4..12).unwrap_or_default())
}

/// The size of what went to GitHub, and why older days could not be deleted or the copy in the bucket failed, which is no
/// failure of this backup. `ready` is why GitHub cannot be asked.
fn back_up(app: &App, target: &Target, ready: Result<(), String>, tag: &str, started: i64) -> Result<(i64, String), String> {
    let recipient: Recipient = target.recipient.parse().map_err(|_| "The public key of the backups is damaged.")?;
    let dir = &app.config.data_dir;
    let failed = |what: &str, e: &dyn std::fmt::Display| format!("The hub could not {what} ({e}).");
    let mut key = Err(io::Error::other("not read"));
    let database = nameless(dir, |path| {
        db::copy(dir, path).map_err(io::Error::other)?;
        // The one of this copy: somebody can rotate the key at any moment.
        key = vault::file_of(&app.config, path);
        Ok(())
    })
    .map_err(|e| failed("copy its database", &e))?;
    let key = key.map_err(|e| failed("read its key file", &e))?;
    let copy = bucket::target(app, &app.conn(), tag).map_err(|e| e.message)?;
    let mut github = ready.and_then(|()| day(app, &target.repository, &target.token, tag, &format!("the hub on {}", date(started))));
    if let (Err(e), None) = (&github, &copy) {
        return Err(e.clone());
    }
    let earlier = "SELECT count(*) > 1 FROM hub_backups WHERE tag = ?";
    // Nothing in the bucket is replaced, and only an earlier run may tell what is there.
    let again = copy.is_some() && app.conn().query_row(earlier, [tag], |r| r.get(0)).map_err(|e| failed("read its older backups", &e))?;
    let at = if again || github.as_ref().is_ok_and(|(_, assets)| assets.iter().any(|(_, _, uploaded)| *uploaded)) { format!(".{}", time(started)) } else { String::new() };
    let (mut bytes, mut copied) = (0, Ok(()));
    for (from, name) in [(database, format!("temuku{at}.db.age")), (key, format!("temuku{at}.key.age"))] {
        let mut file = nameless(dir, |_| Ok(())).map_err(|e| failed("write the encrypted copy", &e))?;
        encrypt(&recipient, BufReader::new(from), BufWriter::new(&file)).map_err(|e| failed("write the encrypted copy", &e))?;
        let size = file.stream_position().and_then(|size| file.rewind().map(|()| size)).map_err(|e| failed("read the encrypted copy", &e))?;
        if let Ok((release, _)) = &github {
            let sent = (app.upload)(&format!("/repos/{}/releases/{release}/assets?name={name}", target.repository), &target.token, &file);
            match sent {
                Ok((201, answer)) if answer["state"] == "uploaded" && answer["size"] == size => bytes += size as i64,
                Ok((201, _)) => github = Err(format!("GitHub did not take all of {name}.")),
                Ok((status, _)) => github = Err(github_said(status)),
                Err(e) => github = Err(e),
            }
        }
        match &copy {
            Some(copy) if copied.is_ok() => copied = file.rewind().and_then(|()| sha256(&mut file)).and_then(|sha| file.rewind().map(|()| sha)).map_err(|e| failed("read the encrypted copy", &e)).and_then(|sha| (app.bucket)(copy, &name, &mut file, size, &sha)),
            None if github.is_err() => break,
            _ => {}
        }
    }
    if copy.is_some() {
        bucket::noted(&app.conn(), copied.as_ref().err().map(String::as_str), app.now()).map_err(|e| failed("note the copy", &e))?;
    }
    if let Err(e) = github {
        return Err(if copy.is_some() && copied.is_ok() { format!("{e} The copy in the bucket worked.") } else { e });
    }
    let prefix = prefix(&target.recipient);
    let good = good_days(app, &prefix, tag).map_err(|e| failed("read its older backups", &e))?;
    let left = prune(app, target, &prefix, KEEP, &good).err().map(|e| format!("Older backups could not be deleted: {e}"));
    let copied = copied.err().map(|e| format!("The copy in the bucket failed: {e}"));
    Ok((bytes, [left, copied].into_iter().flatten().collect::<Vec<_>>().join(" ")))
}

fn sha256(file: &mut File) -> io::Result<String> {
    let mut hash = Sha256::new();
    io::copy(file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

/// The days with a backup that worked, the one of `tag` included.
fn good_days(app: &App, prefix: &str, tag: &str) -> rusqlite::Result<Vec<String>> {
    let conn = app.conn();
    let mut tags = conn.prepare_cached("SELECT DISTINCT tag FROM hub_backups WHERE ok = 1 OR tag = ?")?;
    let tags = tags.query_map([tag], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
    Ok(tags.iter().filter_map(|t| t.strip_prefix(prefix)).filter(|d| is_date(d)).map(str::to_owned).collect())
}

/// A file in the data folder that only its handle reaches once `fill` wrote it, so nothing is left however the hub ends.
fn nameless(dir: &Path, fill: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<File> {
    let path = dir.join("backup.tmp");
    match fs::remove_file(&path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let file = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&path)?;
    let filled = fill(&path);
    fs::remove_file(&path)?;
    filled.map(|()| file)
}

/// Notes how it ended. Told when it starts to fail and when it works again.
fn finish(app: &App, run: i64, result: Result<(i64, String), String>) -> Result<(), ApiError> {
    let now = app.now();
    let (ok, bytes, message) = match result {
        Ok((bytes, left)) => (true, bytes, left),
        Err(e) => (false, 0, alerts::clip(deploy::plain(&e))),
    };
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    let failed_before = newest(&tx)?.is_some_and(|n| !n.ok);
    tx.execute("UPDATE hub_backups SET ended = ?, ok = ?, bytes = ?, message = ? WHERE rowid = ?", params![now, ok, bytes, message, run])?;
    // The good days that retention counts stay, however many runs failed since.
    tx.execute("DELETE FROM hub_backups WHERE rowid <= ? AND (ok IS NOT 1 OR started < ?)", params![run - KEPT_RUNS, now - 10 * KEEP * DAY])?;
    if ok == failed_before {
        let told = if ok { "Backups: the backup of the hub works again.".into() } else { format!("Backups: the backup of the hub failed. {message}") };
        notify::queue(&tx, &json!({ "event": "backup", "kind": null, "server": null, "subject": null, "message": told, "at": now }), None, now)?;
    }
    tx.commit()?;
    Ok(())
}
