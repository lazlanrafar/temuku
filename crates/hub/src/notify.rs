//! Outgoing calls: Telegram, the webhook and the ping URL. Blocking, so only ever on their own thread or the blocking pool.
//! Each URL holds a secret, so errors here never include one.
use crate::{api::ApiError, vault, App};
use axum::http::Uri;
use rusqlite::{params, types::Value as Sql, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::time::Duration;

/// Seconds to wait after each failed send; after the last one the message is dropped.
const RETRY_AFTER: [i64; 5] = [10, 60, 300, 900, 3600];

fn agent(redirects: u32) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .http_status_as_error(false)
        .max_redirects(redirects)
        .build()
        .into()
}

pub fn send_telegram(api: &str, token: &str, chat_id: &str, text: &str) -> Result<(), String> {
    let body = json!({ "chat_id": chat_id, "text": text }).to_string();
    let mut res = agent(0)
        .post(format!("{api}/bot{token}/sendMessage"))
        .header("content-type", "application/json")
        .send(body)
        .map_err(|_| "Telegram could not be reached from the hub".to_string())?;
    if res.status().is_success() {
        return Ok(());
    }
    let reason = res
        .body_mut()
        .with_config()
        .limit(64 * 1024)
        .read_to_string()
        .ok()
        .and_then(|b| serde_json::from_str::<Value>(&b).ok())
        .and_then(|v| v["description"].as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("HTTP {}", res.status().as_u16()));
    Err(format!("Telegram refused the message: {}", reason.replace(token, "***")))
}

/// Columns of `settings` that hold a secret. They are sealed like env values, so a copy of the database alone holds none.
/// Not set is '', a sealed value is a blob, and text is a value from before 1.2.0 that `seal_settings` seals at the start.
pub const SECRETS: [&str; 4] = ["telegram_token", "webhook_url", "ping_url", "cloudflare_token"];

/// The value of one of the `SECRETS` to store: '' stays '' so that `<> ''` still tells whether it is set.
pub fn sealed(app: &App, conn: &Connection, column: &str, plain: &str) -> Result<Sql, ApiError> {
    if plain.is_empty() {
        return Ok(Sql::Text(String::new()));
    }
    Ok(Sql::Blob(vault::seal(app, conn, &format!("settings.{column}"), plain.as_bytes())?))
}

pub fn revealed(app: &App, conn: &Connection, column: &str, stored: Sql) -> Result<String, ApiError> {
    match stored {
        Sql::Blob(sealed) => String::from_utf8(vault::open(app, conn, &format!("settings.{column}"), &sealed)?).map_err(|e| ApiError::internal("decrypt", e)),
        Sql::Text(plain) => Ok(plain),
        _ => Ok(String::new()),
    }
}

pub fn secret(app: &App, column: &str) -> Result<String, ApiError> {
    let conn = app.conn();
    let stored = conn.query_row(&format!("SELECT {column} FROM settings"), [], |r| r.get(0))?;
    revealed(app, &conn, column, stored)
}

/// Seals what an older hub stored as text.
pub fn seal_settings(app: &App) -> Result<(), ApiError> {
    let conn = app.conn();
    for column in SECRETS {
        let plain: Option<String> = conn.query_row(&format!("SELECT {column} FROM settings WHERE typeof({column}) = 'text' AND {column} <> ''"), [], |r| r.get(0)).optional()?;
        if let Some(plain) = plain {
            conn.execute(&format!("UPDATE settings SET {column} = ?"), [sealed(app, &conn, column, &plain)?])?;
        }
    }
    Ok(())
}

pub fn telegram_settings(app: &App) -> Result<Option<(String, String)>, ApiError> {
    let chat_id: Option<String> = app.conn().query_row("SELECT telegram_chat_id FROM settings WHERE telegram_token <> '' AND telegram_chat_id <> ''", [], |r| r.get(0)).optional()?;
    chat_id.map(|chat_id| Ok((secret(app, "telegram_token")?, chat_id))).transpose()
}

pub fn webhook_url(app: &App) -> Result<Option<String>, ApiError> {
    Ok(Some(secret(app, "webhook_url")?).filter(|url| !url.is_empty()))
}

/// Messages of one source that wait on one channel. What is too much stands in the history only.
const MAX_WAITING: i64 = 50;

/// Puts a message into the outbox of every channel that is set up, in the caller's transaction. Returns how many that are.
/// `who` caused it. An alert has nobody: it goes before all others and is never left out.
pub fn queue(conn: &Connection, event: &Value, who: Option<&str>, now: i64) -> rusqlite::Result<usize> {
    conn.prepare_cached(
        "INSERT INTO outbox (channel, event, next_at, who)
         SELECT channel, ?1, ?2, ?3 FROM (
           SELECT 'telegram' AS channel FROM settings WHERE telegram_token <> '' AND telegram_chat_id <> ''
           UNION ALL SELECT 'webhook' FROM settings WHERE webhook_url <> '') c
         WHERE ?3 IS NULL OR (SELECT count(*) FROM outbox o WHERE o.channel = c.channel AND o.who = ?3) < ?4",
    )?
    .execute(params![event.to_string(), now, who, MAX_WAITING])
}

/// The body in the form the receiver knows, told apart by its host.
fn webhook_body(url: &str, event: &Value) -> Value {
    let host = url.parse::<Uri>().ok().and_then(|u| u.host().map(str::to_ascii_lowercase)).unwrap_or_default();
    let is = |domain: &str| host == domain || host.strip_suffix(domain).is_some_and(|h| h.ends_with('.'));
    let message = event["message"].as_str().unwrap_or_default();
    if is("discord.com") || is("discordapp.com") {
        json!({ "content": message, "allowed_mentions": { "parse": [] } })
    } else if is("slack.com") {
        // Names come from agents: unescaped, <!channel> would notify everyone.
        json!({ "text": message.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;") })
    } else {
        event.clone()
    }
}

pub fn send_webhook(url: &str, event: &Value) -> Result<(), String> {
    let res = agent(0)
        .post(url)
        .header("content-type", "application/json")
        .send(webhook_body(url, event).to_string())
        .map_err(|_| "The webhook could not be reached from the hub".to_string())?;
    match res.status() {
        s if s.is_success() => Ok(()),
        s if s.is_redirection() => Err(format!("The webhook answered with a redirect (HTTP {}), which is not followed", s.as_u16())),
        s => Err(format!("The webhook answered with HTTP {}", s.as_u16())),
    }
}

/// Sends what is due on one channel. Stops at the first failure: the next message would most likely fail too.
/// A crash between a send and its delete repeats that one message; losing it would be worse.
/// Alerts first, then one other message: a chat that gets too many refuses the next alert (Telegram: 20 a minute in a group).
pub fn drain_outbox(app: &App, channel: &str, now: i64) -> Result<(), ApiError> {
    let mut others = true;
    while others {
        let due: Option<(String, String, usize, bool)> = app
            .conn()
            .query_row("SELECT id, event, attempts, who IS NULL FROM outbox WHERE channel = ? AND next_at <= ? ORDER BY who IS NOT NULL, rowid LIMIT 1", params![channel, now], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as usize, r.get(3)?))
            })
            .optional()?;
        let Some((id, event, attempts, alert)) = due else { return Ok(()) };
        others = alert;
        let event: Value = serde_json::from_str(&event).map_err(|e| ApiError::internal("queued message", e))?;
        let sent = if channel == "webhook" {
            webhook_url(app)?.map(|url| send_webhook(&url, &event))
        } else {
            let text = event["message"].as_str().unwrap_or_default();
            telegram_settings(app)?.map(|(token, chat_id)| send_telegram(&app.telegram_api, &token, &chat_id, text))
        };
        let forget = || app.conn().execute("DELETE FROM outbox WHERE id = ?", [&id]);
        match sent {
            // The channel was turned off.
            None => {
                app.conn().execute("DELETE FROM outbox WHERE channel = ?", [&channel])?;
                return Ok(());
            }
            Some(Ok(())) => {
                forget()?;
            }
            Some(Err(e)) => {
                if let Some(wait) = RETRY_AFTER.get(attempts) {
                    eprintln!("{channel}: {e}; trying again in {wait} s");
                    app.conn().execute("UPDATE outbox SET attempts = attempts + 1, next_at = ? WHERE id = ?", params![now + wait, id])?;
                } else {
                    eprintln!("{channel}: {e}; giving up on this message");
                    forget()?;
                }
                return Ok(());
            }
        }
    }
    Ok(())
}

pub fn ping(app: &App) -> Result<(), ApiError> {
    let url = secret(app, "ping_url")?;
    if !url.is_empty() {
        match agent(3).get(url).call() {
            Ok(res) if res.status().is_success() => {}
            Ok(res) => eprintln!("ping URL: HTTP {}", res.status().as_u16()),
            Err(_) => eprintln!("ping URL: could not be reached"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_body_follows_the_host() {
        let event = json!({ "event": "opened", "message": "a <!channel> & b" });
        let discord = json!({ "content": "a <!channel> & b", "allowed_mentions": { "parse": [] } });
        for url in ["https://discord.com/api/webhooks/1/x", "https://PTB.Discord.com/api", "https://discordapp.com/api"] {
            assert_eq!(webhook_body(url, &event), discord);
        }
        assert_eq!(webhook_body("https://hooks.slack.com/services/x", &event), json!({ "text": "a &lt;!channel&gt; &amp; b" }));
        for url in ["https://evil.test/discord.com", "https://notdiscord.com/x", "https://discord.com@evil.test/", "https://slack.com.evil.test/"] {
            assert_eq!(webhook_body(url, &event), event, "{url}");
        }
    }
}
