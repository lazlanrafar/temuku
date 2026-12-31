//! One job: the steps of a deploy, the way back, and what is left to do after a crash.
//! Every step is in `state.json` before it starts. What Docker or Traefik cannot tell is asked again, never guessed.
use crate::{
    address::{self, Addresses, Seat},
    archive,
    config::Config,
    cron::Cron,
    domains::Domains,
    health::{self, Health},
    docker::{self, Create, Endpoint, HostConfig, LogConfig, LogLimits, Mount, Networking, RestartPolicy},
    live::Outbox,
    log_store::Logs,
    login, network, route,
    state::{self, Folder, Next, State, Version},
    web,
};
use std::{
    collections::{BTreeMap, HashSet},
    ffi::CString,
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    io::Read,
    path::Path,
    sync::{atomic::{AtomicBool, AtomicUsize}, Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread::{self, sleep},
    time::{Duration, Instant},
};
use temuku_proto::deploy::{check, Action, AppState, AppStatus, FromDeployer, Job, JobResult, Spec, Step};
#[cfg(test)]
use temuku_proto::deploy::Restart;

const PULL_TIME: Duration = Duration::from_secs(15 * 60);
const AGAIN: Duration = Duration::from_secs(2);
const LAST_REQUESTS: Duration = Duration::from_millis(300);
const LATE: Duration = Duration::from_secs(10);
const MAX_PULLS: usize = 2;
const MAX_JOBS: usize = 32;
/// Of each app: the current version and four to roll back to.
pub const KEEP_IMAGES: usize = 5;
pub const MIN_FREE: u64 = 1 << 30;
/// An image can be many times larger than its download, so a pull ends when less than this is left.
const LAST_FREE: u64 = 512 << 20;
/// How long a version that was stopped is started again. Docker may need the room of the new one first.
const START_AGAIN: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 60 });
/// Every one of them is a thread.
const ASK_AT_ONCE: usize = 8;

pub struct Deployer {
    pub cfg: Config,
    pub hub: Outbox,
    pub(crate) running: Mutex<HashSet<Job>>,
    pulls: (Mutex<usize>, Condvar),
    /// One switch at a time, so that two apps cannot take the same domain at the same moment.
    switch: Mutex<()>,
    /// One at a time changes who is on which network.
    pub(crate) networks: Mutex<()>,
    pub cron: Cron,
    /// One cleanup at a time, and few questions about Docker.
    pub cleaning: Mutex<()>,
    pub asks: AtomicUsize,
    /// One backup at a time.
    pub backing: Mutex<()>,
    pub domains: Domains,
    pub health: Health,
    pub logs: Logs,
    /// The hub wants `traffic`.
    pub traffic: AtomicBool,
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Asks until Docker answers.
pub fn certain<T>(what: &str, mut ask: impl FnMut() -> docker::Result<T>) -> docker::Result<T> {
    let mut said = false;
    loop {
        match ask() {
            Err(docker::Error::Unreachable(e)) => {
                if !said {
                    eprintln!("{what}: Docker does not answer ({e}); trying again until it does");
                    said = true;
                }
                sleep(AGAIN);
            }
            other => return other,
        }
    }
}

fn text(e: docker::Error) -> String {
    e.to_string()
}

impl Deployer {
    pub fn new(cfg: Config, hub: Outbox) -> Self {
        let logs = Logs::new(&cfg.state).expect("a pair of sockets");
        Self { logs, traffic: AtomicBool::new(false), cfg, hub, running: Mutex::default(), pulls: Default::default(), switch: Mutex::default(), networks: Mutex::default(), cron: Cron::default(), cleaning: Mutex::default(), asks: AtomicUsize::new(0), backing: Mutex::default(), domains: Domains::default(), health: Health::default() }
    }

    /// Finishes or undoes what a crash or a reboot left, while the connection to the hub is already up.
    pub fn recover(self: &Arc<Self>) {
        for app in state::apps(&self.cfg.state) {
            let job = match state::load(&self.cfg.state.join("apps").join(&app)) {
                Ok(s) if s.next.is_some() || s.old.is_some() => s.next.map(|n| n.version.job),
                Ok(_) => continue,
                Err(e) => {
                    eprintln!("{app}: state.json cannot be read ({e}); the app keeps running, but cannot be deployed until that is repaired");
                    continue;
                }
            };
            lock(&self.running).extend(job.clone());
            let (d, name, mine) = (self.clone(), app.clone(), job.clone());
            let spawned = thread::Builder::new().name("recover".into()).spawn(move || {
                if let Ok(folder) = Folder::lock(&d.cfg.state, &app) {
                    if let Ok(mut state) = folder.load() {
                        d.settle(&folder, &mut state, &app);
                        d.leave();
                    }
                }
                if let Some(job) = mine {
                    lock(&d.running).remove(&job);
                }
            });
            if let Err(e) = spawned {
                eprintln!("{name}: what the last deploy left is looked at with the next job ({e})");
                lock(&self.running).retain(|j| Some(j) != job.as_ref());
            }
        }
    }

    pub fn run(self: &Arc<Self>, job: Job, app: String, action: Action) {
        if !check::name(&app) || !check::job(&job) {
            return self.hub.send(&FromDeployer::Done(failed(&job, "The name of the app is not valid.")));
        }
        {
            let mut running = lock(&self.running);
            if running.contains(&job) {
                return;
            }
            if running.len() >= MAX_JOBS {
                return self.hub.send(&FromDeployer::Done(failed(&job, "Too many jobs wait on this server. Try again later.")));
            }
            running.insert(job.clone());
        }
        let (d, mine) = (self.clone(), job.clone());
        let spawned = thread::Builder::new().name("job".into()).spawn(move || {
            d.work(&mine, &app, action);
            lock(&d.running).remove(&mine);
            d.hub.wake();
            // Now that the job let go of the app, a domain that leads here can get its certificate.
            d.check_domains(&app);
        });
        if let Err(e) = spawned {
            lock(&self.running).remove(&job);
            self.hub.send(&FromDeployer::Done(failed(&job, &format!("The server cannot start the job: {e}."))));
        }
    }

    pub(crate) fn work(&self, job: &Job, app: &str, action: Action) {
        let opened = Folder::lock(&self.cfg.state, app).and_then(|f| f.load().map(|s| (f, s)));
        let (folder, mut state) = match opened {
            Ok(both) => both,
            Err(e) => {
                let why = format!("The state of the app in {} cannot be read ({e}). Nothing was changed.", self.cfg.state.display());
                return self.hub.send(&FromDeployer::Done(failed(job, &why)));
            }
        };
        self.settle(&folder, &mut state, app);
        if let Some(last) = state.last.as_ref().filter(|l| l.job == *job) {
            return self.hub.send(&FromDeployer::Done(last.clone()));
        }
        // Only possible when the hub lost its newest data. Going on would replace the container that serves.
        if state.current.as_ref().is_some_and(|c| c.job == *job) {
            return self.hub.send(&FromDeployer::Done(failed(job, "This job number was used before. Deploy again.")));
        }
        let result = match action {
            Action::Deploy(spec) => {
                self.deploy(&folder, &mut state, job, app, &spec);
                return self.leave();
            }
            Action::Remove { data } => self.remove(&folder, &mut state, job, app, data),
            other => self.control(&mut state, job, app, other),
        };
        self.finish(&folder, &mut state, result.unwrap_or_else(|why| failed(job, &why)));
        self.leave();
    }

    /// Stored first, then sent.
    fn finish(&self, folder: &Folder, state: &mut State, result: JobResult) {
        state.last = Some(result.clone());
        if let Err(e) = folder.save(state) {
            eprintln!("job {}: the result cannot be stored: {e}", result.job);
        }
        // Over, although the old version may still have to stop.
        lock(&self.running).remove(&result.job);
        self.hub.wake();
        // Its scheduled jobs may have changed.
        self.cron.wake();
        eprintln!("job {}: {}", result.job, result.message);
        self.hub.send(&FromDeployer::Done(result));
    }

    fn step(&self, folder: &Folder, state: &mut State, job: &Job, step: Step) -> Result<(), String> {
        if let Some(next) = &mut state.next {
            next.step = step;
        }
        folder.save(state).map_err(|e| format!("The step cannot be written to the disk ({e})."))?;
        self.hub.send(&FromDeployer::Step { job: job.clone(), step });
        Ok(())
    }

    fn deploy(&self, folder: &Folder, state: &mut State, job: &Job, app: &str, spec: &Spec) {
        match self.attempt(folder, state, job, app, spec) {
            Ok(warnings) if state.next.is_some() => self.commit(folder, state, app, warnings, ""),
            Ok(warnings) => {
                let digest = state.current.as_ref().map(|c| c.digest.clone());
                let runtime = state.current.as_ref().and_then(|c| docker::runtime(&c.image, &c.digest));
                let message = format!("{app} {} already runs like this. Nothing was replaced.", spec.tag);
                self.finish(folder, state, JobResult { runtime, job: job.clone(), ok: true, message, digest, warnings });
            }
            Err(why) => {
                let (serves, warnings) = self.undo(folder, state, app);
                let stop = if why.ends_with('.') { "" } else { "." };
                let mut result = failed(job, &format!("{why}{stop} {serves}"));
                result.warnings = warnings;
                self.finish(folder, state, result);
            }
        }
        self.drain(folder, state, app);
    }

    /// Everything up to the moment the new version serves. With an error `undo` goes back from any point.
    fn attempt(&self, folder: &Folder, state: &mut State, job: &Job, app: &str, spec: &Spec) -> Result<Vec<String>, String> {
        let cfg = &self.cfg;
        allowed(cfg, app, spec)?;
        self.domains_free(app, spec)?;
        let net = network::of(cfg, spec.network.as_ref());
        if state.current.as_ref().is_none_or(|c| network::of(cfg, c.network.as_ref()) != net) {
            name_free(app, &net)?;
        }

        self.step(folder, state, job, Step::Pulling)?;
        let login = login::header(&spec.image)?;
        let digest = match &spec.digest {
            Some(d) => d.clone(),
            None => docker::resolve(&spec.image, &spec.tag, &login).map_err(|e| {
                let what = if e.missing() { "was not found" } else { "could not be looked up in its registry" };
                format!("{}:{} {what}. {e}.", spec.image, spec.tag)
            })?,
        };
        let image = match docker::image(&spec.image, &digest) {
            Err(e) if e.missing() => {
                self.pull(spec, &digest, &login)?;
                docker::image(&spec.image, &digest).map_err(text)?
            }
            found => found.map_err(text)?,
        };
        let print = fingerprint(spec);
        let version = Version {
            job: job.clone(),
            image: spec.image.clone(),
            tag: spec.tag.clone(),
            digest,
            spec: print,
            stop_secs: spec.stop_secs,
            single: spec.single || !spec.volumes.is_empty(),
            domains: spec.domains.clone(),
            restart: spec.restart,
            cron: spec.cron.clone(),
            health: spec.port.zip(spec.health_path.clone()),
            network: spec.network.clone(),
        };
        let current = match &state.current {
            Some(c) => docker::find(app, &c.job).map_err(text)?,
            None => None,
        };
        let routed = spec.domains.is_empty() || route::read(cfg, app).is_ok_and(|f| f.is_some());
        let runs = current.as_ref().is_some_and(|c| c.state == "running" || c.state == "restarting");
        let up = current.as_ref().is_some_and(|c| c.state == "running" && !c.status.contains("(unhealthy)"));
        let same = state.current.clone().filter(|c| current.is_some() && routed && c.digest == version.digest && c.spec == print);
        // Before anything else, because an app that does not run well needs maintenance the most.
        let rerouted = match same.as_ref().zip(spec.port).filter(|_| !spec.domains.is_empty()) {
            Some((c, port)) => route::change_limits(cfg, app, job, &spec.domains, &route::render(cfg, app, &c.job, c.single, port, spec, &state.reached))?,
            None => false,
        };
        if let Some(c) = state.current.as_mut().filter(|_| same.is_some() && (up || rerouted)) {
            // Nothing to replace, but a domain may lead here by now, and the scheduled jobs and who joins its network are not
            // part of the container.
            (c.cron, c.health, c.network) = (version.cron, version.health, version.network);
            let c = c.clone();
            let mut warnings = self.certificates(state, app, &c, spec);
            if !up {
                warnings.push("Only the route was changed. The app itself does not run well.".into());
            }
            return Ok(warnings);
        }

        let single = version.single || state.current.as_ref().is_some_and(|c| c.single);
        match &current {
            Some(c) if single && runs => address::note(&c.id, &mut state.addresses),
            _ if !single => state.addresses.clear(),
            _ => {}
        }
        state.next = Some(Next { version: version.clone(), step: Step::Starting, stopped_current: single && runs, drain_secs: spec.drain_secs });
        self.step(folder, state, job, Step::Starting)?;
        // Before the new version starts, so that it and the others find each other from the first moment.
        let attached = self.attach(Some(&net)).or_else(|_| {
            // Another app of the project can be in the middle of its own deploy.
            sleep(AGAIN);
            self.attach(Some(&net))
        });
        if !attached? && !spec.domains.is_empty() {
            return Err("The proxy was not found, so nobody could reach the new version. Start Traefik, or set TEMUKU_TRAEFIK in /etc/temuku/deployer.env to the name of its container and restart the deployer.".into());
        }
        let mounts = self.mounts(folder, app, job, spec)?;
        if let Some(leftover) = docker::find(app, job).map_err(text)? {
            docker::remove(&leftover.id).map_err(text)?;
        }
        if !spec.pre_deploy.is_empty() {
            self.pre_deploy(folder, app, &version, spec, mounts.clone())?;
        }
        let mut seat = None;
        if let Some((c, serving)) = current.filter(|_| single).zip(state.current.as_ref()) {
            seat = Some(self.seat(app, &archive::image(serving), &state.addresses));
            // Without its name it gets no new request: Traefik holds those, and the open ones can end.
            docker::rename(&c.id, &route::container(app, &serving.job, false)).or_else(same_name).map_err(text)?;
            sleep(LAST_REQUESTS);
            docker::set_restart(&c.id, RestartPolicy::NO).map_err(text)?;
            docker::stop(&c.id, serving.stop_secs).map_err(text)?;
        }
        let seat = seat.unwrap_or_else(|| self.turn());
        let name = route::container(app, job, false);
        self.make(&seat, &name, app, &version, self.container(app, &version, spec, mounts), &state.addresses).map_err(text)?;
        let moved = self.start(&seat, app, &name, &mut state.addresses).map_err(|e| format!("The new version does not start. {e}."))?;
        drop(seat);
        self.logs.follow(app, job);

        self.step(folder, state, job, Step::Checking)?;
        self.healthy(&name, &net, spec).inspect_err(|_| keep_log(folder, &name)).map_err(|why| {
            format!("{why} The end of its log is in {} on the server.", folder.path.join("failed.log").display())
        })?;
        if !spec.after_start.is_empty() {
            let why = match docker::exec(&name, &spec.after_start, &[], None, Duration::from_secs(spec.health_secs.into())) {
                Ok(0) => None,
                Ok(code) => Some(format!("ended with exit code {code}")),
                Err(e) => Some(format!("could not run. {e}")),
            };
            if let Some(why) = why {
                keep_log(folder, &name);
                return Err(format!("The command after the start {why}, so the new version does not serve. The log of the container is in {} on the server.", folder.path.join("failed.log").display()));
            }
        }

        let one = lock(&self.switch);
        self.domains_free(app, spec)?;
        let before = route::read(cfg, app).map_err(|e| format!("The route file cannot be read ({e})."))?;
        remember_route(folder, before.as_deref()).map_err(|e| format!("The old route cannot be kept ({e})."))?;
        self.step(folder, state, job, Step::Switching)?;
        if version.single {
            docker::rename(&name, &route::container(app, job, true)).map_err(text)?;
        }
        let file = spec.port.filter(|_| !spec.domains.is_empty()).map(|port| route::render(cfg, app, job, version.single, port, spec, &state.reached));
        route::write(cfg, app, file.as_deref()).map_err(|e| format!("The route file cannot be written ({e})."))?;
        if let Some(domain) = spec.domains.first() {
            if !route::confirm(cfg, domain, job, route::CONFIRM) {
                return Err(format!("Traefik did not take the new route. {}", route::suspects(cfg)));
            }
        }
        // The domains are ours now, and asking them can take long.
        drop(one);
        let mut warnings = self.certificates(state, app, &version, spec);
        warnings.extend(moved);
        let kept = |path: &String| spec.volumes.iter().any(|v| *path == v.path || path.starts_with(&format!("{}/", v.path)));
        let lost: Vec<_> = image.config.and_then(|c| c.volumes).unwrap_or_default().into_keys().filter(|p| !kept(p)).collect();
        if !lost.is_empty() {
            warnings.push(format!("The image keeps data in {}, and no volume holds it. It is lost with the next deploy.", lost.join(", ")));
        }
        Ok(warnings)
    }

    /// Asks for certificates only for domains that lead to this server.
    fn certificates(&self, state: &mut State, app: &str, version: &Version, spec: &Spec) -> Vec<String> {
        let cfg = &self.cfg;
        let (Some(port), false) = (spec.port, cfg.cert_resolver.is_empty()) else { return vec![] };
        let new: Vec<_> = spec.domains.iter().filter(|d| !d.starts_with("*.") && !state.reached.contains(d)).collect();
        let ask = |some: &[&String]| {
            thread::scope(|s| {
                let asked: Vec<_> = some.iter().map(|d| thread::Builder::new().spawn_scoped(s, move || route::reaches_us(d, &version.job))).collect();
                asked.into_iter().map(|t| t.is_ok_and(|t| t.join().unwrap_or(false))).collect::<Vec<_>>()
            })
        };
        let reached: Vec<_> = new.chunks(ASK_AT_ONCE).flat_map(ask).collect();
        let mut warnings = vec![];
        let before = state.reached.len();
        for (domain, yes) in new.into_iter().zip(reached) {
            if yes {
                state.reached.push(domain.clone());
            } else {
                warnings.push(format!("{domain} does not lead to this server yet, so it has no certificate. Set its DNS record, then deploy again."));
            }
        }
        if state.reached.len() > before {
            let file = route::render(cfg, app, &version.job, version.single, port, spec, &state.reached);
            if let Err(e) = route::write(cfg, app, Some(&file)) {
                warnings.push(format!("The certificate cannot be asked for: the route file cannot be written ({e})."));
            }
        }
        warnings
    }

    fn commit(&self, folder: &Folder, state: &mut State, app: &str, warnings: Vec<String>, note: &str) {
        if let Some(Next { version, drain_secs, stopped_current, .. }) = state.next.take() {
            let job = version.job.clone();
            let image = (version.image.clone(), version.digest.clone());
            state.images.retain(|i| *i != image);
            state.images.insert(0, image);
            state.reached.retain(|d| version.domains.contains(d));
            let message = format!("{app} {} serves now.{note}", version.tag);
            let digest = Some(version.digest.clone());
            let runtime = docker::runtime(&version.image, &version.digest);
            state.old = state.current.replace(version).map(|old| (old, if stopped_current { 0 } else { drain_secs }));
            self.finish(folder, state, JobResult { runtime, job, ok: true, message, digest, warnings });
        }
    }

    /// Back to the version that served before. Waits until it is certain that nothing is sent to the new one.
    /// Says what serves now, and what is worth knowing.
    fn undo(&self, folder: &Folder, state: &mut State, app: &str) -> (String, Vec<String>) {
        let mut serves = state.current.as_ref().map_or("Nothing serves yet.".into(), |c| format!("{} is still the active version.", c.tag));
        let Some(next) = state.next.clone() else { return (serves, vec![]) };
        let (job, mut warnings) = (&next.version.job, vec![]);
        if next.step == Step::Switching {
            let mut said = false;
            while let Err(e) = old_route(folder).and_then(|old| route::write(&self.cfg, app, old.as_deref())) {
                if !said {
                    eprintln!("{app}: the old route cannot be put back ({e}); trying again until it can");
                    said = true;
                }
                sleep(AGAIN);
            }
            if let Some(domain) = next.version.domains.first() {
                let mut said = false;
                while !route::gone(&self.cfg, domain, job) {
                    if !said {
                        eprintln!("{app}: waiting until Traefik uses the old route again");
                        said = true;
                    }
                    sleep(Duration::from_millis(200));
                }
            }
        }
        // Before the new one goes, which may have the address of the old one.
        let seat = state.current.as_ref().filter(|old| next.stopped_current || old.single).map(|old| self.seat(app, &archive::image(old), &state.addresses));
        if let Err(e) = certain(app, || docker::find(app, job)?.map_or(Ok(()), |c| docker::remove(&c.id)).and_then(|()| remove_pre(app, job))) {
            warnings.push(format!("The new container could not be removed. {e}."));
        }
        let image = (next.version.image, next.version.digest);
        if let Some((old, seat)) = state.current.clone().zip(seat) {
            let (until, mut addresses) = (Instant::now() + START_AGAIN, state.addresses.clone());
            let mut bring_back = || certain(app, || self.bring_back(&seat, app, &old, next.stopped_current, &mut addresses));
            let mut back = bring_back();
            if back.is_err() {
                // On a full disk this makes the room that the start needs.
                self.drop_image(app, state, &image);
            }
            while back.as_ref().is_err_and(|e| !e.missing()) && Instant::now() < until {
                sleep(AGAIN);
                back = bring_back();
            }
            state.addresses = addresses;
            match back {
                Ok(moved) => warnings.extend(moved),
                Err(e) => serves = format!("{} does not run, because it could not be started again. {e}. Solve that, then start the app or deploy again.", old.tag),
            }
        }
        let _ = fs::remove_dir_all(folder.path.join("files").join(&**job));
        state.next = None;
        if !self.drop_image(app, state, &image) {
            state.images.push(image);
        }
        (serves, warnings)
    }

    /// The version that had to make room gets its name, its restart policy, its addresses and its traffic back.
    fn bring_back(&self, seat: &Seat, app: &str, old: &Version, start: bool, addresses: &mut Addresses) -> docker::Result<Vec<String>> {
        let Some(c) = docker::find(app, &old.job)? else {
            return Err(docker::Error::Refused { status: 404, message: "its container is gone".into() });
        };
        let name = route::container(app, &old.job, old.single);
        if c.name() != name {
            docker::rename(&c.id, &name)?;
        }
        docker::set_restart(&c.id, old.restart.into())?;
        if start { self.start(seat, app, &c.id, addresses) } else { Ok(vec![]) }
    }

    /// What a crash left. Also runs before every job, and does nothing when all is in order.
    fn settle(&self, folder: &Folder, state: &mut State, app: &str) {
        if let Some(next) = state.next.clone() {
            let job = &next.version.job;
            if next.step == Step::Switching && self.took(app, &next.version) {
                self.commit(folder, state, app, vec![], " The deployer was restarted in the middle.");
            } else {
                let (serves, warnings) = self.undo(folder, state, app);
                if next.step == Step::Starting {
                    // Docker finishes an order to create a container also when nobody waits for the answer any more.
                    let until = Instant::now() + LATE;
                    while Instant::now() < until && certain(app, || docker::find(app, job)).is_ok_and(|c| c.is_none()) {
                        sleep(Duration::from_millis(500));
                    }
                }
                let mut result = failed(job, &format!("The deployer or the server was restarted in the middle of the deploy. {serves}"));
                result.warnings = warnings;
                self.finish(folder, state, result);
            }
        }
        self.drain(folder, state, app);
    }

    /// After a crash in the middle of the switch: does Traefik use the new version, and does that run?
    fn took(&self, app: &str, new: &Version) -> bool {
        if let Some(domain) = new.domains.first() {
            let ours = route::read(&self.cfg, app).ok().flatten().is_some_and(|f| f.contains(&format!("{}`", route::proof_path(&new.job))));
            if !ours {
                return false;
            }
            // Traefik may still be starting. Until it answers, both versions stay.
            while !route::confirm(&self.cfg, domain, &new.job, route::CONFIRM) {
                if route::gone(&self.cfg, domain, &new.job) && !self.cfg.proxy.iter().any(|p| web::get(&p.address, p.tls, domain, "/", AGAIN) == Err(web::CLOSED.into())) {
                    return false;
                }
            }
        }
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            match certain(app, || docker::find(app, &new.job)) {
                // A single version that did not get its name yet is not reachable.
                Ok(Some(c)) if c.state == "running" && c.name() == route::container(app, &new.job, new.single) => return true,
                Ok(Some(_)) | Err(_) if Instant::now() < until => sleep(Duration::from_millis(500)),
                _ => return false,
            }
        }
    }

    /// Stops the version that was replaced. The job is over by then, so a failure here is only a line in the log.
    pub fn drain(&self, folder: &Folder, state: &mut State, app: &str) {
        if let Some((old, wait)) = state.old.clone() {
            sleep(Duration::from_secs(wait as u64));
            let stop = || {
                let Some(c) = docker::find(app, &old.job)? else { return Ok(()) };
                docker::set_restart(&c.id, RestartPolicy::NO)?;
                docker::stop(&c.id, old.stop_secs)?;
                docker::remove(&c.id)
            };
            if let Err(e) = certain(app, stop) {
                eprintln!("{app}: the old version is still there. {e}");
            }
            state.old = None;
            let _ = folder.save(state);
        }
        self.sweep(state, app);
        for image in state.images.split_off(kept(state).min(state.images.len())) {
            if !self.drop_image(app, state, &image) {
                state.images.push(image);
            }
        }
        let current = state.current.as_ref().map(|c| c.job.to_string());
        for dir in fs::read_dir(folder.path.join("files")).into_iter().flatten().flatten() {
            if dir.file_name().to_str() != current.as_deref() {
                let _ = fs::remove_dir_all(dir.path());
            }
        }
        let _ = folder.save(state);
    }

    fn sweep(&self, state: &State, app: &str) {
        for c in docker::ours().unwrap_or_default().iter().filter(|c| useless(state, app, c)) {
            match docker::remove(&c.id) {
                Ok(()) => eprintln!("{app}: removed the unused container {}", c.name()),
                Err(e) => eprintln!("{app}: the unused container {} stays. {e}", c.name()),
            }
        }
    }

    /// Docker itself refuses while a container uses the image. False when it has to be tried again later.
    fn drop_image(&self, app: &str, state: &State, image: &(String, String)) -> bool {
        let others = state::apps(&self.cfg.state).into_iter().filter(|a| a != app);
        // Another app that cannot be read may need it.
        let used = state.images.contains(image)
            || others.into_iter().any(|a| state::load(&self.cfg.state.join("apps").join(a)).map_or(true, |s| s.images.contains(image) || s.next.is_some_and(|n| n.version.digest == image.1)));
        if !used {
            if let Err(e) = docker::remove_image(&image.0, &image.1).or_else(|e| if e.missing() { Ok(()) } else { Err(e) }) {
                eprintln!("{app}: an old image stays. {e}");
                return false;
            }
        }
        true
    }

    fn pull(&self, spec: &Spec, digest: &str, login: &str) -> Result<(), String> {
        let root = docker::info().map_err(text)?.docker_root_dir;
        enough_disk(&root, |free, all| free >= MIN_FREE && free >= all / 20).map_err(|e| format!("{e} A deploy needs at least 1 GB and 5%."))?;
        let (count, changed) = &self.pulls;
        *changed.wait_while(lock(count), |n| *n >= MAX_PULLS).unwrap_or_else(PoisonError::into_inner) += 1;
        let done = docker::pull(&spec.image, digest, login, Instant::now() + PULL_TIME, || {
            enough_disk(&root, |free, _| free >= LAST_FREE).map_err(|e| format!("{e} The download was stopped before the disk is full. Docker can keep its part for 8 hours, docker image prune removes it"))
        });
        *lock(count) -= 1;
        changed.notify_one();
        done.map_err(|e| format!("{}:{} could not be downloaded. {e}.", spec.image, spec.tag))
    }

    fn domains_free(&self, app: &str, spec: &Spec) -> Result<(), String> {
        if spec.domains.is_empty() {
            return Ok(());
        }
        for other in state::apps(&self.cfg.state).into_iter().filter(|a| a != app) {
            let theirs = state::load(&self.cfg.state.join("apps").join(&other)).ok().and_then(|s| s.current).map(|c| c.domains).unwrap_or_default();
            if let Some(d) = spec.domains.iter().find(|d| theirs.contains(d)) {
                return Err(format!("{d} is already served by the app {other}."));
            }
        }
        match route::taken(&self.cfg, app, &spec.domains, &docker::list().map_err(text)?) {
            Ok(None) => Ok(()),
            Ok(Some(who)) => Err(format!("{who}. Remove it there first.")),
            Err(e) => Err(format!("The folder of Traefik cannot be read ({e}).")),
        }
    }

    /// Volumes, and the files written where only root can look. The files themselves are readable, because the
    /// user inside the container is often not root.
    fn mounts(&self, folder: &Folder, app: &str, job: &str, spec: &Spec) -> Result<Vec<Mount>, String> {
        let mut mounts = vec![];
        for v in &spec.volumes {
            let name = format!("temuku-{app}-{}", v.name);
            docker::volume(&name, app).map_err(text)?;
            mounts.push(Mount { r#type: "volume", source: name, target: v.path.clone(), read_only: false });
        }
        if spec.files.is_empty() {
            return Ok(mounts);
        }
        let dir = folder.path.join("files").join(job);
        let mut write = || {
            let _ = fs::remove_dir_all(&dir);
            state::private_dir(&dir)?;
            for (i, file) in spec.files.iter().enumerate() {
                state::replace(&dir.join(i.to_string()), &dir.join("tmp"), file.content.as_bytes(), 0o644)?;
                mounts.push(Mount { r#type: "bind", source: dir.join(i.to_string()).display().to_string(), target: file.path.clone(), read_only: true });
            }
            Ok(())
        };
        write().map_err(|e: std::io::Error| format!("The files of the app cannot be written ({e})."))?;
        Ok(mounts)
    }

    fn container(&self, app: &str, version: &Version, spec: &Spec, mounts: Vec<Mount>) -> Create {
        let memory = spec.memory_mb.unwrap_or(0) as u64 * 1024 * 1024;
        let host = self.host(spec.restart.into(), memory, spec.milli_cpus.unwrap_or(0) as u64 * 1_000_000, mounts);
        let mut create = self.create(app, &version.job, version, host, true);
        create.cmd = spec.command.clone();
        create.env = spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        create.healthcheck = docker::Healthcheck::of(&spec.health_cmd, spec.health_secs);
        create
    }

    /// A container of a version, without a command or env. `alias`: others on the network reach it by the name of the app.
    pub fn create(&self, app: &str, job: &str, version: &Version, mut host_config: HostConfig, alias: bool) -> Create {
        host_config.network_mode = network::of(&self.cfg, version.network.as_ref());
        let labels = [(docker::APP, app), (docker::JOB, job), (docker::MANAGED, "true"), ("traefik.enable", "false")];
        let aliases = if alias { vec![app.into()] } else { vec![] };
        let networking_config = Networking { endpoints_config: BTreeMap::from([(host_config.network_mode.clone(), Endpoint::own(aliases))]) };
        Create {
            image: format!("{}@{}", version.image, version.digest),
            cmd: vec![],
            env: vec![],
            labels: labels.map(|(k, v)| (k.to_string(), v.to_string())).into(),
            stop_timeout: version.stop_secs,
            healthcheck: None,
            host_config,
            networking_config,
        }
    }

    /// Everything but the limits and mounts is set by us, never by the hub.
    pub fn host(&self, restart_policy: RestartPolicy, memory: u64, nano_cpus: u64, mounts: Vec<Mount>) -> HostConfig {
        HostConfig {
            network_mode: self.cfg.network.clone(),
            restart_policy,
            memory,
            nano_cpus,
            pids_limit: 2048,
            cap_drop: ["ALL"],
            cap_add: ["CHOWN", "DAC_OVERRIDE", "FOWNER", "KILL", "NET_BIND_SERVICE", "SETGID", "SETUID"],
            security_opt: ["no-new-privileges"],
            log_config: LogConfig { r#type: "json-file", config: LogLimits { max_size: "10m", max_file: "3" } },
            mounts,
        }
    }

    /// In a container of the new version with no name on the network, so that nobody sends it a request. It has as long as
    /// the health check, and is removed on every path; after a crash `undo` removes it.
    fn pre_deploy(&self, folder: &Folder, app: &str, version: &Version, spec: &Spec, mounts: Vec<Mount>) -> Result<(), String> {
        let name = format!("{}-pre", route::container(app, &version.job, false));
        let mut create = self.container(app, version, spec, mounts);
        create.cmd = spec.pre_deploy.clone();
        create.labels.insert(docker::JOB.into(), format!("{}-pre", version.job));
        create.host_config.restart_policy = RestartPolicy::NO;
        create.networking_config.endpoints_config.values_mut().for_each(|e| e.aliases.clear());
        remove_pre(app, &version.job).map_err(text)?;
        let (limit, started) = (Duration::from_secs(spec.health_secs.into()), Instant::now());
        let seat = self.turn();
        let made = self.make(&seat, &name, app, version, create, &Addresses::new()).and_then(|()| docker::start(&name));
        drop(seat);
        let ran = made.and_then(|()| {
            self.logs.follow(app, &format!("{}-pre", version.job));
            docker::wait(&name, limit)
        });
        let result = match ran {
            Ok(0) => Ok(()),
            Ok(code) => Err(format!("The pre-deploy command ended with exit code {code}")),
            Err(_) if started.elapsed() >= limit => Err(format!("The pre-deploy command did not end within {} seconds", spec.health_secs)),
            Err(e) => Err(format!("The pre-deploy command could not run. {e}")),
        };
        let result = result.map_err(|why| {
            keep_log(folder, &name);
            format!("{why}, so the new version was not started.{}", tail(&name, spec))
        });
        if let Err(e) = certain(app, || remove_pre(app, &version.job)) {
            eprintln!("{app}: the container of the pre-deploy command stays until the next job. {e}");
        }
        result
    }

    fn healthy(&self, name: &str, net: &str, spec: &Spec) -> Result<(), String> {
        let until = Instant::now() + Duration::from_secs(spec.health_secs as u64);
        let (mut started, mut since, mut good, mut code) = (String::new(), Instant::now(), 0, String::new());
        let mut last = "it did not start".to_string();
        while Instant::now() < until {
            let c = match docker::inspect(name) {
                Ok(Some(c)) => c,
                Ok(None) => return Err("The new container was removed by somebody else.".into()),
                Err(e) => {
                    last = text(e);
                    sleep(AGAIN);
                    continue;
                }
            };
            // Docker forgets the code as soon as it starts the container again.
            if c.state.exit_code != 0 {
                code = format!(", with exit code {}", c.state.exit_code);
            }
            if c.restart_count >= 3 {
                return Err(format!("The new version keeps stopping{code}."));
            }
            if c.state.started_at != started || !c.state.running || c.state.restarting {
                (started, since, good) = (c.state.started_at.clone(), Instant::now(), 0);
            }
            let up = |secs| since.elapsed() >= Duration::from_secs(secs);
            let address = c.address(net);
            let running = c.state.running && !c.state.restarting;
            let ready = match (spec.port, &spec.health_path, &c.state.health) {
                _ if !running => {
                    last = format!("it stopped{code}");
                    false
                }
                (Some(port), Some(path), _) => {
                    let (ok, said) = health::ask(address, port, path, &spec.domains);
                    good = if ok { good + 1 } else { 0 };
                    last = said;
                    good >= 2
                }
                (_, _, Some(h)) => {
                    last = format!("its own health check says {}", h.status);
                    h.status == "healthy"
                }
                (Some(port), None, None) => {
                    let open = address.and_then(|ip| format!("{ip}:{port}").parse().ok()).is_some_and(|a| std::net::TcpStream::connect_timeout(&a, Duration::from_secs(5)).is_ok());
                    last = format!("port {port} {}", if open { "is open, but the app was just started" } else { "does not accept connections" });
                    open && up(5)
                }
                (None, _, None) => {
                    last = "it was just started".into();
                    up(10)
                }
            };
            if ready {
                return Ok(());
            }
            sleep(Duration::from_millis(500));
        }
        Err(format!("The new version was not healthy within {} seconds: {last}.", spec.health_secs))
    }

    fn control(&self, state: &mut State, job: &Job, app: &str, action: Action) -> Result<JobResult, String> {
        let current = state.current.as_ref().ok_or("The app was not deployed yet.")?;
        let c = docker::find(app, &current.job).map_err(text)?.ok_or("Its container is gone. Deploy again.")?;
        address::note(&c.id, &mut state.addresses);
        let done = match action {
            Action::Stop => docker::stop(&c.id, current.stop_secs).map(|()| ("stopped", vec![])),
            Action::Start => {
                let seat = self.seat(app, &archive::image(current), &state.addresses);
                self.start(&seat, app, &c.id, &mut state.addresses).map(|moved| ("started", moved))
            }
            _ => {
                let seat = self.seat(app, &archive::image(current), &state.addresses);
                // Docker does both, also when this program ends in between. `start` then only looks, or starts one without its address.
                let again = docker::restart(&c.id, current.stop_secs).or_else(|e| if docker::in_use(&e) { Ok(()) } else { Err(e) });
                again.and_then(|()| self.start(&seat, app, &c.id, &mut state.addresses)).map(|moved| ("restarted", moved))
            }
        };
        let (done, warnings) = done.map_err(text)?;
        Ok(JobResult { runtime: None, job: job.clone(), ok: true, message: format!("{app} {done}."), digest: None, warnings })
    }

    /// Without its domains first, so that nobody is sent to a container that stops. Volumes stay.
    fn remove(&self, folder: &Folder, state: &mut State, job: &Job, app: &str, data: bool) -> Result<JobResult, String> {
        route::write(&self.cfg, app, None).map_err(|e| format!("The route file cannot be removed ({e})."))?;
        if let Some((c, domain)) = state.current.as_ref().and_then(|c| Some((c, c.domains.first()?))) {
            let until = Instant::now() + route::CONFIRM;
            while !route::gone(&self.cfg, domain, &c.job) && Instant::now() < until {
                sleep(Duration::from_millis(100));
            }
        }
        let stop_secs = state.current.as_ref().map_or(30, |c| c.stop_secs);
        let clear = || {
            docker::ours()?.iter().filter(|c| c.label(docker::APP) == Some(app)).try_for_each(|c| {
                // A run of a scheduled job can end and remove itself meanwhile.
                docker::stop(&c.id, stop_secs).or_else(|e| if e.missing() { Ok(()) } else { Err(e) })?;
                docker::remove(&c.id)
            })
        };
        clear().map_err(text)?;
        if data {
            self.logs.forget(app);
        }
        let mut left = vec![];
        for image in std::mem::take(&mut state.images) {
            if !self.drop_image(app, state, &image) {
                left.push(image);
            }
        }
        for left in ["files", "route.old", "failed.log", "cron.json"] {
            let path = folder.path.join(left);
            let _ = if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
        }
        // What Docker did not remove yet is tried again by the next cleanup.
        *state = State { images: left, ..State::default() };
        folder.save(state).map_err(|e| format!("The removal cannot be written to the disk ({e}). Remove it again."))?;
        // From here on no scheduled job starts. One that did since the containers were listed goes now, before its volumes do.
        let seat = self.turn();
        clear().map_err(text)?;
        drop(seat);
        let message = match data {
            // Its containers are gone, so a volume that Docker keeps is used by somebody else: asking again finishes it.
            true => docker::remove_volumes(app).map(|n| format!("{app} was removed with its data ({n} volumes).")).map_err(|e| format!("{app} was removed, but its data was not deleted. {e}. Delete it again."))?,
            false => format!("{app} was removed. Its volumes are still on the server."),
        };
        Ok(JobResult { runtime: None, job: job.clone(), ok: true, message, digest: None, warnings: vec![] })
    }

    pub fn hello(&self) -> FromDeployer {
        let states = state::apps(&self.cfg.state).into_iter().filter_map(|a| state::load(&self.cfg.state.join("apps").join(a)).ok());
        FromDeployer::Hello {
            protocol: temuku_proto::deploy::DEPLOY_PROTOCOL,
            version: env!("CARGO_PKG_VERSION").into(),
            images: self.cfg.images.clone(),
            results: states.filter_map(|s| s.last).collect(),
            running: lock(&self.running).iter().cloned().collect(),
            apps: self.apps(),
            cron: self.cron_results(),
            addresses: crate::domains::addresses(),
        }
    }

    pub fn apps(&self) -> Vec<AppState> {
        // Before Docker is asked and again after it, because a backup may end or begin meanwhile.
        let before = archive::pausing(&self.cfg.state);
        let containers = docker::ours();
        let after = archive::pausing(&self.cfg.state);
        let status = |app: &str, version: &Version| {
            let Ok(all) = &containers else { return (AppStatus::Unknown, None, None) };
            let found = all.iter().find(|c| c.label(docker::APP) == Some(app) && c.label(docker::JOB) == Some(&*version.job));
            let address = found.filter(|c| c.state == "running" || c.state == "paused").and_then(|c| c.address(&network::of(&self.cfg, version.network.as_ref())));
            match found {
                // With a health path only its answers count, as in a deploy.
                Some(c) if c.state == "restarting" || version.health.is_none() && c.status.contains("(unhealthy)") => (AppStatus::Failing, None, address),
                // Paused for a moment, by a backup of its volumes. The health check says why any other one fails.
                Some(c) if c.state == "paused" && !before.iter().chain(&after).any(|a| a == app) => (AppStatus::Failing, None, address),
                Some(c) if c.state == "running" || c.state == "paused" => (AppStatus::Running, None, address),
                // "Exited (1) 5 minutes ago", also after Docker gave up restarting it.
                Some(c) => (AppStatus::Stopped, c.status.strip_prefix("Exited (").and_then(|s| s.split_once(')')?.0.parse().ok()), None),
                None => (AppStatus::Stopped, None, None),
            }
        };
        let known = state::apps(&self.cfg.state).into_iter().filter_map(|app| {
            let loaded = state::load(&self.cfg.state.join("apps").join(&app));
            match loaded {
                Ok(s) => s.current.map(|c| {
                    let (status, exit_code, address) = status(&app, &c);
                    let failing = self.failing(&app, &c.job).filter(|_| matches!(status, AppStatus::Running | AppStatus::Failing));
                    let status = if failing.is_some() { AppStatus::Failing } else { status };
                    AppState { status, exit_code, job: Some(c.job.clone()), domains: self.domain_states(&app), app, address, failing }
                }),
                Err(_) => Some(AppState { app, status: AppStatus::Unknown, job: None, exit_code: None, address: None, domains: vec![], failing: None }),
            }
        });
        known.collect()
    }
}

/// How many of the images at the start of `state.images` stay. Without a current version none is needed for a rollback.
pub fn kept(state: &State) -> usize {
    if state.current.is_some() {
        KEEP_IMAGES
    } else {
        0
    }
}

/// Containers of versions that failed and came too late to be removed with them. Without a current version only the
/// one of the last job is certain to be of no use: the state could have been lost.
pub fn useless(state: &State, app: &str, c: &docker::Listed) -> bool {
    let current = state.current.as_ref().map(|c| c.job.to_string());
    let failed = state.last.as_ref().filter(|l| !l.ok).map(|l| l.job.to_string());
    let job = c.label(docker::JOB);
    // A scheduled job may still run; the deployer removes those when it starts.
    let cron = job.is_some_and(|j| j.contains(crate::cron::LABEL));
    c.label(docker::APP) == Some(app) && job != current.as_deref() && (current.is_some() || job == failed.as_deref()) && !cron
}

fn failed(job: &Job, message: &str) -> JobResult {
    JobResult { runtime: None, job: job.clone(), ok: false, message: message.into(), digest: None, warnings: vec![] }
}

fn same_name(e: docker::Error) -> docker::Result<()> {
    if e.to_string().contains("same name") { Ok(()) } else { Err(e) }
}

fn remember_route(folder: &Folder, content: Option<&str>) -> std::io::Result<()> {
    // One letter in front tells "no route" from an empty one.
    let text = content.map_or("-".into(), |c| format!("+{c}"));
    state::replace(&folder.path.join("route.old"), &folder.path.join("route.tmp"), text.as_bytes(), 0o600)
}

fn old_route(folder: &Folder) -> std::io::Result<Option<String>> {
    fs::read_to_string(folder.path.join("route.old")).map(|t| t.strip_prefix('+').map(str::to_string))
}

/// The container of a pre-deploy command.
fn remove_pre(app: &str, job: &str) -> docker::Result<()> {
    remove_labelled(app, &format!("{job}-pre"))
}

/// Found by label and name like every container of ours, never by its name alone.
pub fn remove_labelled(app: &str, job: &str) -> docker::Result<()> {
    docker::ours()?.iter().filter(|c| c.label(docker::APP) == Some(app) && c.label(docker::JOB) == Some(job)).try_for_each(|c| docker::remove(&c.id))
}

/// The end of the output of a failed pre-deploy command, short enough that the message still says what serves.
fn tail(name: &str, spec: &Spec) -> String {
    let text = last_lines(name, spec.env.values().chain(spec.files.iter().map(|f| &f.content)));
    if text.is_empty() { text } else { format!(" Its output ends with: {text}") }
}

/// The last whole lines that a container wrote, at most 400 bytes. Env values and files are hidden here for the log of the
/// deployer, and again by the hub, which knows more values.
pub fn last_lines<'a>(name: &str, secrets: impl Iterator<Item = &'a String>) -> String {
    let mut raw = vec![];
    if let Ok((log, _)) = docker::logs(name, 10, false) {
        let _ = log.take(16 * 1024).read_to_end(&mut raw);
    }
    let raw = String::from_utf8_lossy(&raw);
    // Whole lines only: a value that was cut could not be found any more.
    let (mut lines, mut size) = (vec![], 0);
    for line in raw.lines().rev().map(str::trim).filter(|l| !l.is_empty() && l.len() <= 300) {
        size += line.len() + 3;
        if size > 400 {
            break;
        }
        lines.insert(0, line);
    }
    scrub(&lines.join(" / "), secrets)
}

/// Shorter values are words like `true` or `3000`, which would turn the text into holes.
pub fn scrub<'a>(text: &str, secrets: impl Iterator<Item = &'a String>) -> String {
    secrets.filter(|v| v.len() >= 6).fold(text.to_string(), |text, secret| text.replace(secret.as_str(), "[hidden]"))
}

/// Only on the server: a log can hold secrets, so it never goes into a message.
fn keep_log(folder: &Folder, name: &str) {
    let mut text = vec![];
    if let Ok((log, _)) = docker::logs(name, 200, false) {
        let _ = log.take(256 * 1024).read_to_end(&mut text);
    }
    let _ = state::replace(&folder.path.join("failed.log"), &folder.path.join("failed.tmp"), &text, 0o600);
}

/// Tag and digest are compared on their own. A new Rust version may hash differently: that costs one needless deploy.
fn fingerprint(spec: &Spec) -> u64 {
    // Scheduled jobs run beside the container, guests join its network and the limits are in its route, so changing them
    // replaces nothing.
    let same = Spec { tag: String::new(), digest: None, cron: vec![], maintenance: false, rate_limit: None, ..spec.without_guests() };
    let mut h = DefaultHasher::new();
    serde_json::to_vec(&same).unwrap_or_default().hash(&mut h);
    h.finish()
}

/// Nobody else on the network may already answer to the name of the app, or requests of others would end up here.
fn name_free(app: &str, network: &str) -> Result<(), String> {
    for c in docker::list().map_err(text)?.iter().filter(|c| !c.made_by_us()) {
        let Some(full) = docker::inspect(&c.id).map_err(text)? else { continue };
        let names = full.network_settings.networks.and_then(|mut n| n.remove(network)).and_then(|n| n.names).unwrap_or_default();
        if names.iter().any(|n| n == app) || c.name() == app {
            return Err(format!("The container {} already uses the name {app} on the network {network}. Choose another name.", c.name()));
        }
    }
    Ok(())
}

pub fn enough_disk(docker: &Path, enough: impl Fn(u64, u64) -> bool) -> Result<(), String> {
    // Newer Docker versions keep images beside its own folder.
    for path in [docker, Path::new("/var/lib/containerd")].iter().filter(|p| p.exists()) {
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        let c = CString::new(path.display().to_string()).map_err(|e| e.to_string())?;
        if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
            return Err(format!("The free space of {} cannot be read ({}).", path.display(), std::io::Error::last_os_error()));
        }
        let (free, all) = (s.f_bavail as u64 * s.f_frsize as u64, s.f_blocks as u64 * s.f_frsize as u64);
        if !enough(free, all) {
            return Err(format!("Only {} MB are free on {}.", free >> 20, path.display()));
        }
    }
    Ok(())
}

/// The hub already checked all this. It is checked again because the hub may be in the hands of somebody else.
fn allowed(cfg: &Config, app: &str, s: &Spec) -> Result<(), String> {
    let no = |what: &str| Err(format!("{what} is not valid."));
    if !check::name(app) {
        return no("The name of the app");
    }
    if !check::image(&s.image) || !check::tag(&s.tag) || !s.digest.as_deref().is_none_or(check::digest) {
        return no("The image");
    }
    if !cfg.images.iter().any(|i| check::allowed(&s.image, i)) {
        return Err(format!("{} is not in the list of images that may run on this server. Add it to TEMUKU_IMAGES in /etc/temuku/deployer.env there.", s.image));
    }
    if s.port == Some(0) || s.port.is_none() && (!s.domains.is_empty() || s.health_path.is_some()) {
        return Err("Domains and a health path need a port.".into());
    }
    let unique = |mut v: Vec<&String>| {
        let n = v.len();
        v.sort();
        v.dedup();
        v.len() == n
    };
    if s.domains.len() > 50 || !s.domains.iter().all(|d| check::domain(d)) || !unique(s.domains.iter().collect()) {
        return no("A domain");
    }
    if cfg.wildcard_resolver.is_empty() && s.domains.iter().any(|d| d.starts_with("*.")) {
        return Err("A wildcard domain needs TEMUKU_WILDCARD_RESOLVER in /etc/temuku/deployer.env on the server.".into());
    }
    if s.blocked_paths.len() > 50 || !s.blocked_paths.iter().all(|p| check::path(p) && p.len() > 1) || !s.health_path.as_deref().is_none_or(check::path) {
        return no("A path");
    }
    if let Some(p) = s.blocked_paths.iter().find(|p| check::hides_proof(p) && !s.domains.is_empty()) {
        return Err(format!("The path {p} cannot be closed, because Temuku asks below it whether a new version serves. Take it out of the closed paths, then deploy again."));
    }
    if ![&s.pre_deploy, &s.command, &s.health_cmd, &s.after_start].iter().all(|c| check::command(c)) || !check::restart(s.restart) {
        return no("A command or the restart policy");
    }
    if !s.network.as_ref().is_none_or(check::network) {
        return no("The network of the project");
    }
    if !check::cron(&s.cron) {
        return no("A scheduled job");
    }
    if s.env.len() > 500 || !s.env.iter().all(|(k, v)| check::env_key(k) && !v.contains('\0')) {
        return no("An environment variable");
    }
    let targets = s.volumes.iter().map(|v| &v.path).chain(s.files.iter().map(|f| &f.path));
    if s.volumes.len() > 20 || s.files.len() > 50 || !s.volumes.iter().all(|v| check::name(&v.name)) || !targets.clone().all(|t| check::mount(t)) || !unique(targets.collect()) {
        return no("A volume or file");
    }
    let limits = [
        ("health_secs", s.health_secs, 5, 900),
        ("drain_secs", s.drain_secs, 0, 600),
        ("stop_secs", s.stop_secs, 1, 600),
        ("memory_mb", s.memory_mb.unwrap_or(16), 16, 4_194_304),
        ("milli_cpus", s.milli_cpus.unwrap_or(10), 10, 1_024_000),
        ("average of rate_limit", s.rate_limit.map_or(1, |r| r.average), 1, 10_000),
        ("burst of rate_limit", s.rate_limit.map_or(1, |r| r.burst), 1, 20_000),
    ];
    match limits.iter().find(|(_, v, min, max)| v < min || v > max) {
        Some((name, _, min, max)) => Err(format!("{name} must be from {min} to {max}.")),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::tests::config,
        fake::{container, Fake},
    };
    use serde_json::{json, Value};

    fn spec(change: &[(&str, Value)]) -> Spec {
        let mut v = json!({
            "image": "ghcr.io/acme/shop", "tag": "v1", "digest": null, "port": 80, "domains": ["a.test"], "blocked_paths": ["/internal"], "env": {"A": "s3cret"}, "files": [],
            "volumes": [{"name": "data", "path": "/data"}], "health_path": "/", "health_secs": 60, "single": false, "drain_secs": 10, "stop_secs": 30, "memory_mb": null, "milli_cpus": null,
        });
        change.iter().for_each(|(k, value)| v[*k] = value.clone());
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_hostile_hub_gets_nothing_past_the_check() {
        let cfg = config(&[]).unwrap();
        assert_eq!(allowed(&cfg, "shop", &spec(&[])), Ok(()));
        assert!(allowed(&cfg, "../shop", &spec(&[])).is_err());
        for (key, bad) in [
            ("image", json!("ghcr.io/evil/shop")),
            ("image", json!("docker.io/library/alpine")),
            ("tag", json!("v1&fromSrc=x")),
            ("digest", json!("sha256:abc")),
            ("port", json!(0)),
            ("port", json!(null)),
            ("domains", json!(["a.test`) || PathPrefix(`/"])),
            ("domains", json!(["{{env \"A\"}}.test"])),
            ("domains", json!(["a.test", "a.test"])),
            ("domains", json!(["*.a.test"])),
            ("blocked_paths", json!(["/"])),
            ("blocked_paths", json!(["/a`"])),
            ("blocked_paths", json!(["/.Well-Known/"])),
            ("health_path", json!("/ HTTP/1.1\r\nX: y")),
            ("env", json!({"A=B": "x"})),
            ("env", json!({"A": "x\0y"})),
            ("volumes", json!([{"name": "/etc", "path": "/data"}])),
            ("volumes", json!([{"name": "data", "path": "/proc"}])),
            ("volumes", json!([{"name": "a", "path": "/d"}, {"name": "b", "path": "/d"}])),
            ("files", json!([{"path": "/data", "content": ""}])),
            ("files", json!([{"path": "/a/../../etc/passwd", "content": ""}])),
            ("health_secs", json!(0)),
            ("drain_secs", json!(86400)),
            ("stop_secs", json!(0)),
            ("memory_mb", json!(1)),
            ("milli_cpus", json!(0)),
            ("rate_limit", json!({ "average": 0, "burst": 1 })),
            ("rate_limit", json!({ "average": 1, "burst": 20_001 })),
            ("command", json!(["web\0--evil"])),
            ("health_cmd", json!([""])),
            ("after_start", json!(vec!["a"; 51])),
            ("pre_deploy", json!([""])),
            ("pre_deploy", json!(vec!["a"; 51])),
            ("restart", json!({ "policy": "on_failure", "retries": 0 })),
            ("restart", json!({ "policy": "on_failure", "retries": 1000 })),
            ("network", json!({ "name": "../x" })),
            ("network", json!({ "name": "p1", "guests": ["a b"] })),
            ("cron", json!([{ "name": "../x", "schedule": "* * * * *", "command": ["x"], "limit_secs": 60 }])),
            ("cron", json!([{ "name": "x", "schedule": "* * * * * *", "command": ["x"], "limit_secs": 60 }])),
            ("cron", json!([{ "name": "x", "schedule": "* * * * *", "command": [], "limit_secs": 60 }])),
            ("cron", json!([{ "name": "x", "schedule": "* * * * *", "command": ["x"], "limit_secs": 100_000 }])),
        ] {
            let e = allowed(&cfg, "shop", &spec(&[(key, bad.clone())])).expect_err(&format!("{key}: {bad}"));
            assert!(!e.contains("s3cret"));
        }
        assert!(allowed(&config(&[("TEMUKU_IMAGES", "")]).unwrap(), "shop", &spec(&[])).is_err());
    }

    #[test]
    fn the_container_is_closed_by_default_and_unchanged_specs_are_seen() {
        let d = Deployer::new(config(&[]).unwrap(), Outbox::new().unwrap());
        let s = spec(&[("memory_mb", json!(64)), ("milli_cpus", json!(500))]);
        let version = Version { job: "7".into(), image: s.image.clone(), tag: s.tag.clone(), digest: "sha256:0".into(), spec: 0, stop_secs: 30, single: true, domains: vec![], restart: Restart::Always, cron: vec![], network: None, health: None };
        let v = serde_json::to_value(d.container("shop", &version, &s, vec![])).unwrap();
        let h = &v["HostConfig"];
        assert_eq!((&v["Image"], &h["CapDrop"], &h["SecurityOpt"]), (&json!("ghcr.io/acme/shop@sha256:0"), &json!(["ALL"]), &json!(["no-new-privileges"])));
        assert_eq!((&h["Memory"], &h["NanoCpus"], &h["LogConfig"]["Config"]["max-size"]), (&json!(64 << 20), &json!(500_000_000), &json!("10m")));
        assert_eq!((&v["Labels"]["temuku.job"], &v["Labels"]["traefik.enable"]), (&json!("7"), &json!("false")));
        assert_eq!((&h["RestartPolicy"], v.get("Cmd")), (&json!({ "Name": "unless-stopped", "MaximumRetryCount": 0 }), None), "the CMD of the image");
        let own = spec(&[("command", json!(["sh", "-c", "exec web"])), ("restart", json!({ "policy": "on_failure", "retries": 3 }))]);
        let v = serde_json::to_value(d.container("shop", &version, &own, vec![])).unwrap();
        assert_eq!((&v["Cmd"], &v["HostConfig"]["RestartPolicy"]), (&json!(["sh", "-c", "exec web"]), &json!({ "Name": "on-failure", "MaximumRetryCount": 3 })));
        let never = spec(&[("restart", json!({ "policy": "never" }))]);
        assert_eq!(serde_json::to_value(d.container("shop", &version, &never, vec![])).unwrap()["HostConfig"]["RestartPolicy"]["Name"], "no");
        assert_ne!(fingerprint(&s), fingerprint(&own), "a new command is a new version");

        assert_eq!(fingerprint(&s), fingerprint(&Spec { tag: "v2".into(), ..s.clone() }));
        assert_ne!(fingerprint(&s), fingerprint(&Spec { port: Some(81), ..s.clone() }));
    }

    /// A CUID2, as a hub since 1.1.0 sends it.
    const NEW: &str = "k3xq9z0p1mmd2c8v7w6r5t4a";

    /// Deploys job NEW over job 1 of an older hub, which has to stop first.
    fn second(fake: &Fake, domains: &[&str]) -> JobResult {
        second_with(fake, &[("domains", json!(domains))])
    }

    fn second_with(fake: &Fake, more: &[(&str, Value)]) -> JobResult {
        let d = &fake.deployer;
        let version = Version { job: "1".into(), image: "ghcr.io/acme/shop".into(), tag: "v1".into(), digest: "sha256:1".into(), spec: 0, stop_secs: 1, single: true, domains: vec![], restart: Restart::Always, cron: vec![], network: None, health: None };
        Folder::lock(&d.cfg.state, "shop").unwrap().save(&State { current: Some(version), ..Default::default() }).unwrap();
        let digest = format!("sha256:{}", "0".repeat(64));
        let spec = spec(&[&[("tag", json!("v2")), ("digest", json!(digest)), ("domains", json!([])), ("health_path", json!(null))], more].concat());
        d.work(&NEW.into(), "shop", Action::Deploy(Box::new(spec)));
        state::load(&d.cfg.state.join("apps/shop")).unwrap().last.unwrap()
    }

    const RUNS: (&str, &str) = ("/temuku-shop-live", "running");

    fn runs(fake: &Fake, job: &str) -> bool {
        fake.find(job).is_some_and(|(name, state)| (&name[..], &state[..]) == RUNS)
    }

    #[test]
    fn a_failed_deploy_brings_back_what_it_stopped() {
        for (state, status) in [("running", "Up 3 hours"), ("running", "Up 3 hours (unhealthy)"), ("restarting", "Restarting (1) 5 seconds ago")] {
            let fake = Fake::start(vec![container("1", "temuku-shop-live", state, status)], |asked| asked.contains("/create").then_some("no"));
            let r = second(&fake, &[]);
            assert!(!r.ok && r.message.ends_with("v1 is still the active version.") && r.warnings.is_empty(), "{r:?}");
            assert!(runs(&fake, "1") && fake.find(NEW).is_none(), "{status}: {:?}", fake.find("1"));
        }
        // Somebody stopped it, so it stays stopped.
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "exited", "Exited (0)")], |asked| asked.contains("/create").then_some("no"));
        second(&fake, &[]);
        assert_eq!(fake.find("1"), Some((RUNS.0.into(), "exited".into())));
    }

    #[test]
    fn an_old_version_that_does_not_start_is_tried_again_and_not_called_active() {
        let mut left = 1;
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], move |asked| {
            let full = asked.contains("/create") || asked.ends_with("/id-1/start") && left > 0;
            left -= asked.ends_with("/id-1/start") as i32;
            full.then_some("no space left on device")
        });
        let r = second(&fake, &[]);
        assert!(runs(&fake, "1") && r.message.ends_with("v1 is still the active version."), "{r:?}");

        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |asked| (asked.contains("/create") || asked.ends_with("/id-1/start")).then_some("no space left on device"));
        let r = second(&fake, &[]);
        assert!(!r.ok && !r.message.contains("active") && r.message.contains("v1 does not run"), "{r:?}");
    }

    fn pre_containers(fake: &Fake) -> usize {
        fake.containers.lock().unwrap().iter().filter(|c| c["Names"][0].as_str().unwrap().ends_with("-pre")).count()
    }

    #[test]
    fn a_failing_pre_deploy_command_leaves_the_old_version_serving() {
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        let r = second_with(&fake, &[("pre_deploy", json!(["false"]))]);
        assert!(!r.ok && r.message.starts_with("The pre-deploy command ended with exit code 1, so the new version was not started."), "{r:?}");
        assert!(r.message.contains("Its output ends with: migrating / the password is [hidden]-value / failed") && !r.message.contains("s3cret"), "{r:?}");
        assert!(r.message.ends_with("v1 is still the active version."), "{r:?}");
        assert!(runs(&fake, "1") && fake.find(NEW).is_none() && pre_containers(&fake) == 0, "{:?}", fake.containers.lock().unwrap());
        assert!(fake.deployer.cfg.state.join("apps/shop/failed.log").exists());
    }

    #[test]
    fn a_pre_deploy_command_runs_before_the_new_version_with_its_own_command() {
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        let more = [("pre_deploy", json!(["true"])), ("command", json!(["web", "--port", "80"])), ("restart", json!({ "policy": "on_failure", "retries": 3 }))];
        let r = second_with(&fake, &more);
        assert!(r.ok, "{r:?}");
        assert_eq!(pre_containers(&fake), 0, "removed after it worked");
        let all = fake.containers.lock().unwrap();
        let new = all.iter().find(|c| c["Id"] == format!("id-{NEW}")).unwrap();
        assert_eq!((&new["Cmd"], &new["RestartPolicy"]), (&json!(["web", "--port", "80"]), &json!({ "Name": "on-failure", "MaximumRetryCount": 3 })));
    }

    #[test]
    fn scheduled_jobs_change_without_a_new_container() {
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        assert!(second(&fake, &[]).ok);
        let jobs = json!([{ "name": "nightly", "schedule": "0 3 * * *", "command": ["rake", "cleanup"], "limit_secs": 600 }]);
        let digest = format!("sha256:{}", "0".repeat(64));
        let s = spec(&[("tag", json!("v2")), ("digest", json!(digest)), ("domains", json!([])), ("health_path", json!(null)), ("cron", jobs.clone())]);
        fake.deployer.work(&"m9w2c7r4t1y8u5i0o3p6a2s5".into(), "shop", Action::Deploy(Box::new(s)));
        let state = state::load(&fake.deployer.cfg.state.join("apps/shop")).unwrap();
        assert!(state.last.unwrap().message.contains("already runs like this"));
        let current = state.current.unwrap();
        assert_eq!((&*current.job, serde_json::to_value(&current.cron).unwrap()), (NEW, jobs));
    }

    #[test]
    fn maintenance_and_the_rate_limit_change_only_the_route_also_of_an_app_that_does_not_run() {
        let mut fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        // A Traefik that reads the route anew for every question.
        let (listener, file) = (std::net::TcpListener::bind("127.0.0.1:0").unwrap(), fake.root.join("proxy/dynamic/temuku-shop.yml"));
        Arc::get_mut(&mut fake.deployer).unwrap().cfg.proxy = vec![crate::config::Proxy { address: listener.local_addr().unwrap().to_string(), tls: false }];
        let route = file.clone();
        thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let mut line = String::new();
                std::io::BufRead::read_line(&mut std::io::BufReader::new(&s), &mut line).unwrap();
                let proof = fs::read_to_string(&route).is_ok_and(|r| r.contains(&format!("Path(`{}`)", line.split(' ').nth(1).unwrap())));
                let _ = std::io::Write::write_all(&mut s, format!("HTTP/1.1 {} X\r\n\r\n", if proof { 418 } else { 404 }).as_bytes());
            }
        });
        assert!(second(&fake, &["a.test"]).ok);
        let first = fs::read_to_string(&file).unwrap();
        let change = |job: &str, more: &[(&str, Value)]| {
            let same = [("tag", json!("v2")), ("digest", json!(format!("sha256:{}", "0".repeat(64)))), ("health_path", json!(null))];
            fake.deployer.work(&job.into(), "shop", Action::Deploy(Box::new(spec(&[&same, more].concat()))));
            let state = state::load(&fake.deployer.cfg.state.join("apps/shop")).unwrap();
            (state.current.unwrap().job.0, state.last.unwrap(), fs::read_to_string(&file).unwrap())
        };
        let (serves, r, route) = change("maintenance", &[("maintenance", json!(true))]);
        assert!(r.ok && r.warnings.is_empty() && serves == NEW, "{r:?}");
        assert!(route.contains("rejectStatusCode") && runs(&fake, NEW), "{route}");
        // Stopped: visitors get their 503, and nothing starts.
        fake.containers.lock().unwrap()[0]["State"] = json!("exited");
        let limit = [("rate_limit", json!({ "average": 5, "burst": 10 }))];
        let (serves, r, route) = change("limit", &limit);
        assert!(r.ok && r.warnings[0].contains("Only the route was changed") && serves == NEW, "{r:?}");
        assert!(route.contains("rateLimit") && !route.contains("rejectStatusCode") && !runs(&fake, NEW), "{route}");
        // The same again changes no route, so it is a deploy like any other of an app that does not run.
        assert_eq!(change("again", &limit).0, "again");
        assert!(runs(&fake, "again"));
        let (_, r, route) = change("off", &[]);
        assert!(r.ok && !route.contains("rateLimit"), "{route}");
        assert_eq!(first.matches("middlewares").count(), route.matches("middlewares").count(), "as if there never was a limit");
    }

    #[test]
    fn a_database_gets_its_health_check_and_its_command_after_the_start() {
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        let more = [("health_cmd", json!(["pg_isready", "-h", "127.0.0.1"])), ("after_start", json!(["psql", "-f", "/etc/temuku/password.sql"]))];
        let r = second_with(&fake, &more);
        assert!(r.ok, "{r:?}");
        let all = fake.containers.lock().unwrap();
        let check = &all.iter().find(|c| c["Id"] == format!("id-{NEW}")).unwrap()["Body"]["Healthcheck"];
        assert_eq!((&check["Test"], &check["StartInterval"]), (&json!(["CMD", "pg_isready", "-h", "127.0.0.1"]), &json!(1_000_000_000)));
        drop(all);

        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        let r = second_with(&fake, &[("after_start", json!(["false"]))]);
        assert!(!r.ok && r.message.starts_with("The command after the start ended with exit code 1") && r.message.ends_with("v1 is still the active version."), "{r:?}");
        assert!(runs(&fake, "1") && fake.find(NEW).is_none());
        assert!(fake.containers.lock().unwrap()[0]["Body"].get("Healthcheck").is_none(), "an app without one keeps that of its image");
    }

    #[test]
    fn only_a_removal_with_data_deletes_volumes_and_only_ours() {
        for data in [false, true] {
            let asked = Arc::new(Mutex::new(vec![]));
            let seen = asked.clone();
            let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], move |a| {
                seen.lock().unwrap().push(a.to_string());
                None
            });
            assert!(second(&fake, &[]).ok);
            fake.deployer.work(&"m9w2c7r4t1y8u5i0o3p6a2s5".into(), "shop", Action::Remove { data });
            let r = state::load(&fake.deployer.cfg.state.join("apps/shop")).unwrap().last.unwrap();
            let deleted: Vec<String> = asked.lock().unwrap().iter().filter(|a| a.starts_with("DELETE /volumes/")).cloned().collect();
            assert!(r.ok, "{r:?}");
            match data {
                true => assert_eq!((deleted, r.message.as_str()), (vec!["DELETE /volumes/temuku-shop-data".to_string()], "shop was removed with its data (1 volumes).")),
                false => assert!(deleted.is_empty() && r.message.contains("volumes are still on the server"), "{deleted:?}"),
            }
        }
    }

    #[test]
    fn a_scheduled_job_that_starts_during_a_removal_leaves_no_container() {
        // The run found the app before its container went, and makes its own after.
        let all = Arc::new(Mutex::new(None::<Arc<Mutex<Vec<Value>>>>));
        let late = all.clone();
        let fake = Fake::start(vec![], move |asked| {
            if asked.starts_with("DELETE /containers/id-1?") {
                late.lock().unwrap().as_ref().unwrap().lock().unwrap().push(container("1-cron-nightly", "temuku-shop-1-cron-nightly", "running", "Up"));
            }
            None
        });
        *all.lock().unwrap() = Some(fake.containers.clone());
        fake.containers.lock().unwrap().push(container("1", "temuku-shop-live", "running", "Up"));
        let version = json!({ "job": "1", "image": "ghcr.io/acme/shop", "tag": "v1", "digest": "sha256:1", "spec": 0, "stop_secs": 1, "single": true, "domains": [],
            "cron": [{ "name": "nightly", "schedule": "0 3 * * *", "command": ["true"], "limit_secs": 600 }] });
        let version: Version = serde_json::from_value(version).unwrap();
        Folder::lock(&fake.deployer.cfg.state, "shop").unwrap().save(&State { current: Some(version.clone()), ..Default::default() }).unwrap();
        fake.deployer.work(&NEW.into(), "shop", Action::Remove { data: false });
        assert!(state::load(&fake.deployer.cfg.state.join("apps/shop")).unwrap().last.unwrap().ok);
        let left = fake.containers.lock().unwrap().clone();
        assert!(left.is_empty(), "{left:?}");

        // One that comes to it even later, while Docker still shows the container of the app.
        fake.containers.lock().unwrap().push(container("1", "temuku-shop-live", "running", "Up"));
        let run = fake.deployer.cron_run("shop", &version, &version.cron[0], 1);
        assert!(run.log.contains("the container of the app is gone"), "{run:?}");
        assert_eq!(fake.containers.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_stopped_app_says_how_it_ended() {
        let fake = Fake::start(vec![container("1", "temuku-shop-1", "exited", "Exited (1) 5 seconds ago")], |_| None);
        let version = Version { job: "1".into(), image: "ghcr.io/acme/shop".into(), tag: "v1".into(), digest: "sha256:1".into(), spec: 0, stop_secs: 1, single: false, domains: vec![], restart: Restart::Never, cron: vec![], network: None, health: None };
        Folder::lock(&fake.deployer.cfg.state, "shop").unwrap().save(&State { current: Some(version), ..Default::default() }).unwrap();
        assert_eq!(fake.deployer.apps(), [AppState { app: "shop".into(), status: AppStatus::Stopped, job: Some("1".into()), exit_code: Some(1), address: None, domains: vec![], failing: None }]);
    }

    #[test]
    fn a_route_that_cannot_be_written_ends_the_deploy() {
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        route::write(&fake.deployer.cfg, "shop", Some("the old route")).unwrap();
        // In the place of the temporary file, so that this also fails for root.
        fs::create_dir(fake.root.join("proxy/.temuku-shop.tmp")).unwrap();
        let root = fake.root.clone();
        thread::spawn(move || {
            sleep(Duration::from_secs(10));
            if root.exists() {
                eprintln!("the deploy does not end");
                std::process::exit(1);
            }
        });
        let r = second(&fake, &["a.test"]);
        assert!(!r.ok && r.message.contains("route file cannot be written"), "{r:?}");
        assert!(runs(&fake, "1") && fake.find(NEW).is_none());
    }

    #[test]
    fn an_image_that_stays_is_not_forgotten() {
        let mut busy = true;
        let fake = Fake::start(vec![], move |asked| (asked.starts_with("DELETE /images/") && std::mem::replace(&mut busy, false)).then_some("conflict"));
        let folder = Folder::lock(&fake.deployer.cfg.state, "shop").unwrap();
        let current = Version { job: "1".into(), image: "ghcr.io/acme/shop".into(), tag: "v1".into(), digest: "sha256:0".into(), spec: 0, stop_secs: 1, single: false, domains: vec![], restart: Restart::Always, cron: vec![], network: None, health: None };
        let images = (0..6).map(|n| ("ghcr.io/acme/shop".into(), format!("sha256:{n}"))).collect();
        let mut state = State { current: Some(current), images, ..Default::default() };
        for left in [6, 5, 5] {
            fake.deployer.drain(&folder, &mut state, "shop");
            assert_eq!(state.images.len(), left);
        }
        // Without a current version, like after a removal that Docker refused, none is kept for a rollback.
        state.current = None;
        fake.deployer.drain(&folder, &mut state, "shop");
        assert!(state.images.is_empty());
    }
}
