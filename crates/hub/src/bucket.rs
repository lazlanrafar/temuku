//! The second copy of every backup, in an S3 bucket such as Cloudflare R2: the same encrypted files as on GitHub, each as
//! `TAG/ASSET`. The keys stay sealed in the vault. The hub writes objects and never deletes or replaces one: a lock on the
//! bucket keeps them from everybody, and its lifecycle rule deletes the old ones, so whoever takes over the hub or the
//! GitHub account cannot take this copy along. How to make one: docs/guides/backup-bucket.md.
use crate::{
    api::{ApiError, Body},
    audit,
    auth::{self, User},
    backups, deploy, notify, vault, App, Shared,
};
use axum::{extract::State, http::StatusCode, Extension, Json};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{io::Read, time::Duration};
use temuku_age::Zeroizing;
use temuku_proto::deploy::{check, Bucket};

const ACCESS_KEY: &str = "settings.bucket_access_key";
const SECRET_KEY: &str = "settings.bucket_secret_key";
/// Below it the object of each test of the settings has a name of its own, because the one before is locked.
const TEST: &str = "temuku-test";

/// `put`, or a fake one in the tests: the bucket, the name of the file, its content, size and hex SHA-256.
pub type Put = Box<dyn Fn(&Bucket, &str, &mut dyn Read, u64, &str) -> Result<(), String> + Send + Sync>;

pub fn put(b: &Bucket, asset: &str, body: &mut dyn Read, size: u64, sha256: &str) -> Result<(), String> {
    let connect = |host: &str| temuku_link::https(host, Duration::from_secs(120)).map(|s| Box::new(s) as Box<dyn temuku_link::Stream>);
    temuku_s3::put(&connect, b, asset, body, size, sha256).map_err(|e| e.to_string())
}

#[derive(Serialize)]
pub struct View {
    set: bool,
    endpoint: String,
    region: String,
    name: String,
    /// Why the last copy failed, or empty.
    error: String,
    worked_at: Option<i64>,
}

fn load(conn: &Connection) -> rusqlite::Result<View> {
    let sql = "SELECT bucket_name <> '', bucket_endpoint, bucket_region, bucket_name, bucket_error, bucket_worked_at FROM settings";
    conn.query_row(sql, [], |r| Ok(View { set: r.get(0)?, endpoint: r.get(1)?, region: r.get(2)?, name: r.get(3)?, error: r.get(4)?, worked_at: r.get(5)? }))
}

/// The bucket with its keys for the files below `prefix`, the tag of a release. None when none is set.
pub fn target(app: &App, conn: &Connection, prefix: &str) -> Result<Option<Bucket>, ApiError> {
    let sql = "SELECT bucket_endpoint, bucket_region, bucket_name, bucket_access_key, bucket_secret_key FROM settings WHERE bucket_name <> ''";
    type Row = (String, String, String, Option<Vec<u8>>, Option<Vec<u8>>);
    let found: Option<Row> = rusqlite::OptionalExtension::optional(conn.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))))?;
    let Some((endpoint, region, name, Some(access), Some(secret))) = found else { return Ok(None) };
    let open = |place, sealed: &[u8]| -> Result<String, ApiError> {
        let plain = Zeroizing::new(vault::open(app, conn, place, sealed)?);
        Ok(std::str::from_utf8(&plain).map_err(|_| ApiError::internal("read a key of the bucket", "it is damaged"))?.to_owned())
    };
    Ok(Some(Bucket { endpoint, region, name, access_key: open(ACCESS_KEY, &access)?, secret_key: open(SECRET_KEY, &secret)?, prefix: prefix.into() }))
}

/// Notes how the newest copies went. Shown in the settings.
pub fn noted(conn: &Connection, error: Option<&str>, now: i64) -> rusqlite::Result<()> {
    conn.execute("UPDATE settings SET bucket_error = ?1, bucket_worked_at = iif(?1 = '', ?2, bucket_worked_at) WHERE bucket_name <> ''", params![error.unwrap_or_default(), now]).map(drop)
}

pub async fn get(State(app): State<Shared>) -> Result<Json<View>, ApiError> {
    app.blocking(|app| Ok(Json(load(&app.conn())?))).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewBucket {
    endpoint: String,
    region: Option<String>,
    name: String,
    /// Left out or empty: the saved ones stay.
    access_key: Option<String>,
    secret_key: Option<String>,
}

/// Saved only after a small file could be written. That file stays until the lifecycle rule of the bucket deletes it.
pub async fn save(State(app): State<Shared>, Extension(user): Extension<User>, Body(mut body): Body<NewBucket>) -> Result<Json<View>, ApiError> {
    let key = |k: &mut Option<String>| Some(Zeroizing::new(Zeroizing::new(k.take().unwrap_or_default()).trim().to_owned())).filter(|k| !k.is_empty());
    let (access, secret) = (key(&mut body.access_key), key(&mut body.secret_key));
    app.blocking(move |app| {
        let endpoint = body.endpoint.trim().trim_end_matches('/').to_ascii_lowercase();
        // The resolved address is checked again at every connection, in `temuku_link::https`.
        if check::endpoint(&endpoint).is_none() || !notify::url_ok(&endpoint) {
            return Err(ApiError::bad("invalid_endpoint", "Write the endpoint as https://HOST, without a port and without the name of the bucket, for example https://ACCOUNT.r2.cloudflarestorage.com."));
        }
        let saved = target(app, &app.conn(), TEST)?;
        let pick = |new: Option<Zeroizing<String>>, old: Option<String>| new.map(|k| k.to_string()).or(old).ok_or_else(|| ApiError::bad("missing_keys", "Paste the access key and the secret key of a token for this bucket."));
        let region = body.region.as_deref().map(str::trim).filter(|r| !r.is_empty()).unwrap_or("auto").to_owned();
        let (old_access, old_secret) = saved.as_ref().map(|b| (b.access_key.clone(), b.secret_key.clone())).unzip();
        let bucket = Bucket { endpoint, region, name: body.name.trim().to_owned(), access_key: pick(access, old_access)?, secret_key: pick(secret, old_secret)?, prefix: TEST.into() };
        if !check::bucket(&bucket) {
            return Err(ApiError::bad("invalid_bucket", "The name, the region or a key of the bucket has characters that it cannot have. Copy each again."));
        }
        // Before the database is locked: it may take seconds.
        let text = b"Temuku wrote this to see whether it may. The lifecycle rule of the bucket deletes it.\n";
        let (name, sha256) = (format!("{}-{}.txt", app.now(), auth::random_hex(8)), format!("{:x}", Sha256::digest(text)));
        (app.bucket)(&bucket, &name, &mut &text[..], text.len() as u64, &sha256).map_err(|why| ApiError::bad("bucket_refused", format!("Nothing was saved. {why}")))?;
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        let (access, secret) = (vault::seal(app, &tx, ACCESS_KEY, bucket.access_key.as_bytes())?, vault::seal(app, &tx, SECRET_KEY, bucket.secret_key.as_bytes())?);
        tx.execute(
            "UPDATE settings SET bucket_endpoint = ?, bucket_region = ?, bucket_name = ?, bucket_access_key = ?, bucket_secret_key = ?, bucket_error = '', bucket_worked_at = NULL",
            params![bucket.endpoint, bucket.region, bucket.name, access, secret],
        )?;
        audit::note(&tx, &user, "changed the backup bucket", app.now())?;
        backups::tell(&tx, &deploy::actor(&tx, &user)?, &format!("a second copy now goes to the bucket {}", bucket.name), app.now())?;
        tx.commit()?;
        Ok(Json(load(&conn)?))
    })
    .await
}

/// Only forgets it: what is in the bucket stays there.
pub async fn remove(State(app): State<Shared>, Extension(user): Extension<User>) -> Result<StatusCode, ApiError> {
    app.blocking(move |app| {
        let mut conn = app.conn();
        let tx = conn.transaction()?;
        if load(&tx)?.set {
            tx.execute("UPDATE settings SET bucket_endpoint = '', bucket_region = 'auto', bucket_name = '', bucket_access_key = NULL, bucket_secret_key = NULL, bucket_error = '', bucket_worked_at = NULL", [])?;
            audit::note(&tx, &user, "removed the backup bucket", app.now())?;
            backups::tell(&tx, &deploy::actor(&tx, &user)?, "no second copy goes to a bucket any more", app.now())?;
        }
        tx.commit()?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}
