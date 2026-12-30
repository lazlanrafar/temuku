//! Users, their links, groups of servers, and who may see which server.
use crate::{
    api::{parse_id, ApiError, Body},
    audit,
    auth::{self, User},
    connections, db, deploy, App, Shared,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

const INVITE_SECS: i64 = 7 * db::DAY;
const RESET_SECS: i64 = db::DAY;

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Admin,
    Viewer,
}

// ---- access

/// The servers a user may see. `None` is all of them.
pub fn scope(conn: &Connection, user: &User) -> rusqlite::Result<Option<HashSet<String>>> {
    let Some(viewer) = user.viewer() else { return Ok(None) };
    conn.prepare_cached("SELECT server_id FROM visible WHERE user_id = ?")?.query_map([&viewer], |r| r.get(0))?.collect::<Result<_, _>>().map(Some)
}

// ---- fields

pub fn clean_username(name: &str) -> Result<String, ApiError> {
    let name = name.trim().to_ascii_lowercase();
    if !(2..=32).contains(&name.len()) || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        return Err(ApiError::bad("invalid_username", "Use 2 to 32 letters, digits, dots, dashes or underscores."));
    }
    Ok(name)
}

/// Only a plausibility check: the hub sends no email.
pub fn clean_email(email: Option<&str>) -> Result<Option<String>, ApiError> {
    let email = email.unwrap_or_default().trim();
    if email.is_empty() {
        return Ok(None);
    }
    let ok = email.len() <= 254
        && !email.contains(|c: char| c.is_whitespace() || c.is_control())
        && email.split_once('@').is_some_and(|(name, host)| !name.is_empty() && !host.is_empty() && !host.contains('@'));
    ok.then(|| Some(email.to_owned())).ok_or_else(|| ApiError::bad("invalid_email", "Use an email address like name@example.com, or leave it empty."))
}

/// Turns a broken constraint into an answer. The database checks it, so two requests at once cannot both pass.
pub fn constraint(e: rusqlite::Error) -> ApiError {
    let text = match &e {
        rusqlite::Error::SqliteFailure(_, Some(text)) => text.as_str(),
        _ => "",
    };
    if text.contains("users.username") {
        ApiError::conflict("username_taken", "Somebody already uses this username. Choose another one.")
    } else if text.contains("users.email") {
        ApiError::conflict("email_taken", "Somebody already uses this email address.")
    } else if text.contains("server_groups.name") {
        ApiError::conflict("name_taken", "A group with this name already exists.")
    } else if text.contains("FOREIGN KEY") {
        ApiError::bad("unknown_id", "One of the chosen groups or servers no longer exists. Reload the page.")
    } else {
        e.into()
    }
}

fn parse_ids(ids: &[String]) -> Result<HashSet<String>, ApiError> {
    ids.iter().map(|id| parse_id(id).map_err(|_| ApiError::bad("unknown_id", "One of the chosen groups or servers does not exist."))).collect()
}

/// Replaces the rows of one owner in a table of pairs.
fn replace(tx: &Transaction, table: &str, owner: &str, other: &str, id: &str, ids: &HashSet<String>) -> Result<(), ApiError> {
    tx.execute(&format!("DELETE FROM {table} WHERE {owner} = ?"), [&id])?;
    let mut insert = tx.prepare(&format!("INSERT INTO {table} ({owner}, {other}) VALUES (?, ?)"))?;
    for other_id in ids {
        insert.execute([id, other_id]).map_err(constraint)?;
    }
    Ok(())
}

fn id_list(conn: &Connection, sql: &str, id: &str) -> rusqlite::Result<Vec<String>> {
    conn.prepare_cached(sql)?.query_map([&id], |r| r.get::<_, String>(0))?.collect()
}

// ---- users

#[derive(Serialize)]
pub struct UserInfo {
    id: String,
    username: String,
    email: Option<String>,
    role: Role,
    status: &'static str,
    totp_enabled: bool,
    group_ids: Vec<String>,
    server_ids: Vec<String>,
    link_expires_at: Option<i64>,
}

fn load_users(conn: &Connection, id: Option<&str>) -> Result<Vec<UserInfo>, ApiError> {
    let mut users = conn
        .prepare_cached(
            "SELECT u.id, username, email, admin, password_hash IS NOT NULL, totp_secret IS NOT NULL, l.expires_at
             FROM users u LEFT JOIN user_links l ON l.user_id = u.id WHERE ?1 IS NULL OR u.id = ?1 ORDER BY username",
        )?
        .query_map([&id], |r| {
            Ok(UserInfo {
                id: r.get::<_, String>(0)?,
                username: r.get(1)?,
                email: r.get(2)?,
                role: if r.get(3)? { Role::Admin } else { Role::Viewer },
                status: if r.get(4)? { "active" } else { "invited" },
                totp_enabled: r.get(5)?,
                group_ids: Vec::new(),
                server_ids: Vec::new(),
                link_expires_at: r.get(6)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for user in &mut users {
        user.group_ids = id_list(conn, "SELECT group_id FROM user_server_groups WHERE user_id = ?", &user.id)?;
        user.server_ids = id_list(conn, "SELECT server_id FROM user_servers WHERE user_id = ?", &user.id)?;
    }
    Ok(users)
}

fn load_user(conn: &Connection, id: &str) -> Result<UserInfo, ApiError> {
    load_users(conn, Some(id))?.pop().ok_or_else(no_user)
}

fn no_user() -> ApiError {
    ApiError::not_found("This user does not exist. They may have been deleted.")
}

fn parse_user(id: &str) -> Result<String, ApiError> {
    parse_id(id).map_err(|_| no_user())
}

/// The role once more, inside the transaction that gives rights away: another admin may have taken it since the request came in.
fn still_admin(tx: &Transaction, user: &User) -> Result<(), ApiError> {
    if auth::user_of(tx, user.session)?.is_some_and(|user| user.admin) {
        return Ok(());
    }
    Err(ApiError::admin_only())
}

/// Call it inside the transaction that takes an admin away. An invited admin does not count.
fn keep_an_admin(tx: &Transaction) -> Result<(), ApiError> {
    if tx.prepare("SELECT 1 FROM users WHERE admin AND password_hash IS NOT NULL")?.exists([])? {
        return Ok(());
    }
    Err(ApiError::conflict("last_admin", "This is the only admin. Make another user an admin first."))
}

pub async fn list(State(app): State<Shared>) -> Result<Json<Vec<UserInfo>>, ApiError> {
    app.blocking(|app| Ok(Json(load_users(&app.conn(), None)?))).await
}

#[derive(Deserialize)]
pub struct NewUser {
    username: String,
    role: Role,
    group_ids: Vec<String>,
    server_ids: Vec<String>,
}

#[derive(Serialize)]
pub struct Invited {
    user: UserInfo,
    link: String,
}

/// Writes a new link over the one the user had.
fn new_link(app: &App, tx: &Transaction, id: &str) -> Result<Invited, ApiError> {
    let url = app.public_url()?;
    let token = auth::random_hex(32);
    let active: bool = tx.query_row("SELECT password_hash IS NOT NULL FROM users WHERE id = ?", [id], |r| r.get(0)).optional()?.ok_or_else(no_user)?;
    let expires = app.now() + if active { RESET_SECS } else { INVITE_SECS };
    tx.execute("INSERT OR REPLACE INTO user_links (user_id, token_hash, expires_at) VALUES (?, ?, ?)", params![id, auth::sha256(&token), expires])?;
    // Browsers keep what follows the # to themselves, so the token reaches no log on the way.
    Ok(Invited { user: load_user(tx, id)?, link: format!("{url}/welcome#{token}") })
}

pub async fn invite(State(app): State<Shared>, Extension(user): Extension<User>, Body(body): Body<NewUser>) -> Result<Json<Invited>, ApiError> {
    app.blocking(move |app| {
        let username = clean_username(&body.username)?;
        let (groups, servers) = (parse_ids(&body.group_ids)?, parse_ids(&body.server_ids)?);
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        still_admin(&tx, &user)?;
        let id: String = tx
            .query_row("INSERT INTO users (username, admin) VALUES (?, ?) RETURNING id", params![username, body.role == Role::Admin], |r| r.get(0))
            .map_err(constraint)?;
        replace(&tx, "user_server_groups", "user_id", "group_id", &id, &groups)?;
        replace(&tx, "user_servers", "user_id", "server_id", &id, &servers)?;
        let invited = new_link(app, &tx, &id)?;
        audit::note(&tx, &user, &format!("invited \"{username}\" as {}", role_name(body.role)), app.now())?;
        tx.commit()?;
        Ok(Json(invited))
    })
    .await
}

fn role_name(role: Role) -> &'static str {
    if role == Role::Admin { "an admin" } else { "a viewer" }
}

pub async fn renew_link(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<Json<Invited>, ApiError> {
    let id = parse_user(&id)?;
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        still_admin(&tx, &user)?;
        let invited = new_link(app, &tx, &id)?;
        let kind = if invited.user.status == "active" { "password reset link" } else { "invitation" };
        audit::note(&tx, &user, &format!("made a new {kind} for \"{}\"", invited.user.username), app.now())?;
        tx.commit()?;
        Ok(Json(invited))
    })
    .await
}

#[derive(Deserialize)]
pub struct UserPatch {
    role: Option<Role>,
    group_ids: Option<Vec<String>>,
    server_ids: Option<Vec<String>>,
}

pub async fn update(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(body): Body<UserPatch>,
) -> Result<Json<UserInfo>, ApiError> {
    let id = parse_user(&id)?;
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        still_admin(&tx, &user)?;
        let before = load_user(&tx, &id)?;
        if let Some(role) = body.role {
            if before.role == Role::Admin && role == Role::Viewer {
                auth::void_links(&tx)?;
            }
            tx.execute("UPDATE users SET admin = ? WHERE id = ?", params![role == Role::Admin, id])?;
            keep_an_admin(&tx)?;
        }
        if let Some(ids) = &body.group_ids {
            replace(&tx, "user_server_groups", "user_id", "group_id", &id, &parse_ids(ids)?)?;
        }
        if let Some(ids) = &body.server_ids {
            replace(&tx, "user_servers", "user_id", "server_id", &id, &parse_ids(ids)?)?;
        }
        let after = load_user(&tx, &id)?;
        if after.role != before.role {
            audit::note(&tx, &user, &format!("made \"{}\" {}", after.username, role_name(after.role)), app.now())?;
        }
        if (&after.group_ids, &after.server_ids) != (&before.group_ids, &before.server_ids) {
            audit::note(&tx, &user, &format!("changed which servers \"{}\" sees", after.username), app.now())?;
        }
        let apps = if after.role == Role::Viewer { connections::demote(&tx, &id, app.now())? } else { Vec::new() };
        tx.commit()?;
        // Also ends the proposals of somebody who is no longer an admin.
        connections::ended(app, &conn, &apps)?;
        Ok(Json(after))
    })
    .await
}

pub async fn delete(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let id = parse_user(&id)?;
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let gone = load_user(&tx, &id)?;
        if gone.role == Role::Admin {
            auth::void_links(&tx)?;
        }
        audit::note(&tx, &user, &format!("deleted the user \"{}\"", gone.username), app.now())?;
        let apps = connections::end_all(&tx, &id, &deploy::actor(&tx, &user)?, "its user was deleted", app.now())?;
        tx.execute("DELETE FROM users WHERE id = ?", [&id])?;
        keep_an_admin(&tx)?;
        tx.commit()?;
        connections::ended(app, &conn, &apps)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize)]
pub struct Profile {
    username: String,
    email: Option<String>,
}

pub async fn update_me(State(app): State<Shared>, Extension(user): Extension<User>, Body(body): Body<Profile>) -> Result<StatusCode, ApiError> {
    app.blocking(move |app| {
        let (username, email) = (clean_username(&body.username)?, clean_email(body.email.as_deref())?);
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let before = load_user(&tx, &user.id)?;
        if before.username != username {
            audit::note(&tx, &user, &format!("changed the own name to \"{username}\""), app.now())?;
        }
        if before.email != email {
            audit::note(&tx, &user, "changed the own email address", app.now())?;
        }
        tx.execute("UPDATE users SET username = ?, email = ? WHERE id = ?", params![username, email, user.id]).map_err(constraint)?;
        tx.commit()?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

// ---- groups of servers

#[derive(Serialize)]
pub struct Group {
    id: String,
    name: String,
    server_ids: Vec<String>,
    user_ids: Vec<String>,
}

fn load_groups(conn: &Connection, id: Option<&str>) -> Result<Vec<Group>, ApiError> {
    let mut groups = conn
        .prepare_cached("SELECT id, name FROM server_groups WHERE ?1 IS NULL OR id = ?1 ORDER BY name")?
        .query_map([&id], |r| Ok(Group { id: r.get::<_, String>(0)?, name: r.get(1)?, server_ids: Vec::new(), user_ids: Vec::new() }))?
        .collect::<Result<Vec<_>, _>>()?;
    for group in &mut groups {
        group.server_ids = id_list(conn, "SELECT server_id FROM server_group_servers WHERE group_id = ?", &group.id)?;
        group.user_ids = id_list(conn, "SELECT user_id FROM user_server_groups WHERE group_id = ?", &group.id)?;
    }
    Ok(groups)
}

fn load_group(conn: &Connection, id: &str) -> Result<Group, ApiError> {
    load_groups(conn, Some(id))?.pop().ok_or_else(no_group)
}

fn no_group() -> ApiError {
    ApiError::not_found("This group does not exist. It may have been deleted.")
}

pub async fn list_groups(State(app): State<Shared>) -> Result<Json<Vec<Group>>, ApiError> {
    app.blocking(|app| Ok(Json(load_groups(&app.conn(), None)?))).await
}

#[derive(Deserialize)]
pub struct NewGroup {
    name: String,
    server_ids: Vec<String>,
}

pub async fn create_group(State(app): State<Shared>, Extension(user): Extension<User>, Body(body): Body<NewGroup>) -> Result<Json<Group>, ApiError> {
    app.blocking(move |app| {
        let name = crate::api::clean_name(&body.name)?;
        let servers = parse_ids(&body.server_ids)?;
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let id: String = tx.query_row("INSERT INTO server_groups (name) VALUES (?) RETURNING id", [&name], |r| r.get(0)).map_err(constraint)?;
        replace(&tx, "server_group_servers", "group_id", "server_id", &id, &servers)?;
        let group = load_group(&tx, &id)?;
        audit::note(&tx, &user, &format!("made the group \"{name}\""), app.now())?;
        tx.commit()?;
        Ok(Json(group))
    })
    .await
}

#[derive(Deserialize)]
pub struct GroupPatch {
    name: Option<String>,
    server_ids: Option<Vec<String>>,
}

pub async fn update_group(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(body): Body<GroupPatch>) -> Result<Json<Group>, ApiError> {
    let id = parse_id(&id).map_err(|_| no_group())?;
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        load_group(&tx, &id)?;
        if let Some(name) = &body.name {
            tx.execute("UPDATE server_groups SET name = ? WHERE id = ?", params![crate::api::clean_name(name)?, id]).map_err(constraint)?;
        }
        if let Some(ids) = &body.server_ids {
            replace(&tx, "server_group_servers", "group_id", "server_id", &id, &parse_ids(ids)?)?;
        }
        let group = load_group(&tx, &id)?;
        audit::note(&tx, &user, &format!("changed the group \"{}\"", group.name), app.now())?;
        tx.commit()?;
        app.access_changed();
        Ok(Json(group))
    })
    .await
}

pub async fn delete_group(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let id = parse_id(&id).map_err(|_| no_group())?;
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let group = load_group(&tx, &id)?;
        tx.execute("DELETE FROM server_groups WHERE id = ?", [&id])?;
        audit::note(&tx, &user, &format!("deleted the group \"{}\"", group.name), app.now())?;
        tx.commit()?;
        app.access_changed();
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}
