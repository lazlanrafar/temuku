//! Docker cleanup, and what the hub shows of the server: what the deployer made and no longer needs, the registry
//! logins (only whether they are there) and the settings. A cleanup removes what the jobs of each app would remove
//! after they end, from our own record: never a volume, never an image of a current or rollback version, never
//! something of somebody else.
use crate::{
    docker,
    job::{kept, lock, useless, Deployer},
    login,
    state::{self, Folder, State},
};
use std::{
    collections::HashSet,
    sync::{atomic::Ordering::SeqCst, Arc},
    thread,
};
use temuku_proto::{
    cron::Schedule,
    deploy::{check, Docker, FromDeployer, Unused},
};

/// Sundays at 03:00 UTC.
const WEEKLY: &str = "0 3 * * 0";
/// Questions of the hub that are answered at once. Each is a thread.
const MAX_ASKS: usize = 4;
const MAX_REGISTRIES: usize = 50;

impl Deployer {
    pub fn docker(self: &Arc<Self>, ask: u32, mut registries: Vec<String>, clean: bool) {
        registries.retain(|r| check::registry(r));
        registries.truncate(MAX_REGISTRIES);
        self.answer(move |d| {
            if clean {
                // Asked by a person, who saw the counts of the report first: also what others left.
                d.cleanup();
                d.cleanup_wide();
            }
            FromDeployer::Docker(d.report(ask, &registries))
        });
    }

    /// Answers a question of the hub on a thread of its own, because a cleanup or a database waits for the running job of
    /// an app. At most four at once: the hub never asks more, so another one stays unanswered.
    pub fn answer(self: &Arc<Self>, answer: impl FnOnce(&Deployer) -> FromDeployer + Send + 'static) {
        if self.asks.fetch_add(1, SeqCst) >= MAX_ASKS {
            self.asks.fetch_sub(1, SeqCst);
            return eprintln!("the hub asks too often; a question stays unanswered");
        }
        let d = self.clone();
        #[cfg(test)]
        let socket = crate::fake::socket();
        let spawned = thread::Builder::new().name("ask".into()).spawn(move || {
            #[cfg(test)]
            crate::fake::set_socket(socket);
            let message = answer(&d);
            d.asks.fetch_sub(1, SeqCst);
            d.hub.send(&message);
        });
        if let Err(e) = spawned {
            self.asks.fetch_sub(1, SeqCst);
            eprintln!("a question of the hub cannot be answered: {e}");
        }
    }

    /// For each app what its own jobs remove after they end: images past the kept ones, containers of failed versions.
    pub fn cleanup(&self) {
        let _one = lock(&self.cleaning);
        for app in state::apps(&self.cfg.state) {
            // Waits for a job of the app that runs.
            let Ok(folder) = Folder::lock(&self.cfg.state, &app) else { continue };
            match folder.load() {
                // An unfinished deploy is settled by the next job or start; until then its containers may serve.
                Ok(mut state) if state.next.is_none() => self.drain(&folder, &mut state, &app),
                _ => {}
            }
        }
    }

    /// What a page may also remove, never the weekly cleanup: untagged images of anybody that no container uses and no app of
    /// ours recorded, one by one without force, then build cache unused for CACHE_DAYS. A failure leaves the rest as it is.
    pub fn cleanup_wide(&self) {
        let _one = lock(&self.cleaning);
        // A deploy that runs pulled an image without a name that its state does not hold yet.
        let idle = lock(&self.running).is_empty();
        // Without the record of every app nothing is known to be somebody else's.
        if let (true, Some(states), Ok(containers), Ok(images)) = (idle, every_state(&self.cfg.state), docker::list(), docker::images()) {
            let states: Vec<State> = states.into_iter().map(|(_, s)| s).collect();
            for image in untagged(&states, &containers, &images) {
                if let Err(e) = docker::remove_image_id(&image.id) {
                    eprintln!("an untagged image stays: {e}");
                }
            }
        }
        if let Err(e) = docker::prune_cache() {
            eprintln!("the build cache stays: {e}");
        }
    }

    /// Starts the weekly cleanup when this minute is its time, once. Returns the next minute it is due in.
    pub fn weekly(self: &Arc<Self>, minute: i64, last: &mut i64) -> Option<i64> {
        let schedule = Schedule::parse(WEEKLY)?;
        if schedule.matches(minute) && *last != minute {
            *last = minute;
            let d = self.clone();
            #[cfg(test)]
            let socket = crate::fake::socket();
            let spawned = thread::Builder::new().name("cleanup".into()).spawn(move || {
                #[cfg(test)]
                crate::fake::set_socket(socket);
                d.cleanup()
            });
            if let Err(e) = spawned {
                eprintln!("the weekly cleanup cannot start: {e}");
            }
        }
        schedule.next(minute)
    }

    fn report(&self, ask: u32, registries: &[String]) -> Docker {
        let cfg = &self.cfg;
        Docker {
            ask,
            logins: login::states(registries),
            unused: self.unused(),
            entrypoints: cfg.entrypoints.clone(),
            cert_resolver: cfg.cert_resolver.clone(),
            wildcard_resolver: cfg.wildcard_resolver.clone(),
            weekly_cleanup: cfg.weekly_cleanup,
            metrics: cfg.metrics.as_ref().is_some_and(|(address, path)| crate::web::get(address, false, address, path, std::time::Duration::from_secs(2)) == Ok(200)),
        }
    }

    /// Two lists of Docker. Unknown when one of them or the state of an app cannot be read.
    fn unused(&self) -> Option<Unused> {
        let mut unused = unused(&every_state(&self.cfg.state)?, &docker::list().ok()?, &docker::images().ok()?);
        // An older Docker without the build cache in its usage counts none.
        unused.build_cache_bytes = docker::old_cache(crate::cron::now()).unwrap_or(0);
        Some(unused)
    }
}

/// The state of every app, or None when the folder or any state cannot be read: `state::apps` would leave those out.
pub fn every_state(root: &std::path::Path) -> Option<Vec<(String, State)>> {
    let dir = match std::fs::read_dir(root.join("apps")) {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let mut all = Vec::new();
    for entry in dir {
        let Ok(name) = entry.ok()?.file_name().into_string() else { continue };
        if check::name(&name) {
            all.push((name.clone(), state::load(&root.join("apps").join(&name)).ok()?));
        }
    }
    Some(all)
}

/// What `cleanup` would remove. An image that a container uses, also one of somebody else, is not counted: Docker
/// refuses to remove it. Neither is one that any app keeps, by digest, whatever name it was pulled with.
fn unused(states: &[(String, State)], containers: &[docker::Listed], images: &[docker::Stored]) -> Unused {
    let settled = || states.iter().filter(|(_, s)| s.next.is_none());
    let keep: HashSet<&str> = states
        .iter()
        .flat_map(|(_, s)| {
            let versions = s.current.iter().chain(s.next.as_ref().map(|n| &n.version)).chain(s.old.as_ref().map(|o| &o.0));
            s.images.iter().take(kept(s)).map(|i| i.1.as_str()).chain(versions.map(|v| v.digest.as_str()))
        })
        .collect();
    let left: HashSet<String> = settled().flat_map(|(_, s)| s.images.iter().skip(kept(s))).filter(|i| !keep.contains(i.1.as_str())).map(|(i, d)| format!("{i}@{d}")).collect();
    let used: HashSet<&str> = containers.iter().map(|c| c.image_id.as_str()).collect();
    let mut unused = Unused::default();
    for image in images.iter().filter(|i| !used.contains(i.id.as_str()) && i.repo_digests.iter().flatten().any(|r| left.contains(r))) {
        unused.images += 1;
        unused.bytes += image.size;
    }
    let ours: Vec<_> = containers.iter().filter(|c| c.made_by_us()).collect();
    unused.containers = settled().map(|(app, s)| ours.iter().filter(|c| useless(s, app, c)).count() as u32).sum();
    let states: Vec<State> = states.iter().map(|(_, s)| s.clone()).collect();
    for image in untagged(&states, containers, images) {
        unused.untagged += 1;
        unused.untagged_bytes += image.size;
    }
    unused
}

/// Images without a name that no container uses, also a stopped one, and whose digest no app of ours ever recorded:
/// what our own cleanup keeps or removes is never part of it.
fn untagged<'a>(states: &[State], containers: &[docker::Listed], images: &'a [docker::Stored]) -> Vec<&'a docker::Stored> {
    let recorded: HashSet<&str> = states
        .iter()
        .flat_map(|s| {
            let versions = s.current.iter().chain(s.next.as_ref().map(|n| &n.version)).chain(s.old.as_ref().map(|o| &o.0));
            s.images.iter().map(|i| i.1.as_str()).chain(versions.map(|v| v.digest.as_str()))
        })
        .collect();
    let used: HashSet<&str> = containers.iter().map(|c| c.image_id.as_str()).collect();
    let ours = |i: &docker::Stored| i.repo_digests.iter().flatten().any(|r| r.rsplit_once('@').is_some_and(|(_, d)| recorded.contains(d)));
    images.iter().filter(|i| i.untagged() && !used.contains(i.id.as_str()) && !ours(i)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        fake::{container, Fake},
        state::Version,
    };
    use serde_json::{json, Value};
    use std::sync::Mutex;
    use temuku_proto::deploy::{JobResult, LoginState, Restart};

    fn digest(n: u32) -> String {
        format!("sha256:{n:064}")
    }

    fn version(job: &str, n: u32) -> Version {
        Version { job: job.into(), image: "ghcr.io/acme/shop".into(), tag: format!("v{n}"), digest: digest(n), spec: 0, stop_secs: 1, single: false, domains: vec![], restart: Restart::Always, cron: vec![], network: None, health: None }
    }

    /// `shop` serves v8 and keeps v8 to v4; v3, v2 and v1 are past those. Docker has every image, a Coolify container
    /// uses v2, an image of Coolify sits beside them, and the container of a failed job 9 is left.
    fn server() -> (Fake, Arc<Mutex<Vec<String>>>) {
        let asked = Arc::new(Mutex::new(vec![]));
        let seen = asked.clone();
        let mut containers = vec![container("8", "temuku-shop-8", "exited", "Exited (0)"), container("9", "temuku-shop-9", "exited", "Exited (1)")];
        // Somebody else's: no labels of ours, and one with our labels but another name.
        containers.push(json!({ "Id": "coolify-1", "Names": ["/coolify-db"], "State": "running", "Status": "Up", "ImageID": "img-2", "Labels": {} }));
        let mut fake_label = container("7", "coolify-proxy", "exited", "Exited (0)");
        fake_label["Id"] = json!("coolify-2");
        containers.push(fake_label);
        let fake = Fake::start(containers, move |asked| {
            seen.lock().unwrap().push(asked.to_string());
            // Docker refuses to remove an image that a container uses.
            asked.contains(&format!("@{}", digest(2))).then_some("conflict: image is being used by running container coolify-1")
        });
        {
            let mut images = fake.images.lock().unwrap();
            for n in 1..=8 {
                images.push(json!({ "Id": format!("img-{n}"), "RepoDigests": [format!("ghcr.io/acme/shop@{}", digest(n))], "Size": 1000 * n }));
            }
            images.push(json!({ "Id": "img-coolify", "RepoDigests": ["ghcr.io/coollabsio/coolify@sha256:c"], "RepoTags": ["ghcr.io/coollabsio/coolify:latest"], "Size": 99_999 }));
        }
        let folder = Folder::lock(&fake.deployer.cfg.state, "shop").unwrap();
        let images = (1..=8).rev().map(|n| ("ghcr.io/acme/shop".to_string(), digest(n))).collect();
        let last = JobResult { runtime: None, job: "9".into(), ok: false, message: String::new(), digest: None, warnings: vec![] };
        folder.save(&State { current: Some(version("8", 8)), images, last: Some(last), ..State::default() }).unwrap();
        (fake, asked)
    }

    #[test]
    fn a_cleanup_removes_only_what_nobody_needs() {
        let (fake, asked) = server();
        let d = &fake.deployer;
        assert_eq!(d.unused(), Some(Unused { images: 2, containers: 1, bytes: 1000 + 3000, ..Unused::default() }), "v3 and v1, not v2 that Coolify uses; the failed container");
        d.cleanup();
        let asked = asked.lock().unwrap().clone();
        let removed: Vec<_> = asked.iter().filter(|a| a.starts_with("DELETE")).cloned().collect();
        let image = |n| format!("DELETE /images/ghcr.io/acme/shop@{}", digest(n));
        let set: HashSet<&str> = removed.iter().map(|r| r.split('?').next().unwrap()).collect();
        let (v3, v2, v1) = (image(3), image(2), image(1));
        assert_eq!(set, HashSet::from([v3.as_str(), v2.as_str(), v1.as_str(), "DELETE /containers/id-9"]), "v2 is tried, and Docker refuses");
        assert!(removed.iter().all(|r| !r.contains("coolify") && !r.contains("volumes") && !r.contains("id-8")), "{removed:?}");
        for n in 4..=8 {
            assert!(!removed.contains(&image(n)), "v{n} is kept for a rollback");
        }
        let state = Folder::lock(&d.cfg.state, "shop").unwrap().load().unwrap();
        assert_eq!(state.images.len(), 6, "the five kept, and v2 to try again");
        assert_eq!(state.images[5].1, digest(2));
        assert_eq!(fake.find("8").map(|c| c.1), Some("exited".into()), "the stopped current version stays");
        assert_eq!(fake.find("9"), None);
        assert!(fake.containers.lock().unwrap().iter().any(|c| c["Id"] == "coolify-2"), "our labels on another name are not ours");
    }

    #[test]
    fn a_wide_cleanup_takes_untagged_images_of_nobody_and_old_build_cache() {
        let (fake, asked) = server();
        let d = &fake.deployer;
        {
            let mut images = fake.images.lock().unwrap();
            // Left by a build: no name, no container. Also one that names nothing but still has a digest of somebody's pull.
            images.push(json!({ "Id": "img-left", "RepoTags": [], "Size": 500 }));
            images.push(json!({ "Id": "img-old-pull", "RepoTags": ["<none>:<none>"], "RepoDigests": ["nginx@sha256:9"], "Size": 70 }));
            // Without a name, but a container uses it.
            images.push(json!({ "Id": "img-2b", "Size": 5 }));
        }
        fake.containers.lock().unwrap().push(json!({ "Id": "coolify-3", "Names": ["/coolify-job"], "State": "exited", "Status": "Exited (0)", "ImageID": "img-2b", "Labels": {} }));
        let unused = d.unused().unwrap();
        assert_eq!((unused.untagged, unused.untagged_bytes), (2, 570), "not our images without a tag, not the used one, not Coolify's");
        d.cleanup_wide();
        let asked = asked.lock().unwrap().clone();
        let removed: HashSet<&str> = asked.iter().filter(|a| a.starts_with("DELETE /images")).map(|a| a.split('?').next().unwrap()).collect();
        assert_eq!(removed, HashSet::from(["DELETE /images/img-left", "DELETE /images/img-old-pull"]), "{asked:?}");
        assert!(asked.iter().all(|a| !a.contains("force")), "Docker decides what a container needs");
        assert!(asked.iter().any(|a| a.starts_with("POST /build/prune?filters=%7B%22until%22%3A%5B%22168h%22%5D%7D")), "{asked:?}");
    }

    #[test]
    fn a_wide_cleanup_leaves_images_while_a_deploy_runs_or_a_state_is_unreadable() {
        let (fake, asked) = server();
        let d = &fake.deployer;
        fake.images.lock().unwrap().push(json!({ "Id": "img-pulled", "RepoTags": [], "RepoDigests": ["ghcr.io/acme/shop@sha256:9"], "Size": 500 }));
        let deletes = || asked.lock().unwrap().iter().filter(|a| a.starts_with("DELETE /images")).count();
        lock(&d.running).insert("1".into());
        d.cleanup_wide();
        assert_eq!(deletes(), 0, "the image a running deploy just pulled");
        lock(&d.running).clear();
        let apps = d.cfg.state.join("apps");
        std::fs::create_dir_all(apps.join("broken")).unwrap();
        std::fs::write(apps.join("broken").join("state.json"), "not json").unwrap();
        assert!(d.unused().is_none(), "no count without every record");
        d.cleanup_wide();
        assert_eq!(deletes(), 0, "an unreadable state could hold this image");
    }

    #[test]
    fn docker_times_read_as_unix_seconds() {
        assert_eq!(docker::unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(docker::unix("2026-12-20T06:50:14.194Z"), Some(1_797_749_414));
        assert_eq!(docker::unix("2024-02-29T12:00:00+08:00"), Some(1_709_208_000));
        assert_eq!(docker::unix("not a time"), None);
    }

    #[test]
    fn an_image_that_another_app_keeps_stays() {
        let (fake, asked) = server();
        let d = &fake.deployer;
        let other = Folder::lock(&d.cfg.state, "blog").unwrap();
        // blog runs the same image and rolls back to v1.
        other.save(&State { current: Some(version("3", 7)), images: vec![("ghcr.io/acme/shop".into(), digest(7)), ("ghcr.io/acme/shop".into(), digest(1))], ..State::default() }).unwrap();
        drop(other);
        assert_eq!(d.unused().map(|u| u.images), Some(1), "only v3");
        d.cleanup();
        let removed: Vec<_> = asked.lock().unwrap().iter().filter(|a| a.starts_with("DELETE /images")).cloned().collect();
        assert!(removed.iter().all(|r| !r.contains(&digest(1))), "{removed:?}");
    }

    #[test]
    fn an_unfinished_deploy_is_left_alone_and_unknown_is_not_zero() {
        let (fake, asked) = server();
        let d = &fake.deployer;
        let folder = Folder::lock(&d.cfg.state, "shop").unwrap();
        let mut state = folder.load().unwrap();
        state.next = Some(state::Next { version: version("9", 9), step: temuku_proto::deploy::Step::Starting, stopped_current: false, drain_secs: 0 });
        folder.save(&state).unwrap();
        drop(folder);
        assert_eq!(d.unused(), Some(Unused::default()));
        d.cleanup();
        assert!(!asked.lock().unwrap().iter().any(|a| a.starts_with("DELETE")));
        fake.images.lock().unwrap().push(Value::Null);
        assert_eq!(d.unused(), None, "a list that cannot be read");
    }

    #[test]
    fn the_answer_holds_presence_and_settings_only() {
        let (fake, _) = server();
        let d = &fake.deployer;
        d.docker(7, vec!["ghcr.io".into(), "not a registry/x".into()], true);
        let answer = (0..200)
            .find_map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(20));
                d.hub.sent().into_iter().find_map(|m| if let FromDeployer::Docker(r) = m { Some(r) } else { None })
            })
            .expect("an answer");
        assert_eq!((answer.ask, answer.logins.len(), answer.entrypoints.clone()), (7, 1, vec!["http".to_string(), "https".to_string()]));
        // The test runs as a user without /root/.docker/config.json, or with one it cannot read.
        assert!(matches!(answer.logins[0].login, LoginState::Missing | LoginState::Invalid | LoginState::Present | LoginState::Helper));
        assert_eq!(answer.unused, Some(Unused::default()), "after the cleanup only v2 is left, which Coolify uses");
        assert_eq!(d.asks.load(SeqCst), 0);
    }

    #[test]
    fn the_weekly_cleanup_is_on_sunday_once() {
        let (fake, asked) = server();
        // 2026-12-20 is a Sunday.
        let sunday = 1_797_724_800 / 60 + 3 * 60;
        let mut last = 0;
        assert_eq!(fake.deployer.weekly(sunday - 1, &mut last), Some(sunday));
        assert_eq!(fake.deployer.weekly(sunday, &mut last), Some(sunday + 7 * 24 * 60));
        assert_eq!(fake.deployer.weekly(sunday, &mut last), Some(sunday + 7 * 24 * 60));
        assert_eq!(last, sunday);
        let deletes = || asked.lock().unwrap().iter().filter(|a| a.starts_with("DELETE /containers")).count();
        for _ in 0..200 {
            if deletes() > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(deletes(), 1);
    }
}
