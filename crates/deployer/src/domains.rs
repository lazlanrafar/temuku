//! Looks at the domains of the apps on its own: one that waits for its DNS record every minute, one that works every
//! 10 minutes. A domain that leads here by now gets its certificate without a new deploy.
use crate::{
    cert,
    cron::now,
    job::{lock, Deployer},
    route,
    state::{self, Folder, Version},
    web,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::Duration,
};
use temuku_proto::deploy::{check, DomainCheck, DomainState};

const WAITING_EVERY: i64 = 60;
const READY_EVERY: i64 = 600;
const TIMEOUT: Duration = Duration::from_secs(5);
/// Every one of them is a thread.
const AT_ONCE: usize = 8;

#[derive(Default)]
pub struct Domains {
    /// The last look at each domain, per app.
    known: Mutex<HashMap<String, Vec<DomainState>>>,
    /// Apps that were asked for now.
    asked: Mutex<HashSet<String>>,
    bell: Condvar,
}

impl Deployer {
    /// On a thread of its own, for as long as the deployer runs.
    pub fn watch_domains(self: &Arc<Self>) {
        let d = self.clone();
        let spawned = thread::Builder::new().name("domains".into()).spawn(move || loop {
            d.domains_tick(now());
            let asked = lock(&d.domains.asked);
            if asked.is_empty() {
                drop(d.domains.bell.wait_timeout(asked, Duration::from_secs(WAITING_EVERY as u64)));
            }
        });
        if let Err(e) = spawned {
            eprintln!("domains are only looked at during a deploy: {e}");
        }
    }

    /// Looks at the domains of `app` now, for "Check again" and after a deploy.
    pub fn check_domains(&self, app: &str) {
        lock(&self.domains.asked).insert(app.to_string());
        self.domains.bell.notify_one();
    }

    /// What the last look at the domains of `app` found.
    pub fn domain_states(&self, app: &str) -> Vec<DomainState> {
        lock(&self.domains.known).get(app).cloned().unwrap_or_default()
    }

    pub fn domains_tick(&self, now: i64) {
        let asked = std::mem::take(&mut *lock(&self.domains.asked));
        let mut changed = false;
        let apps = state::apps(&self.cfg.state);
        lock(&self.domains.known).retain(|app, _| apps.contains(app));
        for app in apps {
            let version = state::load(&self.cfg.state.join("apps").join(&app)).ok().and_then(|s| s.current);
            let Some(version) = version.filter(|v| !v.domains.is_empty()) else {
                changed |= lock(&self.domains.known).remove(&app).is_some();
                continue;
            };
            self.cover(&app, &version);
            let known = self.domain_states(&app);
            let due: Vec<&String> = version.domains.iter().filter(|d| asked.contains(&app) || due(known.iter().find(|k| k.domain == **d), now)).collect();
            let looked: Vec<DomainState> = due.chunks(AT_ONCE).flat_map(|some| self.look_at(some, &version.job, now)).collect();
            self.grant(&app, &version, &looked);
            // In the order of the app, with what was not due kept.
            let all: Vec<DomainState> = version
                .domains
                .iter()
                .filter_map(|d| looked.iter().chain(&known).find(|k| k.domain == *d).cloned())
                .collect();
            if all != known {
                changed = true;
                lock(&self.domains.known).insert(app, all);
            }
        }
        if changed {
            self.hub.wake();
        }
    }

    fn look_at(&self, domains: &[&String], job: &str, now: i64) -> Vec<DomainState> {
        let secured = !self.cfg.cert_resolver.is_empty() || !self.cfg.wildcard_resolver.is_empty();
        thread::scope(|s| {
            let asked: Vec<_> = domains.iter().map(|d| (d, thread::Builder::new().spawn_scoped(s, move || look(d, job, now, secured)))).collect();
            asked.into_iter().map(|(d, t)| t.ok().and_then(|t| t.join().ok()).unwrap_or_else(|| waiting(d, now))).collect()
        })
    }

    /// A route from before 1.3.0 gets a proof for every domain. Left for the next round while a job of the app runs.
    fn cover(&self, app: &str, version: &Version) {
        let Ok(Some(folder)) = Folder::try_lock(&self.cfg.state, app) else { return };
        match folder.load() {
            Ok(state) if state.current.as_ref().map(|c| &c.job) == Some(&version.job) && state.next.is_none() => {
                if let Err(e) = route::cover(&self.cfg, app, &version.domains, &version.job) {
                    eprintln!("{app}: the proof of its other domains cannot be added ({e})");
                }
            }
            _ => {}
        }
    }

    /// Writes down the domains that lead here by now, and lets their routes ask for a certificate. Left for the next round
    /// while a job of the app runs: that job writes the route itself.
    fn grant(&self, app: &str, version: &Version, looked: &[DomainState]) {
        let new: Vec<&String> = looked.iter().filter(|l| l.state != DomainCheck::Waiting && !l.domain.starts_with("*.")).map(|l| &l.domain).collect();
        if new.is_empty() {
            return;
        }
        let Ok(Some(folder)) = Folder::try_lock(&self.cfg.state, app) else { return };
        let Ok(mut state) = folder.load() else { return };
        if state.current.as_ref().map(|c| &c.job) != Some(&version.job) || state.next.is_some() {
            return;
        }
        let fresh: Vec<&String> = new.into_iter().filter(|d| !state.reached.contains(d)).collect();
        if fresh.is_empty() {
            return;
        }
        state.reached.extend(fresh.iter().map(|d| d.to_string()));
        if let Err(e) = folder.save(&state) {
            return eprintln!("{app}: the domains that lead here cannot be written down ({e})");
        }
        for domain in fresh {
            match route::grant(&self.cfg, app, domain) {
                Ok(()) => eprintln!("{app}: {domain} leads here now, its certificate is asked for"),
                Err(e) => eprintln!("{app}: the route of {domain} cannot ask for a certificate ({e})"),
            }
        }
    }
}

fn due(known: Option<&DomainState>, now: i64) -> bool {
    // A little early, so that a round that started late does not skip one.
    match known {
        None => true,
        Some(k) if k.state == DomainCheck::Ready => now - k.checked >= READY_EVERY - 5,
        Some(k) => now - k.checked >= WAITING_EVERY - 5,
    }
}

fn waiting(domain: &str, now: i64) -> DomainState {
    DomainState { domain: domain.to_string(), state: DomainCheck::Waiting, expires: None, checked: now }
}

/// Without a certificate resolver the deployer asks for none, so a domain that leads here is as ready as it gets.
fn look(domain: &str, job: &str, now: i64, secured: bool) -> DomainState {
    if !route::reaches_us(domain, job) {
        return waiting(domain, now);
    }
    let shown = secured.then(|| web::certificate(&route::proof_host(domain), TIMEOUT).ok().and_then(|der| cert::leaf(&der))).flatten();
    let (state, expires) = match shown {
        _ if !secured => (DomainCheck::Ready, None),
        Some(leaf) if !leaf.self_signed && leaf.expires > now => (DomainCheck::Ready, Some(leaf.expires)),
        _ => (DomainCheck::Issuing, None),
    };
    DomainState { domain: domain.to_string(), state, expires, checked: now }
}

/// The public addresses of this server, where the DNS records of its domains point. Read from the kernel's own tables,
/// because the deployer runs on the host. Behind NAT there is none, and the owner sets one in the hub.
pub fn addresses() -> Vec<String> {
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    public_addresses(&read("/proc/net/fib_trie"), &read("/proc/net/if_inet6"))
}

fn public_addresses(fib_trie: &str, if_inet6: &str) -> Vec<String> {
    let lines: Vec<&str> = fib_trie.lines().collect();
    // An address of this host is a `|-- a.b.c.d` line followed by `/32 host LOCAL`.
    let v4 = lines.windows(2).filter(|w| w[1].trim() == "/32 host LOCAL").filter_map(|w| w[0].trim().strip_prefix("|-- ")?.parse::<std::net::Ipv4Addr>().ok().map(std::net::IpAddr::V4));
    // `26064700470000000000000000001111 02 40 00 80 eth0`: the address in hex, then the interface, prefix, scope (00 is global).
    let v6 = if_inet6.lines().filter_map(|l| {
        let mut f = l.split_whitespace();
        let hex = f.next()?;
        (f.nth(2)? == "00" && hex.len() == 32).then(|| u128::from_str_radix(hex, 16).ok().map(|n| std::net::IpAddr::V6(n.into())))?
    });
    let mut seen = HashSet::new();
    v4.chain(v6).filter(|ip| check::public(ip) && seen.insert(*ip)).map(|ip| ip.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_public_addresses_come_from_the_kernel_tables_without_private_ones() {
        let fib_trie = "Main:\n  +-- 0.0.0.0/0 3 0 5\n     |-- 10.0.0.1\n        /32 host LOCAL\n     |-- 127.0.0.1\n        /32 host LOCAL\n     |-- 198.51.100.255\n        /32 link BROADCAST\n     |-- 93.184.216.34\n        /32 host LOCAL\nLocal:\n     |-- 93.184.216.34\n        /32 host LOCAL\n";
        let if_inet6 = "fe800000000000000000000000000001 02 40 20 80 eth0\n26064700470000000000000000001111 02 40 00 80 eth0\nfd000000000000000000000000000001 05 40 00 80 docker0\n00000000000000000000000000000001 01 80 10 80 lo\n";
        assert_eq!(public_addresses(fib_trie, if_inet6), ["93.184.216.34", "2606:4700:4700::1111"]);
        assert!(public_addresses("", "").is_empty());
        let two = "     |-- 93.184.216.34\n        /32 host LOCAL\n     |-- 93.184.216.35\n        /32 host LOCAL\n";
        assert_eq!(public_addresses(&format!("{two}{two}"), ""), ["93.184.216.34", "93.184.216.35"], "each once, though Main and Local both list them");
    }

    #[test]
    fn waiting_ones_come_every_minute_and_working_ones_every_ten() {
        let at = |state, checked| Some(DomainState { domain: "a.test".into(), state, expires: None, checked });
        assert!(due(None, 1000));
        assert!(!due(at(DomainCheck::Waiting, 950).as_ref(), 1000) && due(at(DomainCheck::Waiting, 940).as_ref(), 1000));
        assert!(due(at(DomainCheck::Issuing, 940).as_ref(), 1000));
        assert!(!due(at(DomainCheck::Ready, 500).as_ref(), 1000) && due(at(DomainCheck::Ready, 400).as_ref(), 1000));
    }
}
