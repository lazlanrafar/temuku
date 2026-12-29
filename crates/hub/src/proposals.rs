//! Changes that an agent asks for and an admin decides about. The contract is docs/features/mcp.md.
//! A proposal is checked by making the change and taking it back, so no check exists twice.
use crate::{
    api::{ApiError, Body},
    auth::User,
    connections::{self, Right},
    db,
    deploy::{self, actor, Config},
    deploy_api, live, monitor,
    projects::{self, Change},
    projects_api, references, vault, App, Shared,
};
use axum::{
    extract::{Path, Query, State},
    Extension, Json,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

const MAX_OPEN: i64 = 10;
const OPEN_SECS: i64 = 7 * db::DAY;

/// The change with its values.
#[derive(Serialize, Deserialize)]
struct Wanted {
    settings: Map<String, Value>,
    env: Part,
    files: Part,
}

/// `set` holds None where the admin has to fill in the value.
#[derive(Default, Serialize, Deserialize)]
struct Part {
    #[serde(default)]
    set: BTreeMap<String, Option<String>>,
    #[serde(default)]
    remove: Vec<String>,
}

impl Part {
    /// Puts in what was left open. Every open value is needed, and none of the agent's can be replaced.
    fn fill(&mut self, mut given: BTreeMap<String, String>) -> Result<(), ApiError> {
        for (key, value) in self.set.iter_mut().filter(|(_, value)| value.is_none()) {
            *value = Some(given.remove(key).ok_or_else(|| ApiError::bad("value_missing", format!("Fill in the value of {key}.")))?);
        }
        match given.is_empty() {
            true => Ok(()),
            false => Err(ApiError::bad("invalid_body", "Only values that the proposal left open can be filled in.")),
        }
    }

    fn changes(&self, kind: &str, known: &[String]) -> Vec<Asked> {
        // Never says that a value is the same as before: an agent could try out values that way.
        let set = self.set.iter().map(|(key, value)| (key, known.contains(key), true, value.is_none()));
        let removed = self.remove.iter().map(|key| (key, true, false, false));
        set.chain(removed).map(|(key, was, is, open)| Asked { change: Change::new(format!("{kind}:{key}"), None, None, was, is), open }).collect()
    }
}

#[derive(Serialize, Deserialize)]
struct Asked {
    #[serde(flatten)]
    change: Change,
    open: bool,
}

/// Makes the change with the functions of the web routes. Returns the app.
fn carry_out(app: &App, conn: &Connection, user: &User, project: &str, id: Option<&str>, wanted: &Wanted) -> Result<String, ApiError> {
    let id = match id {
        Some(id) => {
            let row = deploy::find(conn, user, id)?;
            deploy_api::change_settings(app, conn, user, &row, wanted.settings.clone())?;
            id.to_string()
        }
        None => {
            let project = projects::find(conn, user, project)?;
            projects_api::add_app(app, conn, user, &project, wanted.settings.clone())?
        }
    };
    for (kind, part) in [("env", &wanted.env), ("files", &wanted.files)] {
        // A database that Temuku runs refuses any change of its secrets, also an empty one.
        if part.set.is_empty() && part.remove.is_empty() {
            continue;
        }
        // Read again: the files are checked against the volumes of the new settings.
        let row = deploy::find(conn, user, &id)?;
        let set = part.set.iter().map(|(key, value)| (key.clone(), value.clone().unwrap_or_default())).collect();
        deploy_api::change_secrets(app, conn, user, &row, kind, set, &part.remove)?;
    }
    Ok(id)
}

/// Characters that a reader does not see, or that turn the order of the text around them. The same as HIDDEN in web/src/agents.ts.
pub fn misleads(text: &str) -> bool {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let hidden = match c {
            '\n' | '\t' => false,
            '\r' => chars.peek() != Some(&'\n'),
            // The last one makes an emoji of a sign.
            ' '..='~' | '\u{fe0f}' => false,
            // Letters and marks that take no place, or look like a space.
            '\u{34f}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{2800}' | '\u{3164}' | '\u{ffa0}' => true,
            '\u{fe00}'..='\u{fe0e}' | '\u{e0100}'..='\u{e01ef}' => true,
            // The standard library escapes controls, formats, odd spaces, private and unassigned ones. Behind another letter,
            // because it would escape an accent at the start too.
            c => format!("x{c}").escape_debug().count() > 2,
        };
        if hidden {
            return true;
        }
    }
    false
}

/// Whether a text anywhere in it, also a key, is like that.
fn holds(value: &Value, like: fn(&str) -> bool) -> bool {
    match value {
        Value::String(text) => like(text),
        Value::Array(all) => all.iter().any(|value| holds(value, like)),
        Value::Object(all) => all.iter().any(|(key, value)| like(key) || holds(value, like)),
        _ => false,
    }
}

/// The tool `propose_change`. Its input already fits the schema.
pub fn propose(app: &App, user: &User, args: &Map<String, Value>) -> Result<Value, ApiError> {
    let text = |key: &str| args.get(key).and_then(Value::as_str);
    let mut change = args["change"].as_object().cloned().unwrap_or_default();
    let mut part = |key: &str| deploy_api::quietly::<Part>(change.remove(key).unwrap_or_else(|| json!({})));
    let (env, files) = (part("env")?, part("files")?);
    let mut object = |key: &str| change.remove(key).and_then(|v| v.as_object().cloned());
    let (settings, new) = (object("settings"), object("app"));
    let new_app = change["type"] == "new_app";
    let (target, settings) = match (new_app, text("app"), text("project"), settings, new) {
        (false, Some(app), None, settings, None) => (app, settings.unwrap_or_default()),
        (true, None, Some(project), None, Some(new)) => (project, new),
        _ => {
            return Err(ApiError::bad(
                "invalid_arguments",
                "For an app that exists send its id as app and a change of the type app with settings, env or files. For a new one send the id of its project as project and a change of the type new_app with app.",
            ))
        }
    };
    let reason = text("reason").unwrap_or_default().trim();
    let mut wanted = Wanted { settings, env, files };
    if misleads(reason) || holds(&json!(wanted), misleads) {
        return Err(ApiError::bad("invisible_characters", "The text holds characters that an admin would not see. Write it again without them."));
    }
    let reason = deploy::plain(reason);
    if reason.is_empty() {
        return Err(ApiError::bad("invalid_arguments", "Say in reason why the change is needed."));
    }

    let now = app.now();
    let mut conn = app.conn();
    settle(app, &conn)?;
    // Ends without a commit.
    let trial = conn.transaction()?;
    let connection = connections::enter(&trial, &user.session, now)?.need(Right::Propose)?.id;
    let open: i64 = trial.query_row("SELECT count(*) FROM proposals WHERE connection_id = ? AND status = 'open'", [connection.clone()], |r| r.get(0))?;
    if open >= MAX_OPEN {
        return Err(ApiError::conflict("too_many_proposals", "10 proposals of this connection wait for a decision. Ask your user to look at them first."));
    }
    let before = if new_app { None } else { Some(deploy::find(&trial, user, target)?) };
    let project = match &before {
        Some(row) => row.project_id.clone(),
        None => projects::find(&trial, user, target)?.id,
    };
    let id = carry_out(app, &trial, user, &project, before.as_ref().map(|row| row.id.clone()).as_deref(), &wanted)?;
    let after = deploy::find(&trial, user, &id.to_string())?;
    drop(trial);

    let default = Config::default();
    let old = before.as_ref().map_or((None, None, &default), |row| (Some(row.image.as_str()), row.tag.as_deref(), &row.config));
    let mut settings = projects::settings(old, (Some(&after.image), after.tag.as_deref(), &after.config));
    if new_app {
        // Compared with the defaults, which nobody saw before.
        settings.iter_mut().for_each(|c| (c.before, c.how) = (None, "added".into()));
    }
    if !new_app {
        // What the page does not list is not applied either: an admin could move the tag before the decision.
        wanted.settings.retain(|key, _| settings.iter().any(|c| c.what == *key));
    }
    let moves_tag = settings.iter().any(|c| c.what == "tag");
    let mut changes: Vec<Asked> = settings.into_iter().map(|change| Asked { change, open: false }).collect();
    let empty = Vec::new();
    let (env, files) = before.as_ref().map_or((&empty, &empty), |row| (&row.env_keys, &row.file_paths));
    for (kind, part, known) in [("env", &mut wanted.env, env), ("file", &mut wanted.files, files)] {
        part.remove.sort();
        part.remove.dedup();
        part.remove.retain(|key| known.contains(key) && !part.set.contains_key(key));
        changes.extend(part.changes(kind, known));
    }
    if changes.is_empty() {
        return Err(ApiError::bad("nothing_to_change", "The app already is like that."));
    }

    let tx = conn.transaction()?;
    let (by, title) = (actor(&tx, user)?, after.title());
    let id: String = tx
        .prepare_cached(
            "INSERT INTO proposals (connection_id, user_id, by, server_id, project_id, app_id, new_app, title, reason, changes, revision, tag, created_at, expires_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        )?
        .query_row(params![
            connection,
            user.id,
            by,
            after.server_id,
            project,
            before.as_ref().map(|row| row.id.clone()),
            new_app,
            title,
            reason,
            monitor::to_json(&changes)?,
            before.as_ref().map(|row| row.revision),
            before.filter(|_| moves_tag).map(|row| row.tag.unwrap_or_default()),
            now,
            now + OPEN_SECS
        ], |r| r.get(0))?;
    // A new proposal has no old number.
    let content = vault::seal(app, &tx, &place(&id), monitor::to_json(&wanted)?.as_bytes())?;
    tx.execute("UPDATE proposals SET content = ? WHERE id = ?", params![content, id])?;
    let names: Vec<&str> = changes.iter().map(|c| c.change.what.as_str()).collect();
    deploy::note(&tx, &after.server_id, Some(&title), &by, &format!("proposal {id}: {}", names.join(", ")), now)?;
    let page = app.public_url().map_or("Open AI agents in Temuku".into(), |url| format!("{url}/agents/proposals/{id}"));
    deploy::tell(&tx, &after.server_id, Some(&title), &by, &format!("a change is proposed and needs a decision. {page}"), "proposal", now)?;
    tx.commit()?;
    publish(app, &conn, &id)?;
    let left: Vec<&str> = changes.iter().filter(|c| c.open).map(|c| c.change.what.as_str()).collect();
    Ok(json!({
        "proposal": id, "status": "open", "changes": names, "for_the_admin_to_fill_in": left, "page": page,
        "next": "Nothing changed yet. Ask your user to decide on that page. Afterwards the change still waits for a deploy.",
    }))
}

/// The name of now, or the one of then when the app is gone.
const TITLE: &str = "coalesce((SELECT p.name || '/' || s.name FROM services s JOIN projects p ON p.id = s.project_id WHERE s.id = app_id), title)";

/// The tool `get_proposal`. Those of other connections do not exist here.
pub fn state(app: &App, user: &User, id: &str) -> Result<Value, ApiError> {
    let conn = app.conn();
    settle(app, &conn)?;
    let mut found = conn.prepare_cached(&format!(
        "SELECT {TITLE}, status, note, app_id, changes FROM proposals
         WHERE id = ? AND connection_id = ? AND server_id IN (SELECT server_id FROM visible WHERE user_id = ?)",
    ))?;
    let found = found.query_row(params![id, user.connection, user.viewer()], |r| {
        let changes: Vec<Asked> = deploy::parsed(r, 4)?;
        let status: String = r.get(1)?;
        let next = match status.as_str() {
            "open" => "An admin has not decided yet.",
            "approved" => "The change is saved and waits for a deploy.",
            "rejected" => "Read the note before you propose something else.",
            "expired" => "Nobody decided within 7 days.",
            _ => "The app changed in the meantime. Look at it again and make a new proposal if it is still needed.",
        };
        Ok(json!({
            "proposal": id, "title": r.get::<_, String>(0)?, "status": status, "note": r.get::<_, Option<String>>(2)?,
            "app": r.get::<_, Option<String>>(3)?, "changes": changes.iter().map(|c| &c.change.what).collect::<Vec<_>>(), "next": next,
        }))
    });
    found.optional()?.ok_or_else(|| ApiError::not_found("This connection made no such proposal."))
}

/// `sealed_as` is the old number of a proposal kept from before the ids were CUID2s, or its id.
fn place(sealed_as: &str) -> String {
    format!("proposals/{sealed_as}/content")
}

/// Ends what nobody can approve any more. Everything that reads proposals calls it first, and the ticker does it for the side bar.
pub fn settle(app: &App, conn: &Connection) -> Result<(), ApiError> {
    // An expired connection is no reason: its user still stands behind what it asked for.
    let alone: Vec<String> = conn
        .prepare_cached(
            "UPDATE proposals SET status = 'rejected', note = iif(user_id IS NULL, 'Its connection was ended.', 'Its user is no longer an admin.'), decided_at = ?1, content = NULL
             WHERE status = 'open' AND expires_at > ?1 AND NOT EXISTS (SELECT 1 FROM users u WHERE u.id = user_id AND u.admin) RETURNING id",
        )?
        .query_map([app.now()], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let ended: Vec<String> = conn
        .prepare_cached(
            "UPDATE proposals SET status = iif(expires_at <= ?1, 'expired', 'outdated'), content = NULL WHERE status = 'open' AND (expires_at <= ?1 OR iif(new_app,
               NOT EXISTS (SELECT 1 FROM projects p WHERE p.id = project_id),
               NOT EXISTS (SELECT 1 FROM deploy_apps a WHERE a.id = app_id AND a.revision = proposals.revision AND (proposals.tag IS NULL OR proposals.tag = coalesce(a.tag, '')))))
             RETURNING id",
        )?
        .query_map([app.now()], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    alone.into_iter().chain(ended).try_for_each(|id| publish(app, conn, &id))
}

/// Tells the admins. Call it after the change is committed.
fn publish(app: &App, conn: &Connection, id: &str) -> Result<(), ApiError> {
    // An error only means that no browser is listening.
    let _ = app.events.send(live::Event::Proposal { json: event(conn, id)?.into() });
    Ok(())
}

fn event(conn: &Connection, id: &str) -> rusqlite::Result<String> {
    let open: i64 = conn.prepare_cached("SELECT count(*) FROM proposals WHERE status = 'open'")?.query_row([], |r| r.get(0))?;
    Ok(json!({ "id": id, "open": open }).to_string())
}

/// For a browser that missed events.
pub fn latest(conn: &Connection) -> rusqlite::Result<Option<String>> {
    let last: Option<String> = conn.query_row("SELECT id FROM proposals ORDER BY created_at DESC, rowid DESC LIMIT 1", [], |r| r.get(0)).optional()?;
    last.map(|id| event(conn, &id)).transpose()
}

// ---- routes, all for admins

#[derive(Serialize)]
pub struct Proposal {
    id: String,
    status: String,
    by: String,
    server_id: String,
    project_id: String,
    app_id: Option<String>,
    title: String,
    reason: String,
    new_app: bool,
    changes: Vec<Asked>,
    note: Option<String>,
    created_at: i64,
    expires_at: i64,
    decided_at: Option<i64>,
    decided_by: Option<String>,
    #[serde(skip)]
    sealed_as: String,
    #[serde(skip)]
    content: Option<Vec<u8>>,
}

impl Proposal {
    fn wanted(&self, app: &App, conn: &Connection) -> Result<Option<Wanted>, ApiError> {
        let Some(content) = &self.content else { return Ok(None) };
        // The error of serde would quote a value.
        let plain = vault::open(app, conn, &place(&self.sealed_as), content)?;
        serde_json::from_slice(&plain).map(Some).map_err(|_| ApiError::internal("stored proposal", "not readable"))
    }
}

fn load(app: &App, conn: &Connection, id: Option<&str>, status: Option<&str>) -> Result<Vec<Proposal>, ApiError> {
    settle(app, conn)?;
    let mut all: Vec<Proposal> = conn
        .prepare_cached(&format!(
            "SELECT id, status, by, server_id, project_id, app_id, {TITLE}, reason, new_app, changes, note, created_at, expires_at, decided_at, decided_by, content, coalesce(CAST(old_id AS TEXT), id)
             FROM proposals WHERE (?1 IS NULL OR id = ?1) AND (?2 IS NULL OR status = ?2) ORDER BY created_at DESC, rowid DESC LIMIT 50",
        ))?
        .query_map(params![id, status], |r| {
            Ok(Proposal {
                id: r.get(0)?,
                sealed_as: r.get(16)?,
                status: r.get(1)?,
                by: r.get(2)?,
                server_id: r.get(3)?,
                project_id: r.get(4)?,
                app_id: r.get(5)?,
                title: r.get(6)?,
                reason: r.get(7)?,
                new_app: r.get(8)?,
                changes: deploy::parsed(r, 9)?,
                note: r.get(10)?,
                created_at: r.get(11)?,
                expires_at: r.get(12)?,
                decided_at: r.get(13)?,
                decided_by: r.get(14)?,
                content: r.get(15)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    for proposal in &mut all {
        let Some(mut wanted) = proposal.wanted(app, conn)? else { continue };
        for Asked { change, .. } in &mut proposal.changes {
            let found = match change.what.split_once(':') {
                Some(("env", key)) => wanted.env.set.remove(key),
                Some(("file", path)) => wanted.files.set.remove(path),
                _ => continue,
            };
            change.after = found.flatten();
        }
    }
    Ok(all)
}

fn one(app: &App, conn: &Connection, id: &str) -> Result<Proposal, ApiError> {
    let missing = || ApiError::not_found("This proposal does not exist.");
    load(app, conn, Some(id), None)?.pop().ok_or_else(missing)
}

/// One that can still be decided, for the transaction that decides it.
fn undecided(app: &App, conn: &Connection, id: &str) -> Result<Proposal, ApiError> {
    let proposal = one(app, conn, id)?;
    match proposal.status.as_str() {
        "open" => Ok(proposal),
        "outdated" => Err(ApiError::conflict("outdated", "The app changed after this proposal was made, so it cannot be approved any more. Ask for a new one.")),
        "expired" => Err(ApiError::conflict("already_decided", "This proposal is older than 7 days, so it can no longer be decided.")),
        _ => Err(ApiError::conflict("already_decided", "Somebody already decided about this proposal.")),
    }
}

#[derive(Deserialize)]
pub struct Filter {
    status: Option<String>,
}

pub async fn list(State(app): State<Shared>, Query(filter): Query<Filter>) -> Result<Json<Vec<Proposal>>, ApiError> {
    app.blocking(move |app| load(app, &app.conn(), None, filter.status.as_deref()).map(Json)).await
}

pub async fn get(State(app): State<Shared>, Path(id): Path<String>) -> Result<Json<Proposal>, ApiError> {
    app.blocking(move |app| one(app, &app.conn(), &id).map(Json)).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Filled {
    #[serde(default)]
    values: BTreeMap<String, String>,
    #[serde(default)]
    files: BTreeMap<String, String>,
}

pub async fn approve(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(body): Body<Value>) -> Result<Json<Proposal>, ApiError> {
    let filled: Filled = deploy_api::quietly(body)?;
    app.blocking(move |app| {
        let mut conn = app.conn();
        // Before the transaction, so that the end of an outdated one is kept although this fails.
        settle(app, &conn)?;
        let tx = conn.transaction()?;
        let proposal = undecided(app, &tx, &id)?;
        let mut wanted = proposal.wanted(app, &tx)?.ok_or_else(|| ApiError::internal("stored proposal", "empty"))?;
        wanted.env.fill(filled.values)?;
        wanted.files.fill(filled.files)?;
        let (project, server) = (proposal.project_id.as_str(), proposal.server_id.as_str());
        let changed = carry_out(app, &tx, &user, project, proposal.app_id.as_deref(), &wanted)?;
        // A service can have got another name since it was proposed.
        let env = references::resolve(&projects::load(app, &tx, project)?.scope, &deploy::find(&tx, &user, &changed)?.name);
        for (key, value) in env.iter().filter(|(key, _)| wanted.env.set.contains_key(*key)) {
            if let Err(b) = value {
                let message = format!("{key} needs {}, which {}. Nothing was saved. Correct that first, or reject the proposal.", b.reference, b.why);
                return Err(ApiError::conflict("broken_reference", &message));
            }
        }
        let different = projects::refresh(app, &tx, project)?;
        tx.execute("UPDATE proposals SET app_id = ? WHERE id = ?", [&changed, &proposal.id])?;
        decide(app, &tx, &user, &proposal, "approved", None)?;
        tx.commit()?;
        for id in different.iter().filter(|id| **id != changed).chain([&changed]) {
            deploy::publish(app, &conn, id)?;
        }
        projects::changed(app, server, project);
        publish(app, &conn, &proposal.id)?;
        // Other proposals for the same app are out of date now.
        one(app, &conn, &id).map(Json)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rejection {
    note: Option<String>,
}

pub async fn reject(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(body): Body<Rejection>) -> Result<Json<Proposal>, ApiError> {
    let note = body.note.map(|note| note.trim().to_string()).filter(|note| !note.is_empty());
    if note.as_ref().is_some_and(|note| note.chars().count() > 500) {
        return Err(ApiError::bad("invalid_note", "Use at most 500 characters."));
    }
    app.blocking(move |app| {
        let mut conn = app.conn();
        settle(app, &conn)?;
        let tx = conn.transaction()?;
        let proposal = undecided(app, &tx, &id)?;
        decide(app, &tx, &user, &proposal, "rejected", note.as_deref())?;
        tx.commit()?;
        publish(app, &conn, &proposal.id)?;
        one(app, &conn, &id).map(Json)
    })
    .await
}

/// The values go with the decision: they are either in the app now or of no use.
fn decide(app: &App, conn: &Connection, user: &User, proposal: &Proposal, status: &str, note: Option<&str>) -> Result<(), ApiError> {
    let by = actor(conn, user)?;
    conn.execute(
        "UPDATE proposals SET status = ?, note = ?, decided_at = ?, decided_by = ?, content = NULL WHERE id = ?",
        params![status, note, app.now(), by, proposal.id],
    )?;
    deploy::note(conn, &proposal.server_id, Some(&proposal.title), &by, &format!("proposal {} of {} {status}", proposal.id, proposal.by), app.now())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters_that_nobody_sees() {
        for c in "\u{61c}\u{3164}\u{2800}\u{115f}\u{1160}\u{fe01}\u{a0}\u{ad}\u{34f}\u{17b4}\u{180e}\u{200b}\u{200d}\u{2028}\u{202e}\u{2066}\u{206f}\u{3000}\u{feff}\u{ffa0}\u{fff9}\u{e000}\u{e0041}\u{e0100}\u{10ffff}\u{0}\u{1b}\u{7f}\u{85}".chars() {
            assert!(misleads(&format!("a{c}b")), "U+{:04X}", c as u32);
        }
        assert!(misleads("a\rb") && misleads("a\r"));
        assert!(!misleads("Grüße, e\u{301} 日本語 हिन्दी العربية שלום 👍 ☁\u{fe0f} \\u{200b} \"q\" 'x'\r\n\tnext"));
        assert!(holds(&json!({ "a": [{ "b\u{a0}": 1 }] }), misleads) && !holds(&json!({ "a": ["b", 1, null] }), misleads));
    }
}
