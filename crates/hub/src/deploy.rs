//! Apps that Temuku deploys and the queue of their deploys. The database is the queue: one deploy of an app runs, one waits.
//! The connection to the server is in deployer.rs, the routes are in deploy_api.rs.
use crate::{
    alerts::clip,
    api::ApiError,
    auth::User,
    deployer, health, live, managed, monitor, notify,
    projects::{self, Change, Loaded, Names, Owner, Project, Ref, Secrets},
    redact::Hidden,
    references::{self, Used},
    vault, App,
};
use rusqlite::{params, types::Type, Connection, OptionalExtension};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{hash_map::Entry, BTreeMap, HashMap, HashSet};
use temuku_proto::deploy::{check, Action, AppState, AppStatus, CronJob, DomainState, Failing, Job, JobResult, MountedFile, RateLimit, Restart, Spec, Step, ToDeployer, Volume};

/// Waiting this long without a deployer, or running this long, ends in `failed`.
const MAX_WAIT: i64 = 15 * 60;
const MAX_RUN: i64 = 30 * 60;
/// Good deploys of an app that can be rolled back to, and the rows of its history.
const KEPT_SPECS: i64 = 20;
const KEPT_DEPLOYS: i64 = 200;
/// Of each person and app, so that nobody can push out what another one did.
const KEPT_ACTIVITY: i64 = 500;
pub const MAX_APPS: usize = 100;
/// Of a deploy as JSON, below the largest message to the deployer.
const MAX_SPEC: usize = 1000 * 1024;

// ---- config

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    port: Option<u16>,
    pub domains: Vec<String>,
    blocked_paths: Vec<String>,
    health_path: Option<String>,
    health_secs: u32,
    single: bool,
    drain_secs: u32,
    stop_secs: u32,
    memory_mb: Option<u32>,
    milli_cpus: Option<u32>,
    volumes: Vec<Volume>,
    pre_deploy: Vec<String>,
    command: Vec<String>,
    restart: Restart,
    pub cron: Vec<CronJob>,
    noindex: bool,
    maintenance: bool,
    rate_limit: Option<RateLimit>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            port: None,
            domains: Vec::new(),
            blocked_paths: Vec::new(),
            health_path: None,
            health_secs: 60,
            single: false,
            drain_secs: 10,
            stop_secs: 30,
            memory_mb: None,
            milli_cpus: None,
            volumes: Vec::new(),
            pre_deploy: Vec::new(),
            command: Vec::new(),
            restart: Restart::Always,
            cron: Vec::new(),
            noindex: false,
            maintenance: false,
            rate_limit: None,
        }
    }
}

impl Config {
    /// This config with some fields replaced. `files` are the paths of the app's files.
    pub fn with(&self, changes: Map<String, Value>, files: &[String]) -> Result<Config, ApiError> {
        // Serde would drop them without a word.
        if changes.get("restart").is_some_and(|r| r.get("retries").is_some() && r["policy"] != "on_failure") {
            return Err(ApiError::bad("invalid_config", "Retries go only with the restart policy on_failure."));
        }
        let mut all = serde_json::to_value(self).map_err(|e| ApiError::internal("config", e))?;
        all.as_object_mut().expect("a struct is an object").extend(changes);
        let mut new: Config = serde_json::from_value(all).map_err(|e| ApiError::bad("invalid_body", format!("The request body is not valid: {e}.")))?;
        let mut seen = HashSet::new();
        new.domains = new.domains.iter().map(|d| d.trim().to_ascii_lowercase()).filter(|d| seen.insert(d.clone())).collect();
        new.check()?;
        check_mounts(&new, files)?;
        Ok(new)
    }

    /// What other services can reference without an env value. `name` is the service in its own project, `tenant` says
    /// that another project asks.
    pub fn offers(&self, slug: &str, name: &str, managed: Option<&str>, tenant: bool) -> BTreeMap<String, String> {
        let domain = self.domains.iter().find(|d| !d.starts_with('*')).cloned();
        let mut all: BTreeMap<String, String> = [("HOST", Some(slug.to_owned())), ("PORT", self.port.map(|p| p.to_string())), ("DOMAIN", domain)]
            .into_iter()
            .filter_map(|(key, value)| Some((key.to_owned(), value?)))
            .collect();
        all.extend(managed.map(|kind| managed::offers(kind, name, slug, tenant)).unwrap_or_default());
        all
    }

    pub fn fields(&self) -> Map<String, Value> {
        serde_json::to_value(self).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default()
    }

    fn check(&self) -> Result<(), ApiError> {
        let bad = |message: &str| Err(ApiError::bad("invalid_config", message));
        if self.domains.len() > 20 || !self.domains.iter().all(|d| check::domain(d)) {
            return bad("Use at most 20 domains like shop.example.com or *.shop.example.com.");
        }
        if self.port == Some(0) {
            return bad("Use a port of 1 to 65535.");
        }
        if self.port.is_none() && !(self.domains.is_empty() && self.health_path.is_none()) {
            return bad("Domains and a health path need a port.");
        }
        if self.blocked_paths.len() > 20 || !self.blocked_paths.iter().chain(&self.health_path).all(|p| check::path(p)) || self.blocked_paths.iter().any(|p| p == "/") {
            return bad("Use paths like /internal, at most 20 blocked ones.");
        }
        if !self.domains.is_empty() && self.blocked_paths.iter().any(|p| check::hides_proof(p)) {
            return bad("The path /.well-known/temuku has to stay open: a deploy asks there whether the new version serves. Take /.well-known out of the blocked paths.");
        }
        if !(5..=600).contains(&self.health_secs) || self.drain_secs > 300 || !(1..=300).contains(&self.stop_secs) {
            return bad("Use 5 to 600 seconds for the health check, at most 300 to drain and 1 to 300 to stop.");
        }
        if self.memory_mb.is_some_and(|m| !(16..=1_048_576).contains(&m)) || self.milli_cpus.is_some_and(|c| !(10..=256_000).contains(&c)) {
            return bad("Use at least 16 MB of memory and 10 thousandths of a CPU.");
        }
        if self.rate_limit.is_some_and(|r| !(1..=10_000).contains(&r.average) || !(1..=20_000).contains(&r.burst)) {
            return bad("Use a rate limit of 1 to 10000 requests per second and a burst of 1 to 20000.");
        }
        let names: HashSet<_> = self.volumes.iter().map(|v| &v.name).collect();
        if self.volumes.len() > 10 || names.len() != self.volumes.len() || !self.volumes.iter().all(|v| check::name(&v.name) && check::mount(&v.path)) {
            return bad("Use at most 10 volumes, each with its own name like data and a path like /var/lib/data.");
        }
        if !check::command(&self.pre_deploy) || !check::command(&self.command) {
            return bad("Write a command as at most 50 arguments of at most 4096 bytes each, the program first.");
        }
        if !check::restart(self.restart) {
            return bad("Use 1 to 100 retries.");
        }
        if !check::cron(&self.cron) {
            return bad("Use at most 10 scheduled jobs, each with its own name like nightly, five cron fields that come true, a command and a time limit of 10 to 86400 seconds.");
        }
        Ok(())
    }
}

fn check_mounts(config: &Config, files: &[String]) -> Result<(), ApiError> {
    let mut seen = HashSet::new();
    let twice = config.volumes.iter().map(|v| &v.path).chain(files).find(|p| !seen.insert(*p));
    twice.map_or(Ok(()), |path| Err(ApiError::bad("invalid_config", format!("Two volumes or files use the path {path}."))))
}

// ---- apps

pub struct Row {
    pub id: String,
    pub project_id: String,
    pub server_id: String,
    project: String,
    pub name: String,
    /// The name for the deployer.
    pub slug: String,
    pub image: String,
    pub tag: Option<String>,
    pub config: Config,
    pub env_keys: Vec<String>,
    refs: Vec<Used>,
    pub file_paths: Vec<String>,
    pub changes: Vec<Change>,
    pub status: String,
    pub current_id: Option<String>,
    token_expires_at: Option<i64>,
    token_last_used: Option<i64>,
    x: i64,
    y: i64,
    pub agent_failures: i64,
    pub revision: i64,
    exit_code: Option<i64>,
    /// `postgres` or `redis` for a database that Temuku runs.
    pub managed: Option<String>,
    address: Option<String>,
    /// What the serving image runs, as its deployer read it: one of `RUNTIMES`.
    pub runtime: Option<String>,
    /// The old number of an app from before the ids were CUID2s, or its id: names made outside the hub, such as backup
    /// tags, keep it.
    pub named_as: String,
    pub domain_states: Vec<DomainState>,
    pub failing: Option<health::Watch>,
}

impl Row {
    pub fn pending(&self) -> bool {
        !self.changes.is_empty()
    }

    /// How the history and messages name the app.
    pub fn title(&self) -> String {
        format!("{}/{}", self.project, self.name)
    }
}

const APPS: &str = "SELECT a.id, s.project_id, a.server_id, p.name, s.name, a.slug, a.image, a.tag, a.config, s.env_keys, s.refs, a.file_paths, a.changes,
    a.status, a.current_id, a.token_expires_at, a.token_last_used, s.x, s.y, a.agent_failures, a.revision, a.exit_code, a.managed, a.address, a.runtime,
    coalesce(CAST(s.old_id AS TEXT), s.id), a.domain_states, a.failing
    FROM deploy_apps a JOIN services s ON s.id = a.id JOIN projects p ON p.id = s.project_id";

pub fn parsed<T: DeserializeOwned>(r: &rusqlite::Row, column: usize) -> rusqlite::Result<T> {
    let text: String = r.get(column)?;
    serde_json::from_str(&text).map_err(|e| rusqlite::Error::FromSqlConversionFailure(column, Type::Text, e.into()))
}

fn row(r: &rusqlite::Row) -> rusqlite::Result<Row> {
    Ok(Row {
        id: r.get(0)?,
        project_id: r.get(1)?,
        server_id: r.get(2)?,
        project: r.get(3)?,
        name: r.get(4)?,
        slug: r.get(5)?,
        image: r.get(6)?,
        tag: r.get(7)?,
        config: parsed(r, 8)?,
        env_keys: parsed(r, 9)?,
        refs: parsed(r, 10)?,
        file_paths: parsed(r, 11)?,
        changes: parsed(r, 12)?,
        status: r.get(13)?,
        current_id: r.get(14)?,
        token_expires_at: r.get(15)?,
        token_last_used: r.get(16)?,
        x: r.get(17)?,
        y: r.get(18)?,
        agent_failures: r.get(19)?,
        revision: r.get(20)?,
        exit_code: r.get(21)?,
        managed: r.get(22)?,
        address: r.get(23)?,
        runtime: r.get(24)?,
        named_as: r.get(25)?,
        domain_states: parsed(r, 26)?,
        failing: parsed(r, 27)?,
    })
}

fn no_app() -> ApiError {
    ApiError::not_found("This app does not exist. It may have been deleted.")
}

/// The one way to an app for every route of a browser. An app on a server the user may not see answers like one that does not exist.
pub fn find(conn: &Connection, user: &User, id: &str) -> Result<Row, ApiError> {
    conn.prepare_cached(&format!("{APPS} WHERE a.id = ?1 AND (?2 IS NULL OR a.server_id IN (SELECT server_id FROM visible WHERE user_id = ?2))"))?
        .query_row(params![id, user.viewer()], row)
        .optional()?
        .ok_or_else(no_app)
}

/// The one way to an app for CI. Wrong, revoked and expired tokens get the same answer.
pub fn find_by_token(conn: &Connection, hash: &[u8; 32], now: i64) -> Result<Row, ApiError> {
    conn.prepare_cached(&format!("{APPS} WHERE a.token_hash = ? AND a.token_expires_at > ?"))?
        .query_row(params![hash, now], row)
        .optional()?
        .ok_or_else(|| ApiError::unauthorized("invalid_token", "The deploy token is unknown, revoked or expired. Create a new one on the page of the app."))
}

pub fn by_id(conn: &Connection, id: &str) -> rusqlite::Result<Option<Row>> {
    conn.prepare_cached(&format!("{APPS} WHERE a.id = ?"))?.query_row([&id], row).optional()
}

/// The app by the name that its deployer knows.
pub fn by_slug(conn: &Connection, server: &str, slug: &str) -> rusqlite::Result<Option<Row>> {
    conn.prepare_cached(&format!("{APPS} WHERE a.server_id = ? AND a.slug = ?"))?.query_row(params![server, slug], row).optional()
}

/// The apps of one server, or of every server the viewer may see.
pub fn list(conn: &Connection, viewer: Option<&str>, server: Option<&str>) -> rusqlite::Result<Vec<Row>> {
    conn.prepare_cached(&format!(
        "{APPS} WHERE (?1 IS NULL OR a.server_id IN (SELECT server_id FROM visible WHERE user_id = ?1)) AND (?2 IS NULL OR a.server_id = ?2) ORDER BY p.name, s.name"
    ))?
    .query_map([&viewer, &server], row)?
    .collect()
}

/// The apps that fail, or did when they were last heard of.
pub fn failing(conn: &Connection) -> rusqlite::Result<Vec<Row>> {
    conn.prepare_cached(&format!("{APPS} WHERE a.failing <> 'null'"))?.query_map([], row)?.collect()
}

pub fn of_project(conn: &Connection, project: &str) -> rusqlite::Result<Vec<Row>> {
    conn.prepare_cached(&format!("{APPS} WHERE s.project_id = ? ORDER BY s.name"))?.query_map([&project], row)?.collect()
}

#[derive(Serialize)]
pub struct DeployApp {
    id: String,
    project_id: String,
    server_id: String,
    name: String,
    slug: String,
    x: i64,
    y: i64,
    image: String,
    volumes: Vec<String>,
    /// The services whose variables it uses. Names no variable, so a viewer may see it.
    pub uses: Vec<String>,
    domains: Vec<String>,
    status: String,
    /// How its container ended, while it is stopped.
    exit_code: Option<i64>,
    managed: Option<String>,
    runtime: Option<String>,
    /// What the deployer last saw of each domain, in the order of `domains`.
    domain_states: Vec<DomainState>,
    failing: Option<Failing>,
    current: Option<Deploy>,
    latest: Option<Deploy>,
    config: Option<AppConfig>,
}

#[derive(Serialize)]
struct AppConfig {
    #[serde(flatten)]
    config: Config,
    tag: Option<String>,
    env_keys: Vec<String>,
    refs: Vec<Ref>,
    file_paths: Vec<String>,
    pending: bool,
    changes: Vec<Change>,
    token: Option<Token>,
    /// On the shared network while it runs, for an SSH tunnel to a database.
    address: Option<String>,
}

#[derive(Serialize)]
struct Token {
    expires_at: i64,
    last_used: Option<i64>,
}

/// What a browser gets. Only an admin sees the config, so `admin` is never true for something that is sent to everybody.
pub fn view(conn: &Connection, app: Row, admin: bool, names: &Names) -> Result<DeployApp, ApiError> {
    let current = app.current_id.as_ref().map(|id| deploy(conn, &app.id, id)).transpose()?.flatten();
    let latest = conn.prepare_cached(&format!("{DEPLOYS} WHERE d.app_id = ? ORDER BY d.created_at DESC, d.rowid DESC LIMIT 1"))?.query_row([&app.id], deploy_row).optional()?;
    Ok(DeployApp {
        uses: names.uses(&app.id, &app.refs),
        id: app.id,
        project_id: app.project_id,
        server_id: app.server_id,
        x: app.x,
        y: app.y,
        volumes: app.config.volumes.iter().map(|v| v.name.clone()).collect(),
        name: app.name,
        slug: app.slug,
        image: app.image,
        domain_states: app.domain_states.into_iter().filter(|d| app.config.domains.contains(&d.domain)).collect(),
        domains: app.config.domains.clone(),
        failing: app.failing.map(|w| w.failing).filter(|_| app.status == "failing"),
        status: app.status,
        exit_code: app.exit_code,
        managed: app.managed,
        runtime: app.runtime,
        current,
        latest,
        config: admin.then(|| AppConfig {
            config: app.config,
            env_keys: app.env_keys,
            file_paths: app.file_paths,
            pending: !app.changes.is_empty(),
            changes: app.changes,
            tag: app.tag,
            refs: names.refs(&app.refs),
            token: app.token_expires_at.map(|expires_at| Token { expires_at, last_used: app.token_last_used }),
            address: app.address,
        }),
    })
}

/// Tells every browser that may see the server. Call it after the change is committed.
pub fn publish(app: &App, conn: &Connection, id: &str) -> Result<(), ApiError> {
    if let Some(row) = by_id(conn, id)? {
        let server = row.server_id.clone();
        send(app, &server, &view_one(conn, row, false)?)?;
    }
    Ok(())
}

/// Every app the viewer may see, for a browser that missed events.
pub fn events(app: &App, viewer: Option<&str>) -> Result<Vec<String>, ApiError> {
    let conn = app.conn();
    let rows = list(&conn, viewer, None)?;
    let servers: Vec<String> = rows.iter().map(|row| row.server_id.clone()).collect();
    servers.into_iter().zip(views(&conn, rows, false)?).map(|(server, view)| event(&server, &view)).collect()
}

fn view_one(conn: &Connection, row: Row, admin: bool) -> Result<DeployApp, ApiError> {
    let names = projects::names(conn, &row.project_id)?;
    view(conn, row, admin, &names)
}

pub fn read(app: &App, user: &User, id: &str) -> Result<DeployApp, ApiError> {
    let conn = app.conn();
    view_one(&conn, find(&conn, user, id)?, user.admin)
}

pub fn on_server(conn: &Connection, server: &str, admin: bool) -> Result<Vec<DeployApp>, ApiError> {
    views(conn, list(conn, None, Some(server))?, admin)
}

/// Apps of several projects.
fn views(conn: &Connection, rows: Vec<Row>, admin: bool) -> Result<Vec<DeployApp>, ApiError> {
    let mut known = HashMap::new();
    for row in &rows {
        if let Entry::Vacant(new) = known.entry(row.project_id.clone()) {
            new.insert(projects::names(conn, &row.project_id)?);
        }
    }
    rows.into_iter().map(|row| { let names = &known[&row.project_id]; view(conn, row, admin, names) }).collect()
}

fn event(server: &str, view: &DeployApp) -> Result<String, ApiError> {
    serde_json::to_string(&json!({ "server_id": server, "app": view })).map_err(|e| ApiError::internal("event", e))
}

fn send(app: &App, server: &str, view: &DeployApp) -> Result<(), ApiError> {
    // An error only means that no browser is listening.
    let _ = app.events.send(live::Event::Deploy { id: server.into(), json: event(server, view)?.into() });
    Ok(())
}

pub fn need_deployer(conn: &Connection, server: &str) -> Result<(), ApiError> {
    match conn.prepare_cached("SELECT 1 FROM deployers WHERE server_id = ?")?.exists([&server])? {
        true => Ok(()),
        false => Err(ApiError::conflict("no_deployer", "This server has no deployer yet. Run its install command first.")),
    }
}

/// The first version of the deployer that takes a pre-deploy command, a start command, a restart policy, scheduled jobs and
/// the health check and command after the start of a database.
const NEW_FIELDS_SINCE: &str = "0.6.1";

/// The first version of the deployer that hides an app from search engines.
const NOINDEX_SINCE: &str = "1.0.1";

/// The first version of the deployer that takes a CUID2 as the job. An older one refuses every job with one.
const CUID_JOBS_SINCE: &str = "1.1.0";
/// Deployers that look at domains on their own and report them.
pub const DOMAINS_SINCE: &str = "1.3.0";
/// The first version of the deployer that keeps logs, counts requests and knows `watch`.
pub const LOGS_SINCE: &str = "1.5.0";

/// The first version of the deployer that gives a project a network of its own, closes an app for maintenance and limits
/// its requests.
const FIELDS_OF_1_5_SINCE: &str = "1.5.0";

fn takes_cuid_jobs(conn: &Connection, server: &str) -> Result<(), ApiError> {
    match older_than(conn, server, CUID_JOBS_SINCE)? {
        true => Err(ApiError::conflict("deployer_outdated", "The deployer on this server is too old for this hub. Update it with its install command, then try again.")),
        false => Ok(()),
    }
}

/// An older deployer would refuse the whole spec. Unknown until the deployer said hello, and asked again before it runs.
fn fits(conn: &Connection, server: &str, spec: &Spec) -> Result<(), ApiError> {
    if spec.uses_new_fields() && outdated(conn, server)? {
        return Err(ApiError::conflict("deployer_outdated", "The deployer on this server is too old for a pre-deploy command, a start command, a restart policy, scheduled jobs or a database that Temuku runs. Update it with its install command, or take those settings out."));
    }
    if spec.noindex && older_than(conn, server, NOINDEX_SINCE)? {
        return Err(ApiError::conflict("deployer_outdated", "The deployer on this server is too old to hide an app from search engines. Update it with its install command, or turn that off."));
    }
    if spec.uses_fields_of_1_5() && older_than(conn, server, FIELDS_OF_1_5_SINCE)? {
        return Err(ApiError::conflict("deployer_outdated", "The deployer on this server is too old for a project with its own network, for maintenance and for a request limit. Update it with its install command, or turn those off in the settings."));
    }
    Ok(())
}

/// Whether the deployer of the server is known to be older than the new fields.
pub fn outdated(conn: &Connection, server: &str) -> Result<bool, ApiError> {
    older_than(conn, server, NEW_FIELDS_SINCE)
}

/// Whether the deployer of the server is known to be older than `since`.
pub fn older_than(conn: &Connection, server: &str, since: &str) -> Result<bool, ApiError> {
    let version: Option<String> = conn.prepare_cached("SELECT version FROM deployers WHERE server_id = ?")?.query_row([&server], |r| r.get(0)).optional()?.flatten();
    // One of the same version as the hub is built from the same source.
    Ok(version.is_some_and(|v| monitor::older(&v, since) && monitor::older(&v, crate::VERSION)))
}

pub fn check_image(image: &str) -> Result<(), ApiError> {
    match check::image(image) {
        true => Ok(()),
        false => Err(ApiError::bad("invalid_image", "Use an image with its registry and without a tag, like ghcr.io/acme/shop.")),
    }
}

pub fn check_tag(tag: &str) -> Result<(), ApiError> {
    match check::tag(tag) {
        true => Ok(()),
        false => Err(ApiError::bad("invalid_tag", "Use an image tag like v1.2.0 or a commit.")),
    }
}

/// Makes the service `id` an app.
pub fn create(conn: &Connection, project: &Project, id: &str, name: &str, image: &str, tag: Option<&str>, config: &Config) -> Result<(), ApiError> {
    let slug = format!("{}-{name}", project.name);
    if !check::name(&slug) {
        return Err(ApiError::bad("invalid_name", "The names of the project and the app may have at most 39 characters together."));
    }
    check_image(image)?;
    tag.map_or(Ok(()), check_tag)?;
    let server = project.server_id.clone();
    let count: i64 = conn.query_row("SELECT count(*) FROM deploy_apps WHERE server_id = ?", [server.clone()], |r| r.get(0))?;
    if count >= MAX_APPS as i64 {
        return Err(ApiError::conflict("too_many_apps", "A server can have at most 100 apps."));
    }
    conn.prepare_cached("INSERT INTO deploy_apps (id, server_id, slug, image, tag, config) VALUES (?, ?, ?, ?, ?, ?)")?
        .execute(params![id, server, slug, image, tag, monitor::to_json(config)?])
        .map_err(|e| match taken(&e) {
            true => ApiError::conflict("name_taken", &format!("Another app on this server already runs as {slug}. Choose another name.")),
            false => e.into(),
        })?;
    set_domains(conn, &server, id, &config.domains)
}

/// Only people call this and `set_secrets`, so agents may try again afterwards.
pub fn configure(conn: &Connection, app: &Row, image: &str, tag: Option<&str>, config: &Config) -> Result<(), ApiError> {
    if image != app.image {
        check_image(image)?;
    }
    tag.map_or(Ok(()), check_tag)?;
    conn.execute(
        "UPDATE deploy_apps SET image = ?, tag = ?, config = ?, revision = revision + 1, agent_failures = 0 WHERE id = ?",
        params![image, tag, monitor::to_json(config)?, app.id],
    )?;
    set_domains(conn, &app.server_id, &app.id, &config.domains)
}

pub fn restore(app: &App, conn: &Connection, row: &Row, source: &Source) -> Result<(), ApiError> {
    configure(conn, row, &source.image, Some(&source.tag), &source.config)?;
    set_secrets(app, conn, &row.id, &source.config, &Secrets { env: source.env.clone(), files: source.files.clone() })
}

pub fn free_domains(conn: &Connection, app: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM deploy_domains WHERE app_id = ?", [&app]).map(drop)
}

/// The database checks that a domain is free, so two requests at once cannot both pass.
fn set_domains(conn: &Connection, server: &str, app: &str, domains: &[String]) -> Result<(), ApiError> {
    free_domains(conn, app)?;
    let mut insert = conn.prepare_cached("INSERT INTO deploy_domains (server_id, domain, app_id) VALUES (?, ?, ?)")?;
    for domain in domains {
        insert.execute(params![server, domain, app]).map_err(|e| if taken(&e) { domain_taken(domain) } else { e.into() })?;
    }
    Ok(())
}

fn domain_taken(domain: &str) -> ApiError {
    ApiError::conflict("domain_taken", &format!("Another app on this server already uses {domain}."))
}

pub fn taken(e: &rusqlite::Error) -> bool {
    e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)
}

/// Env and files of an app. `config` is the one they are used with.
pub fn set_secrets(app: &App, conn: &Connection, id: &str, config: &Config, secrets: &Secrets) -> Result<(), ApiError> {
    if secrets.files.len() > 20 || !secrets.files.keys().all(|p| check::mount(p)) {
        return Err(ApiError::bad("invalid_files", "Use at most 20 files with a path like /etc/app/config.yml."));
    }
    let paths: Vec<String> = secrets.files.keys().cloned().collect();
    check_mounts(config, &paths)?;
    conn.execute("UPDATE deploy_apps SET file_paths = ?, revision = revision + 1, agent_failures = 0 WHERE id = ?", params![monitor::to_json(&paths)?, id])?;
    projects::set_secrets(app, conn, Owner::Service(id.into()), secrets)
}

// ---- deploys

#[derive(Serialize)]
pub struct Deploy {
    pub id: String,
    pub kind: String,
    tag: String,
    digest: Option<String>,
    pub status: String,
    step: Option<String>,
    pub message: String,
    warnings: Vec<String>,
    by: String,
    created_at: i64,
    started_at: Option<i64>,
    finished_at: Option<i64>,
    can_roll_back: bool,
}

impl Deploy {
    pub fn finished(&self) -> bool {
        self.finished_at.is_some()
    }
}

const DEPLOYS: &str = "SELECT d.id, d.kind, d.tag, d.digest, d.status, d.step, d.message, d.warnings, d.by, d.created_at, d.started_at, d.finished_at,
    d.status = 'succeeded' AND d.digest IS NOT NULL AND d.spec IS NOT NULL AND d.id IS NOT a.current_id
    FROM deploys d JOIN deploy_apps a ON a.id = d.app_id";

fn deploy_row(r: &rusqlite::Row) -> rusqlite::Result<Deploy> {
    Ok(Deploy {
        id: r.get::<_, String>(0)?,
        kind: r.get(1)?,
        tag: r.get(2)?,
        digest: r.get(3)?,
        status: r.get(4)?,
        step: r.get(5)?,
        message: r.get(6)?,
        warnings: parsed(r, 7)?,
        by: r.get(8)?,
        created_at: r.get(9)?,
        started_at: r.get(10)?,
        finished_at: r.get(11)?,
        can_roll_back: r.get(12)?,
    })
}

/// A deploy and its app, for somebody who names only the deploy.
pub fn find_deploy(conn: &Connection, user: &User, id: &str) -> Result<(Row, Deploy), ApiError> {
    let missing = || ApiError::not_found("This deploy does not exist.");
    let app: Option<String> = conn.prepare_cached("SELECT app_id FROM deploys WHERE id = ?")?.query_row([&id], |r| r.get(0)).optional()?;
    let row = find(conn, user, &app.ok_or_else(missing)?).map_err(|_| missing())?;
    let deploy = deploy(conn, &row.id, id)?.ok_or_else(missing)?;
    Ok((row, deploy))
}

/// A deploy of this app. One of another app does not exist here.
pub fn deploy(conn: &Connection, app: &str, id: &str) -> rusqlite::Result<Option<Deploy>> {
    conn.prepare_cached(&format!("{DEPLOYS} WHERE d.id = ? AND d.app_id = ?"))?.query_row([&id, &app], deploy_row).optional()
}

/// The newest first. `before` is a deploy of the page before.
pub fn deploys(conn: &Connection, app: &str, before: Option<&str>) -> rusqlite::Result<Vec<Deploy>> {
    conn.prepare_cached(&format!(
        "{DEPLOYS} WHERE d.app_id = ?1 AND (?2 IS NULL OR (d.created_at, d.rowid) < (SELECT created_at, rowid FROM deploys WHERE id = ?2))
         ORDER BY d.created_at DESC, d.rowid DESC LIMIT 50"
    ))?
        .query_map(params![app, before], deploy_row)?
        .collect()
}

/// How CI is called in the history. No user can have this name, it has a space.
pub const CI: &str = "GitHub Actions";

/// Who goes before whom in the queue, from the last to the first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Agent,
    Ci,
    Person,
}

/// Who asks for an order.
pub struct Asker {
    pub by: String,
    connection: Option<String>,
}

impl Asker {
    pub fn of(conn: &Connection, user: &User) -> rusqlite::Result<Self> {
        Ok(Asker { by: actor(conn, user)?, connection: user.connection.clone() })
    }

    pub fn ci() -> Self {
        Asker { by: CI.into(), connection: None }
    }

    fn rank(&self) -> Rank {
        rank(self.connection.is_some(), &self.by)
    }
}

fn rank(agent: bool, by: &str) -> Rank {
    match (agent, by) {
        (true, _) => Rank::Agent,
        (_, CI) => Rank::Ci,
        _ => Rank::Person,
    }
}

/// The order that waits for this app: its id, its kind, and whose it is.
fn waiting(conn: &Connection, app: &str) -> rusqlite::Result<Option<(String, String, Rank)>> {
    conn.prepare_cached("SELECT id, kind, agent, by FROM deploys WHERE app_id = ? AND status = 'queued'")?
        .query_row([&app], |r| Ok((r.get(0)?, r.get(1)?, rank(r.get(2)?, &r.get::<_, String>(3)?))))
        .optional()
}

/// Drops what a connection asked for and what still waits. Returns the apps, for `publish` after the commit.
pub fn drop_orders(conn: &Connection, connection: &str, now: i64) -> rusqlite::Result<Vec<String>> {
    conn.prepare_cached(
        "UPDATE deploys SET status = 'superseded', message = 'The connection that asked for it ended.', finished_at = ?, spec = NULL
         WHERE connection_id = ? AND agent AND status = 'queued' RETURNING app_id",
    )?
    .query_map(params![now, connection], |r| r.get(0))?
    .collect()
}

/// Puts a job into the queue, where it takes the place of the one that waits. Every order comes through here.
fn enqueue(app: &App, conn: &Connection, row: &Row, kind: &str, tag: &str, asker: &Asker, stored: Option<&Stored>) -> Result<String, ApiError> {
    need_deployer(conn, &row.server_id)?;
    takes_cuid_jobs(conn, &row.server_id)?;
    stored.map_or(Ok(()), |s| fits(conn, &row.server_id, &s.spec))?;
    let removing = "SELECT 1 FROM deploys WHERE app_id = ? AND kind = 'remove' AND status IN ('queued', 'running')";
    if conn.prepare_cached(removing)?.exists([&row.id])? {
        return Err(ApiError::conflict("being_removed", "This app is being removed."));
    }
    // A person who waits for a stop or a rollback must not get a new version in its place.
    if let Some((_, waits, Rank::Person)) = waiting(conn, &row.id)? {
        match asker.rank() {
            Rank::Agent => {
                let message = "A person asked for something else on this app, and it still waits. Look at list_deploys, and try again after it or ask your user.";
                return Err(ApiError::conflict("a_person_waits", message));
            }
            // A 409, because the workflow tries a 429 again.
            Rank::Ci if waits == "stop" => {
                return Err(ApiError::conflict("stop_waiting", "Somebody asked to stop this app, and the stop still waits. Nothing was deployed. Run this again once the app may start."));
            }
            Rank::Ci if waits == "rollback" => {
                return Err(ApiError::conflict("rollback_waiting", "Somebody asked for a rollback of this app, and it still waits. Nothing was deployed. Run this again if this version should replace the one that comes back."));
            }
            _ => {}
        }
    }
    let now = app.now();
    conn.execute(
        "UPDATE deploys SET status = 'superseded', message = 'A newer one took its place.', finished_at = ?, spec = NULL WHERE app_id = ? AND status = 'queued'",
        params![now, row.id],
    )?;
    let id: String = conn
        .prepare_cached("INSERT INTO deploys (app_id, kind, tag, by, agent, connection_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING id")?
        .query_row(params![row.id, kind, tag, asker.by, asker.connection.is_some(), asker.connection, now], |r| r.get(0))?;
    if let Some(stored) = stored {
        store(app, conn, &id, stored)?;
    }
    forget(conn, &row.id)?;
    Ok(id)
}

/// What a deploy keeps: what the deployer gets, and the config it was made from with its references.
#[derive(Serialize, Deserialize)]
pub struct Stored {
    pub spec: Spec,
    pub source: Source,
    /// The values that came from other services, by reference. Only to find them in what the app writes.
    #[serde(default)]
    borrowed: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
pub struct Source {
    pub image: String,
    pub tag: String,
    pub config: Config,
    pub env: BTreeMap<String, String>,
    pub files: BTreeMap<String, String>,
}

/// The place of a sealed spec names the old number of a deploy from before the ids were CUID2s.
pub(crate) fn spec_place(conn: &Connection, id: &str) -> rusqlite::Result<String> {
    let sealed_as: Option<String> = conn.prepare_cached("SELECT coalesce(CAST(old_id AS TEXT), id) FROM deploys WHERE id = ?")?.query_row([&id], |r| r.get(0)).optional()?;
    Ok(format!("deploys/{}/spec", sealed_as.as_deref().unwrap_or(id)))
}

pub fn store(app: &App, conn: &Connection, id: &str, stored: &Stored) -> Result<(), ApiError> {
    let sealed = vault::seal(app, conn, &spec_place(conn, id)?, monitor::to_json(stored)?.as_bytes())?;
    conn.execute("UPDATE deploys SET spec = ? WHERE id = ?", params![sealed, id])?;
    Ok(())
}

pub fn stored(app: &App, conn: &Connection, id: &str) -> Result<Option<Stored>, ApiError> {
    let sealed: Option<Option<Vec<u8>>> = conn.prepare_cached("SELECT spec FROM deploys WHERE id = ?")?.query_row([&id], |r| r.get(0)).optional()?;
    let Some(sealed) = sealed.flatten() else { return Ok(None) };
    let plain = vault::open(app, conn, &spec_place(conn, id)?, &sealed)?;
    serde_json::from_slice(&plain).map(Some).map_err(|_| ApiError::internal("stored deploy", "not readable"))
}

/// Puts the values of this moment into a deploy of an app.
fn build(conn: &Connection, row: &Row, loaded: &Loaded, tag: &str) -> Result<Stored, ApiError> {
    let mut env = BTreeMap::new();
    for (key, value) in references::resolve(&loaded.scope, &row.name) {
        let value = value.map_err(|b| ApiError::conflict("broken_reference", &format!("{key} needs {}, which {}.", b.reference, b.why)))?;
        env.insert(key, value);
    }
    let config = row.config.clone();
    let (health_cmd, after_start) = managed::extras(row.managed.as_deref());
    let files = loaded.files.get(&row.id).cloned().unwrap_or_default();
    let source = Source {
        image: row.image.clone(),
        tag: tag.into(),
        config: config.clone(),
        env: loaded.scope.get(&row.name).map(|vars| vars.env.clone()).unwrap_or_default(),
        files: files.clone(),
    };
    let spec = Spec {
        image: row.image.clone(),
        tag: tag.into(),
        digest: None,
        port: config.port,
        domains: config.domains,
        blocked_paths: config.blocked_paths,
        env,
        files: files.into_iter().map(|(path, content)| MountedFile { path, content }).collect(),
        single: config.single || !config.volumes.is_empty(),
        volumes: config.volumes,
        health_path: config.health_path,
        health_secs: config.health_secs,
        drain_secs: config.drain_secs,
        stop_secs: config.stop_secs,
        memory_mb: config.memory_mb,
        milli_cpus: config.milli_cpus,
        pre_deploy: config.pre_deploy,
        command: config.command,
        restart: config.restart,
        cron: config.cron,
        health_cmd,
        after_start,
        noindex: config.noindex,
        network: projects::network(conn, row)?,
        maintenance: config.maintenance,
        rate_limit: config.rate_limit,
    };
    // References can make it larger than what was saved.
    if monitor::to_json(&spec)?.len() > MAX_SPEC {
        return Err(ApiError::too_large("Env and files with everything they reference are too large for one deploy."));
    }
    Ok(Stored { spec, source, borrowed: references::borrowed(&loaded.scope, &row.name) })
}

/// Every value that the containers of an app may know: what it was deployed with, and what is saved now.
pub fn hidden(app: &App, conn: &Connection, id: &str) -> Result<Hidden, ApiError> {
    let row = by_id(conn, id)?.ok_or_else(no_app)?;
    // Whoever sees the app reads these names and its domains anyway; a role, database or host named alike would turn them into holes.
    let names: Vec<&str> = [&row.project, &row.name, &row.slug].into_iter().chain(&row.config.domains).map(String::as_str).collect();
    let secret = |value: &str| !names.contains(&value);
    let mut hidden = Hidden::default();
    let mut add = |stored: Stored| {
        stored.spec.env.iter().chain(&stored.borrowed).filter(|(_, value)| secret(value)).for_each(|(key, value)| hidden.value(key, value));
        stored.spec.files.iter().for_each(|file| hidden.file(&file.path, &file.content));
    };
    let deploys: Vec<String> = conn
        .prepare_cached("SELECT id FROM deploys WHERE app_id = ?1 AND spec IS NOT NULL AND (status <> 'succeeded' OR id = ?2)")?
        .query_map(params![id, row.current_id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for id in deploys {
        stored(app, conn, &id)?.map(&mut add);
    }
    let loaded = projects::load(app, conn, &row.project_id)?;
    // A broken reference only means that this value never reached a container.
    let env = references::resolve(&loaded.scope, &row.name).into_iter().filter_map(|(key, value)| Some((key, value.ok()?)));
    env.chain(references::borrowed(&loaded.scope, &row.name)).filter(|(_, value)| secret(value)).for_each(|(key, value)| hidden.value(&key, &value));
    loaded.files.get(id).into_iter().flatten().for_each(|(path, content)| hidden.file(path, content));
    Ok(hidden)
}

/// Asks for a deploy and returns it, and whether it is a new one. The tag becomes the one the app wants.
/// With `again` the same deploy is not started twice: CI may ask again when its first answer got lost.
/// One that waits then belongs to the highest of those who asked for it, so that nobody below can replace or drop it.
pub fn ask_deploy(app: &App, conn: &Connection, row: &Row, loaded: &Loaded, tag: &str, asker: &Asker, again: bool) -> Result<(String, bool), ApiError> {
    check_tag(tag)?;
    // The same tag brings the newest image of its major version, another tag could bring a major that the data does not fit.
    if row.managed.is_some() && row.tag.as_deref() != Some(tag) {
        return Err(managed::refused("A database that Temuku runs keeps its tag. Deploy the same tag to get the newest image of its version."));
    }
    crate::tenants::check_ready(loaded, row)?;
    let new = build(conn, row, loaded, tag)?;
    if again {
        let open: Vec<String> = conn
            .prepare_cached("SELECT id FROM deploys WHERE app_id = ? AND kind = 'deploy' AND tag = ? AND status IN ('queued', 'running') ORDER BY created_at DESC, rowid DESC")?
            .query_map(params![row.id, tag], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let next = waiting(conn, &row.id)?.map(|(id, _, of)| (id, of < asker.rank()));
        for id in open {
            let same = stored(app, conn, &id)?.is_some_and(|old| old.spec.without_guests() == new.spec.without_guests());
            match &next {
                Some((next, true)) if same && *next == id => {
                    conn.execute("UPDATE deploys SET by = ?, agent = ?, connection_id = ? WHERE id = ?", params![asker.by, asker.connection.is_some(), asker.connection, id])?;
                    return Ok((id, true));
                }
                // The same one runs, but something of a lower rank would undo it right after.
                Some((_, true)) if same => break,
                _ if same => return Ok((id, false)),
                _ => {}
            }
        }
    }
    let id = enqueue(app, conn, row, "deploy", tag, asker, Some(&new))?;
    conn.execute("UPDATE deploy_apps SET tag = ? WHERE id = ?", params![tag, row.id])?;
    if let Some(row) = by_id(conn, &row.id)? {
        projects::refresh_app(app, conn, &row, loaded)?;
    }
    Ok((id, true))
}

/// When it works, the app's own config becomes that of the version, so that nothing waits that would bring the newer one back.
pub fn ask_rollback(app: &App, conn: &Connection, row: &Row, to: &str, asker: &Asker) -> Result<String, ApiError> {
    let id = to;
    let cannot = || ApiError::conflict("cannot_roll_back", "This deploy cannot be brought back. Choose one that worked and is still kept.");
    let old = deploy(conn, &row.id, id)?.filter(|d| d.can_roll_back).ok_or_else(cannot)?;
    let mut stored = stored(app, conn, id)?.ok_or_else(cannot)?;
    for domain in &stored.spec.domains {
        let used = "SELECT 1 FROM deploy_domains WHERE server_id = ? AND domain = ? AND app_id <> ?";
        if conn.prepare_cached(used)?.exists(params![row.server_id, domain, row.id])? {
            return Err(domain_taken(domain));
        }
    }
    stored.spec.digest = old.digest;
    // That of its project now, not of then: on the old one the other apps would not find it.
    stored.spec.network = projects::network(conn, row)?;
    // Whether visitors are let in belongs to now, not to a version.
    let serves = row.current_id.as_ref().map(|id| self::stored(app, conn, id)).transpose()?.flatten();
    stored.spec.maintenance = serves.is_some_and(|s| s.spec.maintenance);
    stored.source.config.maintenance = stored.spec.maintenance;
    enqueue(app, conn, row, "rollback", &old.tag, asker, Some(&stored))
}

pub fn ask_action(app: &App, conn: &Connection, row: &Row, kind: &str, asker: &Asker) -> Result<String, ApiError> {
    let tag = row.current_id.as_ref().map(|id| deploy(conn, &row.id, id)).transpose()?.flatten().map(|d| d.tag);
    if kind != "remove" {
        if tag.is_none() {
            return Err(ApiError::conflict("not_deployed", "This app was never deployed."));
        }
        // That of an agent gives way to a person, and for a stop that of CI too: neither may keep people from stopping an app.
        let lowest = if kind == "stop" { Rank::Person } else { Rank::Ci };
        let stays = |of: Rank| of >= lowest || asker.rank() == Rank::Agent;
        if waiting(conn, &row.id)?.is_some_and(|(_, waits, of)| ["deploy", "rollback"].contains(&waits.as_str()) && stays(of)) {
            return Err(ApiError::conflict("deploy_waiting", "A deploy is waiting and will start this app anew. Try again after it."));
        }
    }
    enqueue(app, conn, row, kind, &tag.unwrap_or_default(), asker, None)
}

// ---- the queue

/// What the deployer has to do now, as messages. With `again` also what it was told before: it knows jobs that it finished.
pub fn next_jobs(app: &App, server: &str, again: bool) -> Result<Vec<String>, ApiError> {
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    const OF_SERVER: &str = "app_id IN (SELECT id FROM deploy_apps WHERE server_id = ?1)";
    // A job that ran before the ids were CUID2s keeps its number, which the deployer knows.
    let mut ids: Vec<String> = Vec::new();
    if again {
        ids = tx
            .prepare_cached(&format!("SELECT id FROM deploys WHERE status = 'running' AND {OF_SERVER} ORDER BY created_at, rowid"))?
            .query_map([&server], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
    }
    let started: Vec<String> = tx
        .prepare_cached(&format!(
            "UPDATE deploys SET status = 'running', started_at = ?2 WHERE status = 'queued' AND {OF_SERVER}
               AND app_id NOT IN (SELECT app_id FROM deploys WHERE status = 'running') RETURNING id"
        ))?
        .query_map(params![server, app.now()], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    tx.commit()?;
    ids.extend(started.iter().cloned());
    let (mut messages, mut broken) = (Vec::new(), Vec::new());
    for id in ids {
        let (name, kind, app_id, data, job): (String, String, String, bool, String) = conn
            .prepare_cached("SELECT a.slug, d.kind, a.id, d.with_data, coalesce(CAST(d.old_id AS TEXT), d.id) FROM deploys d JOIN deploy_apps a ON a.id = d.app_id WHERE d.id = ?")?
            .query_row([&id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
        let action = match kind.as_str() {
            "restart" => Ok(Action::Restart),
            "stop" => Ok(Action::Stop),
            "start" => Ok(Action::Start),
            "remove" => Ok(Action::Remove { data }),
            _ => stored(app, &conn, &id)
                .and_then(|s| s.ok_or_else(|| ApiError::internal("stored deploy", "gone")))
                .and_then(|s| fits(&conn, server, &s.spec).map(|()| Action::Deploy(Box::new(s.spec)))),
        };
        let action = takes_cuid_jobs(&conn, server).and(action);
        match action {
            Ok(action) => messages.push(monitor::to_json(&ToDeployer::Run { job: Job(job), app: name, action })?),
            // One that was told before may still end well.
            Err(_) if !started.contains(&id) => {}
            Err(e) => broken.push((id, e.message)),
        }
        publish(app, &conn, &app_id)?;
    }
    drop(conn);
    for (id, message) in broken {
        end(app, server, &id, "running", &JobResult { runtime: None, job: Job(id.clone()), ok: false, message, digest: None, warnings: Vec::new() }, false)?;
    }
    Ok(messages)
}

/// The deploy of a job: its id, or the old number of one from before the ids were CUID2s.
fn of_job(conn: &Connection, job: &str) -> rusqlite::Result<String> {
    let id: Option<String> = conn.prepare_cached("SELECT id FROM deploys WHERE id = ?1 OR old_id = ?1")?.query_row([&job], |r| r.get(0)).optional()?;
    Ok(id.unwrap_or_else(|| job.into()))
}

pub fn step(app: &App, server: &str, job: &str, step: Step) -> Result<(), ApiError> {
    let conn = app.conn();
    let job = of_job(&conn, job)?;
    let name = serde_json::to_value(step).map_err(|e| ApiError::internal("step", e))?;
    let changed: Option<String> = conn
        .prepare_cached(
            "UPDATE deploys SET step = ?1 WHERE id = ?2 AND status = 'running' AND step IS NOT ?1
               AND app_id IN (SELECT id FROM deploy_apps WHERE server_id = ?3) RETURNING app_id",
        )?
        .query_row(params![name.as_str(), job, server], |r| r.get(0))
        .optional()?;
    changed.map_or(Ok(()), |id| publish(app, &conn, &id))
}

/// The result of a job, perhaps not for the first time.
pub fn done(app: &App, server: &str, mut result: JobResult) -> Result<(), ApiError> {
    result.warnings.truncate(10);
    result.job = Job(of_job(&app.conn(), &result.job)?);
    if without_values(app, server, &mut result).is_err() {
        result.message = "The message of the deployer is not shown, because the hub cannot check it for secret values.".into();
        result.warnings.clear();
    }
    result.message = plain(&result.message);
    result.warnings = result.warnings.iter().map(|w| plain(w)).collect();
    result.digest = result.digest.filter(|d| check::digest(d));
    result.runtime = result.runtime.filter(|r| temuku_proto::deploy::RUNTIMES.contains(&r.as_str()));
    if end(app, server, &result.job, "running", &result, false)? || !result.ok {
        return Ok(());
    }
    // A finished deploy does not change any more, but its cleanup can add a warning.
    let conn = app.conn();
    let changed: Option<String> = conn
        .prepare_cached(
            "UPDATE deploys SET warnings = ?1 WHERE id = ?2 AND status = 'succeeded' AND warnings <> ?1
               AND app_id IN (SELECT id FROM deploy_apps WHERE server_id = ?3) RETURNING app_id",
        )?
        .query_row(params![monitor::to_json(&result.warnings)?, result.job.0, server], |r| r.get(0))
        .optional()?;
    changed.map_or(Ok(()), |id| publish(app, &conn, &id))
}

/// Docker quotes what it refuses. The message goes to browsers, agents and Telegram, so values leave it here.
fn without_values(app: &App, server: &str, result: &mut JobResult) -> Result<(), ApiError> {
    let conn = app.conn();
    // A deployer that connects repeats its last results. Nothing of one that is known is stored, except new warnings.
    let of_server = "SELECT d.app_id FROM deploys d JOIN deploy_apps a ON a.id = d.app_id
                     WHERE d.id = ? AND a.server_id = ? AND (d.finished_at IS NULL OR d.status = 'succeeded' AND ?)";
    let Some(id) = conn.prepare_cached(of_server)?.query_row(params![result.job.0, server, !result.warnings.is_empty()], |r| r.get::<_, String>(0)).optional()? else { return Ok(()) };
    let hidden = hidden(app, &conn, &id)?;
    // A long message takes a while.
    drop(conn);
    for text in std::iter::once(&mut result.message).chain(&mut result.warnings) {
        *text = hidden.text(text);
    }
    Ok(())
}

/// Ends a job that has the status `from`. False when it has another one or belongs to another server.
/// With `late` nobody said how it ended: it may serve after all, so it keeps its config.
fn end(app: &App, server: &str, id: &str, from: &str, result: &JobResult, late: bool) -> Result<bool, ApiError> {
    let mut conn = app.conn();
    let mut tx = conn.transaction()?;
    let status = if result.ok { "succeeded" } else { "failed" };
    let ended: Option<(String, String, String, String, bool)> = tx
        .prepare_cached(
            "UPDATE deploys SET status = ?1, message = ?2, digest = ?3, warnings = ?4, finished_at = ?5, step = NULL, spec = iif(?1 = 'succeeded' OR ?9, spec, NULL)
             WHERE id = ?6 AND status = ?7 AND app_id IN (SELECT id FROM deploy_apps WHERE server_id = ?8) RETURNING app_id, kind, tag, by, agent",
        )?
        .query_row(params![status, result.message, result.digest, monitor::to_json(&result.warnings)?, app.now(), id, from, server, late], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .optional()?;
    let Some((app_id, kind, tag, by, agent)) = ended else { return Ok(false) };
    // A restart or a rollback that works says nothing about the version that an agent keeps trying.
    if agent && (!result.ok || kind == "deploy") {
        let failures = if result.ok { "0" } else { "agent_failures + 1" };
        tx.execute(&format!("UPDATE deploy_apps SET agent_failures = {failures} WHERE id = ?"), [&app_id])?;
    }
    if result.ok {
        let (current, now) = match kind.as_str() {
            "deploy" | "rollback" => (Some(id), "running"),
            "stop" => (None, "stopped"),
            _ => (None, "running"),
        };
        tx.execute("UPDATE deploy_apps SET status = ?, exit_code = NULL, current_id = coalesce(?, current_id) WHERE id = ?", params![now, current, app_id])?;
        // An older deployer does not say what the image runs: the last answer stays.
        if current.is_some() && result.runtime.is_some() {
            tx.execute("UPDATE deploy_apps SET runtime = ? WHERE id = ?", params![result.runtime, app_id])?;
        }
    }
    let mut restored = false;
    if result.ok && kind == "rollback" {
        // The saved config becomes that of the version that serves again. When that cannot be, for example because another app
        // took a domain meanwhile, it stays as it was: the result is kept either way, and the page shows what differs.
        let back = tx.savepoint()?;
        let done = (|| {
            let stored = stored(app, &back, id)?.ok_or_else(no_app)?;
            let row = by_id(&back, &app_id)?.ok_or_else(no_app)?;
            restore(app, &back, &row, &stored.source)?;
            // Only people let agents try again, so a rollback by an agent keeps its count.
            back.execute("UPDATE deploy_apps SET agent_failures = ? WHERE id = ?", params![row.agent_failures, app_id])?;
            Ok::<_, ApiError>(())
        })();
        if done.is_ok() {
            back.commit()?;
            restored = true;
        }
    }
    let row = by_id(&tx, &app_id)?.ok_or_else(no_app)?;
    let (title, project) = (row.title(), row.project_id.clone());
    // Its scheduled jobs are those of the version that serves now.
    match (result.ok, kind.as_str()) {
        (true, "deploy" | "rollback") => drop(crate::cron::evaluate(&tx, &row, app.now())?),
        (true, "remove") => {
            crate::cron::forget(&tx, &app_id, app.now())?;
            health::forget(&tx, &app_id, app.now())?;
            crate::backup_runs::forget(&tx, &app_id, app.now())?;
        }
        _ => {}
    }
    // Seen before the rows go, so that browsers hear of a removal as the last deploy of the app.
    let last = view_one(&tx, row, false)?;
    if result.ok && kind == "remove" {
        tx.execute("DELETE FROM services WHERE id = ?", [&app_id])?;
    }
    tx.commit()?;
    // The result is stored. Nothing below may change how the deploy ended.
    let _ = projects::refresh(app, &conn, &project);
    send(app, server, &last)?;
    // Browsers load the project again: a removed app is gone, a rollback brought back other variables.
    if result.ok && (kind == "remove" || restored) {
        projects::changed(app, server, &project);
    }
    app.deployed.send_replace(());
    let what = match (kind.as_str(), result.ok) {
        ("deploy", true) => format!("{tag} is deployed"),
        ("rollback", true) => format!("rolled back to {tag}"),
        ("deploy", false) => format!("the deploy of {tag} failed: {}", result.message),
        ("rollback", false) => format!("the rollback to {tag} failed: {}", result.message),
        (_, true) => format!("{kind} is done"),
        (_, false) => format!("{kind} failed: {}", result.message),
    };
    let _ = tell(&conn, server, Some(&title), &by, &what, status, app.now());
    let _ = forget(&conn, &app_id);
    Ok(true)
}

/// Keeps what can be rolled back to, what serves now and what is not finished.
fn forget(conn: &Connection, app: &str) -> Result<(), ApiError> {
    const CURRENT: &str = "(SELECT current_id FROM deploy_apps WHERE id = ?1)";
    conn.prepare_cached(&format!(
        "UPDATE deploys SET spec = NULL WHERE app_id = ?1 AND spec IS NOT NULL AND status = 'succeeded' AND id IS NOT {CURRENT}
           AND id NOT IN (SELECT id FROM deploys WHERE app_id = ?1 AND status = 'succeeded' AND spec IS NOT NULL ORDER BY created_at DESC, rowid DESC LIMIT ?2)"
    ))?
    .execute(params![app, KEPT_SPECS])?;
    // A late one can only turn out to serve until a newer one does.
    conn.prepare_cached(&format!(
        "UPDATE deploys SET spec = NULL WHERE app_id = ?1 AND spec IS NOT NULL AND status = 'failed'
           AND (created_at, rowid) < (SELECT created_at, rowid FROM deploys WHERE id = {CURRENT})"
    ))?
    .execute([&app])?;
    conn.prepare_cached(&format!(
        "DELETE FROM deploys WHERE app_id = ?1 AND finished_at IS NOT NULL AND id IS NOT {CURRENT} AND NOT (status = 'succeeded' AND spec IS NOT NULL)
           AND (created_at, rowid) <= (SELECT created_at, rowid FROM deploys WHERE app_id = ?1 ORDER BY created_at DESC, rowid DESC LIMIT 1 OFFSET ?2)"
    ))?
    .execute(params![app, KEPT_DEPLOYS])?;
    Ok(())
}

/// Whether deploy `ours` worked and came after deploy `named`.
fn newer_success(conn: &Connection, ours: &str, named: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM deploys a, deploys b WHERE a.id = ?1 AND b.id = ?2 AND a.app_id = b.app_id
           AND a.status = 'succeeded' AND a.kind IN ('deploy', 'rollback') AND (a.created_at, a.rowid) > (b.created_at, b.rowid))",
    )?
    .query_row(params![ours, named], |r| r.get(0))
}

/// What the deployer sees on its server. With `all` the list is complete, and an app that is missing from it is unknown, not gone.
pub fn states(app: &App, server: &str, states: &[AppState], all: bool) -> Result<(), ApiError> {
    let conn = app.conn();
    let (rows, now) = (list(&conn, None, Some(server))?, app.now());
    let mut alerted = crate::domains::sweep(&conn, server, &rows.iter().flat_map(|r| &r.config.domains).collect::<Vec<_>>(), now)?;
    let place = monitor::server(&conn, server)?;
    for row in rows {
        let state = states.iter().find(|s| s.app == row.slug);
        let status = match state.map(|s| s.status) {
            Some(AppStatus::Running) => "running",
            Some(AppStatus::Failing) => "failing",
            Some(AppStatus::Stopped) => "stopped",
            Some(AppStatus::Unknown) => "unknown",
            None if all && row.current_id.is_some() => "unknown",
            None => continue,
        };
        // A deploy that took too long has failed for us, but it can still be what serves.
        let current: Option<String> = match state.and_then(|s| s.job.as_deref()) {
            Some(job) => conn
                .prepare_cached("SELECT id FROM deploys WHERE (id = ?1 OR old_id = ?1) AND app_id = ?2 AND kind IN ('deploy', 'rollback') AND status IN ('succeeded', 'failed')")?
                .query_row(params![job, row.id], |r| r.get(0))
                .optional()?,
            None => None,
        };
        // A deploy that found the same spec running replaced nothing, so the deployer still names the older one: a newer
        // deploy that worked stays what serves for us, or the next refresh shows its changes as waiting again.
        let current = match (current, &row.current_id) {
            (Some(named), Some(ours)) if named != *ours && newer_success(&conn, ours, &named)? => Some(ours.clone()),
            (named, _) => named.or(row.current_id.clone()),
        };
        let exit_code = state.and_then(|s| s.exit_code).filter(|_| status == "stopped");
        // Shown in a command for the owner's shell, so only an address passes.
        let address = state.and_then(|s| s.address.clone()).filter(|a| a.parse::<std::net::IpAddr>().is_ok());
        // Only domains of the app, so that a deployer cannot put words on the page of another.
        let domains: Vec<DomainState> = state.map_or(vec![], |s| s.domains.iter().filter(|d| row.config.domains.contains(&d.domain)).cloned().collect());
        alerted |= crate::domains::watch(&conn, &place, &row, &domains, now)?;
        let (failing, ended) = health::hear(&conn, &place, &row, status, state, now)?;
        alerted |= ended;
        if row.failing != failing || row.status != status || row.current_id != current || row.exit_code != exit_code || row.address != address || row.domain_states != domains {
            conn.prepare_cached("UPDATE deploy_apps SET status = ?, current_id = ?, exit_code = ?, address = ?, domain_states = ?, failing = ? WHERE id = ?")?
                .execute(params![status, current, exit_code, address, monitor::to_json(&domains)?, monitor::to_json(&failing)?, row.id])?;
            if row.current_id != current {
                // Only what the page shows as waiting depends on it.
                let _ = projects::refresh(app, &conn, &row.project_id);
            }
            publish(app, &conn, &row.id)?;
        }
    }
    if alerted {
        app.publish(&monitor::load_summary(&conn, place, now)?);
    }
    Ok(())
}

/// Ends what takes too long. A server gets the full time again after a restart of the hub, because nobody could report before it.
pub fn tick(app: &App, now: i64) -> Result<(), ApiError> {
    let late: Vec<(String, String, String)> = {
        let conn = app.conn();
        let found = conn
            .prepare_cached(
                "SELECT d.id, a.server_id, d.status, max(d.created_at, coalesce(p.last_seen, 0), ?2), max(coalesce(d.started_at, 0), ?2)
                 FROM (SELECT * FROM deploys WHERE status = 'queued' UNION ALL SELECT * FROM deploys WHERE status = 'running' AND ?1 - started_at > ?3) d
                 JOIN deploy_apps a ON a.id = d.app_id LEFT JOIN deployers p ON p.server_id = a.server_id",
            )?
            .query_map([now, app.started, MAX_RUN], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        found
            .into_iter()
            .filter(|(_, server, status, waits, runs)| match status.as_str() {
                "queued" => now - waits > MAX_WAIT && !deployer::connected(app, server),
                _ => now - runs > MAX_RUN,
            })
            .map(|(id, server, status, ..)| (id, server, status))
            .collect()
    };
    for (id, server, status) in late {
        let message = match status.as_str() {
            "queued" => "The deployer of this server was not connected for 15 minutes. Nothing changed on the server.",
            _ => "The deployer sent no result within 30 minutes. Look at the server: the app page shows what serves once the deployer is connected.",
        };
        end(app, &server, &id, &status, &JobResult { runtime: None, job: Job(id.clone()), ok: false, message: message.into(), digest: None, warnings: Vec::new() }, status == "running")?;
        deployer::wake(app, &server);
    }
    Ok(())
}

// ---- who changed what

#[derive(Serialize)]
pub struct Activity {
    id: String,
    at: i64,
    by: String,
    app: Option<String>,
    what: String,
}

/// The newest first. `before` is a line of the page before.
pub fn activity(conn: &Connection, server: &str, before: Option<&str>) -> rusqlite::Result<Vec<Activity>> {
    conn.prepare_cached(
        "SELECT id, at, by, app, what FROM deploy_activity
         WHERE server_id = ?1 AND (?2 IS NULL OR (at, rowid) < (SELECT at, rowid FROM deploy_activity WHERE id = ?2)) ORDER BY at DESC, rowid DESC LIMIT 50",
    )?
        .query_map(params![server, before], |r| {
            Ok(Activity { id: r.get::<_, String>(0)?, at: r.get(1)?, by: r.get(2)?, app: r.get(3)?, what: r.get(4)? })
        })?
        .collect()
}

/// How the history names a user, or their agent like `admin through Claude Code`.
pub fn actor(conn: &Connection, user: &User) -> rusqlite::Result<String> {
    conn.query_row(
        "SELECT username || coalesce((SELECT ' through ' || name FROM connections WHERE id = ?), '') FROM users WHERE id = ?",
        params![user.connection, user.id],
        |r| r.get(0),
    )
}

/// Call it in the transaction of the change. `what` holds names, never a value.
pub fn note(conn: &Connection, server: &str, app: Option<&str>, by: &str, what: &str, now: i64) -> rusqlite::Result<()> {
    conn.prepare_cached("INSERT INTO deploy_activity (server_id, at, by, app, what) VALUES (?, ?, ?, ?, ?)")?.execute(params![server, now, by, app, clip(what.into())])?;
    conn.prepare_cached(
        "DELETE FROM deploy_activity WHERE server_id = ?1 AND by = ?2 AND app IS ?3
           AND (at, rowid) <= (SELECT at, rowid FROM deploy_activity WHERE server_id = ?1 AND by = ?2 AND app IS ?3 ORDER BY at DESC, rowid DESC LIMIT 1 OFFSET ?4)",
    )?
    .execute(params![server, by, app, KEPT_ACTIVITY])?;
    Ok(())
}

/// A message to Telegram and the webhook. Mutes are for alerts: these say what somebody did, so they always go out.
pub fn tell(conn: &Connection, server: &str, app: Option<&str>, by: &str, what: &str, kind: &str, now: i64) -> rusqlite::Result<()> {
    let name: String = conn.query_row("SELECT name FROM servers WHERE id = ?", [server], |r| r.get(0))?;
    let place = app.map_or(name.clone(), |app| format!("{name}, {app}"));
    let message = clip(format!("{place}: {what} (by {by})"));
    notify::queue(conn, &json!({ "event": "deploy", "kind": kind, "server": name, "subject": app, "message": message, "at": now }), Some(&format!("{by}/{}", app.unwrap_or_default())), now)?;
    Ok(())
}

/// Text of a deployer, for a page or a message: one line of a sane length.
pub fn plain(text: &str) -> String {
    text.chars().take(1000).map(|c| if c.is_control() { ' ' } else { c }).collect()
}
