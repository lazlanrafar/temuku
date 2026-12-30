//! The live channel: every agent keeps one WebSocket open. While somebody looks at Temuku the hub asks for
//! "fast" and the agent sends a sample every second. Nothing here is stored: history and alerts come from
//! the normal reports over https, so they do not depend on this channel.
use crate::{api, api::ApiError, auth::User, lock, monitor, App, Shared};
use axum::{
    extract::{
        ws::{rejection::WebSocketUpgradeRejection, Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::{header, HeaderMap, StatusCode},
    response::Response,
};
use temuku_proto::{Report, LIVE_FAST, LIVE_NORMAL};
use serde::Serialize;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::oneshot,
    time::{interval, sleep_until, timeout, Instant},
};

const MAX_MESSAGE: usize = 1024 * 1024;
/// A small buffer also keeps one busy connection from holding up the others.
const READ_BUFFER: usize = 4096;
/// A normal report is below 30 KB. Larger ones would pile up in the event queue when a browser reads slowly.
const MAX_LIVE: usize = 128 * 1024;
const PING: Duration = Duration::from_secs(20);
/// An agent that answers no ping for this long is gone.
const SILENCE: Duration = Duration::from_secs(60);
const SEND: Duration = Duration::from_secs(10);
/// Opening another page ends one event stream and starts the next; the agent should not notice.
const LINGER: Duration = Duration::from_secs(5);
/// Samples come every second. Closer ones are dropped unread.
const SPACING: Duration = Duration::from_millis(500);
/// Messages of any kind between two pings.
const MAX_MESSAGES: u32 = 100;

#[derive(Clone)]
pub enum Event {
    Server { id: String, json: Arc<str> },
    /// For admins: the streams of everybody else end when a server of theirs goes.
    Deleted { id: String },
    /// `full` also holds the report, for the page of that one server.
    Live { id: String, brief: Arc<str>, full: Arc<str> },
    /// An app of the server `id` that Temuku deploys, as a viewer may see it.
    Deploy { id: String, json: Arc<str> },
    /// Says which project of the server `id` has to be read again.
    Project { id: String, json: Arc<str> },
    /// How many proposals of agents wait. For admins only.
    Proposal { json: Arc<str> },
}

#[derive(Serialize)]
struct Live<'a> {
    id: String,
    cpu_pct: f32,
    mem_used: u64,
    mem_total: u64,
    disk_used: Option<u64>,
    disk_total: Option<u64>,
    top: Option<monitor::Top>,
    #[serde(skip_serializing_if = "Option::is_none")]
    report: Option<&'a Report>,
}

/// Of one login. Only the tabs that somebody looks at have one, and those that broke stay for some minutes.
const MAX_STREAMS: usize = 20;
/// Of one user, on all their computers.
const MAX_USER_STREAMS: usize = 60;

/// One open event stream, with the server whose page it shows. Agents are fast while at least one exists.
pub struct Viewer(Shared, Option<String>, (String, [u8; 32]));

impl Viewer {
    pub fn new(app: &Shared, user: &User, chosen: Option<String>) -> Result<Self, ApiError> {
        let who = (user.id.clone(), user.session);
        let mut streams = lock(&app.streams);
        if streams.iter().filter(|s| s.1 == who.1).count() >= MAX_STREAMS || streams.iter().filter(|s| s.0 == who.0).count() >= MAX_USER_STREAMS {
            return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too_many_streams", "Temuku is open in too many tabs. Close some and reload the page."));
        }
        streams.push(who.clone());
        drop(streams);
        app.viewers.send_modify(|n| *n += 1);
        if let Some(id) = &chosen {
            *lock(&app.chosen).entry(id.clone()).or_default() += 1;
        }
        Ok(Self(app.clone(), chosen, who))
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.0.viewers.send_modify(|n| *n -= 1);
        let mut streams = lock(&self.0.streams);
        let own = streams.iter().position(|s| *s == self.2);
        own.map(|n| streams.swap_remove(n));
        drop(streams);
        if let Some(id) = &self.1 {
            let mut chosen = lock(&self.0.chosen);
            match chosen.get_mut(id) {
                Some(n) if *n > 1 => *n -= 1,
                _ => drop(chosen.remove(id)),
            }
        }
    }
}

/// Ends the server's connection, because its token is no longer good. Call it after the database changed.
pub fn disconnect(app: &App, id: &str) {
    lock(&app.agents).remove(id);
}

pub async fn connect(
    State(app): State<Shared>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, ApiError> {
    // Browsers always send an Origin with a WebSocket, agents never do.
    if headers.contains_key(header::ORIGIN) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "agents_only", "Only agents can use this address."));
    }
    let hash = api::agent_token(&headers)?;
    let id = app.blocking(move |app| Ok(monitor::server_by_token(&app.conn(), &hash)?.id)).await?;
    let ws = ws.map_err(|_| ApiError::new(StatusCode::UPGRADE_REQUIRED, "websocket_required", "Open this address as a WebSocket."))?;
    Ok(ws.read_buffer_size(READ_BUFFER).max_message_size(MAX_MESSAGE).max_frame_size(MAX_MESSAGE).on_upgrade(move |ws| serve(app, hash, id, ws)))
}

async fn serve(app: Shared, hash: [u8; 32], id: String, mut ws: WebSocket) {
    let (keep, mut ended) = oneshot::channel();
    // Dropping the sender that was there ends the server's previous connection.
    lock(&app.agents).insert(id.clone(), keep);
    // Checked again now that disconnect() can find this connection: the token may have just been revoked.
    if app.blocking(move |app| monitor::server_by_token(&app.conn(), &hash).map(drop)).await.is_ok() {
        follow(&app, &id, &mut ws, &mut ended).await;
    }
    drop(ended);
    lock(&app.agents).retain(|_, keep| !keep.is_closed());
    let _ = timeout(SEND, ws.send(Message::Close(None))).await;
}

/// Returns when the connection should end.
async fn follow(app: &Shared, id: &str, ws: &mut WebSocket, ended: &mut oneshot::Receiver<()>) {
    let mut viewers = app.viewers.subscribe();
    let mut stopping = app.stopping.subscribe();
    let mut ping = interval(PING);
    let (mut fast, mut quiet_at) = (false, None);
    let (mut heard, mut taken, mut messages) = (Instant::now(), None::<Instant>, 0);
    loop {
        let watched = *viewers.borrow_and_update() > 0;
        quiet_at = if watched { None } else { quiet_at.or(Some(Instant::now() + LINGER)) };
        let signal = match fast {
            false if watched => Some(LIVE_FAST),
            true if quiet_at.is_some_and(|t| t <= Instant::now()) => Some(LIVE_NORMAL),
            _ => None,
        };
        if let Some(signal) = signal {
            fast = !fast;
            if !send(ws, Message::Text(signal.into())).await {
                return;
            }
        }
        let quiet = quiet_at.unwrap_or_else(Instant::now);
        let message = tokio::select! {
            _ = &mut *ended => return,
            _ = async { let _ = stopping.wait_for(|s| *s).await; } => return,
            _ = viewers.changed() => continue,
            () = sleep_until(quiet), if fast && !watched => continue,
            _ = ping.tick() => {
                if heard.elapsed() > SILENCE || !send(ws, Message::Ping(Default::default())).await {
                    return;
                }
                messages = 0;
                continue;
            }
            message = ws.recv() => message,
        };
        heard = Instant::now();
        messages += 1;
        if messages > MAX_MESSAGES {
            return;
        }
        match message {
            Some(Ok(Message::Binary(gz))) => {
                if !fast || taken.is_some_and(|t| t.elapsed() < SPACING) {
                    continue;
                }
                taken = Some(heard);
                let id = id.to_string();
                if app.blocking(move |app| publish(app, &id, monitor::inflate(&gz)?)).await.is_err() {
                    return;
                }
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            _ => return,
        }
    }
}

/// A peer that does not read must not hold the task.
async fn send(ws: &mut WebSocket, message: Message) -> bool {
    matches!(timeout(SEND, ws.send(message)).await, Ok(Ok(())))
}

fn publish(app: &App, id: &str, mut report: Report) -> Result<(), ApiError> {
    report.disk_usage = None;
    let disk = monitor::fullest_disk(&report);
    let mut live = Live {
        id: id.to_string(),
        cpu_pct: report.cpu_pct,
        mem_used: report.mem_used,
        mem_total: report.mem_total,
        disk_used: disk.map(|d| d.used),
        disk_total: disk.map(|d| d.total),
        top: monitor::top(&report),
        report: None,
    };
    let brief: Arc<str> = monitor::to_json(&live)?.into();
    // The whole report only for a server whose page is open somewhere.
    let full = match lock(&app.chosen).contains_key(id) {
        true => {
            live.report = Some(&report);
            let full = monitor::to_json(&live)?;
            // Without a live report the page shows the stored one.
            if full.len() > MAX_LIVE { brief.clone() } else { full.into() }
        }
        false => brief.clone(),
    };
    // An error only means that no browser is listening.
    let _ = app.events.send(Event::Live { id: id.into(), brief, full });
    Ok(())
}
