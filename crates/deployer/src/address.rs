//! An app that stops before its next version starts gets the same address on every network again: some clients look a name up
//! once and keep the address for ever. On a network that we made since 1.5.1 its address is fixed, in the half that Docker
//! never hands out. On any other network Docker refuses a fixed one and hands out the lowest that is free, so for a moment
//! containers that do nothing hold the free ones below it.
use crate::{
    docker::{self, Endpoint, Listed, Net},
    job::{lock, Deployer},
};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    path::PathBuf,
    sync::MutexGuard,
};

/// The argument that makes this program hold addresses in a container.
pub const HOLD: &str = "hold";
const HOLDER: &str = "temuku.hold";
/// More are not worth the time.
const MOST: usize = 20;

/// By network.
pub type Addresses = BTreeMap<String, Ipv4Addr>;

/// While it lives, nobody else of ours starts or changes networks, and the free addresses below those of an app are held.
pub struct Seat<'a> {
    holders: Vec<String>,
    _one: MutexGuard<'a, ()>,
}

impl Drop for Seat<'_> {
    fn drop(&mut self) {
        for name in &self.holders {
            if let Err(e) = docker::remove(name) {
                eprintln!("the container {name} stays until the next deploy. {e}");
            }
        }
    }
}

/// Keeps what is known while the container has none, like one between two crashes.
pub fn note(container: &str, addresses: &mut Addresses) {
    let networks = docker::inspect(container).ok().flatten().filter(|c| c.state.running).and_then(|c| c.network_settings.networks).unwrap_or_default();
    let now: Addresses = networks.into_iter().filter_map(|(net, a)| Some((net, a.ip.parse().ok()?))).collect();
    if !now.is_empty() {
        *addresses = now;
    }
}

/// Those of the containers on it, also what is fixed for one that is stopped.
fn used(net: &Net, all: &[Listed]) -> BTreeSet<Ipv4Addr> {
    let on = all.iter().filter_map(|c| c.network_settings.as_ref()?.networks.as_ref()?.get(&net.name));
    on.filter_map(|a| a.ip.parse().ok().or(a.fixed())).collect()
}

/// A fixed address on this network: the one from before, else the lowest that nobody has. None where Docker takes none.
pub fn fixed(net: Option<&Net>, all: &[Listed], before: Option<&Ipv4Addr>) -> Option<Ipv4Addr> {
    let (net, mut kept) = (net?, net?.reserved()?);
    let used = used(net, all);
    before.copied().filter(|b| kept.any(|a| a == *b)).or_else(|| net.reserved()?.find(|a| !used.contains(a)))
}

/// What a deployer that died in the middle left. Only while nobody has a seat.
pub fn drop_holders() -> docker::Result<bool> {
    let left: Vec<Listed> = docker::list()?.into_iter().filter(|c| c.label(HOLDER).is_some() && c.name().starts_with("temuku-hold-")).collect();
    left.iter().try_for_each(|c| docker::remove(&c.id)).map(|()| !left.is_empty())
}

fn hold(program: PathBuf, image: &str, addresses: &Addresses, holders: &mut Vec<String>) -> docker::Result<()> {
    drop_holders()?;
    let (nets, all) = (docker::networks()?, docker::list()?);
    let free = |net: &Net| Some((net.name.clone(), net.below(*addresses.get(&net.name)?).filter(|a| !used(net, &all).contains(a)).count()));
    let free: Vec<(String, usize)> = nets.iter().filter_map(free).collect();
    let most = free.iter().map(|(_, n)| *n).max().unwrap_or(0);
    if most > MOST {
        return Err(docker::Error::Stopped(format!("{most} lower ones are free")));
    }
    for n in 0..most {
        let name = format!("temuku-hold-{n}");
        let mut on = free.iter().filter(|(_, count)| *count > n).map(|(net, _)| net);
        docker::create(&name, &json!({
            "Image": image, "User": "0:0", "Entrypoint": ["/temuku-deployer", HOLD], "Cmd": [], "Healthcheck": { "Test": ["NONE"] }, "Labels": { HOLDER: "true", "traefik.enable": "false" },
            "HostConfig": { "NetworkMode": on.next(), "Mounts": [{ "Type": "bind", "Source": program, "Target": "/temuku-deployer", "ReadOnly": true }], "CapDrop": ["ALL"], "SecurityOpt": ["no-new-privileges"],
                "PidsLimit": 16, "Memory": 32 << 20, "LogConfig": { "Type": "json-file", "Config": { "max-size": "1m", "max-file": "1" } } },
        }))?;
        holders.push(name.clone());
        on.try_for_each(|net| docker::connect(net, &name, &Endpoint::joined(&[], None)))?;
        docker::start(&name)?;
    }
    Ok(())
}

/// Takes the fixed addresses that others have now from a container that is stopped. It stays on its networks.
fn loosen(container: &str) -> docker::Result<()> {
    let all = docker::list()?;
    // One that did not start, like this one, still says the addresses that it got before it failed.
    let taken = |net: &str, ip: Ipv4Addr| all.iter().any(|c| !["created", "exited"].contains(&c.state.as_str()) && c.address(net).is_some_and(|a| a.parse() == Ok(ip)));
    let networks = docker::inspect(container)?.and_then(|c| c.network_settings.networks).unwrap_or_default();
    networks.into_iter().filter(|(net, a)| a.fixed().is_some_and(|ip| taken(net, ip))).try_for_each(|(net, a)| {
        docker::disconnect(&net, container)?;
        docker::connect(&net, container, &Endpoint { aliases: a.aliases.unwrap_or_default(), ipam_config: None, gw_priority: a.gw_priority })
    })
}

impl Deployer {
    /// Without an address to keep.
    pub fn turn(&self) -> Seat<'_> {
        Seat { holders: vec![], _one: lock(&self.networks) }
    }

    /// Before the app stops, so that nobody waits for the holders. `image` is one that the server has.
    pub fn seat(&self, app: &str, image: &str, addresses: &Addresses) -> Seat<'_> {
        let mut seat = self.turn();
        if !addresses.is_empty() {
            if let Err(e) = crate::archive::program().and_then(|p| hold(p, image, addresses, &mut seat.holders)) {
                eprintln!("{app}: its address may change. {e}");
            }
        }
        seat
    }

    /// Starts the container of an app and notes where it is. An address that somebody else took never keeps it from
    /// starting. Returns what the clients of the app may have to know.
    pub fn start(&self, _seat: &Seat, app: &str, container: &str, addresses: &mut Addresses) -> docker::Result<Vec<String>> {
        match docker::start(container) {
            Err(e) if docker::in_use(&e) => loosen(container).and_then(|()| docker::start(container))?,
            other => other?,
        }
        let before = addresses.clone();
        note(container, addresses);
        let moved = before.iter().filter_map(|(net, old)| Some((net, old, addresses.get(net).filter(|new| *new != old)?)));
        Ok(moved.map(|(net, old, new)| format!("The address of {app} on the network {net} changed from {old} to {new}. Restart the apps that use {app} if they do not reach it any more.")).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        fake::{set_socket, socket, Fake},
        state,
    };
    use serde_json::{json, Value};
    use temuku_proto::deploy::{Action, JobResult};

    /// Deploys `app`, which has to stop first, on the network of its project.
    fn deploy(fake: &Fake, app: &str, job: &str, network: Value, more: &[(&str, Value)]) -> JobResult {
        let mut spec = json!({ "image": "ghcr.io/acme/shop", "tag": "v2", "digest": format!("sha256:{}", "0".repeat(64)), "port": null, "domains": [], "blocked_paths": [], "env": { "JOB": job }, "files": [],
            "volumes": [], "health_path": null, "health_secs": 60, "single": true, "drain_secs": 0, "stop_secs": 1, "memory_mb": null, "milli_cpus": null, "network": network });
        more.iter().for_each(|(k, v)| spec[*k] = v.clone());
        ask(fake, app, job, Action::Deploy(Box::new(serde_json::from_value(spec).unwrap())))
    }

    fn ask(fake: &Fake, app: &str, job: &str, action: Action) -> JobResult {
        fake.deployer.work(&job.into(), app, action);
        state::load(&fake.deployer.cfg.state.join("apps").join(app)).unwrap().last.unwrap()
    }

    fn on(fake: &Fake, app: &str) -> Vec<String> {
        fake.addresses(&format!("temuku-{app}-live"))
    }

    /// Somebody else on a network.
    fn other(fake: &Fake, net: &str, name: &str, address: u8, state: &str) {
        let fake_address = |net: &str| format!("{}.{address}", crate::fake::subnet(net));
        fake.containers.lock().unwrap().push(json!({ "Id": name, "Names": [format!("/{name}")], "State": state, "Status": "Up", "Labels": {}, "NetworkSettings": { "Networks": { net: { "IPAddress": fake_address(net) } } } }));
    }

    #[test]
    fn two_services_deployed_at_once_keep_their_addresses_on_networks_from_before() {
        let fake = Fake::start(vec![], |_| None);
        // As 1.5.0 left them: made without a range, and with holes where versions were replaced.
        fake.networks.lock().unwrap().extend(["temuku-net-infra".to_string(), "temuku-net-p1".into()]);
        for (net, address) in [("temuku-net-infra", 2), ("temuku-net-infra", 3), ("temuku-net-p1", 2)] {
            other(&fake, net, &format!("x-{net}-{address}"), address, "running");
        }
        let shared = json!({ "name": "infra", "shared": true });
        assert!(deploy(&fake, "p-api", "1", json!({ "name": "p1", "guests": ["infra-pg", "infra-redis"] }), &[]).ok);
        for (app, job) in [("infra-pg", "2"), ("infra-redis", "3")] {
            let r = deploy(&fake, app, job, shared.clone(), &[]);
            assert!(r.ok && r.warnings.is_empty(), "{r:?}");
        }
        let before = (on(&fake, "infra-pg"), on(&fake, "infra-redis"));
        assert_eq!(before, (vec!["temuku-net-infra 4".into(), "temuku-net-p1 4".into()], vec!["temuku-net-infra 5".to_string(), "temuku-net-p1 5".into()]));
        fake.containers.lock().unwrap().retain(|c| !c["Id"].as_str().unwrap().starts_with("x-"));
        for round in 0..3 {
            let socket = socket();
            std::thread::scope(|s| {
                for (app, job) in [("infra-redis", format!("r{round}")), ("infra-pg", format!("p{round}"))] {
                    let (fake, socket, shared) = (&fake, socket.clone(), shared.clone());
                    s.spawn(move || {
                        set_socket(socket);
                        let r = deploy(fake, app, &job, shared, &[]);
                        assert!(r.ok && r.warnings.is_empty(), "{r:?}");
                    });
                }
            });
            assert_eq!((on(&fake, "infra-pg"), on(&fake, "infra-redis")), before);
        }
        // Restarted, stopped and started, and back from a version that fails.
        for (job, action) in [("4", Action::Restart), ("5", Action::Stop), ("6", Action::Start)] {
            let r = ask(&fake, "infra-pg", job, action);
            assert!(r.ok && r.warnings.is_empty(), "{r:?}");
        }
        assert!(!deploy(&fake, "infra-pg", "7", shared, &[("after_start", json!(["false"]))]).ok);
        assert_eq!((on(&fake, "infra-pg"), on(&fake, "infra-redis")), before);
        assert!(!fake.containers.lock().unwrap().iter().any(|c| c["Labels"][HOLDER].is_string()), "nothing holds an address any more");
    }

    #[test]
    fn a_new_network_gives_fixed_addresses_that_docker_never_hands_out() {
        let fake = Fake::start(vec![], |_| None);
        assert!(deploy(&fake, "p-web", "1", json!({ "name": "p1" }), &[("single", json!(false))]).ok);
        let r = deploy(&fake, "infra-pg", "2", json!({ "name": "infra", "shared": true }), &[]);
        assert!(r.ok, "{r:?}");
        assert_eq!((fake.addresses("temuku-p-web-1"), on(&fake, "infra-pg")), (vec!["temuku-net-p1 128".into()], vec!["temuku-net-infra 2".into(), "temuku-net-p1 2".to_string()]));
        // A project that comes later, which the service joins while it runs.
        assert!(deploy(&fake, "q-db", "3", json!({ "name": "q1", "guests": ["infra-pg"] }), &[]).ok);
        assert_eq!(on(&fake, "infra-pg"), ["temuku-net-infra 2", "temuku-net-p1 2", "temuku-net-q1 2"]);
        assert_eq!(on(&fake, "q-db"), ["temuku-net-q1 3"]);

        // Somebody took one while the app was stopped: it starts with another one and says so.
        assert!(ask(&fake, "infra-pg", "4", Action::Stop).ok);
        other(&fake, "temuku-net-p1", "theirs", 2, "running");
        let r = ask(&fake, "infra-pg", "5", Action::Start);
        assert!(r.ok && r.warnings.len() == 1 && r.warnings[0].contains("on the network temuku-net-p1 changed from"), "{r:?}");
        assert_eq!(on(&fake, "infra-pg"), ["temuku-net-infra 2", "temuku-net-p1 129", "temuku-net-q1 2"]);
        assert_eq!(fake.on("temuku-infra-pg-live")["temuku-net-p1"], ["infra-pg"], "by the same name");
    }

    #[test]
    fn ranges_and_gaps() {
        let net = |subnet: &str, range: &str| serde_json::from_value::<Net>(json!({ "Name": "n", "Driver": "bridge", "Labels": { docker::MANAGED: "true" }, "IPAM": { "Config": [{ "Subnet": "fd00::/64" }, { "Subnet": subnet, "Gateway": "10.0.9.1", "IPRange": range }] } })).unwrap();
        let old = net("10.0.9.0/24", "");
        assert_eq!(old.below("10.0.9.5".parse().unwrap()).map(|a| a.octets()[3]).collect::<Vec<_>>(), [2, 3, 4], "not the gateway");
        assert!(old.reserved().is_none());
        let new: Vec<_> = net("10.0.9.0/24", "10.0.9.128/25").reserved().unwrap().collect();
        assert_eq!(net("10.0.9.0/24", "10.0.9.128/25").below("10.0.9.130".parse().unwrap()).count(), 2);
        assert_eq!(net("10.0.9.0/24", "10.0.9.128/25").below("10.0.9.7".parse().unwrap()).count(), 0, "a fixed one needs no holder");
        assert_eq!((new.len(), new[0], new[125]), (126, "10.0.9.2".parse().unwrap(), "10.0.9.127".parse().unwrap()));
        assert_eq!(net("172.20.0.0/16", "172.20.128.0/17").reserved().unwrap().last(), "172.20.127.255".parse().ok());
        assert!(serde_json::from_value::<Net>(json!({ "Name": "host", "Driver": "host", "IPAM": { "Config": null } })).unwrap().reserved().is_none());
    }
}
