//! What the deployer knows about its apps, on disk before it is acted on. One folder per app.
use crate::address::Addresses;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};
use temuku_proto::deploy::{CronJob, Job, JobResult, Network, Restart, Step};

/// A field that a later version adds is empty in the files of this one.
#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct State {
    /// What serves now.
    pub current: Option<Version>,
    /// A deploy that is not finished.
    pub next: Option<Next>,
    /// The version that was replaced and still has to stop, after this many seconds for its open requests.
    pub old: Option<(Version, u32)>,
    pub last: Option<JobResult>,
    /// Images of the good deploys, newest first. At the end also those that Docker did not remove yet.
    pub images: Vec<(String, String)>,
    /// Domains that were seen to reach this server, so that they may ask for a certificate.
    pub reached: Vec<String>,
    /// Where its container was last on each network, to get the same again after a stop.
    pub addresses: Addresses,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Version {
    /// A number in the files of a deployer before 1.1.0, read as its string.
    pub job: Job,
    pub image: String,
    pub tag: String,
    pub digest: String,
    /// Tells an unchanged spec apart from a changed one, without storing the secrets in it.
    pub spec: u64,
    pub stop_secs: u32,
    /// Never runs beside another version.
    pub single: bool,
    pub domains: Vec<String>,
    /// Given back to it when a failed deploy starts it again.
    #[serde(default)]
    pub restart: Restart,
    /// Its scheduled jobs, which run while it serves.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cron: Vec<CronJob>,
    /// Port and path of its health check, asked while it serves. None without one, and from a deployer before 1.5.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<(u16, String)>,
    /// The network of its project, with those that were asked to join it. None: the one of the settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<Network>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Next {
    pub version: Version,
    pub step: Step,
    /// The current version had to stop before this one could start.
    pub stopped_current: bool,
    pub drain_secs: u32,
}

/// The folder of one app, locked: nobody else changes the app while this exists.
pub struct Folder {
    pub path: PathBuf,
    _lock: File,
}

pub fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
}

impl Folder {
    /// Waits while another job of the app runs. The kernel frees the lock when a process dies.
    pub fn lock(root: &Path, app: &str) -> io::Result<Self> {
        Self::open(root, app, libc::LOCK_EX).map(|f| f.expect("a waiting lock always comes"))
    }

    /// None while another job of the app runs.
    pub fn try_lock(root: &Path, app: &str) -> io::Result<Option<Self>> {
        Self::open(root, app, libc::LOCK_EX | libc::LOCK_NB)
    }

    fn open(root: &Path, app: &str, how: libc::c_int) -> io::Result<Option<Self>> {
        let path = root.join("apps").join(app);
        private_dir(&path)?;
        let lock = OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(path.join("lock"))?;
        loop {
            if unsafe { libc::flock(lock.as_raw_fd(), how) } == 0 {
                return Ok(Some(Self { path, _lock: lock }));
            }
            let e = io::Error::last_os_error();
            match e.kind() {
                io::ErrorKind::Interrupted => {}
                io::ErrorKind::WouldBlock => return Ok(None),
                _ => return Err(e),
            }
        }
    }

    pub fn load(&self) -> io::Result<State> {
        load(&self.path)
    }

    pub fn save(&self, state: &State) -> io::Result<()> {
        replace(&self.path.join("state.json"), &self.path.join("state.tmp"), &serde_json::to_vec(state)?, 0o600)
    }
}

/// A state that cannot be read is an error, not an empty one: guessing could stop what serves.
pub fn load(folder: &Path) -> io::Result<State> {
    match fs::read(folder.join("state.json")) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(State::default()),
        Err(e) => Err(e),
    }
}

/// Every app the deployer ever ran.
pub fn apps(root: &Path) -> Vec<String> {
    let names = fs::read_dir(root.join("apps")).into_iter().flatten().flatten().filter_map(|e| e.file_name().into_string().ok());
    names.filter(|n| temuku_proto::deploy::check::name(n)).collect()
}

/// Readers see the old content or the new one, never a part, also after a power cut.
pub fn replace(path: &Path, tmp: &Path, content: &[u8], mode: u32) -> io::Result<()> {
    let write = || {
        let _ = fs::remove_file(tmp);
        let mut f = OpenOptions::new().create_new(true).write(true).mode(mode).open(tmp)?;
        f.write_all(content)?;
        f.sync_all()?;
        fs::rename(tmp, path)?;
        File::open(path.parent().unwrap_or(Path::new("/")))?.sync_all()
    };
    write().inspect_err(|_| drop(fs::remove_file(tmp)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_state_and_refuses_to_guess() {
        let root = std::env::temp_dir().join(format!("temuku-state-{}", std::process::id()));
        let folder = Folder::lock(&root, "shop").unwrap();
        assert_eq!(folder.load().unwrap(), State::default());
        let state = State { images: vec![("r.test/a".into(), "sha256:0".into())], ..Default::default() };
        folder.save(&state).unwrap();
        assert_eq!(folder.load().unwrap(), state);
        assert_eq!(apps(&root), ["shop"]);
        fs::write(folder.path.join("state.json"), "{\"reached\": [\"a.test\"]}").unwrap();
        assert_eq!(folder.load().unwrap().reached, ["a.test"], "a later version can add fields");
        // As 1.4.0 wrote it.
        fs::write(folder.path.join("state.json"), r#"{"current":{"job":"1","image":"r.test/a","tag":"v1","digest":"sha256:0","spec":7,"stop_secs":30,"single":false,"domains":[]}}"#).unwrap();
        assert_eq!(folder.load().unwrap().current.unwrap().network, None);
        fs::write(folder.path.join("state.json"), "{\"current\"").unwrap();
        assert!(folder.load().is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
