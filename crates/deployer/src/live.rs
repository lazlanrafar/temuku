//! The connection to the hub. It carries messages, the jobs go on without it.
use crate::{
    job::{lock, Deployer},
    logs::Streams,
};
use std::{
    collections::VecDeque,
    io::{Read, Write},
    net::TcpStream,
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use temuku_link::{lost, read, too_much, Door, End, Message, Socket, SILENCE};
use temuku_proto::deploy::{FromDeployer, Job, JobResult, ToDeployer, MAX_DEPLOY_MESSAGE};

pub const DOOR: Door = Door {
    path: "/api/deployer/live",
    user_agent: concat!("temuku-deployer/", env!("CARGO_PKG_VERSION")),
    max_message: MAX_DEPLOY_MESSAGE,
    max_bytes_per_minute: 16 * MAX_DEPLOY_MESSAGE,
};
/// How often Docker is asked whether the apps still run.
const LOOK: Duration = Duration::from_secs(15);
/// A hub that reads slowly loses log lines, not results.
const MAX_WAITING: usize = 64;

/// Messages for the hub, from any thread. While there is no connection they are dropped at the next `hello`,
/// which holds the stored results.
#[derive(Clone)]
pub struct Outbox(Arc<Inner>);

struct Inner {
    queue: Mutex<VecDeque<String>>,
    look: AtomicBool,
    bell: (UnixStream, UnixStream),
}

impl Outbox {
    pub fn new() -> std::io::Result<Self> {
        let bell = UnixStream::pair()?;
        bell.0.set_nonblocking(true)?;
        bell.1.set_nonblocking(true)?;
        Ok(Self(Arc::new(Inner { queue: Mutex::default(), look: AtomicBool::new(false), bell })))
    }

    pub fn send(&self, message: &FromDeployer) {
        if let Ok(text) = serde_json::to_string(message) {
            let mut queue = lock(&self.0.queue);
            // Only without a hub for a long time.
            if queue.len() >= 1000 {
                queue.pop_front();
            }
            queue.push_back(text);
        }
        self.ring();
    }

    /// False when the hub is too slow for this one.
    pub fn offer(&self, message: &FromDeployer) -> bool {
        let room = lock(&self.0.queue).len() < MAX_WAITING;
        if room {
            self.send(message);
        }
        room
    }

    /// Look at the apps now.
    pub fn wake(&self) {
        self.0.look.store(true, SeqCst);
        self.ring();
    }

    /// What waits for the hub, taken away.
    #[cfg(test)]
    pub fn sent(&self) -> Vec<FromDeployer> {
        lock(&self.0.queue).drain(..).filter_map(|text| serde_json::from_str(&text).ok()).collect()
    }

    fn ring(&self) {
        // A full bell already rings.
        let _ = (&self.0.bell.1).write(&[1]);
    }
}

pub fn follow(ws: &mut Socket, tcp: &TcpStream, d: &Arc<Deployer>) -> End {
    talk(ws, tcp, d).err().unwrap_or_else(|| lost("the connection ended"))
}

fn talk(ws: &mut Socket, tcp: &TcpStream, d: &Arc<Deployer>) -> Result<(), End> {
    let (out, mut streams) = (&d.hub.0, Streams::default());
    let say = |ws: &mut Socket, text: String| ws.send(Message::text(text)).map_err(lost);
    // Until this hub asks for it: an older one would end the connection.
    d.traffic.store(false, SeqCst);
    lock(&out.queue).clear();
    let hello = serde_json::to_string(&d.hello()).map_err(lost)?;
    say(ws, hello)?;
    eprintln!("connected to the hub");
    let (mut heard, mut looked, mut known) = (Instant::now(), Instant::now(), None);
    loop {
        let woken = out.look.swap(false, SeqCst);
        if woken || looked.elapsed() >= LOOK {
            looked = Instant::now();
            let apps = d.apps();
            // After a job also when nothing is new: the hub takes an app for well once its job worked.
            if woken || known.as_ref() != Some(&apps) {
                say(ws, serde_json::to_string(&FromDeployer::Apps { apps: apps.clone() }).map_err(lost)?)?;
                known = Some(apps);
            }
        }
        loop {
            let Some(text) = lock(&out.queue).pop_front() else { break };
            say(ws, text)?;
        }
        // Also what the library or TLS already took from the socket, which `poll` would not see.
        while let Some(message) = read(ws, tcp, Duration::from_millis(1))? {
            heard = Instant::now();
            match message {
                Message::Text(text) => take(d, &mut streams, &text),
                Message::Binary(_) => return Err(too_much()),
                _ => {}
            }
        }
        if heard.elapsed() >= SILENCE {
            return Err(lost("the hub is silent"));
        }
        let wait = (SILENCE.saturating_sub(heard.elapsed())).min(LOOK.saturating_sub(looked.elapsed()));
        let mut fds = [tcp.as_raw_fd(), out.bell.0.as_raw_fd()].map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
        unsafe { libc::poll(fds.as_mut_ptr(), 2, wait.as_millis() as i32 + 1) };
        let _ = (&out.bell.0).read(&mut [0; 64]);
    }
}

fn take(d: &Arc<Deployer>, streams: &mut Streams, text: &str) {
    match serde_json::from_str(text) {
        Ok(ToDeployer::Run { job, app, action }) => d.run(job, app, action),
        Ok(ToDeployer::Logs { stream, app, tail }) => streams.start(&d.hub, stream, app, tail),
        Ok(ToDeployer::StopLogs { stream }) => streams.stop(stream),
        Ok(ToDeployer::RunCron { app, name }) => d.cron_now(&app, &name),
        Ok(ToDeployer::Docker { ask, registries, clean }) => d.docker(ask, registries, clean),
        Ok(ToDeployer::Tenant { ask, app, tenant }) => d.tenant(ask, app, tenant),
        Ok(ToDeployer::Backup { ask, app, backup }) => d.backup(ask, app, backup),
        Ok(ToDeployer::Restore { ask, app, restore }) => d.restore(ask, app, restore),
        Ok(ToDeployer::CheckDomains { app }) => d.check_domains(&app),
        Ok(ToDeployer::Watch { traffic }) => d.traffic.store(traffic, SeqCst),
        Ok(ToDeployer::FindLogs { ask, app, find }) => d.find_logs(ask, app, find),
        Ok(ToDeployer::Archive { ask, .. }) => d.hub.send(&FromDeployer::Archive { ask, files: vec![], error: Some("Not built yet.".into()) }),
        Ok(ToDeployer::RestoreVolume { ask, .. }) => d.hub.send(&FromDeployer::Restore { ask, tables: 0, error: Some("Not built yet.".into()) }),
        // Without the reason of the parser, which can hold a value.
        Err(_) => {
            eprintln!("the hub sent a message that this version does not know");
            let job = serde_json::from_str::<serde_json::Value>(text).ok().and_then(|v| serde_json::from_value::<Job>(v["job"].clone()).ok());
            if let Some(job) = job {
                let message = "The deployer on the server does not understand this job. Update it with its install command.".into();
                d.hub.send(&FromDeployer::Done(JobResult { runtime: None, job, ok: false, message, digest: None, warnings: vec![] }));
            }
        }
    }
}
