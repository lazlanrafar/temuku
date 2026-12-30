//! The connection of each deployer. It carries jobs down and steps, results and logs up.
//! Nothing here decides how a deploy ends: the database does, so a lost connection changes nothing.
use crate::{
    api::{self, ApiError},
    auth::{self, User},
    cron, deploy, lock,
    monitor::to_json,
    traffic, App, Shared,
};
use axum::{
    extract::{
        ws::{rejection::WebSocketUpgradeRejection, CloseFrame, Message, WebSocket, WebSocketUpgrade},
        Path, State,
    },
    http::{header, Extensions, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        Response,
    },
    Extension,
};
use futures_util::stream::{self, Stream};
use rusqlite::{params, OptionalExtension, Transaction};
use serde::Deserialize;
use std::{collections::HashMap, convert::Infallible, net::IpAddr, time::Duration};
use temuku_proto::deploy::{check, Archive, Backup, Docker, Dumped, FindLogs, FromDeployer, LogLine, Restore, Tenant, ToDeployer, DEPLOY_PROTOCOL, MAX_DEPLOY_MESSAGE};
use tokio::{
    sync::{
        mpsc::{self, error::TrySendError},
        oneshot,
    },
    time::{interval, timeout, Instant},
};

const READ_BUFFER: usize = 4096;
const HELLO: Duration = Duration::from_secs(10);
const PING: Duration = Duration::from_secs(20);
const SILENCE: Duration = Duration::from_secs(60);
const SEND: Duration = Duration::from_secs(10);
/// Between two pings. Four log streams of 64 KB a second stay below it, and each other message costs a write.
const MAX_LOG_BYTES: usize = 8 * 1024 * 1024;
const MAX_LOG_MESSAGES: u32 = 5000;
const MAX_CHANGES: u32 = 500;
const MAX_STREAMS: usize = 4;
pub const TAIL: u32 = 500;
/// Of one log message. With the 16 messages that may wait for a browser this bounds the memory of a stream.
const MAX_LOG: usize = 64 * 1024;
/// Questions about Docker and databases that wait for their answer. The deployer answers four at once.
const MAX_ASKS: usize = 4;
const LOOK: Duration = Duration::from_secs(15);
/// psql may first wait for a deploy of the database, and has 60 seconds itself on the server.
const TENANT: Duration = Duration::from_secs(90);
/// An image can take a while to remove. Beyond this the browser hears that the cleanup goes on.
const CLEANUP: Duration = Duration::from_secs(60);
/// pg_dump and the upload of every database of a large Postgres on a slow line.
const BACKUP: Duration = Duration::from_secs(6 * 3600);

/// Dropping it ends the connection. `replaced` says that another one took its place.
pub struct Link {
    replaced: oneshot::Sender<()>,
    tell: mpsc::Sender<Tell>,
}

enum Tell {
    /// Look again: at the queue, and for log streams that nobody reads any more.
    Wake,
    Logs { app: String, to: mpsc::Sender<Lines> },
    Cron { app: String, name: String },
    Domains { app: String },
    /// A question that gets the number of its answer.
    Ask { ask: Box<dyn FnOnce(u32) -> ToDeployer + Send>, to: oneshot::Sender<FromDeployer> },
}

pub enum Lines {
    More(Vec<String>),
    End(String),
}

pub fn connected(app: &App, server: &str) -> bool {
    lock(&app.deployers).contains_key(server)
}

/// Ends the connection, because its token is no longer good. Call it after the database changed.
pub fn disconnect(app: &App, server: &str) {
    lock(&app.deployers).remove(server);
}

/// Says that the queue of a server changed. Without a connection the next one looks by itself.
pub fn wake(app: &App, server: &str) {
    if let Some(link) = lock(&app.deployers).get(server) {
        // When it is full, the connection will look at the queue anyway.
        let _ = link.tell.try_send(Tell::Wake);
    }
}

pub(crate) fn server_of(app: &App, hash: &[u8; 32]) -> Result<String, ApiError> {
    app.conn()
        .prepare_cached("SELECT server_id FROM deployers WHERE token_hash = ?")?
        .query_row(params![hash], |r| r.get(0))
        .optional()?
        .ok_or_else(|| ApiError::unauthorized("invalid_token", "The deployer token is unknown or revoked. Run the install command from the hub again."))
}

pub async fn connect(
    State(app): State<Shared>,
    headers: HeaderMap,
    extensions: Extensions,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, ApiError> {
    // Browsers always send an Origin with a WebSocket, deployers never do.
    if headers.contains_key(header::ORIGIN) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "deployers_only", "Only deployers can use this address."));
    }
    let hash = api::agent_token(&headers)?;
    let server = app.blocking(move |app| server_of(app, &hash)).await?;
    let ws = ws.map_err(|_| ApiError::new(StatusCode::UPGRADE_REQUIRED, "websocket_required", "Open this address as a WebSocket."))?;
    let ws = ws.read_buffer_size(READ_BUFFER).max_message_size(MAX_DEPLOY_MESSAGE).max_frame_size(MAX_DEPLOY_MESSAGE);
    let from = auth::caller_ip(&app, &headers, &extensions);
    Ok(ws.on_upgrade(move |ws| serve(app, hash, server, from, ws)))
}

/// The part of `hello` that every protocol has.
#[derive(Deserialize)]
struct Hello {
    protocol: u32,
    version: String,
}

async fn serve(app: Shared, hash: [u8; 32], server: String, from: IpAddr, mut ws: WebSocket) {
    let bye = match timeout(HELLO, ws.recv()).await {
        Ok(Some(Ok(Message::Text(text)))) => greet(&app, hash, server, from, &mut ws, text.to_string()).await,
        _ => None,
    };
    let _ = timeout(SEND, ws.send(Message::Close(bye))).await;
}

/// Runs the connection after its first message. Returns what to say at the end.
async fn greet(app: &Shared, hash: [u8; 32], server: String, from: IpAddr, ws: &mut WebSocket, text: String) -> Option<CloseFrame> {
    let hello: Hello = serde_json::from_str(&text).ok()?;
    let same = hello.protocol == DEPLOY_PROTOCOL;
    let (keep, mut ended) = oneshot::channel();
    let (tell, mut told) = mpsc::channel(16);
    if same {
        let old = lock(&app.deployers).insert(server.clone(), Link { replaced: keep, tell });
        if let Some(old) = old {
            let _ = old.replaced.send(());
        }
    }
    // After disconnect() can find this connection: the token may have just been revoked.
    let id = server.clone();
    let known = app.blocking(move |app| {
        let server = id;
        let version = deploy::plain(&hello.version).chars().take(32).collect::<String>();
        let known = app.conn().execute(
            "UPDATE deployers SET protocol = ?, version = ?, last_seen = ? WHERE server_id = ? AND token_hash = ?",
            params![hello.protocol, version, app.now(), server, hash],
        )?;
        if known == 0 {
            return Err(ApiError::unauthorized("invalid_token", "revoked"));
        }
        if same {
            welcome(app, &server, from, &text)?;
        }
        Ok(())
    });
    if known.await.is_ok() && same {
        follow(app, &server, ws, &mut ended, &mut told).await;
    }
    drop((ended, told));
    lock(&app.deployers).retain(|_, link| !link.tell.is_closed());
    let seen = app.blocking(move |app| Ok(app.conn().execute("UPDATE deployers SET last_seen = ? WHERE server_id = ? AND token_hash = ?", params![app.now(), server, hash])?));
    let _ = seen.await;
    (!same).then(|| CloseFrame { code: 4000, reason: format!("The hub speaks protocol {DEPLOY_PROTOCOL}. Update the deployer.").into() })
}

/// Takes in what happened while there was no connection.
pub(crate) fn welcome(app: &App, server: &str, from: IpAddr, text: &str) -> Result<(), ApiError> {
    let Ok(FromDeployer::Hello { mut images, mut apps, mut results, mut cron, addresses, .. }) = serde_json::from_str(text) else {
        return Err(ApiError::bad("invalid_hello", "not a hello"));
    };
    images.retain(|i| i.len() <= 210 && !i.contains(char::is_control));
    images.truncate(200);
    let images = serde_json::to_string(&images).map_err(|e| ApiError::internal("images", e))?;
    // Only public addresses, as the deployer should have sent: they are shown as the value of DNS records.
    let addresses: Vec<IpAddr> = addresses.iter().filter_map(|a| a.parse().ok()).filter(check::public).take(4).collect();
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    let (mut seen, before): (Vec<IpAddr>, Vec<IpAddr>) =
        tx.query_row("SELECT seen_from, addresses FROM deployers WHERE server_id = ?", [server], |r| Ok((deploy::parsed(r, 0)?, deploy::parsed(r, 1)?)))?;
    if elsewhere(&seen, &before, from, &addresses) {
        warn(&tx, server, ELSEWHERE, &format!(" It came from {from}."), app.now())?;
    }
    seen.retain(|ip| *ip != from);
    seen.push(from);
    let seen = &seen[seen.len().saturating_sub(MAX_SEEN)..];
    tx.execute("UPDATE deployers SET images = ?, addresses = ?, seen_from = ? WHERE server_id = ?", params![images, to_json(&addresses)?, to_json(&seen)?, server])?;
    tx.commit()?;
    drop(conn);
    results.truncate(2 * deploy::MAX_APPS);
    apps.truncate(2 * deploy::MAX_APPS);
    for result in results {
        deploy::done(app, server, result)?;
    }
    cron.truncate(10 * deploy::MAX_APPS);
    for run in cron {
        cron::record(app, server, run)?;
    }
    deploy::states(app, server, &apps, true)
}

const MAX_SEEN: usize = 8;

/// Whether a deployer connects from another place than before, or from another machine. Says nothing of the first
/// connection with a token. `seen`: where the earlier ones came from. `before` and `now`: the public addresses that the
/// server says it has. An update and a reboot change none of them. The peer address cannot be forged; the others can, but
/// a program that was only copied to another machine tells its true ones.
fn elsewhere(seen: &[IpAddr], before: &[IpAddr], from: IpAddr, now: &[IpAddr]) -> bool {
    let own = |addresses: &[IpAddr], ip: &IpAddr| addresses.iter().any(|a| auth::network(*a) == auth::network(*ip));
    if seen.is_empty() {
        return false;
    }
    if !before.is_empty() && !now.is_empty() && !now.iter().any(|ip| own(before, ip)) {
        return true;
    }
    // One that is never the server's own and keeps changing is that of a CDN before the hub, or of a line without a fixed
    // address: it says nothing.
    let steady = seen.iter().any(|ip| own(before, ip)) || seen.iter().filter(|ip| check::public(ip)).count() < 3;
    check::public(&from) && !seen.contains(&from) && !own(before, &from) && steady
}

struct Tail {
    to: mpsc::Sender<Lines>,
    dropped: usize,
}

/// A deployer that connects again after a broken network has left its old connection. Only a second program still answers there.
async fn answers(ws: &mut WebSocket) -> bool {
    const WORD: &[u8] = b"still there?";
    let asked = async {
        ws.send(Message::Ping(WORD.into())).await.ok()?;
        loop {
            if matches!(ws.recv().await?.ok()?, Message::Pong(word) if word == WORD) {
                return Some(());
            }
        }
    };
    matches!(timeout(Duration::from_secs(5), asked).await, Ok(Some(())))
}

const TWO: &str = "Two programs use the token of this deployer at the same time. If you did not start a second one, make a new install command now and change the secrets of its apps.";
const ELSEWHERE: &str = "This deployer connected from another address or machine than before. If you did not move the server or change its network, somebody may have its token: make a new install command now and change the secrets of its apps.";

/// The token may be in the wrong hands, and whoever has it gets the env values of every deploy. At most once an hour:
/// two programs with one token push each other out again and again.
fn warn(tx: &Transaction, server: &str, what: &str, detail: &str, now: i64) -> Result<(), ApiError> {
    let known = tx.prepare_cached("SELECT 1 FROM deploy_activity WHERE server_id = ?1 AND substr(what, 1, length(?2)) = ?2 AND at > ?3")?.exists(params![server, what, now - 3600])?;
    if !known {
        let what = format!("{what}{detail}");
        deploy::note(tx, server, None, "Temuku", &what, now)?;
        deploy::tell(tx, server, None, "Temuku", &what, "deployer", now)?;
    }
    Ok(())
}

fn two_deployers(app: &App, server: &str) -> Result<(), ApiError> {
    let mut conn = app.conn();
    let tx = conn.transaction()?;
    warn(&tx, server, TWO, "", app.now())?;
    Ok(tx.commit()?)
}

/// Returns when the connection should end.
async fn follow(app: &Shared, server: &str, ws: &mut WebSocket, ended: &mut oneshot::Receiver<()>, told: &mut mpsc::Receiver<Tell>) {
    let mut stopping = app.stopping.subscribe();
    let mut ping = interval(PING);
    let mut heard = Instant::now();
    let (mut log_bytes, mut log_messages, mut changes) = (0, 0, 0);
    let mut streams: HashMap<u32, Tail> = HashMap::new();
    let mut next_stream = 0;
    let (mut asks, mut next_ask) = (HashMap::<u32, oneshot::Sender<FromDeployer>>::new(), 0u32);
    // The first look also repeats what runs: the deployer may have missed it.
    let (mut look, mut again) = (true, true);
    // An older deployer would only say that it does not know the message.
    let new = app.blocking({ let server = server.to_string(); move |app| Ok(!deploy::older_than(&app.conn(), &server, deploy::LOGS_SINCE)?) }).await;
    if matches!(new, Ok(true)) && !say(ws, &ToDeployer::Watch { traffic: true }).await {
        return;
    }
    loop {
        if std::mem::take(&mut look) {
            let again = std::mem::take(&mut again);
            let Ok(jobs) = app.blocking({ let server = server.to_string(); move |app| deploy::next_jobs(app, &server, again) }).await else { return };
            for job in jobs {
                if !send(ws, job).await {
                    return;
                }
            }
        }
        asks.retain(|_, to| !to.is_closed());
        let gone: Vec<u32> = streams.iter().filter(|(_, t)| t.to.is_closed()).map(|(id, _)| *id).collect();
        for stream in gone {
            streams.remove(&stream);
            if !say(ws, &ToDeployer::StopLogs { stream }).await {
                return;
            }
        }
        let message = tokio::select! {
            end = &mut *ended => {
                if end.is_ok() && answers(ws).await {
                    let _ = app.blocking({ let server = server.to_string(); move |app| two_deployers(app, &server) }).await;
                }
                return;
            }
            _ = async { let _ = stopping.wait_for(|s| *s).await; } => return,
            _ = ping.tick() => {
                if heard.elapsed() > SILENCE || !matches!(timeout(SEND, ws.send(Message::Ping(Default::default()))).await, Ok(Ok(()))) {
                    return;
                }
                (log_bytes, log_messages, changes) = (0, 0, 0);
                continue;
            }
            tell = told.recv() => {
                match tell {
                    Some(Tell::Wake) => look = true,
                    Some(Tell::Logs { to, .. }) if streams.len() >= MAX_STREAMS => {
                        let _ = to.try_send(Lines::End("Four log windows are already open for this server. Close one and try again.".into()));
                    }
                    Some(Tell::Logs { app, to }) => {
                        next_stream += 1;
                        streams.insert(next_stream, Tail { to, dropped: 0 });
                        if !say(ws, &ToDeployer::Logs { stream: next_stream, app, tail: TAIL }).await {
                            return;
                        }
                    }
                    Some(Tell::Cron { app, name }) => {
                        if !say(ws, &ToDeployer::RunCron { app, name }).await {
                            return;
                        }
                    }
                    Some(Tell::Domains { app }) => {
                        if !say(ws, &ToDeployer::CheckDomains { app }).await {
                            return;
                        }
                    }
                    // Dropping `to` tells the browser that the deployer is busy.
                    Some(Tell::Ask { .. }) if asks.len() >= MAX_ASKS => {}
                    Some(Tell::Ask { ask, to }) => {
                        next_ask = next_ask.wrapping_add(1);
                        asks.insert(next_ask, to);
                        if !say(ws, &ask(next_ask)).await {
                            return;
                        }
                    }
                    // Closed together with `ended`, which knows why.
                    None => {}
                }
                continue;
            }
            message = ws.recv() => message,
        };
        heard = Instant::now();
        let text = match message {
            Some(Ok(Message::Text(text))) => text,
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {
                changes += 1;
                if changes > MAX_CHANGES {
                    return;
                }
                continue;
            }
            _ => return,
        };
        let Ok(message) = serde_json::from_str::<FromDeployer>(&text) else { return };
        // A job every minute in every app would be more than other changes.
        if let FromDeployer::Log { .. } | FromDeployer::Cron(_) = message {
            log_bytes += text.len();
            log_messages += 1;
        } else {
            changes += 1;
        }
        if log_bytes > MAX_LOG_BYTES || log_messages > MAX_LOG_MESSAGES || changes > MAX_CHANGES {
            return;
        }
        let stored = match message {
            FromDeployer::Log { stream, lines } => {
                if let Some(tail) = streams.get_mut(&stream) {
                    pass_on(tail, lines);
                }
                continue;
            }
            FromDeployer::LogEnd { stream, reason } => {
                if let Some(tail) = streams.remove(&stream) {
                    let _ = tail.to.try_send(Lines::End(deploy::plain(&reason)));
                }
                continue;
            }
            FromDeployer::Hello { .. } => return,
            FromDeployer::Step { job, step } => app.blocking({ let server = server.to_string(); move |app| deploy::step(app, &server, &job, step) }).await,
            FromDeployer::Done(result) => {
                look = true;
                app.blocking({ let server = server.to_string(); move |app| deploy::done(app, &server, result) }).await
            }
            FromDeployer::Cron(run) => app.blocking({ let server = server.to_string(); move |app| cron::record(app, &server, run) }).await,
            FromDeployer::Docker(Docker { ask, .. }) | FromDeployer::Tenant { ask, .. } | FromDeployer::Backup { ask, .. } | FromDeployer::Restore { ask, .. } | FromDeployer::LogLines { ask, .. } | FromDeployer::Archive { ask, .. } => {
                if let Some(to) = asks.remove(&ask) {
                    let _ = to.send(message);
                }
                continue;
            }
            FromDeployer::Traffic { at, apps } => app.blocking({ let server = server.to_string(); move |app| traffic::store(app, &server, at, apps) }).await,
            FromDeployer::Apps { mut apps } => {
                apps.truncate(2 * deploy::MAX_APPS);
                app.blocking({ let server = server.to_string(); move |app| deploy::states(app, &server, &apps, false) }).await
            }
        };
        // The deployer says its results again when it comes back, so none is lost.
        if stored.is_err() {
            return;
        }
    }
}

/// Hands lines to the browser. One that reads slowly loses lines and never holds up a job.
fn pass_on(tail: &mut Tail, lines: Vec<String>) {
    let (mut kept, mut bytes, all) = (Vec::new(), 0, lines.len());
    for line in lines {
        bytes += line.len();
        if bytes > MAX_LOG {
            break;
        }
        kept.push(line);
    }
    let mut lost = all - kept.len();
    if tail.dropped > 0 {
        kept.insert(0, format!("[{} lines are missing here]", tail.dropped));
    }
    let count = kept.len() - usize::from(tail.dropped > 0);
    match tail.to.try_send(Lines::More(kept)) {
        Ok(()) => tail.dropped = 0,
        Err(TrySendError::Full(_)) => lost += count,
        // The loop sees that and stops the stream.
        Err(TrySendError::Closed(_)) => {}
    }
    tail.dropped += lost;
}

async fn say(ws: &mut WebSocket, message: &ToDeployer) -> bool {
    match serde_json::to_string(message) {
        Ok(text) => send(ws, text).await,
        Err(_) => false,
    }
}

/// A peer that does not read must not hold the task.
async fn send(ws: &mut WebSocket, text: String) -> bool {
    matches!(timeout(SEND, ws.send(Message::Text(text.into()))).await, Ok(Ok(())))
}

// ---- logs for a browser

pub fn offline() -> ApiError {
    ApiError::conflict("deployer_offline", "The deployer of this server is not connected.")
}

/// One open log window. Dropping it ends the stream on the server too.
pub struct Window {
    lines: mpsc::Receiver<Lines>,
    tell: mpsc::Sender<Tell>,
}

impl Window {
    /// None when the deployer is gone.
    pub async fn next(&mut self) -> Option<Lines> {
        self.lines.recv().await
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.lines.close();
        let _ = self.tell.try_send(Tell::Wake);
    }
}

/// A run of a scheduled job now. The deployer reports it like the others.
pub fn run_cron(app: &App, server: &str, slug: String, name: String) -> Result<(), ApiError> {
    let tell = lock(&app.deployers).get(server).map(|link| link.tell.clone()).ok_or_else(offline)?;
    tell.try_send(Tell::Cron { app: slug, name }).map_err(|_| offline())
}

/// Refuses a look at the domains of an app that comes right after another one: also viewers may ask for it, and each has the
/// server ask DNS and its proxy.
pub fn may_check_domains(app: &App, id: &str) -> Result<(), ApiError> {
    const EVERY: i64 = 10;
    let now = app.now();
    let mut checks = lock(&app.domain_checks);
    checks.retain(|_, at| (now - EVERY + 1..=now).contains(at));
    if checks.contains_key(id) {
        return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too_soon", "The domains of this app were checked a moment ago. Try again in 10 seconds."));
    }
    checks.insert(id.into(), now);
    Ok(())
}

/// Has the deployer look at the domains of one app now. It reports them with the app states.
pub fn check_domains(app: &App, server: &str, slug: String) -> Result<(), ApiError> {
    let tell = lock(&app.deployers).get(server).map(|link| link.tell.clone()).ok_or_else(offline)?;
    tell.try_send(Tell::Domains { app: slug }).map_err(|_| offline())
}

/// Asks the deployer what it keeps, its logins and settings, after a cleanup when `clean`, and waits for the answer.
pub async fn docker(app: &App, server: &str, registries: Vec<String>, clean: bool) -> Result<Docker, ApiError> {
    let ask = Box::new(move |ask| ToDeployer::Docker { ask, registries, clean });
    match timeout(if clean { CLEANUP } else { LOOK }, asked(app, server, ask)?).await {
        Ok(Ok(FromDeployer::Docker(answer))) => Ok(answer),
        Ok(_) => Err(busy()),
        Err(_) if clean => Err(ApiError::new(StatusCode::GATEWAY_TIMEOUT, "deployer_slow", "The cleanup goes on on the server. Look again in a few minutes.")),
        Err(_) => Err(ApiError::new(StatusCode::GATEWAY_TIMEOUT, "deployer_slow", "The deployer did not answer in time. Try again.")),
    }
}

/// Has psql make, change or drop the database and roles of a project in the running database `slug`, and waits for it.
pub async fn tenant(app: &App, server: &str, slug: String, tenant: Tenant) -> Result<(), ApiError> {
    let ask = Box::new(move |ask| ToDeployer::Tenant { ask, app: slug, tenant });
    match timeout(TENANT, asked(app, server, ask)?).await {
        Ok(Ok(FromDeployer::Tenant { error: None, .. })) => Ok(()),
        // Written by the deployer, which never puts a value into it. Kept short and on one line all the same.
        Ok(Ok(FromDeployer::Tenant { error: Some(why), .. })) => Err(ApiError::conflict("database_refused", &why.chars().map(|c| if c.is_control() { ' ' } else { c }).take(400).collect::<String>())),
        Ok(_) => Err(busy()),
        Err(_) => Err(ApiError::new(StatusCode::GATEWAY_TIMEOUT, "deployer_slow", "The deployer did not answer in time. The database may still be busy: try again in a minute.")),
    }
}

/// Has the deployer dump, encrypt and upload every database of the running Postgres `slug`, and waits for it. The token
/// in `backup` goes only into the message over the deployer's TLS connection. Also returns the other databases that
/// Postgres has.
pub async fn backup(app: &App, server: &str, slug: String, backup: Backup) -> Result<(Vec<Dumped>, Vec<String>), String> {
    let ask = Box::new(move |ask| ToDeployer::Backup { ask, app: slug, backup });
    match timeout(BACKUP, asked(app, server, ask).map_err(|e| e.message)?).await {
        // Written by the deployer, which never puts a value into it.
        Ok(Ok(FromDeployer::Backup { error: Some(why), .. })) => Err(deploy::plain(&why)),
        Ok(Ok(FromDeployer::Backup { dumps, others, .. })) => Ok((dumps, others)),
        Ok(_) => Err("The deployer lost its connection during the backup, or it was busy with other questions.".into()),
        Err(_) => Err(format!("The deployer did not answer within {} hours.", BACKUP.as_secs() / 3600)),
    }
}

/// As `backup`, for the volumes of an app or the data of a Redis.
pub async fn archive(app: &App, server: &str, slug: String, archive: Archive) -> Result<Vec<Dumped>, String> {
    let ask = Box::new(move |ask| ToDeployer::Archive { ask, app: slug, archive });
    match timeout(BACKUP, asked(app, server, ask).map_err(|e| e.message)?).await {
        Ok(Ok(FromDeployer::Archive { error: Some(why), .. })) => Err(deploy::plain(&why)),
        Ok(Ok(FromDeployer::Archive { files, .. })) => Ok(files),
        Ok(_) => Err("The deployer lost its connection during the backup, or it was busy with other questions.".into()),
        Err(_) => Err(format!("The deployer did not answer within {} hours.", BACKUP.as_secs() / 3600)),
    }
}

/// Has the deployer restore one backup file in the running Postgres `slug`, or into its `volume`, and waits for it: the
/// tables or the files it holds. The
/// token and the private key in `restore` go only into the message over the deployer's TLS connection, and are wiped when
/// it is dropped. The error says whether it is unknown how the restore ended: without an answer, the deployer may still be
/// at it.
pub async fn restore(app: &App, server: &str, slug: String, volume: Option<String>, restore: Restore) -> Result<u64, (String, bool)> {
    let ask = Box::new(move |ask| match volume {
        None => ToDeployer::Restore { ask, app: slug, restore },
        Some(volume) => ToDeployer::RestoreVolume { ask, app: slug, volume, restore },
    });
    match timeout(BACKUP, asked(app, server, ask).map_err(|e| (e.message, false))?).await {
        // Written by the deployer, which never puts a value into it.
        Ok(Ok(FromDeployer::Restore { error: Some(why), .. })) => Err((deploy::plain(&why), false)),
        Ok(Ok(FromDeployer::Restore { tables, .. })) => Ok(tables),
        Ok(_) => Err(("The deployer lost its connection during the restore, or it was busy with other questions.".into(), true)),
        Err(_) => Err((format!("The deployer did not answer within {} hours.", BACKUP.as_secs() / 3600), true)),
    }
}

/// Lines of the stored log of the app `slug`, the newest first, and whether older ones match. Values are still in them.
pub async fn find_logs(app: &App, server: &str, slug: String, find: FindLogs) -> Result<(Vec<LogLine>, bool), ApiError> {
    let ask = Box::new(move |ask| ToDeployer::FindLogs { ask, app: slug, find });
    match timeout(LOOK, asked(app, server, ask)?).await {
        Ok(Ok(FromDeployer::LogLines { error: Some(why), .. })) => Err(ApiError::conflict("logs_not_read", &deploy::plain(&why))),
        Ok(Ok(FromDeployer::LogLines { lines, more, .. })) => Ok((lines, more)),
        Ok(_) => Err(busy()),
        Err(_) => Err(ApiError::new(StatusCode::GATEWAY_TIMEOUT, "deployer_slow", "The deployer did not answer in time. Try again.")),
    }
}

fn asked(app: &App, server: &str, ask: Box<dyn FnOnce(u32) -> ToDeployer + Send>) -> Result<oneshot::Receiver<FromDeployer>, ApiError> {
    let tell = lock(&app.deployers).get(server).map(|link| link.tell.clone()).ok_or_else(offline)?;
    let (to, answer) = oneshot::channel();
    tell.try_send(Tell::Ask { ask, to }).map_err(|_| offline())?;
    Ok(answer)
}

fn busy() -> ApiError {
    ApiError::conflict("deployer_busy", "The deployer is busy with other questions, or it lost its connection. Try again in a moment.")
}

pub fn open_logs(app: &App, user: &User, id: &str) -> Result<Window, ApiError> {
    if !user.admin {
        return Err(ApiError::admin_only());
    }
    let row = deploy::find(&app.conn(), user, id)?;
    let tell = lock(&app.deployers).get(&row.server_id).map(|link| link.tell.clone()).ok_or_else(offline)?;
    let (to, lines) = mpsc::channel(16);
    tell.try_send(Tell::Logs { app: row.slug, to }).map_err(|_| offline())?;
    Ok(Window { lines, tell })
}

/// Ends when the session ends or the user is no longer an admin.
pub async fn logs(
    State(app): State<Shared>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Result<(HeaderMap, Sse<impl Stream<Item = Result<Event, Infallible>>>), ApiError> {
    let mut stopping = app.stopping.subscribe();
    let mut access = app.access.subscribe();
    let who = user.clone();
    let mut window = Some(app.blocking(move |app| open_logs(app, &who, &id)).await?);
    let mut recheck = tokio::time::interval(Duration::from_secs(60));
    recheck.reset();
    let next = async move || loop {
        let open = window.as_mut()?;
        tokio::select! {
            lines = open.next() => {
                let end = match lines {
                    Some(Lines::More(lines)) => {
                        let json = serde_json::to_string(&lines).ok()?;
                        return Some(Ok(Event::default().event("log").data(json)));
                    }
                    Some(Lines::End(reason)) => reason,
                    None => "The deployer lost its connection.".into(),
                };
                window = None;
                return Some(Ok(Event::default().event("end").data(end)));
            }
            _ = access.changed() => {}
            _ = recheck.tick() => {}
            () = async { let _ = stopping.wait_for(|s| *s).await; } => return None,
        }
        let session = user.session;
        let still = app.blocking(move |app| Ok(auth::user_of(&app.conn(), session)?)).await;
        if !matches!(still, Ok(Some(user)) if user.admin) {
            return None;
        }
    };
    let stream = stream::unfold(next, |mut next| async move { next().await.map(|event| (event, next)) });
    // Nginx would otherwise hold events back.
    let headers = HeaderMap::from_iter([(HeaderName::from_static("x-accel-buffering"), HeaderValue::from_static("no"))]);
    Ok((headers, Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))))
}
