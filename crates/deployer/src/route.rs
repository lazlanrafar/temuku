//! One file per app in the folder that Traefik watches. JSON is valid YAML, so a serializer writes it and no value
//! can break out of its place. Traefik also runs these files as Go templates: `check` lets no `{{` through.
use crate::{config::Config, docker::Listed, state::replace, web};
use serde_json::{json, Map, Value};
use std::{
    fs, io,
    path::PathBuf,
    thread::sleep,
    time::{Duration, Instant},
};
use temuku_proto::deploy::Spec;

/// Traefik reads a change at once, but waits 2 seconds between two of them.
pub const CONFIRM: Duration = Duration::from_secs(15);
/// For the proxy on this server. A lost answer is asked again, so it must not use up the time to confirm.
const PROBE: Duration = Duration::from_secs(2);
const OUTSIDE: Duration = Duration::from_secs(5);

fn file(cfg: &Config, name: &str) -> PathBuf {
    cfg.routes.join(format!("temuku-{name}.yml"))
}

/// Beside the watched folder, because any event inside it starts a reload.
fn tmp(cfg: &Config, name: &str) -> PathBuf {
    cfg.routes.parent().unwrap_or(&cfg.routes).join(format!(".temuku-{name}.tmp"))
}

/// The address used for the proof. A wildcard gets a name below it.
pub fn proof_host(domain: &str) -> String {
    domain.strip_prefix("*.").map_or(domain.into(), |d| format!("temuku.{d}"))
}

/// Versions that replace each other at once have a name each. One that has to stop first hands its name on, after the
/// check: a request that Traefik holds keeps asking for the name it started with.
pub fn container(app: &str, job: &str, single: bool) -> String {
    if single { format!("temuku-{app}-live") } else { format!("temuku-{app}-{job}") }
}

pub fn proof_path(job: &str) -> String {
    format!("/.well-known/temuku/{job}")
}

/// Closes `path` and what is below it. Traefik passes `%2F` on as it is, while many apps read it as a slash, and some
/// servers drop `;x` or read a backslash as a slash. So in a path with one of those, the last part is refused anywhere.
fn blocked(path: &str) -> String {
    // Traefik decodes %5C before it compares, but not %2F.
    const SEP: &str = r"(/|\\|%2f|%5c)";
    const END: &str = r"([/;\\]|%2f|%5c|$)";
    let parts: Vec<_> = path.split('/').filter(|p| !p.is_empty()).map(|p| p.replace('.', "\\.")).collect();
    let (all, last) = (parts.join(&format!("{SEP}+")), parts.last().cloned().unwrap_or_default());
    format!(r"PathRegexp(`(?i)^/{all}{END}`) || (PathRegexp(`(?i)(;|\\|%2f|%5c)`) && PathRegexp(`(?i)([/;\\]|%2f|%5c){last}{END}`))")
}

/// The server is a name on the network of the app, never an address: Docker hands addresses out again.
pub fn render(cfg: &Config, app: &str, job: &str, single: bool, port: u16, spec: &Spec, reached: &[String]) -> String {
    let (plain, main) = match &cfg.entrypoints[..] {
        [one] => (None, one),
        [http, https, ..] => (Some(http), https),
        [] => unreachable!("the settings name an entrypoint"),
    };
    let tls = plain.is_some() || cfg.proxy.iter().any(|p| p.tls);
    let mut routers = Map::new();
    let mut add = |name: String, rule: &str, on: &str, service: &str, priority: u32, middlewares: &[String], tls: Option<Value>| {
        let mut r = json!({ "rule": rule, "entryPoints": [on], "service": service });
        if priority > 0 {
            r["priority"] = priority.into();
        }
        if !middlewares.is_empty() {
            r["middlewares"] = json!(middlewares);
        }
        if let Some(t) = tls {
            r["tls"] = t;
        }
        routers.insert(format!("temuku-{app}-{name}"), r);
    };
    let service = format!("temuku-{app}");
    let (retry, https, compress, noindex) = (format!("{service}-retry"), format!("{service}-https"), format!("{service}-compress"), format!("{service}-noindex"));
    let [maintenance, limit, limit_proxied] = limits(app);
    // `limit` is the only one that differs: how the address of the visitor is found.
    let served = |limit: &String| -> Vec<String> {
        let all = [spec.maintenance.then_some(&maintenance), spec.rate_limit.map(|_| limit), spec.noindex.then_some(&noindex), Some(&compress), Some(&retry)];
        all.into_iter().flatten().cloned().collect()
    };
    let (mut exact, mut wild) = (vec![], vec![]);
    for (i, domain) in spec.domains.iter().enumerate() {
        // A wildcard comes last: its longer rule would else win over the exact name of another app.
        let (rule, priority, cert) = match domain.strip_prefix("*.") {
            Some(d) => (
                format!("HostRegexp(`^[a-z0-9-]+\\.{}$`)", d.replace('.', "\\.")),
                5,
                json!({ "certResolver": cfg.wildcard_resolver, "domains": [{ "main": domain }] }),
            ),
            None if !cfg.cert_resolver.is_empty() && reached.contains(domain) => (format!("Host(`{domain}`)"), 0, json!({ "certResolver": cfg.cert_resolver })),
            None => (format!("Host(`{domain}`)"), 0, json!({})),
        };
        add(format!("{i}"), &rule, main, &service, priority, &served(&limit), tls.then_some(cert));
        if spec.rate_limit.is_some() {
            // Traefik drops this header from everybody but the proxies it trusts, before it looks for a route. Such a proxy
            // adds the address it saw at the end. Counting by the header alone would put all direct visitors, who have none,
            // together, and counting by connection all visitors of a proxy.
            let rule = format!("{rule} && HeaderRegexp(`X-Forwarded-For`, `.`)");
            add(format!("{i}-proxied"), &rule, main, &service, if priority == 0 { 0 } else { priority + 1 }, &served(&limit_proxied), tls.then(|| json!({})));
        }
        if let Some(plain) = plain {
            add(format!("{i}-http"), &rule, plain, "noop@internal", priority, std::slice::from_ref(&https), None);
        }
        if priority == 0 { exact.push(rule) } else { wild.push(rule) }
    }
    let paths = spec.blocked_paths.iter().map(|p| blocked(p)).collect::<Vec<_>>().join(" || ");
    // Just above the routes of the wildcard, so that it closes nothing on a name that another app has.
    for (name, hosts, priority) in [("blocked", exact, 100_000), ("blocked-wild", wild, 7)] {
        if !paths.is_empty() && !hosts.is_empty() {
            add(name.into(), &format!("({}) && ({paths})", hosts.join(" || ")), main, "noop@internal", priority, &[], tls.then(|| json!({})));
        }
    }
    let proof = proof_rule(&spec.domains, job);
    add("proof".into(), &proof, main, "noop@internal", 1_000_000, &[], tls.then(|| json!({})));
    if let Some(plain) = plain {
        add("proof-http".into(), &proof, plain, "noop@internal", 1_000_000, &[], None);
    }
    // An app that stops before its next version starts: hold the requests in the meantime.
    let retry_for = if single { json!({ "attempts": 30, "initialInterval": "500ms" }) } else { json!({ "attempts": 3, "initialInterval": "100ms" }) };
    // A stream of server-sent events must reach the browser at once, never wait in a compressed buffer.
    let mut middlewares = json!({ &retry: { "retry": retry_for }, &compress: { "compress": { "excludedContentTypes": ["text/event-stream"] } } });
    if spec.maintenance {
        // Nobody comes from this address, so everybody gets the 503.
        middlewares[&maintenance] = json!({ "ipAllowList": { "sourceRange": ["0.0.0.0/32"], "rejectStatusCode": 503 } });
    }
    if let Some(r) = spec.rate_limit {
        // One visitor can use every address of an IPv6 /64.
        middlewares[&limit] = json!({ "rateLimit": { "average": r.average, "burst": r.burst, "sourceCriterion": { "ipStrategy": { "ipv6Subnet": 64 } } } });
        middlewares[&limit_proxied] = json!({ "rateLimit": { "average": r.average, "burst": r.burst, "sourceCriterion": { "ipStrategy": { "depth": 1, "ipv6Subnet": 64 } } } });
    }
    if spec.noindex {
        middlewares[&noindex] = json!({ "headers": { "customResponseHeaders": { "X-Robots-Tag": "noindex, nofollow, noarchive" } } });
    }
    if plain.is_some() {
        middlewares[&https] = json!({ "redirectScheme": { "scheme": "https", "permanent": true } });
    }
    let servers = json!([{ "url": format!("http://{}:{port}", container(app, job, single)) }]);
    let mut all = json!({ "http": { "routers": routers, "middlewares": middlewares, "services": { &service: { "loadBalancer": { "servers": servers } } } } });
    if single {
        // A request on a connection that was open before is not tried again when the app stops. So keep none open.
        all["http"]["serversTransports"] = json!({ &service: { "maxIdleConnsPerHost": -1 } });
        all["http"]["services"][&service]["loadBalancer"]["serversTransport"] = json!(service);
    }
    format!("{all:#}\n")
}

/// The middlewares of what can change while the container stays.
fn limits(app: &str) -> [String; 3] {
    ["maintenance", "limit", "limit-proxied"].map(|m| format!("temuku-{app}-{m}"))
}

/// Puts `new` in place of the route of the same container when its limits are others, and returns whether they are. The
/// proof of `job`, which the old route does not have, says when Traefik uses it. Until then, or with an error, the old one stays.
pub fn change_limits(cfg: &Config, app: &str, job: &str, domains: &[String], new: &str) -> Result<bool, String> {
    let before = read(cfg, app).map_err(|e| format!("The route file cannot be read ({e})."))?;
    let parsed = |text: &str| serde_json::from_str::<Value>(text).unwrap_or_default();
    let (old, mut new) = (parsed(before.as_deref().unwrap_or_default()), parsed(new));
    if limits(app).iter().all(|m| old["http"]["middlewares"][m] == new["http"]["middlewares"][m]) {
        return Ok(false);
    }
    for name in ["proof", "proof-http"].map(|p| format!("temuku-{app}-{p}")) {
        let mut proof = new["http"]["routers"][&name].clone();
        if proof.is_object() {
            proof["rule"] = json!(proof_rule(domains, job));
            new["http"]["routers"][format!("{name}-changed")] = proof;
        }
    }
    let put = |text: Option<&str>| write(cfg, app, text).map_err(|e| format!("The route file cannot be written ({e})."));
    put(Some(&format!("{new:#}\n")))?;
    if !confirm(cfg, &domains[0], job, CONFIRM) {
        put(before.as_deref())?;
        return Err(format!("Traefik did not take the new route. {}", suspects(cfg)));
    }
    Ok(true)
}

pub fn read(cfg: &Config, app: &str) -> io::Result<Option<String>> {
    match fs::read_to_string(file(cfg, app)) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Traefik ignores a configuration that became empty, so the last route would stay for ever.
pub fn base(cfg: &Config) -> io::Result<()> {
    let base = cfg.routes.join("temuku.yml");
    let keep = "{ \"http\": { \"middlewares\": { \"temuku-base\": { \"retry\": { \"attempts\": 1 } } } } }\n";
    if fs::read(&base).ok().as_deref() != Some(keep.as_bytes()) {
        replace(&base, &cfg.routes.parent().unwrap_or(&cfg.routes).join(".temuku.tmp"), keep.as_bytes(), 0o644)?;
    }
    Ok(())
}

/// None takes the route away. What is there already needs no write, which could fail.
pub fn write(cfg: &Config, app: &str, content: Option<&str>) -> io::Result<()> {
    if read(cfg, app).is_ok_and(|now| now.as_deref() == content) {
        return Ok(());
    }
    base(cfg)?;
    match content {
        Some(text) => replace(&file(cfg, app), &tmp(cfg, app), text.as_bytes(), 0o644),
        None => match fs::remove_file(file(cfg, app)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

/// Does each entrypoint use the route of this job? A closed path answers like a proof, but for every job: also for
/// number 0, which never exists.
fn proofs<'a>(cfg: &'a Config, domain: &'a str, job: &'a str) -> impl Iterator<Item = Result<bool, String>> + 'a {
    cfg.proxy.iter().map(move |p| {
        let ask = |job| web::get(&p.address, p.tls, &proof_host(domain), &proof_path(job), PROBE);
        // No job is named 0: a hub numbered from 1 and a CUID2 starts with a letter.
        Ok(ask(job)? == 418 && ask("0") != Ok(418))
    })
}

/// True when every entrypoint answers the proof of this job, so the file that holds it is the one in use.
pub fn confirmed(cfg: &Config, domain: &str, job: &str) -> bool {
    proofs(cfg, domain, job).all(|seen| seen == Ok(true))
}

pub fn confirm(cfg: &Config, domain: &str, job: &str, wait: Duration) -> bool {
    let until = Instant::now() + wait;
    loop {
        if confirmed(cfg, domain, job) {
            return true;
        }
        if Instant::now() > until {
            return false;
        }
        sleep(Duration::from_millis(100));
    }
}

/// True when no entrypoint uses the route of this job. False also means "cannot tell".
pub fn gone(cfg: &Config, domain: &str, job: &str) -> bool {
    proofs(cfg, domain, job).all(|seen| seen.map_or_else(|e| e == web::CLOSED, |seen| !seen))
}

/// Does the name lead here from outside? Only then may Traefik ask for a certificate: every failed try counts
/// against the limit of Let's Encrypt. Works behind a proxy like Cloudflare too, where the address would differ.
pub fn reaches_us(domain: &str, job: &str) -> bool {
    let host = proof_host(domain);
    [(80, false), (443, true)].iter().any(|(port, tls)| web::get(&format!("{host}:{port}"), *tls, &host, &proof_path(job), OUTSIDE) == Ok(418))
}

/// Every domain answers the proof, so that each one can be seen to lead here, not only the first.
fn proof_rule(domains: &[String], job: &str) -> String {
    let hosts: Vec<String> = domains.iter().map(|d| format!("Host(`{}`)", proof_host(d))).collect();
    format!("({}) && Path(`{}`)", hosts.join(" || "), proof_path(job))
}

/// Makes the proof of a route that a deployer before 1.3.0 wrote, which only the first domain answered, cover every
/// domain, so that the others can be seen to lead here without a deploy. Changes nothing when it already does.
pub fn cover(cfg: &Config, app: &str, domains: &[String], job: &str) -> io::Result<()> {
    let Some(text) = read(cfg, app)? else { return Ok(()) };
    let mut all: Value = serde_json::from_str(&text)?;
    let (rule, path) = (proof_rule(domains, job), format!("Path(`{}`)", proof_path(job)));
    let mut changed = false;
    for router in all["http"]["routers"].as_object_mut().into_iter().flat_map(|r| r.values_mut()) {
        let proof = router["service"] == "noop@internal" && router["rule"].as_str().is_some_and(|r| r.ends_with(&path));
        if proof && router["rule"] != rule.as_str() {
            router["rule"] = json!(rule);
            changed = true;
        }
    }
    if changed { write(cfg, app, Some(&format!("{all:#}\n"))) } else { Ok(()) }
}

/// Lets the route of `domain` ask for its certificate, once the domain was seen to lead here after the deploy.
/// Changes nothing when the route is not there or already asks.
pub fn grant(cfg: &Config, app: &str, domain: &str) -> io::Result<()> {
    let Some(text) = read(cfg, app)? else { return Ok(()) };
    let mut all: Value = serde_json::from_str(&text)?;
    let rule = format!("Host(`{domain}`)");
    let mut changed = false;
    for router in all["http"]["routers"].as_object_mut().into_iter().flat_map(|r| r.values_mut()) {
        if router["rule"] == rule.as_str() && router["tls"] == json!({}) && !cfg.cert_resolver.is_empty() {
            router["tls"] = json!({ "certResolver": cfg.cert_resolver });
            changed = true;
        }
    }
    if changed { write(cfg, app, Some(&format!("{all:#}\n"))) } else { Ok(()) }
}

/// Who serves one of these domains already, in words.
pub fn taken(cfg: &Config, app: &str, domains: &[String], containers: &[Listed]) -> io::Result<Option<String>> {
    // Host(`a.test`) or Host("a.test"), where a file can have a backslash before each quote.
    let named = |text: &str| {
        let text = text.to_ascii_lowercase().replace('\\', "");
        let quoted: Vec<_> = text.split("host(").skip(1).filter_map(|t| t.split(')').next()).flat_map(|t| t.split(',')).map(|h| h.trim().trim_matches('"')).collect();
        domains.iter().find(|d| text.contains(&format!("`{d}`")) || quoted.contains(&d.as_str())).cloned()
    };
    for c in containers.iter().filter(|c| c.state == "running" && c.label("traefik.enable") != Some("false")) {
        let rules = c.labels.iter().flatten().filter(|(k, _)| k.starts_with("traefik.") && k.ends_with(".rule"));
        if let Some(d) = rules.filter_map(|(_, rule)| named(rule)).next() {
            return Ok(Some(format!("{d} is already served by the container {}", c.name())));
        }
    }
    for path in foreign(cfg)?.into_iter().filter(|p| *p != file(cfg, app)) {
        if let Some(d) = fs::read_to_string(&path).ok().and_then(|t| named(&t)) {
            return Ok(Some(format!("{d} is already served by {}", path.display())));
        }
    }
    Ok(None)
}

/// Every route file in the folder, newest first.
fn foreign(cfg: &Config) -> io::Result<Vec<PathBuf>> {
    let mut files: Vec<_> = fs::read_dir(&cfg.routes)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "yml" || x == "yaml" || x == "toml"))
        .map(|p| (fs::metadata(&p).and_then(|m| m.modified()).ok(), p))
        .collect();
    files.sort_by(|a, b| b.cmp(a));
    Ok(files.into_iter().map(|(_, p)| p).collect())
}

/// Traefik takes no change at all while one file in the folder is broken. It does not tell us which one.
pub fn suspects(cfg: &Config) -> String {
    let ours = |p: &PathBuf| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("temuku"));
    let names: Vec<_> = foreign(cfg).unwrap_or_default().into_iter().filter(|p| !ours(p)).take(3).map(|p| p.display().to_string()).collect();
    if names.is_empty() {
        return "Look at the log of Traefik.".into();
    }
    format!("One broken file in its folder blocks every change. Changed last: {}. The log of Traefik names the broken one.", names.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::config;

    pub fn spec(domains: &[&str]) -> Spec {
        serde_json::from_value(json!({
            "image": "ghcr.io/acme/shop", "tag": "v1", "digest": null, "port": 80, "domains": domains, "blocked_paths": ["/internal/"], "env": {}, "files": [],
            "volumes": [], "health_path": null, "health_secs": 60, "single": false, "drain_secs": 10, "stop_secs": 30, "memory_mb": null, "milli_cpus": null,
        }))
        .unwrap()
    }

    #[test]
    fn one_server_by_name_and_certificates_only_when_reached() {
        let cfg = config(&[("TEMUKU_CERT_RESOLVER", "le"), ("TEMUKU_WILDCARD_RESOLVER", "dns")]).unwrap();
        let text = render(&cfg, "shop", "12", false, 80, &spec(&["a.test", "b.test", "*.c.test"]), &["b.test".into()]);
        assert!(!text.contains("{{"));
        let v: Value = serde_json::from_str(&text).unwrap();
        let r = &v["http"]["routers"];
        assert_eq!(v["http"]["services"]["temuku-shop"]["loadBalancer"]["servers"], json!([{ "url": "http://temuku-shop-12:80" }]));
        assert_eq!((&r["temuku-shop-0"]["tls"], &r["temuku-shop-1"]["tls"]), (&json!({}), &json!({ "certResolver": "le" })));
        assert_eq!(r["temuku-shop-2"]["rule"], "HostRegexp(`^[a-z0-9-]+\\.c\\.test$`)");
        assert_eq!(r["temuku-shop-2"]["tls"]["certResolver"], "dns");
        assert_eq!(r["temuku-shop-0-http"]["entryPoints"], json!(["http"]));
        assert_eq!(r["temuku-shop-proof"]["rule"], "(Host(`a.test`) || Host(`b.test`) || Host(`temuku.c.test`)) && Path(`/.well-known/temuku/12`)");
        let rule = |name: &str| r[name]["rule"].as_str().unwrap().to_string();
        assert!(rule("temuku-shop-blocked").starts_with("(Host(`a.test`) || Host(`b.test`)) && (PathRegexp(`(?i)^/internal("));
        assert!(rule("temuku-shop-blocked-wild").starts_with("(HostRegexp(") && !rule("temuku-shop-blocked-wild").contains("a.test"));
        assert_eq!((&r["temuku-shop-2"]["priority"], &r["temuku-shop-blocked-wild"]["priority"]), (&json!(5), &json!(7)));
        assert!(blocked("/v1.0/in").starts_with(r"PathRegexp(`(?i)^/v1\.0(/|\\|%2f|%5c)+in([/;\\]|"));

        let one = config(&[("TEMUKU_ENTRYPOINTS", "web"), ("TEMUKU_PROXY", "http://127.0.0.1:80")]).unwrap();
        let v: Value = serde_json::from_str(&render(&one, "shop", "1", true, 80, &spec(&["a.test"]), &[])).unwrap();
        assert_eq!(v["http"]["services"]["temuku-shop"]["loadBalancer"]["servers"][0]["url"], "http://temuku-shop-live:80");
        assert!(v["http"]["routers"]["temuku-shop-0"]["tls"].is_null() && v["http"]["routers"]["temuku-shop-0-http"].is_null());
    }

    #[test]
    fn compressed_except_events_and_hidden_from_search_only_when_asked() {
        let cfg = config(&[]).unwrap();
        let mut spec = spec(&["a.test", "*.c.test"]);
        let v: Value = serde_json::from_str(&render(&cfg, "shop", "1", false, 80, &spec, &[])).unwrap();
        let (r, m) = (&v["http"]["routers"], &v["http"]["middlewares"]);
        for app in ["temuku-shop-0", "temuku-shop-1"] {
            assert_eq!(r[app]["middlewares"], json!(["temuku-shop-compress", "temuku-shop-retry"]), "{app}");
        }
        assert_eq!(m["temuku-shop-compress"], json!({ "compress": { "excludedContentTypes": ["text/event-stream"] } }));
        assert_eq!(r["temuku-shop-0-http"]["middlewares"], json!(["temuku-shop-https"]));
        assert!(m["temuku-shop-noindex"].is_null() && r["temuku-shop-proof"]["middlewares"].is_null() && r["temuku-shop-blocked"]["middlewares"].is_null());

        spec.noindex = true;
        let v: Value = serde_json::from_str(&render(&cfg, "shop", "1", false, 80, &spec, &[])).unwrap();
        let (r, m) = (&v["http"]["routers"], &v["http"]["middlewares"]);
        for app in ["temuku-shop-0", "temuku-shop-1"] {
            assert_eq!(r[app]["middlewares"], json!(["temuku-shop-noindex", "temuku-shop-compress", "temuku-shop-retry"]), "{app}");
        }
        assert_eq!(m["temuku-shop-noindex"]["headers"]["customResponseHeaders"], json!({ "X-Robots-Tag": "noindex, nofollow, noarchive" }));
        assert_eq!(r["temuku-shop-0-http"]["middlewares"], json!(["temuku-shop-https"]));
    }

    #[test]
    fn maintenance_and_the_rate_limit_stand_before_the_app_and_never_before_the_proof() {
        let cfg = config(&[]).unwrap();
        let mut spec = spec(&["a.test", "*.c.test"]);
        let routes = |spec: &Spec| serde_json::from_str::<Value>(&render(&cfg, "shop", "1", false, 80, spec, &[])).unwrap()["http"].clone();
        let without = routes(&spec);
        assert!(without["routers"]["temuku-shop-0-proxied"].is_null() && limits("shop").iter().all(|m| without["middlewares"][m].is_null()));

        spec.maintenance = true;
        spec.rate_limit = Some(temuku_proto::deploy::RateLimit { average: 5, burst: 10 });
        let v = routes(&spec);
        let (r, m) = (&v["routers"], &v["middlewares"]);
        assert_eq!(m["temuku-shop-maintenance"]["ipAllowList"], json!({ "sourceRange": ["0.0.0.0/32"], "rejectStatusCode": 503 }));
        let limit = |by: Value| json!({ "average": 5, "burst": 10, "sourceCriterion": { "ipStrategy": by } });
        assert_eq!(m["temuku-shop-limit"]["rateLimit"], limit(json!({ "ipv6Subnet": 64 })), "by connection");
        assert_eq!(m["temuku-shop-limit-proxied"]["rateLimit"], limit(json!({ "depth": 1, "ipv6Subnet": 64 })), "by what the proxy saw");
        for (router, limit) in [("temuku-shop-0", "limit"), ("temuku-shop-0-proxied", "limit-proxied"), ("temuku-shop-1", "limit"), ("temuku-shop-1-proxied", "limit-proxied")] {
            assert_eq!(r[router]["middlewares"], json!(["temuku-shop-maintenance", format!("temuku-shop-{limit}"), "temuku-shop-compress", "temuku-shop-retry"]), "{router}");
        }
        assert_eq!(r["temuku-shop-0-proxied"]["rule"], "Host(`a.test`) && HeaderRegexp(`X-Forwarded-For`, `.`)");
        // The longer rule wins over the exact name, and the number over the wildcard, below its closed paths.
        let priority = |name: &str| r[name]["priority"].clone();
        assert_eq!((priority("temuku-shop-0-proxied"), priority("temuku-shop-1"), priority("temuku-shop-1-proxied"), priority("temuku-shop-blocked-wild")), (Value::Null, json!(5), json!(6), json!(7)));
        for other in ["temuku-shop-proof", "temuku-shop-proof-http", "temuku-shop-blocked"] {
            assert!(r[other].is_object() && r[other]["middlewares"].is_null(), "{other}");
        }
    }

    #[test]
    fn a_domain_that_leads_here_later_gets_its_certificate_without_a_deploy() {
        let root = std::env::temp_dir().join(format!("temuku-grant-{}", std::process::id()));
        fs::create_dir_all(root.join("dynamic")).unwrap();
        let cfg = config(&[("TEMUKU_ROUTES", root.join("dynamic").to_str().unwrap()), ("TEMUKU_CERT_RESOLVER", "le")]).unwrap();
        grant(&cfg, "shop", "a.test").unwrap();
        assert!(read(&cfg, "shop").unwrap().is_none(), "no route, nothing to change");
        let before = render(&cfg, "shop", "12", false, 80, &spec(&["a.test", "b.test"]), &[]);
        write(&cfg, "shop", Some(&before)).unwrap();
        grant(&cfg, "shop", "b.test").unwrap();
        let after = read(&cfg, "shop").unwrap().unwrap();
        assert_eq!(after, render(&cfg, "shop", "12", false, 80, &spec(&["a.test", "b.test"]), &["b.test".into()]), "as a deploy would write it");
        grant(&cfg, "shop", "b.test").unwrap();
        assert_eq!(read(&cfg, "shop").unwrap().unwrap(), after);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_route_of_an_older_deployer_gets_a_proof_for_every_domain() {
        let root = std::env::temp_dir().join(format!("temuku-cover-{}", std::process::id()));
        fs::create_dir_all(root.join("dynamic")).unwrap();
        let cfg = config(&[("TEMUKU_ROUTES", root.join("dynamic").to_str().unwrap()), ("TEMUKU_CERT_RESOLVER", "le")]).unwrap();
        let domains = ["a.test".to_string(), "b.test".to_string()];
        let now = render(&cfg, "shop", "12", false, 80, &spec(&["a.test", "b.test"]), &[]);
        // What a deployer before 1.3.0 wrote: the proof answered only the first domain.
        let old = now.replace("(Host(`a.test`) || Host(`b.test`)) && Path", "Host(`a.test`) && Path");
        assert_ne!(old, now);
        write(&cfg, "shop", Some(&old)).unwrap();
        cover(&cfg, "shop", &domains, "12").unwrap();
        assert_eq!(read(&cfg, "shop").unwrap().unwrap(), now, "as a deploy would write it");
        cover(&cfg, "shop", &domains, "12").unwrap();
        assert_eq!(read(&cfg, "shop").unwrap().unwrap(), now);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn files_replace_each_other_and_domains_have_one_owner() {
        let root = std::env::temp_dir().join(format!("temuku-routes-{}", std::process::id()));
        fs::create_dir_all(root.join("dynamic")).unwrap();
        let cfg = config(&[("TEMUKU_ROUTES", root.join("dynamic").to_str().unwrap())]).unwrap();
        write(&cfg, "shop", Some("one")).unwrap();
        write(&cfg, "shop", Some("two")).unwrap();
        assert_eq!(read(&cfg, "shop").unwrap().as_deref(), Some("two"));
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1, "nothing is left beside the folder");
        write(&cfg, "shop", None).unwrap();
        write(&cfg, "shop", None).unwrap();
        assert!(read(&cfg, "shop").unwrap().is_none() && root.join("dynamic/temuku.yml").exists());

        fs::write(root.join("dynamic/other.yaml"), "rule: Host(`A.test`)").unwrap();
        write(&cfg, "shop", Some("Host(`b.test`)")).unwrap();
        let listed: Vec<Listed> = serde_json::from_value(json!([
            { "Id": "x", "Names": ["/web-1"], "Labels": { "traefik.http.routers.x.rule": "Host(`c.test`) && PathPrefix(`/`)" }, "State": "running", "Status": "Up" },
            { "Id": "x", "Names": ["/web-3"], "Labels": { "traefik.http.routers.x.rule": "Host(\"e.test\", \"f.test\")" }, "State": "running", "Status": "Up" },
            { "Id": "x", "Names": ["/web-2"], "Labels": { "traefik.http.routers.x.rule": "Host(`d.test`)" }, "State": "exited", "Status": "Exited" },
        ]))
        .unwrap();
        let taken = |app: &str, d: &str| taken(&cfg, app, &[d.into()], &listed).unwrap();
        assert!(taken("shop", "a.test").unwrap().contains("other.yaml"));
        assert!(taken("blog", "b.test").unwrap().contains("temuku-shop.yml"));
        assert!(taken("shop", "c.test").unwrap().contains("web-1"));
        assert!(taken("shop", "e.test").unwrap().contains("web-3") && taken("shop", "f.test").is_some());
        fs::write(root.join("dynamic/quoted.yaml"), r#"{ "rule": "Host(\"g.test\")", "other": "h.test" }"#).unwrap();
        assert!(taken("shop", "g.test").unwrap().contains("quoted.yaml"));
        for free in ["b.test", "h.test", "d.test", "x.a.test", "test"] {
            assert_eq!(taken("shop", free), None, "{free}");
        }
        assert!(suspects(&cfg).contains("other.yaml") && !suspects(&cfg).contains("temuku-shop"));
        fs::remove_dir_all(root).unwrap();
    }

    /// An old version could close `/.well-known`, which answers like the proof of every job.
    #[test]
    fn a_closed_path_is_no_proof() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let cfg = config(&[("TEMUKU_PROXY", &proxy)]).unwrap();
        let closed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let c = closed.clone();
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let head: Vec<_> = io::BufRead::lines(io::BufReader::new(&s)).map_while(Result::ok).take_while(|l| !l.is_empty()).collect();
                let proof = head[0].starts_with("GET /.well-known/temuku/7 ");
                let code = if proof || c.load(std::sync::atomic::Ordering::SeqCst) { 418 } else { 404 };
                let _ = io::Write::write_all(&mut s, format!("HTTP/1.1 {code} X\r\n\r\n").as_bytes());
            }
        });
        assert!(!confirmed(&cfg, "a.test", "7") && gone(&cfg, "a.test", "7"), "the old version closes the path");
        closed.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(confirmed(&cfg, "a.test", "7") && !gone(&cfg, "a.test", "7"), "the new version serves");
        assert!(!confirmed(&cfg, "a.test", "8") && gone(&cfg, "a.test", "8"), "another one serves");
    }
}
