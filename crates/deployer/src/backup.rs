//! Backups of a Postgres that Temuku runs (D42, D46): pg_dump in its running container through the Docker exec API, without
//! a shell, encrypted with age while it streams into a file under the state folder whose name is removed as soon as it is
//! open, then uploaded to the GitHub release that the hub made. The plain dump is only ever in memory, 64 KiB at a time,
//! and nothing of a backup stays on the disk, however the deployer ends. The token of the job stays in memory and goes
//! only to uploads.github.com, over TLS with GitHub's certificate checked.
//!
//! A restore (D44) goes the other way: the file comes from api.github.com into such a file without a name, and only when its
//! SHA-256 is the one the deployer saw at the upload does it go through age with the private key of the hub into the stdin
//! of pg_restore in the running container. It goes into a new database, never over one. Only the encrypted file is on the
//! disk, never a plain byte. The weekly test restores into a Postgres of its own, see `sandbox`.
//!
//! With a bucket in the job every file also goes there, after GitHub and whatever GitHub said (TEMUKU-089).
use crate::{
    docker,
    job::Deployer,
    state::{self, Folder},
    tenant::{ident, literal, ours, PSQL, SAFE_PATH},
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use data_encoding::HEXLOWER;
use temuku_age::{digest, Identity, Recipient, Zeroizing};
use temuku_proto::deploy::{check, Backup, Bucket, Dumped, FromDeployer, Restore};

/// The hosts that ever get the token: uploads go to one, downloads are asked from the other.
const UPLOADS: &str = "uploads.github.com";
const API: &str = "api.github.com";
/// Where api.github.com sends the download of a file, to a signed URL. The one hop goes only to these, without the token.
const FILE_HOSTS: [&str; 3] = ["objects.githubusercontent.com", "release-assets.githubusercontent.com", "github-releases.githubusercontent.com"];
/// After its stdin ended, pg_restore still builds the indexes and checks the keys.
const RESTORE_END: Duration = Duration::from_secs(3 * 3600);
/// Of psql that makes or drops a database, and of the count of tables.
const PSQL_LIMIT: Duration = Duration::from_secs(120);
/// `backup/testing-APP` while the weekly test of APP has its temporary database.
const TESTING: &str = "testing-";
/// GitHub takes a file under 2 GiB.
const MAX_FILE: u64 = 2 << 30;
/// The disk keeps at least this much room for the database. Looked at every 64 MiB. It is the disk of the state folder,
/// which on most servers is also the one of Docker's volumes: on a server where they differ, the database disk is not
/// watched.
const MIN_FREE: u64 = 1 << 30;
const LOOK_EVERY: u64 = 64 << 20;
/// pg_dump gives up on a lock after 5 minutes; a dump that says nothing for 10 is ended.
const LOCK_WAIT: &str = "--lock-wait-timeout=300s";
const SILENCE: Duration = Duration::from_secs(600);
/// Of each read and write to GitHub.
const NET: Duration = Duration::from_secs(120);
const SPOOL: &str = "dump.age";
const UNSAFE: &str = "Not backed up: its name or the name of its owner holds more than letters, digits, _ and -, which Temuku does not pass to pg_dump. Rename it, or back it up by hand.";

/// An encrypted file, its size and its hex SHA-256, or why there is none.
pub type Files = Result<(File, u64, String), String>;

/// Where the files of one job go. The token and the keys are only borrowed from the job, which wipes them.
pub struct Target<'a> {
    pub repository: &'a str,
    pub release: u64,
    pub token: &'a str,
    pub copy: Option<&'a Bucket>,
}

impl Target<'_> {
    /// GitHub first, then the bucket: neither keeps the file from the other.
    pub fn send(&self, name: &str, asset: &str, file: Files) -> Dumped {
        let mut dumped = Dumped { database: name.into(), bytes: 0, error: None, asset_id: None, sha256: None, owner: None, asset: None, copy_error: None };
        let (mut file, bytes, sha256) = match file {
            Ok(file) => file,
            Err(e) => return Dumped { error: Some(e), ..dumped },
        };
        match self.upload(asset, &mut file, bytes) {
            Ok(id) => (dumped.bytes, dumped.asset_id) = (bytes, Some(id)),
            Err(e) => dumped.error = Some(e),
        }
        if let Some(bucket) = self.copy {
            let copied = file.seek(SeekFrom::Start(0)).map_err(|e| format!("The file cannot be read again ({e}).")).and_then(|_| temuku_s3::put(&connect, bucket, asset, &mut file, bytes, &sha256).map_err(|e| e.to_string()));
            match (copied, &mut dumped.error) {
                (Err(e), _) => dumped.copy_error = Some(e),
                (Ok(()), Some(error)) => *error += " The copy in the bucket worked.",
                _ => {}
            }
        }
        dumped.sha256 = dumped.error.is_none().then_some(sha256);
        dumped
    }

    /// Sends the file to the release as `asset`, and returns the id that GitHub gave it. GitHub's answer is not passed on, only
    /// its status.
    fn upload(&self, asset: &str, file: &mut File, size: u64) -> Result<u64, String> {
        if self.release == 0 {
            return Err("GitHub made no release for it.".into());
        }
        let broke = |e: io::Error| format!("The upload of {asset} to GitHub broke off ({e}).");
        let mut s = connect(UPLOADS).map_err(|e| format!("GitHub could not be reached from the server ({e})."))?;
        // Names passed `check`, so they are safe in the path and the token in a header.
        let head = Zeroizing::new(format!(
            "POST /repos/{}/releases/{}/assets?name={asset} HTTP/1.1\r\nHost: uploads.github.com\r\nAuthorization: Bearer {}\r\nAccept: application/vnd.github+json\r\n\
         X-GitHub-Api-Version: 2022-11-28\r\nUser-Agent: temuku-deployer\r\nContent-Type: application/octet-stream\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n",
            self.repository, self.release, self.token
        ));
        file.seek(SeekFrom::Start(0)).map_err(broke)?;
        s.write_all(head.as_bytes()).map_err(broke)?;
        io::copy(&mut Read::by_ref(file).take(size), &mut s).map_err(broke)?;
        s.flush().map_err(broke)?;
        let (status, _, _, body) = temuku_link::answer(s, UPLOADS, &broke)?;
        match status {
            201 => {
                let mut text = String::new();
                body.take(64 << 10).read_to_string(&mut text).map_err(broke)?;
                serde_json::from_str::<serde_json::Value>(&text).ok().and_then(|v| v["id"].as_u64()).ok_or_else(|| "GitHub's answer to the upload cannot be read.".into())
            }
            401 => Err("GitHub does not accept the backup token any more. Save the repository with a new token, or connect GitHub again, in the hub settings.".into()),
            403 | 404 => Err(format!("GitHub refused the upload (HTTP {status}). Check that the backup token or the GitHub App may still write to the repository.")),
            422 => Err(format!("The release already holds a file named {asset}.")),
            code => Err(format!("GitHub answered the upload with HTTP {code}.")),
        }
    }
}

impl Deployer {
    pub fn backup(self: &Arc<Self>, ask: u32, app: String, backup: Backup) {
        self.answer(move |d| match d.run_backup(&app, &backup) {
            Ok((dumps, others)) => FromDeployer::Backup { ask, dumps, others, error: None },
            Err(e) => FromDeployer::Backup { ask, dumps: vec![], others: vec![], error: Some(e) },
        });
    }

    /// Each database dumped, then the other databases that Postgres has, which the hub may not know. With `others` those are
    /// dumped too, each as its owner, and none is left to name.
    pub fn run_backup(&self, app: &str, b: &Backup) -> Result<(Vec<Dumped>, Vec<String>), String> {
        let recipient = (check::name(app) && check::backup(b)).then(|| b.recipient.parse::<Recipient>().ok()).flatten();
        let to = recipient.ok_or("The hub asked for a backup with a name, a key or a token that is not allowed.")?;
        let Ok(_one) = self.backing.try_lock() else { return Err("Another backup runs on this server. Try again when it ends.".into()) };
        let container = serving(&self.cfg.state, app)?;
        let target = Target { repository: &b.repository, release: b.release, token: &b.token, copy: b.copy.as_ref() };
        let dumped = |database: &str, owner: Option<&str>, asset: &str| target.send(database, asset, self.dump(&container, database, owner, &to));
        let mut dumps: Vec<Dumped> = b.dumps.iter().map(|d| dumped(&d.database, d.owner.as_deref(), &d.asset)).collect();
        if let Some(asset) = &b.globals {
            // As the superuser: only that one may read the passwords. It runs nothing that a database holds.
            let cmd = ["pg_dumpall", "--globals-only", "--no-password", "--username=postgres"].map(String::from);
            dumps.push(Dumped { asset: Some(asset.clone()), ..target.send("globals", asset, self.output(&container, &cmd, "pg_dumpall", "the roles", &to)) });
        }
        let others = databases(&container).into_iter().filter(|(n, _)| !b.dumps.iter().any(|d| d.database == *n));
        let Some(time) = &b.others else { return Ok((dumps, others.map(|(n, _)| n).collect())) };
        for (name, owner) in others.filter(|(n, _)| n != check::TEST_DATABASE) {
            // As the role that owns it, from `datdba`: the superuser only for a database that the superuser owns.
            let asset = format!("{name}{time}.dump.age");
            dumps.push(match check::foreign(&name) && check::foreign(&owner) {
                true => Dumped { owner: Some(owner.clone()), asset: Some(asset.clone()), ..dumped(&name, Some(&owner), &asset) },
                false => Dumped { database: name, bytes: 0, error: Some(UNSAFE.into()), asset_id: None, sha256: None, owner: None, asset: None, copy_error: None },
            });
        }
        Ok((dumps, vec![]))
    }

    /// pg_dump of one database, encrypted into a file that has no name on disk. `postgres` as the superuser; the database
    /// of a project, or one that Temuku did not make, as its owner, never as the superuser, because its owner can put
    /// functions and settings there that run in every session. The image trusts every role on its socket. Names passed
    /// `check::backup` or `check::foreign`, so neither is an option or a connection string.
    fn dump(&self, container: &str, database: &str, owner: Option<&str>, to: &Recipient) -> Files {
        let user = owner.unwrap_or(database);
        let cmd = ["pg_dump", "--format=custom", "--no-password", LOCK_WAIT].map(String::from).into_iter().chain([format!("--username={user}"), format!("--dbname={database}")]).collect::<Vec<_>>();
        self.output(container, &cmd, &format!("pg_dump of {database}"), database, to).map_err(|e| match e.contains("row-level security") {
            // Its owner may not read all of a table with FORCE ROW LEVEL SECURITY, and a dump without those rows is no backup.
            true => format!("{e} The role {user} may not read every row of its own tables. Run as postgres, then back up again: ALTER ROLE {} BYPASSRLS;", ident(user)),
            false => e,
        })
    }

    /// What a command in the container writes, encrypted. `name` is the command in messages, `of` what it backs up.
    pub fn output(&self, container: &str, cmd: &[String], name: &str, of: &str, to: &Recipient) -> Files {
        let mut out = docker::exec_output(container, cmd, false, SILENCE).map_err(|e| format!("{} could not run. {e}.", cmd[0]))?;
        let mut ended = Ok((0, String::new()));
        let file = self.encrypted(of, |file| {
            let encrypted = temuku_age::encrypt(to, &mut out, file);
            // Dropping the stream ends the command at its next write.
            if encrypted.is_ok() {
                ended = out.end();
            }
            encrypted
        })?;
        match ended.map_err(|e| format!("{name} did not end. {e}."))? {
            (0, _) => Ok(file),
            (code, said) => Err(format!("{name} ended with exit code {code}. {said}").trim_end().to_string()),
        }
    }

    /// What `write` encrypts, in a file that has no name on the disk, with its size and hex SHA-256.
    pub fn encrypted(&self, of: &str, write: impl FnOnce(&mut dyn Write) -> Result<(), temuku_age::Error>) -> Files {
        let file = spool(&self.cfg.state).map_err(|e| format!("No file for the backup can be made in {} ({e}).", self.cfg.state.display()))?;
        let mut capped = Capped::new(BufWriter::with_capacity(256 << 10, &file), file.as_raw_fd());
        let encrypted = write(&mut capped);
        let (written, stop, sha256) = capped.end();
        if let Some(why) = stop {
            return Err(format!("The backup of {of} stopped: {why}"));
        }
        encrypted.map_err(|e| format!("The backup of {of} stopped: {e}."))?;
        Ok((file, written, sha256))
    }

    pub fn restore(self: &Arc<Self>, ask: u32, app: String, restore: Restore) {
        // The token and the key are wiped when `restore` goes, with this closure.
        self.answer(move |d| match d.run_restore(&app, &restore) {
            Ok(tables) => FromDeployer::Restore { ask, tables, error: None },
            Err(e) => FromDeployer::Restore { ask, tables: 0, error: Some(e) },
        });
    }

    /// One backup file into a new database of its owner, or for the weekly test of a hub before 1.5.0 into `TEST_DATABASE`,
    /// which is dropped on every path, as is a new database whose restore failed. Returns the tables it holds. Nothing is made before the file
    /// is on the disk and checked.
    pub fn run_restore(&self, app: &str, r: &Restore) -> Result<u64, String> {
        let key = (check::name(app) && check::restore(r)).then(|| r.identity.parse::<Identity>().ok()).flatten();
        let key = key.ok_or("The hub asked for a restore with a name, a key or a token that is not allowed.")?;
        let Ok(_one) = self.backing.try_lock() else { return Err("Another backup or restore runs on this server. Try again when it ends.".into()) };
        if let Some(sandbox) = &r.sandbox {
            return self.sandboxed(app, r, sandbox, &key);
        }
        let container = serving(&self.cfg.state, app)?;
        let file = fetch(&self.cfg.state, r, r.asset, &r.sha256)?;
        let (into, test) = (r.database.as_deref().unwrap_or(check::TEST_DATABASE), r.database.is_none());
        let testing = self.cfg.state.join("backup").join(format!("{TESTING}{app}"));
        if test {
            dir(&self.cfg.state).and_then(|_| File::create(&testing)).map_err(|e| format!("No file can be made in {} ({e}).", self.cfg.state.display()))?;
        }
        let made = psql(&container, &made(r, into)).map_err(|e| format!("The database {into} could not be made: {e} A database of that name may be there already, or the role {} was not made by Temuku.", r.owner));
        let restored = made.clone().and_then(|()| {
            let cmd = ["pg_restore", "--no-owner", "--no-privileges", "--single-transaction", "--exit-on-error", "--no-password"].map(String::from);
            fed(&container, &cmd.into_iter().chain([format!("--username={}", r.owner), format!("--dbname={into}")]).collect::<Vec<_>>(), &key, &file)
        }).and_then(|()| tables(&container, &r.owner, into));
        if test || (made.is_ok() && restored.is_err()) {
            if let Err(e) = psql(&container, &format!("{SAFE_PATH}DROP DATABASE IF EXISTS {} WITH (FORCE);\n", ident(into))) {
                return Err(format!("{} The database {into} could not be dropped: {e}", restored.err().unwrap_or_default()).trim_start().to_string());
            }
            let _ = fs::remove_file(&testing);
        }
        restored
    }
}

/// The container of the version of `app` that serves, while it runs. The lock of the app only to find it: a deploy of the
/// database never waits for a dump or a restore.
pub fn serving(state: &Path, app: &str) -> Result<String, String> {
    let folder = Folder::lock(state, app).map_err(|e| format!("The state of {app} cannot be read ({e})."))?;
    let current = folder.load().ok().and_then(|s| s.current).ok_or_else(|| format!("{app} was not deployed yet."))?;
    let running = docker::find(app, &current.job).map_err(|e| e.to_string())?.filter(|c| c.state == "running");
    Ok(running.ok_or_else(|| format!("{app} does not run. Start it, then try again."))?.id)
}

/// psql as the superuser in `postgres`, the SQL on its stdin. Never in a database whose content came from a dump.
pub fn psql(container: &str, sql: &str) -> Result<(), String> {
    match docker::exec(container, &PSQL.map(String::from), &[], Some(sql.as_bytes()), PSQL_LIMIT) {
        Ok(0) => Ok(()),
        Ok(code) => Err(format!("psql ended with exit code {code}: Postgres refused a statement.")),
        Err(e) => Err(format!("psql could not run. {e}.")),
    }
}

/// An empty database of the owner from template0, so nothing of template1 comes along, that no other role may connect
/// to. A project role must carry the mark of its database and no more rights than a project needs: pg_restore runs as
/// that role, so one that somebody made a superuser is refused here.
fn made(r: &Restore, into: &str) -> String {
    let (owner, database) = (ident(&r.owner), ident(into));
    let mut sql = SAFE_PATH.to_string();
    if r.owner != "postgres" {
        let gone = format!("  IF NOT EXISTS (SELECT FROM pg_catalog.pg_roles WHERE rolname = {}) THEN\n    RAISE EXCEPTION 'temuku: the role is gone';\n  END IF;\n", literal(&r.owner));
        sql += &format!("DO $$ BEGIN\n{}{gone}END $$;\n", ours(&literal(&r.owner), &r.mark));
    }
    if r.database.is_none() {
        sql += &format!("DROP DATABASE IF EXISTS {database} WITH (FORCE);\n");
    }
    sql + &format!("CREATE DATABASE {database} OWNER {owner} TEMPLATE template0;\nREVOKE ALL ON DATABASE {database} FROM PUBLIC;\n")
}

/// The checked file through age into the stdin of a command, for a restore pg_restore as the owner (for `postgres` as the
/// superuser, whose own data it is), in one transaction: a file that is cut short or not for this key leaves the database
/// empty, and so does a disk that runs low meanwhile. Sequential and from stdin, so the plain dump is only ever in memory,
/// 64 KiB at a time.
pub fn fed(container: &str, cmd: &[String], key: &Identity, file: &File) -> Result<(), String> {
    let name = &cmd[0];
    let body = Watched::new(BufReader::with_capacity(64 << 10, file), file.as_raw_fd());
    let mut input = docker::exec_output(container, cmd, true, SILENCE).map_err(|e| format!("{name} could not run. {e}."))?;
    let fed = temuku_age::decrypt(key, body, &mut input);
    let (code, said) = input.close(RESTORE_END).map_err(|e| format!("{name} did not end. {e}."))?;
    let why = match fed {
        Ok(()) if code == 0 => return Ok(()),
        Ok(()) => String::new(),
        Err(temuku_age::Error::Invalid(why)) => format!("The backup file does not open with the backup key: {why}."),
        Err(temuku_age::Error::Io(e)) => format!("The restore broke off ({e})."),
    };
    let ended = if code == 0 { String::new() } else { format!(" {name} ended with exit code {code}. {said}") };
    Err(format!("{why}{ended}").trim().to_string())
}

/// The tables of the restored database, counted as its owner. A dump of a database without a table restores to none.
pub fn tables(container: &str, owner: &str, database: &str) -> Result<u64, String> {
    const COUNT: &str = "SET search_path = pg_catalog, pg_temp; SELECT pg_catalog.count(*) FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                         WHERE c.relkind IN ('r', 'p') AND n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\\_%'";
    let counted = query(container, owner, database, COUNT, 64).and_then(|text| text.trim().parse().map_err(|_| format!("psql answered {:?}.", text.trim())));
    counted.map_err(|e| format!("The tables of {database} could not be counted: {e}"))
}

/// The databases of this Postgres besides the templates, each with its owner role, as the superuser in `postgres`. JSON,
/// because a name in Postgres may hold any character but NUL. None when psql fails: the dump of `postgres` then says why.
fn databases(container: &str) -> Vec<(String, String)> {
    const LIST: &str = "SET search_path = pg_catalog, pg_temp; SELECT json_agg(json_build_array(datname, pg_get_userbyid(datdba)) ORDER BY datname) \
                        FROM pg_catalog.pg_database WHERE NOT datistemplate";
    query(container, "postgres", "postgres", LIST, 256 << 10).ok().and_then(|text| serde_json::from_str(text.trim()).ok()).unwrap_or_default()
}

/// One statement by psql as `user` in `database`, never with SQL from a dump: what it printed, at most `most` bytes.
fn query(container: &str, user: &str, database: &str, sql: &str, most: u64) -> Result<String, String> {
    let cmd = ["psql", "-X", "-q", "-t", "-A", "-v", "ON_ERROR_STOP=1"].map(String::from);
    let cmd = cmd.into_iter().chain([format!("--username={user}"), format!("--dbname={database}"), "-c".into(), sql.into()]).collect::<Vec<_>>();
    let mut out = docker::exec_output(container, &cmd, false, PSQL_LIMIT).map_err(|e| format!("psql could not run. {e}."))?;
    let mut text = String::new();
    let read = Read::by_ref(&mut out).take(most).read_to_string(&mut text);
    let (code, said) = out.end().map_err(|e| format!("psql did not end. {e}."))?;
    match (read, code) {
        (Ok(_), 0) => Ok(text),
        _ => Err(format!("psql ended with exit code {code}. {said}").trim().to_string()),
    }
}

/// Drops the temporary database of a weekly test that a deployer which died left behind, and only that one. At the start,
/// before the hub can ask for anything.
pub fn drop_tests(state: &Path) {
    let Ok(dir) = fs::read_dir(state.join("backup")) else { return };
    for entry in dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(app) = name.strip_prefix(TESTING).filter(|a| check::name(a)) else { continue };
        let dropped = serving(state, app).and_then(|c| psql(&c, &format!("{SAFE_PATH}DROP DATABASE IF EXISTS {} WITH (FORCE);\n", ident(check::TEST_DATABASE))));
        match dropped {
            Ok(()) => drop(fs::remove_file(entry.path())),
            // The next test drops it first.
            Err(e) => eprintln!("the temporary database of a test of {app} stays for now: {e}"),
        }
    }
}

/// A file of the backup of `r` from GitHub into a file without a name under the state folder, and only when its SHA-256 is the one
/// that the deployer saw when it uploaded it, so a file that was put in its place never reaches pg_restore. Refused before
/// it starts when its size would leave less than `MIN_FREE`, and stopped like a dump when the disk runs low.
pub fn fetch(state: &Path, r: &Restore, asset: u64, expected: &str) -> Result<File, String> {
    let (mut body, size) = download(r, asset)?;
    let mut file = spool(state).map_err(|e| format!("No file for the restore can be made in {} ({e}).", state.display()))?;
    if let Some(why) = size.and_then(|n| too_full(file.as_raw_fd(), n)) {
        return Err(format!("The backup file was not downloaded: {why}"));
    }
    let mut capped = Capped::new(BufWriter::with_capacity(256 << 10, &file), file.as_raw_fd());
    let copied = io::copy(&mut body, &mut capped);
    let (_, stop, sha256) = capped.end();
    if let Some(why) = stop {
        return Err(format!("The download of the backup file stopped: {why}"));
    }
    copied.map_err(|e| format!("The download of the backup file broke off ({e})."))?;
    if sha256 != expected {
        return Err("The backup file on GitHub is not the one that was uploaded: its SHA-256 differs, so it was not restored. Somebody who may write to the repository may have replaced it.".into());
    }
    file.seek(SeekFrom::Start(0)).map_err(|e| format!("The backup file cannot be read again ({e})."))?;
    Ok(file)
}

/// The file of a release from api.github.com with the token, and its size when the answer says it. GitHub answers with a
/// redirect to a signed URL on a host for files: exactly one hop is followed, only to those hosts over TLS, and without
/// the token.
fn download(r: &Restore, asset: u64) -> Result<(Box<dyn Read>, Option<u64>), String> {
    let head = Zeroizing::new(format!(
        "GET /repos/{}/releases/assets/{} HTTP/1.1\r\nHost: {API}\r\nAuthorization: Bearer {}\r\nAccept: application/octet-stream\r\n\
         X-GitHub-Api-Version: 2022-11-28\r\nUser-Agent: temuku-deployer\r\nConnection: close\r\n\r\n",
        r.repository, asset, r.token
    ));
    let (status, location, size, body) = get(API, &head)?;
    let (host, path) = match status {
        200 => return Ok((body, size)),
        301 | 302 | 303 | 307 | 308 => file_host(&location).ok_or("GitHub sent the download to a place that is not one of its hosts for files.")?,
        401 => return Err("GitHub does not accept the backup token any more. Save the repository with a new token, or connect GitHub again, in the hub settings.".into()),
        403 | 404 => return Err(format!("GitHub refused the download (HTTP {status}). The file may be gone with its day, or the token may no longer read the repository.")),
        _ => return Err(format!("GitHub answered the download with HTTP {status}.")),
    };
    drop(body);
    match get(host, &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: temuku-deployer\r\nConnection: close\r\n\r\n"))? {
        (200, _, size, body) => Ok((body, size)),
        (status, ..) => Err(format!("{host} answered the download with HTTP {status}.")),
    }
}

/// `https://HOST/PATH` with HOST one of `FILE_HOSTS` exactly: no other scheme, port or user. The path fits a request line.
fn file_host(location: &str) -> Option<(&'static str, &str)> {
    let rest = location.strip_prefix("https://")?;
    let (host, path) = rest.split_at(rest.find('/')?);
    let host = FILE_HOSTS.into_iter().find(|h| *h == host)?;
    path.bytes().all(|b| b.is_ascii_graphic()).then_some((host, path))
}

/// One request without a body.
fn get(host: &str, head: &str) -> Result<temuku_link::Answer, String> {
    let broke = |e: io::Error| format!("The download from {host} broke off ({e}).");
    let mut s = connect(host).map_err(|e| format!("{host} could not be reached from the server ({e})."))?;
    s.write_all(head.as_bytes()).and_then(|()| s.flush()).map_err(broke)?;
    temuku_link::answer(s, host, &broke)
}

/// A file for one encrypted dump in the state folder, mode 0600, whose name is gone as soon as it is open.
fn spool(state: &Path) -> io::Result<File> {
    let path = dir(state)?.join(SPOOL);
    clean(state);
    let file = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&path)?;
    fs::remove_file(&path)?;
    Ok(file)
}

/// The folder of the backups below the state folder, made when it is not there.
pub fn dir(state: &Path) -> io::Result<PathBuf> {
    let dir = state.join("backup");
    state::private_dir(&dir).map(|()| dir)
}

/// What a deployer that died between making and unnaming the file left. Also called at the start.
pub fn clean(state: &Path) {
    let _ = fs::remove_file(state.join("backup").join(SPOOL));
}

/// Counts and hashes what is written, and stops before GitHub's limit or before the disk of the database fills up.
pub struct Capped<W: Write> {
    to: W,
    fd: i32,
    written: u64,
    looked: u64,
    stop: Option<String>,
    hash: digest::Context,
}

impl<W: Write> Capped<W> {
    pub fn new(to: W, fd: i32) -> Self {
        Capped { to, fd, written: 0, looked: 0, stop: None, hash: digest::Context::new(&digest::SHA256) }
    }

    /// What was written, why it stopped, and the hex SHA-256 of it, once it is all on the disk.
    pub fn end(mut self) -> (u64, Option<String>, String) {
        if let (Err(e), None) = (self.to.flush(), &self.stop) {
            self.stop = Some(format!("the file could not be written ({e})."));
        }
        (self.written, self.stop, HEXLOWER.encode(self.hash.finish().as_ref()))
    }
}

impl<W: Write> Write for Capped<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.written + buf.len() as u64 >= MAX_FILE {
            self.stop = Some("it is larger than 2 GB, the most that GitHub takes in one file.".into());
        } else if self.written >= self.looked {
            self.looked += LOOK_EVERY;
            self.stop = too_full(self.fd, 0);
        }
        if self.stop.is_some() {
            return Err(io::Error::other("stopped"));
        }
        let n = self.to.write(buf)?;
        self.hash.update(&buf[..n]);
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.to.flush()
    }
}

/// The backup file on its way from the disk into pg_restore, stopped when the disk runs low as the database grows.
pub struct Watched<R> {
    from: R,
    fd: i32,
    read: u64,
    looked: u64,
}

impl<R> Watched<R> {
    pub fn new(from: R, fd: i32) -> Self {
        Watched { from, fd, read: 0, looked: 0 }
    }
}

impl<R: Read> Read for Watched<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.read >= self.looked {
            self.looked += LOOK_EVERY;
            if let Some(why) = too_full(self.fd, 0) {
                return Err(io::Error::other(why));
            }
        }
        let n = self.from.read(buf)?;
        self.read += n as u64;
        Ok(n)
    }
}

/// Why to stop when `more` bytes would leave less than `MIN_FREE` on the disk of `fd`.
pub fn too_full(fd: i32, more: u64) -> Option<String> {
    match free(fd) {
        Ok(free) if free < MIN_FREE.saturating_add(more) => Some(format!("only {} MB are free on the disk, and the database needs room.", free >> 20)),
        Err(e) => Some(format!("the free space of the disk cannot be read ({e}).")),
        Ok(_) => None,
    }
}

#[cfg(test)]
thread_local! {
    /// What `free` says next in a test, from the end, before it asks the disk again.
    pub static FREE: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn free(fd: i32) -> io::Result<u64> {
    #[cfg(test)]
    if let Some(n) = FREE.with(|f| f.borrow_mut().pop()) {
        return Ok(n);
    }
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatvfs(fd, &mut s) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(s.f_bavail as u64 * s.f_frsize as u64)
}

/// A GitHub host or the bucket over TLS. A test build talks plain HTTP to the address in `TEMUKU_E2E_UPLOADS` instead, whatever the host,
/// and to nothing without it, so no test ever reaches either. The request names the host all the same.
fn connect(host: &str) -> io::Result<Box<dyn temuku_link::Stream>> {
    #[cfg(any(test, feature = "e2e"))]
    {
        let _ = host;
        let to = std::env::var("TEMUKU_E2E_UPLOADS").map_err(|_| io::Error::other("a test build uploads only to TEMUKU_E2E_UPLOADS"))?;
        let tcp = std::net::TcpStream::connect(to)?;
        tcp.set_read_timeout(Some(NET))?;
        tcp.set_write_timeout(Some(NET))?;
        Ok(Box::new(tcp))
    }
    #[cfg(not(any(test, feature = "e2e")))]
    Ok(Box::new(temuku_link::https(host, NET)?))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::{
        fake::{container, Fake},
        state::{State, Version},
    };
    use std::{
        io::BufRead,
        net::TcpListener,
        sync::{Mutex, OnceLock},
        thread,
    };
    use crate::tenant::PSQL;
    use temuku_proto::deploy::{Dump, Restart};

    /// Uploads that the fake GitHub took: path, authorization and body. A file named `refused.*` gets 500. A PUT is one for the
    /// bucket, with its host before the path: it refuses `locked.*`, which is there already, and what ends in `none`.
    pub type Taken = Mutex<Vec<(String, String, Vec<u8>)>>;
    /// Downloads that it was asked for: host, path, authorization (empty without one) and accept.
    type Asked = Mutex<Vec<(String, String, String, String)>>;

    fn asked() -> &'static Asked {
        static ASKED: OnceLock<Asked> = OnceLock::new();
        ASKED.get_or_init(Mutex::default)
    }

    const PLAIN: &str = "PGDMP the dump of a project ";

    /// The file of every download: a dump, encrypted for this identity.
    pub fn file() -> &'static (temuku_age::Identity, Vec<u8>) {
        static FILE: OnceLock<(temuku_age::Identity, Vec<u8>)> = OnceLock::new();
        FILE.get_or_init(|| {
            let identity = temuku_age::Identity::generate().unwrap();
            let mut file = vec![];
            temuku_age::encrypt(&identity.recipient(), PLAIN.as_bytes(), &mut file).unwrap();
            (identity, file)
        })
    }

    /// The backup of a volume for the same identity, asset 9.
    pub fn volume() -> &'static Vec<u8> {
        static VOLUME: OnceLock<Vec<u8>> = OnceLock::new();
        VOLUME.get_or_init(|| {
            let mut out = vec![];
            let tar = crate::archive::tests::good();
            temuku_age::encrypt(&file().0.recipient(), flate2::read::GzEncoder::new(&tar[..], flate2::Compression::fast()), &mut out).unwrap();
            out
        })
    }

    /// GitHub as a download meets it. api.github.com redirects asset 1 and 7 to a host for files that answers in chunks,
    /// 2 to another host, 3 to a host for files that redirects again, 4 to plain HTTP, 5 to a file that was changed, 8 to
    /// the file with its length; 6 is gone.
    fn download(host: &str, path: &str) -> Vec<u8> {
        let file = &file().1;
        let found = |status: &str, location: String| format!("HTTP/1.1 {status}\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n").into_bytes();
        let n = path.rsplit('/').next().unwrap_or_default();
        match host {
            "api.github.com" => match n {
                "1" | "7" => found("302 Found", format!("https://objects.githubusercontent.com/release-asset/{n}?X-Amz-Signature=abc&response-content-type=application%2Foctet-stream")),
                "2" => found("302 Found", "https://evil.example/release-asset/2".into()),
                "3" => found("302 Found", "https://objects.githubusercontent.com/again/3".into()),
                "4" => found("301 Moved Permanently", "http://objects.githubusercontent.com/release-asset/4".into()),
                "5" => found("307 Temporary Redirect", "https://release-assets.githubusercontent.com/changed/5".into()),
                "9" => found("302 Found", "https://release-assets.githubusercontent.com/volume/9".into()),
                "8" => found("302 Found", "https://release-assets.githubusercontent.com/whole/8".into()),
                _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
            },
            "objects.githubusercontent.com" if path.starts_with("/again/") => found("302 Found", "https://objects.githubusercontent.com/release-asset/3?x=1".into()),
            "objects.githubusercontent.com" => {
                let (a, b) = file.split_at(file.len() / 3);
                let chunk = |c: &[u8]| [format!("{:x};ext=1\r\n", c.len()).as_bytes(), c, b"\r\n"].concat();
                [b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec(), chunk(a), chunk(b), b"0\r\n\r\n".to_vec()].concat()
            }
            _ => {
                let served = if path.starts_with("/whole/") { file.clone() } else if path.starts_with("/volume/") { volume().clone() } else { changed() };
                [format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", served.len()).into_bytes(), served].concat()
            }
        }
    }

    /// The file with one byte changed: still for the key, but no longer what age wrote.
    fn changed() -> Vec<u8> {
        let mut changed = file().1.clone();
        let at = changed.len() - 20;
        changed[at] ^= 1;
        changed
    }

    pub fn sha256(bytes: &[u8]) -> String {
        HEXLOWER.encode(digest::digest(&digest::SHA256, bytes).as_ref())
    }

    pub fn github() -> &'static Taken {
        static TAKEN: OnceLock<Taken> = OnceLock::new();
        TAKEN.get_or_init(|| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            // Set once, before any upload of this process.
            std::env::set_var("TEMUKU_E2E_UPLOADS", listener.local_addr().unwrap().to_string());
            thread::spawn(move || {
                for s in listener.incoming().flatten() {
                    let mut from = BufReader::new(s.try_clone().unwrap());
                    let (mut first, mut auth, mut length, mut host, mut accept) = (String::new(), String::new(), 0, String::new(), String::new());
                    from.read_line(&mut first).unwrap();
                    for line in from.by_ref().lines().map_while(Result::ok).take_while(|l| !l.is_empty()) {
                        if let Some(v) = line.strip_prefix("Authorization: ") {
                            auth = v.into();
                        }
                        if let Some(n) = line.strip_prefix("Content-Length: ") {
                            length = n.parse().unwrap();
                        }
                        if let Some(v) = line.strip_prefix("Host: ") {
                            host = v.into();
                        }
                        if let Some(v) = line.strip_prefix("Accept: ") {
                            accept = v.into();
                        }
                    }
                    if first.starts_with("GET ") {
                        let path = first.split(' ').nth(1).unwrap().to_string();
                        let answer = download(&host, &path);
                        asked().lock().unwrap().push((host, path, auth, accept));
                        let _ = (&s).write_all(&answer);
                        continue;
                    }
                    let mut body = vec![0; length];
                    from.read_exact(&mut body).unwrap();
                    let path = first.split(' ').nth(1).unwrap().to_string();
                    if first.starts_with("HEAD ") {
                        let _ = write!(&s, "HTTP/1.1 {}\r\n\r\n", if path.contains("/locked.") { "200 OK\r\nContent-Length: 5" } else { "404 Not Found" });
                        continue;
                    }
                    if first.starts_with("PUT ") {
                        let answer = match () {
                            _ if path.contains("/locked.") => "409 Conflict\r\n\r\n<Error><Code>ObjectLocked</Code></Error>",
                            _ if path.starts_with("/none/") => "404 Not Found\r\n\r\n<Error><Code>NoSuchBucket</Code></Error>",
                            _ => "200 OK\r\nContent-Length: 0\r\n\r\n",
                        };
                        github().lock().unwrap().push((format!("PUT {host}{path}"), auth, body));
                        let _ = write!(&s, "HTTP/1.1 {answer}");
                        continue;
                    }
                    let mut taken = github().lock().unwrap();
                    taken.push((path.clone(), auth, body));
                    let answer = if path.contains("name=refused") { "500 No".to_string() } else { format!("201 Created\r\nContent-Length: 12\r\n\r\n{{\"id\": {:>4}}}", 1000 + taken.len()) };
                    let _ = write!(&s, "HTTP/1.1 {answer}\r\n\r\n");
                }
            });
            Mutex::default()
        })
    }

    pub fn serving(fake: &Fake) {
        let version = Version { job: "1".into(), image: "ghcr.io/acme/pg".into(), tag: "v1".into(), digest: "sha256:1".into(), spec: 0, stop_secs: 1, single: true, domains: vec![], restart: Restart::Always, cron: vec![], network: None, health: None };
        Folder::lock(&fake.deployer.cfg.state, "shop").unwrap().save(&State { current: Some(version), ..Default::default() }).unwrap();
    }

    fn backup(identity: &temuku_age::Identity, dumps: &[(&str, &str)]) -> Backup {
        let dumps = dumps.iter().map(|(database, asset)| Dump { database: database.to_string(), asset: asset.to_string(), owner: None }).collect();
        Backup { recipient: identity.recipient().to_string(), repository: "acme/backups".into(), release: 42, token: "github_pat_11A_secret".into(), dumps, others: None, globals: None, copy: None }
    }

    /// No file of a backup is left in the state folder.
    pub fn nothing_left(fake: &Fake) {
        let dir = fake.deployer.cfg.state.join("backup");
        assert_eq!(fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0), 0, "a file stayed in {}", dir.display());
    }

    #[test]
    fn dumps_each_database_as_its_owner_encrypts_and_uploads_and_keeps_nothing() {
        let taken = github();
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        serving(&fake);
        let identity = temuku_age::Identity::generate().unwrap();
        let b = backup(&identity, &[("postgres", "postgres.dump.age"), ("my-shop", "my-shop.031500.dump.age"), ("broken", "broken.dump.age"), ("refused", "refused.dump.age")]);
        let (dumps, others) = fake.deployer.run_backup("shop", &b).unwrap();
        // The fake Postgres also has others, which nobody asked for: named only, as for an older hub.
        assert_eq!(others, ["bad name", "left-alone", "legacy", "temuku_restore_test"]);
        let errors: Vec<_> = dumps.iter().map(|d| d.error.as_deref()).collect();
        assert_eq!(errors[..2], [None, None]);
        assert_eq!(errors[2], Some("pg_dump of broken ended with exit code 1. pg_dump: error: database \"broken\" does not exist"));
        assert_eq!(errors[3], Some("GitHub answered the upload with HTTP 500."));
        nothing_left(&fake);

        // pg_dump as the superuser only in `postgres`, without a shell, its output streamed.
        let execs = fake.execs.lock().unwrap();
        let cmd = |i: usize| execs[i].0["Cmd"].clone();
        assert_eq!(cmd(0), serde_json::json!(["pg_dump", "--format=custom", "--no-password", LOCK_WAIT, "--username=postgres", "--dbname=postgres"]));
        assert_eq!(cmd(4).as_array().unwrap()[7..9], ["--username=postgres", "--dbname=postgres"], "listed by the superuser in postgres");
        assert_eq!(cmd(1), serde_json::json!(["pg_dump", "--format=custom", "--no-password", LOCK_WAIT, "--username=my-shop", "--dbname=my-shop"]));
        assert_eq!((execs[0].0["AttachStdout"].as_bool(), execs[0].0["AttachStdin"].as_bool(), execs[0].0["Env"].clone()), (Some(true), Some(false), serde_json::json!([])));
        drop(execs);

        // Each upload went to its release with the token, and opens with the key to the dump.
        let taken = taken.lock().unwrap();
        let (path, auth, body) = taken.iter().find(|(p, ..)| p.contains("name=my-shop.031500.dump.age")).unwrap();
        assert_eq!((path.as_str(), auth.as_str()), ("/repos/acme/backups/releases/42/assets?name=my-shop.031500.dump.age", "Bearer github_pat_11A_secret"));
        assert_eq!(dumps[1].bytes, body.len() as u64);
        // With the id that GitHub gave it and the SHA-256 of what went up; nothing of a file that failed.
        assert_eq!(dumps[1].sha256.as_deref(), Some(sha256(body).as_str()));
        let id = taken.iter().position(|(p, ..)| p.contains("name=my-shop.031500.dump.age")).unwrap() as u64 + 1001;
        assert_eq!(dumps[1].asset_id, Some(id));
        assert_eq!((dumps[3].asset_id, dumps[3].sha256.as_deref()), (None, None));
        let mut plain = vec![];
        temuku_age::decrypt(&identity, &body[..], &mut plain).unwrap();
        assert_eq!(plain, "PGDMP my-shop ".repeat(1000).as_bytes());
    }

    #[test]
    fn says_what_to_do_when_the_owner_may_not_read_its_own_rows() {
        github();
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        serving(&fake);
        let identity = temuku_age::Identity::generate().unwrap();
        let b = backup(&identity, &[("forced", "forced.dump.age")]);
        let (dumps, _) = fake.deployer.run_backup("shop", &b).unwrap();
        let error = dumps[0].error.as_deref().unwrap();
        assert!(error.contains("row-level security policy for table \"t\"") && error.ends_with("Run as postgres, then back up again: ALTER ROLE \"forced\" BYPASSRLS;"), "{error}");
    }

    #[test]
    fn dumps_the_databases_temuku_did_not_make_as_their_owners() {
        let taken = github();
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        serving(&fake);
        let identity = temuku_age::Identity::generate().unwrap();
        let mut b = backup(&identity, &[("postgres", "postgres.031501.dump.age")]);
        b.others = Some(".031501".into());
        let (dumps, others) = fake.deployer.run_backup("shop", &b).unwrap();
        assert!(others.is_empty());
        // Each besides the templates and the database of the weekly test, with its owner and its file.
        let shown: Vec<_> = dumps.iter().map(|d| (d.database.as_str(), d.owner.as_deref(), d.asset.as_deref(), d.error.as_deref())).collect();
        assert_eq!(shown, [
            ("postgres", None, None, None),
            ("bad name", None, None, Some(UNSAFE)),
            ("broken", Some("keeper"), Some("broken.031501.dump.age"), Some("pg_dump of broken ended with exit code 1. pg_dump: error: database \"broken\" does not exist")),
            ("left-alone", Some("keeper"), Some("left-alone.031501.dump.age"), None),
            ("legacy", Some("postgres"), Some("legacy.031501.dump.age"), None),
            ("my-shop", Some("my-shop"), Some("my-shop.031501.dump.age"), None),
        ]);
        nothing_left(&fake);
        // pg_dump as the owner from `datdba`: the superuser only where it owns the database, nothing for an unsafe name.
        let execs = fake.execs.lock().unwrap();
        let users: Vec<String> = execs.iter().map(|(e, _)| e["Cmd"].as_array().unwrap().iter().filter_map(|a| a.as_str()).collect::<Vec<_>>()).filter(|c| c[0] == "pg_dump").map(|c| c[4..].join(" ")).collect();
        assert_eq!(users, ["--username=postgres --dbname=postgres", "--username=keeper --dbname=broken", "--username=keeper --dbname=left-alone", "--username=postgres --dbname=legacy", "--username=my-shop --dbname=my-shop"]);
        drop(execs);
        // Uploaded like the others, and it opens with the key.
        let taken = taken.lock().unwrap();
        let (_, _, body) = taken.iter().find(|(p, ..)| p.ends_with("/releases/42/assets?name=left-alone.031501.dump.age")).unwrap();
        assert_eq!((dumps[3].bytes, dumps[3].sha256.as_deref()), (body.len() as u64, Some(sha256(body).as_str())));
        let mut plain = vec![];
        temuku_age::decrypt(&identity, &body[..], &mut plain).unwrap();
        assert_eq!(plain, "PGDMP left-alone ".repeat(1000).as_bytes());
    }

    #[test]
    fn refuses_what_is_not_allowed_and_leaves_nothing_on_failure() {
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |asked| asked.ends_with("/exec").then_some("no such container"));
        let identity = temuku_age::Identity::generate().unwrap();
        let ok = backup(&identity, &[("postgres", "postgres.dump.age")]);
        assert_eq!(fake.deployer.run_backup("shop", &ok).unwrap_err(), "shop was not deployed yet.");
        serving(&fake);
        let (mut token, mut recipient) = (ok.clone(), ok.clone());
        (token.token, recipient.recipient) = ("ghp_x".into(), "age1notakey".into());
        for bad in [token, recipient, backup(&identity, &[("x;y", "x;y.dump.age")])] {
            assert!(fake.deployer.run_backup("shop", &bad).unwrap_err().contains("not allowed"));
        }
        let (failed, _) = fake.deployer.run_backup("shop", &ok).unwrap();
        assert_eq!(failed[0].error.as_deref(), Some("pg_dump could not run. Docker says: no such container."));
        nothing_left(&fake);
        // One at a time.
        let _held = fake.deployer.backing.lock().unwrap();
        assert!(fake.deployer.run_backup("shop", &ok).unwrap_err().starts_with("Another backup runs"));
    }

    pub fn bucket(name: &str) -> Bucket {
        Bucket { endpoint: "https://acme.r2.cloudflarestorage.com".into(), region: "auto".into(), name: name.into(), access_key: "0a1b".into(), secret_key: "s3cret-bucket-key".into(), prefix: "backup/abcd1234/shop-7/2026-12-30".into() }
    }

    #[test]
    fn every_file_also_goes_to_the_bucket_and_neither_keeps_it_from_the_other() {
        let taken = github();
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        serving(&fake);
        let identity = temuku_age::Identity::generate().unwrap();
        let mut b = backup(&identity, &[("copy", "copy.dump.age"), ("refused", "refused.dump.age"), ("locked", "locked.dump.age"), ("broken", "broken.dump.age")]);
        (b.globals, b.copy) = (Some("globals.sql.age".into()), Some(bucket("copies")));
        let (dumps, _) = fake.deployer.run_backup("shop", &b).unwrap();
        let said: Vec<_> = dumps.iter().map(|d| (d.database.as_str(), d.error.as_deref(), d.copy_error.as_deref())).collect();
        assert_eq!(said, [
            ("copy", None, None),
            ("refused", Some("GitHub answered the upload with HTTP 500. The copy in the bucket worked."), None),
            ("locked", None, Some("The bucket already holds a file of that name, and it is never replaced. The next backup gets another name.")),
            ("broken", Some("pg_dump of broken ended with exit code 1. pg_dump: error: database \"broken\" does not exist"), None),
            ("globals", None, None),
        ]);
        assert_eq!((dumps[4].asset.as_deref(), dumps[4].asset_id.is_some()), (Some("globals.sql.age"), true));
        nothing_left(&fake);
        let execs = fake.execs.lock().unwrap();
        assert!(execs.iter().any(|(e, _)| e["Cmd"] == serde_json::json!(["pg_dumpall", "--globals-only", "--no-password", "--username=postgres"])));
        drop(execs);
        // The same encrypted bytes, signed, without the secret key.
        let taken = taken.lock().unwrap();
        let (_, _, first) = taken.iter().find(|(p, ..)| p.ends_with("?name=copy.dump.age")).unwrap();
        let (_, auth, copy) = taken.iter().find(|(p, ..)| p == "PUT acme.r2.cloudflarestorage.com/copies/backup/abcd1234/shop-7/2026-12-30/copy.dump.age").unwrap();
        assert!(first == copy && !first.is_empty());
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=0a1b/") && !auth.contains("s3cret"), "{auth}");
        drop(taken);

        // A bucket that is not there never fails the backup. Without a release only the copy is made.
        let mut b = backup(&identity, &[("alone", "alone.dump.age")]);
        b.copy = Some(bucket("none"));
        let (dumps, _) = fake.deployer.run_backup("shop", &b).unwrap();
        assert_eq!((dumps[0].error.as_deref(), dumps[0].copy_error.as_deref()), (None, Some("There is no bucket of that name at this endpoint. Check both.")));
        (b.release, b.copy) = (0, Some(bucket("copies")));
        let (dumps, _) = fake.deployer.run_backup("shop", &b).unwrap();
        assert_eq!((dumps[0].error.as_deref(), dumps[0].copy_error.as_deref()), (Some("GitHub made no release for it. The copy in the bucket worked."), None));
    }

    /// With the SHA-256 of the file that the fake GitHub serves for `asset`, as the hub would have it from the upload.
    fn restore(asset: u64, owner: &str, database: Option<&str>) -> Restore {
        let mark = if owner == "postgres" { String::new() } else { "0c".repeat(16) };
        let identity = file().0.to_secret().to_string();
        let sha256 = sha256(&if asset == 5 { changed() } else { file().1.clone() });
        Restore { repository: "acme/backups".into(), asset, token: "github_pat_11A_secret".into(), identity, owner: owner.into(), mark, database: database.map(String::from), sha256, sandbox: None }
    }

    fn dropped(database: &str) -> String {
        format!("{SAFE_PATH}DROP DATABASE IF EXISTS \"{database}\" WITH (FORCE);\n")
    }

    #[test]
    fn restores_through_one_redirect_that_never_gets_the_token() {
        github();
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        serving(&fake);
        assert_eq!(fake.deployer.run_restore("shop", &restore(1, "my-shop", Some("my-shop_restored_20261219"))), Ok(3));
        let calls: Vec<_> = asked().lock().unwrap().iter().filter(|(_, p, ..)| p.ends_with("/assets/1") || p.starts_with("/release-asset/1?")).cloned().collect();
        let call = |host: &str, path: &str, auth: &str, accept: &str| (host.to_string(), path.to_string(), auth.to_string(), accept.to_string());
        assert_eq!(calls, [
            call("api.github.com", "/repos/acme/backups/releases/assets/1", "Bearer github_pat_11A_secret", "application/octet-stream"),
            call("objects.githubusercontent.com", "/release-asset/1?X-Amz-Signature=abc&response-content-type=application%2Foctet-stream", "", ""),
        ]);
        let execs = fake.execs.lock().unwrap();
        let cmd = |i: usize| execs[i].0["Cmd"].clone();
        // Made empty by the superuser in `postgres`, for a role that is Temuku's, and nothing is dropped first.
        assert_eq!(cmd(0), serde_json::json!(PSQL));
        let made = &execs[0].1;
        assert!(made.contains("CREATE DATABASE \"my-shop_restored_20261219\" OWNER \"my-shop\" TEMPLATE template0;\nREVOKE ALL ON DATABASE \"my-shop_restored_20261219\" FROM PUBLIC;"), "{made}");
        assert!(made.contains("r.rolsuper OR") && made.contains(&format!("'temuku {}'", "0c".repeat(16))) && !made.contains("DROP"), "{made}");
        // pg_restore as the owner, the plain dump on its stdin: no file, no env.
        assert_eq!(cmd(1), serde_json::json!(["pg_restore", "--no-owner", "--no-privileges", "--single-transaction", "--exit-on-error", "--no-password", "--username=my-shop", "--dbname=my-shop_restored_20261219"]));
        assert_eq!((execs[1].1.as_str(), &execs[1].0["Env"]), (PLAIN, &serde_json::json!([])));
        assert_eq!(cmd(2).as_array().unwrap()[7..9], ["--username=my-shop", "--dbname=my-shop_restored_20261219"]);
        assert_eq!(execs.len(), 3, "a restore that worked keeps its database");
    }

    #[test]
    fn the_weekly_test_drops_its_database_on_every_path() {
        github();
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        serving(&fake);
        // `postgres` by the superuser, then a changed file, then a pg_restore that fails.
        assert_eq!(fake.deployer.run_restore("shop", &restore(7, "postgres", None)), Ok(3));
        let changed = fake.deployer.run_restore("shop", &restore(5, "my-shop", None)).unwrap_err();
        assert!(changed.starts_with("The backup file does not open with the backup key"), "{changed}");
        let failed = fake.deployer.run_restore("shop", &restore(7, "broken", None)).unwrap_err();
        assert!(failed.contains("pg_restore ended with exit code 1. pg_restore: error: could not execute query"), "{failed}");
        let execs = fake.execs.lock().unwrap();
        let sql: Vec<&str> = execs.iter().filter(|(b, _)| b["Cmd"] == serde_json::json!(PSQL)).map(|(_, input)| input.as_str()).collect();
        let test = check::TEST_DATABASE;
        assert_eq!(sql.iter().filter(|i| **i == dropped(test)).count(), 3, "{sql:?}");
        let made: Vec<&&str> = sql.iter().filter(|i| i.contains("CREATE DATABASE")).collect();
        assert_eq!(made.len(), 3);
        assert!(made.iter().all(|i| i.contains(&format!("DROP DATABASE IF EXISTS \"{test}\" WITH (FORCE);\nCREATE DATABASE \"{test}\""))), "dropped before it is made");
        assert!(made[0].contains("OWNER \"postgres\"") && !made[0].contains("rolsuper"), "{}", made[0]);
        assert!(!fake.deployer.cfg.state.join("backup/testing-shop").exists());
    }

    #[test]
    fn the_weekly_test_runs_in_a_postgres_of_its_own_that_is_always_removed() {
        use temuku_proto::deploy::Sandbox;
        github();
        let asked = std::sync::Arc::new(Mutex::new(vec![]));
        let (seen, mut start) = (asked.clone(), 0);
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], move |a| {
            seen.lock().unwrap().push(a.to_string());
            start += i32::from(a.ends_with("/temuku-sandbox/start"));
            (start == 3 && a.ends_with("/temuku-sandbox/start")).then_some("no memory left")
        });
        serving(&fake);
        let gone = || assert_eq!(fake.containers.lock().unwrap().len(), 1, "the container of the test stayed");
        // A database that Temuku did not make, with the roles of its backup.
        let mut r = restore(7, "keeper", None);
        (r.mark, r.sandbox) = (String::new(), Some(Sandbox { globals: Some((8, r.sha256.clone())) }));
        assert_eq!(fake.deployer.run_restore("shop", &r), Ok(3));
        gone();
        {
            let execs = fake.execs.lock().unwrap();
            let cmds: Vec<_> = execs.iter().map(|(e, _)| e["Cmd"].as_array().unwrap().iter().filter_map(|a| a.as_str()).collect::<Vec<_>>().join(" ")).collect();
            assert_eq!(cmds[1], "psql -X -q --no-password --username=postgres --dbname=postgres", "the roles, without a stop at an error");
            assert_eq!(cmds[3], "pg_restore --single-transaction --exit-on-error --no-password --username=postgres --dbname=temuku_restore_test");
            assert_eq!((execs[1].1.as_str(), execs[3].1.as_str()), (PLAIN, PLAIN));
            assert_eq!(execs[2].1, "CREATE DATABASE \"temuku_restore_test\" OWNER \"keeper\" TEMPLATE template0;\n");
            // Nothing of it in the real Postgres.
            let asked = asked.lock().unwrap();
            assert!(asked.iter().filter(|a| a.ends_with("/exec")).all(|a| a == "POST /containers/temuku-sandbox/exec"), "{asked:?}");
        }
        // Without the roles its owner is made. A file that was changed, and a container that does not start.
        r.sandbox = Some(Sandbox::default());
        r.asset = 5;
        r.sha256 = sha256(&changed());
        let e = fake.deployer.run_restore("shop", &r).unwrap_err();
        assert!(e.starts_with("The backup file does not open with the backup key"), "{e}");
        assert!(fake.execs.lock().unwrap().iter().any(|(_, sql)| sql.starts_with("CREATE ROLE \"keeper\";\nCREATE DATABASE")));
        gone();
        assert_eq!(fake.deployer.run_restore("shop", &r).unwrap_err(), "The Postgres for the test did not start. Docker says: no memory left.");
        gone();
        nothing_left(&fake);
    }

    #[test]
    fn a_file_that_is_not_the_uploaded_one_never_reaches_pg_restore() {
        github();
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        serving(&fake);
        // Another file for the same key, as anybody who may write to the repository can upload: for `postgres`, restored
        // by the superuser, and for a project, and for the weekly test.
        for (owner, database) in [("postgres", Some("postgres_restored_20261219")), ("my-shop", Some("my-shop_restored_20261219")), ("postgres", None)] {
            let mut planted = restore(7, owner, database);
            planted.sha256 = sha256(&changed());
            let e = fake.deployer.run_restore("shop", &planted).unwrap_err();
            assert!(e.starts_with("The backup file on GitHub is not the one that was uploaded"), "{e}");
        }
        assert!(fake.execs.lock().unwrap().is_empty(), "nothing was made, nothing restored");
        nothing_left(&fake);
    }

    #[test]
    fn a_restore_needs_room_on_the_disk_before_and_while_it_runs() {
        github();
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        serving(&fake);
        let size = file().1.len() as u64;
        // A file whose size would leave less than MIN_FREE is not downloaded, and nothing is made.
        FREE.with(|f| *f.borrow_mut() = vec![MIN_FREE + size - 1]);
        let e = fake.deployer.run_restore("shop", &restore(8, "my-shop", Some("my-shop_restored_20261219"))).unwrap_err();
        assert!(e.starts_with("The backup file was not downloaded: only 1024 MB are free"), "{e}");
        assert!(fake.execs.lock().unwrap().is_empty());
        // Room for the download (the size is unknown, it comes in chunks), then too little while pg_restore runs: it stops,
        // and the new database goes.
        FREE.with(|f| *f.borrow_mut() = vec![MIN_FREE - 1, MIN_FREE]);
        let e = fake.deployer.run_restore("shop", &restore(7, "my-shop", Some("my-shop_restored_20261219"))).unwrap_err();
        assert!(e.starts_with("The restore broke off (only 1023 MB are free on the disk"), "{e}");
        let execs = fake.execs.lock().unwrap();
        assert_eq!((execs.len(), execs[1].1.as_str(), execs[2].1.as_str()), (3, "", dropped("my-shop_restored_20261219").as_str()), "no byte went to pg_restore");
        assert!(FREE.with(|f| f.borrow().is_empty()));
        drop(execs);
        // With room, the same file restores.
        assert_eq!(fake.deployer.run_restore("shop", &restore(8, "my-shop", Some("my-shop_restored_20261219"))), Ok(3));
        nothing_left(&fake);
    }

    #[test]
    fn follows_one_hop_only_to_a_github_host_for_files() {
        github();
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        serving(&fake);
        for (asset, why) in [(2, "not one of its hosts for files"), (4, "not one of its hosts for files"), (3, "objects.githubusercontent.com answered the download with HTTP 302."), (6, "GitHub refused the download (HTTP 404)")] {
            let e = fake.deployer.run_restore("shop", &restore(asset, "my-shop", Some("my-shop_restored_20261219"))).unwrap_err();
            assert!(e.contains(why), "{asset}: {e}");
            // The download comes first, so nothing was made.
            assert!(fake.execs.lock().unwrap().is_empty(), "{asset}");
        }
        // Never another host, the token only to api.github.com, and one hop.
        let all = asked().lock().unwrap();
        assert!(all.iter().all(|(host, _, auth, _)| (host == "api.github.com") != auth.is_empty() && host != "evil.example"), "{all:?}");
        assert_eq!(all.iter().filter(|(_, p, ..)| p == "/again/3" || p.starts_with("/release-asset/3?")).count(), 1, "{all:?}");
        for bad in ["https://objects.githubusercontent.com:8443/x", "https://u@objects.githubusercontent.com/x", "https://objects.githubusercontent.com.evil.example/x", "https://objects.githubusercontent.com/a b", "https://objects.githubusercontent.com", "//objects.githubusercontent.com/x"] {
            assert!(file_host(bad).is_none(), "{bad}");
        }
        assert_eq!(file_host("https://release-assets.githubusercontent.com/x?a=1"), Some(("release-assets.githubusercontent.com", "/x?a=1")));
    }

    #[test]
    fn makes_nothing_of_a_bad_restore_and_drops_nothing_it_did_not_make() {
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |asked| asked.ends_with("/exec").then_some("no such container"));
        serving(&fake);
        let mut bad = restore(1, "my-shop", Some("my-shop_restored_20261219"));
        bad.identity = "AGE-SECRET-KEY-1NOTAKEY".into();
        assert!(fake.deployer.run_restore("shop", &bad).unwrap_err().contains("not allowed"));
        let e = fake.deployer.run_restore("shop", &restore(8, "my-shop", Some("my-shop_restored_20261219"))).unwrap_err();
        assert!(e.starts_with("The database my-shop_restored_20261219 could not be made: psql could not run.") && !e.contains("dropped"), "{e}");
        // The test drops its database all the same, and says so when it cannot; the next start tries again.
        let e = fake.deployer.run_restore("shop", &restore(7, "my-shop", None)).unwrap_err();
        assert!(e.contains("The database temuku_restore_test could not be dropped"), "{e}");
        assert!(fake.deployer.cfg.state.join("backup/testing-shop").exists());
        // One at a time, with the backups.
        let _held = fake.deployer.backing.lock().unwrap();
        assert!(fake.deployer.run_restore("shop", &restore(1, "my-shop", None)).unwrap_err().starts_with("Another backup or restore runs"));
    }

    #[test]
    fn a_start_drops_the_test_database_that_a_dead_deployer_left() {
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        serving(&fake);
        let dir = fake.deployer.cfg.state.join("backup");
        fs::create_dir_all(&dir).unwrap();
        for name in ["testing-shop", "testing-gone", "testing-A", "other"] {
            fs::write(dir.join(name), "").unwrap();
        }
        drop_tests(&fake.deployer.cfg.state);
        let execs = fake.execs.lock().unwrap();
        assert_eq!((execs.len(), execs[0].1.as_str()), (1, dropped(check::TEST_DATABASE).as_str()));
        assert!(!dir.join("testing-shop").exists() && dir.join("testing-gone").exists() && dir.join("other").exists());
    }

    #[test]
    fn stops_at_the_limit_and_a_leftover_goes() {
        let dir = std::env::temp_dir().join(format!("temuku-spool-{}", std::process::id()));
        let file = spool(&dir).unwrap();
        assert_eq!(fs::read_dir(dir.join("backup")).unwrap().count(), 0, "open, without a name");
        fs::write(dir.join("backup").join(SPOOL), "left").unwrap();
        clean(&dir);
        assert_eq!(fs::read_dir(dir.join("backup")).unwrap().count(), 0);
        let mut capped = Capped::new(io::sink(), file.as_raw_fd());
        (capped.written, capped.looked) = (MAX_FILE - 10, u64::MAX);
        assert!(capped.write(&[0; 9]).is_ok() && capped.write(&[0; 9]).is_err());
        assert!(capped.end().1.unwrap().contains("larger than 2 GB"));
        let _ = fs::remove_dir_all(dir);
    }
}
