//! What hub and deployer say to each other, as JSON texts over the WebSocket the deployer opens.
//! The deployer trusts none of it: it checks every field again before it talks to Docker.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt};

/// Raised when an older side could misread a message. The deployer says it first, the hub refuses another number.
pub const DEPLOY_PROTOCOL: u32 = 1;
/// The largest message in either direction.
pub const MAX_DEPLOY_MESSAGE: usize = 1024 * 1024;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToDeployer {
    /// One job per app at a time. The same `job` again returns the stored result and changes nothing.
    Run { job: Job, app: String, action: Action },
    Logs { stream: u32, app: String, tail: u32 },
    StopLogs { stream: u32 },
    /// A scheduled job of the version that serves, now. Skipped while it runs.
    RunCron { app: String, name: String },
    /// What the deployer keeps and the settings and logins of the server, answered with `docker`. With `clean` it first
    /// removes what it made and no longer needs. Only a hub that knows the answer asks.
    Docker { ask: u32, registries: Vec<String>, clean: bool },
    /// The database and roles of one project in a Postgres that Temuku runs, made, changed or dropped by psql in its
    /// running container. Answered with `tenant`. Only a hub that knows the answer asks.
    Tenant { ask: u32, app: String, tenant: Tenant },
    /// pg_dump of each database of a Postgres that Temuku runs, in its running container, encrypted for `recipient` and
    /// uploaded to one GitHub release. Answered with `backup`. Only a hub that knows the answer asks.
    Backup { ask: u32, app: String, backup: Backup },
    /// One backup file from GitHub, decrypted and given to pg_restore in the running container: into a new database that
    /// stays, or for the weekly test into a temporary one that is dropped at the end. Answered with `restore`. Only a hub
    /// that knows the answer asks.
    Restore { ask: u32, app: String, restore: Restore },
    /// Checks the domains of one app now instead of at the next round. Only a hub that knows `domains` in app states asks.
    CheckDomains { app: String },
    /// What the deployer may send without being asked, because this hub knows it. Said once after `hello`, only to a
    /// deployer of 1.5.0 or later. Until then it sends no `traffic`.
    Watch { traffic: bool },
    /// Lines of the stored log of an app, the newest first. Answered with `log_lines`. Only a hub that knows the answer asks.
    FindLogs { ask: u32, app: String, find: FindLogs },
    /// The volumes or the Redis data of one app, encrypted and uploaded like a backup. Answered with `archive`. Only a hub
    /// that knows the answer asks.
    Archive { ask: u32, app: String, archive: Archive },
    /// One backup of a volume put back: the app stops, what is in the volume now is kept in another volume, and the app
    /// starts again on every path. Answered with `restore`, `tables` is the number of files. With `sandbox` it is the weekly
    /// test, which reads the file to its end and changes nothing. Only a hub that knows it asks.
    RestoreVolume { ask: u32, app: String, volume: String, restore: Restore },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct FindLogs {
    /// Unix milliseconds: from this moment on, and before that one. `before` is also how the next page is asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<i64>,
    /// Lines that hold this text, whatever the case. Empty for all. Never a pattern.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// 1 to 500.
    pub limit: u32,
}

/// An S3 bucket for the second copy of backups, such as Cloudflare R2. The keys are for this one job, in memory only.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Bucket {
    /// `https://ACCOUNT.r2.cloudflarestorage.com`, without a path.
    pub endpoint: String,
    /// `auto` for R2.
    pub region: String,
    pub name: String,
    pub access_key: String,
    pub secret_key: String,
    /// The object of a file is `PREFIX/ASSET`: the tag of the release, so both copies have the same names.
    pub prefix: String,
}

impl Drop for Bucket {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.access_key.zeroize();
        self.secret_key.zeroize();
    }
}

impl fmt::Debug for Bucket {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Bucket({}/{}/{})", self.endpoint, self.name, self.prefix)
    }
}

/// What of one app goes into a backup besides databases. Either `volumes` or `redis`.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Archive {
    pub recipient: String,
    pub repository: String,
    /// As in `Backup`.
    pub release: u64,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<Bucket>,
    /// Each as a tar, gzipped. The container is paused, not stopped, while they are read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<ArchivedVolume>,
    /// The asset for the RDB file of a Redis that Temuku runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redis: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ArchivedVolume {
    /// As in the spec of the app, like `data`.
    pub name: String,
    /// `NAME.tar.gz.age`, or `NAME.HHMMSS.tar.gz.age` for another backup of the same day.
    pub asset: String,
}

impl Drop for Archive {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.token.zeroize();
    }
}

impl fmt::Debug for Archive {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Archive({}, release {}, {} volumes, redis: {:?})", self.repository, self.release, self.volumes.len(), self.redis)
    }
}

/// The id of a job, part of container names, labels and routes: a CUID2 from a hub since 1.1.0, a number from an older
/// one. Sent as a string; a number is still read, so containers and state from before keep their job.
#[derive(Serialize, Debug, Clone, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct Job(pub String);

impl<'de> Deserialize<'de> for Job {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Number(i64),
            Text(String),
        }
        let job = match Raw::deserialize(d)? {
            Raw::Number(n) => n.to_string(),
            Raw::Text(t) => t,
        };
        match check::job(&job) {
            true => Ok(Job(job)),
            false => Err(serde::de::Error::custom("a job is 1 to 32 of a-z and 0-9")),
        }
    }
}

impl fmt::Display for Job {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::ops::Deref for Job {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl From<&str> for Job {
    fn from(s: &str) -> Self {
        Job(s.into())
    }
}

/// The hub made the release; the deployer only uploads to it. The token is for this one job: the deployer keeps it in
/// memory and sends it only to uploads.github.com.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Backup {
    /// `age1...`, the public key of the hub's backup key pair.
    pub recipient: String,
    /// `owner/name`.
    pub repository: String,
    /// The id of the release on GitHub. 0: GitHub made none, so the files only go to the bucket of `copy`.
    pub release: u64,
    pub token: String,
    pub dumps: Vec<Dump>,
    /// Also every other database but the templates and `check::TEST_DATABASE`, each as its owner role, into
    /// `DATABASE{others}.dump.age`: empty, or `.HHMMSS` when the release of the day already holds a file. Left out when
    /// off, because a deployer before 1.0.3 refuses fields it does not know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub others: Option<String>,
    /// Also `pg_dumpall --globals-only` as this asset, `globals.sql.age` or `globals.HHMMSS.sql.age`: roles, their passwords
    /// and grants. The entry of the answer is named `globals` and has this asset. Left out for a deployer before 1.5.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub globals: Option<String>,
    /// Every file also goes there. A copy that fails does not fail the backup. Left out for a deployer before 1.5.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<Bucket>,
}

impl Drop for Backup {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.token.zeroize();
    }
}

impl fmt::Debug for Backup {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Backup({}, release {}, {} databases)", self.repository, self.release, self.dumps.len())
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Dump {
    /// `postgres`, or the database of a project, which is dumped as its owner role.
    pub database: String,
    /// `DATABASE.dump.age`, or `DATABASE.HHMMSS.dump.age` for another backup of the same day.
    pub asset: String,
    /// The owner role, for a database restored from a backup: its name is not that of its role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

/// The token and the private key are for this one job: wiped from memory when it is dropped, never written anywhere. The
/// file is downloaded from api.github.com, which sends the deployer on to a GitHub host for files.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Restore {
    pub repository: String,
    /// The id of the asset on GitHub.
    pub asset: u64,
    pub token: String,
    /// `AGE-SECRET-KEY-1...`, the private key of the hub's backup key pair.
    pub identity: String,
    /// The role that owns the new database and runs pg_restore: `postgres` for a backup of `postgres`.
    pub owner: String,
    /// Of that role, as in `Tenant`. Empty for `postgres`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mark: String,
    /// `NAME_restored_YYYYMMDD`, or with `_N` for another one of that day. None for the weekly test.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// Hex SHA-256 of the encrypted file as the deployer uploaded it. age proves only that a file is for the key, not who
    /// made it, and whoever may write to the repository can put another one there: a file that differs is never restored.
    pub sha256: String,
    /// For a weekly test: into a Postgres of its own, a container of the same image without a network and with nothing kept,
    /// so that databases Temuku did not make are tested too. Left out for a deployer before 1.5.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<Sandbox>,
}

/// The roles that the test needs first: policies and grants in a dump name them.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct Sandbox {
    /// The asset of the globals of the same backup and its hex SHA-256. None when that backup has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub globals: Option<(u64, String)>,
}

impl Drop for Restore {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.identity.zeroize();
        self.token.zeroize();
    }
}

impl fmt::Debug for Restore {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Restore({}, asset {}, owner {}, into {:?})", self.repository, self.asset, self.owner, self.database)
    }
}

/// What became of one database. `error` says why it failed, without a value.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Dumped {
    pub database: String,
    /// Of the encrypted file.
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Of an upload that worked: the id of the file on GitHub and the hex SHA-256 of what was uploaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Of a database that was not asked for by name (`others`): the role it was dumped as and its file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset: Option<String>,
    /// Why the copy in the bucket failed. None when it worked or none was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_error: Option<String>,
}

/// A database with an owner role of the same name, and `NAME_read` with SELECT only while `read_password` is there.
/// The passwords reach psql through the env of the exec, never through its arguments or its SQL.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Tenant {
    pub name: String,
    /// Empty with `drop`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub password: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_password: Option<String>,
    /// Random hex, made once for each database the hub keeps. Its roles carry it in their comment, so roles left in an old
    /// volume by a project of the same name are never taken over.
    pub mark: String,
    /// Drops the database and both roles instead.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub drop: bool,
    /// The database, when it is not `name`: one restored from a backup, owned by the role `name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// With `drop`: only the database goes, because its role owns another one (or is `postgres`). Needs no mark.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_roles: bool,
}

impl fmt::Debug for Tenant {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Tenant({}, {:?}, drop: {})", self.name, self.database, self.drop)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "do", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Deploy(Box<Spec>),
    Restart,
    Stop,
    Start,
    /// Containers, route and files. Volumes stay unless `data`: that is only asked for a database that Temuku runs.
    Remove {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        data: bool,
    },
}

/// Everything one version of an app needs. A rollback is a deploy of an earlier one.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    /// Registry and repository without a tag, like `ghcr.io/acme/shop`.
    pub image: String,
    pub tag: String,
    /// `sha256:...`, set for a rollback. It wins over the tag.
    pub digest: Option<String>,
    /// None for a worker that serves nothing.
    pub port: Option<u16>,
    pub domains: Vec<String>,
    /// Paths that answer 418 from outside, like `/internal`.
    pub blocked_paths: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub files: Vec<MountedFile>,
    pub volumes: Vec<Volume>,
    /// Path of the health check. None: the app only has to accept connections.
    pub health_path: Option<String>,
    pub health_secs: u32,
    /// Two versions must never run together. Always so with a volume.
    pub single: bool,
    pub drain_secs: u32,
    pub stop_secs: u32,
    pub memory_mb: Option<u32>,
    pub milli_cpus: Option<u32>,
    // The fields below are left out when they are not used, so that a deployer before 0.6.1 takes the spec.
    /// Runs once in a container of the new version before it starts, like migrations. Arguments, no shell.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_deploy: Vec<String>,
    /// In place of the CMD of the image. Arguments, no shell.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Restart::is_always")]
    pub restart: Restart,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cron: Vec<CronJob>,
    /// Docker's own health check of the container, run without a shell, like `pg_isready`. Arguments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub health_cmd: Vec<String>,
    /// Runs in the new container once it is healthy, before it serves, like setting a password. Arguments, no shell.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after_start: Vec<String>,
    /// Every answer says `X-Robots-Tag: noindex, nofollow, noarchive`. Left out when off, for a deployer before 1.0.1.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub noindex: bool,
    // The fields below need a deployer of 1.5.0.
    /// The network of its project. None: the network that all apps without one share.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<Network>,
    /// Visitors get 503 while the app keeps running.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub maintenance: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<RateLimit>,
}

/// The apps of a project on a Docker network of their own (`temuku-net-NAME`). The services of shared projects join the
/// network of every project, so projects reach them and never each other. The proxy joins every network.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Network {
    /// The id of the project.
    pub name: String,
    /// The app belongs to a shared project: it joins the networks of all projects, also of later ones.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
    /// Apps that join the network while they are not on it, without a restart: the others of the project, which may still
    /// be on the old one, and the services of shared projects. Not part of what makes a version new.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guests: Vec<String>,
}

/// Requests per second of one visitor address, and how many may come at once.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RateLimit {
    pub average: u32,
    pub burst: u32,
}

impl Spec {
    /// Without the guests of its network, which change while the app stays the same.
    pub fn without_guests(&self) -> Spec {
        Spec { network: self.network.as_ref().map(|n| Network { guests: vec![], ..n.clone() }), ..self.clone() }
    }

    /// Whether it needs a deployer of 1.5.0 or later.
    pub fn uses_fields_of_1_5(&self) -> bool {
        self.network.is_some() || self.maintenance || self.rate_limit.is_some()
    }

    /// Whether it needs a deployer of 0.6.1 or later.
    pub fn uses_new_fields(&self) -> bool {
        !self.pre_deploy.is_empty() || !self.command.is_empty() || !self.restart.is_always() || !self.cron.is_empty() || !self.health_cmd.is_empty() || !self.after_start.is_empty()
    }
}

/// A command that runs on a schedule in a container of the version that serves, like `crontab`, but in UTC.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CronJob {
    pub name: String,
    /// Five fields, see `crate::cron`.
    pub schedule: String,
    /// Arguments, no shell.
    pub command: Vec<String>,
    /// The container is ended after this long.
    pub limit_secs: u32,
}

/// When Docker starts the container again after it ended. A container that the deployer stops never comes back by itself.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(tag = "policy", rename_all = "snake_case", deny_unknown_fields)]
pub enum Restart {
    /// `unless-stopped`.
    #[default]
    Always,
    /// At most `retries` times in a row, then it stays stopped.
    OnFailure { retries: u32 },
    Never,
}

impl Restart {
    pub fn is_always(&self) -> bool {
        *self == Restart::Always
    }
}

/// Env values and files are secrets, so they never reach a log by accident.
impl fmt::Debug for Spec {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Spec({}:{}, {} env values, {} files)", self.image, self.tag, self.env.len(), self.files.len())
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MountedFile {
    pub path: String,
    pub content: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Volume {
    pub name: String,
    pub path: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromDeployer {
    /// The first message. `results` holds the last finished job of every app, in case the hub missed it.
    Hello {
        protocol: u32,
        version: String,
        images: Vec<String>,
        apps: Vec<AppState>,
        results: Vec<JobResult>,
        running: Vec<Job>,
        /// The last run of every scheduled job that ended, in case the hub missed it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        cron: Vec<CronRun>,
        /// The public addresses of its server, for the DNS records of domains.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        addresses: Vec<String>,
    },
    Step { job: Job, step: Step },
    Done(JobResult),
    Apps { apps: Vec<AppState> },
    Log { stream: u32, lines: Vec<String> },
    LogEnd { stream: u32, reason: String },
    /// When a run starts, ends or is skipped. Only a deployer with scheduled jobs sends it.
    Cron(CronRun),
    /// The answer to `docker`.
    Docker(Docker),
    /// The answer to `tenant`. `error` says why it did not work, without a value.
    Tenant { ask: u32, error: Option<String> },
    /// The answer to `backup`: one entry per database, or `error` when none could start. `others`: the databases that
    /// Postgres has besides the templates and those dumped.
    Backup {
        ask: u32,
        #[serde(default)]
        dumps: Vec<Dumped>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        others: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The answer to `restore`: the tables in the database once pg_restore ended without an error, or why it failed.
    Restore {
        ask: u32,
        #[serde(default)]
        tables: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Requests of the last minute per app, from the metrics of the proxy. Only after a `watch` that asks for it.
    Traffic { at: i64, apps: Vec<Traffic> },
    /// The answer to `find_logs`. `more`: older lines match too.
    LogLines {
        ask: u32,
        #[serde(default)]
        lines: Vec<LogLine>,
        #[serde(default)]
        more: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The answer to `archive`: one entry per file, with the name of the volume or `redis` as `database`.
    Archive {
        ask: u32,
        #[serde(default)]
        files: Vec<Dumped>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Traffic {
    pub app: String,
    pub requests: u64,
    /// Answers of 400 to 499, and of 500 and more.
    pub client_errors: u64,
    pub server_errors: u64,
    /// Milliseconds, estimated from the buckets of the proxy. None without a request.
    pub p50: Option<u32>,
    pub p95: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LogLine {
    /// Unix milliseconds.
    pub at: i64,
    pub text: String,
}

/// Holds no secret and no user name: of a login only whether the server has one.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Docker {
    pub ask: u32,
    pub logins: Vec<Login>,
    /// None when Docker or the state of an app could not be read.
    pub unused: Option<Unused>,
    pub entrypoints: Vec<String>,
    pub cert_resolver: String,
    pub wildcard_resolver: String,
    /// `TEMUKU_CLEANUP=weekly`: on Sundays at 03:00 UTC.
    pub weekly_cleanup: bool,
    /// Whether the proxy gives its metrics to the deployer. Older deployers do not say.
    #[serde(default)]
    pub metrics: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Login {
    pub registry: String,
    pub login: LoginState,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoginState {
    Present,
    Missing,
    /// Kept by a credential helper, which the deployer does not use.
    Helper,
    /// The file of the logins cannot be read, or this login in it is broken.
    Invalid,
}

/// Images past the ones kept for the current and the rollback versions, and containers of failed versions.
/// Volumes are never part of it.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Unused {
    pub images: u32,
    pub containers: u32,
    /// Of those images as Docker lists them. Layers that other images share stay.
    pub bytes: u64,
    /// Images of anybody without a name (`<none>`) that no container uses and no app of ours recorded, as `docker image
    /// prune` finds them. Only a cleanup asked from the page removes them. Older deployers send 0.
    #[serde(default)]
    pub untagged: u32,
    #[serde(default)]
    pub untagged_bytes: u64,
    /// Build cache not used for 7 days, as `docker builder prune --filter until=168h` removes it, also from the page only.
    #[serde(default)]
    pub build_cache_bytes: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CronRun {
    pub app: String,
    pub name: String,
    /// Unix seconds. With app and name it is the same run when it is sent again.
    pub started: i64,
    pub secs: u32,
    pub outcome: CronOutcome,
    pub exit_code: Option<i64>,
    /// The end of its output with values hidden, or why it did not run. Plain English or the app's own words.
    pub log: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CronOutcome {
    Running,
    /// Exit code 0.
    Ok,
    /// Another exit code, or it could not start.
    Failed,
    /// The container was ended.
    TimeLimit,
    /// The run before was still going, or the job is not in the version that serves.
    Skipped,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Pulling,
    Starting,
    Checking,
    Switching,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct JobResult {
    pub job: Job,
    pub ok: bool,
    /// Plain English, says what to do, never holds a secret.
    pub message: String,
    /// What runs now, when `ok` and the job was a deploy.
    pub digest: Option<String>,
    /// Worth knowing although the job worked, like a cleanup that failed.
    pub warnings: Vec<String>,
    /// What the image that serves now runs, one of `RUNTIMES`, so the page shows its logo. Older deployers do not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
}

/// What an image can be told to run by its config.
pub const RUNTIMES: &[&str] = &["bun", "deno", "node", "python", "go", "rust", "java", "php", "ruby", "dotnet"];

/// Guesses the runtime of an image from its environment (`NODE_VERSION=22`) and its command, as official images set them.
/// None for a lone binary, which says nothing about its language.
pub fn runtime(env: &[String], command: &[String]) -> Option<&'static str> {
    const ENV: &[(&str, &str)] = &[
        ("BUN_INSTALL_BIN", "bun"), ("DENO_VERSION", "deno"), ("DENO_DIR", "deno"), ("NODE_VERSION", "node"), ("PYTHON_VERSION", "python"),
        ("GOLANG_VERSION", "go"), ("RUST_VERSION", "rust"), ("JAVA_VERSION", "java"), ("JAVA_HOME", "java"), ("PHP_VERSION", "php"),
        ("RUBY_VERSION", "ruby"), ("DOTNET_VERSION", "dotnet"), ("ASPNET_VERSION", "dotnet"),
    ];
    const COMMAND: &[(&str, &str)] = &[
        ("bun", "bun"), ("deno", "deno"), ("node", "node"), ("npm", "node"), ("pnpm", "node"), ("yarn", "node"), ("python", "python"),
        ("python3", "python"), ("uvicorn", "python"), ("gunicorn", "python"), ("java", "java"), ("php", "php"), ("php-fpm", "php"),
        ("ruby", "ruby"), ("rails", "ruby"), ("bundle", "ruby"), ("dotnet", "dotnet"),
    ];
    // The command first: a Node app on an image that also has Python is a Node app.
    let first = command.iter().find(|c| !matches!(c.as_str(), "sh" | "-c" | "/bin/sh" | "exec" | "tini" | "--" | "dumb-init"));
    let word = first.and_then(|c| c.split_whitespace().next()).map(|c| c.rsplit('/').next().unwrap_or(c));
    word.and_then(|w| COMMAND.iter().find(|(k, _)| *k == w))
        .or_else(|| ENV.iter().find(|(k, _)| env.iter().any(|e| e.split('=').next() == Some(*k))))
        .map(|(_, r)| *r)
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct AppState {
    pub app: String,
    pub status: AppStatus,
    /// The deploy job whose container serves the app.
    pub job: Option<Job>,
    /// How its container ended, when it is stopped. Older deployers do not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    /// Its address on the shared network while it runs, so that the owner can reach a database through SSH.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// What the domains of the version that serves look like from outside. Empty from a deployer before 1.3.0, and
    /// until it checked them once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<DomainState>,
    /// Why the version that serves is `failing`, in plain English without a value, and since when in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failing: Option<Failing>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Failing {
    pub why: String,
    pub since: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct DomainState {
    pub domain: String,
    pub state: DomainCheck,
    /// When the certificate that the domain shows ends, in seconds since 1970. Only when it is ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
    /// When it was last checked, in seconds since 1970.
    pub checked: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DomainCheck {
    /// The name does not lead to this server yet.
    Waiting,
    /// It leads here, but shows no certificate from an authority yet.
    Issuing,
    /// It answers over HTTPS with a certificate from an authority that has not ended.
    Ready,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AppStatus {
    Running,
    /// It does not pass its health check, or keeps restarting.
    Failing,
    Stopped,
    /// Docker could not be asked. Never a reason to remove anything.
    Unknown,
}

/// The rules for names that end up in container names, labels, file names and routes. Hub and deployer both use them.
pub mod check {
    use std::net::IpAddr;

    /// Reachable from the internet, so fit for a DNS record: not private, loopback, link-local, shared (CGNAT) or
    /// documentation space.
    pub fn public(ip: &IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => {
                let [a, b, ..] = v4.octets();
                !(v4.is_private() || v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() || v4.is_broadcast() || v4.is_documentation() || (a == 100 && (64..128).contains(&b)))
            }
            IpAddr::V6(v6) => {
                let [first, second, ..] = v6.segments();
                // Global unicast is 2000::/3; documentation is 2001:db8::/32.
                (first & 0xe000) == 0x2000 && !(first == 0x2001 && second == 0x0db8)
            }
        }
    }

    /// A job: a CUID2 (`k3x...`, 24 of a-z and 0-9) or the number of an older hub.
    pub fn job(s: &str) -> bool {
        (1..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    }

    /// The id of a project, and at most as many guests as a server has apps.
    pub fn network(n: &super::Network) -> bool {
        job(&n.name) && n.guests.len() <= 100 && n.guests.iter().all(|g| name(g))
    }

    /// `shop-api`: 1 to 40 of a-z, 0-9 and inner dashes.
    pub fn name(s: &str) -> bool {
        (1..=40).contains(&s.len())
            && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !s.starts_with('-')
            && !s.ends_with('-')
    }

    /// The name of a database and its roles: a name without names that Postgres keeps for itself. `pg` is out because
    /// Postgres refuses roles that start with `pg_`, like its read role `pg_read`.
    pub fn tenant_name(s: &str) -> bool {
        name(s) && !["postgres", "template0", "template1", "public", "none", "pg"].contains(&s)
    }

    /// The one database that the weekly test restores into, dropped at its end. A project name holds no `_`.
    pub const TEST_DATABASE: &str = "temuku_restore_test";

    /// `NAME_restored_YYYYMMDD` or `NAME_restored_YYYYMMDD_N`, NAME `postgres` or a tenant name: at most 61 bytes, under the
    /// 63 of Postgres. A tenant name holds no `_`, so it is never one of these.
    pub fn restored(s: &str) -> bool {
        let Some((base, rest)) = s.split_once("_restored_") else { return false };
        let (day, n) = rest.split_once('_').unwrap_or((rest, "1"));
        let digits = |t: &str, most: usize| (1..=most).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_digit());
        (base == "postgres" || tenant_name(base)) && day.len() == 8 && digits(day, 8) && digits(n, 2)
    }

    /// A password or a mark as the hub makes them, hex only, so it is safe in SQL.
    fn secret(p: &str) -> bool {
        (32..=128).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }

    /// A drop carries no password, and one that keeps the roles no mark: it only drops a database that its role owns, which
    /// may be `postgres` for a restored copy of `postgres`.
    pub fn tenant(t: &super::Tenant) -> bool {
        let kept = t.drop && t.keep_roles;
        (tenant_name(&t.name) || (kept && t.name == "postgres" && t.database.is_some()))
            && t.database.as_deref().is_none_or(restored)
            && (t.drop || !t.keep_roles)
            && (secret(&t.mark) || (kept && t.mark.is_empty()))
            && match t.drop {
                true => t.password.is_empty() && t.read_password.is_none(),
                false => secret(&t.password) && t.read_password.as_deref().is_none_or(secret),
            }
    }

    /// The new database is a restored name of its own owner's kind: a backup of `postgres` is restored by the superuser only
    /// into `postgres_restored_...`, one of a project only by a project role into another name. The weekly test has none, and
    /// in a sandbox any owner, because that Postgres holds nothing else.
    pub fn restore(r: &super::Restore) -> bool {
        let postgres = r.owner == "postgres";
        let into = |d: &str| restored(d) && d.starts_with("postgres_restored_") == postgres;
        download(r)
            && match &r.sandbox {
                Some(s) => r.database.is_none() && foreign(&r.owner) && s.globals.as_ref().is_none_or(|(id, sha256)| *id > 0 && sha256.len() == 64 && secret(sha256)),
                None => {
                    r.database.as_deref().is_none_or(into)
                        && match postgres {
                            true => r.mark.is_empty(),
                            false => tenant_name(&r.owner) && secret(&r.mark),
                        }
                }
            }
    }

    /// A volume has no owner and no database.
    pub fn restore_volume(volume: &str, r: &super::Restore) -> bool {
        name(volume) && download(r) && r.owner.is_empty() && r.mark.is_empty() && r.database.is_none()
    }

    fn download(r: &super::Restore) -> bool {
        repository(&r.repository) && job_token(&r.token) && r.asset > 0 && r.identity.starts_with("AGE-SECRET-KEY-1") && r.sha256.len() == 64 && secret(&r.sha256)
    }

    /// The host of `https://HOST`: a name, without a port, a path or a user. An address like 10.0.0.1 is none, and TLS makes
    /// the host prove its name, so the keys and the files never go to another place.
    pub fn endpoint(url: &str) -> Option<&str> {
        url.strip_prefix("https://").filter(|host| !host.starts_with('*') && domain(host))
    }

    /// Every part is safe in a URL and a header as it is.
    pub fn bucket(b: &super::Bucket) -> bool {
        let word = |s: &str, most: usize, more: &[u8]| (1..=most).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || more.contains(&b));
        endpoint(&b.endpoint).is_some()
            && word(&b.region, 40, b"-")
            && word(&b.name, 63, b".-")
            && b.name.len() >= 3
            && !b.name.contains("..")
            && word(&b.access_key, 256, b"_-")
            && word(&b.secret_key, 256, b"_-+/=")
            && b.prefix.len() <= 400
            && b.prefix.split('/').all(object)
    }

    /// The name of a file of a backup, as one part of a path.
    pub fn object(s: &str) -> bool {
        (1..=200).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) && !s.starts_with('.')
    }

    /// `owner/name` as GitHub allows them. Checked before it becomes part of a URL.
    pub fn repository(text: &str) -> bool {
        let Some((owner, name)) = text.split_once('/') else { return false };
        let owner_ok = (1..=39).contains(&owner.len()) && owner.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') && !owner.starts_with('-') && !owner.ends_with('-');
        let name_ok = (1..=100).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) && name != "." && name != "..";
        owner_ok && name_ok
    }

    /// Only a fine-grained token: a classic one opens every repository of its owner. Safe in an HTTP header.
    pub fn github_token(token: &str) -> bool {
        token.len() <= 255 && token.strip_prefix("github_pat_").is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    }

    /// What a backup or a restore job carries: a fine-grained token, or one of an hour that the hub made with its GitHub App
    /// for the backup repository only.
    pub fn job_token(token: &str) -> bool {
        // Since 2026 GitHub makes them stateless, `ghs_APPID_JWT`: about 520 characters with the dots and dashes of a JWT.
        let app = token.len() <= 2048 && token.strip_prefix("ghs_").is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)));
        github_token(token) || app
    }

    /// Nothing, or the `.HHMMSS` of another backup of the same day.
    fn time(m: &str) -> bool {
        m.is_empty() || (m.len() == 7 && m.starts_with('.') && m[1..].bytes().all(|b| b.is_ascii_digit()))
    }

    /// `NAME{end}` or `NAME.HHMMSS{end}`.
    fn asset(asset: &str, name: &str, end: &str) -> bool {
        asset.strip_prefix(name).and_then(|a| a.strip_suffix(end)).is_some_and(time)
    }

    /// Where the files of a backup go: a release, or without one at least the bucket.
    fn upload(repository_: &str, release: u64, token: &str, copy: Option<&super::Bucket>) -> bool {
        repository(repository_) && copy.is_none_or(bucket) && if release == 0 { copy.is_some() } else { job_token(token) }
    }

    /// Either volumes, each once, or the data of Redis.
    pub fn archive(a: &super::Archive) -> bool {
        let mut seen = std::collections::HashSet::new();
        upload(&a.repository, a.release, &a.token, a.copy.as_ref())
            && a.recipient.starts_with("age1")
            && match &a.redis {
                Some(file) => a.volumes.is_empty() && asset(file, "dump", ".rdb.age"),
                None => (1..=20).contains(&a.volumes.len()) && a.volumes.iter().all(|v| name(&v.name) && asset(&v.asset, &v.name, ".tar.gz.age") && seen.insert(&v.name)),
            }
    }

    /// `postgres` or the database of a project, each once, each with an asset of its own name that is safe in a URL. A
    /// restored database names its owner role.
    pub fn backup(b: &super::Backup) -> bool {
        let asset = |d: &super::Dump| asset(&d.asset, &d.database, ".dump.age");
        let globals = |file: &str| self::asset(file, "globals", ".sql.age");
        let mut seen = std::collections::HashSet::new();
        upload(&b.repository, b.release, &b.token, b.copy.as_ref())
            && b.recipient.starts_with("age1")
            && b.others.as_deref().is_none_or(time)
            && b.globals.as_deref().is_none_or(globals)
            && (1..=100).contains(&b.dumps.len())
            && b.dumps.iter().all(|d| {
                let named = match &d.owner {
                    None => d.database == "postgres" || tenant_name(&d.database),
                    Some(owner) => tenant_name(owner) && restored(&d.database) && !d.database.starts_with("postgres_"),
                };
                named && asset(d) && seen.insert(&d.database)
            })
    }

    /// The name of a database or a role that Temuku did not make, as `others` dumps it: safe as a pg_dump argument (no
    /// option, no `=` of a connection string) and in a file name and a URL. Postgres allows more; those are not backed up.
    pub fn foreign(s: &str) -> bool {
        (1..=63).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') && !s.starts_with('-')
    }

    /// `ghcr.io/acme/shop`: a registry host and one to five path parts, no tag. The short Docker Hub form is not taken.
    pub fn image(s: &str) -> bool {
        let mut parts = s.split('/');
        let registry = parts.next().unwrap_or_default();
        let (host, port) = registry.split_once(':').map_or((registry, None), |(h, p)| (h, Some(p)));
        let rest: Vec<_> = parts.collect();
        s.len() <= 200
            && (host.contains('.') || host == "localhost")
            && host_name(host)
            && port.is_none_or(|p| p.parse::<u16>().is_ok_and(|n| n > 0))
            && (1..=5).contains(&rest.len())
            && rest.iter().all(|p| {
                p.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
                    && p.starts_with(|c: char| c.is_ascii_alphanumeric())
                    && p.ends_with(|c: char| c.is_ascii_alphanumeric())
                    && !p.contains("..")
            })
    }

    fn host_name(s: &str) -> bool {
        (1..=253).contains(&s.len())
            && s.split('.').all(|l| {
                (1..=63).contains(&l.len())
                    && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    && !l.starts_with('-')
                    && !l.ends_with('-')
            })
    }

    pub fn tag(s: &str) -> bool {
        (1..=128).contains(&s.len())
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            && !s.starts_with(['.', '-'])
    }

    pub fn digest(s: &str) -> bool {
        s.strip_prefix("sha256:").is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    }

    /// `shop.example.com`, or `*.shop.example.com` for every name one level below.
    pub fn domain(s: &str) -> bool {
        let name = s.strip_prefix("*.").unwrap_or(s);
        name.contains('.') && host_name(name) && !name.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    }

    pub fn env_key(s: &str) -> bool {
        (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') && !s.starts_with(|c: char| c.is_ascii_digit())
    }

    /// A clean absolute path inside a container or of a URL.
    pub fn path(s: &str) -> bool {
        (1..=200).contains(&s.len())
            && s.starts_with('/')
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
            && s.split('/').all(|p| p != ".." && p != ".")
            && !s.contains("//")
    }

    /// A path that must stay open on an app with a domain: the deployer asks `/.well-known/temuku/JOB` whether a version
    /// serves, and a closed path gives the same answer.
    pub fn hides_proof(s: &str) -> bool {
        let s = s.trim_end_matches('/').to_ascii_lowercase();
        s == "/.well-known" || s == "/.well-known/temuku" || s.starts_with("/.well-known/temuku/")
    }

    /// Where a volume or file may be mounted. Over these the container would break or fool itself.
    pub fn mount(s: &str) -> bool {
        path(s) && s.len() > 1 && !s.ends_with('/') && !["/proc", "/sys", "/dev"].iter().any(|p| s == *p || s.strip_prefix(p).is_some_and(|r| r.starts_with('/')))
    }

    /// An entry of the list on the server: one repository, or `ghcr.io/acme/*` for everything of one owner.
    /// Compared part by part, so `ghcr.io/acme` never opens `ghcr.io/acme-evil`.
    /// A command as arguments: at most 50, each at most 4096 bytes, no NUL, the program not empty. Empty: not set.
    pub fn command(args: &[String]) -> bool {
        args.len() <= 50 && args.iter().all(|a| a.len() <= 4096 && !a.contains('\0')) && args.first().is_none_or(|a| !a.is_empty())
    }

    /// 1 to 100 retries.
    pub fn restart(r: super::Restart) -> bool {
        !matches!(r, super::Restart::OnFailure { retries } if !(1..=100).contains(&retries))
    }

    /// At most 10 jobs, each with its own name, a schedule that comes, a command and 10 seconds to 24 hours.
    pub fn cron(jobs: &[super::CronJob]) -> bool {
        let mut names: Vec<&String> = jobs.iter().map(|j| &j.name).collect();
        names.sort();
        names.dedup();
        let schedule = |s: &str| s.len() <= 100 && crate::cron::Schedule::parse(s).is_some_and(|s| s.next(0).is_some());
        jobs.len() <= 10
            && names.len() == jobs.len()
            && jobs.iter().all(|j| name(&j.name) && schedule(&j.schedule) && !j.command.is_empty() && command(&j.command) && (10..=86_400).contains(&j.limit_secs))
    }

    /// `ghcr.io` or `localhost:5000`, the first part of an image.
    pub fn registry(s: &str) -> bool {
        !s.contains('/') && image(&format!("{s}/x"))
    }

    pub fn allowed(image_name: &str, entry: &str) -> bool {
        image(image_name)
            && match entry.strip_suffix("/*") {
                Some(owner) => owner.contains('/') && image_name.strip_prefix(owner).is_some_and(|r| r.starts_with('/')),
                None => image_name == entry,
            }
    }
}

#[cfg(test)]
mod tests {
    use super::{check::*, *};
    use serde_json::json;

    #[test]
    fn takes_only_plain_names() {
        for (f, good, bad) in [
            (name as fn(&str) -> bool, &["a", "shop-api", "x1"][..], &["", "-a", "a-", "A", "a_b", "a.b", "a/b", "a b", "$(id)", "a\n", "../a"][..]),
            (image, &["ghcr.io/acme/shop", "docker.io/library/nginx", "localhost:5000/a", "r.test/a/b-c/d_e.f"], &[
                "nginx", "acme/shop", "ghcr.io/", "ghcr.io/a:v1", "ghcr.io/a@sha256:0", "ghcr.io/A", "ghcr.io/../a", "ghcr.io/a//b", "ghcr.io/a$(id)", "ghcr.io:99999/a", "ghcr.io/-a", "https://ghcr.io/a",
            ]),
            (tag, &["v1.0.0", "latest", "0a1b2c"], &["", ".a", "-a", "a b", "a:b", "a@b", "a/b", "$(id)"]),
            (domain, &["shop.example.com", "*.shop.example.com"], &["com", "*", "*.com", "a.*.com", "10.0.0.1", "a b.com", "a.com`)", "A.com", "a..com", "a.com/x", "{{a}}.com"]),
            (path, &["/", "/health", "/v1/internal"], &["", "health", "/a b", "/../a", "/a/./b", "//a", "/a`", "/a?b", "/{{env}}", "/a\n"]),
            (mount, &["/data", "/run/secrets/key.pem", "/devices"], &["/", "/data/", "/proc", "/proc/1", "/sys/x", "/dev/sda", "/a:ro", "/a,b"]),
            (hides_proof, &["/.well-known", "/.well-known/", "/.WELL-known/Temuku", "/.well-known/temuku/7"], &["/", "/.well-known/acme", "/.well-known/temuku-x", "/x/.well-known", "/well-known"]),
            (env_key, &["A", "DATABASE_URL", "_x"], &["", "1A", "A=B", "A B", "A-B", "A\n"]),
            (tenant_name, &["shop", "shop-2", "pg-x", "a"], &["postgres", "template1", "template0", "public", "none", "pg", "Shop", "a_read", "a\"b", "a;b", ""]),
        ] {
            good.iter().for_each(|s| assert!(f(s), "{s:?} should pass"));
            bad.iter().for_each(|s| assert!(!f(s), "{s:?} should fail"));
        }
        let hex = "0a".repeat(24);
        let t = |password: &str, read: Option<&str>, drop| super::Tenant {
            name: "shop".into(),
            password: password.into(),
            read_password: read.map(String::from),
            mark: "0b".repeat(16),
            drop,
            database: None,
            keep_roles: false,
        };
        assert!(tenant(&t(&hex, None, false)) && tenant(&t(&hex, Some(&hex), false)) && tenant(&t("", None, true)));
        assert!(!tenant(&t("", None, false)) && !tenant(&t(&hex, None, true)) && !tenant(&t(&hex, Some("x'y"), false)) && !tenant(&t(&"A".repeat(48), None, false)));
        for mark in ["", "x'y", "temuku"] {
            assert!(!tenant(&super::Tenant { mark: mark.into(), ..t(&hex, None, false) }), "{mark:?}");
        }
        // A restored database: its own name, owned by the role; a drop that keeps the roles needs no mark, also for postgres.
        let restored_db = |name: &str, database: &str, keep_roles: bool, mark: &str| super::Tenant { name: name.into(), database: Some(database.into()), keep_roles, mark: mark.into(), ..t("", None, true) };
        assert!(tenant(&super::Tenant { database: Some("shop_restored_20261219".into()), ..t(&hex, None, false) }));
        assert!(tenant(&restored_db("shop", "shop_restored_20261219_2", true, "")) && tenant(&restored_db("postgres", "postgres_restored_20261219", true, "")));
        assert!(tenant(&restored_db("shop", "shop_restored_20261219", false, &"0b".repeat(16))));
        for bad in [restored_db("postgres", "postgres_restored_20261219", false, ""), restored_db("shop", "shop", true, ""), restored_db("shop", "shop_restored_x", true, ""), restored_db("shop", "shop_restored_20261219", false, "")] {
            assert!(!tenant(&bad), "{bad:?}");
        }
        assert!(!tenant(&super::Tenant { keep_roles: true, ..t(&hex, None, false) }), "keep_roles only with drop");
        for good in ["shop_restored_20261219", "shop-2_restored_20261219_2", "postgres_restored_20261219_99", &format!("{}_restored_20261219_99", "a".repeat(40))] {
            assert!(restored(good) && good.len() <= 63, "{good}");
        }
        for bad in ["shop", "shop_restored_2026121", "shop_restored_20261219_", "shop_restored_20261219_100", "shop_restored_20261219_2_3", "template1_restored_20261219", "a_b_restored_20261219", "shop_restored_2026121x", TEST_DATABASE, "\"x\"_restored_20261219"] {
            assert!(!restored(bad), "{bad}");
        }
        assert!(registry("ghcr.io") && registry("localhost:5000") && !registry("ghcr.io/acme") && !registry("nginx") && !registry(""));
        assert!(digest(&format!("sha256:{}", "0a".repeat(32))));
        let v = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(runtime(&v(&["PATH=/x", "BUN_INSTALL_BIN=/usr/local/bin"]), &v(&["bun", "server.ts"])), Some("bun"));
        assert_eq!(runtime(&v(&["PYTHON_VERSION=3.13", "NODE_VERSION=22"]), &v(&["sh", "-c", "node dist/main.js"])), Some("node"));
        assert_eq!(runtime(&v(&["RUST_VERSION=1.90"]), &v(&["/app/server"])), Some("rust"));
        assert_eq!(runtime(&v(&["PATH=/x"]), &v(&["/usr/local/bin/python3", "-m", "app"])), Some("python"));
        assert_eq!(runtime(&v(&["PATH=/x"]), &v(&["/app/server"])), None);
        assert!(RUNTIMES.contains(&"dotnet"));
        assert!(!digest("sha256:0a") && !digest(&format!("sha256:{}", "0A".repeat(32))));
    }

    fn bucket() -> Bucket {
        Bucket { endpoint: "https://abc123.eu.r2.cloudflarestorage.com".into(), region: "auto".into(), name: "temuku-backups".into(), access_key: "0a1b".into(), secret_key: "a/b+c=".into(), prefix: "backup/abcd1234/p-db-7/2026-12-30".into() }
    }

    #[test]
    fn a_bucket_is_one_https_host_and_safe_names() {
        assert!(check::bucket(&bucket()));
        let changes: [fn(&mut Bucket); 13] = [
            |b| b.endpoint = "http://abc.example.com".into(),
            |b| b.endpoint = "https://abc.example.com/temuku".into(),
            |b| b.endpoint = "https://abc.example.com:9000".into(),
            |b| b.endpoint = "https://key@abc.example.com".into(),
            |b| b.endpoint = "https://127.0.0.1".into(),
            |b| b.endpoint = "https://localhost".into(),
            |b| b.region = String::new(),
            |b| b.name = "a/b".into(),
            |b| b.name = "a..b".into(),
            |b| b.access_key = "a\r\nX: y".into(),
            |b| b.secret_key = String::new(),
            |b| b.prefix = "backup/../x".into(),
            |b| b.prefix = "/x".into(),
        ];
        for (i, change) in changes.iter().enumerate() {
            let mut bad = bucket();
            change(&mut bad);
            assert!(!check::bucket(&bad), "{i}: {bad:?}");
        }
        assert!(!format!("{:?}", bucket()).contains("a/b+c="));
    }

    #[test]
    fn an_archive_holds_volumes_or_redis() {
        let volume = |name: &str, asset: &str| ArchivedVolume { name: name.into(), asset: asset.into() };
        let a = |volumes: Vec<ArchivedVolume>, redis: Option<&str>| Archive { recipient: "age1abc".into(), repository: "acme/backups".into(), release: 7, token: "github_pat_11A_b".into(), copy: Some(bucket()), volumes, redis: redis.map(String::from) };
        assert!(check::archive(&a(vec![volume("data", "data.tar.gz.age"), volume("up-loads", "up-loads.031500.tar.gz.age")], None)));
        assert!(check::archive(&a(vec![], Some("dump.rdb.age"))) && check::archive(&a(vec![], Some("dump.031500.rdb.age"))));
        for bad in [
            a(vec![], None),
            a(vec![volume("data", "data.tar.gz.age")], Some("dump.rdb.age")),
            a(vec![volume("data", "data.dump.age")], None),
            a(vec![volume("../x", "../x.tar.gz.age")], None),
            a(vec![volume("data", "data.tar.gz.age"), volume("data", "data.031500.tar.gz.age")], None),
            a(vec![], Some("data.rdb.age")),
        ] {
            assert!(!check::archive(&bad), "{bad:?}");
        }
    }

    #[test]
    fn a_backup_names_only_safe_databases_assets_and_tokens() {
        let dump = |database: &str, asset: &str| Dump { database: database.into(), asset: asset.into(), owner: None };
        let b = |dumps: Vec<Dump>| Backup { recipient: "age1abc".into(), repository: "acme/backups".into(), release: 7, token: "github_pat_11A_b".into(), dumps, others: None, globals: None, copy: None };
        assert!(check::backup(&b(vec![dump("postgres", "postgres.dump.age"), dump("shop-2", "shop-2.031500.dump.age")])));
        for bad in [
            vec![],
            vec![dump("template1", "template1.dump.age")],
            vec![dump("shop", "shop-2.dump.age")],
            vec![dump("shop", "shop.dump")],
            vec![dump("shop", "shop.1.dump.age")],
            vec![dump("shop", "shop.03150a.dump.age")],
            vec![dump("shop", "shop.dump.age?x=1")],
            vec![dump("../x", "../x.dump.age")],
            vec![dump("shop", "shop.dump.age"), dump("shop", "shop.010101.dump.age")],
        ] {
            assert!(!check::backup(&b(bad.clone())), "{bad:?}");
        }
        let ok = b(vec![dump("postgres", "postgres.dump.age")]);
        let changes: [fn(&mut Backup); 8] = [
            |b| b.others = Some("031500".into()),
            |b| b.others = Some(".03150a".into()),
            |b| b.token = "ghp_classic".into(),
            |b| b.token = "github_pat_a\r\nX: y".into(),
            |b| b.token = "ghs_".into(),
            |b| b.token = "ghs_a\nX: y".into(),
            |b| b.repository = "acme/b/c".into(),
            |b| b.recipient = "x".into(),
        ];
        for change in changes {
            let mut bad = ok.clone();
            change(&mut bad);
            assert!(!check::backup(&bad), "{bad:?}");
        }
        // The roles, and a second copy. Without a release only that copy is made, and no token is needed.
        let mut more = ok.clone();
        (more.globals, more.copy) = (Some("globals.031500.sql.age".into()), Some(bucket()));
        assert!(check::backup(&more));
        (more.release, more.token) = (0, String::new());
        assert!(check::backup(&more));
        more.copy = None;
        assert!(!check::backup(&more), "nowhere to go");
        (more.release, more.token, more.globals) = (7, ok.token.clone(), Some("globals.dump.age".into()));
        assert!(!check::backup(&more));
        // A token of an hour that the hub made with its GitHub App.
        let mut app = ok.clone();
        app.token = "ghs_16C7e42F292c6912E7710c838347Ae178B4a".into();
        assert!(check::backup(&app));
        app.token = format!("ghs_1234567_eyJhbGciOiJSUzI1NiJ9.{}.{}-_x", "a".repeat(300), "B".repeat(170));
        assert!(app.token.len() > 500 && check::backup(&app));
        for bad in [format!("ghs_{}", "a".repeat(2045)), "ghs_a.b c".into(), "ghs_a/b".into()] {
            app.token = bad;
            assert!(!check::backup(&app), "{}", app.token.len());
        }
        for (good, bad) in [("acme/backups", "acme"), ("my-org/db.backups_2", "acme/.."), ("a/b", "-acme/b"), ("A1/.github", "acme/b?x=1")] {
            assert!(repository(good) && !repository(bad), "{good} {bad}");
        }
        assert!(!format!("{:?}", ToDeployer::Backup { ask: 1, app: "db".into(), backup: ok.clone() }).contains("github_pat"));
        // A restored database is dumped as its owner, which is named.
        let owned = |database: &str, owner: Option<&str>| b(vec![Dump { database: database.into(), asset: format!("{database}.dump.age"), owner: owner.map(String::from) }]);
        assert!(check::backup(&owned("shop_restored_20261219", Some("shop"))));
        for (database, owner) in [("shop_restored_20261219", None), ("shop", Some("blog")), ("postgres_restored_20261219", Some("shop")), ("shop_restored_20261219", Some("postgres"))] {
            assert!(!check::backup(&owned(database, owner)), "{database} {owner:?}");
        }
        // The other databases too, named like the rest; off is left out for an older deployer.
        for others in ["", ".031500"] {
            let mut all = ok.clone();
            all.others = Some(others.into());
            assert!(check::backup(&all), "{others}");
        }
        assert!(!serde_json::to_string(&ok).unwrap().contains("others"));
        for (good, bad) in [("legacy_App-2", "-x"), ("A", "a=b"), ("_x", "a b"), ("x9", "a.b")] {
            assert!(check::foreign(good) && !check::foreign(bad), "{good} {bad}");
        }
        assert!(!check::foreign(&"a".repeat(64)) && !check::foreign(""));
        // An older hub's answer reader: an answer without dumps still reads.
        assert_eq!(serde_json::from_str::<FromDeployer>(r#"{"type":"backup","ask":3,"error":"x"}"#).unwrap(), FromDeployer::Backup { ask: 3, dumps: vec![], others: vec![], error: Some("x".into()) });
    }

    #[test]
    fn a_restore_names_its_owner_and_never_shows_a_secret() {
        let r = |owner: &str, mark: &str, database: Option<&str>| Restore {
            repository: "acme/backups".into(),
            asset: 7,
            token: "github_pat_11A_b".into(),
            identity: "AGE-SECRET-KEY-1QQQ".into(),
            owner: owner.into(),
            mark: mark.into(),
            database: database.map(String::from),
            sha256: "5e".repeat(32),
            sandbox: None,
        };
        let mark = "0b".repeat(16);
        for good in [r("shop", &mark, Some("shop_restored_20261219")), r("shop", &mark, None), r("postgres", "", Some("postgres_restored_20261219_2")), r("postgres", "", None)] {
            assert!(check::restore(&good), "{good:?}");
        }
        for bad in [
            r("postgres", "", Some("shop_restored_20261219")),
            r("shop", &mark, Some("postgres_restored_20261219")),
            r("shop", "", None),
            r("postgres", &mark, None),
            r("pg_read", &mark, None),
            r("shop", &mark, Some("shop")),
            r("shop", &mark, Some(TEST_DATABASE)),
        ] {
            assert!(!check::restore(&bad), "{bad:?}");
        }
        let mut bad = r("shop", &mark, None);
        bad.token = "ghp_x".into();
        assert!(!check::restore(&bad));
        bad = r("shop", &mark, None);
        bad.identity = "age1abc".into();
        assert!(!check::restore(&bad));
        bad = r("shop", &mark, None);
        bad.asset = 0;
        assert!(!check::restore(&bad));
        for sha256 in ["5e".repeat(31), "5E".repeat(32), format!("{}g", "5".repeat(63))] {
            bad = r("shop", &mark, None);
            bad.sha256 = sha256;
            assert!(!check::restore(&bad));
        }
        // In a sandbox any owner that is safe in SQL and as an argument, with the roles of the same backup.
        let mut own = r("Legacy_app", "", None);
        own.sandbox = Some(Sandbox { globals: Some((8, "5f".repeat(32))) });
        assert!(check::restore(&own));
        own.owner = "-c x".into();
        assert!(!check::restore(&own));
        (own.owner, own.sandbox) = ("postgres".into(), Some(Sandbox { globals: Some((0, "5f".repeat(32))) }));
        assert!(!check::restore(&own));
        (own.sandbox, own.database) = (Some(Sandbox::default()), Some("postgres_restored_20261219".into()));
        assert!(!check::restore(&own), "never into a database that stays");
        // A volume.
        assert!(check::restore_volume("data", &r("", "", None)));
        assert!(!check::restore_volume("../x", &r("", "", None)) && !check::restore_volume("data", &r("shop", "", None)));
        let asked = ToDeployer::Restore { ask: 1, app: "db".into(), restore: r("shop", &mark, None) };
        let shown = format!("{asked:?}");
        assert!(!shown.contains("github_pat") && !shown.contains("AGE-SECRET"), "{shown}");
        assert_eq!(serde_json::from_str::<ToDeployer>(&serde_json::to_string(&asked).unwrap()).unwrap(), asked);
        assert_eq!(serde_json::from_str::<FromDeployer>(r#"{"type":"restore","ask":3,"error":"x"}"#).unwrap(), FromDeployer::Restore { ask: 3, tables: 0, error: Some("x".into()) });
        // Nothing new is sent when it is not used, so a tenant job reads as before.
        let plain = Tenant { name: "shop".into(), password: String::new(), read_password: None, mark: mark.clone(), drop: true, database: None, keep_roles: false };
        assert_eq!(serde_json::to_value(&plain).unwrap(), serde_json::json!({ "name": "shop", "mark": mark, "drop": true }));
    }

    #[test]
    fn the_image_list_compares_whole_parts() {
        assert!(allowed("ghcr.io/acme/shop", "ghcr.io/acme/*") && allowed("ghcr.io/acme/a/b", "ghcr.io/acme/*") && allowed("ghcr.io/acme/shop", "ghcr.io/acme/shop"));
        for (image, entry) in [
            ("ghcr.io/acme-evil/shop", "ghcr.io/acme/*"),
            ("ghcr.io/acme/shop2", "ghcr.io/acme/shop"),
            ("ghcr.io/acme/shop", "ghcr.io/acme"),
            ("ghcr.io/acme/shop", "ghcr.io/*"),
            ("ghcr.io/acme/shop", "*"),
            ("ghcr.io/acme/shop", ""),
            ("ghcr.io/acme/../evil/shop", "ghcr.io/acme/*"),
        ] {
            assert!(!allowed(image, entry), "{image} {entry}");
        }
    }

    #[test]
    fn debug_hides_secrets_and_unknown_fields_are_refused() {
        let spec = r#"{"image":"ghcr.io/a/b","tag":"v1","digest":null,"port":80,"domains":[],"blocked_paths":[],"env":{"K":"s3cret"},
            "files":[{"path":"/k","content":"s3cret"}],"volumes":[],"health_path":null,"health_secs":60,"single":false,"drain_secs":10,
            "stop_secs":30,"memory_mb":null,"milli_cpus":null"#;
        let spec: Spec = serde_json::from_str(&format!("{spec}}}")).unwrap();
        assert!(!format!("{:?}", ToDeployer::Run { job: "1".into(), app: "a".into(), action: Action::Deploy(Box::new(spec.clone())) }).contains("s3cret"));
        let mut json = serde_json::to_value(&spec).unwrap();
        json["privileged"] = true.into();
        assert!(serde_json::from_value::<Spec>(json).is_err());
    }

    #[test]
    fn a_spec_without_the_new_fields_is_what_an_old_deployer_reads() {
        let old = r#"{"image":"ghcr.io/a/b","tag":"v1","digest":null,"port":80,"domains":[],"blocked_paths":[],"env":{},"files":[],"volumes":[],"health_path":null,"health_secs":60,"single":false,"drain_secs":10,"stop_secs":30,"memory_mb":null,"milli_cpus":null}"#;
        let spec: Spec = serde_json::from_str(old).unwrap();
        assert_eq!(serde_json::to_string(&spec).unwrap(), old, "byte for byte");
        assert!(!spec.uses_new_fields());
        for (key, value) in [("pre_deploy", json!(["rake", "db:migrate"])), ("command", json!(["sh", "-c", "exec web"])), ("restart", json!({ "policy": "on_failure", "retries": 3 })), ("restart", json!({ "policy": "never" })), ("cron", json!([{ "name": "nightly", "schedule": "0 3 * * *", "command": ["rake", "cleanup"], "limit_secs": 600 }]))] {
            let mut json: serde_json::Value = serde_json::from_str(old).unwrap();
            json[key] = value.clone();
            let spec: Spec = serde_json::from_value(json).unwrap();
            assert!(spec.uses_new_fields(), "{key}");
            assert_eq!(serde_json::to_value(&spec).unwrap()[key], value);
        }
        assert!(serde_json::from_value::<Restart>(json!({ "policy": "on_failure", "retries": 3, "privileged": true })).is_err());
        for (key, value) in [("health_cmd", json!(["pg_isready"])), ("after_start", json!(["psql", "-f", "/x.sql"]))] {
            let mut json: serde_json::Value = serde_json::from_str(old).unwrap();
            json[key] = value;
            assert!(serde_json::from_value::<Spec>(json).unwrap().uses_new_fields(), "{key}");
        }
        let mut json: serde_json::Value = serde_json::from_str(old).unwrap();
        json["noindex"] = true.into();
        assert_eq!(serde_json::to_value(serde_json::from_value::<Spec>(json.clone()).unwrap()).unwrap(), json);
        // A removal that keeps the data is what every deployer reads.
        assert_eq!(serde_json::to_value(Action::Remove { data: false }).unwrap(), json!({ "do": "remove" }));
        assert_eq!(serde_json::from_value::<Action>(json!({ "do": "remove" })).unwrap(), Action::Remove { data: false });
        assert_eq!(serde_json::from_value::<Action>(json!({ "do": "remove", "data": true })).unwrap(), Action::Remove { data: true });
        assert!(serde_json::from_value::<Action>(json!({ "do": "remove", "volumes": true })).is_err());
    }

    #[test]
    fn commands_and_retries_stay_within_bounds() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(command(&[]) && command(&args(&["sh", "-c", "echo $A; exit 1"])) && command(&args(&["a", ""])));
        assert!(!command(&args(&[""])) && !command(&args(&["a\0b"])) && !command(&vec!["a".into(); 51]) && !command(&["a".repeat(4097)]));
        assert!(restart(Restart::Always) && restart(Restart::Never) && restart(Restart::OnFailure { retries: 1 }) && restart(Restart::OnFailure { retries: 100 }));
        assert!(!restart(Restart::OnFailure { retries: 0 }) && !restart(Restart::OnFailure { retries: 101 }));
    }

    #[test]
    fn scheduled_jobs_stay_within_bounds() {
        let job = |name: &str, schedule: &str, command: &[&str], limit_secs| CronJob { name: name.into(), schedule: schedule.into(), command: command.iter().map(|s| s.to_string()).collect(), limit_secs };
        let good = job("nightly", "0 3 * * *", &["rake", "cleanup"], 600);
        assert!(cron(&[]) && cron(std::slice::from_ref(&good)) && cron(&[job("a", "* * * * *", &["true"], 10), job("b", "*/5 * * * 1-5", &["sh", "-c", "x"], 86_400)]));
        for bad in [
            job("Nightly", "0 3 * * *", &["x"], 600),
            job("", "0 3 * * *", &["x"], 600),
            job("nightly", "0 3 * *", &["x"], 600),
            job("nightly", "0 0 30 2 *", &["x"], 600),
            job("nightly", &format!("{} 3 * * *", (0..50).map(|n| n.to_string()).collect::<Vec<_>>().join(",")), &["x"], 600),
            job("nightly", "0 3 * * *", &[], 600),
            job("nightly", "0 3 * * *", &[""], 600),
            job("nightly", "0 3 * * *", &["a\0b"], 600),
            job("nightly", "0 3 * * *", &["x"], 9),
            job("nightly", "0 3 * * *", &["x"], 86_401),
        ] {
            assert!(!cron(std::slice::from_ref(&bad)), "{bad:?}");
        }
        assert!(!cron(&[good.clone(), good.clone()]), "names are unique");
        assert!(!cron(&(0..11).map(|i| job(&format!("j{i}"), "* * * * *", &["x"], 60)).collect::<Vec<_>>()));
        assert!(serde_json::from_value::<CronJob>(json!({ "name": "a", "schedule": "* * * * *", "command": ["x"], "limit_secs": 60, "user": "root" })).is_err());
    }

    #[test]
    fn a_job_is_read_as_a_number_or_a_string_and_sent_as_a_string() {
        let read = |v: serde_json::Value| serde_json::from_value::<Job>(v).ok().map(|j| j.0);
        assert_eq!(read(json!(17)), Some("17".into()), "a job of an older hub");
        assert_eq!(read(json!("k3xq9z0p1mmd2c8v7w6r5t4a")), Some("k3xq9z0p1mmd2c8v7w6r5t4a".into()));
        assert!([json!(""), json!("A1"), json!("a-1"), json!("../x"), json!("a".repeat(33)), json!(1.5), json!(null)].into_iter().all(|v| read(v).is_none()));
        assert_eq!(serde_json::to_value(Job::from("17")).unwrap(), json!("17"));
        let old: AppState = serde_json::from_str(r#"{"app":"shop","status":"running","job":42}"#).unwrap();
        assert_eq!(old.job.as_deref(), Some("42"));
    }
}
