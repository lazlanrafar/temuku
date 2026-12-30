//! The routes of docs/features/projects.md. They parse and answer; the work is in projects.rs.
use crate::{
    api::{parse_id, ApiError, Body},
    auth::User,
    deploy::{self, Deploy, DeployApp},
    deploy_api::{quietly, text, EnvChange},
    managed, monitor,
    projects::{self, External, Owner, Project, Summary, View},
    tenants, App, Shared,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Map, Value};

pub async fn list(State(app): State<Shared>, Extension(user): Extension<User>) -> Result<Json<Vec<Summary>>, ApiError> {
    app.blocking(move |app| projects::summaries(app, &user).map(Json)).await
}

pub async fn get(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<View>, ApiError> {
    app.blocking(move |app| projects::read(app, &user, &id).map(Json)).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewProject {
    server_id: String,
    name: String,
}

pub async fn create(State(app): State<Shared>, Extension(user): Extension<User>, Body(body): Body<NewProject>) -> Result<Json<View>, ApiError> {
    app.blocking(move |app| {
        let server = parse_id(&body.server_id)?;
        let name = body.name.trim();
        let id = {
            let mut conn = app.conn();
            let tx = conn.transaction()?;
            monitor::server(&tx, &server)?;
            let id = projects::create(&tx, &server, name)?;
            deploy::note(&tx, &server, Some(name), &deploy::actor(&tx, &user)?, "project added", app.now())?;
            tx.commit()?;
            id
        };
        projects::changed(app, &server, &id);
        projects::read(app, &user, &id).map(Json)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Name {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    name: Option<String>,
    is_shared: Option<bool>,
    isolated: Option<bool>,
}

pub async fn update(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(body): Body<Edit>) -> Result<Json<View>, ApiError> {
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let mut project = projects::find(&tx, &user, &id)?;
        let by = deploy::actor(&tx, &user)?;
        let mut different = Vec::new();
        // Before the name: what is refused while others use it is named under the old one.
        if let Some(shared) = body.is_shared.filter(|shared| *shared != project.shared) {
            projects::set_shared(&tx, &project, shared)?;
            project.shared = shared;
            let what = if shared { "project shared with the other projects of its server" } else { "project no longer shared" };
            deploy::note(&tx, &project.server_id, Some(&project.name), &by, what, app.now())?;
            different = projects::refresh(app, &tx, &project.id)?;
        }
        if let Some(isolated) = body.isolated.filter(|isolated| *isolated != project.isolated) {
            projects::set_isolated(&tx, &project.id, isolated)?;
            let what = if isolated { "project set to a network of its own" } else { "project set to the network that projects share" };
            deploy::note(&tx, &project.server_id, Some(&project.name), &by, what, app.now())?;
            different.extend(projects::refresh(app, &tx, &project.id)?);
        }
        if let Some(name) = body.name.as_deref().map(str::trim).filter(|name| *name != project.name) {
            projects::set_title(app, &tx, &project, name)?;
            deploy::note(&tx, &project.server_id, Some(name), &by, &format!("project renamed, before: {}", project.name), app.now())?;
            if project.shared {
                // References of other projects to the new name are no longer broken.
                different.extend(projects::refresh(app, &tx, &project.id)?);
            }
        }
        tx.commit()?;
        for id in different {
            deploy::publish(app, &conn, &id)?;
        }
        projects::changed_all(app, &conn, &project.server_id, &project.id)?;
        drop(conn);
        projects::read(app, &user, &id).map(Json)
    })
    .await
}

pub async fn delete(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(body): Body<Name>) -> Result<StatusCode, ApiError> {
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let project = projects::find(&tx, &user, &id)?;
        if body.name != project.name {
            return Err(ApiError::bad("wrong_name", "Type the name of the project to delete it."));
        }
        projects::delete(&tx, &project)?;
        deploy::note(&tx, &project.server_id, Some(&project.name), &deploy::actor(&tx, &user)?, "project deleted", app.now())?;
        tx.commit()?;
        projects::changed(app, &project.server_id, &project.id);
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

pub async fn set_shared(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(body): Body<Value>) -> Result<Json<View>, ApiError> {
    let change: EnvChange = quietly(body)?;
    app.blocking(move |app| {
        let find = |conn: &_| projects::find(conn, &user, &id).map(|p| (p.server_id, p.id.clone(), Owner::Shared(p.id), p.name));
        change_env(app, &user, change, find)?;
        projects::read(app, &user, &id).map(Json)
    })
    .await
}

/// The saved values, for an admin in the browser only: tokens of MCP, OAuth and CI have no way to them. Each read is noted.
fn read_env(app: &App, user: &User, find: impl Fn(&Connection) -> Result<(String, Owner, String), ApiError>) -> Result<Json<Value>, ApiError> {
    let conn = app.conn();
    let (server, owner, title) = find(&conn)?;
    let env = projects::secrets(app, &conn, owner)?.env;
    deploy::note(&conn, &server, Some(&title), &deploy::actor(&conn, user)?, "values of the variables shown", app.now())?;
    Ok(Json(serde_json::json!({ "env": env })))
}

pub async fn shared_env(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    app.blocking(move |app| read_env(app, &user, |conn| projects::find(conn, &user, &id).map(|p| (p.server_id, Owner::Shared(p.id), p.name)))).await
}

pub async fn external_env(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    app.blocking(move |app| {
        read_env(app, &user, |conn| projects::find_external(conn, app.now(), &user, &id).map(|r| (r.title(), r.server_id, Owner::Service(r.id))).map(|(t, s, o)| (s, o, t)))
    })
    .await
}

pub async fn app_env(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<Value>, ApiError> {
    app.blocking(move |app| read_env(app, &user, |conn| deploy::find(conn, &user, &id).map(|r| (r.title(), r.server_id, Owner::Service(r.id))).map(|(t, s, o)| (s, o, t)))).await
}

/// Changes variables that are not those of an app, and tells everybody whose deploy they have an effect on.
fn change_env(
    app: &App,
    user: &User,
    change: EnvChange,
    find: impl Fn(&rusqlite::Connection) -> Result<(String, String, Owner, String), ApiError>,
) -> Result<(), ApiError> {
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    let (server, project, owner, title) = find(&tx)?;
    let changed = change_vars(app, &tx, &server, owner, &title, &deploy::actor(&tx, user)?, change)?;
    let different = if changed { projects::refresh(app, &tx, &project)? } else { Vec::new() };
    tx.commit()?;
    for id in different {
        deploy::publish(app, &conn, &id)?;
    }
    projects::changed(app, &server, &project);
    Ok(())
}

/// The one way to other variables of what is no app, also for a project file. The caller works out afterwards what waits.
pub fn change_vars(app: &App, conn: &Connection, server: &str, owner: Owner, title: &str, by: &str, change: EnvChange) -> Result<bool, ApiError> {
    let mut secrets = projects::secrets(app, conn, owner.clone())?;
    let Some(what) = projects::edit("env", &mut secrets.env, change.set, &change.remove) else { return Ok(false) };
    projects::set_secrets(app, conn, owner, &secrets)?;
    deploy::note(conn, server, Some(title), by, &what, app.now())?;
    deploy::tell(conn, server, Some(title), by, &what, "env", app.now())?;
    Ok(true)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    services: Vec<Spot>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spot {
    id: String,
    x: i64,
    y: i64,
}

pub async fn layout(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(body): Body<Layout>) -> Result<StatusCode, ApiError> {
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let project = projects::find(&tx, &user, &id)?;
        for spot in &body.services {
            projects::place(&tx, &project.id, &spot.id, spot.x, spot.y)?;
        }
        tx.commit()?;
        projects::changed(app, &project.server_id, &project.id);
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

pub async fn create_app(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(body): Body<Map<String, Value>>,
) -> Result<Json<DeployApp>, ApiError> {
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let project = projects::find(&tx, &user, &id)?;
        let id = add_app(app, &tx, &user, &project, body)?;
        let different = projects::refresh(app, &tx, &project.id)?;
        tx.commit()?;
        for other in different.into_iter().filter(|other| *other != id) {
            deploy::publish(app, &conn, &other)?;
        }
        deploy::publish(app, &conn, &id)?;
        // References to this name are no longer broken.
        projects::changed_all(app, &conn, &project.server_id, &project.id)?;
        drop(conn);
        deploy::read(app, &user, &id).map(Json)
    })
    .await
}

/// One app without a limit can take the memory of the whole server.
const NEW_APP_MEMORY_MB: u32 = 512;

/// The one way to a new app, for the web app and for proposals. The caller works out afterwards what waits.
pub fn add_app(app: &App, conn: &Connection, user: &User, project: &Project, mut body: Map<String, Value>) -> Result<String, ApiError> {
    let mut place = |key: &str| match body.remove(key) {
        None => Ok(0),
        Some(n) => n.as_i64().ok_or_else(|| ApiError::bad("invalid_place", "Use whole numbers from -20000 to 20000 for x and y.")),
    };
    let (x, y) = (place("x")?, place("y")?);
    let name = text(&mut body, "name")?.unwrap_or_default();
    if let Some(choice) = text(&mut body, "managed")? {
        return add_managed(app, conn, user, project, &name, &choice, (x, y), body);
    }
    let image = text(&mut body, "image")?.unwrap_or_default();
    let tag = text(&mut body, "tag")?;
    // Not in `Config::default`, which also reads what was stored before. A null keeps it without a limit.
    body.entry("memory_mb").or_insert(NEW_APP_MEMORY_MB.into());
    let config = deploy::Config::default().with(body, &[])?;
    let id = projects::add_service(conn, &project.id, &name, x, y)?;
    deploy::create(conn, project, &id, &name, &image, tag.as_deref(), &config)?;
    let title = format!("{}/{name}", project.name);
    let settings = projects::settings((Some(&image), None, &deploy::Config::default()), (Some(&image), tag.as_deref(), &config));
    let names: Vec<&str> = settings.iter().map(|c| c.what.as_str()).collect();
    let set = if names.is_empty() { String::new() } else { format!(", set: {}", names.join(", ")) };
    deploy::note(conn, &project.server_id, Some(&title), &deploy::actor(conn, user)?, &format!("app added with the image {image}{set}"), app.now())?;
    Ok(id)
}

/// A database that Temuku runs: everything but its name and place comes from `managed::make`, its password too.
#[allow(clippy::too_many_arguments)]
fn add_managed(app: &App, conn: &Connection, user: &User, project: &Project, name: &str, choice: &str, (x, y): (i64, i64), body: Map<String, Value>) -> Result<String, ApiError> {
    if let Some(key) = body.keys().next() {
        return Err(managed::refused(&format!("{} is set by Temuku for a database it runs. Send only name, managed, x and y.", deploy::plain(key))));
    }
    let made = managed::make(choice)?;
    if deploy::outdated(conn, &project.server_id)? {
        return Err(ApiError::conflict("deployer_outdated", "The deployer on this server is too old to run a database. Update it with its install command first."));
    }
    let id = projects::add_service(conn, &project.id, name, x, y)?;
    deploy::create(conn, project, &id, name, made.image, Some(made.tag), &made.config)?;
    conn.execute("UPDATE deploy_apps SET managed = ? WHERE id = ?", rusqlite::params![made.kind, id])?;
    deploy::set_secrets(app, conn, &id, &made.config, &made.secrets)?;
    let title = format!("{}/{name}", project.name);
    deploy::note(conn, &project.server_id, Some(&title), &deploy::actor(conn, user)?, &format!("database added with the image {}:{}", made.image, made.tag), app.now())?;
    Ok(id)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewExternal {
    name: String,
    icon: String,
    container: Option<String>,
    #[serde(default)]
    x: i64,
    #[serde(default)]
    y: i64,
}

pub async fn create_external(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(body): Body<NewExternal>) -> Result<Json<External>, ApiError> {
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let project = projects::find(&tx, &user, &id)?;
        let id = projects::add_service(&tx, &project.id, body.name.trim(), body.x, body.y)?;
        projects::set_external(&tx, &project.server_id, &id, &body.icon, body.container.as_deref())?;
        let different = projects::refresh(app, &tx, &project.id)?;
        let row = projects::find_external(&tx, app.now(), &user, &id)?;
        deploy::note(&tx, &project.server_id, Some(&row.title()), &deploy::actor(&tx, &user)?, "external service added", app.now())?;
        tx.commit()?;
        shown(app, &conn, row, &different)
    })
    .await
}

fn shown(app: &App, conn: &rusqlite::Connection, row: projects::ExternalRow, different: &[String]) -> Result<Json<External>, ApiError> {
    for id in different {
        deploy::publish(app, conn, id)?;
    }
    projects::changed_all(app, conn, &row.server_id, &row.project_id)?;
    let names = projects::names(conn, &row.project_id)?;
    Ok(Json(row.view(&names, true)))
}

pub async fn update_external(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(mut body): Body<Map<String, Value>>,
) -> Result<Json<External>, ApiError> {
    app.blocking(move |app| {
        let (name, icon) = (text(&mut body, "name")?, text(&mut body, "icon")?);
        let clear = body.contains_key("container");
        let container = text(&mut body, "container")?;
        if let Some(key) = body.keys().next() {
            return Err(ApiError::bad("invalid_body", format!("An external service has no field {}.", deploy::plain(key))));
        }
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let row = projects::find_external(&tx, app.now(), &user, &id)?;
        let mut different = Vec::new();
        let by = deploy::actor(&tx, &user)?;
        if let Some(name) = name.filter(|name| *name != row.name) {
            projects::rename(app, &tx, &row.project_id, &row.id, &row.name, &name)?;
            different = projects::refresh(app, &tx, &row.project_id)?;
            deploy::note(&tx, &row.server_id, Some(&row.title()), &by, &format!("renamed to {name}"), app.now())?;
        }
        if icon.is_some() || clear {
            let old = row.linked();
            let container = if clear { container } else { old.1 };
            projects::set_external(&tx, &row.server_id, &row.id, icon.as_deref().unwrap_or(&old.0), container.as_deref())?;
            deploy::note(&tx, &row.server_id, Some(&row.title()), &by, "settings changed", app.now())?;
        }
        let row = projects::find_external(&tx, app.now(), &user, &id)?;
        tx.commit()?;
        shown(app, &conn, row, &different)
    })
    .await
}

pub async fn set_external_env(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(body): Body<Value>) -> Result<Json<External>, ApiError> {
    let change: EnvChange = quietly(body)?;
    app.blocking(move |app| {
        change_env(app, &user, change, |conn| {
            let row = projects::find_external(conn, app.now(), &user, &id)?;
            let title = row.title();
            Ok((row.server_id, row.project_id, Owner::Service(row.id), title))
        })?;
        let conn = app.conn();
        let row = projects::find_external(&conn, app.now(), &user, &id)?;
        let names = projects::names(&conn, &row.project_id)?;
        Ok(Json(row.view(&names, true)))
    })
    .await
}

pub async fn delete_external(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let row = projects::find_external(&tx, app.now(), &user, &id)?;
        projects::check_unused(&tx, &row.project_id, &row.id, &row.name)?;
        tx.execute("DELETE FROM services WHERE id = ?", [&row.id])?;
        deploy::note(&tx, &row.server_id, Some(&row.title()), &deploy::actor(&tx, &user)?, "external service deleted", app.now())?;
        tx.commit()?;
        projects::changed(app, &row.server_id, &row.project_id);
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Chosen {
    apps: Option<Vec<String>>,
}

pub async fn apply(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(body): Body<Chosen>) -> Result<(StatusCode, Json<Vec<Deploy>>), ApiError> {
    // Databases of shared projects first: the apps deploy with their values.
    tenants::ready(&app, user.clone(), id.clone(), body.apps.clone()).await?;
    let deploys = app.blocking(move |app| projects::apply(app, &user, &id, body.apps.as_deref())).await?;
    Ok((StatusCode::ACCEPTED, Json(deploys)))
}

pub async fn discard(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(body): Body<Chosen>) -> Result<Json<View>, ApiError> {
    app.blocking(move |app| projects::discard(app, &user, &id, body.apps.as_deref()).map(Json)).await
}
