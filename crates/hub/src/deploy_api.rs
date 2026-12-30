//! The routes of docs/architecture/deployer.md. Every one that names an app goes through `deploy::find` or `deploy::find_by_token`.
//! Reading and deploying are plain functions that take who asks, so that they also work without HTTP.
use crate::{
    api::{self, parse_id, ApiError, Body},
    auth::{self, User},
    db,
    connections,
    deploy::{self, actor, Activity, Deploy, DeployApp, Row, Asker, CI},
    deployer, managed, monitor, projects, tenants, App, Shared, VERSION,
};
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    Extension, Json,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{collections::BTreeMap, time::Duration};
use temuku_proto::deploy::{Docker, Login, Unused, DEPLOY_PROTOCOL};
use tokio::time::Instant;

const CI_A_MINUTE: i64 = 10;
/// Below the 60 seconds after which proxies usually give up.
const MAX_HOLD: u64 = 50;

/// For bodies with secrets: the usual error quotes what it could not read.
pub fn quietly<T: DeserializeOwned>(body: Value) -> Result<T, ApiError> {
    serde_json::from_value(body).map_err(|_| ApiError::bad("invalid_body", "The request body does not have the right form."))
}

/// Takes a text out of a body. None when it is missing or null.
pub fn text(body: &mut Map<String, Value>, key: &str) -> Result<Option<String>, ApiError> {
    match body.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim().to_owned())),
        Some(_) => Err(ApiError::bad("invalid_body", format!("The field {key} must be a text."))),
    }
}

#[derive(Deserialize)]
pub struct Page {
    before: Option<String>,
}

impl Page {
    fn before(&self) -> Option<&str> {
        self.before.as_deref()
    }
}

// ---- the deployer of a server

#[derive(Serialize)]
pub struct Install {
    install_command: String,
}

pub async fn set_deployer(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<Install>, ApiError> {
    let id = parse_id(&id)?;
    app.blocking(move |app| {
        let (token, install_command) = api::install_command(app, "install-deployer.sh", "tmr")?;
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        monitor::server(&tx, &id)?;
        tx.execute(
            "INSERT INTO deployers (server_id, token_hash) VALUES (?, ?) ON CONFLICT (server_id) DO UPDATE SET token_hash = excluded.token_hash, seen_from = '[]'",
            params![id, auth::sha256(&token)],
        )?;
        let (by, what) = (actor(&tx, &user)?, "new deployer token");
        deploy::note(&tx, &id, None, &by, what, app.now())?;
        deploy::tell(&tx, &id, None, &by, what, "deployer", app.now())?;
        crate::audit::note(&tx, &user, &format!("made a new deployer token for the server \"{}\"", monitor::server(&tx, &id)?.name), app.now())?;
        tx.commit()?;
        deployer::disconnect(app, &id);
        Ok(Json(Install { install_command }))
    })
    .await
}

pub async fn delete_deployer(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let id = parse_id(&id)?;
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        monitor::server(&tx, &id)?;
        if tx.prepare_cached("SELECT 1 FROM deploy_apps WHERE server_id = ?")?.exists([&id])? {
            return Err(ApiError::conflict("has_apps", "Delete the apps of this server first."));
        }
        if tx.execute("DELETE FROM deployers WHERE server_id = ?", [&id])? > 0 {
            let (by, what) = (actor(&tx, &user)?, "deployer removed");
            deploy::note(&tx, &id, None, &by, what, app.now())?;
            deploy::tell(&tx, &id, None, &by, what, "deployer", app.now())?;
            crate::audit::note(&tx, &user, &format!("removed the deployer of the server \"{}\"", monitor::server(&tx, &id)?.name), app.now())?;
        }
        tx.commit()?;
        deployer::disconnect(app, &id);
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Serialize)]
pub struct Overview {
    deployer: Option<Deployer>,
    apps: Vec<DeployApp>,
}

#[derive(Serialize)]
struct Deployer {
    connected: bool,
    version: Option<String>,
    outdated: bool,
    last_seen: Option<i64>,
    images: Value,
}

pub async fn overview(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<Overview>, ApiError> {
    app.blocking(move |app| read_server(app, &user, &id).map(Json)).await
}

pub fn read_server(app: &App, user: &User, id: &str) -> Result<Overview, ApiError> {
    let id = parse_id(id)?;
    let conn = app.conn();
    monitor::server_for(&conn, user, &id)?;
    let deployer = conn
        .prepare_cached("SELECT protocol, version, last_seen, images FROM deployers WHERE server_id = ?")?
        .query_row([id.clone()], |r| {
            let (protocol, version): (Option<u32>, Option<String>) = (r.get(0)?, r.get(1)?);
            let connected = deployer::connected(app, &id);
            Ok(Deployer {
                connected,
                outdated: protocol.is_some_and(|p| p != DEPLOY_PROTOCOL) || version.as_ref().is_some_and(|v| monitor::older(v, VERSION)),
                version,
                last_seen: if connected { Some(app.now()) } else { r.get(2)? },
                images: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
            })
        })
        .optional()?;
    let apps = deploy::on_server(&conn, &id, user.admin)?;
    Ok(Overview { deployer, apps })
}

pub async fn activity(State(app): State<Shared>, Path(id): Path<String>, Query(page): Query<Page>) -> Result<Json<Vec<Activity>>, ApiError> {
    let id = parse_id(&id)?;
    app.blocking(move |app| {
        let conn = app.conn();
        monitor::server(&conn, &id)?;
        Ok(Json(deploy::activity(&conn, &id, page.before())?))
    })
    .await
}

// ---- Docker on the server

/// Only whether a registry has a login: the hub never holds a registry secret, and cannot change the logins or the images.
#[derive(Serialize)]
pub struct DockerView {
    logins: Vec<Login>,
    unused: Option<Unused>,
    entrypoints: Vec<String>,
    cert_resolver: String,
    wildcard_resolver: String,
    weekly_cleanup: bool,
    metrics: bool,
}

impl DockerView {
    /// What the deployer said, kept to the registries that were asked and to plain names.
    fn checked(d: Docker, asked: &[String]) -> Self {
        let word = |w: &str| w.len() <= 100 && w.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        let mut logins: Vec<Login> = d.logins.into_iter().filter(|l| asked.contains(&l.registry)).collect();
        logins.sort_by(|a, b| a.registry.cmp(&b.registry));
        logins.dedup_by(|a, b| a.registry == b.registry);
        let name = |w: String| if word(&w) { w } else { String::new() };
        Self {
            logins,
            unused: d.unused,
            entrypoints: d.entrypoints.into_iter().filter(|e| word(e)).take(2).collect(),
            cert_resolver: name(d.cert_resolver),
            wildcard_resolver: name(d.wildcard_resolver),
            weekly_cleanup: d.weekly_cleanup,
            metrics: d.metrics,
        }
    }
}

pub async fn docker(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<DockerView>, ApiError> {
    look(app, user, &id, false).await
}

pub async fn cleanup(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<DockerView>, ApiError> {
    look(app, user, &id, true).await
}

async fn look(app: Shared, user: User, id: &str, clean: bool) -> Result<Json<DockerView>, ApiError> {
    let id = parse_id(id)?;
    let server = id.clone();
    let registries = app
        .blocking(move |app| {
            let conn = app.conn();
            monitor::server(&conn, &server)?;
            deploy::need_deployer(&conn, &server)?;
            if deploy::outdated(&conn, &server)? {
                return Err(ApiError::conflict("deployer_outdated", "The deployer on this server is too old for the Docker cleanup and the view of its logins. Update it with its install command."));
            }
            if !deployer::connected(app, &server) {
                return Err(deployer::offline());
            }
            if clean {
                deploy::note(&conn, &server, None, &actor(&conn, &user)?, "Docker cleanup asked", app.now())?;
            }
            let images = conn.prepare_cached("SELECT DISTINCT image FROM deploy_apps WHERE server_id = ?")?.query_map([&server], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
            let mut registries: Vec<String> = images.iter().filter_map(|i| i.split_once('/')).map(|(r, _)| r.to_string()).collect();
            registries.sort();
            registries.dedup();
            Ok(registries)
        })
        .await?;
    let answer = deployer::docker(&app, &id, registries.clone(), clean).await?;
    Ok(Json(DockerView::checked(answer, &registries)))
}

// ---- apps

/// Tells the browsers about the change and answers with the app. `different` are the other apps it has an effect on.
fn shown(app: &App, conn: &Connection, user: &User, id: &str, different: &[String]) -> Result<Json<DeployApp>, ApiError> {
    for other in different.iter().filter(|other| **other != id) {
        deploy::publish(app, conn, other)?;
    }
    deploy::publish(app, conn, id)?;
    let row = deploy::find(conn, user, id)?;
    let names = projects::names(conn, &row.project_id)?;
    Ok(Json(deploy::view(conn, row, user.admin, &names)?))
}

pub async fn get(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<DeployApp>, ApiError> {
    app.blocking(move |app| deploy::read(app, &user, &id).map(Json)).await
}

pub async fn update(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(body): Body<Map<String, Value>>,
) -> Result<Json<DeployApp>, ApiError> {
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let row = deploy::find(&tx, &user, &id)?;
        let renamed = change_settings(app, &tx, &user, &row, body)?;
        let different = projects::refresh(app, &tx, &row.project_id)?;
        tx.commit()?;
        if renamed {
            projects::changed_all(app, &conn, &row.server_id, &row.project_id)?;
        }
        shown(app, &conn, &user, &row.id, &different)
    })
    .await
}

/// The one way to other settings, for the web app and for proposals. Returns whether the app has another name now.
/// The caller works out afterwards what waits.
pub fn change_settings(app: &App, conn: &Connection, user: &User, row: &Row, mut body: Map<String, Value>) -> Result<bool, ApiError> {
    if row.managed.is_some() {
        managed::check_change(&body)?;
    }
    let by = actor(conn, user)?;
    let name = text(&mut body, "name")?.unwrap_or_else(|| row.name.clone());
    let image = text(&mut body, "image")?.unwrap_or_else(|| row.image.clone());
    let tag = if body.contains_key("tag") { text(&mut body, "tag")? } else { row.tag.clone() };
    let config = row.config.with(body, &row.file_paths)?;
    let note = |what: &str| deploy::note(conn, &row.server_id, Some(&row.title()), &by, what, app.now());
    let renamed = name != row.name;
    if renamed {
        projects::rename(app, conn, &row.project_id, &row.id, &row.name, &name)?;
        note(&format!("renamed to {name}"))?;
    }
    if image != row.image || tag != row.tag || config != row.config {
        deploy::configure(conn, row, &image, tag.as_deref(), &config)?;
        let settings = projects::settings((Some(&row.image), row.tag.as_deref(), &row.config), (Some(&image), tag.as_deref(), &config));
        // The line about the domains says more than their name.
        let names: Vec<&str> = settings.iter().map(|c| c.what.as_str()).filter(|what| *what != "domains").collect();
        if !names.is_empty() {
            note(&format!("settings changed: {}", names.join(", ")))?;
        }
        if config.domains != row.config.domains {
            let what = if config.domains.is_empty() { "no domain any more".into() } else { format!("domains are now {}", config.domains.join(", ")) };
            note(&what)?;
            deploy::tell(conn, &row.server_id, Some(&row.title()), &by, &what, "domains", app.now())?;
        }
    }
    Ok(renamed)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvChange {
    #[serde(default)]
    pub set: BTreeMap<String, String>,
    #[serde(default)]
    pub remove: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileChange {
    #[serde(default)]
    set: Vec<temuku_proto::deploy::MountedFile>,
    #[serde(default)]
    remove: Vec<String>,
}

pub async fn set_env(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(body): Body<Value>) -> Result<Json<DeployApp>, ApiError> {
    let change: EnvChange = quietly(body)?;
    set_secrets(app, user, id, "env", change.set, change.remove).await
}

pub async fn set_files(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(body): Body<Value>) -> Result<Json<DeployApp>, ApiError> {
    let change: FileChange = quietly(body)?;
    set_secrets(app, user, id, "files", change.set.into_iter().map(|f| (f.path, f.content)).collect(), change.remove).await
}

async fn set_secrets(
    app: Shared,
    user: User,
    id: String,
    kind: &'static str,
    set: BTreeMap<String, String>,
    remove: Vec<String>,
) -> Result<Json<DeployApp>, ApiError> {
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let row = deploy::find(&tx, &user, &id)?;
        change_secrets(app, &tx, &user, &row, kind, set, &remove)?;
        let different = projects::refresh(app, &tx, &row.project_id)?;
        tx.commit()?;
        shown(app, &conn, &user, &row.id, &different)
    })
    .await
}

/// The one way to other `env` or `files`, like `change_settings`.
pub fn change_secrets(
    app: &App,
    conn: &Connection,
    user: &User,
    row: &Row,
    kind: &str,
    set: BTreeMap<String, String>,
    remove: &[String],
) -> Result<(), ApiError> {
    // Somebody who sets them could also choose the password, which the hub alone may know.
    if row.managed.is_some() {
        return Err(managed::refused("The variables and files of a database that Temuku runs are made by Temuku. Regenerate its password in its Connection section."));
    }
    let mut secrets = projects::secrets(app, conn, projects::Owner::Service(row.id.clone()))?;
    let values = if kind == "env" { &mut secrets.env } else { &mut secrets.files };
    if let Some(what) = projects::edit(kind, values, set, remove) {
        deploy::set_secrets(app, conn, &row.id, &row.config, &secrets)?;
        let by = actor(conn, user)?;
        deploy::note(conn, &row.server_id, Some(&row.title()), &by, &what, app.now())?;
        deploy::tell(conn, &row.server_id, Some(&row.title()), &by, &what, kind, app.now())?;
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct Typed {
    name: String,
    /// Deletes the volumes too, only for a database that Temuku runs.
    #[serde(default)]
    data: bool,
}

/// Waits for the deployer. Without one the app stays: it would go on running with nobody who knows about it.
pub async fn delete(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(body): Body<Typed>,
) -> Result<(StatusCode, Json<Option<Deploy>>), ApiError> {
    let removed = (StatusCode::NO_CONTENT, Json(None));
    let mut deployed = app.deployed.subscribe();
    let asked = app
        .blocking(move |app| {
            let mut conn = app.conn();
            let tx = conn.transaction()?;
            let row = deploy::find(&tx, &user, &id)?;
            if body.name != row.name {
                return Err(ApiError::bad("wrong_name", "Type the name of the app to delete it."));
            }
            if body.data && row.managed.is_none() {
                return Err(ApiError::bad("invalid_body", "Only the data of a database that Temuku runs can be deleted here. Volumes of an app stay on the server."));
            }
            // An older deployer could not read the order at all.
            if body.data && deploy::outdated(&tx, &row.server_id)? {
                return Err(ApiError::conflict("deployer_outdated", "The deployer on this server is too old to delete data. Update it with its install command first."));
            }
            if body.data {
                let users: Vec<String> = tx
                    .prepare_cached("SELECT p.name FROM tenants t JOIN projects p ON p.id = t.project_id WHERE t.app_id = ? ORDER BY p.name")?
                    .query_map([&row.id], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                if !users.is_empty() {
                    return Err(ApiError::conflict("in_use", &format!("These projects keep their data in {}: {}. Delete them first, or delete it without its data.", row.name, users.join(", "))));
                }
            }
            projects::check_unused(&tx, &row.project_id, &row.id, &row.name)?;
            let by = actor(&tx, &user)?;
            deploy::note(&tx, &row.server_id, Some(&row.title()), &by, if body.data { "delete with its data asked" } else { "delete asked" }, app.now())?;
            let touched = "SELECT 1 FROM deploys WHERE app_id = ? AND started_at IS NOT NULL";
            if !tx.prepare_cached(touched)?.exists([&row.id])? {
                // Nothing of it ever reached the server.
                tx.execute("DELETE FROM services WHERE id = ?", [&row.id])?;
                tx.commit()?;
                projects::changed(app, &row.server_id, &row.project_id);
                app.deployed.send_replace(());
                return Ok(None);
            }
            if !deployer::connected(app, &row.server_id) {
                return Err(deployer::offline());
            }
            let job = deploy::ask_action(app, &tx, &row, "remove", &Asker::of(&tx, &user)?)?;
            tx.execute("UPDATE deploys SET with_data = ? WHERE id = ?", params![body.data, job])?;
            tx.commit()?;
            deploy::publish(app, &conn, &row.id)?;
            deployer::wake(app, &row.server_id);
            Ok(Some((row.id, job)))
        })
        .await?;
    let Some((id, job)) = asked else { return Ok(removed) };
    let until = Instant::now() + Duration::from_secs(MAX_HOLD);
    loop {
        let (app_id, job) = (id.clone(), job.clone());
        let Some(deploy) = app.blocking(move |app| Ok(deploy::deploy(&app.conn(), &app_id, &job)?)).await? else { return Ok(removed) };
        if deploy.finished() {
            return Err(ApiError::conflict("remove_failed", &deploy.message));
        }
        if tokio::time::timeout_at(until, deployed.changed()).await.is_err() {
            return Ok((StatusCode::ACCEPTED, Json(Some(deploy))));
        }
    }
}

#[derive(Serialize)]
pub struct Regenerated {
    deploy: Option<Deploy>,
    /// `PROJECT/NAME` of the apps that wait for the new password now.
    users: Vec<String>,
}

/// "Check again": the deployer looks at the domains of the app now. Anybody who sees the app may ask; it changes nothing.
pub async fn check_domains(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    app.blocking(move |app| {
        let conn = app.conn();
        let row = deploy::find(&conn, &user, &id)?;
        if row.config.domains.is_empty() {
            return Err(ApiError::bad("no_domains", "This app has no domain."));
        }
        if deploy::older_than(&conn, &row.server_id, deploy::DOMAINS_SINCE)? {
            return Err(ApiError::conflict("deployer_outdated", "The deployer on this server is too old to check domains. Update it with its install command."));
        }
        drop(conn);
        deployer::may_check_domains(app, &row.id)?;
        deployer::check_domains(app, &row.server_id, row.slug)
    })
    .await?;
    Ok(StatusCode::ACCEPTED)
}

/// A new password for a database that Temuku runs, kept in the vault. It is deployed at once (Postgres sets it after the
/// start, Redis reads it from its new config file), so the apps that use it only wait to be applied.
pub async fn regenerate(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<Regenerated>, ApiError> {
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let row = deploy::find(&tx, &user, &id)?;
        let kind = row.managed.clone().ok_or_else(|| ApiError::bad("not_managed", "Only a database that Temuku runs has a password that Temuku makes."))?;
        let secrets = projects::secrets(app, &tx, projects::Owner::Service(row.id.clone()))?;
        deploy::set_secrets(app, &tx, &row.id, &row.config, &managed::with_password(&kind, secrets, &managed::password()))?;
        let by = actor(&tx, &user)?;
        deploy::note(&tx, &row.server_id, Some(&row.title()), &by, "password regenerated", app.now())?;
        deploy::tell(&tx, &row.server_id, Some(&row.title()), &by, "password regenerated", "env", app.now())?;
        let different = projects::refresh(app, &tx, &row.project_id)?;
        let users = different.iter().filter(|other| **other != row.id).map(|other| deploy::find(&tx, &user, other).map(|r| r.title())).collect::<Result<_, _>>()?;
        let job = match (&row.current_id, row.tag.as_deref()) {
            (Some(_), Some(tag)) => {
                let loaded = projects::load(app, &tx, &row.project_id)?;
                let (job, _) = deploy::ask_deploy(app, &tx, &row, &loaded, tag, &Asker::of(&tx, &user)?, false)?;
                deploy::note(&tx, &row.server_id, Some(&row.title()), &by, &format!("deploy of {tag} asked"), app.now())?;
                Some(job)
            }
            // Never deployed: the first deploy brings it.
            _ => None,
        };
        tx.commit()?;
        for other in different.iter().filter(|other| **other != row.id) {
            deploy::publish(app, &conn, other)?;
        }
        let deploy = match job {
            Some(job) => Some(queued(app, &conn, &row, &job)?),
            None => deploy::publish(app, &conn, &row.id).map(|()| None)?,
        };
        Ok(Json(Regenerated { deploy, users }))
    })
    .await
}

// ---- the databases that a shared database keeps for other projects

/// A database that Temuku runs, for an admin.
fn managed_db(conn: &Connection, user: &User, id: &str) -> Result<Row, ApiError> {
    if !user.admin {
        return Err(ApiError::admin_only());
    }
    let row = deploy::find(conn, user, id)?;
    match row.managed {
        Some(_) => Ok(row),
        None => Err(ApiError::bad("not_managed", "Only a database that Temuku runs keeps databases for other projects.")),
    }
}

pub async fn tenants(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<Vec<tenants::View>>, ApiError> {
    app.blocking(move |app| {
        let conn = app.conn();
        let row = managed_db(&conn, &user, &id)?;
        Ok(Json(tenants::list(&conn, &row.id)?))
    })
    .await
}

#[derive(Serialize)]
pub struct Waiting {
    /// `PROJECT/NAME` of the apps that wait for the new password now.
    users: Vec<String>,
}

/// New passwords for the roles of one project, taken by Postgres at once. That project's apps wait to be applied.
pub async fn tenant_password(State(app): State<Shared>, Extension(user): Extension<User>, Path((id, tenant)): Path<(String, String)>) -> Result<Json<Waiting>, ApiError> {
    let who = user.clone();
    let job = app
        .blocking(move |app| {
            let mut conn = app.conn();
            let tx = conn.transaction()?;
            let row = managed_db(&tx, &who, &id)?;
            let job = tenants::regenerate(app, &tx, &row, &tenant)?;
            let (by, what) = (actor(&tx, &who)?, format!("password of the database {} regenerated", job.name()));
            deploy::note(&tx, &row.server_id, Some(&row.title()), &by, &what, app.now())?;
            deploy::tell(&tx, &row.server_id, Some(&row.title()), &by, &what, "env", app.now())?;
            tx.commit()?;
            Ok(job)
        })
        .await?;
    let different = tenants::run(&app, vec![job]).await?;
    let users = app.blocking(move |app| different.iter().map(|other| deploy::find(&app.conn(), &user, other).map(|r| r.title())).collect()).await?;
    Ok(Json(Waiting { users }))
}

/// Drops the database and roles of a deleted project, with all their data, once its name is typed.
pub async fn drop_tenant(State(app): State<Shared>, Extension(user): Extension<User>, Path((id, tenant)): Path<(String, String)>, Body(body): Body<Typed>) -> Result<StatusCode, ApiError> {
    let job = app
        .blocking(move |app| {
            let mut conn = app.conn();
            let tx = conn.transaction()?;
            let row = managed_db(&tx, &user, &id)?;
            let job = tenants::drop_left_over(app, &tx, &row, &tenant, &body.name)?;
            deploy::note(&tx, &row.server_id, Some(&row.title()), &actor(&tx, &user)?, &format!("drop of the left over database {} asked", job.name()), app.now())?;
            tx.commit()?;
            Ok(job)
        })
        .await?;
    tenants::run(&app, vec![job]).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// A database restored from a backup becomes that of the project whose role owns it, once its name is typed. The database
/// it used is left over. That project's apps wait to be applied with the new database name.
pub async fn use_tenant(State(app): State<Shared>, Extension(user): Extension<User>, Path((id, tenant)): Path<(String, String)>, Body(body): Body<Typed>) -> Result<Json<Waiting>, ApiError> {
    let who = user.clone();
    let job = app
        .blocking(move |app| {
            let mut conn = app.conn();
            let tx = conn.transaction()?;
            let row = managed_db(&tx, &who, &id)?;
            let job = tenants::use_restored(app, &tx, &row, &tenant, &body.name)?;
            let (by, what) = (actor(&tx, &who)?, format!("the restored database {} is used from now on", job.name()));
            deploy::note(&tx, &row.server_id, Some(&row.title()), &by, &what, app.now())?;
            deploy::tell(&tx, &row.server_id, Some(&row.title()), &by, &what, "env", app.now())?;
            tx.commit()?;
            Ok(job)
        })
        .await?;
    let different = tenants::run(&app, vec![job]).await?;
    let users = app.blocking(move |app| different.iter().map(|other| deploy::find(&app.conn(), &user, &other.to_string()).map(|r| r.title())).collect()).await?;
    Ok(Json(Waiting { users }))
}

// ---- deploys

pub async fn deploys(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<Deploy>>, ApiError> {
    app.blocking(move |app| read_deploys(app, &user, &id, page.before()).map(Json)).await
}

pub fn read_deploys(app: &App, user: &User, id: &str, before: Option<&str>) -> Result<Vec<Deploy>, ApiError> {
    let conn = app.conn();
    let row = deploy::find(&conn, user, id)?;
    Ok(deploy::deploys(&conn, &row.id, before)?)
}

pub enum Order {
    Deploy { tag: String },
    Rollback { to: String },
    /// `restart`, `stop` or `start`.
    Action(String),
}

pub fn order(app: &App, user: &User, id: &str, order: &Order) -> Result<Deploy, ApiError> {
    if !user.admin {
        return Err(ApiError::admin_only());
    }
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    let row = deploy::find(&tx, user, id)?;
    let asker = Asker::of(&tx, user)?;
    let agent = user.connection.is_some();
    if agent {
        connections::start(&tx, user, &row, app.now())?;
    } else if !matches!(order, Order::Action(_)) {
        connections::trust(&tx, &row.id)?;
    }
    let (job, what) = match order {
        Order::Deploy { tag } => {
            let loaded = projects::load(app, &tx, &row.project_id)?;
            // An agent asks again when its first answer got lost, like CI.
            let (job, new) = deploy::ask_deploy(app, &tx, &row, &loaded, tag, &asker, agent)?;
            if !new {
                // Without a commit, so it does not count as a start either.
                return deploy::deploy(&tx, &row.id, &job)?.ok_or_else(|| ApiError::internal("deploy", "the running deploy is gone"));
            }
            (job, format!("deploy of {tag} asked"))
        }
        Order::Rollback { to } => (deploy::ask_rollback(app, &tx, &row, to, &asker)?, format!("rollback to deploy {to} asked")),
        Order::Action(kind) if !["restart", "stop", "start"].contains(&kind.as_str()) => {
            return Err(ApiError::bad("invalid_action", "Use restart, stop or start."));
        }
        Order::Action(kind) => (deploy::ask_action(app, &tx, &row, kind, &asker)?, format!("{kind} asked")),
    };
    deploy::note(&tx, &row.server_id, Some(&row.title()), &asker.by, &what, app.now())?;
    tx.commit()?;
    queued(app, &conn, &row, &job)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewDeploy {
    tag: Option<String>,
    rollback_to: Option<String>,
}

pub async fn deploy(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(body): Body<NewDeploy>,
) -> Result<(StatusCode, Json<Deploy>), ApiError> {
    let asked = match (body.tag, body.rollback_to) {
        (Some(tag), None) => Order::Deploy { tag },
        (None, Some(to)) => Order::Rollback { to },
        _ => return Err(ApiError::bad("invalid_body", "Send either a tag or rollback_to.")),
    };
    let deploy = app.blocking(move |app| order(app, &user, &id, &asked)).await?;
    Ok((StatusCode::ACCEPTED, Json(deploy)))
}

#[derive(Deserialize)]
pub struct NewAction {
    action: String,
}

pub async fn action(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(body): Body<NewAction>,
) -> Result<(StatusCode, Json<Deploy>), ApiError> {
    let deploy = app.blocking(move |app| order(app, &user, &id, &Order::Action(body.action))).await?;
    Ok((StatusCode::ACCEPTED, Json(deploy)))
}

fn queued(app: &App, conn: &Connection, row: &deploy::Row, job: &str) -> Result<Deploy, ApiError> {
    deploy::publish(app, conn, &row.id)?;
    deployer::wake(app, &row.server_id);
    // Somebody who waits for the deploy that was replaced.
    app.deployed.send_replace(());
    deploy::deploy(conn, &row.id, job)?.ok_or_else(|| ApiError::internal("deploy", "the new deploy is gone"))
}

// ---- deploy tokens

#[derive(Deserialize)]
pub struct NewToken {
    days: i64,
}

#[derive(Serialize)]
pub struct ShownToken {
    token: String,
    expires_at: i64,
}

pub async fn set_token(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(body): Body<NewToken>,
) -> Result<Json<ShownToken>, ApiError> {
    if !(1..=365).contains(&body.days) {
        return Err(ApiError::bad("invalid_days", "Use 1 to 365 days."));
    }
    let token = format!("tmd_{}", auth::random_hex(32));
    let hash = auth::sha256(&token);
    let days = body.days;
    app.blocking(move |app| {
        let expires_at = app.now() + days * db::DAY;
        change_token(app, &user, &id, Some((hash, expires_at)), &format!("new deploy token for {days} days"))?;
        Ok(Json(ShownToken { token, expires_at }))
    })
    .await
}

pub async fn delete_token(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    app.blocking(move |app| {
        change_token(app, &user, &id, None, "deploy token revoked")?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

fn change_token(app: &App, user: &User, id: &str, token: Option<([u8; 32], i64)>, what: &str) -> Result<(), ApiError> {
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    let row = deploy::find(&tx, user, id)?;
    let (hash, expires_at) = token.unzip();
    tx.execute(
        "UPDATE deploy_apps SET token_hash = ?, token_expires_at = ?, token_last_used = NULL WHERE id = ?",
        params![hash, expires_at, row.id],
    )?;
    let by = actor(&tx, user)?;
    deploy::note(&tx, &row.server_id, Some(&row.title()), &by, what, app.now())?;
    deploy::tell(&tx, &row.server_id, Some(&row.title()), &by, what, "token", app.now())?;
    tx.commit()?;
    deploy::publish(app, &conn, &row.id)
}

// ---- CI

#[derive(Serialize)]
pub struct CiDeploy {
    id: String,
    status: String,
    finished: bool,
    message: String,
}

impl From<Deploy> for CiDeploy {
    fn from(d: Deploy) -> Self {
        CiDeploy { finished: d.finished(), id: d.id, status: d.status, message: d.message }
    }
}

#[derive(Deserialize)]
pub struct CiTag {
    tag: String,
}

pub async fn ci_deploy(State(app): State<Shared>, headers: HeaderMap, Body(body): Body<CiTag>) -> Result<(StatusCode, Json<CiDeploy>), ApiError> {
    let hash = api::agent_token(&headers)?;
    let deploy = app.blocking(move |app| order_by_token(app, &hash, &body.tag)).await?;
    Ok((StatusCode::ACCEPTED, Json(deploy.into())))
}

pub fn order_by_token(app: &App, hash: &[u8; 32], tag: &str) -> Result<Deploy, ApiError> {
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    let row = deploy::find_by_token(&tx, hash, app.now())?;
    let loaded = projects::load(app, &tx, &row.project_id)?;
    let (job, new) = deploy::ask_deploy(app, &tx, &row, &loaded, tag, &Asker::ci(), true)?;
    if new {
        let asked = "SELECT count(*) FROM deploys WHERE app_id = ? AND by = ? AND created_at > ?";
        if tx.prepare_cached(asked)?.query_row(params![row.id, CI, app.now() - 60], |r| r.get::<_, i64>(0))? > CI_A_MINUTE {
            return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too_many_deploys", "More than 10 deploys of this app in one minute. Try again in a minute."));
        }
        deploy::note(&tx, &row.server_id, Some(&row.title()), CI, &format!("deploy of {tag} asked"), app.now())?;
    }
    tx.execute("UPDATE deploy_apps SET token_last_used = ? WHERE id = ?", params![app.now(), row.id])?;
    tx.commit()?;
    queued(app, &conn, &row, &job)
}

#[derive(Deserialize)]
pub struct Wait {
    wait: Option<u64>,
}

/// The token is looked up again every time, so it stops working at once when it is revoked.
pub async fn ci_wait(State(app): State<Shared>, headers: HeaderMap, Path(id): Path<String>, Query(query): Query<Wait>) -> Result<Json<CiDeploy>, ApiError> {
    let hash = api::agent_token(&headers)?;
    let look = move |app: &App| {
        let conn = app.conn();
        let row = deploy::find_by_token(&conn, &hash, app.now())?;
        let deploy = deploy::deploy(&conn, &row.id, &id)?.ok_or_else(|| ApiError::not_found("This deploy does not exist."))?;
        Ok((row, deploy))
    };
    let (_, deploy) = wait_for(&app, query.wait.unwrap_or(0), auth::Queue::Ci, look).await?;
    Ok(Json(deploy.into()))
}

/// Waits for the end of a deploy, at most 50 seconds. `look` also checks every time whether the caller still may see it.
pub async fn wait_for(
    app: &Shared,
    secs: u64,
    queue: fn(String) -> auth::Queue,
    look: impl Fn(&App) -> Result<(Row, Deploy), ApiError> + Clone + Send + 'static,
) -> Result<(Row, Deploy), ApiError> {
    let mut deployed = app.deployed.subscribe();
    let mut stopping = app.stopping.subscribe();
    let mut access = app.access.subscribe();
    let until = Instant::now() + Duration::from_secs(secs.min(MAX_HOLD));
    let mut place = None;
    loop {
        let (row, deploy) = app.blocking(look.clone()).await?;
        if deploy.finished() || Instant::now() >= until || *stopping.borrow_and_update() {
            return Ok((row, deploy));
        }
        if place.is_none() {
            place = Some(auth::Place::take(app, queue(row.id))?);
        }
        tokio::select! {
            _ = deployed.changed() => {}
            _ = stopping.changed() => {}
            _ = access.changed() => {}
            () = tokio::time::sleep_until(until) => {}
        }
    }
}
