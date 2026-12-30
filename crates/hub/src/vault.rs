//! Encrypts env values and files at rest. The key is a file beside the database, so a copy of the database alone tells nothing.
use crate::{api::ApiError, audit, App, Config};
use aws_lc_rs::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use hmac::{Hmac, Mac};
use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};
use sha2::Sha256;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::unix::fs::{fchown, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use temuku_age::Zeroizing;

const NONCE: usize = 12;
type Key = [u8; 32];

/// Every column with sealed values, as table and column. A blob there is sealed. Text is '' for none, or a value from
/// before its column was sealed, which the hub seals at the start. A test finds a column that is missing here.
pub const SEALED: [(&str, &str); 16] = [
    ("projects", "secrets"),
    ("services", "secrets"),
    ("deploys", "spec"),
    ("proposals", "content"),
    ("tenants", "secrets"),
    ("users", "totp_secret"),
    ("users", "totp_pending"),
    ("settings", "telegram_token"),
    ("settings", "webhook_url"),
    ("settings", "ping_url"),
    ("settings", "cloudflare_token"),
    ("settings", "backup_token"),
    ("settings", "backup_identity"),
    ("settings", "backup_app_key"),
    ("settings", "bucket_access_key"),
    ("settings", "bucket_secret_key"),
];

/// SQL for the `place` of the value in a row, as whoever seals it writes it: `settings.ping_url`, `users/ID/totp_secret`.
/// Rows from before the ids were CUID2s keep their old number in it.
fn place_of(table: &str, column: &str) -> String {
    match table {
        "settings" => format!("'settings.{column}'"),
        "users" => format!("'users/' || id || '/{column}'"),
        _ => format!("'{table}/' || coalesce(CAST(old_id AS TEXT), id) || '/{column}'"),
    }
}

fn path(config: &Config) -> PathBuf {
    let file = config.key_file.clone().unwrap_or_else(|| config.data_dir.join("temuku.key"));
    // Behind a link, so that `rotate` replaces the file and not the link.
    fs::canonicalize(&file).unwrap_or(file)
}

/// Where `rotate` writes the new key before it takes the place of the old one.
fn next(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".new");
    name.into()
}

fn missing(app: &App, why: &str) -> ApiError {
    let file = path(&app.config);
    ApiError::conflict("key_missing", &format!("{} {why}. Put the key file that belongs to this database back, from your backup.", file.display()))
}

/// Recognises the right key without telling anything about it.
fn fingerprint(key: &Key) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(b"temuku key check");
    mac.finalize().into_bytes().into()
}

/// The fingerprint of the key that opens this database.
fn known(conn: &Connection) -> rusqlite::Result<Option<Vec<u8>>> {
    conn.query_row("SELECT key_check FROM settings", [], |r| r.get(0))
}

/// The key in a file, if it is the one that `known` names.
fn matching(file: &Path, known: Option<&[u8]>) -> Option<Key> {
    decode(fs::read_to_string(file).ok()?.trim()).filter(|key| known == Some(&fingerprint(key)[..]))
}

/// Says at the start, and not only at the next deploy, that the key of stored values is not there. Also finishes a
/// rotation that was cut off between its last two steps.
pub fn check(app: &App) -> Result<(), ApiError> {
    let conn = app.conn();
    let (file, known) = (path(&app.config), known(&conn)?);
    let next = next(&file);
    if matching(&file, known.as_deref()).is_none() && matching(&next, known.as_deref()).is_some() {
        swap(&next, &file).map_err(|e| ApiError::internal("put the new key file in its place", e))?;
    }
    if has_values(&conn)? { key(app, &conn).map(drop) } else { Ok(()) }
}

fn has_values(conn: &Connection) -> rusqlite::Result<bool> {
    let any: Vec<String> = SEALED.iter().map(|(table, column)| format!("EXISTS (SELECT 1 FROM {table} WHERE typeof({column}) = 'blob')")).collect();
    conn.prepare_cached(&format!("SELECT {}", any.join(" OR ")))?.query_row([], |r| r.get(0))
}

/// Makes the key with the first value. While encrypted values exist another key is never made or taken.
fn key(app: &App, conn: &Connection) -> Result<LessSafeKey, ApiError> {
    let file = path(&app.config);
    let known = known(conn)?;
    // The second one is there only while a rotation is under way: the database says which of them is right.
    if let Some(key) = [&file, &next(&file)].into_iter().find_map(|file| matching(file, known.as_deref())) {
        return cipher(&key);
    }
    let values = has_values(conn)?;
    let key = match fs::read_to_string(&file) {
        Ok(text) => decode(text.trim()).ok_or_else(|| missing(app, "does not hold a key"))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound && !values => {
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
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(missing(app, "is missing")),
        Err(e) => return Err(ApiError::internal("read the key file", e)),
    };
    if values {
        return Err(missing(app, "holds another key"));
    }
    conn.execute("UPDATE settings SET key_check = ?", [&fingerprint(&key)[..]])?;
    cipher(&key)
}

fn cipher(key: &Key) -> Result<LessSafeKey, ApiError> {
    UnboundKey::new(&CHACHA20_POLY1305, key).map(LessSafeKey::new).map_err(|e| ApiError::internal("use the key file", e))
}

pub fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    let pairs = hex.as_bytes().chunks(2).map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok());
    if hex.len().is_multiple_of(2) { pairs.collect() } else { None }
}

fn decode(hex: &str) -> Option<Key> {
    decode_hex(hex)?.try_into().ok()
}

/// `place` names the table, row and column, so a value moved to another row does not open. Only in the transaction that
/// stores the value: otherwise `rotate`, which another process runs, could come between the two, and the value would be
/// sealed with a key that is gone. In a transaction SQLite refuses the write then.
pub fn seal(app: &App, conn: &Connection, place: &str, plain: &[u8]) -> Result<Vec<u8>, ApiError> {
    debug_assert!(!conn.is_autocommit(), "{place} is sealed outside of a transaction");
    debug_assert!(SEALED.iter().any(|(table, column)| place.starts_with(table) && place.ends_with(column)), "{place} is not in SEALED");
    lock(&key(app, conn)?, place, plain)
}

fn lock(key: &LessSafeKey, place: &str, plain: &[u8]) -> Result<Vec<u8>, ApiError> {
    let mut nonce = [0; NONCE];
    getrandom::fill(&mut nonce).expect("the system has no random source");
    let mut data = plain.to_vec();
    key.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(place), &mut data).map_err(|e| ApiError::internal("encrypt", e))?;
    Ok([&nonce[..], &data].concat())
}

pub fn open(app: &App, conn: &Connection, place: &str, sealed: &[u8]) -> Result<Vec<u8>, ApiError> {
    unlock(&key(app, conn)?, place, sealed)
}

fn unlock(key: &LessSafeKey, place: &str, sealed: &[u8]) -> Result<Vec<u8>, ApiError> {
    let damaged = |what| ApiError::internal("decrypt", format!("{place} is damaged ({what})"));
    let (nonce, data) = sealed.split_at_checked(NONCE).ok_or_else(|| damaged("too short"))?;
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| damaged("nonce"))?;
    let mut data = data.to_vec();
    let length = key.open_in_place(nonce, Aad::from(place), &mut data).map_err(|_| damaged("tag"))?.len();
    data.truncate(length);
    Ok(data)
}

/// The key file that opens `copy`, a copy of the database: a rotation may have come after it.
pub fn file_of(config: &Config, copy: &Path) -> io::Result<File> {
    let known = Connection::open_with_flags(copy, OpenFlags::SQLITE_OPEN_READ_ONLY).and_then(|conn| known(&conn)).map_err(io::Error::other)?;
    let path = path(config);
    for path in [next(&path), path] {
        let Ok(mut file) = File::open(path) else { continue };
        let mut text = Zeroizing::new(String::new());
        file.read_to_string(&mut text)?;
        if decode(text.trim()).is_some_and(|key| known.as_deref() == Some(&fingerprint(&key)[..])) {
            file.rewind()?;
            return Ok(file);
        }
    }
    Err(io::Error::other("no key file belongs to the database"))
}

// ---- rotation

/// Gives every stored value a new key, also beside a hub that runs. Returns how many there are. Wherever it is cut off,
/// one of the two files that `key` reads holds the key that the database names: the new one is on the disk before the
/// database changes, in one transaction, and only then takes the place of the old one.
pub fn rotate(config: &Config, conn: &mut Connection, now: i64) -> Result<usize, ApiError> {
    // FULL: a power cut must not take the commit back once the old key is gone. secure_delete: what the old key opens
    // leaves the free pages too.
    conn.execute_batch("PRAGMA synchronous = FULL; PRAGMA secure_delete = ON;")?;
    let file = path(config);
    let next = next(&file);
    let fixed = |e: io::Error| {
        ApiError::conflict("key_file_fixed", &format!("{} cannot be replaced ({e}), so nothing was changed. The user of the hub must be able to write in its folder, and it cannot be a mounted file.", file.display()))
    };
    let count = {
        // From here on nobody else writes, and no second rotation runs.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let known = known(&tx)?;
        if known.is_none() {
            return Err(ApiError::conflict("no_key", "Nothing is encrypted yet. The hub makes the key with the first value it stores."));
        }
        let old = [&file, &next].into_iter().find_map(|file| matching(file, known.as_deref())).map(Zeroizing::new);
        let Some(old) = old else {
            return Err(ApiError::conflict("key_missing", &format!("{} is not the key of this database, so nothing was changed.", file.display())));
        };
        // Left by a rotation that was cut off before its last step: `next` is the only file with the key, and `write` removes it.
        if matching(&file, known.as_deref()).is_none() {
            swap(&next, &file).map_err(fixed)?;
        }
        // The old key takes its own place first: a file that cannot be replaced must show before the database changes.
        write(&next, &old, &file).and_then(|()| swap(&next, &file)).map_err(fixed)?;
        let mut new = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *new).expect("the system has no random source");
        write(&next, &new, &file).map_err(fixed)?;
        let count = seal_again(&tx, &cipher(&old)?, &cipher(&new)?)?;
        tx.execute("UPDATE settings SET key_check = ?", [&fingerprint(&new)[..]])?;
        audit::record(&tx, audit::CONSOLE, audit::CONSOLE, None, "gave all stored values a new key", now)?;
        tx.commit()?;
        count
    };
    // A hub that starts right now may have done it.
    if let Err(e) = swap(&next, &file) {
        if matching(&file, known(conn)?.as_deref()).is_none() {
            return Err(ApiError::conflict("key_not_moved", &format!("The new key is in use but still in {}, where the hub finds it too ({e}). Restart the hub to finish.", next.display())));
        }
    }
    // Best effort: a hub at work can be in the way, and then does it itself later.
    let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
    Ok(count)
}

fn seal_again(tx: &Connection, old: &LessSafeKey, new: &LessSafeKey) -> Result<usize, ApiError> {
    let mut count = 0;
    for (table, column) in SEALED {
        let rows: Vec<(i64, String)> = tx
            .prepare(&format!("SELECT rowid, {} FROM {table} WHERE typeof({column}) = 'blob'", place_of(table, column)))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let (mut read, mut store) = (tx.prepare(&format!("SELECT {column} FROM {table} WHERE rowid = ?"))?, tx.prepare(&format!("UPDATE {table} SET {column} = ? WHERE rowid = ?"))?);
        for (row, place) in rows {
            let sealed: Vec<u8> = read.query_row([row], |r| r.get(0))?;
            let plain = unlock(old, &place, &sealed).map(Zeroizing::new);
            let plain = plain.map_err(|_| ApiError::conflict("value_damaged", &format!("{place} does not open with the key, so nothing was changed. Save that value again in the web app first.")))?;
            store.execute(params![lock(new, &place, &plain)?, row])?;
            count += 1;
        }
    }
    Ok(count)
}

/// Writes a key to the disk, for the user and with the rights of the file `like`.
fn write(file: &Path, key: &Key, like: &Path) -> io::Result<()> {
    match fs::remove_file(file) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut new = OpenOptions::new().write(true).create_new(true).mode(0o600).open(file)?;
    let (wanted, made) = (fs::metadata(like)?, new.metadata()?);
    if (wanted.uid(), wanted.gid()) != (made.uid(), made.gid()) {
        // root ran this for the user of the hub.
        fchown(&new, Some(wanted.uid()), Some(wanted.gid()))?;
    }
    new.set_permissions(wanted.permissions())?;
    let hex: Zeroizing<String> = Zeroizing::new(key.iter().map(|b| format!("{b:02x}")).collect());
    writeln!(new, "{}", *hex)?;
    new.sync_all()?;
    sync_folder(file)
}

/// `from` takes the place of `to` in one step, and what was there is overwritten. That is a best effort: a flash disk
/// keeps what it likes.
fn swap(from: &Path, to: &Path) -> io::Result<()> {
    let old = OpenOptions::new().write(true).open(to);
    fs::rename(from, to)?;
    sync_folder(to)?;
    if let Ok(mut old) = old {
        // With another name it is somebody's backup.
        if old.metadata().is_ok_and(|m| m.nlink() == 0) {
            let _ = old.write_all(&[b'0'; 65]).and_then(|()| old.sync_all());
        }
    }
    Ok(())
}

fn sync_folder(file: &Path) -> io::Result<()> {
    let folder = file.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    File::open(folder)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{auth, db, now, notify, Shared};
    use rusqlite::types::Value as Sql;
    use std::os::unix::fs::PermissionsExt;

    /// Columns of bytes that hold no secret: hashes, public keys and the fingerprint of the key.
    const PLAIN: [(&str, &str); 12] = [
        ("servers", "token_hash"),
        ("user_sessions", "token_hash"),
        ("user_links", "token_hash"),
        ("settings", "key_check"),
        ("deployers", "token_hash"),
        ("deploy_apps", "token_hash"),
        ("connections", "token_hash"),
        ("connections", "client_hash"),
        ("connections", "refresh_family"),
        ("connections", "refresh_hash"),
        ("passkeys", "credential"),
        ("passkeys", "public_key"),
    ];

    struct Folder(PathBuf);

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    impl Folder {
        fn new() -> Self {
            Folder(std::env::temp_dir().join(format!("temuku-vault-{}", auth::random_hex(8))))
        }

        fn config(&self) -> Config {
            Config { listen: "127.0.0.1:0".parse().unwrap(), data_dir: self.0.clone(), public_url: String::new(), agent_dir: None, key_file: None, behind_proxy: false }
        }

        fn hub(&self) -> Shared {
            App::new(self.config(), now()).unwrap()
        }

        fn key(&self) -> PathBuf {
            self.0.join("temuku.key")
        }

        fn new_key(&self) -> PathBuf {
            self.0.join("temuku.key.new")
        }

        fn rotate(&self) -> Result<usize, ApiError> {
            rotate(&self.config(), &mut db::open(&self.0).unwrap(), now())
        }
    }

    /// Puts a row into every table with sealed columns and a value into each of those.
    fn fill(app: &App) {
        let mut conn = app.conn();
        conn.pragma_update(None, "foreign_keys", false).unwrap();
        let tx = conn.transaction().unwrap();
        for (table, column) in SEALED {
            if !tx.prepare(&format!("SELECT 1 FROM {table}")).unwrap().exists([]).unwrap() {
                let needed: Vec<(String, String)> = tx
                    .prepare(&format!("SELECT name, type FROM pragma_table_info('{table}') WHERE \"notnull\" AND dflt_value IS NULL"))
                    .unwrap()
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                let (names, values): (Vec<_>, Vec<_>) = needed.into_iter().map(|(name, kind)| (name, if kind == "TEXT" { "'x'" } else { "1" })).unzip();
                tx.execute(&format!("INSERT INTO {table} ({}) VALUES ({})", names.join(", "), values.join(", ")), []).unwrap();
            }
            let place: String = tx.query_row(&format!("SELECT {} FROM {table}", place_of(table, column)), [], |r| r.get(0)).unwrap();
            let sealed = seal(app, &tx, &place, format!("the {column} of {table}").as_bytes()).unwrap();
            tx.execute(&format!("UPDATE {table} SET {column} = ?"), [sealed]).unwrap();
        }
        tx.commit().unwrap();
    }

    fn stored(app: &App) -> Vec<Vec<u8>> {
        let conn = app.conn();
        SEALED.iter().map(|(table, column)| conn.query_row(&format!("SELECT {column} FROM {table}"), [], |r| r.get(0)).unwrap()).collect()
    }

    /// Opens every value as the code that uses it would.
    fn reads(app: &App) {
        for ((table, column), sealed) in SEALED.iter().zip(stored(app)) {
            let conn = app.conn();
            let place: String = conn.query_row(&format!("SELECT {} FROM {table}", place_of(table, column)), [], |r| r.get(0)).unwrap();
            assert_eq!(open(app, &conn, &place, &sealed).unwrap(), format!("the {column} of {table}").as_bytes(), "{place}");
        }
    }

    /// A migration that adds a column of bytes has to say here whether it is sealed, so that no rotation forgets it. For a
    /// column of text `seal` itself looks in every test that stores something.
    #[test]
    fn every_column_of_bytes_is_known() {
        let folder = Folder::new();
        let conn = db::open(&folder.0).unwrap();
        let columns = |filter: &str| -> Vec<(String, String)> {
            conn.prepare(&format!("SELECT t.name, c.name FROM sqlite_schema t, pragma_table_info(t.name) c WHERE t.type = 'table' AND {filter}"))
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let known: Vec<(String, String)> = SEALED.iter().chain(&PLAIN).map(|(table, column)| (table.to_string(), column.to_string())).collect();
        for column in columns("c.type = 'BLOB'") {
            assert!(known.contains(&column), "{column:?} is new: add it to SEALED, or to PLAIN if it holds no secret");
        }
        let all = columns("1");
        assert!(known.iter().all(|column| all.contains(column)));
        assert!(notify::SECRETS.iter().all(|column| SEALED.contains(&("settings", column))));
    }

    #[test]
    fn each_sealed_column_counts_as_a_value() {
        let folder = Folder::new();
        let app = folder.hub();
        assert!(!has_values(&app.conn()).unwrap());
        fill(&app);
        for (table, column) in SEALED {
            let conn = app.conn();
            conn.execute_batch("SAVEPOINT alone").unwrap();
            for (other, value) in SEALED.iter().filter(|other| **other != (table, column)) {
                let none = if notify::SECRETS.contains(value) { "''" } else { "NULL" };
                conn.execute(&format!("UPDATE {other} SET {value} = {none}"), []).unwrap();
            }
            assert!(has_values(&conn).unwrap(), "{table}.{column}");
            conn.execute_batch("ROLLBACK TO alone; RELEASE alone").unwrap();
        }
    }

    #[test]
    fn a_rotation_seals_everything_again() {
        let folder = Folder::new();
        assert_eq!(folder.rotate().unwrap_err().code, "no_key");
        let app = folder.hub();
        fill(&app);
        // A row from before the ids were CUID2s.
        app.conn().execute_batch("UPDATE deploys SET old_id = NULL").unwrap();
        reads(&app);
        let (before, old) = (stored(&app), fs::read_to_string(folder.key()).unwrap());
        fs::set_permissions(folder.key(), fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(folder.rotate().unwrap(), SEALED.len());
        // The hub that ran all the time, and one that starts now.
        reads(&app);
        reads(&folder.hub());
        let new = fs::read_to_string(folder.key()).unwrap();
        assert!(new != old && new.len() == old.len() && !folder.new_key().exists());
        assert_eq!(fs::metadata(folder.key()).unwrap().permissions().mode() & 0o777, 0o640, "whoever could read it before still can");
        let old = cipher(&decode(old.trim()).unwrap()).unwrap();
        for (((table, column), now), before) in SEALED.iter().zip(stored(&app)).zip(before) {
            assert_ne!(now, before, "{table}.{column}");
            let place: String = app.conn().query_row(&format!("SELECT {} FROM {table}", place_of(table, column)), [], |r| r.get(0)).unwrap();
            assert!(unlock(&old, &place, &now).is_err(), "the old key opens nothing");
        }
        let left: Vec<_> = fs::read_dir(&folder.0).unwrap().map(|f| f.unwrap().file_name()).filter(|f| f.to_string_lossy().contains("key")).collect();
        assert_eq!(left, ["temuku.key"]);
        assert_eq!(folder.rotate().unwrap(), SEALED.len(), "and again");
        reads(&app);
    }

    /// What is on the disk when the rotation is killed after each of its steps.
    #[test]
    fn a_rotation_that_is_cut_off_leaves_a_hub_that_reads_everything() {
        let folder = Folder::new();
        fill(&folder.hub());
        let old = fs::read(folder.key()).unwrap();
        // While it writes the new key, and before the commit: the database still names the old one.
        for half in ["", "ab12", &auth::random_hex(32)] {
            fs::write(folder.new_key(), half).unwrap();
            let app = folder.hub();
            check(&app).ok().unwrap();
            reads(&app);
            assert_eq!(fs::read(folder.key()).unwrap(), old);
        }
        folder.rotate().unwrap();
        // After the commit, before the new file took its place.
        let new = fs::read(folder.key()).unwrap();
        fs::write(folder.new_key(), &new).unwrap();
        fs::write(folder.key(), &old).unwrap();
        let app = folder.hub();
        reads(&app);
        let mut backup = String::new();
        let copy = folder.0.join("copy.db");
        db::copy(&folder.0, &copy).unwrap();
        file_of(&folder.config(), &copy).unwrap().read_to_string(&mut backup).unwrap();
        assert_eq!(backup.as_bytes(), new, "a backup takes the key that opens its copy");
        check(&app).ok().unwrap();
        assert_eq!((fs::read(folder.key()).unwrap(), folder.new_key().exists()), (new.clone(), false), "the start finishes it");
        reads(&app);
        // Or another rotation does.
        fs::write(folder.new_key(), &new).unwrap();
        fs::write(folder.key(), &old).unwrap();
        folder.rotate().unwrap();
        reads(&folder.hub());
        assert!(file_of(&folder.config(), &copy).is_err(), "the key of an old copy is gone");
    }

    #[test]
    fn a_rotation_that_cannot_work_changes_nothing() {
        let folder = Folder::new();
        let app = folder.hub();
        fill(&app);
        let (before, key) = (stored(&app), fs::read(folder.key()).unwrap());
        let same = || assert!(stored(&app) == before && fs::read(folder.key()).unwrap() == key);
        fs::set_permissions(&folder.0, fs::Permissions::from_mode(0o500)).unwrap();
        let mut conn = Connection::open(folder.0.join("temuku.db")).unwrap();
        assert_eq!(rotate(&folder.config(), &mut conn, now()).unwrap_err().code, "key_file_fixed");
        fs::set_permissions(&folder.0, fs::Permissions::from_mode(0o700)).unwrap();
        same();
        app.conn().execute("UPDATE settings SET ping_url = x'00'", []).unwrap();
        let said = folder.rotate().unwrap_err();
        assert!(said.code == "value_damaged" && said.message.starts_with("settings.ping_url "), "{}", said.message);
        app.conn().execute("UPDATE settings SET ping_url = ?", [&before[SEALED.iter().position(|c| c.1 == "ping_url").unwrap()]]).unwrap();
        same();
        reads(&app);
        fs::write(folder.key(), auth::random_hex(32)).unwrap();
        assert_eq!(folder.rotate().unwrap_err().code, "key_missing");
    }

    /// A value sealed just before the rotation and stored after it would be lost.
    #[test]
    fn a_hub_at_work_cannot_store_a_value_of_the_old_key() {
        let folder = Folder::new();
        let app = folder.hub();
        fill(&app);
        let mut conn = app.conn();
        let tx = conn.transaction().unwrap();
        let sealed = notify::sealed(&app, &tx, "webhook_url", "https://a.test").unwrap();
        folder.rotate().unwrap();
        let e = tx.execute("UPDATE settings SET webhook_url = ?", [sealed]).unwrap_err();
        assert_eq!(e.sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseBusy));
        drop(tx);
        let tx = conn.transaction().unwrap();
        let sealed = notify::sealed(&app, &tx, "webhook_url", "https://a.test").unwrap();
        tx.execute("UPDATE settings SET webhook_url = ?", [sealed]).unwrap();
        tx.commit().unwrap();
        let stored: Sql = conn.query_row("SELECT webhook_url FROM settings", [], |r| r.get(0)).unwrap();
        assert_eq!(notify::revealed(&app, &conn, "webhook_url", stored).unwrap(), "https://a.test");
    }
}
