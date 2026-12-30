//! Where the backups go: a private GitHub repository, its fine-grained token (or the GitHub App of `github_app`) and the
//! age key pair that encrypts them. The token and the private key stay sealed in the vault. Only the explicit key download shows the key, and it is told
//! on Telegram and the webhook.
use crate::{
    api::{ApiError, Body},
    audit,
    auth::User,
    deploy,
    github_app::{self, Installation},
    hub_backup, notify, vault, App, Shared,
};
use axum::{
    body,
    extract::State,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fs::File, time::Duration};
use temuku_age::{Identity, Zeroizing};

const TOKEN: &str = "settings.backup_token";
const IDENTITY: &str = "settings.backup_identity";

#[derive(Serialize)]
pub struct Backups {
    pub set: bool,
    pub repository: Option<String>,
    /// `age1...`, made once with the first repository and kept when it changes.
    pub public_key: Option<String>,
    pub key_downloaded_at: Option<i64>,
    pub key_downloaded_by: Option<String>,
    /// The GitHub App that these settings made, by its slug on GitHub.
    pub app: Option<String>,
    /// The repository is reached through that App, not a token.
    pub via_app: bool,
    /// The newest backup of the hub itself.
    pub hub: Option<hub_backup::Newest>,
}

pub fn load(conn: &Connection) -> rusqlite::Result<Backups> {
    let hub = hub_backup::newest(conn)?;
    conn.query_row(
        "SELECT backup_repository, backup_token IS NOT NULL, backup_recipient, backup_key_read_at, backup_key_read_by, backup_app_slug,
                backup_app_key IS NOT NULL AND backup_installation IS NOT NULL FROM settings",
        [],
        |r| {
            let repository: String = r.get(0)?;
            let public_key: String = r.get(2)?;
            let (token, slug, installed): (bool, String, bool) = (r.get(1)?, r.get(5)?, r.get(6)?);
            let set = !repository.is_empty() && (token || installed);
            Ok(Backups {
                set,
                via_app: set && !token,
                app: Some(slug).filter(|s| !s.is_empty()),
                repository: Some(repository).filter(|r| !r.is_empty()),
                public_key: Some(public_key).filter(|k| !k.is_empty()),
                key_downloaded_at: r.get(3)?,
                key_downloaded_by: r.get(4)?,
                hub,
            })
        },
    )
}

pub async fn get(State(app): State<Shared>) -> Result<Json<Backups>, ApiError> {
    app.blocking(|app| Ok(Json(load(&app.conn())?))).await
}

use temuku_proto::deploy::check::{github_token as token_ok, repository as repository_ok};

#[derive(Deserialize)]
pub struct NewBackups {
    repository: String,
    token: String,
}

pub async fn save(State(app): State<Shared>, Extension(user): Extension<User>, Body(mut body): Body<NewBackups>) -> Result<Json<Backups>, ApiError> {
    let repository = body.repository.trim().to_owned();
    if !repository_ok(&repository) {
        return Err(ApiError::bad("invalid_repository", "Write the repository as owner/name, for example acme/backups."));
    }
    let token = Zeroizing::new(Zeroizing::new(std::mem::take(&mut body.token)).trim().to_owned());
    if !token_ok(&token) {
        return Err(ApiError::bad("invalid_token", "Paste a fine-grained token of GitHub. It starts with github_pat_."));
    }
    app.blocking(move |app| {
        // Before the database is locked: GitHub may take seconds.
        (app.check_repository)(&repository, &token)?;
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        keep(app, &tx, &user, &repository, Some(&token))?;
        tx.commit()?;
        Ok(Json(load(&conn)?))
    })
    .await
}

/// Saves where the backups go, and makes the key pair with the first repository. Without a token they go through the
/// GitHub App, so a token saved before is dropped.
pub fn keep(app: &App, tx: &Connection, user: &User, repository: &str, token: Option<&str>) -> Result<(), ApiError> {
    let sealed = token.map(|t| vault::seal(app, tx, TOKEN, t.as_bytes())).transpose()?;
    let made: bool = tx.query_row("SELECT backup_identity IS NOT NULL FROM settings", [], |r| r.get(0))?;
    let (identity, recipient) = match made {
        true => (None, None),
        false => {
            let identity = Identity::generate().map_err(|e| ApiError::internal("make the backup key", e))?;
            (Some(vault::seal(app, tx, IDENTITY, identity.to_secret().as_bytes())?), Some(identity.recipient().to_string()))
        }
    };
    tx.execute(
        "UPDATE settings SET backup_repository = ?, backup_token = ?, backup_identity = coalesce(?, backup_identity), backup_recipient = coalesce(?, backup_recipient)",
        params![repository, sealed, identity, recipient],
    )?;
    let by = deploy::actor(tx, user)?;
    let through = if token.is_some() { "" } else { " through the GitHub App" };
    tell(tx, &by, &format!("they now go to the GitHub repository {repository}{through}"), app.now())?;
    audit::note(tx, user, "changed where the backups go", app.now())?;
    Ok(())
}

/// The private key as an identity file of age, for an offline copy. Kept as the last download and told. The answer is
/// written once into a buffer that is wiped when it was sent.
pub async fn key(State(app): State<Shared>, Extension(user): Extension<User>) -> Result<Response, ApiError> {
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let sealed: Option<Vec<u8>> = tx.query_row("SELECT backup_identity FROM settings", [], |r| r.get(0))?;
        let Some(sealed) = sealed else { return Err(ApiError::conflict("backups_not_set", "Connect a repository first. The key is made then.")) };
        let text = Zeroizing::new(vault::open(app, &tx, IDENTITY, &sealed)?);
        let identity: Identity = std::str::from_utf8(&text).ok().and_then(|t| t.parse().ok()).ok_or_else(|| ApiError::internal("read the backup key", "it is damaged"))?;
        let (by, now) = (deploy::actor(&tx, &user)?, app.now());
        tx.execute("UPDATE settings SET backup_key_read_at = ?, backup_key_read_by = ?", params![now, by])?;
        tell(&tx, &by, "the private key was downloaded", now)?;
        audit::note(&tx, &user, "downloaded the private key of the backups", now)?;
        tx.commit()?;
        #[derive(Serialize)]
        struct Key<'a> {
            identity: &'a str,
        }
        let file = identity.to_file();
        // Room for every byte escaped, so the buffer never moves and leaves a copy behind.
        let mut out = Zeroizing::new(Vec::with_capacity(2 * file.len() + 32));
        serde_json::to_writer(&mut *out, &Key { identity: &file }).map_err(|e| ApiError::internal("write the backup key", e))?;
        Ok(([(header::CONTENT_TYPE, "application/json")], body::Body::from(body::Bytes::from_owner(out))).into_response())
    })
    .await
}

/// Where a backup goes, once the settings are saved. The token stays in memory and goes only to GitHub and, for one job,
/// to the deployer that uploads.
pub struct Target {
    pub repository: String,
    /// The fine-grained token, or through the GitHub App the token that `github_app::ready` made for this run.
    pub token: Zeroizing<String>,
    pub recipient: String,
    pub app: Option<Installation>,
}

pub fn target(app: &App, conn: &Connection) -> Result<Option<Target>, ApiError> {
    type Row = (String, Option<Vec<u8>>, String, Option<i64>, Option<Vec<u8>>, Option<i64>);
    let sql = "SELECT backup_repository, backup_token, backup_recipient, backup_app_id, backup_app_key, backup_installation FROM settings";
    let (repository, sealed, recipient, id, key, installation): Row = conn.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?;
    if repository.is_empty() || recipient.is_empty() {
        return Ok(None);
    }
    if let Some(sealed) = sealed {
        let plain = Zeroizing::new(vault::open(app, conn, TOKEN, &sealed)?);
        let token = Zeroizing::new(std::str::from_utf8(&plain).map_err(|_| ApiError::internal("read the backup token", "it is damaged"))?.to_owned());
        return Ok(Some(Target { repository, token, recipient, app: None }));
    }
    let (Some(id), Some(key), Some(installation)) = (id, key, installation) else { return Ok(None) };
    let key = github_app::open_key(app, conn, &key)?;
    Ok(Some(Target { repository, token: Zeroizing::default(), recipient, app: Some(Installation { id, installation, key }) }))
}

/// The private key, for a restore or the weekly test (D43): it goes only into that job's message to the deployer.
pub fn identity(app: &App, conn: &Connection) -> Result<Zeroizing<String>, ApiError> {
    let sealed: Option<Vec<u8>> = conn.query_row("SELECT backup_identity FROM settings", [], |r| r.get(0))?;
    let sealed = sealed.ok_or_else(|| ApiError::conflict("backups_not_set", "Connect a GitHub repository for backups in the hub settings first."))?;
    let plain = Zeroizing::new(vault::open(app, conn, IDENTITY, &sealed)?);
    Ok(Zeroizing::new(std::str::from_utf8(&plain).map_err(|_| ApiError::internal("read the backup key", "it is damaged"))?.to_owned()))
}

/// `what` holds names, never a value.
pub fn tell(conn: &Connection, by: &str, what: &str, now: i64) -> rusqlite::Result<usize> {
    let message = format!("Backups: {what} (by {by})");
    notify::queue(conn, &json!({ "event": "backup", "kind": null, "server": null, "subject": null, "message": message, "at": now }), Some(by), now)
}

// ---- GitHub

const GITHUB: &str = "https://api.github.com";

/// Asks GitHub whether the token reaches the repository, may write to it and whether it is private. The token goes
/// only to api.github.com over TLS, without redirects; GitHub's answers are never shown or logged.
pub fn check_github(repository: &str, token: &str) -> Result<(), ApiError> {
    let agent = agent(10);
    let unreachable = |_| ApiError::new(StatusCode::BAD_GATEWAY, "github_unreachable", "GitHub could not be reached from the hub. Try again later.");
    let bearer = Zeroizing::new(format!("Bearer {token}"));
    let mut res = agent
        .get(format!("{GITHUB}/repos/{repository}"))
        .header("authorization", bearer.as_str())
        .header("accept", "application/vnd.github+json")
        .header("x-github-api-version", "2022-11-28")
        .call()
        .map_err(unreachable)?;
    let body = match res.status().is_success() {
        true => res.body_mut().with_config().limit(1 << 20).read_to_string().ok().and_then(|b| serde_json::from_str(&b).ok()).unwrap_or(Value::Null),
        false => Value::Null,
    };
    judge_repository(repository, res.status().as_u16(), limited(&res), &body)?;
    // A release without a tag: GitHub refuses it with 422 only to a token that may write, so nothing is made.
    let res = agent
        .post(format!("{GITHUB}/repos/{repository}/releases"))
        .header("authorization", bearer.as_str())
        .header("accept", "application/vnd.github+json")
        .header("x-github-api-version", "2022-11-28")
        .header("content-type", "application/json")
        .send("{}")
        .map_err(unreachable)?;
    judge_write(repository, res.status().as_u16(), limited(&res))
}

fn agent(secs: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(secs)))
        .http_status_as_error(false)
        .https_only(true)
        .max_redirects(0)
        .user_agent("temuku")
        .build()
        .into()
}

/// `call_github`, or a fake one in the tests.
pub type GitHub = Box<dyn Fn(&str, &str, &str, Option<&Value>) -> Result<(u16, Value), String> + Send + Sync>;

/// One call of the GitHub API for the backups: the release of a day, its assets, old releases and their tags. Metadata
/// only, the dumps go from the server to GitHub. As above: api.github.com only, TLS, no redirects. Returns the status and
/// the JSON answer (Null when there is none), which the caller reads and never shows. Also the calls of `github_app`; an
/// empty token sends none, as the conversion of an App manifest wants.
pub fn call_github(method: &str, path: &str, token: &str, body: Option<&Value>) -> Result<(u16, Value), String> {
    fn headers<B>(r: ureq::RequestBuilder<B>, bearer: &str) -> ureq::RequestBuilder<B> {
        let r = r.header("accept", "application/vnd.github+json").header("x-github-api-version", "2022-11-28");
        if bearer.is_empty() { r } else { r.header("authorization", bearer) }
    }
    let bearer = Zeroizing::new(if token.is_empty() { String::new() } else { format!("Bearer {token}") });
    let (agent, url) = (agent(30), format!("{GITHUB}{path}"));
    let sent = match method {
        "GET" => headers(agent.get(&url), &bearer).call(),
        "DELETE" => headers(agent.delete(&url), &bearer).call(),
        _ => headers(agent.post(&url), &bearer).header("content-type", "application/json").send(body.map(Value::to_string).unwrap_or_default()),
    };
    let mut res = sent.map_err(|_| "GitHub could not be reached from the hub.".to_string())?;
    let body = res.body_mut().with_config().limit(4 << 20).read_to_string().ok().and_then(|b| serde_json::from_str(&b).ok()).unwrap_or(Value::Null);
    Ok((res.status().as_u16(), body))
}

/// `upload_github`, or a fake one in the tests.
pub type Upload = Box<dyn Fn(&str, &str, &File) -> Result<(u16, Value), String> + Send + Sync>;

/// Sends a file, encrypted already, to a release. uploads.github.com only, otherwise as above.
pub fn upload_github(path: &str, token: &str, file: &File) -> Result<(u16, Value), String> {
    let bearer = Zeroizing::new(format!("Bearer {token}"));
    let mut res = agent(900)
        .post(format!("https://uploads.github.com{path}"))
        .header("authorization", bearer.as_str())
        .header("accept", "application/vnd.github+json")
        .header("x-github-api-version", "2022-11-28")
        .header("content-type", "application/octet-stream")
        .send(file)
        .map_err(|_| "The upload from the hub to GitHub broke off.".to_string())?;
    let body = res.body_mut().with_config().limit(1 << 20).read_to_string().ok().and_then(|b| serde_json::from_str(&b).ok()).unwrap_or(Value::Null);
    Ok((res.status().as_u16(), body))
}

fn limited<B>(res: &ureq::http::Response<B>) -> bool {
    // A secondary limit sends retry-after instead.
    res.headers().get("x-ratelimit-remaining").is_some_and(|v| v == "0") || res.headers().contains_key("retry-after") || res.status().as_u16() == 429
}

fn refused(repository: &str, status: u16, limited: bool) -> ApiError {
    match status {
        401 => ApiError::bad("github_token_refused", "GitHub does not accept this token. Check that you copied all of it and that it has not expired."),
        _ if limited => ApiError::new(StatusCode::BAD_GATEWAY, "github_busy", "GitHub takes no more calls from this hub for now. Try again in a few minutes."),
        301 | 302 | 307 | 308 => ApiError::bad("repository_moved", format!("{repository} was renamed or moved on GitHub. Write its current name.")),
        _ => ApiError::new(StatusCode::BAD_GATEWAY, "github_failed", format!("GitHub answered with HTTP {status}. Try again later.")),
    }
}

fn missing_rights(repository: &str) -> ApiError {
    ApiError::bad("missing_rights", format!("This token may not write to {repository}. Give it the permission Contents: read and write on this repository."))
}

fn judge_repository(repository: &str, status: u16, limited: bool, body: &Value) -> Result<(), ApiError> {
    match status {
        200 if body.is_null() => Err(refused(repository, status, limited)),
        200 if body["private"] != true => Err(ApiError::bad("public_repository", format!("{repository} is public. Backups go only to a private repository."))),
        200 if body["permissions"]["push"] == false => Err(missing_rights(repository)),
        200 => Ok(()),
        403 | 404 if !limited => Err(ApiError::bad(
            "repository_not_found",
            format!("GitHub finds no repository {repository} for this token. Check the name, and that the token has access to this repository."),
        )),
        _ => Err(refused(repository, status, limited)),
    }
}

fn judge_write(repository: &str, status: u16, limited: bool) -> Result<(), ApiError> {
    match status {
        422 => Ok(()),
        403 | 404 if !limited => Err(missing_rights(repository)),
        _ => Err(refused(repository, status, limited)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_tokens() {
        for good in ["acme/backups", "a/b", "my-org/db.backups_2", "A1/.github"] {
            assert!(repository_ok(good), "{good}");
        }
        let long = format!("acme/{}", "x".repeat(101));
        for bad in ["acme", "/b", "a/", "-acme/b", "acme-/b", "acme/b/c", "acme/..", "acme/.", "ac me/b", "acme/b?x=1", "acme/b#", "acme/%2e", long.as_str()] {
            assert!(!repository_ok(bad), "{bad}");
        }
        assert!(token_ok("github_pat_11ABCDEFG0_abcdefXYZ123"));
        for bad in ["ghp_abcdef123456", "github_pat_", "github_pat_abc def", "github_pat_abc\nx", "token"] {
            assert!(!token_ok(bad), "{bad}");
        }
        assert!(!token_ok(&format!("github_pat_{}", "a".repeat(250))));
    }

    #[test]
    fn what_github_answers_means() {
        let code = |r: Result<(), ApiError>| r.err().map(|e| e.code);
        let private = json!({ "private": true, "permissions": { "push": true } });
        assert_eq!(code(judge_repository("a/b", 200, false, &private)), None);
        assert_eq!(code(judge_repository("a/b", 200, false, &json!({ "private": true }))), None, "write is checked next");
        assert_eq!(code(judge_repository("a/b", 200, false, &json!({ "private": false }))), Some("public_repository"));
        assert_eq!(code(judge_repository("a/b", 200, false, &json!({ "private": "yes" }))), Some("public_repository"));
        assert_eq!(code(judge_repository("a/b", 200, false, &Value::Null)), Some("github_failed"), "an answer that cannot be read");
        assert_eq!(code(judge_repository("a/b", 200, false, &json!({ "private": true, "permissions": { "push": false } }))), Some("missing_rights"));
        assert_eq!(code(judge_repository("a/b", 401, false, &Value::Null)), Some("github_token_refused"));
        assert_eq!(code(judge_repository("a/b", 404, false, &Value::Null)), Some("repository_not_found"));
        assert_eq!(code(judge_repository("a/b", 403, true, &Value::Null)), Some("github_busy"));
        assert_eq!(code(judge_repository("a/b", 301, false, &Value::Null)), Some("repository_moved"));
        assert_eq!(code(judge_repository("a/b", 500, false, &Value::Null)), Some("github_failed"));
        assert_eq!(code(judge_write("a/b", 422, false)), None);
        assert_eq!(code(judge_write("a/b", 403, false)), Some("missing_rights"));
        assert_eq!(code(judge_write("a/b", 404, false)), Some("missing_rights"));
        assert_eq!(code(judge_write("a/b", 401, false)), Some("github_token_refused"));
        assert_eq!(code(judge_write("a/b", 429, true)), Some("github_busy"));
        assert_eq!(code(judge_write("a/b", 201, false)), Some("github_failed"));
    }
}
