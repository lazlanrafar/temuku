//! Looks at the apps while they serve: the health path that their deploy asked, or without one Docker's own health check,
//! and whether the container is started again and again. It only tells the hub, which decides about an alert.
use crate::{
    archive,
    cron::now,
    docker,
    job::{lock, Deployer},
    network,
    route,
    state::{self, Folder, Version},
    web,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use temuku_proto::deploy::{Failing, Job};

const EVERY: Duration = Duration::from_secs(30);
const TIMEOUT: Duration = Duration::from_secs(5);
/// Every one of them is a thread.
const AT_ONCE: usize = 8;
/// In a row, before an app that does not answer is failing. Also how many restarts make a loop.
const TIMES: u32 = 3;
/// After a restart: a container that ran for this long has settled, and what was before does not count.
const SETTLED: i64 = 300;
/// The longest that Docker itself waits before it starts a container again.
const LONGEST_WAIT: i64 = 60;

#[derive(Default)]
pub struct Health {
    known: Mutex<HashMap<String, Known>>,
}

/// What was seen of the container that serves one app.
#[derive(Default)]
struct Known {
    job: String,
    misses: u32,
    first_miss: i64,
    /// Docker's own count and start time at the last look.
    count: u32,
    started: i64,
    /// Since it last settled: how often it was started again, and the longest time between two starts.
    restarts: u32,
    gap: i64,
    code: String,
    failing: Option<Failing>,
}

/// One question to a health path. A redirect is fine and not followed. Also says what came back.
pub fn ask(address: Option<String>, port: u16, path: &str, domains: &[String]) -> (bool, String) {
    let host = domains.first().map_or("localhost".into(), |d| route::proof_host(d));
    let answer = address.ok_or("no address yet".to_string()).and_then(|ip| web::get(&format!("{ip}:{port}"), false, &host, path, TIMEOUT));
    (matches!(answer, Ok(200..=399)), format!("{path} on port {port}: {}", answer.map_or_else(|e| e, |status| format!("status {status}"))))
}

impl Known {
    /// `answer` is that of the health path, None without one.
    fn judge(&mut self, c: &docker::Container, answer: Option<(bool, String)>, now: i64) {
        let started = docker::unix(&c.state.started_at).unwrap_or(now);
        if c.restart_count < self.count {
            // Only a start by hand sets Docker's count back.
            *self = Self { job: std::mem::take(&mut self.job), ..Self::default() };
        }
        if self.restarts > 0 {
            self.gap = self.gap.max(started - self.started);
        }
        self.restarts += c.restart_count - self.count;
        (self.count, self.started) = (c.restart_count, started);
        // Docker forgets the code as soon as it starts the container again.
        if c.state.exit_code != 0 {
            self.code = format!(", with exit code {}", c.state.exit_code);
        }
        let up = now - started;
        if up >= SETTLED && !c.state.restarting {
            (self.restarts, self.gap) = (0, 0);
        }
        // Between two crashes it looks well, so it has to run clearly longer than it did before the last ones.
        let looping = self.restarts >= TIMES && (c.state.restarting || up < LONGEST_WAIT.max(2 * self.gap));
        self.misses = match &answer {
            Some((false, _)) => self.misses + 1,
            _ => 0,
        };
        if self.misses == 1 {
            self.first_miss = now;
        }
        let why = match answer {
            _ if looping => Some(format!("the container keeps stopping{}", self.code)),
            Some((false, why)) if self.misses >= TIMES => Some(why),
            // Docker already asked several times.
            None if c.state.health.as_ref().is_some_and(|h| h.status == "unhealthy") => Some("its own health check says unhealthy".into()),
            _ => None,
        };
        let since = self.failing.as_ref().map_or(if self.misses > 0 { self.first_miss } else { now }, |f| f.since);
        self.failing = why.map(|why| Failing { why, since });
    }
}

impl Deployer {
    /// On a thread of its own, for as long as the deployer runs.
    pub fn watch_health(self: &Arc<Self>) {
        let d = self.clone();
        let spawned = thread::Builder::new().name("health".into()).spawn(move || loop {
            let start = Instant::now();
            d.health_tick();
            thread::sleep(EVERY.saturating_sub(start.elapsed()));
        });
        if let Err(e) = spawned {
            eprintln!("the health of apps is only looked at during a deploy: {e}");
        }
    }

    /// Why the version of `job` that serves `app` fails.
    pub fn failing(&self, app: &str, job: &Job) -> Option<Failing> {
        lock(&self.health.known).get(app).filter(|k| k.job == job.0)?.failing.clone()
    }

    /// Looks at every app once. Each thread takes the next app when it is done, so a slow one holds up only its own.
    fn health_tick(&self) {
        let apps = state::apps(&self.cfg.state);
        lock(&self.health.known).retain(|app, _| apps.contains(app));
        let threads = AT_ONCE.min(apps.len());
        let queue = Mutex::new(apps.into_iter());
        let next = || lock(&queue).next();
        #[cfg(test)]
        let socket = &crate::fake::socket();
        thread::scope(|s| {
            let work = || {
                #[cfg(test)]
                crate::fake::set_socket(socket.clone());
                while let Some(app) = next() {
                    self.look_after(&app);
                }
            };
            let spawned: Vec<_> = (0..threads).map(|_| thread::Builder::new().name("health-app".into()).spawn_scoped(s, work)).collect();
            spawned.into_iter().flatten().for_each(|t| drop(t.join()));
        });
    }

    fn look_after(&self, app: &str) {
        let Some(version) = self.at_rest(app) else { return };
        let standing = || archive::pausing(&self.cfg.state).iter().any(|a| a == app);
        let before = standing();
        let c = match docker::inspect(&route::container(app, &version.job, version.single)) {
            Ok(Some(c)) if c.state.running || c.state.restarting => c,
            // Stopped or gone, which is not for us to tell.
            Ok(_) => return drop(lock(&self.health.known).remove(app)),
            // What nobody knows changes nothing.
            Err(_) => return,
        };
        // For a backup of its volumes, and only for a moment.
        if c.state.paused && (before || standing()) {
            return;
        }
        let answer = version.health.as_ref().filter(|_| !c.state.paused).map(|(port, path)| ask(c.address(&network::of(&self.cfg, version.network.as_ref())), *port, path, &version.domains));
        // A job that began meanwhile may be why there was no answer.
        if self.at_rest(app).is_none_or(|v| v.job != version.job) {
            return;
        }
        let mut known = lock(&self.health.known);
        let k = known.entry(app.into()).or_default();
        if k.job != version.job.0 {
            *k = Known { job: version.job.0, ..Known::default() };
        }
        let before = k.failing.clone();
        match c.state.paused {
            true => k.failing = Some(Failing { why: "its container is paused".into(), since: k.failing.as_ref().map_or(now(), |f| f.since) }),
            false => k.judge(&c, answer, now()),
        }
        if k.failing != before {
            eprintln!("{app}: {}", k.failing.as_ref().map_or("works again".into(), |f| format!("is failing, {}", f.why)));
            self.hub.wake();
        }
    }

    /// The version that serves, while no job of the app goes on.
    fn at_rest(&self, app: &str) -> Option<Version> {
        let state = Folder::try_lock(&self.cfg.state, app).ok()??.load().ok()?;
        state.current.filter(|_| state.next.is_none())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        fake::{container, Fake},
        state::State,
    };
    use serde_json::{json, Value};
    use std::io::{Read, Write};
    use temuku_proto::deploy::{AppStatus, Restart};

    const T0: i64 = 1_735_689_600;

    /// As Docker writes it, `at` seconds after 2025-01-01T00:00:00Z.
    fn seen(restarts: u32, at: i64, state: Value) -> docker::Container {
        let mut all = json!({ "Running": true, "Restarting": false, "ExitCode": 0, "StartedAt": format!("2025-01-01T{:02}:{:02}:{:02}.5Z", at / 3600, at / 60 % 60, at % 60) });
        all.as_object_mut().unwrap().extend(state.as_object().unwrap().clone());
        serde_json::from_value(json!({ "RestartCount": restarts, "State": all, "NetworkSettings": { "Networks": null } })).unwrap()
    }

    #[test]
    fn three_misses_in_a_row_fail_and_one_answer_ends_it() {
        let c = seen(0, 0, json!({}));
        let mut k = Known::default();
        let mut look = |at: i64, ok: bool, why: &str| {
            k.judge(&c, Some((ok, why.into())), T0 + at);
            k.failing.clone().map(|f| (f.why, f.since - T0))
        };
        assert_eq!(look(1000, false, "a"), None);
        assert_eq!(look(1030, true, ""), None);
        assert_eq!((look(1060, false, "b"), look(1090, false, "b")), (None, None), "an answer in between starts the count again");
        assert_eq!(look(1120, false, "status 502"), Some(("status 502".into(), 1060)), "since the first miss");
        assert_eq!(look(1150, false, "no answer in time"), Some(("no answer in time".into(), 1060)));
        assert_eq!(look(1180, true, ""), None);
    }

    #[test]
    fn a_restart_loop_fails_also_between_two_crashes_and_a_short_one_does_not() {
        let why = Some("the container keeps stopping, with exit code 3".to_string());
        let judge = |k: &mut Known, c: docker::Container, at: i64| {
            k.judge(&c, None, T0 + at);
            k.failing.as_ref().map(|f| f.why.clone())
        };
        // It crashes every 100 seconds.
        let mut k = Known::default();
        for n in 0..3 {
            let start = 4000 + 100 * i64::from(n);
            assert_eq!(judge(&mut k, seen(n, start, json!({})), start + 40), None, "{n} restarts");
        }
        assert_eq!(judge(&mut k, seen(3, 4200, json!({ "Restarting": true, "ExitCode": 3 })), 4299), why);
        for at in [4301, 4330, 4390, 4499] {
            assert_eq!(judge(&mut k, seen(3, 4300, json!({})), at), why, "well for {} seconds is not yet settled", at - 4300);
        }
        assert_eq!(judge(&mut k, seen(3, 4300, json!({})), 4501), None, "it runs clearly longer than before");
        // An app that waits for its database after a boot: many restarts at once, then it works.
        let mut k = Known::default();
        assert!(judge(&mut k, seen(6, 10, json!({})), 12).is_some());
        assert_eq!(judge(&mut k, seen(6, 10, json!({})), 72), None);
        // Restarts of long ago do not count, and a start by hand begins anew.
        let mut k = Known::default();
        assert_eq!(judge(&mut k, seen(50, 0, json!({})), 9000), None);
        assert_eq!(judge(&mut k, seen(51, 9010, json!({})), 9012), None);
        assert!(judge(&mut k, seen(53, 9030, json!({})), 9031).is_some());
        assert_eq!(judge(&mut k, seen(0, 9040, json!({})), 9041), None);
    }

    #[test]
    fn without_a_health_path_the_health_check_of_docker_counts() {
        let mut k = Known::default();
        for (status, fails) in [("starting", false), ("unhealthy", true), ("healthy", false)] {
            k.judge(&seen(0, 0, json!({ "Health": { "Status": status } })), None, T0 + 1000);
            assert_eq!(k.failing.is_some(), fails, "{status}");
        }
        k.judge(&seen(0, 0, json!({ "Health": { "Status": "unhealthy" } })), Some((true, String::new())), T0 + 1000);
        assert_eq!(k.failing, None, "a health path decides alone, as in a deploy");
    }

    /// Answers with this status, or takes the question and says nothing.
    fn app(status: Option<u16>) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let mut open = vec![];
            for mut s in listener.incoming().flatten() {
                let _ = s.read(&mut [0; 1024]);
                match status {
                    Some(code) => drop(write!(s, "HTTP/1.1 {code} X\r\n\r\n")),
                    None => open.push(s),
                }
            }
        });
        port
    }

    #[test]
    fn a_slow_app_holds_up_no_other_and_a_job_is_left_alone() {
        let on = |name: &str, job: &str| {
            let mut c = container(job, &format!("temuku-{name}-{job}"), "running", "Up");
            c["Labels"][docker::APP] = json!(name);
            c["NetworkSettings"] = json!({ "Networks": { "temuku-net-x": { "IPAddress": "127.0.0.1", "DNSNames": null } } });
            c
        };
        let names = ["hangs", "bad", "good", "busy", "old"];
        let fake = Fake::start(names.iter().enumerate().map(|(i, n)| on(n, &i.to_string())).collect(), |_| None);
        let d = &fake.deployer;
        let ports = [app(None), app(Some(502)), app(Some(302)), app(Some(502)), app(Some(502))];
        for (i, name) in names.iter().enumerate() {
            let health = (*name != "old").then(|| (ports[i], "/health".to_string()));
            let version = Version { job: i.to_string().as_str().into(), image: "ghcr.io/acme/shop".into(), tag: "v1".into(), digest: "sha256:1".into(), spec: 0, stop_secs: 1, single: false, domains: vec![], restart: Restart::Always, cron: vec![], health, network: Some(serde_json::from_value(json!({ "name": "x" })).unwrap()) };
            Folder::lock(&d.cfg.state, name).unwrap().save(&State { current: Some(version), ..Default::default() }).unwrap();
        }
        let _job = Folder::lock(&d.cfg.state, "busy").unwrap();
        let start = Instant::now();
        for _ in 0..TIMES {
            d.health_tick();
        }
        assert!(start.elapsed() < TIMEOUT * (TIMES + 1), "{:?}", start.elapsed());
        let states = d.apps();
        let of = |name: &str| { let s = states.iter().find(|s| s.app == name).unwrap(); (s.status, s.failing.clone().map(|f| f.why)) };
        assert_eq!(of("hangs"), (AppStatus::Failing, Some(format!("/health on port {}: no answer in time", ports[0]))));
        assert_eq!(of("bad"), (AppStatus::Failing, Some(format!("/health on port {}: status 502", ports[1]))));
        for name in ["good", "busy", "old"] {
            assert_eq!(of(name), (AppStatus::Running, None), "{name}");
        }
        // Somebody stopped it: that is not for this to tell.
        fake.containers.lock().unwrap()[1]["State"] = json!("exited");
        d.health_tick();
        let seen = |name: &str| d.apps().into_iter().find(|s| s.app == name).map(|s| (s.status, s.failing.map(|f| f.why))).unwrap();
        assert_eq!(seen("bad"), (AppStatus::Stopped, None));
        // Paused for a backup, as its note says, and paused by somebody.
        fake.containers.lock().unwrap()[2]["State"] = json!("paused");
        let note = d.cfg.state.join("backup/paused-good");
        std::fs::create_dir_all(note.parent().unwrap()).unwrap();
        std::fs::write(&note, "id-2").unwrap();
        d.health_tick();
        assert_eq!(seen("good"), (AppStatus::Running, None));
        std::fs::remove_file(note).unwrap();
        assert_eq!(seen("good").0, AppStatus::Failing);
        d.health_tick();
        assert_eq!(seen("good"), (AppStatus::Failing, Some("its container is paused".into())));
        fake.containers.lock().unwrap()[2]["State"] = json!("running");
        d.health_tick();
        assert_eq!(seen("good"), (AppStatus::Running, None));
    }
}
