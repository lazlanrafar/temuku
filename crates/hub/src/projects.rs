//! Projects: services of one server that use each other's variables. This holds their variables, works out what waits to be
//! applied, and reads projects for the canvas. The routes are in projects_api.rs.
use crate::{
    api::ApiError,
    auth::User,
    connections,
    deploy::{self, Config, Deploy, DeployApp, Row},
    deployer, live, monitor,
    references::{self, Scope, Used, Vars, SHARED},
    tenants::{self, Foreign},
    vault, App,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use temuku_proto::{deploy::{check, Network}, Report};

const MAX_PROJECTS: i64 = 50;
const MAX_SERVICES: i64 = 50;
/// Env and files of one service together, as JSON. A deploy has to fit into one message to the deployer.
const MAX_SECRETS: usize = 512 * 1024;
const ICONS: [&str; 5] = ["postgres", "redis", "mysql", "mongodb", "other"];

// ---- projects

pub struct Project {
    pub id: String,
    pub server_id: String,
    pub name: String,
    /// Its services can be used by the other projects of its server.
    pub shared: bool,
    /// Its apps have a Docker network of their own.
    pub isolated: bool,
    env_keys: Vec<String>,
    refs: Vec<Used>,
}

/// The one way to a project for every route. One on a server the user may not see answers like one that does not exist.
pub fn find(conn: &Connection, user: &User, id: &str) -> Result<Project, ApiError> {
    let missing = || ApiError::not_found("This project does not exist. It may have been deleted.");
    list(conn, user.viewer(), Some(id))?.pop().ok_or_else(missing)
}

fn list(conn: &Connection, viewer: Option<&str>, id: Option<&str>) -> rusqlite::Result<Vec<Project>> {
    conn.prepare_cached(
        "SELECT id, server_id, name, shared, env_keys, refs, isolated FROM projects
         WHERE (?1 IS NULL OR server_id IN (SELECT server_id FROM visible WHERE user_id = ?1)) AND (?2 IS NULL OR id = ?2) ORDER BY name, rowid",
    )?
    .query_map([viewer, id], |r| {
        Ok(Project { id: r.get(0)?, server_id: r.get(1)?, name: r.get(2)?, shared: r.get(3)?, env_keys: deploy::parsed(r, 4)?, refs: deploy::parsed(r, 5)?, isolated: r.get(6)? })
    })?
    .collect()
}

/// Short, because it is a part of the name of every app on the server.
fn check_title(name: &str) -> Result<(), ApiError> {
    match check::name(name) && name.len() <= 20 {
        true => Ok(()),
        false => Err(ApiError::bad("invalid_name", "Use 1 to 20 lowercase letters, digits and inner dashes, like shop.")),
    }
}

fn title_taken(e: rusqlite::Error) -> ApiError {
    match deploy::taken(&e) {
        true => ApiError::conflict("name_taken", "A project with this name already exists on this server."),
        false => e.into(),
    }
}

pub fn create(conn: &Connection, server: &str, name: &str) -> Result<String, ApiError> {
    check_title(name)?;
    deploy::need_deployer(conn, server)?;
    let count: i64 = conn.query_row("SELECT count(*) FROM projects WHERE server_id = ?", [server], |r| r.get(0))?;
    if count >= MAX_PROJECTS {
        return Err(ApiError::conflict("too_many_projects", "A server can have at most 50 projects."));
    }
    conn.prepare_cached("INSERT INTO projects (server_id, name, isolated) VALUES (?, ?, 1) RETURNING id")?.query_row(params![server, name], |r| r.get(0)).map_err(title_taken)
}

/// A shared project takes its name along into the references of the other projects.
pub fn set_title(app: &App, conn: &Connection, project: &Project, name: &str) -> Result<(), ApiError> {
    check_title(name)?;
    conn.execute("UPDATE projects SET name = ? WHERE id = ?", params![name, project.id]).map_err(title_taken)?;
    if project.shared {
        let old = format!("{}.", project.name);
        rewrite(app, conn, &project.server_id, None, |_, service| service.strip_prefix(&old).map(|service| format!("{name}.{service}")))?;
    }
    Ok(())
}

/// Lets the other projects of the server use the services of this one, or no longer while one does.
pub fn set_shared(conn: &Connection, project: &Project, shared: bool) -> Result<(), ApiError> {
    if !shared {
        check_unshared(conn, project)?;
    }
    conn.execute("UPDATE projects SET shared = ? WHERE id = ?", params![shared, project.id])?;
    Ok(())
}

/// The network that a deploy of an app gets now. None while its project is not isolated. Its guests are also those that were
/// never deployed: the deployer lets them join once they are.
pub fn network(conn: &Connection, row: &Row) -> rusqlite::Result<Option<Network>> {
    let (shared, isolated): (bool, bool) = conn.prepare_cached("SELECT shared, isolated FROM projects WHERE id = ?")?.query_row([&row.project_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    if !isolated {
        return Ok(None);
    }
    let guests = conn
        .prepare_cached(
            "SELECT a.slug FROM deploy_apps a JOIN services s ON s.id = a.id JOIN projects p ON p.id = s.project_id
             WHERE a.server_id = ?1 AND a.id <> ?2 AND (p.id = ?3 OR p.shared) ORDER BY a.slug",
        )?
        .query_map([&row.server_id, &row.id, &row.project_id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(Some(Network { name: row.project_id.clone(), shared, guests }))
}

/// Takes effect with the next deploy of each app, so a running project moves over one app at a time.
pub fn set_isolated(conn: &Connection, project: &str, isolated: bool) -> rusqlite::Result<()> {
    conn.execute("UPDATE projects SET isolated = ? WHERE id = ?", params![isolated, project]).map(drop)
}

pub fn delete(conn: &Connection, project: &Project) -> Result<(), ApiError> {
    if conn.prepare_cached("SELECT 1 FROM deploy_apps a JOIN services s ON s.id = a.id WHERE s.project_id = ?")?.exists([&project.id])? {
        return Err(ApiError::conflict("has_apps", "Delete the apps of this project first."));
    }
    check_unshared(conn, project)?;
    conn.execute("DELETE FROM projects WHERE id = ?", [&project.id])?;
    // Its Redis numbers are free again. Its Postgres databases stay, left over until an admin drops them.
    conn.execute("DELETE FROM tenants WHERE project_id IS NULL AND redis IS NOT NULL", [])?;
    Ok(())
}

fn check_unshared(conn: &Connection, project: &Project) -> Result<(), ApiError> {
    if !project.shared {
        return Ok(());
    }
    let users: Vec<String> = holders(conn, &project.server_id)?
        .into_iter()
        .filter(|h| h.project != project.id && h.refs.iter().any(|u| of_project(&u.service) == Some(&project.name)))
        .map(|h| h.title())
        .collect();
    match users.is_empty() {
        true => Ok(()),
        false => Err(ApiError::conflict("in_use", &format!("These use the services of {}: {}. Change them first.", project.name, users.join(", ")))),
    }
}

/// Says that a project is not what a browser has. Call it after the change is committed.
pub fn changed(app: &App, server: &str, project: &str) {
    let json = event(server, project);
    // An error only means that no browser is listening.
    let _ = app.events.send(live::Event::Project { id: server.into(), json: json.into() });
}

/// `changed` for a project and for those that use it: their canvas shows its services.
pub fn changed_all(app: &App, conn: &Connection, server: &str, project: &str) -> Result<(), ApiError> {
    changed(app, server, project);
    for other in users(conn, project)? {
        changed(app, server, &other);
    }
    Ok(())
}

fn event(server: &str, project: &str) -> String {
    json!({ "server_id": server, "project_id": project }).to_string()
}

/// One for every project the viewer may see, for a browser that missed events.
pub fn events(conn: &Connection, viewer: Option<&str>) -> rusqlite::Result<Vec<String>> {
    Ok(list(conn, viewer, None)?.iter().map(|p| event(&p.server_id, &p.id)).collect())
}

// ---- services

/// Apps and external services share their names and ids.
pub fn add_service(conn: &Connection, project: &str, name: &str, x: i64, y: i64) -> Result<String, ApiError> {
    check_service(name)?;
    check_place(x, y)?;
    let count: i64 = conn.query_row("SELECT count(*) FROM services WHERE project_id = ?", [project], |r| r.get(0))?;
    if count >= MAX_SERVICES {
        return Err(ApiError::conflict("too_many_services", "A project can have at most 50 services."));
    }
    conn.prepare_cached("INSERT INTO services (project_id, name, x, y) VALUES (?, ?, ?, ?) RETURNING id")?.query_row(params![project, name, x, y], |r| r.get(0)).map_err(service_taken)
}

fn check_service(name: &str) -> Result<(), ApiError> {
    if name == SHARED {
        return Err(ApiError::bad("invalid_name", "The name shared stands for the variables of the project. Choose another one."));
    }
    match check::name(name) {
        true => Ok(()),
        false => Err(ApiError::bad("invalid_name", "Use 1 to 40 lowercase letters, digits and inner dashes, like shop-api.")),
    }
}

fn service_taken(e: rusqlite::Error) -> ApiError {
    match deploy::taken(&e) {
        true => ApiError::conflict("name_taken", "A service with this name already exists in this project."),
        false => e.into(),
    }
}

fn check_place(x: i64, y: i64) -> Result<(), ApiError> {
    match [x, y].iter().all(|n| (-20_000..=20_000).contains(n)) {
        true => Ok(()),
        false => Err(ApiError::bad("invalid_place", "Use whole numbers from -20000 to 20000 for x and y.")),
    }
}

pub fn place(conn: &Connection, project: &str, id: &str, x: i64, y: i64) -> Result<(), ApiError> {
    check_place(x, y)?;
    match conn.prepare_cached("UPDATE services SET x = ?, y = ? WHERE id = ? AND project_id = ?")?.execute(params![x, y, id, project])? {
        0 => Err(ApiError::not_found("One of these services is not in this project.")),
        _ => Ok(()),
    }
}

/// Gives a service another name and writes it into every reference, in other projects too while its own is shared.
pub fn rename(app: &App, conn: &Connection, project: &str, id: &str, from: &str, to: &str) -> Result<(), ApiError> {
    check_service(to)?;
    conn.execute("UPDATE services SET name = ? WHERE id = ?", params![to, id]).map_err(service_taken)?;
    let (server, title, shared) = about(conn, project)?;
    let (old, new) = (format!("{title}.{from}"), format!("{title}.{to}"));
    rewrite(app, conn, &server, (!shared).then_some(project), |of, service| match () {
        _ if of == project && service == from => Some(to.into()),
        _ if shared && service == old => Some(new.clone()),
        _ => None,
    })
}

/// Writes other names into the references of a server, or of one project, also into those of earlier deploys: going back
/// to one of them must find the service under its new name. `new` gets the project of a text and a service as written there.
fn rewrite(app: &App, conn: &Connection, server: &str, only: Option<&str>, new: impl Fn(&str, &str) -> Option<String>) -> Result<(), ApiError> {
    let renamed = |project: &str, env: &mut BTreeMap<String, String>| {
        let mut other = false;
        for text in env.values_mut() {
            let renamed = references::rename(text, |service| new(project, service));
            other |= renamed != *text;
            *text = renamed;
        }
        other
    };
    for h in holders(conn, server)? {
        if only.is_none_or(|p| p == h.project) && h.refs.iter().any(|u| new(&h.project, &u.service).is_some()) {
            let mut secrets = secrets(app, conn, h.owner.clone())?;
            renamed(&h.project, &mut secrets.env);
            set_secrets(app, conn, h.owner, &secrets)?;
        }
    }
    let deploys: Vec<(String, String)> = conn
        .prepare_cached(
            "SELECT d.id, s.project_id FROM deploys d JOIN services s ON s.id = d.app_id JOIN projects p ON p.id = s.project_id
             WHERE p.server_id = ?1 AND (?2 IS NULL OR p.id = ?2) AND d.spec IS NOT NULL",
        )?
        .query_map(params![server, only], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (id, project) in deploys {
        if let Some(mut stored) = deploy::stored(app, conn, &id)? {
            if renamed(&project, &mut stored.source.env) {
                deploy::store(app, conn, &id, &stored)?;
            }
        }
    }
    Ok(())
}

/// The server, the name and whether it is shared.
fn about(conn: &Connection, project: &str) -> rusqlite::Result<(String, String, bool)> {
    conn.prepare_cached("SELECT server_id, name, shared FROM projects WHERE id = ?")?.query_row([&project], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
}

/// The project that a reference names, when it is one of another project.
fn of_project(service: &str) -> Option<&str> {
    service.split_once('.').map(|(project, _)| project)
}

/// Something that holds variables on a server: the shared variables of a project or a service, with the references in them.
struct Holder {
    project: String,
    project_name: String,
    shared: bool,
    owner: Owner,
    name: String,
    refs: Vec<Used>,
}

impl Holder {
    /// How messages name it outside its project.
    fn title(&self) -> String {
        format!("{}/{}", self.project_name, self.name)
    }
}

/// At most 50 projects with 50 services each. Reads no secret.
fn holders(conn: &Connection, server: &str) -> rusqlite::Result<Vec<Holder>> {
    conn.prepare_cached(
        "SELECT p.id, p.name, p.shared, NULL, 'shared', p.refs FROM projects p WHERE p.server_id = ?1
         UNION ALL SELECT p.id, p.name, p.shared, s.id, s.name, s.refs FROM services s JOIN projects p ON p.id = s.project_id WHERE p.server_id = ?1",
    )?
    .query_map([&server], |r| {
        let (project, id): (String, Option<String>) = (r.get(0)?, r.get(3)?);
        let owner = match id { None => Owner::Shared(project.clone()), Some(id) => Owner::Service(id) };
        Ok(Holder { project, project_name: r.get(1)?, shared: r.get(2)?, owner, name: r.get(4)?, refs: deploy::parsed(r, 5)? })
    })?
    .collect()
}

/// The other projects of the server that use a shared project, also through another shared one.
pub fn users(conn: &Connection, project: &str) -> rusqlite::Result<Vec<String>> {
    let (server, name, shared) = about(conn, project)?;
    if !shared {
        return Ok(Vec::new());
    }
    let all = holders(conn, &server)?;
    let mut found = vec![(project, name, shared)];
    let mut at = 0;
    while let Some((_, name, shared)) = found.get(at).cloned() {
        at += 1;
        if !shared {
            continue;
        }
        for h in &all {
            if !found.iter().any(|(id, _, _)| *id == h.project) && h.refs.iter().any(|u| of_project(&u.service) == Some(&name)) {
                found.push((&h.project, h.project_name.clone(), h.shared));
            }
        }
    }
    Ok(found.into_iter().skip(1).map(|(id, _, _)| id.to_string()).collect())
}

/// Refuses when others use the variables of this service: in its project, and in the others while it is shared.
pub fn check_unused(conn: &Connection, project: &str, id: &str, name: &str) -> Result<(), ApiError> {
    let (server, title, shared) = about(conn, project)?;
    let cross = format!("{title}.{name}");
    let mut users = Vec::new();
    for h in holders(conn, &server)? {
        let own = h.project == project;
        // An app may always go when only it uses itself.
        if matches!(&h.owner, Owner::Service(other) if other == id) || !h.refs.iter().any(|u| (own && u.service == name) || (shared && u.service == cross)) {
            continue;
        }
        users.push(if own { h.name } else { h.title() });
    }
    match users.is_empty() {
        true => Ok(()),
        false => Err(ApiError::conflict("in_use", &format!("These use the variables of {name}: {}. Change them first.", users.join(", ")))),
    }
}

// ---- variables

#[derive(Clone)]
pub enum Owner {
    Shared(String),
    Service(String),
}

impl Owner {
    fn row(&self) -> (&'static str, &str) {
        match self {
            Owner::Shared(id) => ("projects", id),
            Owner::Service(id) => ("services", id),
        }
    }
}

/// The place of sealed variables names the old number of a row from before the ids were CUID2s.
fn secrets_place(conn: &Connection, table: &str, id: &str) -> rusqlite::Result<String> {
    let sealed_as: Option<String> = conn.prepare_cached(&format!("SELECT coalesce(CAST(old_id AS TEXT), id) FROM {table} WHERE id = ?"))?.query_row([id], |r| r.get(0)).optional()?;
    Ok(format!("{table}/{}/secrets", sealed_as.as_deref().unwrap_or(id)))
}

#[derive(Default, Serialize, Deserialize)]
pub struct Secrets {
    pub env: BTreeMap<String, String>,
    pub files: BTreeMap<String, String>,
}

pub fn secrets(app: &App, conn: &Connection, owner: Owner) -> Result<Secrets, ApiError> {
    let (table, id) = owner.row();
    let sealed: Option<Vec<u8>> = conn.prepare_cached(&format!("SELECT secrets FROM {table} WHERE id = ?"))?.query_row([&id], |r| r.get(0))?;
    let Some(sealed) = sealed else { return Ok(Secrets::default()) };
    let plain = vault::open(app, conn, &secrets_place(conn, table, id)?, &sealed)?;
    // The error of serde would quote a value.
    serde_json::from_slice(&plain).map_err(|_| ApiError::internal("stored env", "not readable"))
}

pub fn set_secrets(app: &App, conn: &Connection, owner: Owner, secrets: &Secrets) -> Result<(), ApiError> {
    if secrets.env.len() > 300 || !secrets.env.iter().all(|(k, v)| check::env_key(k) && !v.contains('\0')) {
        return Err(ApiError::bad("invalid_env", "Use at most 300 env names of letters, digits and underscores, and values without a zero byte."));
    }
    let plain = monitor::to_json(secrets)?;
    if plain.len() > MAX_SECRETS {
        return Err(ApiError::too_large("Env and files of one service may have at most 512 KB together."));
    }
    let (table, id) = owner.row();
    let sealed = vault::seal(app, conn, &secrets_place(conn, table, id)?, plain.as_bytes())?;
    let keys: Vec<&String> = secrets.env.keys().collect();
    conn.execute(
        &format!("UPDATE {table} SET secrets = ?, env_keys = ?, refs = ? WHERE id = ?"),
        params![sealed, monitor::to_json(&keys)?, monitor::to_json(&references::used(&secrets.env))?, id],
    )?;
    Ok(())
}

/// Changes some values and says which, or None when there was nothing to do.
pub fn edit(kind: &str, values: &mut BTreeMap<String, String>, set: BTreeMap<String, String>, remove: &[String]) -> Option<String> {
    let removed: Vec<&str> = remove.iter().filter(|key| values.remove(*key).is_some()).map(String::as_str).collect();
    let added = set.keys().cloned().collect::<Vec<_>>().join(", ");
    values.extend(set);
    let part = |verb: &str, keys: String| (!keys.is_empty()).then(|| format!("{verb} {keys}"));
    let parts: Vec<String> = [part("set", added), part("removed", removed.join(", "))].into_iter().flatten().collect();
    (!parts.is_empty()).then(|| format!("{kind} changed: {}", parts.join("; ")))
}

// ---- references as a browser gets them

#[derive(Serialize)]
pub struct Ref {
    key: String,
    service: String,
    service_id: Option<String>,
    target: String,
    broken: bool,
    alone: bool,
}

/// What can be referenced in a project: the id and the variables of each service by name, with those of the shared projects
/// of its server as `project.service`. Needs no key.
pub struct Names {
    /// The id is empty for the shared variables of a project.
    all: HashMap<String, (String, HashSet<String>)>,
    linked: HashMap<String, Linked>,
    /// The rowid of each service: lists of them are in the order in which they were made.
    made: HashMap<String, i64>,
}

/// A service of a shared project, as the canvas of a project that uses it shows it.
#[derive(Clone, Serialize)]
pub struct Linked {
    id: String,
    name: String,
    icon: String,
    project_id: String,
    project: String,
}

pub fn names(conn: &Connection, project: &str) -> rusqlite::Result<Names> {
    let mut names = Names { all: HashMap::new(), linked: HashMap::new(), made: HashMap::new() };
    let mut rows = conn.prepare_cached(
        "SELECT s.name, s.id, s.env_keys, a.slug, a.config, NULL, NULL, NULL, a.managed, s.rowid FROM services s LEFT JOIN deploy_apps a ON a.id = s.id WHERE s.project_id = ?1
         UNION ALL
         SELECT s.name, s.id, s.env_keys, a.slug, a.config, p.id, p.name, coalesce(e.icon, a.managed, 'app'), a.managed, s.rowid
           FROM projects o JOIN projects p ON p.server_id = o.server_id AND p.shared JOIN services s ON s.project_id = p.id
           LEFT JOIN deploy_apps a ON a.id = s.id LEFT JOIN externals e ON e.id = s.id WHERE o.id = ?1",
    )?;
    let mut rows = rows.query([&project])?;
    while let Some(r) = rows.next()? {
        let (name, id): (String, String) = (r.get(0)?, r.get(1)?);
        names.made.insert(id.clone(), r.get(9)?);
        let mut keys: HashSet<String> = deploy::parsed(r, 2)?;
        let other = r.get::<_, Option<String>>(5)?;
        if let Some(slug) = r.get::<_, Option<String>>(3)? {
            let tenant = other.as_deref().is_some_and(|other| other != project);
            keys.extend(deploy::parsed::<Config>(r, 4)?.offers(&slug, &name, r.get::<_, Option<String>>(8)?.as_deref(), tenant).into_keys());
        }
        let Some(other) = other else {
            names.all.insert(name, (id, keys));
            continue;
        };
        let title: String = r.get(6)?;
        if other != project {
            let linked = Linked { id: id.clone(), name: name.clone(), icon: r.get(7)?, project_id: other, project: title.clone() };
            names.linked.insert(id.clone(), linked);
        }
        names.all.insert(format!("{title}.{name}"), (id, keys));
    }
    let mut shared = conn.prepare_cached("SELECT p.id, p.name, p.shared, p.env_keys FROM projects o JOIN projects p ON p.server_id = o.server_id AND (p.id = o.id OR p.shared) WHERE o.id = ?")?;
    for row in shared.query_map([&project], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?, deploy::parsed::<HashSet<String>>(r, 3)?)))? {
        let (id, title, shared, keys) = row?;
        if shared {
            names.all.insert(format!("{title}.{SHARED}"), (String::new(), keys.clone()));
        }
        if id == project {
            names.all.insert(SHARED.into(), (String::new(), keys));
        }
    }
    Ok(names)
}

impl Names {
    pub fn refs(&self, used: &[Used]) -> Vec<Ref> {
        used.iter()
            .map(|u| {
                let found = self.all.get(&u.service).filter(|(_, keys)| keys.contains(&u.target));
                Ref {
                    key: u.key.clone(),
                    service: u.service.clone(),
                    service_id: found.filter(|(id, _)| !id.is_empty()).map(|(id, _)| id.clone()),
                    target: u.target.clone(),
                    broken: found.is_none(),
                    alone: u.alone,
                }
            })
            .collect()
    }

    /// The other services that a service uses. A line stays while only the variable is missing.
    pub fn uses(&self, own: &str, used: &[Used]) -> Vec<String> {
        let ids: BTreeSet<&String> = used.iter().filter_map(|u| self.all.get(&u.service)).map(|(id, _)| id).filter(|id| !id.is_empty() && *id != own).collect();
        self.in_order(ids)
    }

    fn in_order(&self, ids: BTreeSet<&String>) -> Vec<String> {
        let mut ids: Vec<String> = ids.into_iter().cloned().collect();
        ids.sort_by_key(|id| self.made.get(id).copied());
        ids
    }

    /// The services of other projects among these ids.
    fn linked<'a>(&self, ids: impl Iterator<Item = &'a String>) -> Vec<Linked> {
        self.in_order(ids.collect()).iter().filter_map(|id| self.linked.get(id).cloned()).collect()
    }
}

// ---- what waits

/// A project with its values. Only for making a deploy and for working out what changed.
pub struct Loaded {
    pub project: String,
    pub scope: Scope,
    pub files: HashMap<String, BTreeMap<String, String>>,
    /// The databases that Temuku runs in other projects, by their name in the scope: `project.service`.
    pub foreign: HashMap<String, Foreign>,
}

/// The project that uses them is known here, so what it gets of a shared project depends on it.
pub fn load(app: &App, conn: &Connection, project: &str) -> Result<Loaded, ApiError> {
    let mut loaded = Loaded { project: project.into(), scope: Scope::new(), files: HashMap::new(), foreign: HashMap::new() };
    let mut wanted = add(app, conn, &mut loaded, project, None)?;
    if wanted.is_empty() {
        return Ok(loaded);
    }
    // Only the shared projects of the same server, and only those that are named, also by one of them.
    let shared: HashMap<String, String> = conn
        .prepare_cached("SELECT p.name, p.id FROM projects o JOIN projects p ON p.server_id = o.server_id AND p.shared WHERE o.id = ?")?
        .query_map([&project], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut done = HashSet::new();
    while let Some(name) = wanted.pop() {
        if let Some(id) = shared.get(&name).filter(|_| done.insert(name.clone())) {
            wanted.extend(add(app, conn, &mut loaded, id, Some(&name))?);
        }
    }
    Ok(loaded)
}

/// Puts the variables of a project into a scope, those of another one as `project.service`. Returns the projects they name.
/// A database that Temuku runs in another project shows that project its own database and role, or its Redis number,
/// never the superuser.
fn add(app: &App, conn: &Connection, loaded: &mut Loaded, project: &str, other: Option<&str>) -> Result<Vec<String>, ApiError> {
    type Service = (String, String, Option<String>, Option<Config>, Option<String>);
    let services: Vec<Service> = conn
        .prepare_cached("SELECT s.id, s.name, a.slug, a.config, a.managed FROM services s LEFT JOIN deploy_apps a ON a.id = s.id WHERE s.project_id = ?")?
        .query_map([&project], |r| {
            let slug: Option<String> = r.get(2)?;
            let config = slug.is_some().then(|| deploy::parsed(r, 3)).transpose()?;
            Ok((r.get(0)?, r.get(1)?, slug, config, r.get(4)?))
        })?
        .collect::<Result<_, _>>()?;
    let consumer = (project != loaded.project).then(|| loaded.project.clone());
    let mut named = Vec::new();
    let mut put = |name: &str, vars: Vars| {
        named.extend(references::used(&vars.env).iter().filter_map(|u| of_project(&u.service)).map(String::from));
        loaded.scope.insert(other.map_or_else(|| name.into(), |other| format!("{other}.{name}")), vars);
    };
    put(SHARED, Vars { env: secrets(app, conn, Owner::Shared(project.into()))?.env, ..Default::default() });
    let mut files = Vec::new();
    let mut foreign = Vec::new();
    for (id, name, slug, config, managed) in services {
        let mut secrets = secrets(app, conn, Owner::Service(id.clone()))?;
        let offers = slug.zip(config).map(|(slug, config)| config.offers(&slug, &name, managed.as_deref(), consumer.is_some())).unwrap_or_default();
        if let (Some(consumer), Some(kind), Some(other)) = (&consumer, managed.as_deref(), other) {
            let (env, found) = tenants::env(app, conn, &id, kind, consumer, &secrets.env)?;
            secrets.env = env;
            foreign.push((format!("{other}.{name}"), found));
        }
        put(&name, Vars { env: secrets.env, offers });
        files.push((id, secrets.files));
    }
    loaded.foreign.extend(foreign);
    // Files hold no references, so only those of the project itself are needed.
    if other.is_none() {
        loaded.files.extend(files);
    }
    Ok(named)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub what: String,
    pub how: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

impl Change {
    /// Added, changed or removed, depending on which side is there.
    pub fn new(what: String, before: Option<String>, after: Option<String>, was: bool, is: bool) -> Change {
        let how = match (was, is) {
            (false, _) => "added",
            (_, false) => "removed",
            _ => "changed",
        };
        Change { what, how: how.into(), before, after }
    }
}

/// What the next deploy of an app changes. Names every value that is different and shows none.
fn changes(app: &App, conn: &Connection, row: &Row, loaded: &Loaded) -> Result<Vec<Change>, ApiError> {
    let Some(current) = &row.current_id else { return Ok(vec![Change::new("new".into(), None, None, false, true)]) };
    // Only a deploy that nobody can go back to has no config any more.
    let Some(old) = deploy::stored(app, conn, current)? else { return Ok(Vec::new()) };
    let mut all = settings((Some(&old.source.image), Some(&old.source.tag), &old.source.config), (Some(&row.image), row.tag.as_deref(), &row.config));

    // Who joins it is left out: that changes with every new app.
    let on = |network: &Option<Network>| match network {
        None => "shared by all projects",
        Some(n) if n.shared => "its own, joins every project",
        Some(_) => "its own",
    };
    let (before, after) = (on(&old.spec.network), on(&network(conn, row)?));
    if before != after {
        all.push(Change::new("network".into(), Some(before.into()), Some(after.into()), true, true));
    }

    let empty = BTreeMap::new();
    let env = loaded.scope.get(&row.name).map_or(&empty, |vars| &vars.env);
    let resolved = references::resolve(&loaded.scope, &row.name);
    let keys: BTreeSet<&String> = env.keys().chain(old.source.env.keys()).collect();
    for key in keys {
        let (before, after) = (old.source.env.get(key), env.get(key));
        // The same text can stand for another value by now, or for none.
        let value = resolved.get(key).and_then(|r| r.as_ref().ok());
        if before != after || value != old.spec.env.get(key) {
            let text = |text: Option<&String>| text.and_then(|t| references::alone(t)).map(String::from);
            all.push(Change::new(format!("env:{key}"), text(before), text(after), before.is_some(), after.is_some()));
        }
    }
    let files = loaded.files.get(&row.id).unwrap_or(&empty);
    let paths: BTreeSet<&String> = files.keys().chain(old.source.files.keys()).collect();
    for path in paths {
        let (before, after) = (old.source.files.get(path), files.get(path));
        if before != after {
            all.push(Change::new(format!("file:{path}"), None, None, before.is_some(), after.is_some()));
        }
    }
    Ok(all)
}

/// The settings that are different between two times. Each is an image, a tag and the rest.
pub fn settings(before: (Option<&str>, Option<&str>, &Config), after: (Option<&str>, Option<&str>, &Config)) -> Vec<Change> {
    let text = |text: Option<&str>| text.map(String::from);
    let mut pairs = vec![("image".to_string(), text(before.0), text(after.0)), ("tag".to_string(), text(before.1), text(after.1))];
    let old = before.2.fields();
    pairs.extend(after.2.fields().into_iter().map(|(key, value)| { let was = shown(&old[&key]); (key, was, shown(&value)) }));
    pairs
        .into_iter()
        .filter(|(_, before, after)| before != after)
        .map(|(what, before, after)| { let (was, is) = (before.is_some(), after.is_some()); Change::new(what, before, after, was, is) })
        .collect()
}

/// A setting as text. None when it is not set.
fn shown(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        Value::Array(list) if list.is_empty() => None,
        Value::Array(list) => Some(list.iter().filter_map(shown).collect::<Vec<_>>().join(", ")),
        Value::Object(volume) => Some(volume.values().filter_map(shown).collect::<Vec<_>>().join(":")),
        other => Some(other.to_string()),
    }
}

/// Works out again what waits in a project and in those that use it, and returns the apps for which that is different now.
/// Call it in the transaction of every change that can have an effect on a deploy.
pub fn refresh(app: &App, conn: &Connection, project: &str) -> Result<Vec<String>, ApiError> {
    let mut different = refresh_project(app, conn, project)?;
    for other in users(conn, project)? {
        different.extend(refresh_project(app, conn, &other)?);
    }
    Ok(different)
}

fn refresh_project(app: &App, conn: &Connection, project: &str) -> Result<Vec<String>, ApiError> {
    let rows = deploy::of_project(conn, project)?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let loaded = load(app, conn, project)?;
    let mut different = Vec::new();
    for row in rows {
        if refresh_app(app, conn, &row, &loaded)? {
            different.push(row.id);
        }
    }
    Ok(different)
}

pub fn refresh_app(app: &App, conn: &Connection, row: &Row, loaded: &Loaded) -> Result<bool, ApiError> {
    let changes = changes(app, conn, row, loaded)?;
    if changes == row.changes {
        return Ok(false);
    }
    conn.prepare_cached("UPDATE deploy_apps SET changes = ? WHERE id = ?")?.execute(params![monitor::to_json(&changes)?, row.id])?;
    Ok(true)
}

/// The named apps, which must all be in this project, or the ones with something that waits.
pub fn chosen(conn: &Connection, project: &Project, apps: Option<&[String]>) -> Result<Vec<Row>, ApiError> {
    let rows = deploy::of_project(conn, &project.id)?;
    let Some(ids) = apps else { return Ok(rows.into_iter().filter(Row::pending).collect()) };
    if let Some(id) = ids.iter().find(|id| !rows.iter().any(|row| row.id == **id)) {
        return Err(ApiError::not_found(&format!("There is no app {} in this project.", deploy::plain(id))));
    }
    Ok(rows.into_iter().filter(|row| ids.contains(&row.id)).collect())
}

/// Deploys what waits. One transaction: when one app is refused, none is started.
pub fn apply(app: &App, user: &User, id: &str, apps: Option<&[String]>) -> Result<Vec<Deploy>, ApiError> {
    if !user.admin {
        return Err(ApiError::admin_only());
    }
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    let project = find(&tx, user, id)?;
    let asker = deploy::Asker::of(&tx, user)?;
    let mut jobs = Vec::new();
    let rows = chosen(&tx, &project, apps)?;
    let loaded = load(app, &tx, &project.id)?;
    for row in &rows {
        let named = |mut e: ApiError| {
            e.message = format!("{}: {}", row.name, e.message);
            e
        };
        let tag = row.tag.as_deref().ok_or_else(|| named(ApiError::conflict("no_tag", "Choose the tag of the image to deploy first.")))?;
        // Pressing the button again must not start again what already runs.
        let (job, new) = deploy::ask_deploy(app, &tx, row, &loaded, tag, &asker, true).map_err(named)?;
        if new {
            deploy::note(&tx, &row.server_id, Some(&row.title()), &asker.by, &format!("deploy of {tag} asked"), app.now())?;
        }
        connections::trust(&tx, &row.id)?;
        jobs.push((row.id.clone(), job));
    }
    tx.commit()?;
    for (id, _) in &jobs {
        deploy::publish(app, &conn, id)?;
    }
    app.deployed.send_replace(());
    deployer::wake(app, &project.server_id);
    let mut deploys = Vec::new();
    for (id, job) in jobs {
        deploys.extend(deploy::deploy(&conn, &id, &job)?);
    }
    Ok(deploys)
}

/// Brings back the config that serves now. Without names it leaves apps alone that were never deployed.
pub fn discard(app: &App, user: &User, id: &str, apps: Option<&[String]>) -> Result<View, ApiError> {
    if !user.admin {
        return Err(ApiError::admin_only());
    }
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    let project = find(&tx, user, id)?;
    let by = deploy::actor(&tx, user)?;
    let rows = chosen(&tx, &project, apps)?;
    // All at once: two apps may have swapped a domain.
    let mut back = Vec::new();
    for row in &rows {
        let Some(current) = &row.current_id else {
            if apps.is_some() {
                return Err(ApiError::conflict("not_deployed", &format!("{} was never deployed, so there is nothing to go back to. Delete it instead.", row.name)));
            }
            continue;
        };
        let stored = deploy::stored(app, &tx, current)?
            .ok_or_else(|| ApiError::conflict("cannot_discard", &format!("The config of the current deploy of {} is not kept.", row.name)))?;
        deploy::free_domains(&tx, &row.id)?;
        back.push((row, stored.source));
    }
    for (row, source) in &back {
        deploy::restore(app, &tx, row, source)?;
        deploy::note(&tx, &row.server_id, Some(&row.title()), &by, "waiting changes discarded", app.now())?;
    }
    let mut different: BTreeSet<String> = refresh(app, &tx, &project.id)?.into_iter().collect();
    tx.commit()?;
    different.extend(back.iter().map(|(row, _)| row.id.clone()));
    for id in different {
        deploy::publish(app, &conn, &id)?;
    }
    changed(app, &project.server_id, &project.id);
    view(&conn, app.now(), find(&conn, user, id)?, true)
}

// ---- external services

#[derive(Serialize)]
pub struct External {
    id: String,
    project_id: String,
    name: String,
    icon: String,
    container: Option<String>,
    status: String,
    x: i64,
    y: i64,
    /// As for an app. Names no variable, so a viewer may see it.
    uses: Vec<String>,
    env_keys: Vec<String>,
    refs: Vec<Ref>,
}

pub struct ExternalRow {
    pub id: String,
    pub project_id: String,
    pub server_id: String,
    pub name: String,
    project: String,
    icon: String,
    container: Option<String>,
    status: String,
    x: i64,
    y: i64,
    env_keys: Vec<String>,
    refs: Vec<Used>,
}

impl ExternalRow {
    /// How the history and messages name it.
    pub fn title(&self) -> String {
        format!("{}/{}", self.project, self.name)
    }

    pub fn linked(&self) -> (String, Option<String>) {
        (self.icon.clone(), self.container.clone())
    }

    pub fn view(self, names: &Names, admin: bool) -> External {
        External {
            uses: names.uses(&self.id, &self.refs),
            id: self.id,
            project_id: self.project_id,
            name: self.name,
            icon: self.icon,
            container: self.container,
            status: self.status,
            x: self.x,
            y: self.y,
            refs: if admin { names.refs(&self.refs) } else { Vec::new() },
            env_keys: if admin { self.env_keys } else { Vec::new() },
        }
    }
}

/// `?1` is the time: what a silent server said last is not known any more.
const EXTERNALS: &str = "SELECT s.id, s.project_id, p.server_id, s.name, p.name, e.icon, e.container,
    iif(?1 - coalesce(v.last_seen, 0) > v.offline_secs, 'unknown', e.status), s.x, s.y, s.env_keys, s.refs
    FROM externals e JOIN services s ON s.id = e.id JOIN projects p ON p.id = s.project_id JOIN servers v ON v.id = p.server_id";

fn external_row(r: &rusqlite::Row) -> rusqlite::Result<ExternalRow> {
    Ok(ExternalRow {
        id: r.get(0)?,
        project_id: r.get(1)?,
        server_id: r.get(2)?,
        name: r.get(3)?,
        project: r.get(4)?,
        icon: r.get(5)?,
        container: r.get(6)?,
        status: r.get(7)?,
        x: r.get(8)?,
        y: r.get(9)?,
        env_keys: deploy::parsed(r, 10)?,
        refs: deploy::parsed(r, 11)?,
    })
}

pub fn externals(conn: &Connection, now: i64, project: &str) -> rusqlite::Result<Vec<ExternalRow>> {
    conn.prepare_cached(&format!("{EXTERNALS} WHERE s.project_id = ?2 ORDER BY s.name"))?.query_map(params![now, project], external_row)?.collect()
}

/// The one way to an external service for every route.
pub fn find_external(conn: &Connection, now: i64, user: &User, id: &str) -> Result<ExternalRow, ApiError> {
    let missing = || ApiError::not_found("This service does not exist. It may have been deleted.");
    conn.prepare_cached(&format!("{EXTERNALS} WHERE s.id = ?2 AND (?3 IS NULL OR p.server_id IN (SELECT server_id FROM visible WHERE user_id = ?3))"))?
        .query_row(params![now, id, user.viewer()], external_row)
        .optional()?
        .ok_or_else(missing)
}

pub fn set_external(conn: &Connection, server: &str, id: &str, icon: &str, container: Option<&str>) -> Result<(), ApiError> {
    if !ICONS.contains(&icon) {
        return Err(ApiError::bad("invalid_icon", "Use postgres, redis, mysql, mongodb or other."));
    }
    let container = container.map(str::trim).filter(|c| !c.is_empty());
    if container.is_some_and(|c| c.len() > 256 || c.contains(char::is_control)) {
        return Err(ApiError::bad("invalid_container", "Use the name of a container as the server page shows it."));
    }
    conn.execute(
        "INSERT INTO externals (id, icon, container) VALUES (?1, ?2, ?3) ON CONFLICT (id) DO UPDATE SET icon = ?2, container = ?3, status = 'unknown'",
        params![id, icon, container],
    )?;
    if let Some(report) = monitor::latest_report(conn, server)? {
        watch(conn, server, &report)?;
    }
    Ok(())
}

/// Takes the state of external services from a report. Returns the projects in which one is different now.
pub fn watch(conn: &Connection, server: &str, report: &Report) -> rusqlite::Result<BTreeSet<String>> {
    let linked: Vec<(String, String, String, String)> = conn
        .prepare_cached(
            "SELECT e.id, s.project_id, e.container, e.status FROM projects p JOIN services s ON s.project_id = p.id JOIN externals e ON e.id = s.id
             WHERE p.server_id = ? AND e.container IS NOT NULL",
        )?
        .query_map([&server], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    let mut different = BTreeSet::new();
    for (id, project, container, known) in linked {
        // Coolify gives a container a new name with each deploy, so the name of its app counts too.
        let status = match report.groups.iter().any(|g| g.name == container || monitor::label(g) == container) {
            true => "running",
            // The list may have been cut.
            false if report.groups.len() >= monitor::MAX_GROUPS => "unknown",
            false => "down",
        };
        if status != known {
            conn.prepare_cached("UPDATE externals SET status = ? WHERE id = ?")?.execute(params![status, id])?;
            different.insert(project);
        }
    }
    Ok(different)
}

// ---- reading

#[derive(Serialize)]
pub struct Summary {
    id: String,
    server_id: String,
    name: String,
    is_shared: bool,
    isolated: bool,
    services: Vec<Tile>,
    pending: usize,
    last_deploy: Option<i64>,
}

#[derive(Serialize)]
struct Tile {
    id: String,
    name: String,
    icon: String,
    /// What an app runs, so the list can show its logo.
    image: Option<String>,
    runtime: Option<String>,
    status: String,
}

pub fn summaries(app: &App, user: &User) -> Result<Vec<Summary>, ApiError> {
    let conn = app.conn();
    let mut all = Vec::new();
    for project in list(&conn, user.viewer(), None)? {
        let apps = deploy::of_project(&conn, &project.id)?;
        let pending = apps.iter().filter(|row| row.pending()).count();
        let mut services: Vec<Tile> = apps.into_iter().map(|a| Tile { id: a.id, name: a.name, icon: "app".into(), image: Some(a.image), runtime: a.runtime, status: a.status }).collect();
        services.extend(externals(&conn, app.now(), &project.id)?.into_iter().map(|e| Tile { id: e.id, name: e.name, icon: e.icon, image: None, runtime: None, status: e.status }));
        let last_deploy = conn
            .prepare_cached("SELECT max(d.created_at) FROM deploys d JOIN services s ON s.id = d.app_id WHERE s.project_id = ?")?
            .query_row([&project.id], |r| r.get(0))?;
        let (id, server_id) = (project.id, project.server_id);
        all.push(Summary { id, server_id, name: project.name, is_shared: project.shared, isolated: project.isolated, services, pending, last_deploy });
    }
    Ok(all)
}

#[derive(Serialize)]
pub struct View {
    id: String,
    server_id: String,
    name: String,
    /// Whether the other projects of the server may use its services. `shared` holds its shared variables.
    is_shared: bool,
    isolated: bool,
    shared: Option<Shared>,
    apps: Vec<DeployApp>,
    externals: Vec<External>,
    /// The services of shared projects that it uses. Names no variable, so a viewer may see it.
    linked: Vec<Linked>,
}

#[derive(Serialize)]
struct Shared {
    keys: Vec<String>,
    refs: Vec<Ref>,
}

pub fn read(app: &App, user: &User, id: &str) -> Result<View, ApiError> {
    let conn = app.conn();
    view(&conn, app.now(), find(&conn, user, id)?, user.admin)
}

fn view(conn: &Connection, now: i64, project: Project, admin: bool) -> Result<View, ApiError> {
    let names = names(conn, &project.id)?;
    let apps: Vec<DeployApp> = deploy::of_project(conn, &project.id)?.into_iter().map(|row| deploy::view(conn, row, admin, &names)).collect::<Result<_, _>>()?;
    let externals: Vec<External> = externals(conn, now, &project.id)?.into_iter().map(|e| e.view(&names, admin)).collect();
    Ok(View {
        id: project.id,
        server_id: project.server_id,
        name: project.name,
        is_shared: project.shared,
        isolated: project.isolated,
        shared: admin.then(|| Shared { refs: names.refs(&project.refs), keys: project.env_keys }),
        linked: names.linked(apps.iter().flat_map(|a| &a.uses).chain(externals.iter().flat_map(|e| &e.uses))),
        apps,
        externals,
    })
}
