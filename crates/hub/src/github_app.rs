//! Backups through a GitHub App instead of a pasted token. The owner makes the App with one click (GitHub's manifest
//! flow), on their own account or an organization, and installs it on the backup repository. No service of Temuku sits
//! in between: the hub keeps the App's private key sealed in the vault, and makes a token of one hour for each run, for
//! the backup repository only, which is never kept.
//!
//! GitHub sends the owner back to pages of the web app, never to /api: the session cookie is SameSite=Strict, so the
//! page finishes each step with a call of its own.
use crate::{
    api::{ApiError, Body},
    auth::{self, User},
    backups::{self, Target},
    deploy, lock, oauth, vault, App, Shared,
};
use axum::{extract::State, http::StatusCode, Extension, Json};
use aws_lc_rs::{
    rand::SystemRandom,
    signature::{RsaKeyPair, RSA_PKCS1_SHA256},
};
use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use temuku_age::Zeroizing;
use temuku_proto::deploy::check::{job_token, repository as repository_ok};

const KEY: &str = "settings.backup_app_key";
const STATE_SECS: i64 = 600;
const GITHUB: &str = "https://github.com";

/// Each manifest flow that an admin started, by its state: the admin, when, and the organization ('' for their own
/// account).
pub type States = HashMap<String, (String, i64, String)>;

/// What a run needs to make its token.
#[derive(Clone)]
pub struct Installation {
    pub id: i64,
    pub installation: i64,
    /// The App's private key in PEM.
    pub key: Zeroizing<String>,
}

// ---- runs

/// Through the GitHub App: a token of one hour for the backup repository only, made now and never kept. `write`: a
/// backup, which makes and deletes releases; a restore and the weekly test only download.
pub async fn ready(app: &Shared, target: &mut Target, write: bool) -> Result<(), String> {
    let Some(installation) = target.app.clone() else { return Ok(()) };
    let name = target.repository.split_once('/').map_or("", |(_, name)| name).to_owned();
    let scope = json!({ "repositories": [name], "permissions": { "contents": if write { "write" } else { "read" } } });
    target.token = app.blocking(move |app| Ok(token_of(app, &installation, &scope))).await.map_err(|e| e.message)??;
    Ok(())
}

/// A token of the installation for `scope`. GitHub's answer is checked like any other input.
fn token_of(app: &App, i: &Installation, scope: &Value) -> Result<Zeroizing<String>, String> {
    let jwt = jwt(&i.key, i.id, app.now())?;
    let (status, answer) = (app.github)("POST", &format!("/app/installations/{}/access_tokens", i.installation), &jwt, Some(scope))?;
    match status {
        201 => answer["token"].as_str().filter(|t| t.starts_with("ghs_") && job_token(t)).map(|t| Zeroizing::new(t.to_owned())).ok_or_else(|| "GitHub's answer about the token cannot be read.".into()),
        401 | 404 => Err("GitHub no longer knows the GitHub App of the backups or its installation. Connect GitHub again in the hub settings.".into()),
        422 => Err("The GitHub App may not reach the backup repository. Give it access to that repository on GitHub.".into()),
        _ => Err(format!("GitHub answered with HTTP {status} when the hub asked for a token. The next backup tries again.")),
    }
}

// ---- routes

#[derive(Deserialize)]
pub struct Start {
    #[serde(default)]
    organization: String,
}

/// The page on GitHub and the manifest that the web app posts there, with a state of 10 minutes for this admin.
pub async fn start(State(app): State<Shared>, Extension(user): Extension<User>, Body(body): Body<Start>) -> Result<Json<Value>, ApiError> {
    let org = body.organization.trim().to_owned();
    if !org.is_empty() && !repository_ok(&format!("{org}/x")) {
        return Err(ApiError::bad("invalid_organization", "Write the organization as its name on GitHub, for example acme."));
    }
    let url = app.public_url()?.to_owned();
    let Some(host) = url.strip_prefix("https://").map(|h| h.replace(':', "-")) else {
        return Err(ApiError::conflict("public_url_not_https", "GitHub sends you back only to an https address. Set TEMUKU_PUBLIC_URL to one, or use a token instead."));
    };
    app.blocking(move |app| {
        only_one(&app.conn())?;
        let (state, now) = (auth::random_hex(32), app.now());
        let mut states = lock(&app.github_states);
        states.retain(|_, s| now - s.1 < STATE_SECS);
        states.insert(state.clone(), (user.id.clone(), now, org.clone()));
        drop(states);
        // GitHub allows 34 characters and wants the name unique on all of GitHub: the random part keeps two hubs of one
        // host apart.
        let name: String = format!("Temuku backups {} {host}", auth::random_hex(2)).chars().take(34).collect();
        let manifest = json!({
            "name": name.trim_end_matches(['.', '-', ' ']),
            "url": url,
            "redirect_url": format!("{url}/settings?section=backups&github=created"),
            "setup_url": format!("{url}/settings?section=backups&github=installed"),
            "setup_on_update": true,
            "public": false,
            "default_permissions": { "contents": "write", "metadata": "read" },
            "default_events": [],
            "hook_attributes": { "url": url, "active": false },
        });
        let page = match org.as_str() {
            "" => format!("{GITHUB}/settings/apps/new?state={state}"),
            org => format!("{GITHUB}/organizations/{org}/settings/apps/new?state={state}"),
        };
        Ok(Json(json!({ "url": page, "manifest": manifest.to_string(), "state": state })))
    })
    .await
}

#[derive(Deserialize)]
pub struct Created {
    code: String,
    state: String,
}

/// GitHub made the App: the hub trades the code for its id, slug and private key, and the page goes on to install it.
pub async fn created(State(app): State<Shared>, Extension(user): Extension<User>, Body(body): Body<Created>) -> Result<Json<Value>, ApiError> {
    let org = take_state(&app, &user, &body.state)?;
    let code = body.code;
    if !(1..=100).contains(&code.len()) || !code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return Err(ApiError::bad("invalid_code", "GitHub's answer cannot be read. Start again."));
    }
    app.blocking(move |app| {
        only_one(&app.conn())?;
        // Before the database is locked: GitHub may take seconds. The code works once, for an hour, without a token.
        let (status, answer) = (app.github)("POST", &format!("/app-manifests/{code}/conversions"), "", None).map_err(failed)?;
        if status != 201 {
            return Err(failed(format!("GitHub did not hand over the new App (HTTP {status}). Start again.")));
        }
        let id = answer["id"].as_i64().filter(|n| *n > 0);
        let slug = answer["slug"].as_str().filter(|s| slug_ok(s));
        let pem = answer["pem"].as_str().filter(|p| signer(p).is_ok());
        let (Some(id), Some(slug), Some(pem)) = (id, slug, pem) else { return Err(failed("GitHub's answer about the new App cannot be read. Start again.".into())) };
        // The answer holds a client secret and a webhook secret too: nothing here needs them, so they are not kept.
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let sealed = vault::seal(app, &tx, KEY, pem.as_bytes())?;
        tx.execute(
            "UPDATE settings SET backup_app_id = ?, backup_app_slug = ?, backup_app_org = ?, backup_app_key = ?, backup_installation = NULL",
            params![id, slug, org, sealed],
        )?;
        let by = deploy::actor(&tx, &user)?;
        backups::tell(&tx, &by, &format!("the GitHub App {slug} was made"), app.now())?;
        crate::audit::note(&tx, &user, "made the GitHub App of the backups", app.now())?;
        tx.commit()?;
        Ok(Json(json!({ "install_url": format!("{GITHUB}/apps/{slug}/installations/new") })))
    })
    .await
}

#[derive(Deserialize)]
pub struct Installed {
    /// From GitHub's return; without it, the installation kept before, to pick another repository.
    installation_id: Option<i64>,
    /// The one the owner picked; without it, the only private repository of the installation.
    repository: Option<String>,
}

/// GitHub installed the App: the installation is kept once it proves to be one of this hub's App, and its repositories
/// are shown. Right after an install one private repository is taken at once; with more the owner picks one.
pub async fn installed(State(app): State<Shared>, Extension(user): Extension<User>, Body(body): Body<Installed>) -> Result<Json<Value>, ApiError> {
    let repository = body.repository.map(|r| r.trim().to_owned());
    if body.installation_id.is_some_and(|id| id <= 0) || repository.as_deref().is_some_and(|r| !repository_ok(r)) {
        return Err(ApiError::bad("invalid_installation", "GitHub's answer cannot be read. Install the App again."));
    }
    app.blocking(move |app| {
        let made = app_key(app, &app.conn())?;
        let (id, key) = made.ok_or_else(|| ApiError::conflict("no_github_app", "Connect GitHub from these settings first."))?;
        let kept: Option<i64> = app.conn().query_row("SELECT backup_installation FROM settings", [], |r| r.get(0))?;
        let installation = body.installation_id.or(kept).ok_or_else(|| ApiError::conflict("not_installed", "Install the GitHub App on GitHub first."))?;
        let installation = Installation { id, installation, key };
        let jwt = jwt(&installation.key, id, app.now()).map_err(failed)?;
        // Only an installation of this hub's own App answers to its key: a link with somebody else's is refused here.
        match (app.github)("GET", &format!("/app/installations/{}", installation.installation), &jwt, None).map_err(failed)?.0 {
            200 => {}
            404 => return Err(ApiError::bad("foreign_installation", "This installation does not belong to the GitHub App of this hub.")),
            status => return Err(failed(format!("GitHub answered with HTTP {status}. Try again later."))),
        }
        let token = token_of(app, &installation, &json!({ "permissions": { "metadata": "read" } })).map_err(failed)?;
        // shortcut: the first 100 repositories of the installation, page through them when an owner gives the App more.
        let (status, list) = (app.github)("GET", "/installation/repositories?per_page=100", &token, None).map_err(failed)?;
        if status != 200 {
            return Err(failed(format!("GitHub answered with HTTP {status}. Try again later.")));
        }
        let repositories: Vec<Value> = list["repositories"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| Some(json!({ "full_name": r["full_name"].as_str().filter(|n| repository_ok(n))?, "private": r["private"] == true })))
            .collect();
        let chosen = match &repository {
            Some(name) => match repositories.iter().find(|r| r["full_name"] == name.as_str()) {
                Some(r) if r["private"] == true => Some(name.clone()),
                Some(_) => return Err(ApiError::bad("public_repository", format!("{name} is public. Backups go only to a private repository."))),
                None => return Err(ApiError::bad("repository_not_found", format!("The GitHub App may not reach {name}. Give it access to that repository on GitHub."))),
            },
            None if body.installation_id.is_some() => match repositories.iter().filter(|r| r["private"] == true).collect::<Vec<_>>()[..] {
                [one] => one["full_name"].as_str().map(str::to_owned),
                _ => None,
            },
            // Only the list, to pick another one.
            None => None,
        };
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        tx.execute("UPDATE settings SET backup_installation = ?", [&installation.installation])?;
        if let Some(repository) = &chosen {
            backups::keep(app, &tx, &user, repository, None)?;
        }
        tx.commit()?;
        Ok(Json(json!({ "repositories": repositories, "settings": backups::load(&conn)? })))
    })
    .await
}

/// Uninstalls the App, best effort, and forgets it. Only its owner can delete the App on GitHub: the answer says where.
pub async fn disconnect(State(app): State<Shared>, Extension(user): Extension<User>) -> Result<Json<Value>, ApiError> {
    app.blocking(move |app| {
        let (slug, org, installation): (String, String, Option<i64>) =
            app.conn().query_row("SELECT backup_app_slug, backup_app_org, backup_installation FROM settings", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        if slug.is_empty() {
            return Err(ApiError::conflict("no_github_app", "This hub has no GitHub App for the backups."));
        }
        let made = app_key(app, &app.conn())?;
        if let (Some(installation), Some((id, key))) = (installation, made) {
            if let Ok(jwt) = jwt(&key, id, app.now()) {
                let _ = (app.github)("DELETE", &format!("/app/installations/{installation}"), &jwt, None);
            }
        }
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        tx.execute("UPDATE settings SET backup_app_id = NULL, backup_app_slug = '', backup_app_org = '', backup_app_key = NULL, backup_installation = NULL", [])?;
        let by = deploy::actor(&tx, &user)?;
        backups::tell(&tx, &by, &format!("the GitHub App {slug} was disconnected"), app.now())?;
        crate::audit::note(&tx, &user, "disconnected the GitHub App of the backups", app.now())?;
        tx.commit()?;
        let page = match org.as_str() {
            "" => format!("{GITHUB}/settings/apps/{slug}"),
            org => format!("{GITHUB}/organizations/{org}/settings/apps/{slug}"),
        };
        Ok(Json(json!({ "app_url": page, "settings": backups::load(&conn)? })))
    })
    .await
}

// ---- helpers

fn failed(message: String) -> ApiError {
    ApiError::new(StatusCode::BAD_GATEWAY, "github_failed", message)
}

/// One App per hub: a second one would leave the first behind on GitHub.
fn only_one(conn: &Connection) -> Result<(), ApiError> {
    let slug: String = conn.query_row("SELECT backup_app_slug FROM settings", [], |r| r.get(0))?;
    match slug.is_empty() {
        true => Ok(()),
        false => Err(ApiError::conflict("github_app_exists", "This hub has a GitHub App for the backups already. Disconnect it first.")),
    }
}

/// The state of a flow that this admin started here less than 10 minutes ago, used once.
fn take_state(app: &App, user: &User, state: &str) -> Result<String, ApiError> {
    let found = lock(&app.github_states).remove(state);
    match found {
        Some((by, at, org)) if by == user.id && app.now() - at < STATE_SECS => Ok(org),
        _ => Err(ApiError::bad("github_state", "This answer of GitHub does not belong to a connection started here in the last 10 minutes. Start again.")),
    }
}

fn slug_ok(slug: &str) -> bool {
    (1..=100).contains(&slug.len()) && slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The App's id and private key, once these settings made one.
fn app_key(app: &App, conn: &Connection) -> Result<Option<(i64, Zeroizing<String>)>, ApiError> {
    let (id, sealed): (Option<i64>, Option<Vec<u8>>) = conn.query_row("SELECT backup_app_id, backup_app_key FROM settings", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let (Some(id), Some(sealed)) = (id, sealed) else { return Ok(None) };
    Ok(Some((id, open_key(app, conn, &sealed)?)))
}

pub fn open_key(app: &App, conn: &Connection, sealed: &[u8]) -> Result<Zeroizing<String>, ApiError> {
    let plain = Zeroizing::new(vault::open(app, conn, KEY, sealed)?);
    Ok(Zeroizing::new(std::str::from_utf8(&plain).map_err(|_| ApiError::internal("read the key of the GitHub App", "it is damaged"))?.to_owned()))
}

/// GitHub gives the private key as PKCS#1 in PEM, whose DER ring reads.
fn signer(pem: &str) -> Result<RsaKeyPair, String> {
    let unreadable = || "The private key of the GitHub App cannot be read. Disconnect it and connect GitHub again.".to_string();
    let inner = pem.trim().strip_prefix("-----BEGIN RSA PRIVATE KEY-----").and_then(|p| p.strip_suffix("-----END RSA PRIVATE KEY-----")).ok_or_else(unreadable)?;
    // Standard base64 with line breaks and padding, read by the base64url decoder of `oauth`.
    let text = Zeroizing::new(inner.chars().filter(|c| !c.is_whitespace() && *c != '=').map(|c| match c { '+' => '-', '/' => '_', c => c }).collect::<String>());
    let der = Zeroizing::new(oauth::unbase64(&text).ok_or_else(unreadable)?);
    RsaKeyPair::from_der(&der).map_err(|_| unreadable())
}

/// The JWT of the App (RS256), for 9 minutes from a minute ago: GitHub allows 10, and clocks differ.
fn jwt(pem: &str, id: i64, now: i64) -> Result<String, String> {
    let key = signer(pem)?;
    let claims = json!({ "iat": now - 60, "exp": now + 540, "iss": id.to_string() });
    let signed = format!("{}.{}", oauth::base64(br#"{"alg":"RS256","typ":"JWT"}"#), oauth::base64(claims.to_string().as_bytes()));
    let mut signature = vec![0; key.public_modulus_len()];
    key.sign(&RSA_PKCS1_SHA256, &SystemRandom::new(), signed.as_bytes(), &mut signature).map_err(|_| "The hub could not sign with the key of the GitHub App.".to_string())?;
    Ok(format!("{signed}.{}", oauth::base64(&signature)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::signature::{KeyPair, UnparsedPublicKey, RSA_PKCS1_2048_8192_SHA256};

    /// Made for these tests only (openssl genrsa 2048); it opens nothing.
    const TEST_KEY: &str = include_str!("tests/github_app_key.pem");

    #[test]
    fn the_jwt_is_what_github_asks_for_and_verifies() {
        let token = jwt(TEST_KEY, 42, 1_000_000).unwrap();
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let read = |p: &str| serde_json::from_slice::<Value>(&oauth::unbase64(p).unwrap()).unwrap();
        assert_eq!(read(parts[0]), json!({ "alg": "RS256", "typ": "JWT" }));
        assert_eq!(read(parts[1]), json!({ "iat": 999_940, "exp": 1_000_540, "iss": "42" }));
        let public = signer(TEST_KEY).unwrap().public_key().as_ref().to_vec();
        let signed = format!("{}.{}", parts[0], parts[1]);
        let signature = oauth::unbase64(parts[2]).unwrap();
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, &public).verify(signed.as_bytes(), &signature).unwrap();
        assert!(UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, &public).verify(b"other", &signature).is_err());
    }

    #[test]
    fn only_a_pkcs1_pem_is_a_key() {
        assert!(signer(TEST_KEY).is_ok());
        assert!(signer(&TEST_KEY.replace("RSA PRIVATE", "PRIVATE")).is_err());
        assert!(signer("-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----").is_err());
        assert!(slug_ok("temuku-backups-ab12-hub") && !slug_ok("") && !slug_ok("a/b") && !slug_ok("A") && !slug_ok(&"a".repeat(101)));
    }
}
