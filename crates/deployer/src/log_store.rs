//! The logs of all apps, kept on this server for a week, over deploys, rollbacks and restarts. One thread follows every
//! container that we made and sleeps while none of them writes. Docker itself keeps the last 30 MB of each container, so
//! after a pause (a restart, a full disk) the thread goes on after the last line that is stored.
//!
//! `logs/APP/SOURCE.FIRST.log`: a source is one version, `pre` or `cron-JOB`, whose lines come one after the other.
//! FIRST is the time of the first line. Each line is `TIME TEXT`, both times in Unix nanoseconds.
use crate::{
    cron::now,
    docker::{self, Listed},
    job::{enough_disk, lock, scrub, Deployer, MIN_FREE},
    state::private_dir,
};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{fs::OpenOptionsExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime},
};
use temuku_proto::deploy::{check, FindLogs, FromDeployer, LogLine, MAX_DEPLOY_MESSAGE};

const KEEP: Duration = Duration::from_secs(7 * 86_400);
/// Of all files of an app when a new one begins. With the few that still grow it stays below 200 MB.
const MAX_APP: u64 = 180 << 20;
const MAX_FILE: u64 = 4 << 20;
/// A file is removed when its last line is old, so its first one is never much older.
const MAX_SPAN: i64 = 6 * 3600 * SECOND;
const SECOND: i64 = 1_000_000_000;
const MILLI: i64 = 1_000_000;
/// The hub takes a line of this length for one that was cut.
const MAX_LINE: usize = 8 * 1024;
/// Read of one line before values are hidden and it is cut, so that a value at the cut is still found.
const MAX_OPEN: usize = 64 * 1024;
/// How often new containers and the free space are looked for. A container that we start is followed at once.
const LOOK: Duration = Duration::from_secs(15);
const SWEEP: Duration = Duration::from_secs(3600);
/// Puts single lines together into fewer writes, and with READ bounds what an app that writes without end costs.
const PAUSE: Duration = Duration::from_millis(50);
const READ: usize = 64 * 1024;
const SEARCH: Duration = Duration::from_secs(5);
const MAX_ANSWER: usize = MAX_DEPLOY_MESSAGE * 3 / 4;

pub struct Logs {
    root: PathBuf,
    /// By the id of the container.
    streams: Mutex<HashMap<String, Stream>>,
    bell: (UnixStream, UnixStream),
    /// One search at a time: each holds files in memory.
    search: Mutex<()>,
}

struct Stream {
    dir: PathBuf,
    source: String,
    docker: UnixStream,
    /// What arrived of a piece that is not whole yet.
    raw: Vec<u8>,
    /// The line of stdout and of stderr that has no end yet: Docker cuts a line at 16 KB.
    open: [Option<(i64, Vec<u8>)>; 2],
    secrets: Vec<String>,
    tail: Tail,
}

/// Where the stored part of a source ends.
#[derive(Default)]
struct Tail {
    /// The time of the newest stored line, and how many stored lines with that time Docker will say again.
    last: i64,
    again: usize,
    /// The file that grows: its first time and its size.
    file: Option<(i64, u64)>,
}

/// Of the label of a container: `JOB`, `JOB-pre` or `JOB-cron-NAME`. The runs of one scheduled job share a source: there is
/// one a minute at most, and never two at once.
fn source(label: &str) -> Option<&str> {
    let source = label.split_once('-').map_or(label, |(_, rest)| rest);
    (!source.is_empty() && source.len() <= 100 && source.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')).then_some(source)
}

/// Unix nanoseconds of a time as Docker writes it, always with 9 digits: 2026-12-30T10:00:00.123456789Z.
fn nanos(text: &str) -> Option<i64> {
    Some(docker::unix(text)? * SECOND + text.get(20..29)?.parse::<i64>().ok()?)
}

/// What a container knows that nobody may read. A log shows a line of a file or the password of an address, not the whole.
fn secrets(setup: &docker::Setup) -> Vec<String> {
    let mut all: Vec<String> = vec![];
    for value in setup.secrets() {
        let password = value.split_once("://").and_then(|(_, rest)| rest.split(['/', '?', '#']).next()?.rsplit_once('@')?.0.split_once(':'));
        all.extend(password.map(|(_, p)| p.to_string()));
        for line in value.lines().map(str::trim).filter(|l| *l != value) {
            all.extend(line.split_once([':', '=']).map(|(_, v)| v.trim_matches(|c: char| c.is_whitespace() || "\"',;".contains(c)).to_string()));
            all.push(line.to_string());
        }
        all.push(value);
    }
    // The longest first: a short one could be a part of it.
    all.sort_by_key(|v| std::cmp::Reverse(v.len()));
    all.dedup();
    all
}

fn path(dir: &Path, source: &str, first: i64) -> PathBuf {
    dir.join(format!("{source}.{first}.log"))
}

/// Source, first time and path of every file of an app, the oldest first.
fn files(dir: &Path) -> Vec<(String, i64, PathBuf)> {
    let mut all: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let (source, first) = name.strip_suffix(".log")?.rsplit_once('.')?;
            Some((source.to_string(), first.parse().ok()?, e.path()))
        })
        .collect();
    all.sort_by_key(|(_, first, _)| *first);
    all
}

fn time(line: &[u8]) -> Option<i64> {
    std::str::from_utf8(line.split(|b| *b == b' ').next()?).ok()?.parse().ok()
}

impl Tail {
    /// What a crash left without an end is cut off: Docker says it again.
    fn read(dir: &Path, source: &str) -> io::Result<Self> {
        let Some((_, first, path)) = files(dir).into_iter().rfind(|(s, _, _)| s == source) else { return Ok(Self::default()) };
        let mut text = fs::read(&path)?;
        let whole = text.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1);
        if whole < text.len() {
            OpenOptions::new().write(true).open(&path)?.set_len(whole as u64)?;
            text.truncate(whole);
        }
        let mut times = text.rsplit(|b| *b == b'\n').filter_map(time);
        let last = times.next();
        let again = last.map_or(0, |last| 1 + times.take_while(|t| *t == last).count());
        Ok(Self { last: last.unwrap_or(first), again, file: Some((first, whole as u64)) })
    }
}

impl Stream {
    /// Takes what is there, at most READ. False when the container ended or its log cannot be read or stored any more.
    fn take(&mut self) -> bool {
        let (mut buf, mut read, mut ended) = ([0; 16 * 1024], 0, false);
        while read < READ {
            match self.docker.read(&mut buf) {
                Ok(0) => ended = true,
                Ok(n) => {
                    self.raw.extend_from_slice(&buf[..n]);
                    read += n;
                    continue;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => ended = true,
            }
            break;
        }
        let mut lines = vec![];
        let whole = self.pieces(&mut lines);
        if ended {
            for (at, line) in self.open.iter_mut().filter_map(Option::take).collect::<Vec<_>>() {
                self.line(at, &line, &mut lines);
            }
        }
        if let Err(e) = self.store(&lines) {
            eprintln!("the log of {} in {} cannot be stored ({e})", self.source, self.dir.display());
            return false;
        }
        whole && !ended
    }

    /// Docker sends each piece with a header of 8 bytes (stdout or stderr, and the length) and its time in front. False
    /// when this is something else.
    fn pieces(&mut self, lines: &mut Vec<(i64, String)>) -> bool {
        let (raw, mut at) = (std::mem::take(&mut self.raw), 0);
        while let Some(head) = raw.get(at..at + 8) {
            let size = u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
            if !(1..=2).contains(&head[0]) || size > 1 << 20 {
                return false;
            }
            let Some(piece) = raw.get(at + 8..at + 8 + size) else { break };
            at += 8 + size;
            let space = piece.iter().position(|b| *b == b' ').unwrap_or(piece.len());
            let Some(when) = std::str::from_utf8(&piece[..space]).ok().and_then(nanos) else { return false };
            let text = piece.get(space + 1..).unwrap_or_default();
            let (when, mut line) = self.open[usize::from(head[0]) - 1].take().unwrap_or((when, vec![]));
            line.extend_from_slice(&text[..text.len().min(MAX_OPEN.saturating_sub(line.len()))]);
            match text.ends_with(b"\n") {
                true => self.line(when, &line, lines),
                false => self.open[usize::from(head[0]) - 1] = Some((when, line)),
            }
        }
        self.raw = raw[at..].to_vec();
        true
    }

    fn line(&mut self, at: i64, line: &[u8], lines: &mut Vec<(i64, String)>) {
        if at <= self.tail.last && self.tail.again > 0 {
            self.tail.again -= 1;
            return;
        }
        self.tail.again = 0;
        // Never back in time, also when the clock of the server was set or a line of stderr came in between: searches and
        // the place to go on rely on the order.
        self.tail.last = at.max(self.tail.last);
        let text = scrub(&String::from_utf8_lossy(line.trim_ascii_end()), self.secrets.iter());
        let cut = String::from_utf8_lossy(&text.as_bytes()[..text.len().min(MAX_LINE)]).replace('\n', " ");
        lines.push((self.tail.last, cut));
    }

    fn store(&mut self, lines: &[(i64, String)]) -> io::Result<()> {
        let Some((from, _)) = lines.first() else { return Ok(()) };
        let text: String = lines.iter().map(|(at, text)| format!("{at} {text}\n")).collect();
        let fits = |(first, size): &(i64, u64)| size + text.len() as u64 <= MAX_FILE && from - first < MAX_SPAN;
        let (first, size) = match self.tail.file.filter(fits) {
            Some(file) => file,
            None => {
                private_dir(&self.dir)?;
                prune(&self.dir, MAX_APP);
                (*from, 0)
            }
        };
        // Opened each time, so that a file which was removed meanwhile comes back instead of growing unseen.
        OpenOptions::new().create(true).append(true).mode(0o600).open(path(&self.dir, &self.source, first))?.write_all(text.as_bytes())?;
        self.tail.file = Some((first, size + text.len() as u64));
        Ok(())
    }
}

/// Removes files whose last line is older than KEEP, then the oldest until `most` bytes are left.
fn prune(dir: &Path, most: u64) {
    let mut all: Vec<(SystemTime, u64, PathBuf)> = files(dir).into_iter().filter_map(|(_, _, p)| fs::metadata(&p).ok().and_then(|m| Some((m.modified().ok()?, m.len(), p)))).collect();
    all.sort_by_key(|(at, ..)| std::cmp::Reverse(*at));
    let mut sum = 0;
    for (at, size, path) in all {
        sum += size;
        if sum > most || at.elapsed().is_ok_and(|age| age > KEEP) {
            let _ = fs::remove_file(path);
        }
    }
}

/// Twice what a pull needs, so that logs never take the room of a deploy.
fn roomy(free: u64, all: u64) -> bool {
    free >= 2 * MIN_FREE && free >= all / 10
}

impl Logs {
    pub fn new(state: &Path) -> io::Result<Self> {
        let bell = UnixStream::pair()?;
        bell.0.set_nonblocking(true)?;
        bell.1.set_nonblocking(true)?;
        Ok(Self { root: state.join("logs"), streams: Mutex::default(), bell, search: Mutex::default() })
    }

    /// Follows the container of a job that was just started, because it may end and be removed before the next look.
    pub fn follow(&self, app: &str, job: &str) {
        if !self.room() {
            return;
        }
        if let Ok(Some(c)) = docker::find(app, job) {
            self.open(&c);
            // A full bell already rings.
            let _ = (&self.bell.1).write(&[1]);
        }
    }

    /// Deletes what an app wrote.
    pub fn forget(&self, app: &str) {
        let mut streams = lock(&self.streams);
        let dir = self.root.join(app);
        streams.retain(|_, s| s.dir != dir);
        if let Err(e) = fs::remove_dir_all(&dir).or_else(|e| if e.kind() == ErrorKind::NotFound { Ok(()) } else { Err(e) }) {
            eprintln!("the logs of {app} stay for {} days ({e})", KEEP.as_secs() / 86_400);
        }
    }

    fn room(&self) -> bool {
        enough_disk(self.root.parent().unwrap_or(&self.root), roomy).is_ok()
    }

    /// False when it has to be tried again.
    fn open(&self, c: &Listed) -> bool {
        let (Some(app), Some(source)) = (c.label(docker::APP).filter(|a| check::name(a)), c.label(docker::JOB).and_then(source)) else { return true };
        // Held all the time: two streams of one container would store its lines twice.
        let mut streams = lock(&self.streams);
        if streams.contains_key(&c.id) {
            return true;
        }
        let dir = self.root.join(app);
        let tail = match Tail::read(&dir, source) {
            Ok(tail) => tail,
            Err(e) => {
                eprintln!("the stored log of {app} cannot be read ({e})");
                return false;
            }
        };
        let from = tail.last.max((now() - KEEP.as_secs() as i64) * SECOND);
        // Without its values nothing could be hidden, so then nothing is stored.
        let Ok((setup, (raw, docker))) = docker::setup(&c.id).and_then(|setup| Ok((setup, docker::follow(&c.id, from)?))) else { return false };
        if !setup.mounts.iter().all(|m| m.r#type != "bind" || Path::new(&m.source).is_file()) {
            return false;
        }
        let mut stream = Stream { dir, source: source.into(), docker, raw, open: [None, None], secrets: secrets(&setup), tail };
        // What came together with the answer of Docker is in no socket any more, so nothing would wake the thread for it.
        if stream.take() {
            streams.insert(c.id.clone(), stream);
        }
        true
    }

    /// Follows what runs, and reads once what a stopped container still holds. `read` are the stopped ones that were read.
    /// Returns whether there was room.
    fn look(&self, read: &mut HashSet<String>) -> bool {
        if !self.room() {
            read.clear();
            lock(&self.streams).clear();
            return false;
        }
        let Ok(all) = docker::ours() else { return true };
        read.retain(|id| all.iter().any(|c| c.id == *id));
        for c in &all {
            let ended = !matches!(c.state.as_str(), "running" | "restarting" | "paused");
            if ended && read.contains(&c.id) {
                continue;
            }
            read.remove(&c.id);
            if self.open(c) && ended {
                read.insert(c.id.clone());
            }
        }
        true
    }

    fn sweep(&self) {
        for dir in fs::read_dir(&self.root).into_iter().flatten().flatten().map(|e| e.path()) {
            let _one = lock(&self.streams);
            prune(&dir, MAX_APP);
            // Only an empty one goes.
            let _ = fs::remove_dir(dir);
        }
    }

    fn run(&self) -> ! {
        let (mut looked, mut swept, mut read, mut room): (Option<Instant>, Option<Instant>, _, _) = (None, None, HashSet::new(), true);
        loop {
            if swept.is_none_or(|t| t.elapsed() >= SWEEP) {
                swept = Some(Instant::now());
                self.sweep();
            }
            if looked.is_none_or(|t| t.elapsed() >= LOOK) {
                looked = Some(Instant::now());
                let had = std::mem::replace(&mut room, self.look(&mut read));
                if had != room {
                    eprintln!("{}", if room { "logs are stored again" } else { "logs are not stored until 2 GB and 10% of the disk are free" });
                }
            }
            let watched = |fd: &UnixStream| libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let (ids, mut fds): (Vec<String>, Vec<_>) = lock(&self.streams).iter().map(|(id, s)| (id.clone(), watched(&s.docker))).unzip();
            fds.push(watched(&self.bell.0));
            let wait = LOOK.saturating_sub(looked.map_or(LOOK, |t| t.elapsed())).as_millis() as i32 + 1;
            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, wait) };
            let _ = (&self.bell.0).read(&mut [0; 64]);
            let mut any = false;
            for (id, _) in ids.iter().zip(&fds).filter(|(_, fd)| fd.revents != 0) {
                any = true;
                let mut streams = lock(&self.streams);
                if streams.get_mut(id).is_some_and(|s| !s.take()) {
                    streams.remove(id);
                }
            }
            if any {
                thread::sleep(PAUSE);
            }
        }
    }

    /// The newest lines first, and whether older ones match too. Lines of the same millisecond stay on one page, because
    /// the next page is asked by millisecond.
    pub fn find(&self, app: &str, find: &FindLogs) -> Result<(Vec<LogLine>, bool), String> {
        if !check::name(app) || find.text.chars().count() > 200 {
            return Err("The search is not valid.".into());
        }
        let _one = lock(&self.search);
        let (began, limit, want) = (Instant::now(), find.limit.clamp(1, 500) as usize, find.text.to_lowercase());
        let from = find.from.unwrap_or(0).max((now() - KEEP.as_secs() as i64) * 1000);
        let before = find.before.unwrap_or(i64::MAX);
        let mut sources: HashMap<String, Source> = HashMap::new();
        for (source, first, path) in files(&self.root.join(app)).into_iter().filter(|(_, first, _)| first / MILLI < before) {
            sources.entry(source).or_default().files.push((first, path));
        }
        let mut sources: Vec<Source> = sources.into_values().collect();
        let (mut found, mut size, mut seen): (Vec<LogLine>, usize, usize) = (vec![], 0, 0);
        loop {
            let Some((newest, s)) = sources.iter_mut().filter_map(|s| Some((s.newest()?, s))).max_by_key(|(at, _)| *at) else { return Ok((found, false)) };
            if newest / MILLI < from {
                return Ok((found, false));
            }
            seen += 1;
            if seen.is_multiple_of(1024) && began.elapsed() > SEARCH {
                return if found.is_empty() { Err("The search took too long. Choose a shorter time.".into()) } else { Ok((found, true)) };
            }
            let Some((at, text)) = s.next() else { continue };
            let at = at / MILLI;
            if at < from || at >= before || !want.is_empty() && !text.to_lowercase().contains(&want) {
                continue;
            }
            let line = LogLine { at, text };
            size += serde_json::to_string(&line).map_or(0, |t| t.len() + 1);
            let last = found.last().map(|l| l.at);
            if size > MAX_ANSWER {
                // The page ends before the millisecond that does not fit, when there is something else on it.
                if found.first().is_some_and(|f| f.at != at) {
                    found.retain(|l| l.at != at);
                }
                return Ok((found, true));
            }
            if found.len() >= limit && last != Some(at) {
                return Ok((found, true));
            }
            found.push(line);
        }
    }
}

/// The files of one source, read from the end, one in memory at a time.
#[derive(Default)]
struct Source {
    files: Vec<(i64, PathBuf)>,
    /// What is not read yet of the newest file.
    text: Option<String>,
    /// No line of the newest file is later: the first time of the file that was read before it, or when it was written.
    end: Option<i64>,
}

impl Source {
    /// The time of the next line, or while its file is not read yet, one that is not before it. None at the end.
    fn newest(&mut self) -> Option<i64> {
        loop {
            let Some(text) = &self.text else {
                let (_, path) = self.files.last()?;
                let written = || Some(fs::metadata(path).ok()?.modified().ok()?.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_nanos() as i64 + SECOND);
                return Some(*self.end.get_or_insert_with(|| written().unwrap_or(i64::MAX)));
            };
            match time(&text.as_bytes()[text.rfind('\n').map_or(0, |n| n + 1)..]) {
                Some(at) => return Some(at),
                // The start of the file, or a line that a crash broke.
                None => match text.rfind('\n') {
                    Some(n) => self.text.as_mut()?.truncate(n),
                    None => self.text = None,
                },
            }
            if self.text.is_none() {
                self.end = self.files.pop().map(|(first, _)| first);
            }
        }
    }

    /// The next line. None when it only read the next file.
    fn next(&mut self) -> Option<(i64, String)> {
        let Some(text) = &mut self.text else {
            // One that was removed meanwhile is empty.
            let bytes = self.files.last().and_then(|(_, path)| fs::read(path).ok()).unwrap_or_default();
            self.text = Some(String::from_utf8_lossy(&bytes).into_owned());
            return None;
        };
        let start = text.rfind('\n').map_or(0, |n| n + 1);
        let line = text.split_off(start);
        text.pop();
        let (at, line) = line.split_once(' ')?;
        Some((at.parse().ok()?, line.into()))
    }
}

impl Deployer {
    pub fn keep_logs(self: &Arc<Self>) {
        let d = self.clone();
        if let Err(e) = thread::Builder::new().name("log-store".into()).spawn(move || d.logs.run()) {
            eprintln!("the logs of the apps are not kept: {e}");
        }
    }

    pub fn find_logs(self: &Arc<Self>, ask: u32, app: String, find: FindLogs) {
        self.answer(move |d| match d.logs.find(&app, &find) {
            Ok((lines, more)) => FromDeployer::LogLines { ask, lines, more, error: None },
            Err(e) => FromDeployer::LogLines { ask, lines: vec![], more: false, error: Some(e) },
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A piece as Docker sends it, `at` nanoseconds after 2026-12-30 10:00.
    fn piece(kind: u8, at: u32, text: &str) -> Vec<u8> {
        let body = format!("2026-12-30T10:00:00.{at:09}Z {text}");
        [&[kind, 0, 0, 0][..], &(body.len() as u32).to_be_bytes(), body.as_bytes()].concat()
    }

    fn state(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("temuku-logs-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    /// A stream that goes on where the stored part ends, and the side of Docker.
    fn stream(root: &Path, source: &str) -> (Stream, UnixStream) {
        let (docker, other) = UnixStream::pair().unwrap();
        docker.set_nonblocking(true).unwrap();
        let dir = root.join("logs/shop");
        let tail = Tail::read(&dir, source).unwrap();
        (Stream { dir, source: source.into(), docker, raw: vec![], open: [None, None], secrets: vec!["s3cret-value".into(), "1234".into()], tail }, other)
    }

    fn texts(lines: &[LogLine]) -> Vec<&str> {
        lines.iter().map(|l| l.text.as_str()).collect()
    }

    fn put(root: &Path, source: &str, lines: &[(i64, &str)]) {
        let mut s = stream(root, source).0;
        s.store(&lines.iter().map(|(at, t)| (at * MILLI, t.to_string())).collect::<Vec<_>>()).unwrap();
    }

    #[test]
    fn logs_leave_room_for_a_deploy() {
        let gb = 1 << 30;
        assert!(roomy(2 * gb, 20 * gb) && roomy(10 * gb, 100 * gb));
        assert!(!roomy(2 * gb - 1, 10 * gb) && !roomy(9 * gb, 100 * gb), "a pull would still start");
    }

    #[test]
    fn sources_of_containers() {
        assert_eq!(["j12", "42", "j12-pre", "j12-cron-nightly-2"].map(source), [Some("j12"), Some("42"), Some("pre"), Some("cron-nightly-2")]);
        assert_eq!(["", "j12-", "j12-../x", "j12-a.b"].map(source), [None; 4]);
        assert_eq!(nanos("1970-01-02T00:00:00.000000007Z"), Some(86_400 * SECOND + 7));
        let setup = docker::Setup { env: vec!["URL=pg://a:password-1@db/x".into(), "KEY=-----BEGIN-----\nabcdefgh\n".into()], memory: 0, nano_cpus: 0, mounts: vec![] };
        let all = secrets(&setup);
        assert!(["pg://a:password-1@db/x", "password-1", "abcdefgh"].iter().all(|v| all.iter().any(|a| a == v)), "{all:?}");
        assert!(all.windows(2).all(|w| w[0].len() >= w[1].len()));
    }

    #[test]
    fn goes_on_without_a_gap_or_a_double() {
        let root = state("resume");
        let (mut s, mut docker) = stream(&root, "j1");
        let first = [piece(1, 1, "pw s3cret-value 1234\n"), piece(1, 5, "part "), piece(2, 6, "of stderr\n"), piece(1, 5, "whole\r\n"), piece(2, 9, "two\n"), piece(1, 9, "three\n")].concat();
        // In pieces that end anywhere.
        for part in first.chunks(7) {
            docker.write_all(part).unwrap();
            assert!(s.take());
        }
        let logs = Logs::new(&root).unwrap();
        let find = |f: FindLogs| logs.find("shop", &f).unwrap();
        let all = || FindLogs { limit: 100, ..Default::default() };
        let stored = ["three", "two", "part whole", "of stderr", "pw [hidden] 1234"];
        assert_eq!(texts(&find(all()).0), stored);
        let file = files(&root.join("logs/shop")).remove(0).2;
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&file).unwrap().permissions()) & 0o777, 0o600);

        // The deployer dies in the middle of a write. Docker says the lines of the last moment again, then the new ones.
        drop((s, docker));
        OpenOptions::new().append(true).open(&file).unwrap().write_all(b"17986248000000").unwrap();
        let (mut s, mut docker) = stream(&root, "j1");
        assert_eq!((s.tail.last % SECOND, s.tail.again), (9, 2));
        docker.write_all(&[piece(2, 9, "two\n"), piece(1, 9, "three\n"), piece(1, 9, "four\n"), piece(1, 10, "five, without an end")].concat()).unwrap();
        assert!(s.take());
        drop(docker);
        assert!(!s.take(), "the container ended");
        assert_eq!(texts(&find(all()).0), [&["five, without an end", "four"][..], &stored].concat());

        // Something that is not a log of Docker ends the stream and stores nothing.
        let (mut s, mut docker) = stream(&root, "j2");
        docker.write_all(b"HTTP/1.1 500 what is this\r\n").unwrap();
        assert!(!s.take() && files(&root.join("logs/shop")).len() == 1);
        logs.forget("shop");
        logs.forget("shop");
        assert!(!root.join("logs/shop").exists() && find(all()) == (vec![], false));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_long_line_is_cut_after_its_values_are_hidden() {
        let root = state("long");
        let (mut s, mut docker) = stream(&root, "j1");
        let long = format!("{}s3cret-value{}", "x".repeat(MAX_LINE - 4), "y".repeat(5000));
        let (a, b) = long.split_at(MAX_LINE + 2);
        let all = [piece(1, 1, a), piece(1, 1, b), piece(1, 1, "\n")].concat();
        // On a thread, because a socket takes less than this at once.
        let writer = thread::spawn(move || docker.write_all(&all).map(|()| docker));
        while s.tail.last == 0 {
            assert!(s.take());
        }
        writer.join().unwrap().unwrap();
        let line = Logs::new(&root).unwrap().find("shop", &FindLogs { limit: 1, ..Default::default() }).unwrap().0.remove(0);
        assert!(line.text.len() == MAX_LINE && line.text.ends_with("x[hid"), "{}", &line.text[MAX_LINE - 20..]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn searches_over_versions_page_by_page() {
        let root = state("find");
        let start = now() * 1000 - 10_000;
        put(&root, "j1", &[(start, "one GET /a"), (start + 5, "two get /b"), (start + 9, "old, while the new one starts")]);
        put(&root, "j2", &[(start + 7, "three"), (start + 10, "four A"), (start + 10, "four B"), (start + 10, "four C"), (start + 12, "five Get Ünï")]);
        put(&root, "cron-x", &[(start + 6, "tick")]);
        // Older than what is kept, in a file that was written now.
        put(&root, "j0", &[(start - 8 * 86_400_000, "get of last week")]);
        let logs = Logs::new(&root).unwrap();
        let find = |f: FindLogs| logs.find("shop", &f).unwrap();
        let ask = |text: &str, limit| FindLogs { text: text.into(), limit, ..Default::default() };
        let all = ["five Get Ünï", "four C", "four B", "four A", "old, while the new one starts", "three", "tick", "two get /b", "one GET /a"];
        assert_eq!(texts(&find(ask("", 500)).0), all);
        assert_eq!(texts(&find(ask("gEt", 500)).0), ["five Get Ünï", "two get /b", "one GET /a"]);
        assert_eq!(texts(&find(ask("ÜNÏ", 500)).0), ["five Get Ünï"]);
        assert_eq!(texts(&find(FindLogs { from: Some(start + 5), before: Some(start + 7), ..ask("", 9) }).0), ["tick", "two get /b"]);

        // Two on a page, but the lines of one millisecond stay together.
        let (mut pages, mut before) = (vec![], None);
        loop {
            let (lines, more) = find(FindLogs { before, ..ask("", 2) });
            before = lines.last().map(|l| l.at);
            pages.push(lines);
            if !more {
                break;
            }
        }
        assert_eq!(pages.iter().map(Vec::len).collect::<Vec<_>>(), [4, 2, 2, 1]);
        assert_eq!(texts(&pages.concat()), all);
        assert!(logs.find("../shop", &ask("", 1)).is_err() && logs.find("shop", &ask(&"x".repeat(201), 1)).is_err());

        // An answer stays below the largest message, and the next page has the rest.
        let long = "\u{1b}".repeat(8000);
        put(&root, "j3", &(0..40).map(|n| (start + 20 + n / 3, long.as_str())).collect::<Vec<_>>());
        let (mut sizes, mut before) = (vec![], None);
        loop {
            let (lines, more) = find(FindLogs { before, ..ask("\u{1b}", 500) });
            assert!(serde_json::to_string(&lines).unwrap().len() <= MAX_ANSWER + 2);
            before = lines.last().map(|l| l.at);
            sizes.push(lines.len());
            if !more {
                break;
            }
        }
        assert!(sizes.len() > 2 && sizes.iter().sum::<usize>() == 40, "{sizes:?}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn old_files_and_too_many_bytes_go() {
        let root = state("prune");
        let start = now() * 1000 - 60_000;
        put(&root, "j1", &[(start, "a")]);
        put(&root, "j2", &[(start + 1, "b")]);
        put(&root, "j3", &[(start + 2, "c")]);
        let dir = root.join("logs/shop");
        let age = |source: &str, days: u64| {
            let path = files(&dir).into_iter().find(|(s, _, _)| s == source).unwrap().2;
            OpenOptions::new().append(true).open(path).unwrap().set_modified(SystemTime::now() - Duration::from_secs(days * 86_400)).unwrap();
        };
        age("j1", 8);
        age("j2", 6);
        let left = || files(&dir).into_iter().map(|(s, _, _)| s).collect::<Vec<_>>();
        prune(&dir, MAX_APP);
        assert_eq!(left(), ["j2", "j3"]);
        prune(&dir, fs::metadata(&files(&dir)[1].2).unwrap().len());
        assert_eq!(left(), ["j3"], "the oldest goes first");

        // A new file when one is full, or spans too long.
        let mut s = stream(&root, "j3").0;
        s.tail.file = s.tail.file.map(|(first, _)| (first, MAX_FILE));
        s.store(&[(start * MILLI + 5 * MILLI, "d".into())]).unwrap();
        s.store(&[(start * MILLI + 5 * MILLI + MAX_SPAN, "e".into())]).unwrap();
        assert_eq!(left().len(), 3);
        fs::remove_dir_all(root).unwrap();
    }
}
