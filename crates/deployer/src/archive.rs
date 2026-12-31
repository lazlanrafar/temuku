//! Backups of what is not in a Postgres: the volumes of an app as a tar, and the RDB file of a Redis that Temuku runs.
//!
//! Volumes: they are read once while the app runs, to see that they fit. Then the container is paused, not stopped, so all of
//! them are from one moment, and is unpaused on every path: at most `PAUSED` later, and after a crash by the next start, which finds the note that is on the disk before the pause. Docker
//! reads a volume through a second container of the same image that mounts it and is never started, because a read locks the
//! container it asks for, and the app must be free to go on at any moment. The deployer itself may not write below
//! /var/lib/docker, so it never touches a volume but through Docker.
//!
//! A restore reads the whole file first, so a broken one changes nothing. Then the app stops, what is in the volume is copied
//! into a volume `NAME-before-YYYYMMDDHHMMSS`, the volume is emptied by this program in a container without a network, and
//! the backup is unpacked by Docker, shut into that container. When something fails the copy goes back. The app starts again
//! on every path, after a crash too.
use crate::{
    address,
    backup::{dir, fetch, Capped, Files, Target, Watched},
    docker,
    job::{certain, Deployer},
    state::{self, Folder, Version},
};
use flate2::{read::GzEncoder, write::GzDecoder, Compression};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::HashSet,
    fs, io::{self, Read, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::Arc,
    thread::{self, sleep},
    time::{Duration, Instant},
};
use temuku_age::{Identity, Recipient};
use temuku_proto::{
    cron::ymd,
    deploy::{check, Archive, Dumped, FromDeployer, Restore},
};

/// The longest that an app stands still for its backup. Then it goes on, and the backup failed.
const PAUSED: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 120 });
/// Docker says nothing for this long while it reads a volume.
const SILENCE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });
/// Of Docker for unpacking, and of the container that empties a volume.
const UNPACK: Duration = Duration::from_secs(1800);
const AGAIN: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 2000 });
/// Docker finishes an order also when the deployer that gave it is gone.
const LATE: Duration = Duration::from_secs(5);
/// How long a Redis may take to write its RDB file.
const BGSAVE: Duration = Duration::from_secs(600);
const REDIS: Duration = Duration::from_secs(30);

/// Containers that are only there for one backup or restore, with this label. One runs at a time, so the names are fixed.
pub const HELPER: &str = "temuku.helper";
const FROM: &str = "temuku-volume-from";
const TO: &str = "temuku-volume-to";
const EMPTY: &str = "temuku-volume-empty";
/// Where a helper mounts volumes, each in a folder of its name, which the paths in the tar start with. No image has it: Docker
/// would copy what an image has there into an empty volume.
const VOLUMES: &str = "/temuku-volumes";
/// The argument of this program that empties the volumes below `VOLUMES`.
pub const EMPTY_VOLUMES: &str = "empty-volumes";

/// `backup/paused-APP` holds the id of the container while it is paused, `backup/restoring-APP` a `Restoring`.
const PAUSED_NOTE: &str = "paused-";
const RESTORING_NOTE: &str = "restoring-";

/// What a restore that did not end has to undo.
#[derive(Serialize, Deserialize, Clone)]
struct Restoring {
    /// It ran before, so it starts again.
    container: Option<String>,
    image: String,
    volume: String,
    before: String,
    /// The volume is no longer what it was: `before` has all of it.
    replacing: bool,
}

/// `image` names one that the server has, so nothing is downloaded. Never started, unless `empties`.
fn helper(name: &str, image: &str, volumes: &[(String, String)], read_only: bool, empties: bool) -> docker::Result<()> {
    let mut mounts: Vec<_> = volumes.iter().map(|(source, name)| json!({ "Type": "volume", "Source": source, "Target": format!("{VOLUMES}/{name}"), "ReadOnly": read_only })).collect();
    if empties {
        mounts.push(json!({ "Type": "bind", "Source": program()?, "Target": "/temuku-deployer", "ReadOnly": true }));
    }
    docker::create(name, &json!({
        "Image": image, "User": "0:0", "Entrypoint": ["/temuku-deployer", EMPTY_VOLUMES], "Cmd": [], "Healthcheck": { "Test": ["NONE"] }, "Labels": { HELPER: "true", "traefik.enable": "false" },
        "HostConfig": { "NetworkMode": "none", "Mounts": mounts, "CapDrop": ["ALL"], "CapAdd": ["DAC_OVERRIDE", "FOWNER"], "SecurityOpt": ["no-new-privileges"], "PidsLimit": 64, "Memory": 64 << 20,
            "LogConfig": { "Type": "json-file", "Config": { "max-size": "1m", "max-file": "1" } } },
    }))
}

/// This program on the server. It is static, so it runs in a container of any image.
pub fn program() -> docker::Result<PathBuf> {
    std::env::current_exe().ok().filter(|p| p.is_file()).ok_or_else(|| docker::Error::Stopped("The program of the deployer was replaced while it runs. Restart it: systemctl restart temuku-deployer".into()))
}

/// Removes what a backup, a restore or a test left, with the volumes that have no name. Nothing without our label.
pub fn remove_helpers() -> docker::Result<()> {
    docker::list()?.iter().filter(|c| c.label(HELPER).is_some() && c.name().starts_with("temuku-")).try_for_each(|c| docker::remove(&c.id))
}

/// Deletes everything in the volumes that are mounted here, as `helper` starts it. It takes no path, so it does nothing on
/// the server itself.
pub fn empty_volumes() -> io::Result<()> {
    empty_below(Path::new(VOLUMES))
}

fn empty_below(root: &Path) -> io::Result<()> {
    for volume in fs::read_dir(root)? {
        for entry in fs::read_dir(volume?.path())? {
            let entry = entry?;
            match entry.file_type()?.is_dir() {
                // Never follows a link.
                true => fs::remove_dir_all(entry.path())?,
                false => fs::remove_file(entry.path())?,
            }
        }
    }
    Ok(())
}

/// A container that stands still as long as this lives.
struct Paused {
    note: PathBuf,
    id: String,
}

impl Paused {
    fn now(state: &Path, app: &str, id: &str) -> Result<Self, String> {
        let note = state.join("backup").join(format!("{PAUSED_NOTE}{app}"));
        dir(state).and_then(|_| state::replace(&note, &note.with_extension("tmp"), id.as_bytes(), 0o600)).map_err(|e| format!("{app} was not paused, because that cannot be noted in {} ({e}).", state.display()))?;
        // From here on `drop` lets it go on, also when Docker says it did not pause it.
        let paused = Paused { note, id: id.into() };
        docker::pause(id).map_err(|e| format!("{app} could not be paused. {e}."))?;
        Ok(paused)
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        go_on(&self.id);
        let _ = fs::remove_file(&self.note);
    }
}

/// Unpauses until Docker says that the container is not paused, or gone.
fn go_on(id: &str) {
    let mut said = false;
    loop {
        let asked = docker::unpause(id);
        if docker::list().is_ok_and(|all| all.iter().all(|c| c.id != id || c.state != "paused")) {
            return;
        }
        if !said {
            eprintln!("the container {id} is still paused: {}; trying again until it runs", asked.err().map_or("Docker does not say why".into(), |e| e.to_string()));
            said = true;
        }
        sleep(AGAIN);
    }
}

/// The apps with a note of this kind, and its path.
fn notes(state: &Path, kind: &str) -> Vec<(String, PathBuf)> {
    let entries = fs::read_dir(state.join("backup")).into_iter().flatten().flatten();
    entries.filter_map(|e| Some((e.file_name().to_str()?.strip_prefix(kind).filter(|a| check::name(a))?.to_string(), e.path()))).collect()
}

/// The apps that stand still for a backup now, or stood still when a deployer died.
pub fn pausing(state: &Path) -> Vec<String> {
    notes(state, PAUSED_NOTE).into_iter().map(|(app, _)| app).collect()
}

/// Whether the volume of the app is being restored.
pub fn restoring(state: &Path, app: &str) -> bool {
    state.join("backup").join(format!("{RESTORING_NOTE}{app}")).exists()
}

/// Lets every app go on that a deployer left standing still. Returns their containers. Also what `temuku-deployer unpause`
/// does, which systemd runs when the deployer stopped and may not come back. The notes stay for the next start, because
/// Docker may carry out the last order of a dead deployer after this.
pub fn unpause(state: &Path) -> Vec<String> {
    let mut paused = vec![];
    for (_, note) in notes(state, PAUSED_NOTE) {
        // An id of Docker, but it goes into a path.
        if let Some(id) = fs::read_to_string(&note).ok().filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
            go_on(&id);
            paused.push(id);
        }
    }
    paused
}

impl Deployer {
    pub fn archive(self: &Arc<Self>, ask: u32, app: String, archive: Archive) {
        self.answer(move |d| match d.run_archive(&app, &archive) {
            Ok(files) => FromDeployer::Archive { ask, files, error: None },
            Err(e) => FromDeployer::Archive { ask, files: vec![], error: Some(e) },
        });
    }

    pub fn run_archive(&self, app: &str, a: &Archive) -> Result<Vec<Dumped>, String> {
        let recipient = (check::name(app) && check::archive(a)).then(|| a.recipient.parse::<Recipient>().ok()).flatten();
        let to = recipient.ok_or("The hub asked for a backup with a name, a key or a token that is not allowed.")?;
        let Ok(_one) = self.backing.try_lock() else { return Err("Another backup runs on this server. Try again when it ends.".into()) };
        let target = Target { repository: &a.repository, release: a.release, token: &a.token, copy: a.copy.as_ref() };
        if let Some(asset) = &a.redis {
            return Ok(vec![target.send("redis", asset, self.redis(app, &to))]);
        }
        let names: Vec<&str> = a.volumes.iter().map(|v| v.name.as_str()).collect();
        let packed = self.volumes(app, &names, &to);
        let _ = certain(app, remove_helpers);
        // The app runs again, so an upload may take its time.
        Ok(a.volumes.iter().zip(packed?).map(|(v, file)| target.send(&v.name, &v.asset, file)).collect())
    }

    /// Each volume as an encrypted file, all while the app stands still. A deploy of the app waits meanwhile: its new version
    /// would write to the same volumes. An app that is stopped is not paused.
    ///
    /// shortcut: a scheduled job that runs beside the app is not paused, so what it writes meanwhile may be torn; pause its
    /// container too when an app needs that.
    fn volumes(&self, app: &str, names: &[&str], to: &Recipient) -> Result<Vec<Files>, String> {
        let (_folder, current) = self.deployed(app)?;
        let container = docker::find(app, &current.job).map_err(|e| e.to_string())?.ok_or_else(|| format!("The container of {app} is gone. Deploy it again."))?;
        let mounted = mounted(&container.id, app, names)?;
        remove_helpers().and_then(|()| helper(FROM, &image(&current), &mounted, true, false)).map_err(|e| format!("The volumes of {app} could not be opened. {e}."))?;
        let paused = match container.state.as_str() {
            "running" => {
                self.fits(app, names, to)?;
                Some(Paused::now(&self.cfg.state, app, &container.id)?)
            }
            _ => None,
        };
        let until = Instant::now() + PAUSED;
        let files = names.iter().map(|name| self.volume(name, until, to)).collect();
        drop(paused);
        Ok(files)
    }

    fn volume(&self, name: &str, until: Instant, to: &Recipient) -> Files {
        let tar = tar(name, until)?;
        self.encrypted(&format!("the volume {name}"), |file| temuku_age::encrypt(to, tar, file))
    }

    /// Reads the volumes once while the app runs, to nowhere: one that is too large or too slow must never stop the app, and
    /// certainly not again at every backup.
    fn fits(&self, app: &str, names: &[&str], to: &Recipient) -> Result<(), String> {
        let until = Instant::now() + PAUSED;
        let not = |name: &str, why: &str| format!("The volume {name} was not backed up, and {app} was not paused for it: {why}");
        let large = |name: &str, why: &str| format!("{} Make the volume smaller, or turn the backups of {app} off.", not(name, why));
        let disk = dir(&self.cfg.state).and_then(fs::File::open).map_err(|e| format!("{} cannot be read ({e}).", self.cfg.state.display()))?;
        let mut all = 0;
        for name in names {
            let tar = tar(name, until)?;
            let mut nowhere = Capped::new(io::sink(), disk.as_raw_fd());
            let read = temuku_age::encrypt(to, tar, &mut nowhere);
            let (size, stop, _) = nowhere.end();
            if let Some(why) = stop {
                return Err(large(name, &why));
            }
            match read {
                // A file that got shorter meanwhile ends the tar. It stands still in the pause.
                Err(temuku_age::Error::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {}
                Err(temuku_age::Error::Io(e)) if e.kind() == io::ErrorKind::TimedOut => return Err(large(name, &format!("{e}."))),
                Err(e) => return Err(not(name, &format!("{e}."))),
                Ok(()) => {}
            }
            all += size;
        }
        crate::backup::too_full(disk.as_raw_fd(), all).map_or(Ok(()), |why| Err(format!("The volumes of {app} were not backed up, and it was not paused for it: {why}")))
    }

    /// Redis writes its RDB file beside its work, from one moment. Its password is in the env of the container already.
    fn redis(&self, app: &str, to: &Recipient) -> Files {
        let container = crate::backup::serving(&self.cfg.state, app)?;
        let before = persistence(&container)?;
        // Waits for an AOF rewrite that runs. Refused while another save does, which then is as good.
        if let (Err(e), false) = (redis_cli(&container, &["-e", "BGSAVE", "SCHEDULE"]), before.saving) {
            return Err(format!("Redis did not start to save. {e}"));
        }
        let until = Instant::now() + BGSAVE;
        loop {
            let now = persistence(&container)?;
            match now.saving {
                false if now.saves > before.saves => break,
                false if !now.ok => return Err("Redis could not write its RDB file. Its log says why; often the memory or the disk is full.".into()),
                _ if Instant::now() >= until => return Err(format!("Redis did not end its save within {} minutes.", BGSAVE.as_secs() / 60)),
                _ => sleep(Duration::from_millis(200)),
            }
        }
        // As the hub makes it: `/data`, and the name that Redis gives the file. A later save puts a new file in its place, and
        // this one is read to its end.
        self.output(&container, &["cat", "/data/dump.rdb"].map(String::from), "The read of the RDB file", "Redis", to)
    }

    pub fn restore_volume(self: &Arc<Self>, ask: u32, app: String, volume: String, restore: Restore) {
        // The token and the key are wiped when `restore` goes, with this closure.
        self.answer(move |d| match d.run_restore_volume(&app, &volume, &restore) {
            Ok(tables) => FromDeployer::Restore { ask, tables, error: None },
            Err(e) => FromDeployer::Restore { ask, tables: 0, error: Some(e) },
        });
    }

    /// Returns the number of files.
    pub fn run_restore_volume(&self, app: &str, volume: &str, r: &Restore) -> Result<u64, String> {
        let key = (check::name(app) && check::restore_volume(volume, r)).then(|| r.identity.parse::<Identity>().ok()).flatten();
        let key = key.ok_or("The hub asked for a restore with a name, a key or a token that is not allowed.")?;
        let Ok(_one) = self.backing.try_lock() else { return Err("Another backup or restore runs on this server. Try again when it ends.".into()) };
        let file = fetch(&self.cfg.state, r, r.asset, &r.sha256)?;
        // To its end and only looked at: from here on it is known to be whole, for this key and without a path that leaves it.
        let read = unpacked(&key, &file, volume, &mut io::sink()).map_err(|e| format!("The backup file cannot be unpacked, so nothing was changed: {e}"))?;
        if r.sandbox.is_some() {
            return Ok(read.files);
        }
        if let Some(why) = crate::backup::too_full(file.as_raw_fd(), read.bytes) {
            return Err(format!("Nothing was changed: {why}"));
        }

        let (folder, current) = self.deployed(app)?;
        let text = |e: docker::Error| format!("Nothing was changed. {e}.");
        let all = docker::ours().map_err(text)?;
        let runs = || {
            let left = all.iter().any(|c| c.label(docker::APP) == Some(app) && c.state == "running" && c.label(docker::JOB).is_some_and(|j| j.contains(crate::cron::LABEL)));
            (left || self.cron.runs(app)).then(|| format!("A scheduled job of {app} runs and may use the volume. Nothing was changed. Try again when it ends."))
        };
        if let Some(why) = runs() {
            return Err(why);
        }
        let container = all.iter().find(|c| c.label(docker::APP) == Some(app) && c.label(docker::JOB) == Some(&current.job)).ok_or_else(|| format!("The container of {app} is gone. Deploy it again."))?;
        let source = mounted(&container.id, app, &[volume])?.remove(0).0;
        program().and_then(|_| remove_helpers()).map_err(text)?;
        let before = format!("{source}{}{}", docker::BEFORE, stamp(crate::cron::now()));
        let mut note = Restoring { container: matches!(container.state.as_str(), "running" | "restarting" | "paused").then(|| container.id.clone()), image: image(&current), volume: source, before, replacing: false };
        self.note(app, &note).map_err(|e| format!("Nothing was changed, because the restore cannot be noted in {} ({e}).", self.cfg.state.display()))?;
        // One that started before it could see the note.
        if let Some(why) = runs() {
            let _ = fs::remove_file(self.cfg.state.join("backup").join(format!("{RESTORING_NOTE}{app}")));
            return Err(why);
        }
        if let (Some(id), Ok(mut state)) = (&note.container, folder.load()) {
            address::note(id, &mut state.addresses);
            let _ = folder.save(&state);
        }
        let done = docker::stop(&container.id, current.stop_secs).map_err(|e| format!("{app} could not be stopped. {e}.")).and_then(|()| self.replaced(app, volume, &mut note, read.bytes, |to| unpacked(&key, &file, volume, to).map(drop)));
        match done {
            Ok(()) => {
                // The copy of what was there stays, for the one who asked.
                note.replacing = false;
                note.before.clear();
                let _ = self.note(app, &note);
                self.put_back(app, &note).map(|()| read.files).map_err(|e| format!("The volume {volume} was restored, but {e}"))
            }
            Err(why) => match self.put_back(app, &note) {
                Ok(()) => Err(format!("{why} The volume {volume} is as it was, and {app} is as it was.")),
                Err(e) => Err(format!("{why} Then {e}")),
            },
        }
    }

    /// Copies the volume, empties it and fills it with the tar that `write` gives.
    fn replaced(&self, app: &str, name: &str, note: &mut Restoring, bytes: u64, write: impl FnOnce(&mut dyn Write) -> Result<(), String>) -> Result<(), String> {
        docker::volume(&note.before, app).and_then(|()| self.copied(&note.image, name, &note.volume, &note.before)).map_err(|e| format!("What is in the volume {name} could not be copied first. {e}."))?;
        // The copy took its room.
        if let Some(why) = dir(&self.cfg.state).and_then(fs::File::open).ok().and_then(|f| crate::backup::too_full(f.as_raw_fd(), bytes)) {
            return Err(format!("There is no room for the backup: {why}"));
        }
        note.replacing = true;
        self.note(app, note).map_err(|e| format!("The restore cannot be noted ({e})."))?;
        let filled = emptied(&note.image, name, &note.volume).and_then(|()| {
            helper(TO, &note.image, &[(note.volume.clone(), name.to_string())], false, false)?;
            docker::unpack(TO, VOLUMES, UNPACK, |to| write(to).map_err(io::Error::other))
        });
        let _ = certain(app, remove_helpers);
        filled.map_err(|e| format!("The backup could not be unpacked. {e}."))
    }

    /// All of one volume into an empty one, stopped before the disk is full.
    fn copied(&self, image: &str, name: &str, from: &str, to: &str) -> docker::Result<()> {
        remove_helpers()?;
        helper(FROM, image, &[(from.into(), name.into())], true, false)?;
        helper(TO, image, &[(to.into(), name.into())], false, false)?;
        let disk = dir(&self.cfg.state).and_then(fs::File::open)?;
        let tar = Checked { from: docker::pack(FROM, &format!("{VOLUMES}/{name}"), SILENCE)?, walk: Walk::new(name), until: None };
        docker::unpack(TO, VOLUMES, UNPACK, |out| io::copy(&mut Watched::new(tar, disk.as_raw_fd()), out).map(drop))?;
        remove_helpers()
    }

    fn note(&self, app: &str, note: &Restoring) -> io::Result<()> {
        let path = dir(&self.cfg.state)?.join(format!("{RESTORING_NOTE}{app}"));
        state::replace(&path, &path.with_extension("tmp"), &serde_json::to_vec(note)?, 0o600)
    }

    /// Puts back what a restore that failed or was cut off replaced, starts the app if it ran and forgets the note. The app
    /// starts in any case, because `before` keeps what could not be put back.
    fn put_back(&self, app: &str, note: &Restoring) -> Result<(), String> {
        let name = note.volume.strip_prefix(&format!("temuku-{app}-")).unwrap_or_default();
        let _ = certain(app, remove_helpers);
        let back = match note.replacing {
            true => certain(app, || emptied(&note.image, name, &note.volume).and_then(|()| self.copied(&note.image, name, &note.before, &note.volume)))
                .map_err(|e| format!("what was in the volume {name} could not be put back. {e}. All of it is in the volume {} on the server.", note.before)),
            false => Ok(()),
        };
        if back.is_ok() && !note.before.is_empty() {
            let _ = certain(app, || docker::remove_volume(&note.before));
        }
        let _ = certain(app, remove_helpers);
        let started = note.container.as_ref().map_or(Ok(()), |id| {
            let mut addresses = state::load(&self.cfg.state.join("apps").join(app)).unwrap_or_default().addresses;
            let seat = self.seat(app, &note.image, &addresses);
            // Docker may need a moment, as after a start of the server.
            let mut tries = 0;
            loop {
                match certain(app, || self.start(&seat, app, id, &mut addresses).map(|moved| moved.iter().for_each(|m| eprintln!("{m}")))) {
                    Err(e) if tries < 5 && !e.missing() => sleep(AGAIN),
                    other => break other,
                }
                tries += 1;
            }
        });
        let _ = fs::remove_file(self.cfg.state.join("backup").join(format!("{RESTORING_NOTE}{app}")));
        let started = started.map_err(|e| format!("{app} could not be started again. {e}."));
        match (back, started) {
            (Err(a), Err(b)) => Err(format!("{a} And {b}")),
            (a, b) => a.and(b),
        }
    }

    /// Before anything else: what a deployer that died in the middle left. An app goes on, a volume gets back what was in it,
    /// and the containers of a backup, a restore or a test go.
    pub fn recover_backups(self: &Arc<Self>) {
        let d = self.clone();
        let spawned = thread::Builder::new().name("recover".into()).spawn(move || {
            let paused = d.recovered();
            sleep(LATE);
            // Once more, for an order that Docker still carried out. Another backup that runs by now has done it itself.
            if let Ok(_one) = d.backing.try_lock() {
                paused.iter().for_each(|id| go_on(id));
                let _ = certain("backups", remove_helpers);
            }
        });
        if let Err(e) = spawned {
            eprintln!("what a backup left is not looked at: {e}");
        }
    }

    /// Returns the containers that it let go on.
    fn recovered(&self) -> Vec<String> {
        let _one = crate::job::lock(&self.backing);
        let paused = unpause(&self.cfg.state);
        notes(&self.cfg.state, PAUSED_NOTE).iter().for_each(|(_, note)| drop(fs::remove_file(note)));
        for (app, path) in notes(&self.cfg.state, RESTORING_NOTE) {
            let _folder = Folder::lock(&self.cfg.state, &app);
            match fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Restoring>(&b).ok()) {
                Some(note) => match self.put_back(&app, &note) {
                    Ok(()) => eprintln!("{app}: a restore of the volume {} was cut off; it is as it was", note.volume),
                    Err(e) => eprintln!("{app}: a restore of the volume {} was cut off, and {e}", note.volume),
                },
                None => drop(fs::remove_file(path)),
            }
        }
        let _ = certain("backups", remove_helpers);
        crate::backup::drop_tests(&self.cfg.state);
        paused
    }

    /// The version that serves or is stopped, and the lock of the app: nobody deploys, stops or removes it meanwhile.
    pub fn deployed(&self, app: &str) -> Result<(Folder, Version), String> {
        let folder = Folder::lock(&self.cfg.state, app).map_err(|e| format!("The state of {app} cannot be read ({e})."))?;
        let current = folder.load().ok().and_then(|s| s.current).ok_or_else(|| format!("{app} was not deployed yet."))?;
        Ok((folder, current))
    }
}

/// By digest, so it is the one that the app was made from.
pub fn image(version: &Version) -> String {
    format!("{}@{}", version.image, version.digest)
}

/// The volume on the server and the name of each: only those that the container of the app was made with.
fn mounted(container: &str, app: &str, names: &[&str]) -> Result<Vec<(String, String)>, String> {
    let setup = docker::setup(container).map_err(|e| e.to_string())?;
    names
        .iter()
        .map(|name| {
            let source = format!("temuku-{app}-{name}");
            let known = setup.mounts.iter().any(|m| m.r#type == "volume" && m.source == source);
            known.then(|| (source, name.to_string())).ok_or_else(|| format!("{app} does not have the volume {name} yet. Deploy it first."))
        })
        .collect()
}

/// A volume as a tar, gzipped at the fastest level, because the app waits for it. Ends with an error at `until`.
fn tar(name: &str, until: Instant) -> Result<impl Read, String> {
    let left = until.saturating_duration_since(Instant::now()).min(SILENCE).max(Duration::from_millis(1));
    let tar = docker::pack(FROM, &format!("{VOLUMES}/{name}"), left).map_err(|e| format!("The volume {name} could not be read. {e}."))?;
    Ok(GzEncoder::new(Checked { from: tar, walk: Walk::new(name), until: Some(until) }, Compression::fast()))
}

fn emptied(image: &str, name: &str, volume: &str) -> docker::Result<()> {
    remove_helpers()?;
    helper(EMPTY, image, &[(volume.into(), name.into())], false, true)?;
    docker::start(EMPTY)?;
    match docker::wait(EMPTY, UNPACK)? {
        0 => remove_helpers(),
        code => Err(docker::Error::Stopped(format!("The volume could not be emptied (exit code {code})"))),
    }
}

/// Decrypts and unzips the file into `to` and follows the tar in it to its end.
fn unpacked(key: &Identity, file: &fs::File, volume: &str, to: &mut dyn Write) -> Result<Walk, String> {
    let mut from = file;
    io::Seek::rewind(&mut from).map_err(|e| format!("it cannot be read again ({e})."))?;
    let mut unzip = GzDecoder::new(Sifted { walk: Walk::new(volume), to });
    temuku_age::decrypt(key, io::BufReader::new(from), &mut unzip).map_err(|e| match e {
        temuku_age::Error::Invalid(why) => format!("it does not open with the backup key: {why}."),
        temuku_age::Error::Io(e) => format!("{e}."),
    })?;
    let sifted = unzip.finish().map_err(|e| format!("{e}."))?;
    sifted.walk.end().map_err(|e| format!("{e}."))
}

struct Persistence {
    saving: bool,
    saves: u64,
    ok: bool,
}

fn persistence(container: &str) -> Result<Persistence, String> {
    let text = redis_cli(container, &["-e", "INFO", "persistence"])?;
    let field = |key: &str| text.lines().find_map(|l| l.trim_end().strip_prefix(key)?.strip_prefix(':'));
    let saves = field("rdb_saves").and_then(|n| n.parse().ok()).ok_or("Redis does not say how often it saved. A backup needs Redis 7 or later.")?;
    Ok(Persistence { saving: field("rdb_bgsave_in_progress") != Some("0"), saves, ok: field("rdb_last_bgsave_status") == Some("ok") })
}

fn redis_cli(container: &str, args: &[&str]) -> Result<String, String> {
    let cmd: Vec<String> = ["redis-cli"].iter().chain(args).map(|a| a.to_string()).collect();
    let mut out = docker::exec_output(container, &cmd, false, REDIS).map_err(|e| format!("redis-cli could not run. {e}."))?;
    let mut text = String::new();
    let read = Read::by_ref(&mut out).take(64 << 10).read_to_string(&mut text);
    let (code, said) = out.end().map_err(|e| format!("redis-cli did not end. {e}."))?;
    match (read, code) {
        (Ok(_), 0) => Ok(text),
        _ => Err(format!("redis-cli ended with exit code {code}. {said}").trim().to_string()),
    }
}

/// `YYYYMMDDHHMMSS`.
fn stamp(at: i64) -> String {
    let ((y, m, d), s) = (ymd(at.div_euclid(86_400)), at.rem_euclid(86_400));
    format!("{y:04}{m:02}{d:02}{:02}{:02}{:02}", s / 3600, s % 3600 / 60, s % 60)
}

// ---- the tar

/// Follows a tar as it streams by, as Docker writes one: everything has to be below the folder `root`, nothing may go through
/// a link, and it has to end like a tar, which is how a stream that broke off is found.
pub struct Walk {
    root: String,
    block: Vec<u8>,
    /// Of the content that comes now, with what fills its last block.
    skip: u64,
    /// Length and content of a header of its own (PAX) for the entry that follows.
    more: Option<(usize, Vec<u8>)>,
    path: Option<Vec<u8>>,
    link: Option<Vec<u8>>,
    size: Option<u64>,
    links: HashSet<Vec<u8>>,
    /// Bytes that `links` takes.
    kept: usize,
    zeros: u8,
    pub files: u64,
    pub bytes: u64,
}

const BLOCK: usize = 512;
/// Of a header of its own: names and attributes.
const MAX_MORE: u64 = 1 << 20;
/// The service may use 128 MB in all.
const MAX_LINKS: usize = 16 << 20;
/// What the set takes for each path beside its bytes.
const LINK: usize = 64;

impl Walk {
    fn new(root: &str) -> Self {
        Walk { root: root.into(), block: Vec::with_capacity(BLOCK), skip: 0, more: None, path: None, link: None, size: None, links: HashSet::new(), kept: 0, zeros: 0, files: 0, bytes: 0 }
    }

    fn feed(&mut self, mut b: &[u8]) -> Result<(), &'static str> {
        while !b.is_empty() {
            if self.zeros == 2 {
                return if b.iter().all(|x| *x == 0) { Ok(()) } else { Err("the tar goes on after its end") };
            }
            if self.skip > 0 {
                let n = self.skip.min(b.len() as u64) as usize;
                self.skip -= n as u64;
                if let Some((_, text)) = &mut self.more {
                    text.extend_from_slice(&b[..n]);
                }
                b = &b[n..];
                if self.skip == 0 {
                    self.read_more()?;
                }
                continue;
            }
            let n = (BLOCK - self.block.len()).min(b.len());
            self.block.extend_from_slice(&b[..n]);
            b = &b[n..];
            if self.block.len() == BLOCK {
                let header = std::mem::replace(&mut self.block, Vec::with_capacity(BLOCK));
                self.header(&header)?;
            }
        }
        Ok(())
    }

    fn end(self) -> Result<Self, &'static str> {
        if self.zeros == 2 { Ok(self) } else { Err("the tar ends early") }
    }

    fn header(&mut self, h: &[u8]) -> Result<(), &'static str> {
        if h.iter().all(|b| *b == 0) {
            self.zeros += 1;
            return Ok(());
        }
        let sum: u64 = h.iter().enumerate().map(|(i, b)| if (148..156).contains(&i) { 32 } else { u64::from(*b) }).sum();
        if self.zeros > 0 || number(&h[148..156]) != Some(sum) {
            return Err("the tar is damaged");
        }
        let (kind, size) = (h[156], number(&h[124..136]).ok_or("the tar is damaged")?);
        if kind == b'x' {
            if size > MAX_MORE || self.more.is_some() {
                return Err("the tar has a header that is too large");
            }
            (self.more, self.skip) = (Some((size as usize, vec![])), padded(size));
            return self.read_more_if_empty();
        }
        let text = |field: &[u8]| field.split(|b| *b == 0).next().unwrap_or_default().to_vec();
        let short = match (&h[257..263] == b"ustar\0", text(&h[345..500])) {
            (true, prefix) if !prefix.is_empty() => [&prefix[..], b"/", &text(&h[..100])].concat(),
            _ => text(&h[..100]),
        };
        let path = self.path.take().unwrap_or(short);
        let link = self.link.take().unwrap_or_else(|| text(&h[157..257]));
        let size = self.size.take().unwrap_or(size);
        let path = self.inside(&path)?.to_vec();
        match kind {
            b'0' | 0 => {
                self.files += 1;
                self.bytes = self.bytes.saturating_add(size);
                self.skip = padded(size);
            }
            // Where a link leads does not matter: nothing after it may go through it.
            b'2' => {
                self.kept += path.len() + LINK;
                if self.kept > MAX_LINKS {
                    return Err("the volume holds too many symbolic links to check them all, more than about 200,000");
                }
                self.links.insert(path);
            }
            b'1' => drop(self.inside(&link)?),
            // A folder, and a pipe, which only programs in the container use.
            b'5' | b'6' => {}
            _ => return Err("the tar holds a device or another special file"),
        }
        Ok(())
    }

    fn read_more_if_empty(&mut self) -> Result<(), &'static str> {
        if self.skip == 0 { self.read_more() } else { Ok(()) }
    }

    /// `LENGTH KEY=VALUE\n`, again and again.
    fn read_more(&mut self) -> Result<(), &'static str> {
        let Some((size, text)) = self.more.take() else { return Ok(()) };
        let damaged = "a header of the tar is damaged";
        let mut rest = text.get(..size).ok_or(damaged)?;
        while !rest.is_empty() {
            let space = rest.iter().position(|b| *b == b' ').ok_or(damaged)?;
            let length: usize = std::str::from_utf8(&rest[..space]).ok().and_then(|n| n.parse().ok()).ok_or(damaged)?;
            let record = rest.get(space + 1..length).and_then(|r| r.strip_suffix(b"\n")).ok_or(damaged)?;
            let equals = record.iter().position(|b| *b == b'=').ok_or(damaged)?;
            let (key, value) = (&record[..equals], &record[equals + 1..]);
            match key {
                b"path" => self.path = Some(value.to_vec()),
                b"linkpath" => self.link = Some(value.to_vec()),
                b"size" => self.size = Some(std::str::from_utf8(value).ok().and_then(|n| n.parse().ok()).ok_or(damaged)?),
                _ if key.starts_with(b"GNU.") => return Err("the tar holds a kind of file that is not known"),
                _ => {}
            }
            rest = &rest[length..];
        }
        Ok(())
    }

    /// `ROOT` or `ROOT/a/b`, and no part before the last is a link of this tar.
    fn inside<'a>(&self, path: &'a [u8]) -> Result<&'a [u8], &'static str> {
        let path = path.strip_suffix(b"/").unwrap_or(path);
        let mut parts = path.split(|b| *b == b'/');
        if parts.next() != Some(self.root.as_bytes()) || parts.any(|p| p.is_empty() || p == b"." || p == b"..") || path.contains(&0) {
            return Err("the tar holds a path outside of the volume");
        }
        let through = |i: usize| path[i] == b'/' && self.links.contains(&path[..i]);
        if !self.links.is_empty() && (0..path.len()).any(through) {
            return Err("the tar holds a path that goes through a link");
        }
        Ok(path)
    }
}

/// Whole blocks.
fn padded(size: u64) -> u64 {
    size.div_ceil(BLOCK as u64).saturating_mul(BLOCK as u64)
}

/// Octal digits, or for a large number bytes after a first one of 0x80.
fn number(field: &[u8]) -> Option<u64> {
    if field[0] == 0x80 {
        return field[1..].iter().try_fold(0u64, |n, b| n.checked_mul(256)?.checked_add(u64::from(*b)));
    }
    let digits = std::str::from_utf8(field).ok()?.trim_matches(['\0', ' ']);
    if digits.is_empty() { Some(0) } else { u64::from_str_radix(digits, 8).ok() }
}

/// A tar on its way out of Docker. It ends with an error when it is not whole or takes longer than `until`.
struct Checked<R> {
    from: R,
    walk: Walk,
    until: Option<Instant>,
}

impl<R: Read> Read for Checked<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let late = || io::Error::new(io::ErrorKind::TimedOut, format!("it was not read within {} seconds, the longest that the app stands still for a backup", PAUSED.as_secs()));
        if self.until.is_some_and(|t| Instant::now() >= t) {
            return Err(late());
        }
        let n = self.from.read(buf).map_err(|e| if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) && self.until.is_some() { late() } else { e })?;
        match n {
            0 if !buf.is_empty() && self.walk.zeros < 2 => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the tar ends early")),
            n => self.walk.feed(&buf[..n]).map(|()| n).map_err(io::Error::other),
        }
    }
}

/// A tar on its way to `to`: nothing goes on that the walk refuses.
struct Sifted<'a> {
    walk: Walk,
    to: &'a mut dyn Write,
}

impl Write for Sifted<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.walk.feed(buf).map_err(io::Error::other)?;
        self.to.write_all(buf).map(|()| buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.to.flush()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::{
        backup::{
            tests::{bucket, github, nothing_left, serving, sha256, volume},
            FREE,
        },
        fake::{container, Fake},
    };
    use std::sync::Mutex;
    use temuku_proto::deploy::{ArchivedVolume, Sandbox};

    /// One entry as Docker writes it.
    fn entry(name: &str, kind: u8, link: &str, content: &[u8]) -> Vec<u8> {
        let mut h = vec![0; BLOCK];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..108].copy_from_slice(b"0000644\0");
        h[124..136].copy_from_slice(format!("{:011o}\0", content.len()).as_bytes());
        h[156] = kind;
        h[157..157 + link.len()].copy_from_slice(link.as_bytes());
        h[257..265].copy_from_slice(b"ustar\x0000");
        h[148..156].copy_from_slice(b"        ");
        let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        h.extend_from_slice(content);
        h.resize(h.len().next_multiple_of(BLOCK), 0);
        h
    }

    fn tar(entries: &[Vec<u8>]) -> Vec<u8> {
        [entries.concat(), vec![0; 2 * BLOCK]].concat()
    }

    pub fn good() -> Vec<u8> {
        tar(&[entry("data/", b'5', "", b""), entry("data/a", b'0', "", b"hello"), entry("data/link", b'2', "/etc/passwd", b""), entry("data/hard", b'1', "data/a", b""), entry("data/pipe", b'6', "", b""), entry("data/b", b'0', "", &[7; 1500])])
    }

    fn walk(tar: &[u8], step: usize) -> Result<(u64, u64), &'static str> {
        let mut walk = Walk::new("data");
        tar.chunks(step).try_for_each(|b| walk.feed(b))?;
        walk.end().map(|w| (w.files, w.bytes))
    }

    #[test]
    fn a_tar_stays_in_its_volume_and_is_whole() {
        for step in [1, 7, 512, 1000, 1 << 20] {
            assert_eq!(walk(&good(), step), Ok((2, 1505)), "{step}");
        }
        // A name that is too long for the header comes in one of its own.
        let long = format!("data/{}", "x".repeat(150));
        let record = format!(" path={long}\n");
        let record = format!("{}{record}", record.len() + 3);
        assert_eq!(walk(&tar(&[entry("PaxHeaders/x", b'x', "", record.as_bytes()), entry("data/x", b'0', "", b"1")]), 100), Ok((1, 1)));
        let (outside, through) = ("the tar holds a path outside of the volume", "the tar holds a path that goes through a link");
        let pax = |text: &str| entry("PaxHeaders/x", b'x', "", text.as_bytes());
        for (entries, why) in [
            (vec![entry("data/../../etc/passwd", b'0', "", b"x")], outside),
            (vec![entry("/data/x", b'0', "", b"x")], outside),
            (vec![entry("other/x", b'0', "", b"x")], outside),
            (vec![entry("data/./x", b'0', "", b"x")], outside),
            (vec![pax("20 path=data/../../x\n"), entry("data/x", b'0', "", b"x")], "a header of the tar is damaged"),
            (vec![pax("22 path=data/../../x\n"), entry("data/x", b'0', "", b"x")], "a header of the tar is damaged"),
            (vec![pax("21 path=data/../../x\n"), entry("data/x", b'0', "", b"x")], outside),
            (vec![entry("data/hard", b'1', "/etc/passwd", b"")], outside),
            (vec![entry("data/hard", b'1', "data/../../x", b"")], outside),
            (vec![entry("data/link", b'2', "/etc", b""), entry("data/link/passwd", b'0', "", b"x")], through),
            (vec![entry("data/link", b'2', "/etc", b""), entry("data/hard", b'1', "data/link/passwd", b"")], through),
            (vec![entry("data/disk", b'4', "", b"")], "the tar holds a device or another special file"),
            (vec![entry("data/tty", b'3', "", b"")], "the tar holds a device or another special file"),
        ] {
            assert_eq!(walk(&tar(&entries), 700), Err(why), "{entries:02x?}");
        }
        let mut many = Walk::new("data");
        many.kept = MAX_LINKS - LINK - 8;
        assert_eq!(many.feed(&entry("data/bin", b'2', "x", b"")), Ok(()));
        assert!(many.feed(&entry("data/b", b'2', "x", b"")).unwrap_err().starts_with("the volume holds too many symbolic links"));
        let whole = good();
        for cut in [0, 100, BLOCK, whole.len() - BLOCK, whole.len() - 1] {
            assert_eq!(walk(&whole[..cut], 512), Err("the tar ends early"), "{cut}");
        }
        assert_eq!(walk(&[whole.clone(), entry("data/late", b'0', "", b"x")].concat(), 512), Err("the tar goes on after its end"));
        let mut changed = whole;
        changed[BLOCK + 3] ^= 1;
        assert_eq!(walk(&changed, 512), Err("the tar is damaged"));
    }

    /// `shop` with the volume `data`, and every request that Docker got.
    fn shop(mut fails: impl FnMut(&str) -> Option<&'static str> + Send + 'static) -> (Fake, Arc<Mutex<Vec<String>>>) {
        let mut c = container("1", "temuku-shop-live", "running", "Up");
        c["Body"] = json!({ "HostConfig": { "Mounts": [{ "Type": "volume", "Source": "temuku-shop-data", "Target": "/data" }] } });
        let asked = Arc::new(Mutex::new(vec![]));
        let seen = asked.clone();
        let fake = Fake::start(vec![c], move |a| {
            seen.lock().unwrap().push(a.to_string());
            fails(a)
        });
        serving(&fake);
        *fake.tar.lock().unwrap() = good();
        (fake, asked)
    }

    fn archive(identity: &Identity, asset: &str) -> Archive {
        Archive { recipient: identity.recipient().to_string(), repository: "acme/backups".into(), release: 43, token: "github_pat_11A_secret".into(), copy: Some(bucket("copies")), volumes: vec![ArchivedVolume { name: "data".into(), asset: asset.into() }], redis: None }
    }

    /// Runs, with nothing beside it and nothing on the disk.
    fn as_before(fake: &Fake) {
        assert_eq!(fake.find("1").map(|c| c.1), Some("running".into()), "the app stands still");
        assert_eq!(fake.containers.lock().unwrap().len(), 1, "a helper stayed");
        nothing_left(fake);
    }

    /// What was asked of Docker that changes something, in short.
    fn orders(asked: &Mutex<Vec<String>>) -> Vec<String> {
        asked.lock().unwrap().drain(..).filter(|a| !a.starts_with("GET ") || a.contains("/archive")).map(|a| a.replace("/containers/", "").replace("?force=1&v=1", "")).collect()
    }

    #[test]
    fn a_volume_is_read_while_its_app_stands_still() {
        let taken = github();
        let (fake, asked) = shop(|_| None);
        let identity = Identity::generate().unwrap();
        let files = fake.deployer.run_archive("shop", &archive(&identity, "data.tar.gz.age")).unwrap();
        assert_eq!((files[0].database.as_str(), files[0].error.as_deref(), files[0].copy_error.as_deref()), ("data", None, None));
        assert_eq!(orders(&asked), ["POST create?name=temuku-volume-from", "GET temuku-volume-from/archive?path=/temuku-volumes/data", "POST id-1/pause", "GET temuku-volume-from/archive?path=/temuku-volumes/data", "POST id-1/unpause", "DELETE id-temuku-volume-from"]);
        as_before(&fake);
        let uploaded = taken.lock().unwrap().iter().find(|(p, ..)| p == "/repos/acme/backups/releases/43/assets?name=data.tar.gz.age").unwrap().2.clone();
        assert_eq!((files[0].bytes, files[0].sha256.clone()), (uploaded.len() as u64, Some(sha256(&uploaded))));
        let (mut gz, mut plain) = (vec![], vec![]);
        temuku_age::decrypt(&identity, &uploaded[..], &mut gz).unwrap();
        flate2::read::GzDecoder::new(&gz[..]).read_to_end(&mut plain).unwrap();
        assert_eq!(plain, good());

        // A volume that is not deployed yet, before anything stands still.
        let mut other = archive(&identity, "more.tar.gz.age");
        other.volumes[0].name = "more".into();
        assert_eq!(fake.deployer.run_archive("shop", &other).unwrap_err(), "shop does not have the volume more yet. Deploy it first.");
        // An app that is stopped is read as it is.
        fake.containers.lock().unwrap()[0]["State"] = json!("exited");
        orders(&asked);
        assert_eq!(fake.deployer.run_archive("shop", &archive(&identity, "data.1.tar.gz.age")).unwrap_err(), "The hub asked for a backup with a name, a key or a token that is not allowed.");
        assert_eq!(fake.deployer.run_archive("shop", &archive(&identity, "data.010203.tar.gz.age")).unwrap()[0].error, None);
        assert!(!orders(&asked).iter().any(|a| a.contains("pause")));
        assert_eq!(fake.find("1").map(|c| c.1), Some("exited".into()));
    }

    #[test]
    fn an_app_goes_on_whatever_happens_to_its_backup() {
        github();
        let identity = Identity::generate().unwrap();
        let run = |fake: &Fake| match fake.deployer.run_archive("shop", &archive(&identity, "data.tar.gz.age")) {
            Ok(files) => files[0].error.clone().unwrap(),
            Err(e) => e,
        };
        // Docker cannot read it any more, or breaks off in the middle, which without the pause may be a file that got shorter.
        let mut n = 0;
        let (fake, asked) = shop(move |a| {
            n += i32::from(a.contains("/archive"));
            (a.contains("/archive") && n == 2).then_some("no such folder")
        });
        assert_eq!(run(&fake), "The volume data could not be read. Docker says: no such folder.");
        assert!(orders(&asked).contains(&"POST id-1/pause".to_string()));
        as_before(&fake);
        let (fake, _) = shop(|_| None);
        fake.tar.lock().unwrap().truncate(1024);
        assert_eq!(run(&fake), "The backup of the volume data stopped: the tar ends early.");
        as_before(&fake);
        // Too slow only once it stands still.
        let mut n = 0;
        let (fake, _) = shop(move |a| {
            n += i32::from(a.contains("/archive"));
            if a.contains("/archive") && n == 2 {
                sleep(Duration::from_millis(1500));
            }
            None
        });
        let slow = run(&fake);
        assert!(slow.starts_with("The volume data could not be read. Docker does not answer") || slow.contains("the longest that the app stands still"), "{slow}");
        as_before(&fake);
        // Docker paused it and says that it did not, and then does not let it go on at once.
        let mut n = 0;
        let (fake, asked) = shop(move |a| {
            n += i32::from(a.ends_with("/unpause"));
            (a.ends_with("/unpause") && n < 3).then_some("busy")
        });
        assert_eq!(fake.deployer.run_archive("shop", &archive(&identity, "data.tar.gz.age")).unwrap()[0].error, None);
        assert_eq!(orders(&asked).iter().filter(|a| a.ends_with("/unpause")).count(), 3);
        as_before(&fake);
    }

    #[test]
    fn an_app_whose_volume_does_not_fit_never_stands_still() {
        github();
        let identity = Identity::generate().unwrap();
        let run = |fake: &Fake, asked: &Mutex<Vec<String>>| {
            let why = fake.deployer.run_archive("shop", &archive(&identity, "data.tar.gz.age")).unwrap_err();
            assert!(!orders(asked).iter().any(|a| a.contains("pause")), "{why}");
            as_before(fake);
            why
        };
        // Past a limit, here that of the disk.
        let (fake, asked) = shop(|_| None);
        FREE.with(|f| *f.borrow_mut() = vec![5 << 20]);
        assert_eq!(run(&fake, &asked), "The volume data was not backed up, and shop was not paused for it: only 5 MB are free on the disk, and the database needs room. Make the volume smaller, or turn the backups of shop off.");
        // Too slow.
        let tar = Checked { from: &[0; 512][..], walk: Walk::new("data"), until: Some(Instant::now()) }.read(&mut [0; 9]).unwrap_err();
        assert_eq!(tar.kind(), io::ErrorKind::TimedOut);
        let (fake, asked) = shop(|a| {
            if a.contains("/archive") {
                sleep(Duration::from_millis(1500));
            }
            None
        });
        assert!(run(&fake, &asked).starts_with("The volume data "));
        // What a restore would refuse.
        let (fake, asked) = shop(|_| None);
        *fake.tar.lock().unwrap() = super::tests::tar(&[entry("data/disk", b'4', "", b"")]);
        assert_eq!(run(&fake, &asked), "The volume data was not backed up, and shop was not paused for it: the tar holds a device or another special file.");
    }

    #[test]
    fn a_stopped_deployer_lets_its_app_go_on_and_leaves_the_note() {
        let (fake, _) = shop(|_| None);
        let state = &fake.deployer.cfg.state;
        fs::write(dir(state).unwrap().join("paused-shop"), "id-1").unwrap();
        fake.containers.lock().unwrap()[0]["State"] = json!("paused");
        assert_eq!(unpause(state), ["id-1"]);
        assert_eq!((fake.find("1").map(|c| c.1), pausing(state)), (Some("running".into()), vec!["shop".to_string()]));
        // Docker carried out the pause after that, and the next start finds it.
        fake.containers.lock().unwrap()[0]["State"] = json!("paused");
        fake.deployer.recovered();
        as_before(&fake);
    }

    #[test]
    fn a_start_finishes_what_a_dead_deployer_left() {
        let (fake, asked) = shop(|_| None);
        let dir = dir(&fake.deployer.cfg.state).unwrap();
        fs::write(dir.join("paused-shop"), "id-1").unwrap();
        fs::write(dir.join("paused-gone"), "id-9").unwrap();
        fake.containers.lock().unwrap()[0]["State"] = json!("paused");
        helper(FROM, "x", &[("temuku-shop-data".into(), "data".into())], true, false).unwrap();
        assert_eq!(fake.deployer.recovered().len(), 2);
        as_before(&fake);

        // In the middle of a restore: what was in the volume goes back, its copy goes, and the app starts.
        fake.containers.lock().unwrap()[0]["State"] = json!("exited");
        orders(&asked);
        let mut note = Restoring { container: Some("id-1".into()), image: "x".into(), volume: "temuku-shop-data".into(), before: "temuku-shop-data-before-20261230030000".into(), replacing: true };
        fake.deployer.note("shop", &note).unwrap();
        fake.deployer.recovered();
        as_before(&fake);
        assert_eq!(fake.unpacked.lock().unwrap().clone(), [good()]);
        let last = orders(&asked);
        assert_eq!(last[last.len() - 2..], ["DELETE /volumes/temuku-shop-data-before-20261230030000", "POST id-1/start"]);
        // Before anything was replaced only the copy goes.
        note.replacing = false;
        fake.deployer.note("shop", &note).unwrap();
        fake.deployer.recovered();
        assert_eq!(orders(&asked), ["DELETE /volumes/temuku-shop-data-before-20261230030000", "POST id-1/start"]);
        nothing_left(&fake);
    }

    #[test]
    fn redis_saves_beside_its_work_and_the_file_goes_up() {
        let taken = github();
        let (fake, asked) = shop(|_| None);
        let identity = Identity::generate().unwrap();
        let mut a = archive(&identity, "x");
        (a.volumes, a.redis) = (vec![], Some("dump.rdb.age".into()));
        let files = fake.deployer.run_archive("shop", &a).unwrap();
        assert_eq!((files[0].database.as_str(), files[0].error.as_deref()), ("redis", None));
        assert!(!orders(&asked).iter().any(|a| a.contains("pause")));
        let uploaded = taken.lock().unwrap().iter().find(|(p, ..)| p.ends_with("/releases/43/assets?name=dump.rdb.age")).unwrap().2.clone();
        let mut plain = vec![];
        temuku_age::decrypt(&identity, &uploaded[..], &mut plain).unwrap();
        assert_eq!(plain, b"REDIS0012 the data");
        nothing_left(&fake);
    }

    /// The bytes of a backup of a volume, as the walk of a restore reads them.
    fn file(identity: &Identity, tar: &[u8]) -> fs::File {
        let path = std::env::temp_dir().join(format!("temuku-volume-{}-{:?}", std::process::id(), thread::current().id()));
        let mut file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        fs::remove_file(path).unwrap();
        temuku_age::encrypt(&identity.recipient(), GzEncoder::new(tar, Compression::fast()), &mut file).unwrap();
        file
    }

    #[test]
    fn only_a_whole_file_for_this_key_is_unpacked() {
        let identity = Identity::generate().unwrap();
        let mut out = vec![];
        let read = unpacked(&identity, &file(&identity, &good()), "data", &mut out).unwrap();
        assert_eq!((read.files, read.bytes, out), (2, 1505, good()));
        let why = |file: fs::File, key: &Identity| unpacked(key, &file, "data", &mut io::sink()).err().unwrap();
        assert_eq!(why(file(&identity, &good()[..1024]), &identity), "the tar ends early.");
        assert_eq!(why(file(&identity, &tar(&[entry("data/../x", b'0', "", b"x")])), &identity), "the tar holds a path outside of the volume.");
        assert!(why(file(&identity, &good()), &Identity::generate().unwrap()).starts_with("it does not open with the backup key"));
        let cut = file(&identity, &good());
        cut.set_len(cut.metadata().unwrap().len() - 5).unwrap();
        assert!(why(cut, &identity).starts_with("it does not open with the backup key"));
    }

    #[test]
    fn a_volume_is_replaced_or_stays_as_it_was() {
        let identity = Identity::generate().unwrap();
        // The steps after the download, which `backup` tests.
        let run = |fake: &Fake, bytes: &[u8]| {
            let file = file(&identity, bytes);
            let mut note = Restoring { container: Some("id-1".into()), image: "x".into(), volume: "temuku-shop-data".into(), before: "temuku-shop-data-before-20261230030000".into(), replacing: false };
            fake.deployer.replaced("shop", "data", &mut note, 1505, |to| unpacked(&identity, &file, "data", to).map(drop)).map_err(|e| (e, fake.deployer.put_back("shop", &note)))
        };
        let (fake, asked) = shop(|_| None);
        *fake.tar.lock().unwrap() = tar(&[entry("data/", b'5', "", b""), entry("data/old", b'0', "", b"old")]);
        let old = fake.tar.lock().unwrap().clone();
        run(&fake, &good()).unwrap();
        assert_eq!(fake.unpacked.lock().unwrap().clone(), [old.clone(), good()], "first the copy of what was there");
        assert!(!orders(&asked).iter().any(|a| a.starts_with("DELETE /volumes")), "the copy stays");
        // Docker refuses to unpack: what was there goes back.
        let mut puts = 0;
        let (fake, asked) = shop(move |a| {
            puts += i32::from(a.starts_with("PUT "));
            (a.starts_with("PUT ") && puts == 2).then_some("disk quota exceeded")
        });
        *fake.tar.lock().unwrap() = old.clone();
        let (why, back) = run(&fake, &good()).unwrap_err();
        assert_eq!((why.as_str(), back), ("The backup could not be unpacked. Docker says: disk quota exceeded.", Ok(())));
        assert_eq!(fake.unpacked.lock().unwrap().clone(), [old.clone(), old]);
        assert_eq!(orders(&asked).iter().filter(|a| a.starts_with("POST temuku-volume-empty/start")).count(), 2);
        as_before(&fake);
    }

    #[test]
    fn a_restore_and_a_scheduled_job_never_share_a_volume() {
        github();
        let r = || Restore { repository: "acme/backups".into(), asset: 9, token: "github_pat_11A_secret".into(), identity: crate::backup::tests::file().0.to_secret().to_string(), owner: String::new(), mark: String::new(), database: None, sha256: sha256(volume()), sandbox: None };
        // A job that begins after the first look and before the note.
        let deployer = Arc::new(std::sync::OnceLock::<Arc<Deployer>>::new());
        let d = deployer.clone();
        let (fake, asked) = shop(move |a| {
            if let (true, Some(d)) = (a == "GET /containers/id-1/json", d.get()) {
                d.cron.running.lock().unwrap().insert(("shop".into(), "nightly".into()));
            }
            None
        });
        let _ = deployer.set(fake.deployer.clone());
        for _ in 0..2 {
            assert_eq!(fake.deployer.run_restore_volume("shop", "data", &r()).unwrap_err(), "A scheduled job of shop runs and may use the volume. Nothing was changed. Try again when it ends.");
            assert!(!orders(&asked).iter().any(|a| a.contains("stop")));
            as_before(&fake);
        }
        // Without one the volume is replaced, and the app runs again.
        let (fake, asked) = shop(|_| None);
        assert_eq!(fake.deployer.run_restore_volume("shop", "data", &r()), Ok(2));
        let orders = orders(&asked);
        assert_eq!((orders[0].as_str(), orders.last().unwrap().as_str()), ("POST id-1/stop?t=1", "POST id-1/start"));
        assert_eq!(fake.unpacked.lock().unwrap().clone(), [good(), good()]);
        as_before(&fake);
    }

    #[test]
    fn a_restore_that_is_not_allowed_or_not_the_uploaded_file_stops_nothing() {
        github();
        let (fake, asked) = shop(|_| None);
        let (identity, dump) = crate::backup::tests::file();
        let mut r = Restore { repository: "acme/backups".into(), asset: 8, token: "github_pat_11A_secret".into(), identity: identity.to_secret().to_string(), owner: String::new(), mark: String::new(), database: None, sha256: sha256(dump), sandbox: None };
        // The file of the fake GitHub is a dump, so it is no volume.
        let e = fake.deployer.run_restore_volume("shop", "data", &r).unwrap_err();
        assert!(e.starts_with("The backup file cannot be unpacked, so nothing was changed: "), "{e}");
        r.sandbox = Some(Sandbox::default());
        assert!(fake.deployer.run_restore_volume("shop", "data", &r).is_err(), "the weekly test finds it too");
        r.sha256 = "0".repeat(64);
        assert!(fake.deployer.run_restore_volume("shop", "data", &r).unwrap_err().contains("is not the one that was uploaded"));
        assert!(fake.deployer.run_restore_volume("shop", "../data", &r).unwrap_err().contains("not allowed"));
        assert_eq!(orders(&asked), Vec::<String>::new());
    }

    #[test]
    fn empties_a_volume_and_follows_no_link() {
        let root = std::env::temp_dir().join(format!("temuku-empty-{}", std::process::id()));
        fs::create_dir_all(root.join("volumes/data/a/b")).unwrap();
        fs::create_dir_all(root.join("kept")).unwrap();
        fs::write(root.join("kept/x"), "x").unwrap();
        fs::write(root.join("volumes/data/a/b/c"), "c").unwrap();
        for at in ["link", "a/link"] {
            std::os::unix::fs::symlink(root.join("kept"), root.join("volumes/data").join(at)).unwrap();
        }
        empty_below(&root.join("volumes")).unwrap();
        assert_eq!(fs::read_dir(root.join("volumes/data")).unwrap().count(), 0);
        assert!(root.join("kept/x").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
