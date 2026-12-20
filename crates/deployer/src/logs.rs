//! Log streams of apps. They are the first to give way: too much is dropped and counted, a job never waits for them.
use crate::{docker, job::lock, live::Outbox};
use std::{
    collections::HashMap,
    io::Read,
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use temuku_proto::deploy::{check, FromDeployer};

const MAX_STREAMS: usize = 4;
const MAX_TAIL: u32 = 500;
const MAX_LINE: usize = 8 * 1024;
const PER_SECOND: f64 = 64.0 * 1024.0;
/// Enough for the lines from before the stream was opened.
const BURST: f64 = 256.0 * 1024.0;

#[derive(Default)]
struct Stop {
    over: AtomicBool,
    docker: Mutex<Option<UnixStream>>,
}

impl Stop {
    fn end(&self) {
        self.over.store(true, SeqCst);
        if let Some(s) = lock(&self.docker).as_ref() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

/// The streams of one connection to the hub. They end with it.
#[derive(Default)]
pub struct Streams(HashMap<u32, Arc<Stop>>);

impl Drop for Streams {
    fn drop(&mut self) {
        self.0.values().for_each(|s| s.end());
    }
}

impl Streams {
    pub fn stop(&mut self, stream: u32) {
        if let Some(s) = self.0.remove(&stream) {
            s.end();
        }
    }

    pub fn start(&mut self, hub: &Outbox, stream: u32, app: String, tail: u32) {
        self.stop(stream);
        self.0.retain(|_, s| !s.over.load(SeqCst));
        if self.0.len() >= MAX_STREAMS {
            return hub.send(&FromDeployer::LogEnd { stream, reason: format!("This server shows at most {MAX_STREAMS} logs at once.") });
        }
        let stop = Arc::new(Stop::default());
        self.0.insert(stream, stop.clone());
        let (hub, out) = (hub.clone(), hub);
        let spawned = thread::Builder::new().name("logs".into()).spawn(move || {
            let reason = match show(&hub, stream, &app, tail, &stop) {
                Ok(()) => "The container stopped.".to_string(),
                Err(e) => e,
            };
            if !stop.over.swap(true, SeqCst) {
                hub.send(&FromDeployer::LogEnd { stream, reason });
            }
        });
        if let Err(e) = spawned {
            self.stop(stream);
            out.send(&FromDeployer::LogEnd { stream, reason: format!("The server cannot read the log: {e}.") });
        }
    }
}

/// The newest container of the app, so that a deploy that does not get healthy can be watched too.
fn show(hub: &Outbox, stream: u32, app: &str, tail: u32, stop: &Stop) -> Result<(), String> {
    let all = docker::ours().map_err(|e| e.to_string())?;
    // A job is random since 1.1.0: the newest is the one made last, and a deploy before its pre-deploy or scheduled run.
    let newest = |c: &&docker::Listed| (c.label(docker::JOB).is_some_and(check::job), c.created);
    let newest = all.iter().filter(|c| c.label(docker::APP) == Some(app)).max_by_key(newest).ok_or("The app has no container.")?;
    let (mut log, handle) = docker::logs(&newest.id, tail.min(MAX_TAIL), true).map_err(|e| e.to_string())?;
    *lock(&stop.docker) = Some(handle);
    let mut limit = Limit { left: BURST, at: Instant::now(), dropped: 0 };
    let (mut buf, mut open) = ([0; 16 * 1024], Vec::new());
    while !stop.over.load(SeqCst) {
        let n = match log.read(&mut buf) {
            Ok(0) | Err(_) => return Ok(()),
            Ok(n) => n,
        };
        let lines = limit.pass(split(&mut open, &buf[..n]));
        if !lines.is_empty() {
            let count = lines.len();
            if !hub.offer(&FromDeployer::Log { stream, lines }) {
                limit.dropped += count;
            }
            // Puts single lines together into fewer messages.
            thread::sleep(Duration::from_millis(50));
        }
    }
    Ok(())
}

/// Whole lines only. A very long one is cut into pieces.
fn split(open: &mut Vec<u8>, new: &[u8]) -> Vec<String> {
    let mut lines = vec![];
    for piece in new.split_inclusive(|b| *b == b'\n') {
        open.extend_from_slice(piece);
        if open.ends_with(b"\n") || open.len() >= MAX_LINE {
            lines.push(String::from_utf8_lossy(open).trim_end_matches(['\n', '\r']).to_string());
            open.clear();
        }
    }
    lines
}

struct Limit {
    left: f64,
    at: Instant,
    dropped: usize,
}

impl Limit {
    fn pass(&mut self, lines: Vec<String>) -> Vec<String> {
        self.left = (self.left + self.at.elapsed().as_secs_f64() * PER_SECOND).min(BURST);
        self.at = Instant::now();
        let mut out = vec![];
        for line in lines {
            if self.left < line.len() as f64 {
                self.dropped += 1;
                continue;
            }
            self.left -= line.len() as f64 + 1.0;
            if self.dropped > 0 {
                out.push(format!("[{} lines left out, the app writes too much]", std::mem::take(&mut self.dropped)));
            }
            out.push(line);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_lines_within_the_limit() {
        let mut open = vec![];
        assert_eq!(split(&mut open, b"a\r\nb"), ["a"]);
        assert_eq!(split(&mut open, b"c\n\n"), ["bc", ""]);
        assert_eq!(split(&mut open, &[b'x'; MAX_LINE]).len(), 1);

        let mut limit = Limit { left: 10.0, at: Instant::now(), dropped: 0 };
        assert_eq!(limit.pass(vec!["12345".into(), "y".repeat(1 << 20), "z".into()]), ["12345", "[1 lines left out, the app writes too much]", "z"]);
    }
}
