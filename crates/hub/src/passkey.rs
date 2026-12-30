//! Passkeys (WebAuthn): a login without password or code, which the device checks with a fingerprint, face or PIN.
//! The browser hands over the public key as SPKI (`getPublicKey()`), so the hub reads no CBOR. Attestation is
//! "none": nothing about the device is signed, the session that adds a passkey is what vouches for it.
use crate::{
    api::{ApiError, Body},
    audit,
    auth::{self, User},
    App, Shared,
};
use axum::{
    extract::{Path, State},
    http::{request::Parts, StatusCode},
    response::IntoResponse,
    Extension, Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use hmac::{Hmac, Mac};
use aws_lc_rs::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_ASN1, ED25519};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Mutex};

const CHALLENGE_SECS: i64 = 300;
const MAX_PASSKEYS: i64 = 20;
const ES256: i64 = -7;
const EDDSA: i64 = -8;
/// What comes before the key in the SPKI of each kind the hub asks for.
pub const P256_SPKI: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03,
    0x42, 0x00,
];
const ED25519_SPKI: [u8; 12] = [0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
/// Flags in the authenticator data: the user was present, and the device checked who it is.
const PRESENT: u8 = 0x01;
const VERIFIED: u8 = 0x04;

/// Challenges are signed by the hub instead of stored, so strangers who ask for many fill nothing. Only the
/// used ones of logins are kept until they expire, and only after their signature checked out.
pub struct Challenges {
    key: [u8; 32],
    used: Mutex<HashMap<[u8; 16], i64>>,
}

impl Default for Challenges {
    fn default() -> Self {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).expect("the system has no random source");
        Challenges { key, used: Mutex::default() }
    }
}

impl Challenges {
    fn mac(&self, body: &[u8]) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC takes any key length");
        mac.update(body);
        mac
    }

    /// 16 random bytes, the end time, the user it is for (the start of the SHA-256 of the id, of "" for a login) and the
    /// first half of the signature.
    fn make(&self, user: &str, now: i64) -> String {
        let mut c = [0u8; 48];
        getrandom::fill(&mut c[..16]).expect("the system has no random source");
        c[16..24].copy_from_slice(&(now + CHALLENGE_SECS).to_be_bytes());
        c[24..32].copy_from_slice(&Sha256::digest(user)[..8]);
        let sig = self.mac(&c[..32]).finalize().into_bytes();
        c[32..].copy_from_slice(&sig[..16]);
        B64.encode(c)
    }

    /// The random part of a challenge this hub made for `user`, still valid.
    fn check(&self, text: &str, user: &str, now: i64) -> Option<[u8; 16]> {
        let c: [u8; 48] = B64.decode(text).ok()?.try_into().ok()?;
        self.mac(&c[..32]).verify_truncated_left(&c[32..]).ok()?;
        let ends = i64::from_be_bytes(c[16..24].try_into().ok()?);
        (ends > now && c[24..32] == Sha256::digest(user)[..8]).then(|| c[..16].try_into().ok()).flatten()
    }

    /// False when the challenge was used before: a copied answer cannot log in twice.
    fn spend(&self, random: [u8; 16], now: i64) -> bool {
        let mut used = crate::lock(&self.used);
        used.retain(|_, ends| *ends > now);
        used.insert(random, now + CHALLENGE_SECS).is_none()
    }
}

/// The origin browsers send and the id of the relying party: the public URL and its host.
fn relying_party(app: &App) -> Result<(&str, &str), ApiError> {
    let url = app.public_url()?;
    let host = url.split_once("://").map_or(url, |(_, host)| host);
    Ok((url, host.split(':').next().unwrap_or(host)))
}

fn bytes(text: &str) -> Result<Vec<u8>, ApiError> {
    B64.decode(text.trim_end_matches('=')).map_err(|_| ApiError::bad("invalid_passkey", "The browser sent a passkey that Temuku cannot read."))
}

fn denied() -> ApiError {
    ApiError::unauthorized("invalid_passkey", "This passkey did not work here. Use your password, or another passkey.")
}

#[derive(Deserialize)]
struct ClientData {
    #[serde(rename = "type")]
    kind: String,
    challenge: String,
    origin: String,
    #[serde(default, rename = "crossOrigin")]
    cross_origin: bool,
}

/// Checks what the browser signed and the authenticator data. Returns the random part of the challenge.
fn checked(app: &App, client_data: &[u8], auth_data: &[u8], kind: &str, user: &str) -> Result<[u8; 16], ApiError> {
    let (origin, rp) = relying_party(app)?;
    let data: ClientData = serde_json::from_slice(client_data).map_err(|_| denied())?;
    let random = app.passkeys.check(&data.challenge, user, app.now()).ok_or_else(denied)?;
    let flags = *auth_data.get(32).ok_or_else(denied)?;
    if data.kind != kind || data.origin != origin || data.cross_origin || auth_data[..32] != Sha256::digest(rp)[..] || flags & (PRESENT | VERIFIED) != PRESENT | VERIFIED {
        return Err(denied());
    }
    Ok(random)
}

pub async fn start(State(app): State<Shared>, user: Option<Extension<User>>) -> Result<Json<serde_json::Value>, ApiError> {
    let (_, rp) = relying_party(&app)?;
    let challenge = app.passkeys.make(user.as_ref().map_or("", |u| &u.id), app.now());
    Ok(Json(serde_json::json!({ "challenge": challenge, "rp_id": rp })))
}

// ---- the passkeys of the logged-in user

pub async fn list(State(app): State<Shared>, Extension(user): Extension<User>) -> Result<Json<serde_json::Value>, ApiError> {
    app.blocking(move |app| {
        let conn = app.conn();
        let mut stmt = conn.prepare_cached("SELECT id, name, credential, created_at, used_at FROM passkeys WHERE user_id = ? ORDER BY created_at, rowid")?;
        let all = stmt.query_map([&user.id], |r| {
            Ok(serde_json::json!({
                "id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?, "credential": B64.encode(r.get::<_, Vec<u8>>(2)?),
                "created_at": r.get::<_, i64>(3)?, "used_at": r.get::<_, Option<i64>>(4)?,
            }))
        })?;
        Ok(Json(serde_json::Value::Array(all.collect::<Result<_, _>>()?)))
    })
    .await
}

#[derive(Deserialize)]
pub struct NewPasskey {
    name: String,
    id: String,
    client_data: String,
    authenticator_data: String,
    public_key: String,
    alg: i64,
}

pub async fn add(State(app): State<Shared>, Extension(user): Extension<User>, Body(body): Body<NewPasskey>) -> Result<impl IntoResponse, ApiError> {
    let name = body.name.trim().to_owned();
    if name.is_empty() || name.chars().count() > 64 {
        return Err(ApiError::bad("invalid_name", "Give the passkey a name of 1 to 64 characters."));
    }
    let (id, client_data, auth_data, spki) = (bytes(&body.id)?, bytes(&body.client_data)?, bytes(&body.authenticator_data)?, bytes(&body.public_key)?);
    let key = match body.alg {
        ES256 if spki.len() == 91 && spki.starts_with(&P256_SPKI) => spki[26..].to_vec(),
        EDDSA if spki.len() == 44 && spki.starts_with(&ED25519_SPKI) => spki[12..].to_vec(),
        _ => return Err(ApiError::bad("unsupported_passkey", "This device made a kind of key Temuku does not take. Try another device.")),
    };
    let id_at = 37 + 16 + 2;
    let len = auth_data.get(id_at - 2..id_at).map(|l| u16::from_be_bytes([l[0], l[1]]) as usize);
    if id.is_empty() || len != Some(id.len()) || auth_data.get(id_at..id_at + id.len()) != Some(&id[..]) {
        return Err(denied());
    }
    let created = app
        .blocking(move |app| {
            checked(app, &client_data, &auth_data, "webauthn.create", &user.id).map_err(auth::not_a_logout)?;
            let conn = app.conn();
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM passkeys WHERE user_id = ?", [&user.id], |r| r.get(0))?;
            if count >= MAX_PASSKEYS {
                return Err(ApiError::conflict("too_many_passkeys", "You have 20 passkeys. Remove one first."));
            }
            let added: Option<String> = conn
                .query_row(
                    "INSERT OR IGNORE INTO passkeys (user_id, name, credential, public_key, alg, created_at) VALUES (?, ?, ?, ?, ?, ?) RETURNING id",
                    params![user.id, name, id, key, body.alg, app.now()],
                    |r| r.get(0),
                )
                .optional()?;
            let added = added.ok_or_else(|| ApiError::conflict("passkey_exists", "This passkey is already added."))?;
            audit::note(&conn, &user, &format!("added the passkey \"{name}\""), app.now())?;
            Ok(added)
        })
        .await?;
    Ok((StatusCode::CREATED, Json(serde_json::json!({ "id": created }))))
}

pub async fn remove(State(app): State<Shared>, Extension(user): Extension<User>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    app.blocking(move |app| {
        let conn = app.conn();
        let name: Option<String> = conn.query_row("DELETE FROM passkeys WHERE id = ? AND user_id = ? RETURNING name", [&id, &user.id], |r| r.get(0)).optional()?;
        let name = name.ok_or_else(|| ApiError::not_found("There is no such passkey."))?;
        audit::note(&conn, &user, &format!("removed the passkey \"{name}\""), app.now())?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

// ---- login

#[derive(Deserialize)]
pub struct Assertion {
    id: String,
    client_data: String,
    authenticator_data: String,
    signature: String,
}

/// A passkey stands for both password and code: the device checked who holds it.
pub async fn login(State(app): State<Shared>, parts: Parts, Body(body): Body<Assertion>) -> Result<impl IntoResponse, ApiError> {
    let (id, client_data, auth_data, signature) = (bytes(&body.id)?, bytes(&body.client_data)?, bytes(&body.authenticator_data)?, bytes(&body.signature)?);
    let found = app
        .blocking(move |app| {
            let conn = app.conn();
            let key = conn
                .prepare_cached("SELECT id, user_id, public_key, alg, sign_count FROM passkeys WHERE credential = ?")?
                .query_row([&id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?)))
                .optional()?;
            Ok(match key {
                Some(key) => Some((auth::account(&conn, &key.1)?, key)),
                None => None,
            })
        })
        .await?;
    let account = found.as_ref().and_then(|(account, _)| account.clone());
    let from = auth::caller_ip(&app, &parts.headers, &parts.extensions);
    let (token, hash) = auth::attempt(&app, &parts, account.as_ref(), true, move |app| {
        let (Some(account), (passkey, user, key, alg, count)) = found.ok_or_else(denied)? else { return Err(denied()) };
        let random = checked(app, &client_data, &auth_data, "webauthn.get", "")?;
        let signed = [&auth_data[..], &Sha256::digest(&client_data)[..]].concat();
        let kind: &dyn aws_lc_rs::signature::VerificationAlgorithm = if alg == ES256 { &ECDSA_P256_SHA256_ASN1 } else { &ED25519 };
        UnparsedPublicKey::new(kind, &key).verify(&signed, &signature).map_err(|_| denied())?;
        // Synced passkeys always count 0. A count that goes back means a copied device key.
        let now_count = auth_data.get(33..37).map_or(0, |c| u32::from_be_bytes([c[0], c[1], c[2], c[3]])) as i64;
        if (now_count != 0 || count != 0) && now_count <= count {
            return Err(denied());
        }
        if !app.passkeys.spend(random, app.now()) {
            return Err(denied());
        }
        let hash = account.password_hash.clone().ok_or_else(denied)?;
        let conn = app.conn();
        conn.execute("UPDATE passkeys SET sign_count = ?, used_at = ? WHERE id = ?", params![now_count, app.now(), passkey])?;
        let token = auth::new_session(&conn, &user, &hash)?.ok_or_else(denied)?;
        audit::record(&conn, &user, &account.username, Some(from), "logged in with a passkey", app.now())?;
        Ok((token, hash))
    })
    .await?;
    Ok(auth::logged_in(&app, &token, &hash))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn a_challenge_holds_for_its_user_and_time_only() {
        let c = Challenges::default();
        let text = c.make("u7", 1000);
        assert!(c.check(&text, "u7", 1000).is_some());
        assert!(c.check(&text, "", 1000).is_none(), "another user");
        assert!(c.check(&text, "u7", 1000 + CHALLENGE_SECS).is_none(), "too old");
        assert!(Challenges::default().check(&text, "u7", 1000).is_none(), "another hub");
        let mut forged = B64.decode(&text).unwrap();
        forged[24..32].copy_from_slice(&Sha256::digest("")[..8]);
        assert!(c.check(&B64.encode(forged), "", 1000).is_none(), "the user changed");
        let random = c.check(&text, "u7", 1000).unwrap();
        assert!(c.spend(random, 1000));
        assert!(!c.spend(random, 1001), "used twice");
    }
}
