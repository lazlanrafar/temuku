//! The Docker API on its socket, only the calls a deploy needs and only with typed fields.
//! HTTP/1.0 keeps the answers unchunked. Values in a path passed `check`, so they need no escaping.
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::Ipv4Addr,
    os::unix::net::UnixStream,
    path::PathBuf,
    time::{Duration, Instant},
};
use temuku_proto::deploy::{check, Restart};

pub const APP: &str = "temuku.app";
pub const JOB: &str = "temuku.job";
pub const MANAGED: &str = "temuku.managed";
#[cfg(not(test))]
const SOCKET: &str = "/var/run/docker.sock";
const QUICK: Duration = Duration::from_secs(30);
const MAX_BODY: u64 = 16 << 20;

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// Docker answered. Certain for now, but a 500 can be over in a moment.
    Refused { status: u16, message: String },
    /// We gave up, not Docker.
    Stopped(String),
    /// Nobody knows what happened. Never a reason to remove something.
    Unreachable(String),
}

impl Error {
    pub fn missing(&self) -> bool {
        matches!(self, Error::Refused { status: 404, .. })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Refused { message, .. } => write!(f, "Docker says: {message}"),
            Error::Stopped(why) => write!(f, "{why}"),
            Error::Unreachable(e) => write!(f, "Docker does not answer ({e})"),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Unreachable(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Docker's own words, short and on one line.
fn clean(message: &str) -> String {
    message.chars().map(|c| if c.is_control() { ' ' } else { c }).take(300).collect::<String>().trim().to_string()
}

struct Answer {
    status: u16,
    body: BufReader<UnixStream>,
}

fn dial() -> std::io::Result<UnixStream> {
    #[cfg(not(test))]
    return UnixStream::connect(SOCKET);
    #[cfg(test)]
    UnixStream::connect(crate::fake::socket())
}

fn open(method: &str, path: &str, headers: &str, body: Option<Vec<u8>>, timeout: Duration) -> Result<Answer> {
    let mut s = dial()?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(QUICK))?;
    let body = body.unwrap_or_default();
    write!(s, "{method} /v1.44{path} HTTP/1.0\r\nHost: docker\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{headers}\r\n", body.len())?;
    s.write_all(&body)?;
    answered(s)
}

fn answered(s: UnixStream) -> Result<Answer> {
    let mut body = BufReader::with_capacity(32 * 1024, s);
    let mut line = String::new();
    body.by_ref().take(1024).read_line(&mut line)?;
    let status = line.split(' ').nth(1).and_then(|s| s.parse().ok()).ok_or_else(|| Error::Unreachable("no HTTP answer".into()))?;
    loop {
        let mut line = String::new();
        if body.by_ref().take(64 * 1024).read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
    }
    if status >= 400 {
        #[derive(Deserialize)]
        struct Message {
            message: String,
        }
        let mut text = String::new();
        body.take(64 * 1024).read_to_string(&mut text)?;
        let message = serde_json::from_str(&text).map_or(text, |m: Message| m.message);
        return Err(Error::Refused { status, message: clean(&message) });
    }
    Ok(Answer { status, body })
}

fn json<T: DeserializeOwned>(answer: Answer) -> Result<T> {
    let mut bytes = Vec::new();
    answer.body.take(MAX_BODY).read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|e| Error::Unreachable(format!("an answer that cannot be read: {e}")))
}

fn get<T: DeserializeOwned>(path: &str) -> Result<T> {
    json(open("GET", path, "", None, QUICK)?)
}

fn send(method: &str, path: &str, body: Option<Vec<u8>>, timeout: Duration) -> Result<u16> {
    Ok(open(method, path, "", body, timeout)?.status)
}

fn bytes(body: &impl Serialize) -> Result<Vec<u8>> {
    serde_json::to_vec(body).map_err(|e| Error::Unreachable(e.to_string()))
}

// ---- images

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Info {
    pub docker_root_dir: PathBuf,
}

pub fn info() -> Result<Info> {
    get("/info")
}

/// Asks the registry which digest a tag has now. Nothing is downloaded.
pub fn resolve(image: &str, tag: &str, login: &str) -> Result<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Distribution {
        descriptor: Descriptor,
    }
    #[derive(Deserialize)]
    struct Descriptor {
        digest: String,
    }
    let found: Distribution = json(open("GET", &format!("/distribution/{image}:{tag}/json"), &auth(login), None, Duration::from_secs(60))?)?;
    let digest = found.descriptor.digest;
    if check::digest(&digest) { Ok(digest) } else { Err(Error::Unreachable("the registry named no digest".into())) }
}

fn auth(login: &str) -> String {
    if login.is_empty() { String::new() } else { format!("X-Registry-Auth: {login}\r\n") }
}

/// By digest only, so no tag is left behind and the image can be removed by what we recorded.
/// Docker stops when we hang up. `room` is asked once a second: Docker reports that often, also while it unpacks.
/// Its containerd store keeps the part it has for 8 hours. A prune would remove that, but also break the pulls of others.
pub fn pull(image: &str, digest: &str, login: &str, deadline: Instant, room: impl Fn() -> std::result::Result<(), String>) -> Result<()> {
    #[derive(Deserialize)]
    struct Progress {
        error: Option<String>,
    }
    let silent = Duration::from_secs(120);
    let mut body = open("POST", &format!("/images/create?fromImage={image}&tag={digest}"), &auth(login), None, silent)?.body;
    let (mut line, mut looked) = (String::new(), Instant::now());
    loop {
        line.clear();
        if body.by_ref().take(1 << 20).read_line(&mut line)? == 0 {
            return Ok(());
        }
        if let Ok(Progress { error: Some(e) }) = serde_json::from_str(&line) {
            return Err(Error::Refused { status: 500, message: clean(&e) });
        }
        if Instant::now() > deadline {
            return Err(Error::Stopped("It took too long".into()));
        }
        if looked.elapsed() >= Duration::from_secs(1) {
            looked = Instant::now();
            room().map_err(Error::Stopped)?;
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub struct Image {
    pub config: Option<ImageConfig>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub struct ImageConfig {
    pub volumes: Option<BTreeMap<String, serde::de::IgnoredAny>>,
    pub env: Option<Vec<String>>,
    pub entrypoint: Option<Vec<String>>,
    pub cmd: Option<Vec<String>>,
}

/// What a stored image runs, for its logo on the page. None when Docker cannot say or the image does not tell.
pub fn runtime(image: &str, digest: &str) -> Option<String> {
    let config = self::image(image, digest).ok()?.config?;
    let command: Vec<String> = config.entrypoint.unwrap_or_default().into_iter().chain(config.cmd.unwrap_or_default()).collect();
    temuku_proto::deploy::runtime(&config.env.unwrap_or_default(), &command).map(str::to_string)
}

pub fn image(image: &str, digest: &str) -> Result<Image> {
    get(&format!("/images/{image}@{digest}/json"))
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Stored {
    pub id: String,
    #[serde(default)]
    pub repo_tags: Option<Vec<String>>,
    #[serde(default)]
    pub repo_digests: Option<Vec<String>>,
    #[serde(default)]
    pub size: u64,
}

/// Every image on the server, to look at only.
pub fn images() -> Result<Vec<Stored>> {
    get("/images/json")
}

pub fn remove_image(image: &str, digest: &str) -> Result<()> {
    send("DELETE", &format!("/images/{image}@{digest}"), None, Duration::from_secs(120)).map(drop)
}

impl Stored {
    /// Shown as `<none>`: no name points at it any more.
    pub fn untagged(&self) -> bool {
        self.repo_tags.iter().flatten().all(|t| t == "<none>:<none>")
    }
}

/// Without force, so Docker refuses an image that a container uses, also a stopped one.
pub fn remove_image_id(id: &str) -> Result<()> {
    send("DELETE", &format!("/images/{id}"), None, Duration::from_secs(120)).map(drop)
}

/// Build cache kept for this long without use stays.
pub const CACHE_DAYS: i64 = 7;

/// The bytes of build cache that `prune_cache` would remove: not in use, and last used (or made) before the cutoff.
pub fn old_cache(now: i64) -> Result<u64> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Record {
        #[serde(default)]
        size: u64,
        #[serde(default)]
        in_use: bool,
        last_used_at: Option<String>,
        created_at: Option<String>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Usage {
        build_cache: Option<Vec<Record>>,
    }
    let usage: Usage = get("/system/df?type=build-cache")?;
    let cutoff = now - CACHE_DAYS * 86_400;
    let old = |r: &Record| r.last_used_at.as_deref().or(r.created_at.as_deref()).and_then(unix).is_some_and(|t| t < cutoff);
    Ok(usage.build_cache.unwrap_or_default().iter().filter(|r| !r.in_use && old(r)).map(|r| r.size).sum())
}

/// `docker builder prune --filter until=168h`: build cache that is not in use and older than CACHE_DAYS. Returns the bytes freed.
pub fn prune_cache() -> Result<u64> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Pruned {
        #[serde(default)]
        space_reclaimed: u64,
    }
    let filters = format!("%7B%22until%22%3A%5B%22{}h%22%5D%7D", CACHE_DAYS * 24);
    let pruned: Pruned = json(open("POST", &format!("/build/prune?filters={filters}"), "", None, Duration::from_secs(600))?)?;
    Ok(pruned.space_reclaimed)
}

/// Seconds of a time as Docker writes it (2026-12-20T06:50:14.194Z), read as UTC. An offset is off by hours at most,
/// which does not matter for days.
pub fn unix(text: &str) -> Option<i64> {
    let n = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (y, m, d, hh, mm, ss) = (n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?);
    // Days from 1970-01-01, after Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    (y > 0).then_some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

// ---- containers

/// Everything we ever send to create a container. What is not here cannot be asked for.
#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Create {
    pub image: String,
    /// Empty: the CMD of the image.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub labels: BTreeMap<String, String>,
    pub stop_timeout: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<Healthcheck>,
    pub host_config: HostConfig,
    pub networking_config: Networking,
}

/// Run by Docker inside the container without a shell. Every second while it starts, then every 30 seconds.
#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Healthcheck {
    pub test: Vec<String>,
    pub interval: u64,
    pub timeout: u64,
    pub retries: u32,
    pub start_period: u64,
    pub start_interval: u64,
}

impl Healthcheck {
    pub fn of(args: &[String], start_secs: u32) -> Option<Self> {
        let s = |secs: u64| secs * 1_000_000_000;
        let test = ["CMD".to_string()].into_iter().chain(args.iter().cloned()).collect();
        (!args.is_empty()).then(|| Self { test, interval: s(30), timeout: s(5), retries: 3, start_period: s(start_secs.into()), start_interval: s(1) })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct HostConfig {
    pub network_mode: String,
    pub restart_policy: RestartPolicy,
    pub memory: u64,
    pub nano_cpus: u64,
    pub pids_limit: u32,
    pub cap_drop: [&'static str; 1],
    pub cap_add: [&'static str; 7],
    pub security_opt: [&'static str; 1],
    pub log_config: LogConfig,
    pub mounts: Vec<Mount>,
}

#[derive(Serialize, Clone, Copy)]
#[serde(rename_all = "PascalCase")]
pub struct RestartPolicy {
    pub name: &'static str,
    pub maximum_retry_count: u32,
}

impl RestartPolicy {
    pub const NO: Self = Self { name: "no", maximum_retry_count: 0 };
}

impl From<Restart> for RestartPolicy {
    fn from(r: Restart) -> Self {
        match r {
            Restart::Always => Self { name: "unless-stopped", maximum_retry_count: 0 },
            Restart::OnFailure { retries } => Self { name: "on-failure", maximum_retry_count: retries },
            Restart::Never => Self::NO,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct LogConfig {
    pub r#type: &'static str,
    pub config: LogLimits,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct LogLimits {
    pub max_size: &'static str,
    pub max_file: &'static str,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub struct Mount {
    /// "volume", or "bind" for a file that the deployer wrote.
    pub r#type: &'static str,
    pub source: String,
    pub target: String,
    pub read_only: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Networking {
    pub endpoints_config: BTreeMap<String, Endpoint>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Endpoint {
    pub aliases: Vec<String>,
    #[serde(rename = "IPAMConfig", skip_serializing_if = "Option::is_none")]
    pub ipam_config: Option<Fixed>,
    /// What leaves the server goes through the network with the highest.
    pub gw_priority: i32,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Fixed {
    #[serde(rename = "IPv4Address", default)]
    pub address: String,
}

impl Endpoint {
    pub fn own(aliases: Vec<String>) -> Self {
        Self { aliases, ipam_config: None, gw_priority: 0 }
    }

    /// On a network besides that of its own. Without the priority Docker sends what leaves the server through the network whose
    /// name comes first, which cuts the open connections of the proxy. A Docker before 28 does not know it.
    pub fn joined(aliases: &[String], address: Option<Ipv4Addr>) -> Self {
        Self { gw_priority: -1, ..Self::own(aliases.to_vec()) }.at(address)
    }

    pub fn at(self, address: Option<Ipv4Addr>) -> Self {
        Self { ipam_config: address.map(|a| Fixed { address: a.to_string() }), ..self }
    }
}

pub fn create(name: &str, container: &impl Serialize) -> Result<()> {
    send("POST", &format!("/containers/create?name={name}"), Some(bytes(container)?), QUICK).map(drop)
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct Container {
    pub restart_count: u32,
    pub state: State,
    pub network_settings: NetworkSettings,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct State {
    pub running: bool,
    pub restarting: bool,
    #[serde(default)]
    pub paused: bool,
    pub exit_code: i64,
    pub started_at: String,
    pub health: Option<Health>,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct Health {
    pub status: String,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct NetworkSettings {
    pub networks: Option<HashMap<String, Attached>>,
}

impl Container {
    /// On that network, once Docker gave it one.
    pub fn address(&self, network: &str) -> Option<String> {
        self.network_settings.networks.as_ref()?.get(network).map(|n| n.ip.clone()).filter(|ip| !ip.is_empty())
    }
}

#[derive(Deserialize, Clone)]
pub struct Attached {
    #[serde(rename = "IPAddress")]
    pub ip: String,
    #[serde(rename = "DNSNames")]
    pub names: Option<Vec<String>>,
    #[serde(rename = "Aliases", default)]
    pub aliases: Option<Vec<String>>,
    #[serde(rename = "IPAMConfig", default)]
    ipam_config: Option<Fixed>,
    #[serde(rename = "GwPriority", default)]
    pub gw_priority: i32,
}

impl Attached {
    /// The address that it asks for at every start.
    pub fn fixed(&self) -> Option<Ipv4Addr> {
        self.ipam_config.as_ref()?.address.parse().ok()
    }
}

/// None when it does not exist, which is certain.
pub fn inspect(name: &str) -> Result<Option<Container>> {
    match get(&format!("/containers/{name}/json")) {
        Ok(c) => Ok(Some(c)),
        Err(e) if e.missing() => Ok(None),
        Err(e) => Err(e),
    }
}

/// What a container of ours was made with: a scheduled job runs beside it with the same.
pub struct Setup {
    pub env: Vec<String>,
    pub memory: u64,
    pub nano_cpus: u64,
    pub mounts: Vec<Mount>,
}

impl Setup {
    /// What must not reach a log: the values of its env and the content of its files.
    pub fn secrets(&self) -> Vec<String> {
        let env = self.env.iter().filter_map(|e| Some(e.split_once('=')?.1.to_string()));
        env.chain(self.mounts.iter().filter(|m| m.r#type == "bind").filter_map(|m| std::fs::read_to_string(&m.source).ok())).collect()
    }
}

pub fn setup(id: &str) -> Result<Setup> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Seen {
        config: SeenConfig,
        host_config: SeenHost,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct SeenConfig {
        env: Option<Vec<String>>,
    }
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "PascalCase", default)]
    struct SeenHost {
        memory: u64,
        nano_cpus: u64,
        mounts: Option<Vec<SeenMount>>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct SeenMount {
        r#type: String,
        source: String,
        target: String,
        #[serde(default)]
        read_only: bool,
    }
    let seen: Seen = get(&format!("/containers/{id}/json"))?;
    // Only the two kinds that we make.
    let kind = |t: &str| match t {
        "volume" => Some("volume"),
        "bind" => Some("bind"),
        _ => None,
    };
    let mounts = seen.host_config.mounts.unwrap_or_default().into_iter();
    let mounts = mounts.filter_map(|m| Some(Mount { r#type: kind(&m.r#type)?, source: m.source, target: m.target, read_only: m.read_only }));
    Ok(Setup { env: seen.config.env.unwrap_or_default(), memory: seen.host_config.memory, nano_cpus: seen.host_config.nano_cpus, mounts: mounts.collect() })
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Listed {
    pub id: String,
    pub names: Option<Vec<String>>,
    pub labels: Option<HashMap<String, String>>,
    pub state: String,
    pub status: String,
    #[serde(rename = "ImageID", default)]
    pub image_id: String,
    #[serde(default)]
    pub network_settings: Option<NetworkSettings>,
    /// Unix seconds.
    #[serde(default)]
    pub created: i64,
    #[serde(default)]
    pub ports: Option<Vec<Port>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Port {
    /// On the server.
    pub public_port: Option<u16>,
}

impl Listed {
    pub fn label(&self, key: &str) -> Option<&str> {
        self.labels.as_ref()?.get(key).map(String::as_str)
    }
    /// Whether the server gives it one of these ports.
    pub fn publishes(&self, ports: &[u16]) -> bool {
        self.ports.iter().flatten().any(|p| p.public_port.is_some_and(|p| ports.contains(&p)))
    }
    pub fn made_by_us(&self) -> bool {
        self.label(MANAGED).is_some() && self.label(APP).is_some_and(|app| self.name().strip_prefix("temuku-").is_some_and(|n| n.strip_prefix(app).is_some_and(|n| n.starts_with('-'))))
    }
    pub fn name(&self) -> &str {
        self.names.iter().flatten().next().map_or("", |n| n.trim_start_matches('/'))
    }
    /// Also while it is stopped.
    pub fn on(&self, network: &str) -> bool {
        self.network_settings.as_ref().and_then(|s| s.networks.as_ref()).is_some_and(|n| n.contains_key(network))
    }
    /// On that network, while Docker knows one.
    pub fn address(&self, network: &str) -> Option<String> {
        let ip = &self.network_settings.as_ref()?.networks.as_ref()?.get(network)?.ip;
        (!ip.is_empty()).then(|| ip.clone())
    }
}

/// Every container on the server, to look at only.
pub fn list() -> Result<Vec<Listed>> {
    get("/containers/json?all=1")
}

/// The containers that we made. An image can carry our labels too, so the name has to fit as well.
pub fn ours() -> Result<Vec<Listed>> {
    // {"label":["temuku.managed=true"]}
    let all: Vec<Listed> = get("/containers/json?all=1&filters=%7B%22label%22%3A%5B%22temuku.managed%3Dtrue%22%5D%7D")?;
    Ok(all.into_iter().filter(Listed::made_by_us).collect())
}

pub fn find(app: &str, job: &str) -> Result<Option<Listed>> {
    Ok(ours()?.into_iter().find(|c| c.label(APP) == Some(app) && c.label(JOB) == Some(job)))
}

/// Docker changes the name in its DNS too, while the container runs.
pub fn rename(id: &str, name: &str) -> Result<()> {
    send("POST", &format!("/containers/{id}/rename?name={name}"), None, QUICK).map(drop)
}

pub fn start(name: &str) -> Result<()> {
    send("POST", &format!("/containers/{name}/start"), None, QUICK).map(drop)
}

/// SIGTERM, and SIGKILL after `secs`. The container keeps its data and can be started again.
pub fn stop(name: &str, secs: u32) -> Result<()> {
    send("POST", &format!("/containers/{name}/stop?t={secs}"), None, Duration::from_secs(secs as u64) + QUICK).map(drop)
}

pub fn restart(name: &str, secs: u32) -> Result<()> {
    send("POST", &format!("/containers/{name}/restart?t={secs}"), None, Duration::from_secs(secs as u64) + QUICK).map(drop)
}

pub fn set_restart(name: &str, policy: RestartPolicy) -> Result<()> {
    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct Update {
        restart_policy: RestartPolicy,
    }
    send("POST", &format!("/containers/{name}/update"), Some(bytes(&Update { restart_policy: policy })?), QUICK).map(drop)
}

/// Waits until the container ends, at most `limit`, and returns its exit code.
pub fn wait(name: &str, limit: Duration) -> Result<i64> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Ended {
        status_code: i64,
    }
    json::<Ended>(open("POST", &format!("/containers/{name}/wait"), "", None, limit)?).map(|e| e.status_code)
}

/// With the unnamed volumes of the container, never a named one. Fine when it is already gone.
pub fn remove(name: &str) -> Result<()> {
    match send("DELETE", &format!("/containers/{name}?force=1&v=1"), None, Duration::from_secs(60)) {
        Err(e) if e.missing() => Ok(()),
        other => other.map(drop),
    }
}

/// Makes an exec of `cmd` in the running container `name`, without a shell, and returns its id. `env` is given to the
/// command only.
fn new_exec(name: &str, cmd: &[String], env: &[String], stdin: bool, output: bool) -> Result<String> {
    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct New<'a> {
        cmd: &'a [String],
        env: &'a [String],
        attach_stdin: bool,
        attach_stdout: bool,
        attach_stderr: bool,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Made {
        id: String,
    }
    let new = New { cmd, env, attach_stdin: stdin, attach_stdout: output, attach_stderr: output };
    let made: Made = json(open("POST", &format!("/containers/{name}/exec"), "", Some(bytes(&new)?), QUICK)?)?;
    // An id of Docker, not of the hub, but it goes into a path.
    if !made.id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(Error::Unreachable("an exec id that cannot be used".into()));
    }
    Ok(made.id)
}

/// Waits at most `limit` for the end of an exec and returns its exit code.
fn exit_code(id: &str, limit: Duration) -> Result<i64> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Seen {
        running: bool,
        exit_code: Option<i64>,
    }
    let until = Instant::now() + limit;
    loop {
        let seen: Seen = get(&format!("/exec/{id}/json"))?;
        if !seen.running {
            return Ok(seen.exit_code.unwrap_or(-1));
        }
        if Instant::now() >= until {
            return Err(Error::Stopped(format!("it did not end within {} seconds", limit.as_secs())));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Docker takes stdin and gives output only on a connection that it upgrades.
const UPGRADE: &str = "Connection: Upgrade\r\nUpgrade: tcp\r\n";

/// Runs a command in a running container without a shell and waits at most `limit` for its exit code. Its output stays
/// in the container: it could hold a secret. `env` is given to the command only, `input` is its stdin.
pub fn exec(name: &str, cmd: &[String], env: &[String], input: Option<&[u8]>, limit: Duration) -> Result<i64> {
    let id = new_exec(name, cmd, env, input.is_some(), false)?;
    let start = format!("/exec/{id}/start");
    match input {
        // Closing our side is the end of the input.
        Some(input) => {
            let mut answer = open("POST", &start, UPGRADE, Some(br#"{"Detach":false,"Tty":false}"#.to_vec()), limit)?;
            let s = answer.body.get_mut();
            s.write_all(input)?;
            s.shutdown(std::net::Shutdown::Write)?;
            // Nothing is attached but stdin, so this only waits until Docker lets go.
            std::io::copy(&mut answer.body.take(64 * 1024), &mut std::io::sink())?;
        }
        None => send("POST", &start, Some(br#"{"Detach":true}"#.to_vec()), QUICK).map(drop)?,
    }
    exit_code(&id, limit)
}

/// The stdout of a command in a running container, as it comes, for a dump that never sits in memory or on a disk.
/// Dropping it closes the connection, which ends a command that still writes.
pub struct Output {
    id: String,
    frames: Frames<UnixStream>,
}

impl Read for Output {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.frames.read(buf)
    }
}

/// Its stdin, when it was made with one.
impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.frames.from.get_mut().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Output {
    /// Once stdout ended: the exit code, and the start of stderr for the reason of a failure.
    pub fn end(self) -> Result<(i64, String)> {
        let said = clean(&String::from_utf8_lossy(self.frames.stderr.as_deref().unwrap_or_default()));
        Ok((exit_code(&self.id, QUICK)?, said))
    }

    /// Closes its stdin and waits at most `limit` for the command to end, its stdout thrown away.
    pub fn close(mut self, limit: Duration) -> Result<(i64, String)> {
        let s = self.frames.from.get_ref();
        s.shutdown(std::net::Shutdown::Write)?;
        s.set_read_timeout(Some(limit))?;
        std::io::copy(&mut self, &mut std::io::sink())?;
        self.end()
    }
}

/// Runs a command in a running container without a shell and streams its stdout, and with `stdin` what is written to it.
/// A stream that is silent for `silence` ends with an error.
pub fn exec_output(name: &str, cmd: &[String], stdin: bool, silence: Duration) -> Result<Output> {
    let id = new_exec(name, cmd, &[], stdin, true)?;
    let answer = open("POST", &format!("/exec/{id}/start"), UPGRADE, Some(br#"{"Detach":false,"Tty":false}"#.to_vec()), silence)?;
    Ok(Output { id, frames: Frames { from: answer.body, left: 0, kind: 1, stderr: Some(Vec::new()) } })
}

// ---- networks

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Net {
    pub name: String,
    driver: String,
    labels: Option<BTreeMap<String, String>>,
    #[serde(rename = "IPAM", default)]
    ipam: Option<Ipam>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Ipam {
    config: Option<Vec<Pool>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Pool {
    #[serde(default)]
    subnet: String,
    #[serde(rename = "IPRange", default)]
    range: String,
    #[serde(default)]
    gateway: String,
}

impl Net {
    pub fn ours(&self) -> bool {
        self.driver == "bridge" && self.labels.as_ref().is_some_and(|l| l.get(MANAGED).is_some_and(|v| v == "true"))
    }

    /// Its first address, the length of its prefix and what Docker says about it.
    fn pool(&self) -> Option<(u32, u32, &Pool)> {
        self.ipam.as_ref()?.config.iter().flatten().find_map(|p| {
            let (first, prefix) = p.subnet.split_once('/')?;
            Some((first.parse::<Ipv4Addr>().ok()?.into(), prefix.parse().ok().filter(|p| (8..=30).contains(p))?, p))
        })
    }

    fn hosts(&self, from: u32, to: u32) -> impl Iterator<Item = Ipv4Addr> {
        let gateway = self.pool().and_then(|(.., p)| p.gateway.parse().ok());
        (from..to).map(Ipv4Addr::from).filter(move |a| Some(*a) != gateway)
    }

    /// The half that Docker does not hand out by itself, on a network that `network` made. Only there it takes a fixed one.
    pub fn reserved(&self) -> Option<impl Iterator<Item = Ipv4Addr>> {
        let (first, prefix, _) = self.pool().filter(|(.., p)| self.ours() && !p.range.is_empty())?;
        Some(self.hosts(first + 1, first + (1 << (31 - prefix))))
    }

    /// Those that Docker would hand out before this one. None for an address that it never hands out.
    pub fn below(&self, address: Ipv4Addr) -> impl Iterator<Item = Ipv4Addr> {
        let to = u32::from(address);
        let from = self.pool().map(|(first, _, p)| p.range.split('/').next().and_then(|r| r.parse::<Ipv4Addr>().ok()).map_or(first + 1, u32::from));
        self.hosts(from.unwrap_or(to), to)
    }
}

/// Makes sure the network exists and is one that we made: on another one could be anybody.
pub fn network(name: &str) -> Result<()> {
    let found = |name: &str| get::<Net>(&format!("/networks/{name}"));
    let create = |ipam: serde_json::Value| {
        let wanted = serde_json::json!({ "Name": name, "Driver": "bridge", "Labels": { MANAGED: "true" }, "IPAM": ipam });
        send("POST", "/networks/create", Some(bytes(&wanted)?), QUICK).map(drop)
    };
    match found(name) {
        Err(e) if e.missing() => {}
        Ok(net) if !net.ours() => return Err(Error::Refused { status: 409, message: format!("the network {name} exists and was not made by Temuku") }),
        net => return net.map(drop),
    }
    // Docker takes a fixed address only where the range was asked for. So it chooses one, and gets that one back as our wish.
    for _ in 0..3 {
        create(serde_json::json!({}))?;
        let net = found(name)?;
        let Some((first, prefix, pool)) = net.pool().filter(|(_, prefix, _)| *prefix <= 28) else { return Ok(()) };
        let range = format!("{}/{}", Ipv4Addr::from(first + (1 << (31 - prefix))), prefix + 1);
        remove_network(name)?;
        match create(serde_json::json!({ "Config": [{ "Subnet": pool.subnet, "Gateway": pool.gateway, "IPRange": range }] })) {
            // Somebody else got the range in between.
            Err(e) if e.to_string().contains("overlap") => {}
            other => return other,
        }
    }
    create(serde_json::json!({}))
}

/// Every network on the server.
pub fn networks() -> Result<Vec<Net>> {
    get("/networks")
}

/// Also while the container runs, which notices nothing. Fine when it is on the network already, or when one of the two is
/// gone by now.
pub fn connect(network: &str, container: &str, endpoint: &Endpoint) -> Result<()> {
    let body = bytes(&serde_json::json!({ "Container": container, "EndpointConfig": endpoint }))?;
    match send("POST", &format!("/networks/{network}/connect"), Some(body), QUICK) {
        Err(e) if gone(&e) || e.to_string().contains("already exists in network") => Ok(()),
        other => other.map(drop),
    }
}

/// Somebody else has the fixed address.
pub fn in_use(e: &Error) -> bool {
    e.to_string().contains("ddress already in use")
}

/// The network or the container, or it is on its way out.
fn gone(e: &Error) -> bool {
    e.missing() || e.to_string().contains("marked for removal")
}

pub fn disconnect(network: &str, container: &str) -> Result<()> {
    match send("POST", &format!("/networks/{network}/disconnect"), Some(bytes(&BTreeMap::from([("Container", container)]))?), QUICK) {
        Err(e) if gone(&e) => Ok(()),
        other => other.map(drop),
    }
}

/// Docker refuses while a running container is on it.
pub fn remove_network(name: &str) -> Result<()> {
    match send("DELETE", &format!("/networks/{name}"), None, QUICK) {
        Err(e) if e.missing() => Ok(()),
        other => other.map(drop),
    }
}

// ---- volumes

/// Makes sure the volume exists and is one that we made: another one could hide a folder of the server.
pub fn volume(name: &str, app: &str) -> Result<()> {
    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Volume {
        name: String,
        driver: String,
        labels: Option<BTreeMap<String, String>>,
        #[serde(skip_serializing)]
        options: Option<BTreeMap<String, String>>,
    }
    let labels = BTreeMap::from([(APP.into(), app.into()), (MANAGED.into(), "true".into())]);
    let wanted = Volume { name: name.into(), driver: "local".into(), labels: Some(labels), options: None };
    let found: Volume = match get(&format!("/volumes/{name}")) {
        Err(e) if e.missing() => json(open("POST", "/volumes/create", "", Some(bytes(&wanted)?), QUICK)?)?,
        found => found?,
    };
    if found.labels == wanted.labels && found.driver == "local" && found.options.is_none_or(|o| o.is_empty()) {
        Ok(())
    } else {
        Err(Error::Refused { status: 409, message: format!("the volume {name} exists and was not made by Temuku") })
    }
}

/// Deletes the volumes of an app that we made, with all their data. Only asked for a database that Temuku runs.
pub fn remove_volumes(app: &str) -> Result<usize> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Listed {
        volumes: Option<Vec<Found>>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Found {
        name: String,
        driver: String,
        labels: Option<BTreeMap<String, String>>,
        options: Option<BTreeMap<String, String>>,
    }
    // {"label":["temuku.app=APP"]}; the name passed `check`.
    let found: Listed = get(&format!("/volumes?filters=%7B%22label%22%3A%5B%22temuku.app%3D{app}%22%5D%7D"))?;
    let wanted = BTreeMap::from([(APP.to_string(), app.to_string()), (MANAGED.to_string(), "true".to_string())]);
    // As `volume` checks it: one with other labels or options could hide a folder of the server.
    let ours = found.volumes.unwrap_or_default().into_iter().filter(|v| {
        v.name.strip_prefix(&format!("temuku-{app}-")).is_some_and(|n| check::name(n.split_once(BEFORE).map_or(n, |(name, _)| name))) && v.labels.as_ref() == Some(&wanted) && v.driver == "local" && v.options.as_ref().is_none_or(|o| o.is_empty())
    });
    let mut removed = 0;
    for v in ours {
        match send("DELETE", &format!("/volumes/{}", v.name), None, Duration::from_secs(60)) {
            Err(e) if e.missing() => {}
            other => other.map(drop)?,
        }
        removed += 1;
    }
    Ok(removed)
}

/// In the name of a volume that keeps what a restore replaced: `temuku-APP-data-before-20261230031500`.
pub const BEFORE: &str = "-before-";

pub fn remove_volume(name: &str) -> Result<()> {
    match send("DELETE", &format!("/volumes/{name}"), None, Duration::from_secs(60)) {
        Err(e) if e.missing() => Ok(()),
        other => other.map(drop),
    }
}

/// Freezes every process of a container where it is, and lets them go on.
pub fn pause(id: &str) -> Result<()> {
    send("POST", &format!("/containers/{id}/pause"), None, QUICK).map(drop)
}

pub fn unpause(id: &str) -> Result<()> {
    send("POST", &format!("/containers/{id}/unpause"), None, QUICK).map(drop)
}

/// A folder of a container as a tar with owners and modes, also of one that was never started. Docker ends it like a whole
/// one when it breaks off, so the reader has to look for the end of the tar. Docker locks the container meanwhile.
pub fn pack(id: &str, path: &str, silence: Duration) -> Result<impl Read> {
    Ok(open("GET", &format!("/containers/{id}/archive?path={path}"), "", None, silence)?.body)
}

/// Unpacks the tar that `write` gives into a folder of a container, with its owners and modes. Docker does that shut into
/// the files of the container. When `write` fails the tar never ends, so Docker refuses it, and the error is that of `write`.
pub fn unpack(id: &str, path: &str, limit: Duration, write: impl FnOnce(&mut dyn Write) -> std::io::Result<()>) -> Result<()> {
    let mut s = dial()?;
    s.set_read_timeout(Some(limit))?;
    s.set_write_timeout(Some(limit))?;
    write!(s, "PUT /v1.44/containers/{id}/archive?path={path} HTTP/1.1\r\nHost: docker\r\nContent-Type: application/x-tar\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")?;
    let mut to = std::io::BufWriter::with_capacity(64 << 10, Chunks { to: &s, broke: false });
    let written = write(&mut to).and_then(|()| to.flush());
    // Docker may refuse it before it took all of it, and then its answer says why.
    let refused = to.get_ref().broke;
    // Without what is left in the buffer: that would be another chunk.
    drop(to.into_parts());
    match written {
        Err(e) if !refused => return Err(Error::Stopped(e.to_string())),
        Err(_) => {}
        Ok(()) => s.write_all(b"0\r\n\r\n")?,
    }
    answered(s).map(drop)
}

/// A body whose length nobody knows yet, in pieces.
struct Chunks<'a> {
    to: &'a UnixStream,
    broke: bool,
}

impl Write for Chunks<'_> {
    /// Never empty from a BufWriter: that would be the end of the body.
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let sent = write!(self.to, "{:x}\r\n", buf.len()).and_then(|()| self.to.write_all(buf)).and_then(|()| self.to.write_all(b"\r\n"));
        self.broke |= sent.is_err();
        sent.map(|()| buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// ---- logs

/// The stream, and a handle that ends it from another thread.
pub fn logs(name: &str, tail: u32, follow: bool) -> Result<(impl Read, UnixStream)> {
    let answer = open("GET", &format!("/containers/{name}/logs?stdout=1&stderr=1&follow={}&tail={tail}", follow as u8), "", None, QUICK)?;
    let handle = answer.body.get_ref().try_clone()?;
    if follow {
        // A quiet app is not an error.
        handle.set_read_timeout(None)?;
    }
    Ok((Frames { from: answer.body, left: 0, kind: 1, stderr: None }, handle))
}

/// What a container wrote from a moment on, in Unix nanoseconds, and what it writes from now on, as Docker sends it: with
/// its headers, and its time before each piece. Returns what came with the answer already, and the rest without waiting.
pub fn follow(id: &str, from: i64) -> Result<(Vec<u8>, UnixStream)> {
    let path = format!("/containers/{id}/logs?stdout=1&stderr=1&follow=1&timestamps=1&since={}.{:09}", from / 1_000_000_000, from % 1_000_000_000);
    let body = open("GET", &path, "", None, QUICK)?.body;
    let early = body.buffer().to_vec();
    let stream = body.into_inner();
    stream.set_nonblocking(true)?;
    Ok((early, stream))
}

/// Takes out the 8 byte headers that Docker puts between the pieces of stdout and stderr.
struct Frames<R> {
    from: BufReader<R>,
    left: usize,
    /// Of the current piece: 1 stdout, 2 stderr.
    kind: u8,
    /// When set, stderr goes here, its first 1 KB, instead of into the output.
    stderr: Option<Vec<u8>>,
}

impl<R: Read> Read for Frames<R> {
    /// Waits for the first piece only, then adds what is already here: an app can write thousands of short lines.
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut done = 0;
        while done < buf.len() {
            if self.left == 0 {
                if done > 0 && self.from.buffer().len() < 8 {
                    break;
                }
                let mut header = [0; 8];
                match self.from.read_exact(&mut header) {
                    Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
                    other => other?,
                }
                (self.kind, self.left) = (header[0], u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize);
                continue;
            }
            if done > 0 && self.from.buffer().is_empty() {
                break;
            }
            if let (2, Some(kept)) = (self.kind, self.stderr.as_mut()) {
                let mut piece = [0; 512];
                let n = self.from.read(&mut piece[..self.left.min(512)])?;
                if n == 0 {
                    break;
                }
                self.left -= n;
                kept.extend_from_slice(&piece[..n.min(1024usize.saturating_sub(kept.len()))]);
                continue;
            }
            let max = (buf.len() - done).min(self.left);
            let n = self.from.read(&mut buf[done..done + max])?;
            if n == 0 {
                break;
            }
            self.left -= n;
            done += n;
        }
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_label_of_an_image_is_not_enough() {
        let made = |name: &str, app: &str| serde_json::from_value::<Listed>(serde_json::json!({ "Id": "x", "Names": [format!("/{name}")], "State": "running", "Status": "Up", "Labels": { MANAGED: "true", APP: app } })).unwrap().made_by_us();
        assert!(made("temuku-p-shop-12", "p-shop") && made("temuku-p-shop-live", "p-shop"));
        assert!(!made("web-1", "p-shop") && !made("temuku-p-shop", "p-shop") && !made("temuku-blog-1", "p-shop") && !made("xtemuku-p-shop-1", "p-shop"));
    }

    #[test]
    fn log_frames_are_joined() {
        let mut raw = Vec::new();
        for part in ["hel", "", "lo\nwor", "ld\n"] {
            raw.extend([1, 0, 0, 0]);
            raw.extend((part.len() as u32).to_be_bytes());
            raw.extend(part.as_bytes());
        }
        let mut all = Frames { from: BufReader::new(&raw[..]), left: 0, kind: 1, stderr: None };
        let mut buf = [0; 64];
        assert_eq!(all.read(&mut buf).unwrap(), 12, "one read takes every piece that is here");
        assert_eq!(&buf[..12], b"hello\nworld\n");
        let mut text = String::new();
        Frames { from: BufReader::with_capacity(9, &raw[..]), left: 0, kind: 1, stderr: None }.read_to_string(&mut text).unwrap();
        assert_eq!(text, "hello\nworld\n");
    }

    #[test]
    fn stderr_can_be_kept_apart() {
        let mut raw = Vec::new();
        for (kind, part) in [(1, "dump "), (2, "pg_dump: warning\n"), (1, "data"), (2, &"e".repeat(2000))] {
            raw.extend([kind, 0, 0, 0]);
            raw.extend((part.len() as u32).to_be_bytes());
            raw.extend(part.as_bytes());
        }
        let mut split = Frames { from: BufReader::with_capacity(7, &raw[..]), left: 0, kind: 1, stderr: Some(vec![]) };
        let mut out = String::new();
        split.read_to_string(&mut out).unwrap();
        let kept = split.stderr.unwrap();
        assert_eq!((out.as_str(), kept.len()), ("dump data", 1024));
        assert!(kept.starts_with(b"pg_dump: warning\neee"));
    }

    #[test]
    fn messages_stay_short_and_on_one_line() {
        assert_eq!(clean("a\nb\r\n"), "a b");
        assert_eq!(clean(&"x".repeat(5000)).len(), 300);
    }
}
