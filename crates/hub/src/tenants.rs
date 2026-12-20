//! What a database that Temuku runs keeps for each other project of the server that uses it: a database with an owner role
//! of the same name, and a read role once one is referenced, or a Redis database number. That project's apps get these as
//! the values of the database, so no other project ever gets those of the superuser. Postgres makes them when the project
//! is applied, before its apps deploy, through psql in its running container (see the deployer's tenant.rs).
use crate::{
    api::ApiError,
    auth::{random_hex, User},
    deploy::{self, Row},
    deployer, managed, monitor,
    projects::{self, Loaded},
    references, vault, App, Shared,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use temuku_proto::deploy::{check, Tenant};

/// Redis has the numbers 0 to 15, and 0 stays with its own project.
const MAX_REDIS: i64 = 15;
/// What a database offers that is no secret: using only these needs no database of its own.
const PLAIN: [&str; 3] = ["HOST", "PORT", "DOMAIN"];
const READ: [&str; 3] = ["DATABASE_READ_URL", "POSTGRES_READ_USER", "POSTGRES_READ_PASSWORD"];

#[derive(Serialize, Deserialize)]
struct Passwords {
    password: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read_password: Option<String>,
    /// In the comment of its roles: made once with the database, never changed, so a role of an older database of the same
    /// name, left in a volume that is used again, is not taken for this one.
    #[serde(default)]
    mark: String,
}

/// A database that Temuku runs in another project, as the scope of a project holds it.
pub struct Foreign {
    id: String,
    /// Postgres has what the project got so far.
    ready: bool,
    read: bool,
}

struct Kept {
    id: String,
    /// None once that project is deleted.
    project: Option<String>,
    /// The database.
    name: Option<String>,
    /// Its owner, when that is not `name`: a database restored from a backup.
    role: Option<String>,
    redis: Option<i64>,
    secrets: Option<Vec<u8>>,
    version: i64,
    done: i64,
}

impl Kept {
    fn role(&self) -> String {
        self.role.clone().or_else(|| self.name.clone()).unwrap_or_default()
    }
}

const KEPT: &str = "SELECT id, project_id, name, redis, secrets, version, done, role FROM tenants";

fn kept_row(r: &rusqlite::Row) -> rusqlite::Result<Kept> {
    Ok(Kept { id: r.get(0)?, project: r.get(1)?, name: r.get(2)?, redis: r.get(3)?, secrets: r.get(4)?, version: r.get(5)?, done: r.get(6)?, role: r.get(7)? })
}

fn kept(conn: &Connection, db: &str, project: &str) -> rusqlite::Result<Option<Kept>> {
    conn.prepare_cached(&format!("{KEPT} WHERE app_id = ? AND project_id = ?"))?.query_row([&db, &project], kept_row).optional()
}

fn passwords(app: &App, conn: &Connection, kept: &Kept) -> Result<Passwords, ApiError> {
    let sealed = kept.secrets.as_deref().ok_or_else(|| ApiError::internal("passwords of a database", "gone"))?;
    let plain = vault::open(app, conn, &place(conn, &kept.id)?, sealed)?;
    // The error of serde would quote a value.
    serde_json::from_slice(&plain).map_err(|_| ApiError::internal("passwords of a database", "not readable"))
}

/// The place of sealed passwords names the old number of a database kept from before the ids were CUID2s.
fn place(conn: &Connection, id: &str) -> rusqlite::Result<String> {
    let sealed_as: Option<String> = conn.prepare_cached("SELECT coalesce(CAST(old_id AS TEXT), id) FROM tenants WHERE id = ?")?.query_row([id], |r| r.get(0)).optional()?;
    Ok(format!("tenants/{}/secrets", sealed_as.as_deref().unwrap_or(id)))
}

fn store(app: &App, conn: &Connection, id: &str, passwords: &Passwords, version: i64) -> Result<(), ApiError> {
    let sealed = vault::seal(app, conn, &place(conn, id)?, monitor::to_json(passwords)?.as_bytes())?;
    conn.prepare_cached("UPDATE tenants SET secrets = ?, version = ? WHERE id = ?")?.execute(params![sealed, version, id])?;
    Ok(())
}

/// The env that `project` sees of database `db` of another project, whose own env is `own`. Every key is there from the
/// start, empty until Postgres has the database and role of the project: references are not broken meanwhile, and
/// `check_ready` keeps such a value from every deploy.
pub fn env(app: &App, conn: &Connection, db: &str, kind: &str, project: &str, own: &BTreeMap<String, String>) -> Result<(BTreeMap<String, String>, Foreign), ApiError> {
    let keys: &[&str] = match kind {
        managed::POSTGRES => &["POSTGRES_USER", "POSTGRES_DB", "POSTGRES_PASSWORD", "POSTGRES_READ_USER", "POSTGRES_READ_PASSWORD"],
        _ => &["REDISCLI_AUTH", "REDIS_DB"],
    };
    let mut env: BTreeMap<String, String> = keys.iter().map(|k| (k.to_string(), String::new())).collect();
    let Some(kept) = kept(conn, db, project)?.filter(|k| k.done >= k.version) else { return Ok((env, Foreign { id: db.into(), ready: false, read: false })) };
    let mut read = false;
    match (&kept.name, kept.redis) {
        (Some(name), _) => {
            let (p, role) = (passwords(app, conn, &kept)?, kept.role());
            env.extend([("POSTGRES_USER", role.clone()), ("POSTGRES_DB", name.clone()), ("POSTGRES_PASSWORD", p.password)].map(|(k, v)| (k.to_string(), v)));
            if let Some(password) = p.read_password {
                env.extend([("POSTGRES_READ_USER", format!("{role}_read")), ("POSTGRES_READ_PASSWORD", password)].map(|(k, v)| (k.to_string(), v)));
                read = true;
            }
        }
        // The same password for every project: the owner chose no shield between them in Redis (D41).
        (None, Some(number)) => env.extend([("REDISCLI_AUTH", own.get("REDISCLI_AUTH").cloned().unwrap_or_default()), ("REDIS_DB", number.to_string())].map(|(k, v)| (k.to_string(), v))),
        (None, None) => {}
    }
    Ok((env, Foreign { id: db.into(), ready: true, read }))
}

/// The databases of other projects that these apps use by more than their address, and whether one asks for a read role.
fn needs(loaded: &Loaded, apps: &[Row]) -> BTreeMap<String, bool> {
    let mut all = BTreeMap::new();
    for row in apps {
        for (service, key) in references::reached(&loaded.scope, &row.name) {
            if loaded.foreign.contains_key(&service) && !PLAIN.contains(&key.as_str()) {
                *all.entry(service).or_default() |= READ.contains(&key.as_str());
            }
        }
    }
    all
}

/// Refuses a deploy that would use a database of another project before Postgres has what it needs: CI and agents deploy
/// one app, only Apply makes the database.
pub fn check_ready(loaded: &Loaded, row: &Row) -> Result<(), ApiError> {
    for (service, read) in needs(loaded, std::slice::from_ref(row)) {
        let found = &loaded.foreign[&service];
        if !found.ready || (read && !found.read) {
            let message = format!("It uses {}, which gets a database for this project when the project is applied. Apply the project first.", service.replace('.', "/"));
            return Err(ApiError::conflict("database_not_ready", &message));
        }
    }
    Ok(())
}

/// What Postgres has to make, change or drop, and what the hub notes when it is done. The passwords are read when it runs.
pub struct Job {
    id: String,
    server: String,
    slug: String,
    /// `PROJECT/NAME` of the database.
    title: String,
    /// Whose apps wait for new values once it is done.
    project: Option<String>,
    /// Of the database and its roles.
    name: String,
    drop: bool,
}

/// The server, the slug, `PROJECT/NAME` and the kind of a database.
fn about(conn: &Connection, db: &str) -> rusqlite::Result<(String, String, String, String)> {
    conn.prepare_cached(
        "SELECT a.server_id, a.slug, p.name || '/' || s.name, a.managed FROM deploy_apps a JOIN services s ON s.id = a.id JOIN projects p ON p.id = s.project_id WHERE a.id = ?",
    )?
    .query_row([&db], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
}

/// Before a job is asked for: a deployer that knows it and is there.
fn gate(app: &App, conn: &Connection, server: &str) -> Result<(), ApiError> {
    if deploy::outdated(conn, server)? {
        return Err(ApiError::conflict("deployer_outdated", "The deployer on this server is too old to make a database for each project. Update it with its install command."));
    }
    match deployer::connected(app, server) {
        true => Ok(()),
        false => Err(deployer::offline()),
    }
}

/// The name of the project, or with the start of its id when that is taken (by a project of that name before, as a database
/// or a role) or kept by Postgres. Names made before the ids were CUID2s stay as they are, with the old number.
fn new_name(conn: &Connection, db: &str, title: &str, project: &str) -> Result<String, ApiError> {
    let taken = |name: &str| conn.prepare_cached("SELECT 1 FROM tenants WHERE app_id = ?1 AND (name = ?2 OR role = ?2)")?.exists(params![db, name]);
    let project = project.get(..8).unwrap_or(project);
    for name in [title.to_string(), format!("{title}-{project}")] {
        if check::tenant_name(&name) && !taken(&name)? {
            return Ok(name);
        }
    }
    Err(ApiError::conflict("name_taken", &format!("A database named {title} or {title}-{project} is already kept. Drop the one that is left over first.")))
}

/// Keeps a database or a Redis number for each database of another project that these apps use, and returns what Postgres
/// does not have yet. The transaction must be committed before the jobs run, so that a lost answer only repeats them.
pub fn prepare(app: &App, conn: &Connection, project: &projects::Project, apps: &[Row]) -> Result<Vec<Job>, ApiError> {
    let loaded = projects::load(app, conn, &project.id)?;
    let mut jobs = Vec::new();
    for (service, read) in needs(&loaded, apps) {
        let db = loaded.foreign[&service].id.clone();
        let (server, slug, title, kind) = about(conn, &db)?;
        let named = |mut e: ApiError| {
            e.message = format!("{title}: {}", e.message);
            e
        };
        let kept = match kept(conn, &db, &project.id)? {
            Some(kept) => kept,
            None if kind == managed::REDIS => {
                let used: Vec<i64> = conn.prepare_cached("SELECT redis FROM tenants WHERE app_id = ? AND redis IS NOT NULL")?.query_map([&db], |r| r.get(0))?.collect::<Result<_, _>>()?;
                let free = (1..=MAX_REDIS).find(|n| !used.contains(n)).ok_or_else(|| {
                    ApiError::conflict("redis_full", &format!("{title} gives each project a Redis database from 1 to 15, and all are taken. A number is free again when its project is deleted."))
                })?;
                conn.prepare_cached("INSERT INTO tenants (app_id, project_id, redis, done) VALUES (?, ?, ?, 1)")?.execute(params![db, project.id, free])?;
                continue;
            }
            None => {
                let name = new_name(conn, &db, &project.name, &project.id).map_err(named)?;
                let id: String = conn.prepare_cached("INSERT INTO tenants (app_id, project_id, name) VALUES (?, ?, ?) RETURNING id")?.query_row(params![db, project.id, name], |r| r.get(0))?;
                store(app, conn, &id, &Passwords { password: managed::password(), read_password: None, mark: random_hex(16) }, 1)?;
                kept(conn, &db, &project.id)?.ok_or_else(|| ApiError::internal("database of a project", "gone"))?
            }
        };
        let Some(name) = kept.name.clone() else { continue };
        let mut p = passwords(app, conn, &kept)?;
        let mut version = kept.version;
        if read && p.read_password.is_none() {
            p.read_password = Some(managed::password());
            version += 1;
            store(app, conn, &kept.id, &p, version)?;
        }
        if kept.done < version {
            gate(app, conn, &server).map_err(named)?;
            jobs.push(Job { id: kept.id, server, slug, title, project: Some(project.id.clone()), name, drop: false });
        }
    }
    Ok(jobs)
}

/// Two jobs of one role must reach Postgres in the order of its passwords, or it keeps an older one than the hub. So one job
/// runs at a time, with what the hub keeps when it starts. shortcut: one lock for every server, so a slow database delays
/// the jobs of the others; key it by server when that hurts.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How the deployer begins its answer when Postgres refused a statement of the SQL, see its tenant.rs.
const REFUSED: &str = "psql ended with exit code 3:";

/// Has Postgres do the jobs one after the other, and notes each that is done. Returns the apps that wait for new values.
pub async fn run(app: &Shared, jobs: Vec<Job>) -> Result<Vec<String>, ApiError> {
    let _one = ONE_AT_A_TIME.lock().await;
    let mut different = Vec::new();
    for Job { id, server, slug, title, project, drop, .. } in jobs {
        let key = id.clone();
        let Some((version, tenant)) = app.blocking(move |app| latest(app, &key, drop)).await? else { continue };
        if let Err(mut e) = deployer::tenant(app, &server, slug, tenant).await {
            if !drop && e.message.starts_with(REFUSED) {
                if let Some(name) = app.blocking(move |app| renamed(app, &id)).await? {
                    e.message += &format!(" The next apply makes it as {name}.");
                }
            }
            e.message = format!("{title}: {}", e.message);
            return Err(e);
        }
        different.extend(app.blocking(move |app| done(app, &id, version, project.as_deref(), drop)).await?);
    }
    Ok(different)
}

/// What Postgres is to have now, and the version of its passwords. None when a job that ran meanwhile did it already.
fn latest(app: &App, id: &str, drop: bool) -> Result<Option<(i64, Tenant)>, ApiError> {
    let conn = app.conn();
    let Some(kept) = conn.prepare_cached(&format!("{KEPT} WHERE id = ?"))?.query_row([&id], kept_row).optional()? else { return Ok(None) };
    if !drop && kept.done >= kept.version {
        return Ok(None);
    }
    let role = kept.role();
    let database = kept.name.clone().filter(|n| *n != role);
    // Another database of the role stays, or it is the superuser: only this database goes, and no mark is needed.
    let shared = "SELECT 1 FROM tenants WHERE app_id = (SELECT app_id FROM tenants WHERE id = ?1) AND id <> ?1 AND coalesce(role, name) = ?2";
    if drop && (role == "postgres" || conn.prepare_cached(shared)?.exists(params![id, role])?) {
        return Ok(Some((kept.version, Tenant { name: role, password: String::new(), read_password: None, mark: String::new(), drop, database, keep_roles: true })));
    }
    let p = passwords(app, &conn, &kept)?;
    let tenant = match drop {
        true => Tenant { name: role, password: String::new(), read_password: None, mark: p.mark, drop, database, keep_roles: false },
        false => Tenant { name: role, password: p.password, read_password: p.read_password, mark: p.mark, drop, database, keep_roles: false },
    };
    Ok(Some((kept.version, tenant)))
}

/// Postgres refused a name that it never had for this project: a role or a database of that name that Temuku did not make
/// is in the way. The next apply takes the other name, so the project does not fail on it for ever.
fn renamed(app: &App, id: &str) -> Result<Option<String>, ApiError> {
    let conn = app.conn();
    let sql = "SELECT t.app_id, t.project_id, p.name FROM tenants t JOIN projects p ON p.id = t.project_id WHERE t.id = ? AND t.done = 0 AND t.name IS NOT NULL";
    let Some((db, project, title)) = conn.query_row(sql, [id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))).optional()? else { return Ok(None) };
    let Ok(name) = new_name(&conn, &db, &title, &project) else { return Ok(None) };
    conn.execute("UPDATE tenants SET name = ? WHERE id = ? AND done = 0", params![name, id])?;
    Ok(Some(name))
}

fn done(app: &App, id: &str, version: i64, project: Option<&str>, drop: bool) -> Result<Vec<String>, ApiError> {
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    if drop {
        tx.execute("DELETE FROM tenants WHERE id = ?", [&id])?;
    } else {
        // A newer password that came meanwhile is still to be done.
        tx.execute("UPDATE tenants SET done = ?2 WHERE id = ?1 AND version = ?2", params![id, version])?;
    }
    let different = match project {
        Some(project) => projects::refresh(app, &tx, project)?,
        None => Vec::new(),
    };
    tx.commit()?;
    for app_id in &different {
        deploy::publish(app, &conn, app_id)?;
    }
    Ok(different)
}

/// Before an apply: the databases that the chosen apps use in other projects, kept and made first.
pub async fn ready(app: &Shared, user: User, id: String, apps: Option<Vec<String>>) -> Result<(), ApiError> {
    let jobs = app
        .blocking(move |app| {
            if !user.admin {
                return Err(ApiError::admin_only());
            }
            let mut conn = app.conn();
            let tx = conn.transaction()?;
            let project = projects::find(&tx, &user, &id)?;
            let rows = projects::chosen(&tx, &project, apps.as_deref())?;
            let jobs = prepare(app, &tx, &project, &rows)?;
            tx.commit()?;
            Ok(jobs)
        })
        .await?;
    run(app, jobs).await.map(drop)
}

// ---- seen from the database

#[derive(Serialize)]
pub struct View {
    id: String,
    /// Of the database and its roles, for Postgres.
    name: Option<String>,
    redis: Option<i64>,
    /// None once that project is deleted: the database is left over.
    project_id: Option<String>,
    project: Option<String>,
    /// Postgres has it as the hub keeps it.
    ready: bool,
}

pub fn list(conn: &Connection, db: &str) -> rusqlite::Result<Vec<View>> {
    conn.prepare_cached(
        "SELECT t.id, t.name, t.redis, t.project_id, p.name, t.done >= t.version FROM tenants t LEFT JOIN projects p ON p.id = t.project_id
         WHERE t.app_id = ? ORDER BY t.name, t.redis",
    )?
    .query_map([&db], |r| {
        Ok(View { id: r.get(0)?, name: r.get(1)?, redis: r.get(2)?, project_id: r.get(3)?, project: r.get(4)?, ready: r.get(5)? })
    })?
    .collect()
}

/// The database of one project in this Postgres.
fn one(conn: &Connection, db: &Row, id: &str) -> Result<Kept, ApiError> {
    let missing = || ApiError::not_found("This database is not kept here. It may have been dropped.");
    conn.prepare_cached(&format!("{KEPT} WHERE id = ? AND app_id = ? AND name IS NOT NULL"))?.query_row([id, &db.id], kept_row).optional()?.ok_or_else(missing)
}

/// New passwords for the role of a project, and its read role, which Postgres takes without a restart. Its apps then wait.
pub fn regenerate(app: &App, conn: &Connection, db: &Row, id: &str) -> Result<Job, ApiError> {
    let kept = one(conn, db, id)?;
    let project = kept.project.clone().ok_or_else(|| ApiError::conflict("left_over", "No project uses this database any more. Drop it, or leave it as it is."))?;
    let (server, slug, title, _) = about(conn, &db.id)?;
    gate(app, conn, &server)?;
    let old = passwords(app, conn, &kept)?;
    let new = Passwords { password: managed::password(), read_password: old.read_password.map(|_| managed::password()), mark: old.mark };
    store(app, conn, &kept.id, &new, kept.version + 1)?;
    Ok(Job { id: kept.id, server, slug, title, project: Some(project), name: kept.name.unwrap_or_default(), drop: false })
}

/// The database and roles of a project that was deleted, gone with all their data. `typed` must be the name.
pub fn drop_left_over(app: &App, conn: &Connection, db: &Row, id: &str, typed: &str) -> Result<Job, ApiError> {
    let kept = one(conn, db, id)?;
    if let Some(project) = kept.project {
        let name: String = conn.query_row("SELECT name FROM projects WHERE id = ?", [&project], |r| r.get(0))?;
        return Err(ApiError::conflict("in_use", &format!("The project {name} uses this database. It is left over once that project is deleted.")));
    }
    let name = kept.name.unwrap_or_default();
    if typed != name {
        return Err(ApiError::bad("wrong_name", "Type the name of the database to drop it."));
    }
    let (server, slug, title, _) = about(conn, &db.id)?;
    gate(app, conn, &server)?;
    Ok(Job { id: kept.id, server, slug, title, project: None, name, drop: true })
}

impl Job {
    /// The database, for the history.
    pub fn name(&self) -> &str {
        &self.name
    }
}

// ---- restored from a backup (D44)

/// The mark of a project role of this Postgres, for a restore that runs as it. None once no database of it is kept.
pub fn mark_of(app: &App, conn: &Connection, db: &str, role: &str) -> Result<Option<String>, ApiError> {
    let sql = format!("{KEPT} WHERE app_id = ? AND coalesce(role, name) = ? AND secrets IS NOT NULL ORDER BY project_id IS NULL LIMIT 1");
    let Some(kept) = conn.prepare_cached(&sql)?.query_row(params![db, role], kept_row).optional()? else { return Ok(None) };
    Ok(Some(passwords(app, conn, &kept)?.mark))
}

/// `DATABASE_restored_YYYYMMDD`, then `_2` and on for other restores of that day: never a name that is kept. A copy of a
/// copy is named after the first database.
pub fn restored_name(conn: &Connection, db: &str, database: &str, day: &str) -> Result<String, ApiError> {
    let base = database.split_once("_restored_").map_or(database, |(base, _)| base);
    for n in 1..=99 {
        let name = if n == 1 { format!("{base}_restored_{day}") } else { format!("{base}_restored_{day}_{n}") };
        if !conn.prepare_cached("SELECT 1 FROM tenants WHERE app_id = ? AND name = ?")?.exists(params![db, name])? {
            return Ok(name);
        }
    }
    Err(ApiError::conflict("too_many_restores", "This database was restored 99 times today. Drop some of the copies first."))
}

/// Keeps a database that is being restored: left over until a project uses it, ready once the restore worked. A copy of
/// a project's database keeps the mark of its role, so it can drop that role once it is the last database of it.
pub fn keep_restored(app: &App, conn: &Connection, db: &str, name: &str, role: &str, mark: &str) -> Result<String, ApiError> {
    let id: String = conn.prepare_cached("INSERT INTO tenants (app_id, name, role) VALUES (?, ?, ?) RETURNING id")?.query_row(params![db, name, role], |r| r.get(0))?;
    if role != "postgres" {
        store(app, conn, &id, &Passwords { password: String::new(), read_password: None, mark: mark.into() }, 1)?;
    }
    Ok(id)
}

/// The end of a restore: ready when it worked, forgotten when it failed, because the deployer dropped what it made.
pub fn restored(conn: &Connection, id: &str, ok: bool) -> rusqlite::Result<usize> {
    match ok {
        true => conn.execute("UPDATE tenants SET done = version WHERE id = ?", [&id]),
        false => conn.execute("DELETE FROM tenants WHERE id = ?", [&id]),
    }
}

/// The project whose role owns a restored database uses it from now on, and the database it used is left over. The role
/// and its passwords stay; Postgres gives the read role its rights in it, then the apps of the project wait to be applied
/// with the new database name. `typed` must be that name.
pub fn use_restored(app: &App, conn: &Connection, db: &Row, id: &str, typed: &str) -> Result<Job, ApiError> {
    let new = one(conn, db, id)?;
    let name = new.name.clone().unwrap_or_default();
    if new.project.is_some() {
        return Err(ApiError::conflict("in_use", "A project uses this database already."));
    }
    if new.done < new.version {
        return Err(ApiError::conflict("not_ready", "This database is still being restored. Try again when it is done."));
    }
    let role = new.role();
    let old = conn.prepare_cached(&format!("{KEPT} WHERE app_id = ? AND project_id IS NOT NULL AND coalesce(role, name) = ?"))?.query_row(params![db.id, role], kept_row).optional()?;
    let old = old.ok_or_else(|| ApiError::conflict("no_project", "No project uses the role that owns this database, so none can use it. Drop it, or leave it as it is."))?;
    if typed != name {
        return Err(ApiError::bad("wrong_name", "Type the name of the database to use it."));
    }
    let (server, slug, title, _) = about(conn, &db.id)?;
    gate(app, conn, &server)?;
    let passwords = passwords(app, conn, &old)?;
    conn.execute("UPDATE tenants SET project_id = NULL WHERE id = ?", [&old.id])?;
    conn.execute("UPDATE tenants SET project_id = ?, role = ? WHERE id = ?", params![old.project, role, new.id])?;
    // A version Postgres does not have yet: the next job gives the role its database there.
    store(app, conn, &new.id, &passwords, new.version + 1)?;
    Ok(Job { id: new.id, server, slug, title, project: old.project, name, drop: false })
}

#[derive(Serialize)]
pub struct Restored {
    id: String,
    database: String,
    /// The project whose role owns it, which can use it. None for a copy of `postgres` or once that project is deleted.
    project: Option<String>,
}

/// The restored databases that no project uses, ready.
pub fn restored_list(conn: &Connection, db: &str) -> rusqlite::Result<Vec<Restored>> {
    conn.prepare_cached(
        "SELECT t.id, t.name, (SELECT p.name FROM tenants o JOIN projects p ON p.id = o.project_id WHERE o.app_id = t.app_id AND coalesce(o.role, o.name) = t.role)
         FROM tenants t WHERE t.app_id = ? AND t.project_id IS NULL AND t.role IS NOT NULL AND t.done >= t.version ORDER BY t.name",
    )?
    .query_map([&db], |r| Ok(Restored { id: r.get::<_, String>(0)?, database: r.get(1)?, project: r.get(2)? }))?
    .collect()
}
