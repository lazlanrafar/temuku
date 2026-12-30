//! The DNS records of a domain in Cloudflare: one click adds what the DNS dialog shows, DNS only, with the token an admin
//! saved (Zone Read and DNS Edit). A name that already has another record keeps it.
use crate::{
    api::{ApiError, Body},
    audit, deploy, deployer, monitor, notify, auth::User, App, Shared,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};

use serde::Deserialize;
use serde_json::{json, Value};
use temuku_age::Zeroizing;

const CLOUDFLARE: &str = "https://api.cloudflare.com/client/v4";

/// `call`, or a Cloudflare of their own in the tests.
pub type Cloudflare = Box<dyn Fn(&str, &str, Option<&Value>) -> Result<(u16, Value), String> + Send + Sync>;

/// One call of the Cloudflare API, a POST with a body and a GET without: api.cloudflare.com only, TLS, no redirects. Its
/// answers are read, never shown.
pub fn call(path: &str, token: &str, body: Option<&Value>) -> Result<(u16, Value), String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(15)))
        .http_status_as_error(false)
        .https_only(true)
        .max_redirects(0)
        .user_agent("temuku")
        .build()
        .into();
    let bearer = Zeroizing::new(format!("Bearer {token}"));
    let url = format!("{CLOUDFLARE}{path}");
    let sent = match body {
        None => agent.get(&url).header("authorization", bearer.as_str()).call(),
        Some(body) => agent.post(&url).header("authorization", bearer.as_str()).header("content-type", "application/json").send(body.to_string()),
    };
    let mut res = sent.map_err(|_| "Cloudflare could not be reached from the hub.".to_string())?;
    let body = res.body_mut().with_config().limit(4 << 20).read_to_string().ok().and_then(|b| serde_json::from_str(&b).ok()).unwrap_or(Value::Null);
    Ok((res.status().as_u16(), body))
}

fn ask(app: &App, token: &str, path: &str, body: Option<&Value>) -> Result<Value, ApiError> {
    let (status, answer) = (app.cloudflare)(path, token, body)
        .map_err(|message| ApiError::new(StatusCode::BAD_GATEWAY, "cloudflare_unreachable", &message))?;
    match status {
        200 if answer["success"] == true => Ok(answer["result"].clone()),
        400 | 401 | 403 => Err(ApiError::bad("cloudflare_token_refused", "Cloudflare refused this token. It needs Zone Read and DNS Edit on the zones of your domains.")),
        _ => Err(ApiError::new(StatusCode::BAD_GATEWAY, "cloudflare_failed", "Cloudflare did not do it. Try again later.")),
    }
}

#[derive(Deserialize)]
pub struct Token {
    token: String,
}

/// Saves the token after Cloudflare showed it a zone; '' forgets it.
pub async fn save(State(app): State<Shared>, Extension(user): Extension<User>, Body(body): Body<Token>) -> Result<StatusCode, ApiError> {
    let token = body.token.trim().to_owned();
    if token.len() > 256 || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)) {
        return Err(ApiError::bad("invalid_cloudflare_token", "Copy the whole API token from Cloudflare."));
    }
    app.blocking(move |app| {
        if !token.is_empty() && ask(app, &token, "/zones?per_page=1", None)?.as_array().is_none_or(Vec::is_empty) {
            return Err(ApiError::bad("cloudflare_no_zone", "This token sees no zone. Give it Zone Read and DNS Edit on the zones of your domains."));
        }
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        tx.execute("UPDATE settings SET cloudflare_token = ?", [notify::sealed(app, &tx, "cloudflare_token", &token)?])?;
        audit::note(&tx, &user, "changed the Cloudflare token", app.now())?;
        Ok(tx.commit()?)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct Domain {
    // Missing reads as no such domain, after the app itself was found.
    #[serde(default)]
    domain: String,
}

/// Adds the A and AAAA records that lead the domain to its server, then has the deployer look at it again.
pub async fn add(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>, Body(body): Body<Domain>) -> Result<Json<Value>, ApiError> {
    app.blocking(move |app| {
        let conn = app.conn();
        let row = deploy::find(&conn, &user, &id)?;
        if !row.config.domains.contains(&body.domain) {
            return Err(ApiError::bad("unknown_domain", "This app has no such domain."));
        }
        let addresses = monitor::server(&conn, &row.server_id)?.addresses();
        let stored = conn.query_row("SELECT cloudflare_token FROM settings", [], |r| r.get(0))?;
        let token = Zeroizing::new(notify::revealed(app, &conn, "cloudflare_token", stored)?);
        if token.is_empty() {
            return Err(ApiError::conflict("cloudflare_not_set", "Save a Cloudflare API token in the hub settings first."));
        }
        if addresses.is_empty() {
            return Err(ApiError::conflict("no_address", "The address of this server is not known yet. Set it in its settings."));
        }
        drop(conn);
        let added = put_records(app, &token, &body.domain, &addresses)?;
        // The deployer looks again soon by itself; an older or offline one is no reason to fail what is done.
        let _ = deployer::check_domains(app, &row.server_id, row.slug);
        Ok(Json(json!({ "added": added })))
    })
    .await
}

/// Returns how many records it made. A name with another A, AAAA or CNAME record is left alone and refused.
fn put_records(app: &App, token: &str, domain: &str, addresses: &[String]) -> Result<usize, ApiError> {
    let labels: Vec<&str> = domain.trim_start_matches("*.").split('.').collect();
    let zone = (0..labels.len().saturating_sub(1))
        .map(|i| labels[i..].join("."))
        .find_map(|name| match ask(app, token, &format!("/zones?name={name}&per_page=1"), None) {
            Ok(found) => found[0]["id"].as_str().map(|id| Ok(id.to_owned())),
            Err(e) => Some(Err(e)),
        })
        .transpose()?
        .ok_or_else(|| ApiError::conflict("cloudflare_no_zone", &format!("None of the zones this token sees holds {domain}.")))?;
    let found = ask(app, token, &format!("/zones/{zone}/dns_records?name={domain}&per_page=100"), None)?;
    let wanted: Vec<(&str, &str)> = addresses.iter().map(|a| (if a.contains(':') { "AAAA" } else { "A" }, a.as_str())).collect();
    let existing: Vec<(String, String)> = found
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| Some((r["type"].as_str()?.to_owned(), r["content"].as_str()?.to_owned())))
        .filter(|(kind, _)| matches!(kind.as_str(), "A" | "AAAA" | "CNAME"))
        .collect();
    let other: Vec<String> = existing.iter().filter(|(k, c)| !wanted.contains(&(k.as_str(), c.as_str()))).map(|(k, c)| format!("{k} {c}")).collect();
    if !other.is_empty() {
        let message = format!("{domain} already has {} in Cloudflare. Temuku leaves it as it is: change it there.", other.join(", "));
        return Err(ApiError::conflict("dns_record_exists", &message));
    }
    let missing: Vec<&(&str, &str)> = wanted.iter().filter(|(k, c)| !existing.iter().any(|(ek, ec)| ek == k && ec == c)).collect();
    for (kind, content) in &missing {
        let record = json!({ "type": kind, "name": domain, "content": content, "proxied": false, "ttl": 1, "comment": "Added by Temuku" });
        ask(app, token, &format!("/zones/{zone}/dns_records"), Some(&record))?;
    }
    Ok(missing.len())
}

