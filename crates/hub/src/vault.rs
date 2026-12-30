//! Encrypts env values and files at rest. The key is a file beside the database, so a copy of the database alone tells nothing.
use crate::{api::ApiError, App};
use hmac::{Hmac, Mac};
use aws_lc_rs::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use rusqlite::Connection;
use sha2::Sha256;
use std::{fs::OpenOptions, io::Write, os::unix::fs::OpenOptionsExt, path::PathBuf};

const NONCE: usize = 12;

pub fn path(app: &App) -> PathBuf {
    app.config.key_file.clone().unwrap_or_else(|| app.config.data_dir.join("temuku.key"))
}

fn missing(app: &App, why: &str) -> ApiError {
    let file = path(app);
    ApiError::conflict("key_missing", &format!("{} {why}. Put the key file that belongs to this database back, from your backup.", file.display()))
}

/// Recognises the right key without telling anything about it.
fn fingerprint(key: &[u8; 32]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(b"temuku key check");
    mac.finalize().into_bytes().into()
}

/// Says at the start, and not only at the next deploy, that the key of stored values is not there.
pub fn check(app: &App) -> Result<(), ApiError> {
    let conn = app.conn();
    if has_values(&conn)? { key(app, &conn).map(drop) } else { Ok(()) }
}

fn has_values(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM services WHERE secrets IS NOT NULL) OR EXISTS (SELECT 1 FROM projects WHERE secrets IS NOT NULL)
           OR EXISTS (SELECT 1 FROM deploys WHERE spec IS NOT NULL) OR EXISTS (SELECT 1 FROM proposals WHERE content IS NOT NULL)
           OR EXISTS (SELECT 1 FROM settings WHERE backup_token IS NOT NULL OR backup_identity IS NOT NULL OR backup_app_key IS NOT NULL OR bucket_access_key IS NOT NULL OR bucket_secret_key IS NOT NULL)
           OR EXISTS (SELECT 1 FROM tenants WHERE secrets IS NOT NULL)
           OR EXISTS (SELECT 1 FROM settings WHERE 'blob' IN (typeof(telegram_token), typeof(webhook_url), typeof(ping_url), typeof(cloudflare_token)))",
        [],
        |r| r.get(0),
    )
}

/// Makes the key with the first value. While encrypted values exist another key is never made or taken.
fn key(app: &App, conn: &Connection) -> Result<LessSafeKey, ApiError> {
    let file = path(app);
    let known: Option<Vec<u8>> = conn.query_row("SELECT key_check FROM settings", [], |r| r.get(0))?;
    let values = has_values(conn)?;
    let key = match std::fs::read_to_string(&file) {
        Ok(text) => decode(text.trim()).ok_or_else(|| missing(app, "does not hold a key"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !values => {
            let hex = crate::auth::random_hex(32);
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&file)
                .and_then(|mut f| writeln!(f, "{hex}").and_then(|()| f.sync_all()))
                .map_err(|e| ApiError::internal("write the key file", e))?;
            decode(&hex).expect("random_hex gives 64 digits")
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(missing(app, "is missing")),
        Err(e) => return Err(ApiError::internal("read the key file", e)),
    };
    let check = fingerprint(&key);
    if known.as_deref() != Some(&check[..]) {
        if values {
            return Err(missing(app, "holds another key"));
        }
        conn.execute("UPDATE settings SET key_check = ?", [&check[..]])?;
    }
    let key = UnboundKey::new(&CHACHA20_POLY1305, &key).map_err(|e| ApiError::internal("use the key file", e))?;
    Ok(LessSafeKey::new(key))
}

fn decode(hex: &str) -> Option<[u8; 32]> {
    let mut key = [0; 32];
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    for (byte, pair) in key.iter_mut().zip(hex.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(key)
}

/// `place` names the table, row and column, so a value moved to another row does not open.
pub fn seal(app: &App, conn: &Connection, place: &str, plain: &[u8]) -> Result<Vec<u8>, ApiError> {
    let key = key(app, conn)?;
    let mut nonce = [0; NONCE];
    getrandom::fill(&mut nonce).expect("the system has no random source");
    let mut data = plain.to_vec();
    key.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(place), &mut data).map_err(|e| ApiError::internal("encrypt", e))?;
    Ok([&nonce[..], &data].concat())
}

pub fn open(app: &App, conn: &Connection, place: &str, sealed: &[u8]) -> Result<Vec<u8>, ApiError> {
    let key = key(app, conn)?;
    let damaged = |what| ApiError::internal("decrypt", format!("{place} is damaged ({what})"));
    let (nonce, data) = sealed.split_at_checked(NONCE).ok_or_else(|| damaged("too short"))?;
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| damaged("nonce"))?;
    let mut data = data.to_vec();
    let length = key.open_in_place(nonce, Aad::from(place), &mut data).map_err(|_| damaged("tag"))?.len();
    data.truncate(length);
    Ok(data)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_passwords_of_a_project_database_count_as_values() {
        let dir = std::env::temp_dir().join(format!("temuku-vault-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let conn = crate::db::open(&dir).unwrap();
        assert!(!super::has_values(&conn).unwrap());
        conn.execute_batch("PRAGMA foreign_keys = OFF; INSERT INTO tenants (app_id, name, secrets) VALUES (1, 'shop', x'00');").unwrap();
        assert!(super::has_values(&conn).unwrap());
        conn.execute_batch("DELETE FROM tenants; UPDATE settings SET backup_app_key = x'00';").unwrap();
        assert!(super::has_values(&conn).unwrap(), "the key of the GitHub App of the backups");
        conn.execute_batch("UPDATE settings SET backup_app_key = NULL, bucket_secret_key = x'00';").unwrap();
        assert!(super::has_values(&conn).unwrap(), "the key of the bucket");
        drop(conn);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
