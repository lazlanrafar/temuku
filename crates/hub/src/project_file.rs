//! A project as a file for git: its services, settings and references, and the names of its variables and files, never a
//! value. An import goes through the functions of the other routes, so their rules hold here too, and deploys nothing.
use crate::{
    api::{parse_id, ApiError, Body},
    auth::User,
    deploy::{self, Config, Row},
    deploy_api::{change_secrets, change_settings, EnvChange},
    managed, monitor,
    projects::{self, Owner, Project, View},
    projects_api::{add_app, change_vars},
    references::{self, SHARED},
    App, Shared,
};
use axum::{
    extract::{Path, State},
    Extension, Json,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use temuku_proto::deploy::check;

const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectFile {
    temuku: u32,
    name: String,
    /// Without it an import leaves this as it is.
    isolated: Option<bool>,
    #[serde(default)]
    shared: Vec<Var>,
    #[serde(default)]
    services: Vec<Service>,
}

/// The value is there only when it is made of nothing but references.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Var {
    key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Service {
    App(AppFile),
    Postgres(Database),
    Pgvector(Database),
    Redis(Database),
    External(ExternalFile),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AppFile {
    name: String,
    image: String,
    tag: Option<String>,
    #[serde(default)]
    config: Map<String, Value>,
    #[serde(default)]
    env: Vec<Var>,
    #[serde(default)]
    files: Vec<String>,
}

/// A database that Temuku runs. Its config holds only what people may change.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Database {
    name: String,
    #[serde(default)]
    config: Map<String, Value>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExternalFile {
    name: String,
    icon: String,
    container: Option<String>,
    #[serde(default)]
    env: Vec<Var>,
}

impl Service {
    fn about(&self) -> (&str, &'static str) {
        match self {
            Service::App(a) => (&a.name, "app"),
            Service::Postgres(d) => (&d.name, "postgres"),
            Service::Pgvector(d) => (&d.name, "pgvector"),
            Service::Redis(d) => (&d.name, "redis"),
            Service::External(e) => (&e.name, "external"),
        }
    }

    fn config(&self) -> Option<&Map<String, Value>> {
        match self {
            Service::App(a) => Some(&a.config),
            Service::Postgres(d) | Service::Pgvector(d) | Service::Redis(d) => Some(&d.config),
            Service::External(_) => None,
        }
    }
}

fn kind(row: &Row) -> &str {
    row.managed.as_deref().map_or("app", |kind| managed::choice(kind, &row.image))
}

// ---- export

pub async fn get(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<ProjectFile>, ApiError> {
    app.blocking(move |app| {
        let conn = app.conn();
        let project = projects::find(&conn, &user, &id)?;
        let file = export(app, &conn, &project)?;
        deploy::note(&conn, &project.server_id, Some(&project.name), &deploy::actor(&conn, &user)?, "project file read", app.now())?;
        Ok(Json(file))
    })
    .await
}

/// In the order of the names, so that git shows only what is different.
fn export(app: &App, conn: &Connection, project: &Project) -> Result<ProjectFile, ApiError> {
    let vars = |owner: Owner| -> Result<Vec<Var>, ApiError> {
        let env = projects::secrets(app, conn, owner)?.env;
        Ok(env.into_iter().map(|(key, value)| Var { key, value: Some(value).filter(|v| references::only(v)) }).collect())
    };
    let mut services = Vec::new();
    for row in deploy::of_project(conn, &project.id)? {
        let mut config = row.config.fields();
        if row.managed.is_some() {
            config.retain(|key, _| managed::CHANGEABLE.contains(&key.as_str()));
        }
        services.push(match kind(&row) {
            "postgres" => Service::Postgres(Database { name: row.name, config }),
            "pgvector" => Service::Pgvector(Database { name: row.name, config }),
            "redis" => Service::Redis(Database { name: row.name, config }),
            _ => Service::App(AppFile { env: vars(Owner::Service(row.id))?, name: row.name, image: row.image, tag: row.tag, config, files: row.file_paths }),
        });
    }
    for row in projects::externals(conn, app.now(), &project.id)? {
        let (icon, container) = row.linked();
        services.push(Service::External(ExternalFile { env: vars(Owner::Service(row.id))?, name: row.name, icon, container }));
    }
    services.sort_by(|a, b| a.about().0.cmp(b.about().0));
    let isolated = conn.query_row("SELECT isolated FROM projects WHERE id = ?", [&project.id], |r| r.get(0))?;
    Ok(ProjectFile { temuku: VERSION, name: project.name.clone(), isolated: Some(isolated), shared: vars(Owner::Shared(project.id.clone()))?, services })
}

// ---- import

#[derive(Serialize)]
pub struct Imported {
    #[serde(flatten)]
    project: View,
    /// `SERVICE.KEY` and `SERVICE./path` of each variable and file of the file that has no value here.
    missing: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewProject {
    server_id: String,
    file: Value,
}

pub async fn create(State(app): State<Shared>, Extension(user): Extension<User>, Body(body): Body<NewProject>) -> Result<Json<Imported>, ApiError> {
    app.blocking(move |app| {
        let server = parse_id(&body.server_id)?;
        let file = read(body.file)?;
        let name = file.name.clone();
        import_into(app, &user, file, |conn| {
            monitor::server(conn, &server)?;
            let id = projects::create(conn, &server, &name)?;
            deploy::note(conn, &server, Some(&name), &deploy::actor(conn, &user)?, "project added", app.now())?;
            projects::find(conn, &user, &id)
        })
    })
    .await
}

/// The project keeps its name, whatever the file says.
pub async fn import(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(body): Body<Value>) -> Result<Json<Imported>, ApiError> {
    app.blocking(move |app| import_into(app, &user, read(body)?, |conn| projects::find(conn, &user, &id))).await
}

fn read(file: Value) -> Result<ProjectFile, ApiError> {
    if file["temuku"] != VERSION {
        return Err(ApiError::bad("other_version", format!("This hub imports project files with \"temuku\": {VERSION}. Export the project again from a hub of this version, or update this hub.")));
    }
    serde_json::from_value(file).map_err(|e| {
        let why = e.to_string();
        // Only these say names. The others quote what they could not read, which can be a secret in the wrong place.
        let named = ["unknown field", "unknown variant", "missing field"].iter().any(|start| why.starts_with(start));
        ApiError::bad("invalid_file", if named { format!("The project file is not valid: {why}.") } else { "The project file does not have the right form.".into() })
    })
}

/// One transaction: when one service is refused, nothing changes.
fn import_into(app: &App, user: &User, file: ProjectFile, project: impl FnOnce(&Connection) -> Result<Project, ApiError>) -> Result<Json<Imported>, ApiError> {
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    let project = project(&tx)?;
    // MERGE isolated (TEMUKU-096): if let Some(isolated) = file.isolated { projects::set_isolated(&tx, &project, isolated)?; }
    let missing = put(app, &tx, user, &project, &file)?;
    deploy::note(&tx, &project.server_id, Some(&project.name), &deploy::actor(&tx, user)?, "project file imported", app.now())?;
    let mut different: BTreeSet<String> = projects::refresh(app, &tx, &project.id)?.into_iter().collect();
    different.extend(deploy::of_project(&tx, &project.id)?.into_iter().map(|row| row.id));
    tx.commit()?;
    for id in different {
        deploy::publish(app, &conn, &id)?;
    }
    projects::changed_all(app, &conn, &project.server_id, &project.id)?;
    drop(conn);
    Ok(Json(Imported { project: projects::read(app, user, &project.id)?, missing }))
}

fn invalid(message: String) -> ApiError {
    ApiError::bad("invalid_file", message)
}

/// Changes and adds what the file names, and leaves everything else alone. Returns what still needs a value.
fn put(app: &App, conn: &Connection, user: &User, project: &Project, file: &ProjectFile) -> Result<Vec<String>, ApiError> {
    let rows = deploy::of_project(conn, &project.id)?;
    let externals = projects::externals(conn, app.now(), &project.id)?;
    let known: BTreeMap<&str, &str> = rows.iter().map(|r| (r.name.as_str(), kind(r))).chain(externals.iter().map(|e| (e.name.as_str(), "external"))).collect();
    let fields = Config::default().fields();
    let mut seen = HashSet::new();
    for service in &file.services {
        let (name, kind) = service.about();
        if !seen.insert(name) {
            return Err(invalid(format!("The file has two services with the name {}.", deploy::plain(name))));
        }
        if let Some(is) = known.get(name).filter(|is| **is != kind) {
            return Err(ApiError::conflict("other_kind", &format!("{name} is of the kind {is} in this project and {kind} in the file. Rename one of them.")));
        }
        // Also what the other routes take beside the settings, such as a name.
        if let Some(key) = service.config().and_then(|config| config.keys().find(|key| !fields.contains_key(*key))) {
            return Err(invalid(format!("{}: there is no setting {}.", deploy::plain(name), deploy::plain(key))));
        }
    }
    // Before any app gets a new one: two apps may swap a domain.
    for row in &rows {
        let config = file.services.iter().find(|s| s.about() == (row.name.as_str(), "app")).and_then(Service::config);
        if let Some(config) = config {
            if row.config.with(config.clone(), &row.file_paths).map_err(|e| of(&row.name, e))?.domains != row.config.domains {
                deploy::free_domains(conn, &row.id)?;
            }
        }
    }

    let mut missing = Vec::new();
    let by = deploy::actor(conn, user)?;
    let set_vars = |owner: Owner, name: &str, title: &str, vars: &[Var], missing: &mut Vec<String>| {
        let set = wanted(name, vars, &projects::secrets(app, conn, owner.clone())?.env, missing)?;
        change_vars(app, conn, &project.server_id, owner, title, &by, EnvChange { set, remove: Vec::new() }).map(drop)
    };
    set_vars(Owner::Shared(project.id.clone()), SHARED, &project.name, &file.shared, &mut missing).map_err(|e| of(SHARED, e))?;
    for service in &file.services {
        let name = service.about().0;
        let row = rows.iter().find(|r| r.name == name);
        match service {
            Service::App(a) => put_app(app, conn, user, project, row, a, &mut missing),
            Service::Postgres(d) | Service::Pgvector(d) | Service::Redis(d) => put_database(app, conn, user, project, row, service.about().1, d),
            Service::External(e) => (|| {
                let link = (e.icon.clone(), e.container.clone());
                let title = format!("{}/{name}", project.name);
                let note = |what: &str| deploy::note(conn, &project.server_id, Some(&title), &by, what, app.now());
                let old = externals.iter().find(|row| row.name == name);
                let id = match old {
                    Some(row) => row.id.clone(),
                    None => projects::add_service(conn, &project.id, name, 0, 0)?,
                };
                if old.is_none_or(|row| row.linked() != link) {
                    projects::set_external(conn, &project.server_id, &id, &link.0, link.1.as_deref())?;
                    note(if old.is_some() { "settings changed" } else { "external service added" })?;
                }
                set_vars(Owner::Service(id), name, &title, &e.env, &mut missing)
            })(),
        }
        .map_err(|e| of(name, e))?;
    }
    Ok(missing)
}

/// Says which service was refused.
fn of(name: &str, mut e: ApiError) -> ApiError {
    e.message = format!("{}: {}", deploy::plain(name), e.message);
    e
}

fn added(conn: &Connection, id: &str) -> Result<Row, ApiError> {
    deploy::by_id(conn, id)?.ok_or_else(|| ApiError::internal("project file", "the new service is gone"))
}

fn put_app(app: &App, conn: &Connection, user: &User, project: &Project, row: Option<&Row>, file: &AppFile, missing: &mut Vec<String>) -> Result<(), ApiError> {
    let mut body = file.config.clone();
    body.insert("image".into(), file.image.clone().into());
    body.extend(file.tag.clone().map(|tag| ("tag".to_string(), tag.into())));
    let id = match row {
        Some(row) => {
            // A volume that the file does not name stays where it is.
            if let (Some(Value::Array(new)), Some(Value::Array(old))) = (body.get_mut("volumes"), row.config.fields().remove("volumes")) {
                let kept: Vec<Value> = old.into_iter().filter(|v| !new.iter().any(|n| n["name"] == v["name"])).collect();
                new.extend(kept);
            }
            change_settings(app, conn, user, row, body)?;
            row.id.clone()
        }
        None => {
            body.insert("name".into(), file.name.clone().into());
            add_app(app, conn, user, project, body)?
        }
    };
    let row = added(conn, &id)?;
    let set = wanted(&file.name, &file.env, &projects::secrets(app, conn, Owner::Service(id))?.env, missing)?;
    change_secrets(app, conn, user, &row, "env", set, &[])?;
    for path in &file.files {
        if !check::mount(path) {
            return Err(ApiError::bad("invalid_files", format!("{} is no path of a file. Use one like /etc/app/config.yml.", deploy::plain(path))));
        }
        if !row.file_paths.contains(path) {
            missing.push(format!("{}.{path}", file.name));
        }
    }
    Ok(())
}

/// A new one gets a password of its own.
fn put_database(app: &App, conn: &Connection, user: &User, project: &Project, row: Option<&Row>, kind: &str, file: &Database) -> Result<(), ApiError> {
    let new = match row {
        Some(_) => None,
        None => {
            let body = Map::from_iter([("name".to_string(), file.name.clone().into()), ("managed".into(), kind.into())]);
            Some(added(conn, &add_app(app, conn, user, project, body)?)?)
        }
    };
    row.or(new.as_ref()).map_or(Ok(()), |row| change_settings(app, conn, user, row, file.config.clone()).map(drop))
}

/// The variables that the file changes. One without a value here goes to `missing`.
fn wanted(name: &str, vars: &[Var], now: &BTreeMap<String, String>, missing: &mut Vec<String>) -> Result<BTreeMap<String, String>, ApiError> {
    let mut set = BTreeMap::new();
    for var in vars {
        let key = deploy::plain(&var.key);
        if !check::env_key(&var.key) {
            return Err(ApiError::bad("invalid_env", format!("{key} is no name of a variable. Use letters, digits and underscores.")));
        }
        match &var.value {
            // Never quoted: it can be a secret.
            Some(value) if !references::only(value) => {
                return Err(ApiError::bad("value_in_file", format!("The value of {key} is more than references like ${{db.DATABASE_URL}}. Leave the value out of the file and set it in the web app.")));
            }
            Some(value) if now.get(&var.key) != Some(value) => drop(set.insert(var.key.clone(), value.clone())),
            None if !now.contains_key(&var.key) => missing.push(format!("{name}.{key}")),
            _ => {}
        }
    }
    Ok(set)
}
