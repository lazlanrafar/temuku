//! The hub: takes reports from agents, keeps history, serves the web app and sends alerts.
mod alerts;
mod api;
mod apps;
mod audit;
mod auth;
mod backup_runs;
mod backups;
mod bucket;
mod cloudflare;
mod connections;
mod cron;
mod db;
mod deploy;
mod deploy_api;
mod deployer;
mod domains;
mod disk;
mod github_app;
mod health;
mod hub_backup;
mod listen;
mod live;
mod log_history;
mod managed;
mod mcp;
mod monitor;
mod notify;
mod oauth;
mod passkey;
mod project_file;
mod projects;
mod projects_api;
mod proposals;
mod redact;
mod references;
mod tenants;
mod traffic;
#[cfg(test)]
mod tests;
mod users;
mod vault;

use api::ApiError;
use rusqlite::Connection;
use std::{
    collections::HashMap,
    env,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    process::ExitCode,
    sync::{Arc, Mutex, MutexGuard},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{broadcast, oneshot, watch, Semaphore};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct Config {
    pub listen: SocketAddr,
    pub data_dir: PathBuf,
    /// Scheme and host without a trailing slash; empty when not set.
    pub public_url: String,
    pub agent_dir: Option<PathBuf>,
    /// The key of the encrypted columns. `temuku.key` in the data folder when not set.
    pub key_file: Option<PathBuf>,
    /// A reverse proxy stands in front, so its X-Forwarded-For tells who asks.
    pub behind_proxy: bool,
}

pub struct App {
    pub config: Config,
    // shortcut: one connection for everything, add a reader pool when history queries hold up reports.
    db: Mutex<Connection>,
    pub events: broadcast::Sender<live::Event>,
    /// Open event streams.
    pub viewers: watch::Sender<usize>,
    /// The user and the session of each open event stream.
    pub streams: Mutex<Vec<(String, [u8; 32])>>,
    /// Open event streams per server whose page asks for the whole report.
    pub chosen: Mutex<HashMap<String, usize>>,
    /// The live connection of each server. Dropping the sender ends it.
    pub agents: Mutex<HashMap<String, oneshot::Sender<()>>>,
    pub deployers: Mutex<HashMap<String, deployer::Link>>,
    /// Says that a deploy ended, so that those who wait for one look again.
    pub deployed: watch::Sender<()>,
    pub stopping: watch::Sender<bool>,
    /// Says that a session ended or that somebody may see other servers now, so event streams look again.
    pub access: watch::Sender<()>,
    pub limiter: Mutex<auth::Limiter>,
    /// Open requests of AI agents, by connection.
    pub calls: Mutex<HashMap<String, connections::Calls>>,
    pub codes: Mutex<oauth::Codes>,
    pub token_requests: Mutex<oauth::Requests>,
    /// One password check at a time for browsers that logged in before, links and open sessions, and one for everybody
    /// else, so that strangers never hold up people who use this hub. argon2 takes 19 MB for each.
    pub hashing: Semaphore,
    pub hashing_strangers: Semaphore,
    /// When somebody last asked for a look at the domains of an app.
    pub domain_checks: Mutex<HashMap<String, i64>>,
    pub downloads: Arc<Semaphore>,
    pub started: i64,
    pub telegram_api: String,
    /// `backups::check_github`; the tests put in their own, so that they never call GitHub.
    pub check_repository: fn(&str, &str) -> Result<(), ApiError>,
    /// `backups::call_github`; the tests put in a GitHub of their own.
    pub github: backups::GitHub,
    /// `backups::upload_github`, as above.
    pub upload: backups::Upload,
    /// `bucket::put`, as above.
    pub bucket: bucket::Put,
    /// `cloudflare::call`; the tests put in a Cloudflare of their own.
    pub cloudflare: cloudflare::Cloudflare,
    /// The GitHub Apps for the backups that admins started to make.
    pub github_states: Mutex<github_app::States>,
    pub passkeys: passkey::Challenges,
    /// The time the tests set; 0 is the real one.
    #[cfg(test)]
    pub clock: std::sync::atomic::AtomicI64,
}

pub type Shared = Arc<App>;

impl App {
    pub fn new(config: Config, started: i64) -> Result<Shared, Box<dyn std::error::Error>> {
        Ok(Arc::new(App {
            db: Mutex::new(db::open(&config.data_dir)?),
            config,
            events: broadcast::channel(256).0,
            viewers: watch::channel(0).0,
            streams: Mutex::default(),
            chosen: Mutex::default(),
            agents: Mutex::default(),
            deployers: Mutex::default(),
            deployed: watch::channel(()).0,
            stopping: watch::channel(false).0,
            access: watch::channel(()).0,
            limiter: Mutex::default(),
            calls: Mutex::default(),
            codes: Mutex::default(),
            token_requests: Mutex::default(),
            hashing: Semaphore::new(1),
            hashing_strangers: Semaphore::new(1),
            domain_checks: Mutex::default(),
            downloads: Arc::new(Semaphore::new(api::DOWNLOADS)),
            started,
            telegram_api: "https://api.telegram.org".into(),
            check_repository: backups::check_github,
            github: Box::new(backups::call_github),
            upload: Box::new(backups::upload_github),
            bucket: Box::new(bucket::put),
            cloudflare: Box::new(cloudflare::call),
            github_states: Mutex::default(),
            passkeys: Default::default(),
            #[cfg(test)]
            clock: Default::default(),
        }))
    }

    pub fn now(&self) -> i64 {
        #[cfg(test)]
        if let t @ 1.. = self.clock.load(std::sync::atomic::Ordering::Relaxed) {
            return t;
        }
        now()
    }

    pub fn conn(&self) -> MutexGuard<'_, Connection> {
        lock(&self.db)
    }

    /// Runs database or other slow work off the async threads.
    pub async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&App) -> Result<T, ApiError> + Send + 'static,
    ) -> Result<T, ApiError> {
        let app = self.clone();
        tokio::task::spawn_blocking(move || f(&app)).await.map_err(|e| ApiError::internal("blocking task", e))?
    }

    pub fn publish(&self, summary: &monitor::Summary) {
        if let (Ok(id), Ok(json)) = (summary.id.parse(), serde_json::to_string(summary)) {
            // An error only means that no browser is listening.
            let _ = self.events.send(live::Event::Server { id, json: json.into() });
        }
    }

    /// Call it after the change is committed.
    pub fn access_changed(&self) {
        self.access.send_replace(());
    }

    pub fn public_url(&self) -> Result<&str, ApiError> {
        Some(self.config.public_url.as_str()).filter(|url| !url.is_empty()).ok_or_else(|| {
            ApiError::conflict("public_url_missing", "Set TEMUKU_PUBLIC_URL on the hub, for example https://temuku.example.com, and restart it.")
        })
    }
}

/// Only in tests can a panic leave the lock behind: a release ends as a whole and is started again, because a hub
/// whose thread for alerts died would look healthy.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// The URL ends up in a shell command, so only plain scheme, host and port are allowed.
fn public_url(value: &str) -> Result<String, String> {
    let mut url = value.trim().trim_end_matches('/').to_ascii_lowercase();
    // Browsers and clients leave the usual port out, and compare the address as text.
    let usual = if url.starts_with("https://") { ":443" } else { ":80" };
    url.truncate(url.strip_suffix(usual).map_or(url.len(), str::len));
    let host = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"));
    match host {
        _ if url.is_empty() => Ok(url),
        Some(h) if !h.is_empty() && h.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b)) => Ok(url),
        _ => Err("TEMUKU_PUBLIC_URL must look like https://temuku.example.com, without a path".into()),
    }
}

/// The hub speaks no TLS, so an https address means a proxy.
fn behind_proxy(value: Option<&str>, public_url: &str) -> Result<bool, String> {
    match value {
        None => Ok(public_url.starts_with("https://")),
        Some("1") => Ok(true),
        Some("0") => Ok(false),
        Some(_) => Err("TEMUKU_BEHIND_PROXY must be 1 when a reverse proxy stands in front of the hub, or 0 when none does".into()),
    }
}

fn config() -> Result<Config, String> {
    let var = |name: &str| env::var(name).ok().filter(|v| !v.is_empty());
    let public_url = public_url(&var("TEMUKU_PUBLIC_URL").unwrap_or_default())?;
    Ok(Config {
        behind_proxy: behind_proxy(var("TEMUKU_BEHIND_PROXY").as_deref(), &public_url)?,
        listen: var("TEMUKU_LISTEN")
            .unwrap_or_else(|| "0.0.0.0:8090".into())
            .parse()
            .map_err(|_| "TEMUKU_LISTEN must look like 0.0.0.0:8090")?,
        data_dir: var("TEMUKU_DATA_DIR").unwrap_or_else(|| "./data".into()).into(),
        public_url,
        agent_dir: var("TEMUKU_AGENT_DIR").map(Into::into),
        key_file: var("TEMUKU_KEY_FILE").map(Into::into),
    })
}

fn main() -> ExitCode {
    let arg = env::args().nth(1);
    let result = match arg.as_deref() {
        None => serve(),
        Some("--version" | "-V") => {
            println!("temuku-hub {VERSION}");
            Ok(())
        }
        Some("healthcheck") => healthcheck(),
        Some("reset-password") => reset_password(),
        Some("rotate-key") => rotate_key(),
        Some(_) => Err("usage: temuku-hub [healthcheck | reset-password [USERNAME] | rotate-key | --version]".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("temuku-hub: {e}");
            ExitCode::FAILURE
        }
    }
}

fn healthcheck() -> Result<(), Box<dyn std::error::Error>> {
    let mut addr = config()?.listen;
    if addr.ip().is_unspecified() {
        addr.set_ip(if addr.is_ipv4() { Ipv4Addr::LOCALHOST.into() } else { Ipv6Addr::LOCALHOST.into() });
    }
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(3))).proxy(None).build().into();
    agent.get(format!("http://{addr}/healthz")).call()?;
    Ok(())
}

fn reset_password() -> Result<(), Box<dyn std::error::Error>> {
    let mut conn = db::open(&config()?.data_dir)?;
    eprintln!("Type the new password (at least {} characters) and press Enter:", auth::MIN_PASSWORD);
    let mut password = String::new();
    std::io::stdin().read_line(&mut password)?;
    let username = auth::reset_password(&mut conn, env::args().nth(2).as_deref(), password.trim_end_matches(['\r', '\n'])).map_err(|e| e.message)?;
    eprintln!("The password of \"{username}\" is changed, two-factor login is off, every session of this user is logged out and their AI agents are disconnected.");
    Ok(())
}

fn rotate_key() -> Result<(), Box<dyn std::error::Error>> {
    let config = config()?;
    let count = vault::rotate(&config, &mut db::open(&config.data_dir)?, now()).map_err(|e| e.message)?;
    eprintln!("Every stored value ({count}) is sealed with a new key, and the old key is gone. The hub goes on with the new one. Backups of the hub from before hold their own old key.");
    Ok(())
}

fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let app = App::new(config()?, now())?;
    if app.conn().query_row("SELECT count(*) FROM users", [], |r| r.get::<_, i64>(0))? == 0 {
        let code = auth::setup_code(&app.config.data_dir)?;
        let file = app.config.data_dir.join(auth::SETUP_CODE_FILE);
        eprintln!("No user yet. Setup code for the first account: {code} (also in {}). Open Temuku now and create your account with it.", file.display());
    }
    if app.config.public_url.is_empty() {
        eprintln!("TEMUKU_PUBLIC_URL is not set: servers cannot be added until it is.");
    }
    if let Err(e) = vault::check(&app).and_then(|()| notify::seal_settings(&app)).and_then(|()| auth::seal_totp(&app)) {
        eprintln!("{}", e.message);
    }
    spawn_background(&app)?;
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).max_blocking_threads(16).enable_all().build()?.block_on(async {
        let listener = tokio::net::TcpListener::bind(app.config.listen).await?;
        tokio::spawn(backup_runs::schedule(app.clone()));
        tokio::spawn(hub_backup::schedule(app.clone()));
        println!("temuku-hub {VERSION} listens on {}", listener.local_addr()?);
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let shutdown = async {
            tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
            // Ends the event streams too. A connection that is still busy after 5 seconds is cut.
            app.stopping.send_replace(true);
            tokio::time::sleep(Duration::from_secs(5)).await;
        };
        tokio::select! { () = listen::serve(listener, app.clone(), listen::CONNECTIONS, listen::FIRST) => {}, () = shutdown => {} }
        std::io::Result::Ok(())
    })?;
    Ok(())
}

/// Plain threads: all do blocking work, and neither a slow Telegram nor a slow webhook may delay anything else.
fn spawn_background(app: &Shared) -> std::io::Result<()> {
    const TICK: Duration = Duration::from_secs(5);
    let log = |what: &str, r: Result<(), ApiError>| {
        if let Err(e) = r {
            eprintln!("{what}: {}", e.message);
        }
    };
    let ticker = app.clone();
    thread::Builder::new().name("ticker".into()).spawn(move || {
        let mut maintained = 0;
        loop {
            log("health", health::tick(&ticker, now()));
            log("alerts", alerts::tick(&ticker, now()));
            log("deploys", deploy::tick(&ticker, now()));
            log("proposals", proposals::settle(&ticker, &ticker.conn()));
            if (now() - maintained).abs() >= 600 {
                maintained = now();
                log("rollup", db::maintain(&ticker.db, now()).map_err(Into::into));
            }
            thread::sleep(TICK);
        }
    })?;
    for channel in ["telegram", "webhook"] {
        let sender = app.clone();
        thread::Builder::new().name(channel.into()).spawn(move || loop {
            log(channel, notify::drain_outbox(&sender, channel, now()));
            thread::sleep(TICK);
        })?;
    }
    let sender = app.clone();
    thread::Builder::new().name("ping".into()).spawn(move || {
        let mut pinged = 0;
        loop {
            if (now() - pinged).abs() >= 60 {
                pinged = now();
                log("ping", notify::ping(&sender));
            }
            thread::sleep(TICK);
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod setting_tests {
    /// Clients compare the issuer letter by letter with the address they asked.
    #[test]
    fn the_usual_port_is_not_part_of_the_address() {
        for (given, kept) in [
            ("https://a.test:443/", "https://a.test"),
            ("http://a.test:80", "http://a.test"),
            ("https://a.test:80", "https://a.test:80"),
            ("http://localhost:443", "http://localhost:443"),
            ("https://a.test:4443", "https://a.test:4443"),
            ("", ""),
        ] {
            assert_eq!(super::public_url(given).unwrap(), kept);
        }
    }

    #[test]
    fn an_https_address_means_a_proxy_unless_it_is_said() {
        let is = |value, url| super::behind_proxy(value, url);
        assert_eq!((is(None, "https://a.test"), is(None, "http://a.test"), is(None, "")), (Ok(true), Ok(false), Ok(false)));
        assert_eq!((is(Some("0"), "https://a.test"), is(Some("1"), "")), (Ok(false), Ok(true)));
        assert!(is(Some("yes"), "").is_err());
    }
}
