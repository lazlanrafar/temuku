//! The Docker networks of isolated projects, `temuku-net-PROJECT`. The proxy is on each of them, and so are the services of
//! shared projects; the apps of other projects never are. Docker is asked who is where, so nothing of that is stored.
use crate::{
    address::{self, Addresses, Seat},
    clean::every_state,
    config::Config,
    docker::{self, Create, Endpoint, Listed},
    job::{lock, Deployer},
    state::{self, State, Version},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    sync::Arc,
    thread,
    time::Duration,
};
use temuku_proto::deploy::Network;

/// A proxy that was made again is without the networks for this long at most.
const LOOK: Duration = Duration::from_secs(5);
const PREFIX: &str = "temuku-net-";

/// The Docker network that a container is made on.
pub fn of(cfg: &Config, network: Option<&Network>) -> String {
    network.map_or_else(|| cfg.network.clone(), |n| format!("{PREFIX}{}", n.name))
}

/// Every network that a version is on, also one that still has to stop, with the apps that were asked to join it.
type Nets<'a> = BTreeMap<String, BTreeSet<&'a String>>;

/// Those that serve or are about to.
fn versions(state: &State) -> impl Iterator<Item = &Version> {
    state.current.iter().chain(state.next.as_ref().map(|n| &n.version))
}

fn nets<'a>(cfg: &Config, states: &'a [(String, State)]) -> Nets<'a> {
    let mut all = Nets::new();
    for v in states.iter().flat_map(|(_, s)| versions(s).chain(s.old.as_ref().map(|(v, _)| v))) {
        all.entry(of(cfg, v.network.as_ref())).or_default().extend(v.network.iter().flat_map(|n| &n.guests));
    }
    all
}

/// The networks that a version joins besides its own: all of them for a service of a shared project, else those that ask
/// for it while its own project is not isolated. The deploy that is about to start (`now`) gets all its guests, because
/// some may be of a version from before their project was shared.
fn joins<'a>(cfg: &Config, nets: &'a Nets, app: &String, v: &Version, now: Option<&str>) -> Vec<&'a String> {
    let (own, shared) = (of(cfg, v.network.as_ref()), v.network.as_ref().is_some_and(|n| n.shared));
    let asked = |net: &String, guests: &BTreeSet<&String>| guests.contains(app) && (v.network.is_none() || now == Some(net));
    nets.iter().filter(|(net, guests)| **net != own && (shared || asked(net, guests))).map(|(net, _)| net).collect()
}

impl Deployer {
    /// On a thread of its own, for as long as the deployer runs.
    pub fn watch_networks(self: &Arc<Self>) {
        let d = self.clone();
        let spawned = thread::Builder::new().name("networks".into()).spawn(move || {
            let seat = d.turn();
            if let Err(e) = address::drop_holders() {
                eprintln!("what held the address of an app stays until the next deploy. {e}");
            }
            drop(seat);
            d.leave();
            let mut said = String::new();
            loop {
                let why = d.attach(None).err().unwrap_or_default();
                if why != said && !why.is_empty() {
                    eprintln!("{why}");
                }
                said = why;
                thread::sleep(LOOK);
            }
        });
        if let Err(e) = spawned {
            eprintln!("a proxy that is made again does not get back to the networks of the projects: {e}");
        }
    }

    /// Those that can be read.
    fn states(&self) -> Vec<(String, State)> {
        let load = |app: String| state::load(&self.cfg.state.join("apps").join(&app)).ok().map(|s| (app, s));
        state::apps(&self.cfg.state).into_iter().filter_map(load).collect()
    }

    fn proxy<'a>(&self, all: &'a [Listed]) -> Vec<&'a Listed> {
        let ports: Vec<u16> = self.cfg.proxy.iter().filter_map(|p| p.address.rsplit_once(':')?.1.parse().ok()).collect();
        let is = |c: &&Listed| match self.cfg.traefik.as_str() {
            "" => c.on(&self.cfg.network) && c.publishes(&ports),
            name => c.name() == name,
        };
        all.iter().filter(|c| c.state == "running").filter(is).collect()
    }

    /// Puts the proxy and the apps on the networks where they are missing, while they run and with one list of Docker.
    /// `now` is the network of a deploy that is about to start: only that one is looked at, and made when it is not there.
    /// Says whether there is a proxy. Asks Docker nothing while no project is isolated.
    pub fn attach(&self, now: Option<&str>) -> Result<bool, String> {
        let _one = lock(&self.networks);
        let states = self.states();
        let nets = nets(&self.cfg, &states);
        if nets.keys().all(|net| *net == self.cfg.network) {
            return Ok(true);
        }
        if let Some(net) = now.filter(|net| *net != self.cfg.network) {
            docker::network(net).map_err(|e| {
                let full = e.to_string().contains("address pool");
                format!("The network of the project cannot be made. {e}.{}", if full { " Give Docker more ranges with default-address-pools in /etc/docker/daemon.json." } else { "" })
            })?;
        }
        let all = docker::list().map_err(|e| format!("The networks of the projects cannot be looked at. {e}."))?;
        let looked_at = |net: &&String| now.is_none_or(|now| now == *net);
        let mut failed = None;
        let mut join = |net: &str, c: &Listed, aliases: &[String], address: Option<Ipv4Addr>| {
            // One that is between two states is tried again in the next round.
            if c.on(net) || ["restarting", "removing", "dead"].contains(&c.state.as_str()) {
                return;
            }
            let joined = docker::connect(net, &c.id, &Endpoint::joined(aliases, address));
            if let Err(e) = joined.or_else(|e| if docker::in_use(&e) { docker::connect(net, &c.id, &Endpoint::joined(aliases, None)) } else { Err(e) }) {
                failed.get_or_insert(format!("{} cannot join the network {net}. {e}.", c.name()));
            }
        };
        let proxy = self.proxy(&all);
        for net in nets.keys().filter(looked_at).filter(|net| **net != self.cfg.network) {
            proxy.iter().for_each(|c| join(net, c, &[], None));
        }
        for (app, s, v) in states.iter().flat_map(|(app, s)| versions(s).map(move |v| (app, s, v))) {
            let Some(c) = all.iter().find(|c| c.made_by_us() && c.label(docker::APP) == Some(app) && c.label(docker::JOB) == Some(&*v.job)) else { continue };
            for net in joins(&self.cfg, &nets, app, v, now).into_iter().filter(looked_at) {
                // Asked again for each, because the one before may have got the address.
                let address = (v.single && !c.on(net)).then(|| address::fixed(docker::networks().ok()?.iter().find(|n| n.name == *net), &docker::list().ok()?, s.addresses.get(net))).flatten();
                join(net, c, std::slice::from_ref(app), address);
            }
        }
        failed.map_or(Ok(!proxy.is_empty()), Err)
    }

    /// Creates a container of a version on its own network and on those that it joins, all before it starts. One that never
    /// runs beside another version gets fixed addresses where it can, those from before when there are any.
    pub fn make(&self, _seat: &Seat, name: &str, app: &str, version: &Version, mut container: Create, addresses: &Addresses) -> docker::Result<()> {
        let states = self.states();
        let nets = nets(&self.cfg, &states);
        let aliases = container.networking_config.endpoints_config.values().next().map_or(vec![], |e| e.aliases.clone());
        // A command that runs beside the app has no name and takes any address.
        let known = if version.single && !aliases.is_empty() { Some((docker::networks()?, docker::list()?)) } else { None };
        let address = |net: &str| known.as_ref().and_then(|(nets, all)| address::fixed(nets.iter().find(|n| n.name == net), all, addresses.get(net)));
        let own = std::mem::take(&mut container.networking_config.endpoints_config);
        container.networking_config.endpoints_config = own.into_iter().map(|(net, e)| { let at = address(&net); (net, e.at(at)) }).collect();
        docker::create(name, &container)?;
        joins(&self.cfg, &nets, &app.into(), version, None).into_iter().try_for_each(|net| docker::connect(net, name, &Endpoint::joined(&aliases, address(net))))
    }

    /// Removes the networks that no version is on any more. One with a container of somebody else stays as it is.
    pub fn leave(&self) {
        let _one = lock(&self.networks);
        let left = || {
            let made: Vec<String> = docker::networks()?.into_iter().filter(|n| n.ours()).map(|n| n.name).collect();
            // Without the state of every app nobody knows whether one is still needed.
            let Some(states) = every_state(&self.cfg.state).filter(|_| !made.is_empty()) else { return Ok(()) };
            let nets = nets(&self.cfg, &states);
            let unused: Vec<&String> = made.iter().filter(|net| net.starts_with(PREFIX) && !nets.contains_key(*net)).collect();
            if unused.is_empty() {
                return Ok(());
            }
            let all = docker::list()?;
            let proxy: Vec<&str> = self.proxy(&all).iter().map(|c| c.id.as_str()).collect();
            for net in unused {
                let on: Vec<&Listed> = all.iter().filter(|c| c.on(net)).collect();
                // A scheduled job of the version before may still run and need it. The next deploy or start looks again.
                if on.iter().any(|c| c.made_by_us() && c.label(docker::JOB).is_some_and(|j| j.contains(crate::cron::LABEL))) {
                    continue;
                }
                if on.iter().all(|c| c.made_by_us() || proxy.contains(&c.id.as_str())) {
                    on.iter().try_for_each(|c| docker::disconnect(net, &c.id))?;
                    docker::remove_network(net)?;
                }
            }
            Ok::<_, docker::Error>(())
        };
        if let Err(e) = left() {
            eprintln!("a network that no project uses stays until the next deploy. {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        fake::{container, Fake},
        state::Folder,
    };
    use serde_json::{json, Value};
    use std::sync::Mutex;
    use temuku_proto::deploy::{Action, JobResult};

    /// A container of the app `app` that serves with this job, on the shared network and as this network says in its state.
    fn serving(fake: &Fake, app: &str, job: &str, network: Value) {
        let mut c = container(job, &format!("temuku-{app}-{job}"), "running", "Up");
        c["Labels"][docker::APP] = json!(app);
        c["NetworkSettings"] = json!({ "Networks": { "coolify": { "IPAddress": "127.0.0.1" } } });
        fake.containers.lock().unwrap().push(c);
        let version = json!({ "job": job, "image": "ghcr.io/acme/shop", "tag": "v1", "digest": "sha256:1", "spec": 0, "stop_secs": 1, "single": false, "domains": [], "network": network });
        let state = State { current: Some(serde_json::from_value(version).unwrap()), ..Default::default() };
        Folder::lock(&fake.deployer.cfg.state, app).unwrap().save(&state).unwrap();
    }

    fn proxy(fake: &Fake) {
        let traefik = json!({ "Id": "id-proxy", "Names": ["/traefik"], "State": "running", "Status": "Up", "Labels": {}, "Ports": [{ "PublicPort": 1 }],
            "NetworkSettings": { "Networks": { "coolify": { "IPAddress": "127.0.0.1" } } } });
        fake.containers.lock().unwrap().push(traefik);
    }

    /// Deploys `app` with this network and returns the result.
    fn deploy(fake: &Fake, app: &str, job: &str, network: Value, more: &[(&str, Value)]) -> JobResult {
        let mut spec = json!({ "image": "ghcr.io/acme/shop", "tag": "v2", "digest": format!("sha256:{}", "0".repeat(64)), "port": null, "domains": [], "blocked_paths": [], "env": {}, "files": [],
            "volumes": [], "health_path": null, "health_secs": 60, "single": false, "drain_secs": 0, "stop_secs": 1, "memory_mb": null, "milli_cpus": null, "network": network });
        more.iter().for_each(|(k, v)| spec[*k] = v.clone());
        fake.deployer.work(&job.into(), app, Action::Deploy(Box::new(serde_json::from_value(spec).unwrap())));
        state::load(&fake.deployer.cfg.state.join("apps").join(app)).unwrap().last.unwrap()
    }

    fn on(fake: &Fake, name: &str) -> Vec<String> {
        fake.on(name).into_keys().collect()
    }

    #[test]
    fn a_project_moves_to_its_network_one_app_at_a_time() {
        let fake = Fake::start(vec![], |_| None);
        proxy(&fake);
        for (app, job) in [("p-web", "1"), ("p-api", "2"), ("infra-db", "3"), ("q-bank", "4")] {
            serving(&fake, app, job, Value::Null);
        }
        let network = |guest: &str| json!({ "name": "p1", "guests": [guest, "infra-db"] });
        let r = deploy(&fake, "p-web", "5", network("p-api"), &[]);
        assert!(r.ok, "{r:?}");
        assert_eq!(on(&fake, "temuku-p-web-5"), ["temuku-net-p1"], "the new version is only there");
        assert_eq!(fake.on("temuku-p-web-5")["temuku-net-p1"], ["p-web"]);
        // The others came over while they run, by the name that they always had.
        for (app, name) in [("p-api", "temuku-p-api-2"), ("infra-db", "temuku-infra-db-3")] {
            assert_eq!(fake.on(name).get("temuku-net-p1").map(|a| a.join(",")), Some(app.into()));
        }
        assert_eq!((on(&fake, "traefik"), on(&fake, "temuku-q-bank-4")), (vec!["coolify".into(), "temuku-net-p1".into()], vec!["coolify".to_string()]));
        // A service of a project that is not isolated keeps the way to those that use it, and its commands have it too.
        let r = deploy(&fake, "infra-db", "6", Value::Null, &[("pre_deploy", json!(["true"]))]);
        assert!(r.ok, "{r:?}");
        assert_eq!(on(&fake, "temuku-infra-db-6"), ["coolify", "temuku-net-p1"]);

        assert!(deploy(&fake, "p-api", "7", network("p-web"), &[]).ok);
        assert_eq!(on(&fake, "temuku-p-api-7"), ["temuku-net-p1"]);
        // Back again: the network goes with the last one that needs it.
        assert!(deploy(&fake, "p-web", "8", Value::Null, &[]).ok);
        assert_eq!(on(&fake, "temuku-p-web-8"), ["coolify", "temuku-net-p1"], "p-api still looks for it there");
        assert!(deploy(&fake, "p-api", "9", Value::Null, &[]).ok);
        for name in ["temuku-p-api-9", "temuku-p-web-8", "temuku-infra-db-6", "traefik"] {
            assert_eq!(on(&fake, name), ["coolify"], "{name}");
        }
        assert!(fake.networks.lock().unwrap().is_empty());
    }

    #[test]
    fn a_shared_service_joins_every_project_and_they_never_meet() {
        let fake = Fake::start(vec![], |_| None);
        proxy(&fake);
        let shared = json!({ "name": "infra", "shared": true });
        assert!(deploy(&fake, "infra-db", "1", shared.clone(), &[]).ok);
        assert_eq!(on(&fake, "temuku-infra-db-1"), ["temuku-net-infra"]);
        // Projects that come later, one of them not isolated.
        for (app, job, network) in [("p-web", "2", json!({ "name": "p1", "guests": ["infra-db"] })), ("q-web", "3", json!({ "name": "q1", "guests": ["infra-db"] })), ("old-web", "4", Value::Null)] {
            let r = deploy(&fake, app, job, network, &[]);
            assert!(r.ok, "{r:?}");
        }
        let all = ["coolify", "temuku-net-infra", "temuku-net-p1", "temuku-net-q1"];
        assert_eq!(on(&fake, "temuku-infra-db-1"), all);
        assert_eq!((on(&fake, "temuku-p-web-2"), on(&fake, "temuku-q-web-3")), (vec!["temuku-net-p1".to_string()], vec!["temuku-net-q1".to_string()]));
        assert!(deploy(&fake, "infra-db", "5", shared, &[("command", json!(["x"]))]).ok);
        assert_eq!(on(&fake, "temuku-infra-db-5"), all, "before it starts");
        // No longer shared: a project that still names it does not get it back.
        assert!(deploy(&fake, "infra-db", "6", json!({ "name": "infra" }), &[]).ok);
        fake.deployer.attach(None).unwrap();
        assert_eq!(on(&fake, "temuku-infra-db-6"), ["temuku-net-infra"]);

        // The last app of a project takes the network along, unless somebody else is on it.
        fake.containers.lock().unwrap().push(json!({ "Id": "x", "Names": ["/theirs"], "State": "running", "Status": "Up", "Labels": {}, "NetworkSettings": { "Networks": { "temuku-net-q1": { "IPAddress": "" } } } }));
        for (app, job) in [("p-web", "7"), ("q-web", "8")] {
            fake.deployer.work(&job.into(), app, Action::Remove { data: false });
        }
        let mut left = fake.networks.lock().unwrap().clone();
        left.sort();
        assert_eq!(left, ["temuku-net-infra", "temuku-net-q1"]);
        assert_eq!(on(&fake, "theirs"), ["temuku-net-q1"]);
    }

    #[test]
    fn a_network_stays_while_a_scheduled_job_runs_on_it() {
        let fake = Fake::start(vec![], |_| None);
        proxy(&fake);
        assert!(deploy(&fake, "p-web", "1", json!({ "name": "p1" }), &[]).ok);
        let mut run = container("1-cron-nightly", "temuku-p-web-1-cron-nightly", "running", "Up");
        run["Labels"][docker::APP] = json!("p-web");
        run["NetworkSettings"] = json!({ "Networks": { "temuku-net-p1": { "IPAddress": "127.0.0.1" } } });
        fake.containers.lock().unwrap().push(run);
        assert!(deploy(&fake, "p-web", "2", Value::Null, &[]).ok);
        assert_eq!((fake.networks.lock().unwrap().len(), on(&fake, "temuku-p-web-1-cron-nightly")), (1, vec!["temuku-net-p1".to_string()]));
        fake.containers.lock().unwrap().retain(|c| c["Id"] != "id-1-cron-nightly");
        fake.deployer.leave();
        assert!(fake.networks.lock().unwrap().is_empty());
    }

    #[test]
    fn a_proxy_that_was_made_again_comes_back_with_one_question() {
        let asked = Arc::new(Mutex::new(vec![]));
        let seen = asked.clone();
        let fake = Fake::start(vec![], move |a| {
            seen.lock().unwrap().push(a.to_string());
            None
        });
        serving(&fake, "p-web", "1", Value::Null);
        proxy(&fake);
        assert_eq!(fake.deployer.attach(None), Ok(true));
        assert!(asked.lock().unwrap().is_empty(), "nothing is asked while no project is isolated");
        assert!(deploy(&fake, "p-web", "2", json!({ "name": "p1" }), &[]).ok);
        fake.containers.lock().unwrap().retain(|c| c["Id"] != "id-proxy");
        assert_eq!(fake.deployer.attach(None), Ok(false));
        proxy(&fake);
        for calls in [2, 1] {
            asked.lock().unwrap().clear();
            assert_eq!(fake.deployer.attach(None), Ok(true));
            assert_eq!(asked.lock().unwrap().len(), calls, "a list, and the way back once: {:?}", asked.lock().unwrap());
        }
        assert_eq!(on(&fake, "traefik"), ["coolify", "temuku-net-p1"]);
    }

    #[test]
    fn a_failed_move_leaves_everything_as_it_was() {
        let web = [("port", json!(80)), ("domains", json!(["a.test"]))];
        let network = json!({ "name": "p1", "guests": ["p-api"] });
        // Without a proxy nobody would reach it.
        let fake = Fake::start(vec![], |_| None);
        serving(&fake, "p-web", "1", Value::Null);
        serving(&fake, "p-api", "2", Value::Null);
        let r = deploy(&fake, "p-web", "3", network.clone(), &web);
        assert!(!r.ok && r.message.contains("TEMUKU_TRAEFIK") && r.message.ends_with("v1 is still the active version."), "{r:?}");
        // A network that is not ours, a guest that cannot join, and a version that does not start.
        for (refuse, why) in [("/networks/temuku-net-p1/connect", "cannot join the network"), ("/networks/create", "cannot be made"), ("/temuku-p-web-3/start", "does not start")] {
            let fake = Fake::start(vec![], move |asked| asked.contains(refuse).then_some("no"));
            proxy(&fake);
            serving(&fake, "p-web", "1", Value::Null);
            serving(&fake, "p-api", "2", Value::Null);
            let r = deploy(&fake, "p-web", "3", network.clone(), &[]);
            assert!(!r.ok && r.message.contains(why) && r.message.ends_with("v1 is still the active version."), "{r:?}");
            for name in ["temuku-p-web-1", "temuku-p-api-2", "traefik"] {
                assert_eq!(on(&fake, name), ["coolify"], "{refuse}: {name}");
            }
            assert!(fake.networks.lock().unwrap().is_empty() && fake.find("3").is_none(), "{refuse}");
        }
        let fake = Fake::start(vec![], |_| None);
        proxy(&fake);
        fake.networks.lock().unwrap().push("temuku-net-foreign".into());
        let r = deploy(&fake, "p-web", "3", json!({ "name": "foreign" }), &[]);
        assert!(!r.ok && r.message.contains("was not made by Temuku"), "{r:?}");
        assert_eq!(fake.networks.lock().unwrap().len(), 1);
    }

    #[test]
    fn an_unchanged_app_takes_new_guests_without_a_new_container() {
        let fake = Fake::start(vec![], |_| None);
        serving(&fake, "p-api", "1", Value::Null);
        assert!(deploy(&fake, "p-web", "2", json!({ "name": "p1" }), &[]).ok);
        let r = deploy(&fake, "p-web", "3", json!({ "name": "p1", "guests": ["p-api"] }), &[]);
        assert!(r.message.contains("already runs like this"), "{r:?}");
        fake.deployer.attach(None).unwrap();
        assert_eq!(on(&fake, "temuku-p-api-1"), ["coolify", "temuku-net-p1"]);
    }
}
