//! Scheduled jobs. One thread sleeps until the next minute that a job is due; each run has a thread while it runs.
//! The minute is in cron.json of the app before the run starts, so a restart never runs a minute twice. Minutes that
//! passed while the deployer was down are not caught up.
use crate::{
    address::Addresses,
    docker::{self, Create, Mount, RestartPolicy},
    job::{certain, last_lines, lock, remove_labelled, Deployer},
    state::{self, Version},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, PoisonError},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use temuku_proto::{
    cron::Schedule,
    deploy::{check, CronJob, CronOutcome, CronRun, FromDeployer},
};

/// In the job label of a run, like `7-cron-nightly`, and so in the name of its container.
pub const LABEL: &str = "-cron-";
/// The longest sleep, in case the clock of the server was set.
const LONGEST: Duration = Duration::from_secs(3600);
/// Of the runs that a hello repeats, so that it stays far below the largest message.
const MAX_REPEATED: usize = 300;

#[derive(Default)]
pub struct Cron {
    /// App and job of every run that goes on.
    pub(crate) running: Mutex<HashSet<(String, String)>>,
    /// cron.json is changed by the scheduler and by the runs.
    book: Mutex<()>,
    wake: (Mutex<bool>, Condvar),
}

impl Cron {
    /// The jobs may have changed.
    pub fn wake(&self) {
        *lock(&self.wake.0) = true;
        self.wake.1.notify_one();
    }

    /// Whether a job of the app runs, or is about to.
    pub fn runs(&self, app: &str) -> bool {
        lock(&self.running).iter().any(|(a, _)| a == app)
    }

    fn sleep(&self, time: Duration) {
        let (woken, bell) = &self.wake;
        let woken = bell.wait_timeout_while(lock(woken), time.min(LONGEST), |w| !*w);
        *woken.unwrap_or_else(PoisonError::into_inner).0 = false;
    }
}

/// cron.json of an app.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Book {
    /// The last minute that each job was due in, counted from 1970.
    ran: BTreeMap<String, i64>,
    /// When the runs that go on started. After a crash they count as failed.
    going: BTreeMap<String, i64>,
    /// The last run of each job that ended, said again in the next hello.
    last: BTreeMap<String, CronRun>,
}

fn read(folder: &Path) -> Book {
    fs::read(folder.join("cron.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn write(folder: &Path, book: &Book) -> std::io::Result<()> {
    state::replace(&folder.join("cron.json"), &folder.join("cron.tmp"), &serde_json::to_vec(book)?, 0o600)
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

pub fn now() -> i64 {
    now_ms() / 1000
}

impl Deployer {
    fn folder(&self, app: &str) -> PathBuf {
        self.cfg.state.join("apps").join(app)
    }

    /// Ends what a restart cut off, then follows the schedule on a thread of its own.
    pub fn schedule(self: &Arc<Self>) {
        let d = self.clone();
        let spawned = thread::Builder::new().name("cron".into()).spawn(move || {
            d.cron_recover();
            let mut cleaned = 0;
            loop {
                let minute = now() / 60;
                let mut next = d.cron_tick(minute);
                if d.cfg.weekly_cleanup {
                    next = next.into_iter().chain(d.weekly(minute, &mut cleaned)).min();
                }
                d.cron.sleep(next.map_or(LONGEST, |m| Duration::from_millis((m * 60_000 - now_ms()).max(0) as u64)));
            }
        });
        if let Err(e) = spawned {
            eprintln!("scheduled jobs cannot run: {e}");
        }
    }

    /// Starts what is due in this minute, counted from 1970 in UTC. Returns the next minute that something is due in.
    pub fn cron_tick(self: &Arc<Self>, minute: i64) -> Option<i64> {
        let mut next: Option<i64> = None;
        for app in state::apps(&self.cfg.state) {
            let Some(version) = state::load(&self.folder(&app)).ok().and_then(|s| s.current) else { continue };
            for job in &version.cron {
                let Some(schedule) = Schedule::parse(&job.schedule) else { continue };
                if schedule.matches(minute) {
                    self.cron_start(&app, &version, job, Some(minute));
                }
                next = next.into_iter().chain(schedule.next(minute)).min();
            }
        }
        next
    }

    /// A run that somebody asked for. Skipped while one runs.
    pub fn cron_now(self: &Arc<Self>, app: &str, name: &str) {
        if !check::name(app) || !check::name(name) {
            return;
        }
        let version = state::load(&self.folder(app)).ok().and_then(|s| s.current);
        match version.as_ref().and_then(|v| Some((v, v.cron.iter().find(|j| j.name == name)?))) {
            Some((version, job)) => self.cron_start(app, version, job, None),
            None => {
                let log = "It is not a job of the version that serves. Deploy first.".into();
                self.hub.send(&FromDeployer::Cron(CronRun { app: app.into(), name: name.into(), started: now(), secs: 0, outcome: CronOutcome::Skipped, exit_code: None, log }));
            }
        }
    }

    /// `minute` for a run of the schedule, of which there is one per minute; None for one that somebody asked for.
    fn cron_start(self: &Arc<Self>, app: &str, version: &Version, job: &CronJob, minute: Option<i64>) {
        let (folder, started, key) = (self.folder(app), now(), (app.to_string(), job.name.clone()));
        let run = |outcome, log: &str| CronRun { app: app.into(), name: job.name.clone(), started, secs: 0, outcome, exit_code: None, log: log.into() };
        let (free, restoring) = {
            let _book = lock(&self.cron.book);
            let mut book = read(&folder);
            if let Some(m) = minute {
                if book.ran.get(&job.name).is_some_and(|r| *r >= m) {
                    return;
                }
                book.ran.insert(job.name.clone(), m);
            }
            let known = |name: &String| version.cron.iter().any(|j| j.name == *name);
            book.ran.retain(|name, _| known(name));
            book.last.retain(|name, _| known(name));
            let mut free = lock(&self.cron.running).insert(key.clone());
            // Looked at after it was noted as running, as a restore does it the other way round: one of the two sees the other.
            let restoring = crate::archive::restoring(&self.cfg.state, app);
            if free && restoring {
                lock(&self.cron.running).remove(&key);
                free = false;
            }
            if free {
                book.going.insert(job.name.clone(), started);
            }
            if let Err(e) = write(&folder, &book) {
                // Without it a restart could run this minute again.
                eprintln!("{app}: the scheduled job {} does not run, because cron.json cannot be written ({e})", job.name);
                if free {
                    lock(&self.cron.running).remove(&key);
                }
                return;
            }
            (free, restoring)
        };
        if !free {
            let why = if restoring { "A volume of the app was being restored." } else { "The run before was still going." };
            return self.hub.send(&FromDeployer::Cron(run(CronOutcome::Skipped, why)));
        }
        self.hub.send(&FromDeployer::Cron(run(CronOutcome::Running, "")));
        let failed = run(CronOutcome::Failed, "");
        let (d, version, job) = (self.clone(), version.clone(), job.clone());
        #[cfg(test)]
        let socket = crate::fake::socket();
        let spawned = thread::Builder::new().name("cron-run".into()).spawn(move || {
            #[cfg(test)]
            crate::fake::set_socket(socket);
            let run = d.cron_run(&key.0, &version, &job, started);
            d.cron_end(run);
        });
        if let Err(e) = spawned {
            self.cron_end(CronRun { log: format!("The server cannot start it: {e}."), ..failed });
        }
    }

    /// In a container of the version that serves with its env, files, volumes, network and limits, but no name on the
    /// network and restart `no`. It is removed on every path; after a crash `cron_recover` removes it.
    pub(crate) fn cron_run(&self, app: &str, version: &Version, job: &CronJob, started: i64) -> CronRun {
        let label = format!("{}{LABEL}{}", version.job, job.name);
        let name = format!("temuku-{app}-{label}");
        let (limit, clock) = (Duration::from_secs(job.limit_secs.into()), Instant::now());
        let (mut secrets, mut made) = (vec![], false);
        let ran = (|| {
            let gone = || docker::Error::Refused { status: 404, message: "the container of the app is gone, deploy it again".into() };
            let serving = docker::find(app, &version.job)?.ok_or_else(gone)?;
            let setup = docker::setup(&serving.id)?;
            secrets = setup.secrets();
            remove_labelled(app, &label)?;
            let seat = self.turn();
            // Asked while nobody else starts anything: a removal of the app that began meanwhile looks for this container after
            // it wrote down that the app is gone.
            if state::load(&self.folder(app))?.current.is_none() {
                return Err(gone());
            }
            self.make(&seat, &name, app, version, self.cron_container(app, version, job, &label, setup), &Addresses::new())?;
            made = true;
            docker::start(&name)?;
            drop(seat);
            self.logs.follow(app, &label);
            docker::wait(&name, limit)
        })();
        let (outcome, exit_code, why) = match ran {
            Ok(0) => (CronOutcome::Ok, Some(0), None),
            Ok(code) => (CronOutcome::Failed, Some(code), None),
            Err(_) if clock.elapsed() >= limit => (CronOutcome::TimeLimit, None, None),
            Err(e) => (CronOutcome::Failed, None, Some(format!("It could not run: {e}."))),
        };
        // Read before the container goes. A run over its time limit still runs here, and the removal ends it.
        let output = || last_lines(&name, secrets.iter()).chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        let log = why.unwrap_or_else(|| if made { output() } else { String::new() });
        if let Err(e) = certain(app, || remove_labelled(app, &label)) {
            eprintln!("{app}: the container {name} stays until the deployer starts again. {e}");
        }
        let secs = clock.elapsed().as_secs().min(u32::MAX.into()) as u32;
        CronRun { app: app.into(), name: job.name.clone(), started, secs, outcome, exit_code, log }
    }

    fn cron_container(&self, app: &str, version: &Version, job: &CronJob, label: &str, setup: docker::Setup) -> Create {
        // Only what the deployer made, as for every container of ours.
        let files = self.folder(app).join("files");
        let ours = |m: &Mount| if m.r#type == "volume" { m.source.starts_with(&format!("temuku-{app}-")) } else { Path::new(&m.source).starts_with(&files) };
        let mounts = setup.mounts.into_iter().filter(ours).collect();
        let mut create = self.create(app, label, version, self.host(RestartPolicy::NO, setup.memory, setup.nano_cpus, mounts), false);
        create.cmd = job.command.clone();
        create.env = setup.env;
        create
    }

    /// Stored first, then sent.
    fn cron_end(&self, run: CronRun) {
        let folder = self.folder(&run.app);
        {
            let _book = lock(&self.cron.book);
            let mut book = read(&folder);
            book.going.remove(&run.name);
            book.last.insert(run.name.clone(), run.clone());
            if let Err(e) = write(&folder, &book) {
                eprintln!("{}: the run of the scheduled job {} cannot be stored ({e})", run.app, run.name);
            }
        }
        if run.outcome != CronOutcome::Ok {
            // Without its output, which can hold anything.
            eprintln!("{}: the scheduled job {} ended: {:?}, exit code {:?}", run.app, run.name, run.outcome, run.exit_code);
        }
        let key = (run.app.clone(), run.name.clone());
        // Said before the next run of the job can start, so the hub never hears them the other way round.
        self.hub.send(&FromDeployer::Cron(run));
        lock(&self.cron.running).remove(&key);
    }

    /// Runs that a restart cut off: their containers go, and they count as failed.
    fn cron_recover(&self) {
        let left = certain("scheduled jobs", docker::ours).unwrap_or_default();
        for c in left.iter().filter(|c| c.label(docker::JOB).is_some_and(|j| j.contains(LABEL))) {
            if let Err(e) = docker::remove(&c.id) {
                eprintln!("the container {} of a scheduled job stays. {e}", c.name());
            }
        }
        for app in state::apps(&self.cfg.state) {
            let folder = self.folder(&app);
            let ended: Vec<CronRun> = {
                let _book = lock(&self.cron.book);
                let mut book = read(&folder);
                if book.going.is_empty() {
                    continue;
                }
                let log = "The deployer was restarted during the run, which ended it.";
                let ended: Vec<_> = std::mem::take(&mut book.going)
                    .into_iter()
                    .map(|(name, started)| CronRun { app: app.clone(), name, started, secs: (now() - started).clamp(0, u32::MAX.into()) as u32, outcome: CronOutcome::Failed, exit_code: None, log: log.into() })
                    .collect();
                book.last.extend(ended.iter().map(|r| (r.name.clone(), r.clone())));
                if let Err(e) = write(&folder, &book) {
                    eprintln!("{app}: cron.json cannot be written ({e})");
                }
                ended
            };
            ended.into_iter().for_each(|r| self.hub.send(&FromDeployer::Cron(r)));
        }
    }

    /// The last run of every job, newest first.
    pub fn cron_results(&self) -> Vec<CronRun> {
        let _book = lock(&self.cron.book);
        let mut all: Vec<CronRun> = state::apps(&self.cfg.state).iter().flat_map(|app| read(&self.folder(app)).last.into_values()).collect();
        all.sort_by_key(|r| -r.started);
        all.truncate(MAX_REPEATED);
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        fake::{container, Fake},
        live::Outbox,
        state::{Folder, State},
    };
    use serde_json::{json, Value};
    use temuku_proto::deploy::Restart;

    fn job(name: &str, command: &[&str], limit_secs: u32) -> CronJob {
        CronJob { name: name.into(), schedule: "* * * * *".into(), command: command.iter().map(|s| s.to_string()).collect(), limit_secs }
    }

    /// The app serves with job 1, an env value and a file.
    fn serving(jobs: Vec<CronJob>) -> Fake {
        let mut app = container("1", "temuku-shop-1", "running", "Up");
        let fake = Fake::start(vec![], |_| None);
        let file = fake.deployer.cfg.state.join("apps/shop/files/1/0");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "failed").unwrap();
        let mounts = json!([
            { "Type": "volume", "Source": "temuku-shop-data", "Target": "/data" },
            { "Type": "bind", "Source": file, "Target": "/etc/app.conf", "ReadOnly": true },
            { "Type": "bind", "Source": "/etc", "Target": "/host" },
        ]);
        app["Body"] = json!({ "Env": ["A=s3cret-value", "PATH=/bin"], "HostConfig": { "Memory": 64 << 20, "NanoCpus": 500_000_000, "Mounts": mounts } });
        fake.containers.lock().unwrap().push(app);
        let version = Version { job: "1".into(), image: "ghcr.io/acme/shop".into(), tag: "v1".into(), digest: "sha256:1".into(), spec: 0, stop_secs: 5, single: false, domains: vec![], restart: Restart::Always, cron: jobs, network: None, health: None };
        Folder::lock(&fake.deployer.cfg.state, "shop").unwrap().save(&State { current: Some(version), ..Default::default() }).unwrap();
        fake
    }

    #[test]
    fn no_run_starts_while_a_volume_is_restored() {
        let fake = serving(vec![job("tick", &["true"], 60)]);
        let note = fake.deployer.cfg.state.join("backup/restoring-shop");
        fs::create_dir_all(note.parent().unwrap()).unwrap();
        fs::write(&note, "{}").unwrap();
        fake.deployer.cron_tick(100);
        let runs = settled(&fake.deployer);
        assert_eq!((runs.len(), runs[0].outcome, runs[0].log.as_str()), (1, CronOutcome::Skipped, "A volume of the app was being restored."));
        assert_eq!(fake.containers.lock().unwrap().len(), 1);
        fs::remove_file(note).unwrap();
        fake.deployer.cron_tick(101);
        assert_eq!(settled(&fake.deployer).last().map(|r| r.outcome), Some(CronOutcome::Ok));
    }

    fn settled(d: &Deployer) -> Vec<CronRun> {
        let until = Instant::now() + Duration::from_secs(10);
        while !lock(&d.cron.running).is_empty() {
            assert!(Instant::now() < until, "a run does not end");
            thread::sleep(Duration::from_millis(20));
        }
        d.hub.sent().into_iter().filter_map(|m| if let FromDeployer::Cron(r) = m { Some(r) } else { None }).collect()
    }

    fn outcomes(runs: &[CronRun]) -> Vec<(&str, CronOutcome)> {
        runs.iter().map(|r| (r.name.as_str(), r.outcome)).collect()
    }

    fn left(fake: &Fake) -> usize {
        fake.containers.lock().unwrap().iter().filter(|c| c["Names"][0].as_str().unwrap().contains(LABEL)).count()
    }

    const MINUTE: i64 = 29_959_200;

    #[test]
    fn a_job_runs_once_a_minute_also_after_a_restart() {
        let fake = serving(vec![job("nightly", &["true"], 60)]);
        let d = &fake.deployer;
        assert_eq!(d.cron_tick(MINUTE), Some(MINUTE + 1));
        let runs = settled(d);
        assert_eq!(outcomes(&runs), [("nightly", CronOutcome::Running), ("nightly", CronOutcome::Ok)]);
        let ok = &runs[1];
        assert_eq!((ok.app.as_str(), ok.exit_code), ("shop", Some(0)));
        assert!(ok.log.ends_with("the password is [hidden] / [hidden]") && !ok.log.contains("s3cret"), "env and files are hidden: {}", ok.log);
        assert_eq!(left(&fake), 0, "removed after the run");

        assert_eq!(d.cron_tick(MINUTE), Some(MINUTE + 1));
        assert!(settled(d).is_empty(), "the same minute runs once");
        let again = Arc::new(Deployer::new(d.cfg.clone(), Outbox::new().unwrap()));
        again.cron_tick(MINUTE);
        assert!(settled(&again).is_empty(), "also after a restart");
        again.cron_tick(MINUTE + 1);
        assert_eq!(outcomes(&settled(&again)), [("nightly", CronOutcome::Running), ("nightly", CronOutcome::Ok)]);
        assert_eq!(again.cron_results().len(), 1);
    }

    #[test]
    fn the_run_has_the_container_of_the_app_but_no_name_and_no_host_path() {
        let fake = serving(vec![]);
        let setup = docker::setup("id-1").unwrap();
        let v = serde_json::to_value(fake.deployer.cron_container("shop", &state::load(&fake.deployer.folder("shop")).unwrap().current.unwrap(), &job("nightly", &["rake", "cleanup"], 60), "1-cron-nightly", setup)).unwrap();
        let h = &v["HostConfig"];
        assert_eq!((&v["Image"], &v["Cmd"], &v["Env"]), (&json!("ghcr.io/acme/shop@sha256:1"), &json!(["rake", "cleanup"]), &json!(["A=s3cret-value", "PATH=/bin"])));
        assert_eq!((&h["RestartPolicy"]["Name"], &h["Memory"], &h["NanoCpus"], &h["CapDrop"]), (&json!("no"), &json!(64 << 20), &json!(500_000_000), &json!(["ALL"])));
        let targets: Vec<&Value> = h["Mounts"].as_array().unwrap().iter().map(|m| &m["Target"]).collect();
        assert_eq!(targets, [&json!("/data"), &json!("/etc/app.conf")], "never /etc of the server");
        let network = v["NetworkingConfig"]["EndpointsConfig"].as_object().unwrap().values().next().unwrap();
        assert_eq!((&v["Labels"]["temuku.job"], &network["Aliases"]), (&json!("1-cron-nightly"), &json!([])));
    }

    #[test]
    fn a_run_that_is_still_going_is_skipped_and_the_time_limit_ends_it() {
        let fake = serving(vec![job("slow", &["sleep"], 1)]);
        let d = &fake.deployer;
        d.cron_tick(MINUTE);
        d.cron_tick(MINUTE + 1);
        d.cron_now("shop", "slow");
        let runs = settled(d);
        assert_eq!(outcomes(&runs), [("slow", CronOutcome::Running), ("slow", CronOutcome::Skipped), ("slow", CronOutcome::Skipped), ("slow", CronOutcome::TimeLimit)]);
        assert!(runs[3].secs >= 1 && runs[3].exit_code.is_none() && left(&fake) == 0, "{runs:?}");
        assert_eq!(read(&d.folder("shop")).ran["slow"], MINUTE + 1, "a skipped minute is not tried again");
    }

    #[test]
    fn a_failure_and_a_restart_in_the_middle_count_as_failed() {
        let fake = serving(vec![job("broken", &["false"], 60)]);
        let d = &fake.deployer;
        d.cron_now("shop", "broken");
        let runs = settled(d);
        assert_eq!((runs[1].outcome, runs[1].exit_code), (CronOutcome::Failed, Some(1)));
        d.cron_now("shop", "gone");
        assert!(settled(d)[0].log.contains("Deploy first"));

        // Killed in the middle: its container is still there.
        let mut book = read(&d.folder("shop"));
        book.going.insert("broken".into(), now() - 30);
        write(&d.folder("shop"), &book).unwrap();
        fake.containers.lock().unwrap().push(json!({ "Id": "id-x", "Names": ["/temuku-shop-1-cron-broken"], "State": "running", "Status": "Up",
            "Labels": { docker::APP: "shop", docker::JOB: "1-cron-broken", docker::MANAGED: "true" } }));
        d.cron_recover();
        let runs = settled(d);
        assert!(runs.len() == 1 && runs[0].outcome == CronOutcome::Failed && runs[0].log.contains("restarted") && runs[0].secs >= 30, "{runs:?}");
        assert!(left(&fake) == 0 && read(&d.folder("shop")).going.is_empty());
        assert_eq!(d.cron_results()[0].log, runs[0].log, "said again in the next hello");
    }

    #[test]
    fn the_next_minute_is_the_soonest_of_all_jobs() {
        let fake = serving(vec![CronJob { schedule: "0 3 * * *".into(), ..job("a", &["true"], 60) }, CronJob { schedule: "*/5 * * * *".into(), ..job("b", &["true"], 60) }]);
        // 2026-12-18 10:07 UTC
        let minute = 1_797_552_000 / 60 + 10 * 60 + 7;
        assert_eq!(fake.deployer.cron_tick(minute), Some(minute + 3));
        assert!(settled(&fake.deployer).is_empty());
    }
}
