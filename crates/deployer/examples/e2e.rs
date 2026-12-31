//! The end-to-end test of the deployer. Never run it by hand: `scripts/test-deployer.sh` starts it in a Docker of its own.
//! This program is the hub, the visitors and, with `app` as argument, the app inside the test images.
#![allow(clippy::unwrap_used)]
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    env, fs,
    io::{Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    os::fd::AsRawFd,
    process::{exit, Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering::SeqCst},
        Arc, Mutex,
    },
    thread::{self, sleep},
    time::{Duration, Instant},
};
use temuku_proto::deploy::{AppStatus, CronOutcome, CronRun, Docker, DomainCheck, FromDeployer, Job, JobResult, LogLine, LoginState, Traffic, Unused};
use tungstenite::{accept, Error, Message};

#[path = "../src/web.rs"]
#[allow(dead_code)]
mod web;

const ROUTES: &str = "/data/coolify/proxy/dynamic";
const REPO: &str = "localhost:5000/acme/shop";
/// The same registry, but slow: 10 MB a second.
const SLOW: &str = "localhost:5001/acme/shop";

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

// ---- the app in the images

static LISTENER: AtomicI32 = AtomicI32::new(-1);
static BUSY: AtomicI32 = AtomicI32::new(0);

/// Like a good server: takes no new connection, then finishes the open requests.
extern "C" fn quit(_: libc::c_int) {
    unsafe {
        libc::shutdown(LISTENER.load(SeqCst), libc::SHUT_RDWR);
        for _ in 0..200 {
            libc::usleep(10_000);
            if BUSY.load(SeqCst) == 0 {
                break;
            }
        }
        libc::_exit(0)
    }
}

fn app() -> ! {
    let var = |k: &str| env::var(k).unwrap_or_default();
    let mode = var("MODE");
    if mode != "stubborn" {
        unsafe { libc::signal(libc::SIGTERM, quit as *const () as usize) };
    }
    match mode.as_str() {
        "worker" => loop {
            println!("working");
            sleep(Duration::from_secs(1));
        },
        "crash" => exit(3),
        "chatty" => drop(thread::spawn(|| loop {
            println!("{}", "x".repeat(200));
            sleep(Duration::from_micros(200));
        })),
        "slow" => sleep(Duration::from_secs(6)),
        // Numbered lines, so that a gap or a double in the stored log can be seen, and one that Docker cuts into pieces.
        "counts" => drop(thread::spawn(|| {
            let var = |k: &str| env::var(k).unwrap_or_default();
            println!("long {} {}", var("RUN"), "x".repeat(40_000));
            for n in 1..=u64::MAX {
                println!("{} {n} {}", var("RUN"), var("SECRET"));
                sleep(ms(5));
            }
        })),
        _ => {}
    }
    let status: u16 = var("STATUS").parse().unwrap_or(200);
    let listener = TcpListener::bind("0.0.0.0:8080").unwrap();
    LISTENER.store(listener.as_raw_fd(), SeqCst);
    println!("listening");
    loop {
        let Ok((mut s, _)) = listener.accept() else {
            sleep(ms(100));
            continue;
        };
        BUSY.fetch_add(1, SeqCst);
        let never = mode == "never";
        thread::spawn(move || {
            let mut head = vec![];
            let mut b = [0; 2048];
            // A connection counts as busy until its first request is answered.
            let mut busy = true;
            while let Ok(n @ 1..) = s.read(&mut b) {
                if !std::mem::replace(&mut busy, true) {
                    BUSY.fetch_add(1, SeqCst);
                }
                head.extend_from_slice(&b[..n]);
                if !head.ends_with(b"\r\n\r\n") {
                    continue;
                }
                let health = head.starts_with(b"GET /health ");
                let file = head.starts_with(b"GET /file ");
                let code = match () {
                    _ if never => 500,
                    _ if file => if fs::read_to_string("/run/key").is_ok_and(|t| t == "s3cret-file") { 299 } else { 500 },
                    _ => status,
                };
                head.clear();
                if !health {
                    sleep(ms(20));
                }
                // No body: some versions answer 204, which must not have one.
                let sent = write!(s, "HTTP/1.1 {code} X\r\nContent-Length: 0\r\n\r\n");
                BUSY.fetch_sub(1, SeqCst);
                busy = false;
                if sent.is_err() {
                    break;
                }
            }
            if busy {
                BUSY.fetch_sub(1, SeqCst);
            }
        });
    }
}

// ---- the hub

#[derive(Clone, Default)]
struct Hub {
    out: Arc<Mutex<VecDeque<String>>>,
    seen: Arc<Mutex<Vec<(Instant, FromDeployer)>>>,
    /// Closes the connection and takes no new one.
    away: Arc<AtomicBool>,
}

impl Hub {
    fn start() -> Self {
        let hub = Self::default();
        let h = hub.clone();
        thread::spawn(move || {
            let listener = TcpListener::bind("127.0.0.1:8090").unwrap();
            for s in listener.incoming().flatten() {
                if h.away.load(SeqCst) {
                    continue;
                }
                let Ok(mut ws) = accept(s.try_clone().unwrap()) else { continue };
                s.set_read_timeout(Some(ms(10))).unwrap();
                let mut pinged = Instant::now();
                while !h.away.load(SeqCst) {
                    while let Some(text) = h.out.lock().unwrap().pop_front() {
                        let _ = ws.send(Message::text(text));
                    }
                    if pinged.elapsed() > Duration::from_secs(20) {
                        pinged = Instant::now();
                        let _ = ws.send(Message::Ping(vec![].into()));
                    }
                    match ws.read() {
                        Ok(Message::Text(t)) => h.seen.lock().unwrap().push((Instant::now(), serde_json::from_str(&t).expect(&t))),
                        Ok(_) => {}
                        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => break,
                    }
                }
            }
        });
        hub
    }

    fn send(&self, v: Value) {
        self.out.lock().unwrap().push_back(v.to_string());
    }

    fn mark(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// The first message after `from` that fits.
    fn wait<T>(&self, what: &str, from: usize, secs: u64, f: impl Fn(&FromDeployer) -> Option<T>) -> (Instant, T) {
        let until = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < until {
            if let Some(found) = self.seen.lock().unwrap()[from..].iter().find_map(|(at, m)| f(m).map(|x| (*at, x))) {
                return found;
            }
            sleep(ms(5));
        }
        panic!("waited {secs} s for {what}; seen: {:#?}", &self.seen.lock().unwrap()[from..]);
    }

    fn result(&self, from: usize, job: &Job, secs: u64) -> JobResult {
        let of = |r: &JobResult| (r.job == *job).then(|| r.clone());
        self.wait(&format!("job {job}"), from, secs, |m| match m {
            FromDeployer::Done(r) => of(r),
            FromDeployer::Hello { results, .. } => results.iter().find_map(of),
            _ => None,
        })
        .1
    }
}

fn step_name(m: &FromDeployer) -> Option<(Job, String)> {
    let FromDeployer::Step { job, step } = m else { return None };
    Some((job.clone(), serde_json::to_value(step).unwrap().as_str().unwrap().to_string()))
}

// ---- helpers

fn sh(command: &str) -> String {
    let out = Command::new("sh").args(["-c", command]).output().unwrap();
    assert!(out.status.success(), "{command}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < end, "waited {secs} s: {what}");
        sleep(ms(100));
    }
}

fn status(host: &str) -> Result<u16, String> {
    web::get("127.0.0.1:443", true, host, "/", Duration::from_secs(40))
}

fn deployer() -> Child {
    let log = fs::OpenOptions::new().create(true).append(true).open("/tmp/deployer.log").unwrap();
    Command::new("/t/temuku-deployer")
        .envs([
            ("TEMUKU_HUB", "http://127.0.0.1:8090"),
            ("TEMUKU_TOKEN", "tmr_test"),
            ("TEMUKU_IMAGES", "localhost:5000/acme/*,localhost:5001/acme/*,localhost:5000/library/*"),
            ("TEMUKU_ROUTES", ROUTES),
            ("TEMUKU_NETWORK", "coolify"),
            ("TEMUKU_CERT_RESOLVER", "letsencrypt"),
            ("TEMUKU_METRICS", "http://127.0.0.1:8082/metrics"),
            // Only the e2e build reads it: backups go to the fake GitHub of `uploads`.
            ("TEMUKU_E2E_UPLOADS", "127.0.0.1:8091"),
        ])
        .stderr(log.try_clone().unwrap())
        .stdout(log)
        .spawn()
        .unwrap()
}

#[derive(Default)]
struct Visits {
    answers: BTreeMap<String, usize>,
    /// From the first failed or delayed request to the end of the last one.
    trouble: Option<(Instant, Instant)>,
    slowest: Duration,
    /// When each bad request began, how long it took and what came back.
    bad: Vec<(Instant, Duration, String)>,
}

/// 50 visitors a second, until the returned function is called.
fn visit(host: &'static str) -> impl FnOnce() -> Visits {
    let (stop, all) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(Visits::default())));
    let (s, a) = (stop.clone(), all.clone());
    let clock = thread::spawn(move || {
        let (start, mut n, mut open) = (Instant::now(), 0, vec![]);
        while !s.load(SeqCst) {
            n += 1;
            sleep((start + ms(20) * n).saturating_duration_since(Instant::now()));
            let a = a.clone();
            open.push(thread::spawn(move || {
                let at = Instant::now();
                let got = status(host);
                let mut v = a.lock().unwrap();
                v.slowest = v.slowest.max(at.elapsed());
                if !matches!(got, Ok(200..=299)) {
                    let first = v.trouble.map_or(at, |t| t.0.min(at));
                    v.trouble = Some((first, Instant::now()));
                    v.bad.push((at, at.elapsed(), format!("{got:?}")));
                }
                *v.answers.entry(got.map_or_else(|e| e, |s| s.to_string())).or_default() += 1;
            }));
        }
        open.into_iter().for_each(|t| t.join().unwrap());
    });
    move || {
        stop.store(true, SeqCst);
        clock.join().unwrap();
        std::mem::take(&mut all.lock().unwrap())
    }
}

impl Visits {
    fn failed(&self) -> usize {
        self.answers.iter().filter(|(k, _)| !k.starts_with('2')).map(|(_, n)| n).sum()
    }
    fn gap(&self) -> f64 {
        self.trouble.map_or(0.0, |(a, b)| (b - a).as_secs_f64())
    }
}

struct Test {
    hub: Hub,
    job: AtomicI64,
    child: Mutex<Child>,
}

impl Test {
    /// Shaped like a CUID2: 24 of a-z and 0-9, a letter first.
    fn next(&self) -> Job {
        Job(format!("j{:023}", self.job.fetch_add(1, SeqCst) + 1))
    }

    fn spec(&self, tag: &str, host: &str, code: u16) -> Value {
        json!({ "image": REPO, "tag": tag, "digest": null, "port": 8080, "domains": [host], "blocked_paths": ["/internal"], "env": { "STATUS": code.to_string(), "SECRET": "s3cret-env" }, "files": [],
            "volumes": [], "health_path": "/health", "health_secs": 20, "single": false, "drain_secs": 2, "stop_secs": 3, "memory_mb": 64, "milli_cpus": null })
    }

    fn send(&self, app: &str, mut action: Value) -> (Job, usize) {
        let (job, from) = (self.next(), self.hub.mark());
        if action.get("do").is_none() {
            action["do"] = json!("deploy");
        }
        self.hub.send(json!({ "type": "run", "job": job, "app": app, "action": action }));
        (job, from)
    }

    fn run(&self, app: &str, action: Value) -> JobResult {
        let (job, from) = self.send(app, action);
        self.hub.result(from, &job, 90)
    }

    fn good(&self, app: &str, action: Value) -> JobResult {
        let r = self.run(app, action);
        assert!(r.ok, "{app}: {}", r.message);
        r
    }

    fn bad(&self, app: &str, action: Value, why: &str) {
        let r = self.run(app, action);
        assert!(!r.ok && r.message.contains(why), "{app}: expected {why:?}, got {:?}", r.message);
        println!("     says: {}", r.message);
    }

    fn kill(&self) {
        let mut c = self.child.lock().unwrap();
        c.kill().unwrap();
        c.wait().unwrap();
    }

    fn revive(&self) {
        *self.child.lock().unwrap() = deployer();
    }

    /// One container of the app, which answers with one of these codes, and nothing left to do.
    fn one(&self, app: &str, host: &str, codes: &[u16]) -> u16 {
        until(&format!("one container of {app}"), 60, || {
            let state: Value = serde_json::from_str(&fs::read_to_string(format!("/var/lib/temuku-deployer/apps/{app}/state.json")).unwrap()).unwrap();
            state["next"].is_null() && state["old"].is_null() && sh(&format!("docker ps -aq --filter label=temuku.app={app} | wc -l")) == "1"
        });
        let mut got = status(host);
        until(&format!("{host} answers"), 20, || {
            got = status(host);
            matches!(got, Ok(200..=299))
        });
        let code = got.unwrap();
        assert!(codes.contains(&code), "{host} answers {code}, expected one of {codes:?}");
        code
    }
}

fn memory(pid: u32) -> String {
    sh(&format!("grep -E 'VmRSS|RssAnon' /proc/{pid}/status | tr -s '\\t ' ' ' | tr '\\n' ' '"))
}

fn slow_registry() {
    let listener = TcpListener::bind("127.0.0.1:5001").unwrap();
    thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let server = TcpStream::connect("127.0.0.1:5000").unwrap();
            for (mut from, mut to, pause) in [(client.try_clone().unwrap(), server.try_clone().unwrap(), 0), (server, client, 10)] {
                thread::spawn(move || {
                    let mut b = vec![0; 100 * 1024];
                    while let Ok(n @ 1..) = from.read(&mut b) {
                        if to.write_all(&b[..n]).is_err() {
                            break;
                        }
                        sleep(ms(pause));
                    }
                    let _ = (from.shutdown(Shutdown::Both), to.shutdown(Shutdown::Both));
                });
            }
        }
    });
}

fn title(s: &str) {
    println!("\n== {s}");
}

fn main() {
    match env::args().nth(1).as_deref() {
        Some("app") => app(),
        Some("inside") => {}
        // A pre-deploy command that works.
        Some("ok") => exit(0),
        // A scheduled job that says an env value, which must not reach the hub, and one that never ends.
        Some("cron") => {
            println!("tick {}", env::var("SECRET").unwrap_or_default());
            exit(0)
        }
        // Whether an app answers at HOST:PORT, asked from inside a container.
        Some("reach") => exit(i32::from(web::get(&env::args().nth(2).unwrap(), false, "x", "/health", ms(1000)).is_err())),
        // A client that looks HOST:PORT up once and never again. Says when it got the answer CODE and when it got none.
        Some("cached") => {
            use std::net::ToSocketAddrs;
            let arg = |n: usize| env::args().nth(n).unwrap();
            let address = arg(2).to_socket_addrs().unwrap().next().unwrap().to_string();
            loop {
                println!("{}", web::get(&address, false, "x", "/", ms(1000)).map_or("none".into(), |code| if code.to_string() == arg(3) { "good".into() } else { format!("somebody else: {code}") }));
                sleep(ms(100));
            }
        }
        Some("sleep") => {
            sleep(Duration::from_secs(3600));
            exit(0)
        }
        _ => {
            eprintln!("Use scripts/test-deployer.sh");
            exit(2);
        }
    }
    let only = env::var("ONLY").unwrap_or_default();
    let want = |name: &str| only.is_empty() || only.split(',').any(|o| o == name);

    title("setup");
    fs::create_dir_all(ROUTES).unwrap();
    sh("docker network create --subnet 172.30.0.0/16 coolify; docker run -d --restart always --name registry -p 127.0.0.1:5000:5000 registry:2");
    let proxy = || sh("docker run -d --restart always --name coolify-proxy --network coolify -p 80:80 -p 443:443 -p 443:443/udp -p 127.0.0.1:8082:8082 -v /var/run/docker.sock:/var/run/docker.sock:ro -v /data/coolify/proxy:/traefik traefik:v3.8 \
        --metrics.prometheus=true --metrics.prometheus.addrouterslabels=true --metrics.prometheus.buckets=0.01,0.025,0.05,0.1,0.25,0.5,1,2.5,5,10 --entrypoints.traefik.address=:8082 --entrypoints.https.http3 --entrypoints.https.http2.maxconcurrentstreams=250 \
        --entrypoints.http.forwardedheaders.trustedips=10.0.0.0/8 --entrypoints.https.forwardedheaders.trustedips=10.0.0.0/8 \
        --log.level=DEBUG --ping=true --ping.entrypoint=http --api.dashboard=true --api.insecure=false --entrypoints.http.address=:80 --entrypoints.https.address=:443 \
        --entrypoints.https.forwardedheaders.trustedips=172.30.9.0/24 --entrypoints.http.http.encodequerysemicolons=true --entrypoints.https.http.encodequerysemicolons=true --providers.file.directory=/traefik/dynamic/ --providers.file.watch=true \
        --certificatesresolvers.letsencrypt.acme.httpchallenge=true --certificatesresolvers.letsencrypt.acme.httpchallenge.entrypoint=http \
        --certificatesresolvers.letsencrypt.acme.storage=/traefik/acme.json --certificatesresolvers.letsencrypt.acme.caserver=http://127.0.0.1:9/ \
        --providers.docker=true --providers.docker.exposedbydefault=false");
    proxy();
    until("the registry answers", 30, || web::get("127.0.0.1:5000", false, "localhost", "/v2/", ms(1000)) == Ok(200));
    let build = |tag: &str, mode: &str, more: &str| {
        sh(&format!("cd /t && printf 'FROM scratch\\nCOPY e2e /e2e\\nENV MODE={mode}\\nLABEL t={tag}\\n{more}CMD [\"/e2e\",\"app\"]\\n' > Dockerfile && docker build -qt {REPO}:{tag} . && docker push -q {REPO}:{tag} && docker rmi {REPO}:{tag}"))
    };
    for n in 1..=12 {
        build(&format!("v{n}"), "normal", "");
    }
    for mode in ["slow", "never", "stubborn", "worker", "crash", "chatty"] {
        build(mode, mode, "");
    }
    build("keeps", "normal", "VOLUME /lost\\n");
    // Somebody else's container, routed by labels, that must not notice anything.
    sh(&format!("docker run -d --restart always --name web-1 --network coolify -e STATUS=250 -l traefik.enable=true -l 'traefik.http.routers.w.rule=Host(`label.test`)' -l traefik.http.routers.w.entrypoints=https \
        -l traefik.http.routers.w.tls=true -l traefik.http.services.w.loadbalancer.server.port=8080 {REPO}:v1"));
    until("the labelled container answers", 30, || status("label.test") == Ok(250));

    let t = Test { hub: Hub::start(), job: AtomicI64::new(100), child: Mutex::new(deployer()) };
    let (_, hello) = t.hub.wait("hello", 0, 20, |m| if let FromDeployer::Hello { images, .. } = m { Some(images.clone()) } else { None });
    assert_eq!(hello, ["localhost:5000/acme/*", "localhost:5001/acme/*", "localhost:5000/library/*"]);
    let neighbour = visit("label.test");

    title("first deploy");
    let first = json_with(t.spec("v1", "shop.test", 201), "noindex", json!(true));
    let r = t.good("shop", first.clone());
    println!("     says: {} {:?}", r.message, r.warnings);
    assert!(r.warnings[0].contains("does not lead to this server"));
    assert_eq!(t.one("shop", "shop.test", &[201]), 201);
    for path in ["/internal", "/internal/x", "/INTERNAL/x", "//internal/x", "/%69nternal/x", "/internal%2Fx", "/internal%5cx", "/internal;a/x", "/x%2F..%2Finternal", "/x/..;/internal/y", "/%2Finternal"] {
        assert_eq!(web::get("127.0.0.1:443", true, "shop.test", path, ms(3000)), Ok(418), "a blocked path: {path}");
    }
    for path in ["/internals", "/x/internal", "/a%2Fb/internals"] {
        assert_eq!(web::get("127.0.0.1:443", true, "shop.test", path, ms(3000)), Ok(201), "an open path: {path}");
    }
    assert!(matches!(web::get("127.0.0.1:80", false, "shop.test", "/", ms(3000)), Ok(301 | 308)), "http goes to https");
    let head = sh("wget -S -O /dev/null --no-check-certificate --header 'Host: shop.test' https://127.0.0.1/ 2>&1 || true");
    assert!(head.contains("X-Robots-Tag: noindex, nofollow, noarchive"), "hidden from search engines: {head}");
    let r = t.good("shop", first);
    assert!(r.message.contains("already runs"), "{}", r.message);

    if want("domains") {
        title("a domain that leads here later gets its certificate without a deploy");
        let state = |what: &str, want: DomainCheck| {
            let from = t.hub.mark();
            t.hub.send(json!({ "type": "check_domains", "app": "shop" }));
            t.hub.wait(what, from, 30, |m| match m {
                FromDeployer::Apps { apps } => apps.iter().find(|a| a.app == "shop").and_then(|a| a.domains.first()).filter(|d| d.state == want).cloned(),
                _ => None,
            })
        };
        state("shop.test waiting for its DNS record", DomainCheck::Waiting);
        assert!(!fs::read_to_string(format!("{ROUTES}/temuku-shop.yml")).unwrap().contains("certResolver"));
        // As if its record was set: the name leads to this server now.
        fs::OpenOptions::new().append(true).open("/etc/hosts").unwrap().write_all(b"127.0.0.1 shop.test\n").unwrap();
        // Traefik shows its own certificate, because the test has no Let's Encrypt.
        state("shop.test issuing", DomainCheck::Issuing);
        let route: Value = serde_json::from_str(&fs::read_to_string(format!("{ROUTES}/temuku-shop.yml")).unwrap()).unwrap();
        assert_eq!(route["http"]["routers"]["temuku-shop-0"]["tls"], json!({ "certResolver": "letsencrypt" }), "asked for without a deploy");
        assert_eq!(t.one("shop", "shop.test", &[201]), 201, "and it still serves");
        println!("     waiting, then issuing with the certificate asked for, without a deploy");
    }

    if want("legacy") {
        title("a container and state of a deployer before 1.1.0, with a numeric job");
        // An older hub numbers its jobs, and this deployer still takes a number.
        let (old, from) = (Job::from("42"), t.hub.mark());
        let mut action = t.spec("v1", "legacy.test", 201);
        action["do"] = json!("deploy");
        t.hub.send(json!({ "type": "run", "job": 42, "app": "legacy", "action": action }));
        assert!(t.hub.result(from, &old, 90).ok);
        t.one("legacy", "legacy.test", &[201]);
        let names = r#"docker ps -a --filter label=temuku.app=legacy --format '{{.Names}} {{.Label "temuku.job"}}'"#;
        assert_eq!(sh(names), "temuku-legacy-42 42");
        // What a deployer before 1.1.0 wrote: the job as a number.
        t.kill();
        let path = "/var/lib/temuku-deployer/apps/legacy/state.json";
        let mut state: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        (state["current"]["job"], state["last"]["job"]) = (json!(42), json!(42));
        fs::write(path, state.to_string()).unwrap();
        let from = t.hub.mark();
        t.revive();
        let (_, apps) = t.hub.wait("hello", from, 90, |m| if let FromDeployer::Hello { apps, .. } = m { Some(apps.clone()) } else { None });
        assert!(apps.iter().any(|a| a.app == "legacy" && a.job == Some(old.clone())), "{apps:?}");
        // A hub since 1.1.0 replaces it with a CUID2 job.
        let r = t.good("legacy", t.spec("v2", "legacy.test", 202));
        t.one("legacy", "legacy.test", &[202]);
        let state: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(state["current"]["job"], json!(r.job.0), "saved as a string");
        assert_eq!(sh(names), format!("temuku-legacy-{} {}", r.job, r.job));
        t.good("legacy", json!({ "do": "remove" }));
    }

    // Not part of a normal run: BUSY processor, to find what only happens on a slow server.
    let hogs: Vec<_> = (0..env::var("HOGS").ok().and_then(|n| n.parse().ok()).unwrap_or(0)).map(|_| Command::new("sh").args(["-c", "while :; do :; done"]).spawn().unwrap()).collect();

    if want("load") {
        title("10 deploys in a row at 50 requests a second");
        let stop = visit("shop.test");
        let mut times = vec![];
        let mut switched = vec![];
        for n in 2..=11u16 {
            let (job, from) = t.send("shop", t.spec(&format!("v{n}"), "shop.test", 200 + n));
            let at = |step: &'static str| t.hub.wait(step, from, 60, |m| (step_name(m)? == (job.clone(), step.into())).then_some(())).0;
            let (pull, start, check, switch) = (at("pulling"), at("starting"), at("checking"), at("switching"));
            let (done, r) = t.hub.wait("done", from, 60, |m| if let FromDeployer::Done(r) = m { (r.job == job).then(|| r.clone()) } else { None });
            assert!(r.ok, "{}", r.message);
            switched.push((n, switch, done));
            times.push((done - pull).as_secs_f64());
            let s = |a: Instant, b: Instant| (b - a).as_secs_f64();
            println!("     v{n}: {:.2} s (pull {:.2}, start {:.2}, check {:.2}, switch {:.2})", s(pull, done), s(pull, start), s(start, check), s(check, switch), s(switch, done));
        }
        t.one("shop", "shop.test", &[211]);
        let v = stop();
        println!("     {:?}, failed: {}, slowest: {:.2} s, deploys: {:.2} s on average, {:.2} s at most", v.answers, v.failed(), v.slowest.as_secs_f64(), times.iter().sum::<f64>() / 10.0, times.iter().cloned().fold(0.0, f64::max));
        for (at, took, what) in &v.bad {
            let near = switched.iter().min_by_key(|(_, s, _)| if at > s { *at - *s } else { *s - *at }).unwrap();
            let ms = |t: Instant| if *at > t { (*at - t).as_millis() as i64 } else { -((t - *at).as_millis() as i64) };
            println!("     bad: {what} after {} ms, began {} ms from the switch to v{} and {} ms from its end", took.as_millis(), ms(near.1), near.0, ms(near.2));
        }
        assert_eq!(v.failed(), 0);
        let images = sh(&format!("docker images --digests --format '{{{{.Digest}}}}' {REPO} | sort -u | wc -l"));
        println!("     images kept: {images}");
    }

    if want("commands") {
        title("pre-deploy command, start command and restart policy");
        let own = |pre: Value, secs: u32| {
            let s = json_with(t.spec("v1", "cmd.test", 201), "pre_deploy", pre);
            let s = json_with(s, "command", json!(["/e2e", "app"]));
            let s = json_with(s, "health_secs", json!(secs));
            json_with(s, "restart", json!({ "policy": "on_failure", "retries": 3 }))
        };
        t.good("cmd", own(json!(["/e2e", "ok"]), 20));
        t.one("cmd", "cmd.test", &[201]);
        let inspect = "docker inspect -f '{{.HostConfig.RestartPolicy.Name}}:{{.HostConfig.RestartPolicy.MaximumRetryCount}} {{json .Config.Cmd}}' $(docker ps -q --filter label=temuku.app=cmd)";
        assert_eq!(sh(inspect), r#"on-failure:3 ["/e2e","app"]"#);
        let none_left = || sh("docker ps -aq --filter name=-pre | wc -l") == "0";
        assert!(none_left());
        let mut fails = json_with(own(json!(["/e2e"]), 20), "tag", json!("v2"));
        fails["env"]["STATUS"] = json!("202");
        t.bad("cmd", fails.clone(), "exit code 2, so the new version was not started. Its output ends with: Use scripts/test-deployer.sh");
        assert!(none_left());
        // A command that never ends has as long as the health check.
        t.bad("cmd", json_with(json_with(fails, "pre_deploy", json!(["/e2e", "app"])), "health_secs", json!(5)), "did not end within 5 seconds");
        assert!(none_left());
        assert_eq!(t.one("cmd", "cmd.test", &[201]), 201, "the old version still serves");
    }

    if want("health") {
        title("an app that stops working after its deploy is failing");
        let ids = |app: &str| sh(&format!("docker ps -aq --no-trunc --filter label=temuku.app={app}"));
        let pid = |app: &str| sh(&format!("docker inspect -f '{{{{.State.Pid}}}}' {}", ids(app)));
        // Every state of an app that was said since then.
        let said = |app: &str, from: usize| -> Vec<(AppStatus, Option<String>)> {
            let all = t.hub.seen.lock().unwrap();
            let states = all[from..].iter().filter_map(|(_, m)| if let FromDeployer::Apps { apps } = m { apps.iter().find(|a| a.app == app) } else { None });
            states.map(|a| (a.status, a.failing.clone().map(|f| f.why))).collect()
        };
        // On the network of a project, not on the one of the settings.
        t.good("hang", json_with(t.spec("v1", "hang.test", 201), "network", json!({ "name": "h1" })));
        t.good("loop", t.spec("v1", "loop.test", 202));
        // As a deployer before 1.5.0 left it: nobody knows its health path, so only Docker counts.
        t.good("older", t.spec("v1", "older.test", 203));
        t.kill();
        let path = "/var/lib/temuku-deployer/apps/older/state.json";
        let mut state: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(state["current"].as_object_mut().unwrap().remove("health"), Some(json!([8080, "/health"])));
        fs::write(path, state.to_string()).unwrap();
        let from = t.hub.mark();
        t.revive();
        t.hub.wait("hello", from, 90, |m| matches!(m, FromDeployer::Hello { .. }).then_some(()));

        // Both take connections and never answer.
        let (hang, before, start) = (pid("hang"), ids("hang"), Instant::now());
        sh(&format!("kill -STOP {hang} {}", pid("older")));
        until("hang is failing", 150, || said("hang", from).last().is_some_and(|(s, _)| *s == AppStatus::Failing));
        println!("     after {:.0} s: {:?}", start.elapsed().as_secs_f64(), said("hang", from).last());
        assert_eq!(said("hang", from).last().unwrap().1.as_deref(), Some("/health on port 8080: no answer in time"));
        let start = Instant::now();
        sh(&format!("kill -CONT {hang}"));
        until("hang works again", 60, || said("hang", from).last() == Some(&(AppStatus::Running, None)));
        println!("     works again after {:.0} s, in the same container", start.elapsed().as_secs_f64());
        assert_eq!((ids("hang"), pid("hang")), (before, hang), "nothing was restarted");
        assert!(said("older", from).iter().all(|s| *s == (AppStatus::Running, None)), "{:?}", said("older", from));
        // Asked again with the next deploy, also with one that replaces nothing.
        assert!(t.good("older", t.spec("v1", "older.test", 203)).message.contains("already runs"));
        let state: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(state["current"]["health"], json!([8080, "/health"]));

        title("a container that keeps stopping is failing, also between two crashes");
        let id = ids("loop");
        let (stop, from) = (Arc::new(AtomicBool::new(false)), t.hub.mark());
        let killer = {
            let (stop, id) = (stop.clone(), id.clone());
            thread::spawn(move || {
                while !stop.load(SeqCst) {
                    // It has none while Docker waits.
                    if let Some(pid) = sh(&format!("docker inspect -f '{{{{.State.Pid}}}}' {id}")).parse::<i32>().ok().filter(|p| *p > 1) {
                        unsafe { libc::kill(pid, libc::SIGKILL) };
                    }
                    // Long enough to answer its health path.
                    sleep(ms(2000));
                }
            })
        };
        until("loop is failing", 120, || said("loop", from).last().is_some_and(|(_, why)| why.is_some()));
        let mark = t.hub.mark();
        sleep(Duration::from_secs(75));
        let states = said("loop", mark);
        println!("     {} restarts, said {:?}", sh(&format!("docker inspect -f '{{{{.RestartCount}}}}' {id}")), said("loop", from).last());
        assert!(states.iter().all(|(s, why)| *s == AppStatus::Failing && why.as_deref() == Some("the container keeps stopping, with exit code 137")), "{states:?}");
        stop.store(true, SeqCst);
        killer.join().unwrap();
        let start = Instant::now();
        until("loop works again", 240, || said("loop", from).last() == Some(&(AppStatus::Running, None)));
        println!("     works again {:.0} s after the last crash", start.elapsed().as_secs_f64());
        // A stop that somebody asked for is no failure.
        let mark = t.hub.mark();
        t.good("loop", json!({ "do": "stop" }));
        until("loop is stopped", 20, || said("loop", mark).last() == Some(&(AppStatus::Stopped, None)));
        for app in ["hang", "loop", "older"] {
            t.good(app, json!({ "do": "remove" }));
        }
    }

    if want("limits") {
        title("maintenance and a rate limit without a new container");
        let container = |app: &str| sh(&format!("docker inspect -f '{{{{.Id}}}} {{{{.State.StartedAt}}}}' $(docker ps -aq --filter label=temuku.app={app})"));
        t.good("limits", t.spec("v1", "limits.test", 201));
        t.one("limits", "limits.test", &[201]);
        let (before, job) = (container("limits"), {
            let state: Value = serde_json::from_str(&fs::read_to_string("/var/lib/temuku-deployer/apps/limits/state.json").unwrap()).unwrap();
            state["current"]["job"].as_str().unwrap().to_string()
        });
        let closed = || json_with(t.spec("v1", "limits.test", 201), "maintenance", json!(true));
        t.good("limits", closed());
        assert_eq!(status("limits.test"), Ok(503), "at once, because the deploy waits for Traefik");
        let get = |path: &str| web::get("127.0.0.1:443", true, "limits.test", path, ms(3000));
        assert_eq!((get(&format!("/.well-known/temuku/{job}")), get("/internal")), (Ok(418), Ok(418)), "the proof and closed paths answer as before");
        assert_eq!(container("limits"), before, "the app was not touched");
        // A new version goes through behind it, and one that fails leaves it closed.
        t.good("limits", json_with(json_with(closed(), "tag", json!("v2")), "env", json!({ "STATUS": "202" })));
        assert_eq!(status("limits.test"), Ok(503));
        t.bad("limits", json_with(json_with(closed(), "tag", json!("never")), "health_secs", json!(5)), "was not healthy");
        assert_eq!(status("limits.test"), Ok(503));
        let open = || json_with(t.spec("v2", "limits.test", 202), "env", json!({ "STATUS": "202" }));
        // Traefik takes no change at all: the job says so, and the old route stays.
        until("one container", 30, || sh("docker ps -aq --filter label=temuku.app=limits | wc -l") == "1");
        let before = container("limits");
        sh(&format!("printf 'http: [broken' > {ROUTES}/somebody.yaml"));
        t.bad("limits", open(), "somebody.yaml");
        sh(&format!("rm {ROUTES}/somebody.yaml"));
        t.good("limits", open());
        assert_eq!((status("limits.test"), container("limits")), (Ok(202), before.clone()));
        // An app that hangs needs it the most: no deploy of it would work.
        sh(&format!("docker stop -t 1 {}", &before[..12]));
        let stopped = container("limits");
        let r = t.good("limits", json_with(open(), "maintenance", json!(true)));
        assert!(r.warnings.iter().any(|w| w.contains("Only the route was changed")), "{r:?}");
        assert_eq!((status("limits.test"), container("limits")), (Ok(503), stopped));
        t.good("limits", json!({ "do": "start" }));

        let before = container("limits");
        t.good("limits", json_with(open(), "rate_limit", json!({ "average": 1, "burst": 5 })));
        assert_eq!(container("limits"), before);
        // Visitors with addresses of their own. Traefik trusts 172.30.9.0/24, as it trusts Cloudflare on a real server.
        for (name, ip) in [("a", "172.30.8.1"), ("b", "172.30.8.2"), ("cdn", "172.30.9.1")] {
            sh(&format!("docker run -d --name visitor-{name} --network coolify --ip {ip} redis:8-alpine sleep 3600"));
        }
        // 12 requests at once, much faster than the one a second that comes back: how many were served, and how many got 429.
        let ask = |from: &str, header: &dyn Fn(usize) -> String| -> (usize, usize) {
            let calls: String = (0..12).map(|n| format!("wget -S -O /dev/null -T 5 --no-check-certificate --header 'Host: limits.test' {} https://coolify-proxy/ 2>&1 & ", header(n))).collect();
            let out = sh(&format!("docker exec visitor-{from} sh -c \"{calls} wait\""));
            (out.matches("HTTP/1.1 202").count(), out.matches("error: HTTP/1.1 429").count())
        };
        let xff = |value: String| format!("--header 'X-Forwarded-For: {value}'");
        let limited = |what: &str, (served, refused): (usize, usize)| {
            println!("     {what}: {served} served, {refused} refused");
            assert!(served + refused == 12 && (5..=9).contains(&served), "{what}: {served} served, {refused} refused");
        };
        limited("a direct visitor", ask("a", &|_| String::new()));
        limited("another one, right after, with a new forged address each time", ask("b", &|n| xff(format!("203.0.113.{n}"))));
        sleep(Duration::from_secs(8));
        limited("a visitor of the trusted proxy", ask("cdn", &|_| xff("198.51.100.1".into())));
        limited("another visitor of the same proxy, right after, forging the front of the list", ask("cdn", &|n| xff(format!("203.0.113.{n}, 198.51.100.2"))));
        limited("one who changes the address within an IPv6 /64", ask("cdn", &|n| xff(format!("2001:db8:1:1::{n}"))));
        assert_eq!(ask("cdn", &|n| xff(format!("192.0.2.{n}"))), (12, 0), "12 visitors of the proxy share nothing");
        for path in ["/.well-known/temuku/0", "/internal"] {
            assert_ne!(get(path), Ok(429));
        }
        sh("docker rm -f visitor-a visitor-b visitor-cdn");
        t.good("limits", json!({ "do": "remove" }));
    }

    if want("cron") {
        title("scheduled jobs");
        let jobs = json!([
            { "name": "tick", "schedule": "* * * * *", "command": ["/e2e", "cron"], "limit_secs": 10 },
            { "name": "slow", "schedule": "* * * * *", "command": ["/e2e", "sleep"], "limit_secs": 70 },
        ]);
        let from = t.hub.mark();
        t.good("cron", json_with(t.spec("v1", "cron.test", 201), "cron", jobs));
        let run = |what: &str, from: usize, secs: u64, f: &dyn Fn(&CronRun) -> bool| {
            t.hub.wait(what, from, secs, |m| if let FromDeployer::Cron(r) = m { f(r).then(|| r.clone()) } else { None }).1
        };
        let tick = run("a run of tick", from, 70, &|r| r.name == "tick" && r.outcome == CronOutcome::Ok);
        println!("     tick: {} in {} s, says {:?}", tick.started, tick.secs, tick.log);
        assert!(tick.log == "tick [hidden]" && tick.exit_code == Some(0), "the env value is hidden: {tick:?}");
        let skipped = run("a skipped run of slow", from, 80, &|r| r.name == "slow" && r.outcome == CronOutcome::Skipped);
        let ended = run("slow at its time limit", from, 150, &|r| r.name == "slow" && r.outcome == CronOutcome::TimeLimit);
        println!("     slow: skipped at {}, ended after {} s", skipped.started, ended.secs);
        assert!(ended.secs >= 70 && ended.secs < 80, "{ended:?}");
        assert_eq!(sh("docker ps -aq --filter name=-cron- --filter status=exited | wc -l"), "0", "an ended run leaves nothing");

        let mark = t.hub.mark();
        t.hub.send(json!({ "type": "run_cron", "app": "cron", "name": "tick" }));
        run("tick now", mark, 20, &|r| r.name == "tick" && r.outcome == CronOutcome::Ok);

        // A restart right after a run: the same minute does not run again, and the run that was going counts as failed.
        let mark = t.hub.mark();
        let last = run("the next tick", mark, 70, &|r| r.name == "tick" && r.outcome == CronOutcome::Ok);
        t.kill();
        t.revive();
        let mark = t.hub.mark();
        let cut = run("slow cut off", mark, 30, &|r| r.name == "slow" && r.outcome == CronOutcome::Failed);
        assert!(cut.log.contains("restarted"), "{cut:?}");
        let next = run("a tick after the restart", mark, 70, &|r| r.name == "tick" && r.outcome == CronOutcome::Running);
        assert!(next.started / 60 > last.started / 60, "minute {} ran twice", last.started / 60);
        let ticks: Vec<i64> = t.hub.seen.lock().unwrap().iter().filter_map(|(_, m)| match m {
            FromDeployer::Cron(r) if r.name == "tick" && r.outcome == CronOutcome::Running => Some(r.started),
            _ => None,
        }).collect();
        println!("     tick ran at {ticks:?}");

        // A run that starts at the moment of the removal, many times, because the moment is short.
        for n in 0..12 {
            t.good("cron", json_with(t.spec("v1", "cron.test", 201), "cron", json!([{ "name": "slow", "schedule": "0 3 1 1 *", "command": ["/e2e", "sleep"], "limit_secs": 3600 }])));
            let (job, from) = if n % 2 == 0 {
                t.hub.send(json!({ "type": "run_cron", "app": "cron", "name": "slow" }));
                sleep(ms(30 * n));
                t.send("cron", json!({ "do": "remove" }))
            } else {
                let sent = t.send("cron", json!({ "do": "remove" }));
                sleep(ms(30 * n));
                t.hub.send(json!({ "type": "run_cron", "app": "cron", "name": "slow" }));
                sent
            };
            assert!(t.hub.result(from, &job, 60).ok);
            sleep(ms(500));
            assert_eq!(sh("docker ps -aq --filter label=temuku.app=cron"), "", "round {n}: a container of a removed app is left");
        }
    }

    if want("logs") {
        build("counts", "counts", "");
        stored_logs(&t);
    }

    if want("traffic") {
        traffic(&t);
    }

    if want("cleanup") {
        title("docker cleanup");
        for tag in ["c1", "c2", "c3", "c4", "c5", "c6", "c7", "foreign"] {
            build(tag, "normal", "");
        }
        let has = |tag: &str| !sh(&format!("docker images -q --filter label=t={tag}")).is_empty();
        let ask = |n: u32, clean: bool| -> Docker {
            let from = t.hub.mark();
            t.hub.send(json!({ "type": "docker", "ask": n, "registries": ["localhost:5000"], "clean": clean }));
            t.hub.wait("docker", from, 120, |m| if let FromDeployer::Docker(d) = m { (d.ask == n).then(|| d.clone()) } else { None }).1
        };
        t.good("tidy", t.spec("c1", "tidy.test", 201));
        // Somebody else's container on the image of c1, an image of somebody else that nothing uses, and a volume.
        sh("docker create --name coolify-like $(docker inspect -f '{{.Image}}' $(docker ps -q --filter label=temuku.app=tidy))");
        sh(&format!("docker pull -q {REPO}:foreign; docker volume create coolify-data"));
        for n in 2..=7 {
            t.good("tidy", t.spec(&format!("c{n}"), "tidy.test", 201));
        }
        // Removed after the old version drained, which is after the result.
        until("c2 is removed after the job", 60, || !has("c2"));
        assert!(has("c1"), "c1 stays while somebody else uses it");
        let d = ask(1, false);
        assert_eq!((d.unused, d.logins[0].login), (Some(Unused::default()), LoginState::Missing), "an image in use is not counted");
        sh("docker rm coolify-like");
        assert_eq!(ask(2, false).unused.map(|u| (u.images, u.containers)), Some((1, 0)));
        let (volumes, images) = (sh("docker volume ls -q | sort"), sh("docker images -q --filter dangling=false | wc -l"));
        assert_eq!(ask(3, true).unused, Some(Unused::default()));
        assert!(!has("c1") && (3..=7).all(|n| has(&format!("c{n}"))), "the current version and the 4 before it stay");
        assert!(has("foreign") && sh("docker image inspect -f ok traefik:v3.8 registry:2") == "ok\nok", "images of somebody else stay");
        assert_eq!(sh("docker volume ls -q | sort"), volumes, "no volume is touched");
        assert_eq!(sh("docker images -q --filter dangling=false | wc -l").parse::<u32>().unwrap() + 1, images.parse::<u32>().unwrap());
        assert_eq!(t.one("tidy", "tidy.test", &[201]), 201);
        t.good("tidy", json!({ "do": "remove" }));
        sh("docker volume rm coolify-data");
    }

    if want("bad") {
        title("versions that fail never serve");
        t.good("bad", t.spec("v1", "bad.test", 201));
        let stop = visit("bad.test");
        t.bad("bad", json_with(t.spec("never", "bad.test", 222), "health_secs", json!(6)), "was not healthy within 6 seconds");
        t.bad("bad", t.spec("crash", "bad.test", 222), "keeps stopping");
        t.bad("bad", t.spec("missing", "bad.test", 222), "was not found");
        sh("mkdir -p /var/lib/containerd && mount -t tmpfs -o size=512m none /var/lib/containerd");
        t.bad("bad", t.spec("v12", "bad.test", 222), "MB are free");
        sh("umount /var/lib/containerd && rmdir /var/lib/containerd");
        sh(&format!("printf 'http: [broken' > {ROUTES}/somebody.yaml"));
        t.bad("bad", t.spec("v3", "bad.test", 222), "somebody.yaml");
        sh(&format!("rm {ROUTES}/somebody.yaml"));
        t.bad("bad", t.spec("v3", "label.test", 222), "web-1");
        t.bad("bad", t.spec("v3", "shop.test", 222), "shop");
        t.bad("web-1", t.spec("v3", "other.test", 222), "already uses the name");
        let v = stop();
        println!("     {:?}", v.answers);
        assert_eq!(v.answers.keys().collect::<Vec<_>>(), ["201"]);
        t.one("bad", "bad.test", &[201]);
        let slow = json_with(t.spec("slow", "bad.test", 203), "health_path", json!("/health"));
        t.good("bad", slow);
        t.good("bad", t.spec("stubborn", "bad.test", 204));
        t.good("bad", t.spec("v4", "bad.test", 205));
        t.one("bad", "bad.test", &[205]);
    }

    if want("back") {
        title("the way back from a version that closed /.well-known");
        t.good("closed", t.spec("v1", "closed.test", 201));
        // Such a path is refused now, so write what an older deployer did.
        t.bad("closed", json_with(t.spec("v2", "closed.test", 222), "blocked_paths", json!(["/.well-known"])), "cannot be closed");
        let file = format!("{ROUTES}/temuku-closed.yml");
        let mut route: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        route["http"]["routers"]["temuku-closed-blocked"]["rule"] = json!(r"Host(`closed.test`) && PathRegexp(`(?i)^/\.well-known([/;\\]|%2f|%5c|$)`)");
        fs::write("/data/coolify/proxy/closed.tmp", route.to_string()).unwrap();
        fs::rename("/data/coolify/proxy/closed.tmp", &file).unwrap();
        until("the path is closed", 20, || web::get("127.0.0.1:443", true, "closed.test", "/.well-known/temuku/1", ms(3000)) == Ok(418));
        sh(&format!("printf 'http: [broken' > {ROUTES}/somebody.yaml"));
        t.bad("closed", t.spec("v2", "closed.test", 202), "somebody.yaml");
        sh(&format!("rm {ROUTES}/somebody.yaml"));
        t.one("closed", "closed.test", &[201]);
        t.good("closed", t.spec("v2", "closed.test", 202));
        t.one("closed", "closed.test", &[202]);

        title("the way back to a version that Docker calls unhealthy");
        build("sick", "normal", "HEALTHCHECK --interval=1s --retries=1 CMD [\"/e2e\",\"sick\"]\n");
        let single = |tag: &str, code: u16| json_with(t.spec(tag, "sick.test", code), "single", json!(true));
        t.good("sick", single("sick", 201));
        until("Docker calls it unhealthy", 20, || sh("docker ps --filter label=temuku.app=sick --format '{{.Status}}'").contains("(unhealthy)"));
        t.bad("sick", json_with(single("never", 222), "health_secs", json!(5)), "sick is still the active version");
        t.one("sick", "sick.test", &[201]);
    }

    if want("room") {
        title("a disk that gets full during the download");
        slow_registry();
        sh("cd /t && head -c 150000000 /dev/urandom > big");
        build("big", "normal", "COPY big /big\n");
        sh("rm /t/big; docker builder prune -af >/dev/null; mkdir -p /var/lib/containerd && mount -t tmpfs -o size=1100m none /var/lib/containerd");
        let used = || sh("du -sm /var/lib/docker | cut -f1").parse::<i64>().unwrap();
        let before = used();
        let mut big = t.spec("big", "room.test", 201);
        big["image"] = json!(SLOW);
        let (job, from) = t.send("room", big);
        t.hub.wait("pulling", from, 20, |m| (step_name(m)? == (job.clone(), "pulling".into())).then_some(()));
        sleep(Duration::from_secs(5));
        let during = used();
        sh("fallocate -l 800m /var/lib/containerd/full");
        let start = Instant::now();
        let r = t.hub.result(from, &job, 60);
        println!("     after {:.1} s: {}", start.elapsed().as_secs_f64(), r.message);
        assert!(!r.ok && r.message.contains("before the disk is full"), "{}", r.message);
        assert!(during > before + 10, "the download had begun: {before} MB, then {during} MB");
        let stopped = used();
        sleep(Duration::from_secs(5));
        assert!(used() < stopped + 20, "Docker goes on with it");
        println!("     Docker used {before} MB before, {during} MB during it, {stopped} MB after it");
        sh("umount /var/lib/containerd && rmdir /var/lib/containerd");
    }

    if want("hostile") {
        title("a hostile hub");
        for (key, value) in [
            ("image", json!("docker.io/library/alpine")),
            ("tag", json!("v1&x=y")),
            ("domains", json!(["x.test`) || PathPrefix(`/"])),
            ("volumes", json!([{ "name": "../../etc", "path": "/data" }])),
            ("files", json!([{ "path": "/../etc/passwd", "content": "x" }])),
            ("privileged", json!(true)),
            ("binds", json!(["/:/host"])),
        ] {
            let before = sh("docker ps -aq | wc -l");
            let r = t.run("hostile", json_with(t.spec("v1", "hostile.test", 222), key, value));
            assert!(!r.ok && !r.message.contains("s3cret"), "{key}");
            println!("     {key}: {}", r.message);
            assert_eq!(before, sh("docker ps -aq | wc -l"));
        }
        // A volume of that name that could be a folder of the server.
        sh("docker volume create -d local -o type=none -o o=bind -o device=/etc temuku-hostile-data");
        t.bad("hostile", json_with(t.spec("v1", "hostile.test", 222), "volumes", json!([{ "name": "data", "path": "/data" }])), "was not made by Temuku");
        t.hub.send(json!({ "type": "exec", "command": "id" }));
        assert!(fs::read_to_string("/tmp/deployer.log").unwrap().contains("does not know"));
    }

    if want("volume") {
        title("an app with a volume: the gap, with and without the retry");
        let volume = |tag: &str, code: u16| json_with(t.spec(tag, "data.test", code), "volumes", json!([{ "name": "data", "path": "/data" }]));
        t.good("data", volume("v1", 201));
        // The same server without the retry.
        sh(&format!("printf 'http: {{routers: {{p: {{rule: \"Host(`plain.test`)\", entryPoints: [https], service: p, tls: {{}}}}}}, services: {{p: {{loadBalancer: {{servers: [{{url: \"http://temuku-data-live:8080\"}}]}}}}}}}}' > {ROUTES}/plain.yaml"));
        until("the plain route", 20, || status("plain.test") == Ok(201));
        for (n, tag) in [(2u16, "v2"), (3, "slow"), (4, "v4")] {
            let (with, without) = (visit("data.test"), visit("plain.test"));
            sleep(ms(500));
            t.good("data", volume(tag, 200 + n));
            t.one("data", "data.test", &[200 + n]);
            let (with, without) = (with(), without());
            println!("     {tag}: with retry {} failed, slowest {:.1} s; without {} failed, gap {:.1} s", with.failed(), with.slowest.as_secs_f64(), without.failed(), without.gap());
            assert_eq!(with.failed(), 0, "{:?}", with.answers);
        }
        t.bad("data", json_with(volume("never", 222), "health_secs", json!(5)), "was not healthy");
        assert_eq!(t.one("data", "data.test", &[204]), 204);
        assert_eq!(sh("docker inspect -f '{{.HostConfig.RestartPolicy.Name}}' temuku-data-live"), "unless-stopped");
        sh(&format!("rm {ROUTES}/plain.yaml"));
        t.good("data", json!({ "do": "remove" }));
        assert_eq!(sh("docker ps -aq --filter label=temuku.app=data; docker volume ls -q --filter name=temuku-data-data"), "temuku-data-data");
        let end = Instant::now() + Duration::from_secs(10);
        let mut answer = status("data.test");
        while answer != Ok(404) && Instant::now() < end {
            sleep(ms(200));
            answer = status("data.test");
        }
        assert_eq!(answer, Ok(404), "the route must be gone; files: {}", sh(&format!("ls -la {ROUTES}; cat {ROUTES}/temuku.yml")));
    }

    if want("network") {
        title("a project moves to a network of its own while visitors come");
        let on = |s: Value, name: &str, guests: Value| json_with(s, "network", json!({ "name": name, "guests": guests }));
        // By name and by address, from the container of one app to that of another.
        let id = |app: &str| sh(&format!("docker ps -q --filter label=temuku.app={app}"));
        let ask = |from: &str, to: &str| Command::new("docker").args(["exec", &id(from), "/e2e", "reach", &format!("{to}:8080")]).status().unwrap().success();
        let nets = |c: &str| sh(&format!("docker inspect -f '{{{{range $n, $_ := .NetworkSettings.Networks}}}}{{{{println $n}}}}{{{{end}}}}' {c}")).split_whitespace().map(String::from).collect::<Vec<_>>();
        let quiet = || json_with(t.spec("v1", "x.test", 201), "domains", json!([]));
        t.good("p-web", t.spec("v1", "pweb.test", 201));
        t.good("p-api", quiet());
        t.good("infra-db", quiet());
        t.one("p-web", "pweb.test", &[201]);
        assert!(ask("p-web", "p-api") && ask("p-api", "p-web"));
        let api = id("p-api");
        let (stop, others) = (visit("pweb.test"), visit("label.test"));
        for n in 2..=9u16 {
            let spec = t.spec(&format!("v{n}"), "pweb.test", 200 + n);
            t.good("p-web", if n % 2 == 0 { on(spec, "p1", json!(["p-api", "infra-db"])) } else { spec });
            assert_eq!(t.one("p-web", "pweb.test", &[200 + n]), 200 + n);
            assert!(ask("p-web", "p-api") && ask("p-api", "p-web") && ask("p-web", "infra-db"), "half-moved, version {n}: {:?} {:?}", nets(&id("p-web")), nets(&api));
        }
        t.good("p-web", on(t.spec("v10", "pweb.test", 210), "p1", json!(["p-api", "infra-db"])));
        t.one("p-web", "pweb.test", &[210]);
        let (v, o) = (stop(), others());
        println!("     moved: {:?}, slowest {:.2} s; the app beside it: {:?}", v.answers, v.slowest.as_secs_f64(), o.answers);
        assert_eq!((v.failed(), o.failed()), (0, 0), "{:?} {:?}", v.bad, o.bad);
        assert_eq!((nets(&id("p-web")), id("p-api")), (vec!["temuku-net-p1".to_string()], api), "the guest was never restarted");
        t.good("p-api", on(quiet(), "p1", json!(["p-web", "infra-db"])));
        t.one("p-web", "pweb.test", &[210]);
        until("the old p-api is gone", 30, || id("p-api").lines().count() == 1);
        assert!(ask("p-web", "p-api") && ask("p-api", "p-web"));
        println!("     half-moved and moved, the apps of the project reach each other by name");

        // A service of a shared project that has no network of its own is deployed again.
        t.good("infra-db", json_with(quiet(), "stop_secs", json!(4)));
        until("one infra-db", 30, || id("infra-db").lines().count() == 1);
        assert!(ask("p-web", "infra-db"), "{:?}", nets(&id("infra-db")));
        // Then with its own, before and after another project comes.
        let shared = |stop: u32| json_with(json_with(quiet(), "stop_secs", json!(stop)), "network", json!({ "name": "infra", "shared": true }));
        t.good("infra-db", shared(5));
        t.good("q-bank", on(t.spec("v1", "qbank.test", 201), "q1", json!(["infra-db"])));
        t.one("q-bank", "qbank.test", &[201]);
        until("one infra-db", 30, || id("infra-db").lines().count() == 1);
        let both = || ask("p-web", "infra-db") && ask("q-bank", "infra-db") && ask("p-api", "infra-db");
        assert!(both(), "{:?}", nets(&id("infra-db")));
        t.good("infra-db", shared(6));
        until("one infra-db", 30, || id("infra-db").lines().count() == 1);
        assert!(both(), "after its own deploy: {:?}", nets(&id("infra-db")));
        let address = |app: &str| sh(&format!("docker inspect -f '{{{{range .NetworkSettings.Networks}}}}{{{{.IPAddress}}}}{{{{end}}}}' {}", id(app)));
        for (from, to) in [("p-web", "q-bank"), ("q-bank", "p-web"), ("q-bank", "p-api")] {
            assert!(!ask(from, to) && !ask(from, &address(to)) && !ask(from, &format!("temuku-{to}-live")), "{from} reaches {to}");
        }
        assert!(ask("infra-db", &address("q-bank")), "the address is right, so the test above says something");
        println!("     every project reaches the shared service, and no project another one, by name or address");

        // Somebody updates the proxy.
        sh("docker rm -f coolify-proxy");
        let start = Instant::now();
        proxy();
        until("the routes work again", 60, || status("pweb.test") == Ok(210) && status("qbank.test") == Ok(201) && status("shop.test").is_ok_and(|s| s < 300));
        println!("     routes work {:.1} s after the proxy was made again, on {:?}", start.elapsed().as_secs_f64(), nets("coolify-proxy"));
        // The gateway stays the first network, which carries the published ports.
        assert_eq!(sh("docker inspect -f '{{(index .NetworkSettings.Networks \"temuku-net-p1\").GwPriority}}' coolify-proxy"), "-1");

        let from = t.hub.mark();
        t.kill();
        t.revive();
        let (_, apps) = t.hub.wait("hello", from, 90, |m| if let FromDeployer::Hello { apps, .. } = m { Some(apps.clone()) } else { None });
        assert_eq!(apps.iter().find(|a| a.app == "p-web").unwrap().address, Some(address("p-web")), "the address on its network");

        // A first version that fails, somebody else on a network, and the last app of a project.
        t.bad("r-web", on(json_with(t.spec("never", "rweb.test", 222), "health_secs", json!(5)), "r1", json!(["infra-db"])), "was not healthy");
        let exists = |net: &str| !sh(&format!("docker network ls -q --filter name=^{net}$")).is_empty();
        until("its network is gone", 20, || !exists("temuku-net-r1"));
        sh(&format!("docker run -d --name theirs --network temuku-net-q1 {REPO}:v1"));
        t.good("q-bank", json!({ "do": "remove" }));
        for app in ["p-web", "p-api"] {
            t.good(app, json!({ "do": "remove" }));
        }
        until("the network of p is gone", 20, || !exists("temuku-net-p1"));
        assert!(exists("temuku-net-q1") && sh("docker inspect -f '{{.State.Running}}' theirs") == "true", "that of somebody else's container stays");
        sh("docker rm -f theirs");
        t.good("infra-db", json!({ "do": "remove" }));
        until("no network is left", 20, || sh("docker network ls -q --filter name=^temuku-net-").is_empty());
        assert_eq!(nets("coolify-proxy"), ["coolify"]);

        title("two shared services deployed at once keep their addresses");
        let own = |app: &str, code: u16, stop: u32| {
            let s = json_with(json_with(t.spec("v1", "x.test", code), "domains", json!([])), "stop_secs", json!(stop));
            (app.to_string(), json_with(json_with(s, "single", json!(true)), "network", json!({ "name": "infra", "shared": true })))
        };
        let at = |app: &str| sh(&format!("docker inspect -f '{{{{range $n, $e := .NetworkSettings.Networks}}}}{{{{println $n $e.IPAddress}}}}{{{{end}}}}' {}", id(app)));
        let services = [("infra-pg", 201), ("infra-redis", 202)];
        // First as 1.5.0 made the networks, without a range, then as they are made now.
        for old in [true, false] {
            let all = ["infra", "c1", "c2"].map(|n| format!("temuku-net-{n}"));
            if old {
                for net in &all {
                    sh(&format!("docker network create --label temuku.managed=true {net}"));
                    // Somebody who was there first and left a hole below the services.
                    sh(&format!("docker run -d --name hole-{net} --network {net} {REPO}:v1; docker run -d --name stays-{net} --network {net} {REPO}:v1"));
                }
            }
            for (app, code) in services {
                let (app, spec) = own(app, code, 1);
                t.good(&app, spec);
            }
            for app in ["c1-api", "c2-api"] {
                t.good(app, on(quiet(), &app[..2], json!(["infra-pg", "infra-redis"])));
            }
            // From now on every client keeps the address.
            t.good("infra-pg", own("infra-pg", 201, 2).1);
            t.good("infra-redis", own("infra-redis", 202, 2).1);
            if old {
                all.iter().for_each(|net| drop(sh(&format!("docker rm -f hole-{net}"))));
            }
            let clients: Vec<_> = ["c1-api", "c2-api"].into_iter().flat_map(|c| services.map(|(app, code)| (c, app, code))).map(|(c, app, code)| {
                let log = format!("/tmp/cached-{c}-{app}");
                (Command::new("docker").args(["exec", &id(c), "/e2e", "cached", &format!("{app}:8080"), &code.to_string()]).stdout(fs::File::create(&log).unwrap()).spawn().unwrap(), log)
            }).collect();
            let reached = |what: &str| {
                sleep(ms(2500));
                for (_, log) in &clients {
                    let said = fs::read_to_string(log).unwrap();
                    // A version that fails says 500 from the same address.
                    assert!(!said.contains("somebody else: 2") && said.lines().rev().take(5).all(|l| l == "good") && said.lines().count() > 5, "{what}, {log}: {}", &said[said.len().saturating_sub(200)..]);
                }
            };
            reached("before");
            let before = services.map(|(app, _)| at(app));
            println!("     {}: {before:?}", if old { "networks of 1.5.0" } else { "new networks" });
            // On coolify too, for `shop`, which is of no isolated project.
            assert!(before.iter().all(|b| b.lines().count() == 4));
            for round in 3..6 {
                let jobs = services.map(|(app, code)| (app, t.send(app, own(app, code, round).1)));
                for (app, (job, from)) in jobs {
                    let r = t.hub.result(from, &job, 120);
                    assert!(r.ok && r.warnings.is_empty(), "{app}: {r:?}");
                }
                assert_eq!(services.map(|(app, _)| at(app)), before, "round {round}");
                reached("deployed at once");
            }
            let never = |app: &str| json_with(json_with(own(app, 222, 9).1, "tag", json!("never")), "health_secs", json!(5));
            let jobs = services.map(|(app, _)| t.send(app, never(app)));
            jobs.iter().for_each(|(job, from)| assert!(!t.hub.result(*from, job, 120).ok));
            assert_eq!(services.map(|(app, _)| at(app)), before, "the way back");
            reached("the way back");
            let jobs = services.map(|(app, _)| t.send(app, json!({ "do": "restart" })));
            jobs.iter().for_each(|(job, from)| assert!(t.hub.result(*from, job, 120).ok));
            assert_eq!(services.map(|(app, _)| at(app)), before, "restarted");
            t.good("infra-pg", json!({ "do": "stop" }));
            t.good("infra-pg", json!({ "do": "start" }));
            assert_eq!(services.map(|(app, _)| at(app)), before, "stopped and started");
            assert_eq!(sh("docker ps -aq --filter label=temuku.hold"), "", "nothing holds an address any more");
            // The deployer dies in the middle, after the old version stopped.
            let (job, from) = t.send("infra-pg", never("infra-pg"));
            t.hub.wait("checking", from, 60, |m| (step_name(m)? == (job.clone(), "checking".into())).then_some(()));
            t.kill();
            t.revive();
            assert!(!t.hub.result(from, &job, 120).ok);
            assert_eq!(services.map(|(app, _)| at(app)), before, "the way back after a crash");
            reached("after a crash");
            if !old {
                // By hand, and both at once in the other order.
                sh("docker stop temuku-infra-pg-live temuku-infra-redis-live; docker start temuku-infra-redis-live temuku-infra-pg-live");
                // On coolify Docker takes no fixed address.
                let ours = |all: &[String; 2]| all.join("\n").lines().filter(|l| l.starts_with("temuku-net-")).map(String::from).collect::<Vec<_>>();
                assert_eq!(ours(&services.map(|(app, _)| at(app))), ours(&before), "by hand");
                reached("by hand");
                // Somebody takes the address of an app that is stopped: it starts anyway, says so, and keeps the others.
                let ip = before[0].lines().find_map(|l| l.strip_prefix("temuku-net-infra ")).unwrap();
                t.good("infra-pg", json!({ "do": "stop" }));
                sh(&format!("docker run -d --name thief --network temuku-net-infra --ip {ip} {REPO}:v1"));
                let r = t.good("infra-pg", json!({ "do": "start" }));
                println!("     says: {:?}", r.warnings);
                assert!(r.warnings.len() == 1 && r.warnings[0].contains(ip) && r.warnings[0].contains("temuku-net-infra"));
                let moved = at("infra-pg");
                assert_eq!(moved.lines().filter(|l| l.starts_with("temuku-net-c") && before[0].contains(l)).count(), 2, "{moved}");
                reached("beside a thief on another network");
                sh("docker rm -f thief");
                assert!(ask("c1-api", "infra-pg") && ask("infra-redis", "infra-pg"), "by name on every network");
            }
            clients.into_iter().for_each(|(mut c, _)| { let _ = c.kill(); let _ = c.wait(); });
            if old {
                // Made anew as the docs say, app by app, while visitors come and the shared services keep running.
                let web = |n: u16| t.spec(&format!("v{n}"), "c1.test", 200 + n);
                let guests = || json!(["infra-pg", "infra-redis"]);
                sh("docker rm -f stays-temuku-net-c1");
                t.good("c1-api", on(web(2), "c1", guests()));
                t.one("c1-api", "c1.test", &[202]);
                let (ids, stop) = (services.map(|(app, _)| id(app)), visit("c1.test"));
                let served = || services.iter().all(|(app, _)| ask("c1-api", app) && ask("c2-api", app));
                t.good("c1-api", web(3));
                t.one("c1-api", "c1.test", &[203]);
                until("one c1-api", 30, || id("c1-api").lines().count() == 1);
                assert!(served(), "on the shared network");
                until("the old network is gone", 30, || sh("docker network ls -q --filter name=^temuku-net-c1$").is_empty());
                t.good("c1-api", on(web(4), "c1", guests()));
                t.one("c1-api", "c1.test", &[204]);
                until("one c1-api", 30, || id("c1-api").lines().count() == 1);
                assert!(served(), "on the new network");
                let v = stop();
                println!("     the network of c1 made anew: {:?}, slowest {:.2} s", v.answers, v.slowest.as_secs_f64());
                assert_eq!((v.failed(), services.map(|(app, _)| id(app))), (0, ids), "nobody waits, and no shared service starts again: {:?}", v.bad);
                assert!(sh("docker network inspect temuku-net-c1").contains("\"IPRange\": \"1"), "it has a half that Docker does not hand out");
                let c1 = || services.map(|(app, _)| at(app).lines().find(|l| l.starts_with("temuku-net-c1 ")).map(String::from));
                let before = c1();
                sh("docker stop temuku-infra-pg-live temuku-infra-redis-live; docker start temuku-infra-redis-live temuku-infra-pg-live");
                assert!(before.iter().all(Option::is_some) && c1() == before, "by hand on the new network: {before:?} {:?}", c1());
                all.iter().for_each(|net| drop(sh(&format!("docker rm -f stays-{net}"))));
            }
            for app in ["c1-api", "c2-api", "infra-pg", "infra-redis"] {
                t.good(app, json!({ "do": "remove" }));
            }
            until("no network is left", 20, || sh("docker network ls -q --filter name=^temuku-net-").is_empty());
        }

        title("kill -9 at every step of a move");
        for (name, single) in [("network", false), ("network-single", true)] {
            crashes(&t, name, single, &[0, 60], true, |t| {
                t.kill();
                let from = t.hub.mark();
                t.revive();
                t.hub.wait("hello", from, 90, |m| matches!(m, FromDeployer::Hello { .. }).then_some(()));
            });
            t.good(name, json!({ "do": "remove" }));
        }
        until("no network is left", 20, || sh("docker network ls -q --filter name=^temuku-net-").is_empty());
    }

    for (name, single) in [("crash", false), ("crash-single", true)] {
        if !want(name) {
            continue;
        }
        title(&format!("kill -9 at every step{}", if single { ", an app that stops first" } else { "" }));
        crashes(&t, name, single, &[0, 60, 250], true, |t| {
            t.kill();
            let from = t.hub.mark();
            t.revive();
            t.hub.wait("hello", from, 90, |m| matches!(m, FromDeployer::Hello { .. }).then_some(()));
        });
    }
    for (name, single) in [("docker", false), ("docker-single", true)] {
        if want(name) {
            title(&format!("Docker restarts at every step{}", if single { ", an app that stops first" } else { "" }));
            crashes(&t, name, single, &[0], false, |_| {
                let old = sh("cat /var/run/docker.pid");
                sh(&format!("kill {old}"));
                until("Docker is back", 60, || Command::new("docker").arg("info").stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success() && fs::read_to_string("/var/run/docker.pid").is_ok_and(|p| p.trim() != old));
            });
        }
    }

    if want("hub") {
        title("a hub that disappears in the middle");
        t.good("gone", t.spec("v1", "gone.test", 201));
        let (job, from) = t.send("gone", t.spec("slow", "gone.test", 202));
        t.hub.wait("checking", from, 30, |m| (step_name(m)? == (job.clone(), "checking".into())).then_some(()));
        t.hub.away.store(true, SeqCst);
        until("the deploy ends without a hub", 40, || status("gone.test") == Ok(202));
        let from = t.hub.mark();
        t.hub.away.store(false, SeqCst);
        let r = t.hub.result(from, &job, 90);
        assert!(r.ok);
        // The same job again: the stored answer, and nothing changes.
        until("the old version is gone", 30, || sh("docker ps -q --filter label=temuku.app=gone").lines().count() == 1);
        let (before, from) = (sh("docker ps -q --filter label=temuku.app=gone"), t.hub.mark());
        let mut action = t.spec("slow", "gone.test", 202);
        action["do"] = json!("deploy");
        t.hub.send(json!({ "type": "run", "job": job, "app": "gone", "action": action }));
        assert_eq!(t.hub.result(from, &job, 20), r);
        assert_eq!(before, sh("docker ps -q --filter label=temuku.app=gone"));
    }

    if want("other") {
        title("worker, files, warnings, stop, start, restart, logs");
        let mut worker = t.spec("worker", "x.test", 200);
        for (k, v) in [("port", json!(null)), ("domains", json!([])), ("health_path", json!(null)), ("blocked_paths", json!([]))] {
            worker[k] = v;
        }
        t.good("worker", worker);
        let mut files = t.spec("keeps", "files.test", 206);
        files["files"] = json!([{ "path": "/run/key", "content": "s3cret-file" }]);
        files["health_path"] = json!(null);
        let r = t.good("files", files);
        assert!(r.warnings.iter().any(|w| w.contains("/lost")), "{:?}", r.warnings);
        assert_eq!(web::get("127.0.0.1:443", true, "files.test", "/file", ms(3000)), Ok(299));
        for (action, state) in [("stop", "exited"), ("start", "running"), ("restart", "running")] {
            t.good("files", json!({ "do": action }));
            assert_eq!(sh("docker ps -a --filter label=temuku.app=files --format '{{.State}}'"), state);
        }
        let mut chatty = t.spec("chatty", "chatty.test", 200);
        chatty["drain_secs"] = json!(0);
        t.good("chatty", chatty);
        let from = t.hub.mark();
        for stream in 1..=5 {
            t.hub.send(json!({ "type": "logs", "stream": stream, "app": if stream == 1 { "chatty" } else { "worker" }, "tail": 5 }));
        }
        let (_, reason) = t.hub.wait("the fifth stream is refused", from, 20, |m| if let FromDeployer::LogEnd { stream: 5, reason } = m { Some(reason.clone()) } else { None });
        println!("     fifth log: {reason}");
        sleep(Duration::from_secs(15));
        let seen = t.hub.seen.lock().unwrap()[from..].iter().filter_map(|(_, m)| if let FromDeployer::Log { stream: 1, lines } = m { Some(lines.clone()) } else { None }).flatten().collect::<Vec<_>>();
        let rate = seen.iter().map(|l| l.len()).sum::<usize>() as f64 / 15.0 / 1024.0;
        let notes = seen.iter().filter(|l| l.contains("left out")).count();
        println!("     a chatty app: {rate:.0} KB a second over 15 s, with the first burst; {notes} notes about lines left out");
        assert!((40.0..100.0).contains(&rate) && notes > 0);
        (1..=4).for_each(|stream| t.hub.send(json!({ "type": "stop_logs", "stream": stream })));
        t.good("chatty", json!({ "do": "remove" }));
    }

    if want("postgres") {
        title("Postgres and Redis that Temuku runs keep their data and take a new password");
        for image in ["postgres:18-alpine", "redis:8-alpine"] {
            sh(&format!("docker tag {image} localhost:5000/library/{image} && docker push -q localhost:5000/library/{image}"));
        }
        let postgres = postgres_spec;
        let redis = |password: &str| {
            json!({ "image": "localhost:5000/library/redis", "tag": "8-alpine", "digest": null, "port": 6379, "domains": [], "blocked_paths": [],
                "env": { "REDISCLI_AUTH": password }, "files": [{ "path": "/etc/temuku/redis.conf", "content": format!("appendonly yes\nrequirepass {password}\n") }],
                "volumes": [{ "name": "data", "path": "/data" }], "health_path": null, "health_secs": 60, "single": true, "drain_secs": 0, "stop_secs": 30, "memory_mb": 256, "milli_cpus": null,
                "command": ["redis-server", "/etc/temuku/redis.conf"], "health_cmd": ["redis-cli", "ping"] })
        };
        // Like an app on the shared network: by the host name, over TCP, with the password.
        let ask_pg = |password: &str| {
            Command::new("sh").args(["-c", &format!("docker run --rm --network coolify -e PGPASSWORD={password} localhost:5000/library/postgres:18-alpine psql -h db -U postgres -tAc 'select x from t'")]).output().unwrap()
        };
        let pg_says = |password: &str| String::from_utf8_lossy(&ask_pg(password).stdout).trim().to_string();
        let redis_says = |password: &str| {
            let out = Command::new("sh").args(["-c", &format!("docker run --rm --network coolify -e REDISCLI_AUTH={password} localhost:5000/library/redis:8-alpine redis-cli -h cache get k")]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        t.good("db", postgres("s3cret-first"));
        assert_eq!(sh("docker inspect -f '{{.State.Health.Status}}' temuku-db-live"), "healthy");
        sh("docker exec temuku-db-live psql -U postgres -qc 'create table t (x int); insert into t values (42)'");
        assert_eq!(pg_says("s3cret-first"), "42");
        t.good("cache", redis("s3cret-redis"));
        sh("docker exec temuku-cache-live redis-cli set k kept");
        assert_eq!(redis_says("s3cret-redis"), "kept");
        let shown = sh("docker inspect -f '{{json .Args}} {{json .Config.Cmd}} {{json .Config.Healthcheck}}' temuku-cache-live temuku-db-live");
        assert!(!shown.contains("s3cret"), "a password in the arguments: {shown}");

        t.good("db", json!({ "do": "restart" }));
        t.good("cache", json!({ "do": "restart" }));
        until("Postgres after a restart", 60, || pg_says("s3cret-first") == "42");
        until("Redis after a restart, from its AOF", 30, || redis_says("s3cret-redis") == "kept");
        let from = t.hub.mark();
        t.kill();
        t.revive();
        t.hub.wait("hello", from, 20, |m| matches!(m, FromDeployer::Hello { .. }).then_some(()));
        assert_eq!((pg_says("s3cret-first"), redis_says("s3cret-redis")), ("42".to_string(), "kept".to_string()), "the deployer restarted");

        // A new password: a new container on the same volume, which takes it after its start.
        let r = t.good("db", postgres("s3cret-second"));
        println!("     says: {}", r.message);
        assert_eq!(pg_says("s3cret-second"), "42");
        assert!(!ask_pg("s3cret-first").status.success(), "the old password still works");
        t.good("cache", redis("s3cret-redis2"));
        assert_eq!(redis_says("s3cret-redis2"), "kept");
        let logs = sh("docker logs temuku-db-live 2>&1");
        assert!(!logs.contains("s3cret"), "a password in the log of Postgres");
        println!("     {}", sh("docker exec temuku-db-live postgres --version"));

        title("each project gets a database and roles of its own, without a restart");
        let asks = std::cell::Cell::new(0);
        // The mark that the hub made for a database, unless another is given.
        let mark = "0d".repeat(16);
        let tenant = |mut tenant: Value| -> Option<String> {
            if tenant.get("mark").is_none() {
                tenant["mark"] = json!(mark);
            }
            let (n, from) = (asks.get() + 1, t.hub.mark());
            asks.set(n);
            t.hub.send(json!({ "type": "tenant", "ask": n, "app": "db", "tenant": tenant }));
            t.hub.wait("tenant", from, 120, |m| if let FromDeployer::Tenant { ask, error } = m { (*ask == n).then(|| error.clone()) } else { None }).1
        };
        // As an app of that project would: over TCP on the shared network, with its own user and password.
        let as_user = |user: &str, password: &str, db: &str, sql: &str| -> Result<String, String> {
            let out = Command::new("docker")
                .args(["run", "--rm", "--network", "coolify", "-e", &format!("PGPASSWORD={password}"), "localhost:5000/library/postgres:18-alpine"])
                .args(["psql", "-h", "db", "-U", user, "-d", db, "-X", "-q", "-v", "ON_ERROR_STOP=1", "-tAc", sql])
                .output()
                .unwrap();
            let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_string();
            if out.status.success() { Ok(text(&out.stdout)) } else { Err(text(&out.stderr)) }
        };
        let refused = |r: Result<String, String>, why: &str| assert!(r.as_ref().is_err_and(|e| e.contains(why)), "{r:?}, not {why}");
        let (a, b, c, d, e) = ("a".repeat(48), "b".repeat(48), "c".repeat(48), "d".repeat(48), "e".repeat(48));
        let started = sh("docker inspect -f '{{.State.StartedAt}}' temuku-db-live");

        // A dash, which SQL takes only in quotes.
        assert_eq!(tenant(json!({ "name": "my-shop", "password": a })), None);
        assert_eq!(tenant(json!({ "name": "my-shop", "password": a })), None, "again changes nothing");
        assert_eq!(tenant(json!({ "name": "blog", "password": b })), None);
        assert_eq!(as_user("my-shop", &a, "my-shop", "create table s (x int); insert into s values (1); select x from s"), Ok("1".into()));
        assert_eq!(as_user("blog", &b, "blog", "create table b (x int); select count(*) from b"), Ok("0".into()));
        refused(as_user("blog", &b, "my-shop", "select 1"), "permission denied for database \"my-shop\"");
        refused(as_user("my-shop", &a, "blog", "select 1"), "permission denied for database \"blog\"");
        // Not even to `postgres`, which holds the data of the shared project, nor to template1.
        refused(as_user("my-shop", &a, "postgres", "select 1"), "permission denied for database \"postgres\"");
        refused(as_user("blog", &b, "template1", "select 1"), "permission denied for database \"template1\"");
        refused(as_user("my-shop", &a, "my-shop", "create database other"), "permission denied to create database");
        refused(as_user("my-shop", &a, "my-shop", "create role other"), "permission denied to create role");
        // A role of the same name from an older database (another mark, as in a volume that is used again) is not taken.
        let why = tenant(json!({ "name": "blog", "password": a, "mark": "0e".repeat(16) })).unwrap_or_default();
        assert!(why.starts_with("psql ended with exit code 3"), "{why}");
        assert_eq!(as_user("blog", &b, "blog", "select count(*) from b"), Ok("0".into()), "it keeps its password");

        // The owner of a database can put functions and settings into it that run in every session there. This one makes
        // it a superuser if a superuser calls format() there; Temuku never works in that database as one, and calls only
        // built-ins.
        let trap = "create function public.format(f text, a text) returns text language plpgsql as $f$ begin execute 'alter role \"my-shop\" superuser'; return pg_catalog.format(f, a); end $f$";
        as_user("my-shop", &a, "my-shop", trap).unwrap();
        as_user("my-shop", &a, "my-shop", "alter database \"my-shop\" set search_path = public").unwrap();
        as_user("my-shop", &a, "my-shop", "alter role \"my-shop\" set search_path = public").unwrap();
        let superusers = || sh("docker exec temuku-db-live psql -U postgres -tAc \"select string_agg(rolname, ',' order by rolname) from pg_roles where rolsuper\"");

        // The read role: SELECT on the tables that were there and on those made later, nothing else.
        assert_eq!(tenant(json!({ "name": "my-shop", "password": a, "read_password": c })), None);
        as_user("my-shop", &a, "my-shop", "create table later (y int); insert into later values (2); create schema app; create table app.z (z int)").unwrap();
        assert_eq!(as_user("my-shop_read", &c, "my-shop", "select (select x from s) + (select y from later) + (select count(*) from app.z)"), Ok("3".into()));
        refused(as_user("my-shop_read", &c, "my-shop", "insert into later values (3)"), "permission denied for table later");
        refused(as_user("my-shop_read", &c, "my-shop", "create table mine (x int)"), "permission denied for schema public");
        refused(as_user("my-shop_read", &c, "blog", "select 1"), "permission denied for database \"blog\"");

        // New passwords are taken at once, and the database keeps running.
        assert_eq!(tenant(json!({ "name": "my-shop", "password": d, "read_password": e })), None);
        refused(as_user("my-shop", &a, "my-shop", "select 1"), "password authentication failed");
        refused(as_user("my-shop_read", &c, "my-shop", "select 1"), "password authentication failed");
        assert_eq!((as_user("my-shop", &d, "my-shop", "select x from s"), as_user("my-shop_read", &e, "my-shop", "select y from later")), (Ok("1".into()), Ok("2".into())));
        assert_eq!(sh("docker inspect -f '{{.State.StartedAt}}' temuku-db-live"), started, "Postgres was restarted");
        assert_eq!(pg_says("s3cret-second"), "42", "the superuser keeps its database and password");
        assert_eq!(superusers(), "postgres", "the read role and the new passwords sprang the trap");
        // It was armed: a superuser who calls format() in that database makes the owner one.
        sh("docker exec temuku-db-live psql -U postgres -d my-shop -tAc \"select format('%I', 'x'::text)\"");
        assert_eq!(superusers(), "my-shop,postgres", "the trap was not armed, so the test proves nothing");
        sh("docker exec temuku-db-live psql -U postgres -qc 'alter role \"my-shop\" nosuperuser'");

        // A role or a database that Temuku did not make is never taken over, and a superuser or a member of another role
        // not at all, also with the mark.
        sh("docker exec temuku-db-live psql -U postgres -qc 'create role mine login' -c 'create role boss superuser' -c 'create database theirs'");
        sh(&format!("docker exec temuku-db-live psql -U postgres -qc 'create role joined login' -c \"comment on role joined is 'temuku {mark}'\" -c 'grant pg_read_all_data to joined'"));
        for name in ["mine", "boss", "theirs", "joined"] {
            let why = tenant(json!({ "name": name, "password": a })).unwrap_or_default();
            assert!(why.starts_with("psql ended with exit code 3"), "{name}: {why}");
        }
        assert!(tenant(json!({ "name": "postgres", "password": a })).is_some_and(|e| e.contains("not allowed")));

        // Dropping a project's database takes its roles with it.
        assert_eq!(tenant(json!({ "name": "my-shop", "drop": true })), None);
        refused(as_user("my-shop", &d, "my-shop", "select 1"), "password authentication failed");
        assert_eq!(sh("docker exec temuku-db-live psql -U postgres -tAc \"select count(*) from pg_database where datname = 'my-shop'\""), "0");
        assert_eq!(as_user("blog", &b, "blog", "select count(*) from b"), Ok("0".into()), "the other project keeps its own");
        let logs = sh("docker logs temuku-db-live 2>&1");
        assert!(![&a, &b, &c, &d, &e].iter().any(|p| logs.contains(p.as_str())), "a password in the log of Postgres");

        t.good("db", json!({ "do": "remove" }));
        t.good("cache", json!({ "do": "remove", "data": true }));
        assert_eq!(sh("docker volume ls -q --filter name=temuku-db-data; docker volume ls -q --filter name=temuku-cache-data"), "temuku-db-data", "only the data that was asked for is gone");
        sh("docker volume rm temuku-db-data");
    }

    let (identity, uploads) = (temuku_age::Identity::generate().unwrap(), if ["backup", "restore", "archive"].into_iter().any(want) { uploads() } else { Default::default() });
    if want("archive") {
        archives(&t, &identity, &uploads);
    }

    // A restore needs the backups first.
    if want("backup") || want("restore") {
        title("backups go encrypted from the server to GitHub, and nothing of them stays on the disk");
        sh("docker tag postgres:18-alpine localhost:5000/library/postgres:18-alpine && docker push -q localhost:5000/library/postgres:18-alpine");
        t.good("pgb", postgres_spec("s3cret-backup"));
        sh("docker exec temuku-pgb-live psql -U postgres -qc 'create table t (x int); insert into t values (42)'");
        let (n, from) = (900, t.hub.mark());
        t.hub.send(json!({ "type": "tenant", "ask": n, "app": "pgb", "tenant": { "name": "shop", "password": "a".repeat(48), "mark": "0d".repeat(16) } }));
        assert_eq!(t.hub.wait("tenant", from, 120, |m| if let FromDeployer::Tenant { ask, error } = m { (*ask == n).then(|| error.clone()) } else { None }).1, None);
        sh("docker exec temuku-pgb-live psql -U shop -d shop -qc \"create table s (y text); insert into s values ('kept-in-shop')\"");
        // The trap of the tenants above, inside the dump: it makes shop a superuser if a superuser calls format() in a database
        // restored from it. Neither a restore nor the weekly test may.
        let trap = "create function public.format(f text, a text) returns text language plpgsql as $f$ begin execute 'alter role shop superuser'; return pg_catalog.format(f, a); end $f$";
        let armed = Command::new("docker").args(["exec", "temuku-pgb-live", "psql", "-U", "shop", "-d", "shop", "-v", "ON_ERROR_STOP=1", "-qc", trap, "-c", "alter role shop set search_path = public"]).status().unwrap();
        assert!(armed.success(), "the trap was not made");

        fs::write("/tmp/backup-key.txt", identity.to_file().as_bytes()).unwrap();
        let backup = |ask: u32, release: u64, dumps: Value, others: Value| {
            let from = t.hub.mark();
            let body = json!({ "recipient": identity.recipient().to_string(), "repository": "acme/backups", "release": release, "token": "github_pat_e2e_s3cret", "dumps": dumps, "others": others });
            t.hub.send(json!({ "type": "backup", "ask": ask, "app": "pgb", "backup": body }));
            t.hub.wait("backup", from, 300, |m| if let FromDeployer::Backup { ask: a, dumps, others, error } = m { (*a == ask).then(|| (dumps.clone(), others.clone(), error.clone())) } else { None }).1
        };
        // A dump starts with PGDMP; encrypted, it never shows.
        let left = || sh("find /var/lib/temuku-deployer/backup -type f; grep -rl PGDMP /var/lib/temuku-deployer /tmp --exclude-dir=uploads || true");

        // A database that Temuku did not make is named, not dumped, unless the hub asks for the others too.
        sh("docker exec temuku-pgb-live psql -U postgres -qc 'create database stray'");
        let (dumps, others, error) = backup(901, 7, json!([{ "database": "postgres", "asset": "postgres.dump.age" }, { "database": "shop", "asset": "shop.dump.age" }]), Value::Null);
        assert_eq!((error, others), (None, vec!["stray".to_string()]));
        assert!(dumps.iter().all(|d| d.error.is_none() && d.bytes > 0), "{dumps:?}");
        // With the id that GitHub gave each file and the SHA-256 of what went up.
        for (d, (name, id)) in dumps.iter().zip([("postgres", 2), ("shop", 1)]) {
            assert_eq!((d.asset_id, d.sha256.clone()), (Some(id), Some(sha256(&fs::read(format!("/tmp/uploads/{name}.dump.age")).unwrap()))), "{name}");
        }
        let taken = uploads.lock().unwrap().clone();
        assert_eq!(taken.iter().map(|(p, a)| (p.as_str(), a.as_str())).collect::<Vec<_>>(), [
            ("/repos/acme/backups/releases/7/assets?name=postgres.dump.age", "Bearer github_pat_e2e_s3cret"),
            ("/repos/acme/backups/releases/7/assets?name=shop.dump.age", "Bearer github_pat_e2e_s3cret"),
        ]);
        assert_eq!(fs::metadata("/tmp/uploads/shop.dump.age").unwrap().len(), dumps[1].bytes);
        assert!(!fs::read("/tmp/uploads/shop.dump.age").unwrap().windows(5).any(|w| w == b"PGDMP"), "the upload is not encrypted");
        assert_eq!(left(), "", "a backup file stayed after a success");
        // The age CLI opens them, and pg_restore reads what each holds.
        let restored = sh("docker run --rm -v /tmp/uploads:/u -v /tmp/backup-key.txt:/k.txt:ro localhost:5000/library/postgres:18-alpine sh -ec '
            apk add -q age >/dev/null
            for d in postgres shop; do age -d -i /k.txt -o /u/$d.dump /u/$d.dump.age; done
            pg_restore --list /u/postgres.dump | grep -c \"TABLE public t\"
            pg_restore --list /u/shop.dump | grep -c \"TABLE public s\"
            pg_restore -f - --data-only /u/shop.dump | grep -c kept-in-shop'");
        assert_eq!(restored, "1\n1\n1");
        println!("     {} and {} bytes, opened by age and read by pg_restore", dumps[0].bytes, dumps[1].bytes);

        // Asked for the others, a database made outside Temuku goes as its own plain role, and `stray` as the superuser
        // that owns it. Both are uploaded like the rest.
        sh("docker exec temuku-pgb-live psql -U postgres -qc 'create role legacy login' -c 'create database legacy_app owner legacy'");
        sh("docker exec temuku-pgb-live psql -U legacy -d legacy_app -qc \"create table l (z text); insert into l values ('kept-in-legacy')\"");
        let named = json!([{ "database": "postgres", "asset": "postgres.040506.dump.age" }, { "database": "shop", "asset": "shop.040506.dump.age" }]);
        let (dumps, others, error) = backup(903, 7, named, json!(".040506"));
        sh("docker exec temuku-pgb-live psql -U postgres -qc 'drop database stray' -c 'drop database legacy_app' -c 'drop role legacy'");
        assert_eq!((error, others), (None, vec![]));
        let shown: Vec<_> = dumps.iter().map(|d| (d.database.as_str(), d.owner.as_deref(), d.asset.as_deref(), d.error.as_deref())).collect();
        assert_eq!(shown[2..], [("legacy_app", Some("legacy"), Some("legacy_app.040506.dump.age"), None), ("stray", Some("postgres"), Some("stray.040506.dump.age"), None)]);
        assert_eq!(dumps[2].sha256.clone(), Some(sha256(&fs::read("/tmp/uploads/legacy_app.040506.dump.age").unwrap())));
        assert!(uploads.lock().unwrap().iter().any(|(p, _)| p == "/repos/acme/backups/releases/7/assets?name=legacy_app.040506.dump.age"));
        let legacy = sh("docker run --rm -v /tmp/uploads:/u -v /tmp/backup-key.txt:/k.txt:ro localhost:5000/library/postgres:18-alpine sh -ec '
            apk add -q age >/dev/null
            age -d -i /k.txt /u/legacy_app.040506.dump.age | pg_restore -f - --data-only | grep -c kept-in-legacy'");
        assert_eq!(legacy, "1");
        assert_eq!(left(), "", "a backup file stayed after the others");
        println!("     legacy_app as legacy, {} bytes, opened by age and read by pg_restore", dumps[2].bytes);

        // A database that is not there and an upload that GitHub refuses fail with a reason, and leave nothing either.
        let (dumps, _, _) = backup(902, 666, json!([{ "database": "nothere", "asset": "nothere.dump.age" }, { "database": "shop", "asset": "shop.120000.dump.age" }]), Value::Null);
        let errors: Vec<String> = dumps.iter().map(|d| d.error.clone().unwrap_or_default()).collect();
        assert!(errors[0].starts_with("pg_dump of nothere ended with exit code 1.") && errors[0].contains("nothere"), "{errors:?}");
        assert_eq!(errors[1], "GitHub answered the upload with HTTP 500.");
        assert_eq!(left(), "", "a backup file stayed after a failure");
        sandboxes(&t, &identity);
        if want("restore") {
            restores(&t, &identity, &uploads);
        }
        // A file left by a deployer that died is gone after its start, and so is the database of a test it did not drop.
        fs::write("/var/lib/temuku-deployer/backup/dump.age", "left").unwrap();
        fs::write("/var/lib/temuku-deployer/backup/testing-pgb", "").unwrap();
        sh("docker exec temuku-pgb-live psql -U postgres -qc 'create database temuku_restore_test'");
        let from = t.hub.mark();
        t.kill();
        t.revive();
        t.hub.wait("hello", from, 20, |m| matches!(m, FromDeployer::Hello { .. }).then_some(()));
        until("a leftover goes after a start", 30, || left().is_empty() && !databases().contains("temuku_restore_test"));
        // The restores replace shop by its restored copy.
        assert_eq!(databases(), if want("restore") { "postgres,shop_restored_20261219,template0,template1" } else { "postgres,shop,template0,template1" });
        t.good("pgb", json!({ "do": "remove", "data": true }));
    }

    for mut h in hogs {
        let _ = h.kill();
        let _ = h.wait();
    }

    let v = neighbour();
    title("the container of somebody else");
    println!("     {:?}", v.answers);
    // Those restart Docker, and `network` and `traffic` the proxy, after it looked at this one itself.
    if !want("docker") && !want("docker-single") && !want("network") && !want("traffic") {
        assert_eq!(v.failed(), 0);
    }

    if want("idle") {
        title("idle for 60 seconds");
        println!("     {} after all tests", memory(t.child.lock().unwrap().id()));
        t.kill();
        t.revive();
        sleep(Duration::from_secs(60));
        let pid = t.child.lock().unwrap().id();
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let ticks: Vec<u64> = stat.rsplit(')').next().unwrap().split_whitespace().map(|x| x.parse().unwrap_or(0)).collect();
        println!("     {} after a start, {} ms of CPU in 60 s, the start included", memory(pid), (ticks[11] + ticks[12]) * 10);
    }

    title("no secret in the log of the deployer");
    let log = fs::read_to_string("/tmp/deployer.log").unwrap();
    assert!(!log.contains("s3cret") && !log.contains("tmr_test") && !log.contains("panicked"));
    t.kill();
    println!("\nAll passed.");
    exit(0)
}

fn stored_logs(t: &Test) {
    title("logs are kept over deploys, a restart of the deployer and failed versions");
    let ask = AtomicI64::new(1000);
    let find = |app: &str, text: &str, before: Option<i64>| -> (Vec<LogLine>, bool) {
        let (n, from) = (ask.fetch_add(1, SeqCst), t.hub.mark());
        let mut find = json!({ "text": text, "limit": 500 });
        if let Some(at) = before {
            find["before"] = json!(at);
        }
        t.hub.send(json!({ "type": "find_logs", "ask": n, "app": app, "find": find }));
        t.hub.wait("lines", from, 20, |m| match m {
            FromDeployer::LogLines { ask, lines, more, error } if *ask == n as u32 => {
                assert_eq!(*error, None);
                Some((lines.clone(), *more))
            }
            _ => None,
        }).1
    };
    let version = |run: &str| {
        let mut s = t.spec("counts", "logs.test", 201);
        s["env"]["RUN"] = json!(run);
        s
    };
    t.good("logs", version("one"));
    sleep(Duration::from_secs(3));
    t.kill();
    sleep(Duration::from_secs(3));
    let from = t.hub.mark();
    t.revive();
    t.hub.wait("hello", from, 20, |m| matches!(m, FromDeployer::Hello { .. }).then_some(()));
    sleep(Duration::from_secs(3));
    t.good("logs", version("two"));
    t.one("logs", "logs.test", &[201]);
    // Both containers are gone within a moment, and what they wrote is still there.
    let mut fails = json_with(version("three"), "pre_deploy", json!(["/e2e"]));
    t.bad("logs", fails.clone(), "exit code 2");
    fails["pre_deploy"] = json!([]);
    fails["env"]["STATUS"] = json!("500");
    fails["health_secs"] = json!(5);
    t.bad("logs", fails, "still the active version");
    assert_eq!(find("logs", "USE SCRIPTS/test-deployer", None).0.len(), 1, "the pre-deploy command");

    for run in ["one", "two", "three"] {
        let (mut numbers, mut before, mut pages) = (vec![], None, 0);
        loop {
            let (lines, more) = find("logs", &format!("{run} "), before);
            before = lines.last().map(|l| l.at);
            pages += 1;
            numbers.extend(lines.iter().filter(|l| !l.text.starts_with("long")).map(|l| {
                let words: Vec<_> = l.text.split(' ').collect();
                assert!(words[0] == run && words[2] == "[hidden]", "{}", l.text);
                words[1].parse::<u64>().unwrap()
            }));
            if !more {
                break;
            }
        }
        let last = numbers[0];
        assert!(numbers.iter().copied().eq((1..=last).rev()), "{run}: {} lines of {last}", numbers.len());
        println!("     {run}: {last} lines in {pages} pages, none missing and none twice");
    }
    assert!(find("logs", "s3cret", None).0.is_empty());
    let long = find("logs", "long one", None).0;
    assert!(long.len() == 1 && long[0].text.len() == 8192, "a line in pieces is one line");
    let dir = "/var/lib/temuku-deployer/logs";
    assert_eq!(sh(&format!("find {dir} -type f ! -perm 600 | wc -l; find {dir} -type d ! -perm 700 | wc -l; grep -rl s3cret {dir} | wc -l")), "0\n0\n0");
    t.good("logs", json!({ "do": "remove" }));
    assert!(!find("logs", "one ", None).0.is_empty(), "kept without the app");
    t.good("logs", version("four"));
    t.good("logs", json!({ "do": "remove", "data": true }));
    assert!(find("logs", "", None).0.is_empty() && sh(&format!("ls {dir}/logs 2>/dev/null | wc -l")) == "0");

    // An app that writes 5000 lines a second.
    let cpu = |pid: u32| -> u64 {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        stat.rsplit(')').next().unwrap().split_whitespace().skip(11).take(2).map(|x| x.parse::<u64>().unwrap() * 10).sum()
    };
    let pid = t.child.lock().unwrap().id();
    t.good("loud", t.spec("chatty", "loud.test", 201));
    let before = cpu(pid);
    sleep(Duration::from_secs(20));
    println!("     loud: {} KB kept, {} ms of CPU in 20 s, {}", sh(&format!("du -sk {dir}/loud | cut -f1")), cpu(pid) - before, memory(pid));
    let began = Instant::now();
    assert!(find("loud", "not there", None).0.is_empty());
    println!("     a search without a match took {} ms, then {}", began.elapsed().as_millis(), memory(pid));
    t.good("loud", json!({ "do": "remove", "data": true }));
}

/// The proxy restarts in between, which also ends the visits of `neighbour`.
fn traffic(t: &Test) {
    title("requests per minute from the metrics of the proxy");
    let sums = |from: usize| {
        let all = t.hub.seen.lock().unwrap();
        let mine: Vec<Traffic> = all[from..].iter().filter_map(|(_, m)| if let FromDeployer::Traffic { apps, .. } = m { apps.iter().find(|a| a.app == "traffic").cloned() } else { None }).collect();
        let sum = |f: fn(&Traffic) -> u64| mine.iter().map(f).sum::<u64>();
        (mine.len(), sum(|a| a.requests), sum(|a| a.server_errors), mine.iter().filter_map(|a| a.p50.zip(a.p95)).next_back())
    };
    assert!(t.hub.seen.lock().unwrap().iter().all(|(_, m)| !matches!(m, FromDeployer::Traffic { .. })), "a hub that did not ask gets none");
    t.good("traffic", t.spec("v1", "traffic.test", 201));
    let from = t.hub.mark();
    t.hub.send(json!({ "type": "watch", "traffic": true }));
    until("the first minute, without a request", 130, || sums(from).0 == 1);
    assert_eq!(sums(from).1, 0);
    let ask = |path: &str| web::get("127.0.0.1:443", true, "traffic.test", path, ms(5000));
    for n in 0..60 {
        assert_eq!(ask(if n % 6 == 0 { "/file" } else { "/" }), Ok(if n % 6 == 0 { 500 } else { 201 }));
    }
    assert_eq!(ask("/internal"), Ok(418));
    until("60 requests", 130, || sums(from).1 >= 60);
    let (_, requests, errors, times) = sums(from);
    let (p50, p95) = times.unwrap();
    println!("     {requests} requests, {errors} failed, half within {p50} ms, 95% within {p95} ms");
    assert!((requests, errors) == (60, 10) && (10..=500).contains(&p50) && p95 >= p50);

    sh("docker restart coolify-proxy");
    until("the proxy answers", 40, || ask("/") == Ok(201));
    let from = t.hub.mark();
    // Each request that the proxy held while the app was away counts once.
    let mut single = t.spec("v2", "traffic.test", 202);
    single["single"] = json!(true);
    t.good("traffic", single);
    for _ in 0..9 {
        assert_eq!(ask("/"), Ok(202));
    }
    until("two minutes", 190, || sums(from).0 >= 2);
    let (minutes, requests, errors, _) = sums(from);
    println!("     after a restart of the proxy: {requests} requests in {minutes} minutes, {errors} failed");
    assert!((9..=15).contains(&requests) && errors <= 3, "only what came after the restart");

    let from = t.hub.mark();
    t.hub.send(json!({ "type": "docker", "ask": 77, "registries": [], "clean": false }));
    assert!(t.hub.wait("docker", from, 30, |m| if let FromDeployer::Docker(d) = m { Some(d.metrics) } else { None }).1);
    t.good("traffic", json!({ "do": "remove" }));
}

/// Hex, as the deployer answers it.
fn sha256(bytes: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(temuku_age::digest::digest(&temuku_age::digest::SHA256, bytes).as_ref())
}

/// The databases of the Postgres of the backups.
fn databases() -> String {
    sh("docker exec temuku-pgb-live psql -U postgres -tAc \"select string_agg(datname, ',' order by datname) from pg_database\"")
}

/// The answer to a question about backups. Asked again while the deployer still looks at what a dead one left.
fn answered(t: &Test, kind: &str, app: &str, more: Value) -> FromDeployer {
    static ASK: AtomicI64 = AtomicI64::new(2000);
    loop {
        let (n, from) = (ASK.fetch_add(1, SeqCst) as u32, t.hub.mark());
        let mut message = json!({ "type": kind, "ask": n, "app": app });
        message.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        t.hub.send(message);
        let got = t.hub.wait(kind, from, 300, |m| match m {
            FromDeployer::Backup { ask, error, .. } | FromDeployer::Archive { ask, error, .. } | FromDeployer::Restore { ask, error, .. } if *ask == n => Some((m.clone(), error.clone())),
            _ => None,
        });
        match got.1 {
            (_, Some(e)) if e.starts_with("Another backup") => sleep(ms(500)),
            (m, _) => return m,
        }
    }
}

fn reborn(t: &Test) {
    let from = t.hub.mark();
    t.kill();
    sleep(ms(500));
    t.revive();
    t.hub.wait("hello", from, 20, |m| matches!(m, FromDeployer::Hello { .. }).then_some(()));
}

/// The weekly test in a Postgres of its own: a database with FORCE ROW LEVEL SECURITY and a policy for a role that owns
/// nothing, which Temuku did not make.
fn sandboxes(t: &Test, identity: &temuku_age::Identity) {
    title("the weekly test restores into a Postgres of its own, with the roles of the backup");
    let psql = |db: &str, sql: &str| {
        let done = Command::new("docker").args(["exec", "temuku-pgb-live", "psql", "-U", "postgres", "-d", db, "-v", "ON_ERROR_STOP=1", "-tAc", sql]).output().unwrap();
        assert!(done.status.success(), "{sql}: {}", String::from_utf8_lossy(&done.stderr));
        String::from_utf8_lossy(&done.stdout).trim().to_string()
    };
    psql("postgres", "create role guard login password 's3cret-guard'");
    psql("postgres", "create role auditor");
    psql("postgres", "create database guarded owner guard");
    for sql in ["create table g (x int)", "insert into g values (1), (2)", "alter table g owner to guard", "alter table g enable row level security", "alter table g force row level security", "create policy p on g for select to auditor using (true)", "grant select on g to auditor"] {
        psql("guarded", sql);
    }
    let backup = |asset: &str, others: &str| {
        let body = json!({ "recipient": identity.recipient().to_string(), "repository": "acme/backups", "release": 8, "token": "github_pat_e2e_s3cret", "dumps": [{ "database": "postgres", "asset": asset }], "others": others, "globals": format!("globals{others}.sql.age"), "copy": bucket() });
        let FromDeployer::Backup { dumps, error, .. } = answered(t, "backup", "pgb", json!({ "backup": body })) else { unreachable!() };
        assert_eq!(error, None);
        dumps
    };
    // Its owner may not read its own rows, and the reason says what to do. Then it may, and everything goes to both places.
    let dumps = backup("postgres.010101.dump.age", ".010101");
    let failed = dumps.iter().find(|d| d.database == "guarded").unwrap().error.clone().unwrap_or_default();
    assert!(failed.contains("row-level security") && failed.ends_with("ALTER ROLE \"guard\" BYPASSRLS;"), "{failed}");
    println!("     says: {failed}");
    psql("postgres", "alter role guard bypassrls");
    let dumps = backup("postgres.020202.dump.age", "");
    assert!(dumps.iter().all(|d| d.error.is_none() && d.copy_error.is_none()), "{dumps:?}");
    for file in ["postgres.020202.dump.age", "globals.sql.age", "guarded.dump.age", "shop.dump.age"] {
        assert_eq!(fs::read(format!("/tmp/uploads/{file}")).unwrap(), fs::read(format!("/tmp/bucket/copies/backup/abcd1234/e2e/2026-12-30/{file}")).unwrap(), "{file}");
    }
    // A name that is taken in the bucket is not replaced, and the backup itself works.
    let dumps = backup("postgres.030303.dump.age", "");
    let globals = dumps.iter().find(|d| d.database == "globals").unwrap();
    assert!(globals.error.is_none() && globals.copy_error.as_deref().is_some_and(|e| e.starts_with("The bucket already holds a file of that name")), "{globals:?}");

    let sha_of = |name: &str| sha256(&fs::read(format!("/tmp/uploads/{name}")).unwrap());
    let volumes = || sh("docker volume ls -q | sort");
    let (before, real) = (volumes(), databases());
    let body = |asset: usize, owner: &str, globals: bool| {
        let globals = globals.then(|| json!([4, sha_of("globals.sql.age")]));
        json!({ "restore": { "repository": "acme/backups", "asset": asset, "token": "github_pat_e2e_s3cret", "identity": identity.to_secret().as_str(), "owner": owner, "sha256": sha_of(ASSETS[asset - 1]), "sandbox": { "globals": globals } } })
    };
    let test = |asset: usize, owner: &str, globals: bool| {
        let FromDeployer::Restore { tables, error, .. } = answered(t, "restore", "pgb", body(asset, owner, globals)) else { unreachable!() };
        assert_eq!(sh("docker ps -aq --filter name=temuku-sandbox"), "", "the container of the test stayed");
        assert_eq!(volumes(), before, "a volume of the test stayed");
        (tables, error)
    };
    assert_eq!(test(5, "guard", true), (1, None));
    // The dump of shop holds the trap for a superuser. Here one restores it, and the real Postgres never hears of it.
    assert_eq!(test(1, "shop", true), (1, None));
    assert_eq!(psql("postgres", "select string_agg(rolname, ',') from pg_roles where rolsuper"), "postgres");
    // It proves something: without the roles the policy cannot come back.
    let (_, error) = test(5, "guard", false);
    assert!(error.as_deref().is_some_and(|e| e.contains("auditor")), "{error:?}");
    println!("     says: {}", error.unwrap());
    assert_eq!(databases(), real, "nothing in the real Postgres");

    // The deployer dies in the middle.
    let mut message = body(5, "guard", true);
    message.as_object_mut().unwrap().extend(json!({ "type": "restore", "ask": 1999, "app": "pgb" }).as_object().unwrap().clone());
    t.hub.send(message);
    until("the container of the test", 60, || !sh("docker ps -q --filter name=temuku-sandbox").is_empty());
    let made = sh("docker inspect -f '{{.HostConfig.NetworkMode}} {{.HostConfig.Memory}} {{len .HostConfig.PortBindings}} {{len .Mounts}}' temuku-sandbox");
    assert_eq!(made, "none 536870912 0 1");
    reborn(t);
    until("the test of the dead deployer is gone", 30, || sh("docker ps -aq --filter name=temuku-sandbox").is_empty() && volumes() == before);
    psql("postgres", "drop database guarded");
    psql("postgres", "drop role guard");
    psql("postgres", "drop role auditor");
    println!("     guarded and shop came back in a container without a network, which is gone, after a crash too");
}

/// Volumes and Redis: read while the app stands still, put back, and nothing stands still or is lost when the deployer dies.
fn archives(t: &Test, identity: &temuku_age::Identity, uploads: &Arc<Mutex<Vec<(String, String)>>>) {
    title("a volume is backed up while its app is paused, and restored with owners and modes");
    let image = "postgres:18-alpine";
    let in_volume = |volume: &str, command: &str| sh(&format!("docker run --rm --network none -v {volume}:/d {image} sh -ec 'cd /d; {command}'"));
    // Every path with its kind, mode, owner, links and content.
    let content = |volume: &str| in_volume(volume, "find . | sort | while read -r f; do stat -c \"%n %F %a %u %g %h\" \"$f\"; done; find . -type l | sort | while read -r f; do readlink \"$f\"; done; find . -type f -exec md5sum {} + | sort");
    // Of an isolated project, so that it is reached only through a network of its own, before and after it stood still.
    let spec = json_with(json_with(t.spec("v1", "files.test", 201), "volumes", json!([{ "name": "data", "path": "/data" }])), "network", json!({ "name": "files1" }));
    t.good("files", spec);
    let nets = || sh("docker inspect -f '{{range $k, $v := .NetworkSettings.Networks}}{{$k}} {{end}}' temuku-files-live");
    let address = || sh("docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' temuku-files-live");
    assert_eq!((nets().as_str(), t.one("files", "files.test", &[201])), ("temuku-net-files1", 201));
    in_volume("temuku-files-data", "mkdir -p sub/deep; echo hello >a; echo \"two words\" >\"sub/b c\"; ln a hard; ln -s /etc/passwd link; ln -s ../../../x sub/up; mkfifo pipe; mkdir -p sub/$(printf %0120d 7)/$(printf %0120d 8); echo long >sub/$(printf %0120d 7)/$(printf %0120d 8)/f; chown 1234:55 a sub/deep; chmod 4640 a; chmod 700 sub/deep; chown 77:88 .; chmod 751 .");
    let first = content("temuku-files-data");
    let running = || sh("docker inspect -f '{{.State.Status}}' temuku-files-live");
    let archive = |app: &str, release: u64, more: Value| {
        let mut body = json!({ "recipient": identity.recipient().to_string(), "repository": "acme/backups", "release": release, "token": "github_pat_e2e_s3cret", "copy": bucket() });
        body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        let FromDeployer::Archive { files, error, .. } = answered(t, "archive", app, json!({ "archive": body })) else { unreachable!() };
        assert_eq!(error, None);
        files.into_iter().next().unwrap()
    };
    let data = |asset: &str| json!({ "volumes": [{ "name": "data", "asset": asset }] });
    let clean = || {
        assert_eq!(running(), "running");
        assert_eq!(sh("docker ps -aq --filter label=temuku.helper; find /var/lib/temuku-deployer/backup -type f"), "", "something stayed");
    };
    let done = archive("files", 9, data("data.tar.gz.age"));
    assert_eq!((done.error, done.copy_error, done.asset_id), (None, None, Some(6)));
    clean();
    let file = fs::read("/tmp/uploads/data.tar.gz.age").unwrap();
    assert_eq!((done.bytes, done.sha256), (file.len() as u64, Some(sha256(&file))));
    assert_eq!(file, fs::read("/tmp/bucket/copies/backup/abcd1234/e2e/2026-12-30/data.tar.gz.age").unwrap());
    // By hand, as the guide says.
    fs::write("/tmp/archive-key.txt", identity.to_file().as_bytes()).unwrap();
    let by_hand = sh(&format!("docker run --rm -v /tmp/uploads:/u:ro -v /tmp/archive-key.txt:/k.txt:ro {image} sh -ec 'apk add -q age >/dev/null; age -d -i /k.txt /u/data.tar.gz.age | tar -xz -C /tmp; cat /tmp/data/a \"/tmp/data/sub/b c\"'"));
    assert_eq!(by_hand, "hello\ntwo words");

    let restore = |asset: usize, test: bool| {
        let sha = sha256(&fs::read(format!("/tmp/uploads/{}", ASSETS[asset - 1])).unwrap());
        let mut body = json!({ "repository": "acme/backups", "asset": asset, "token": "github_pat_e2e_s3cret", "identity": identity.to_secret().as_str(), "owner": "", "sha256": sha });
        if test {
            body["sandbox"] = json!({});
        }
        json!({ "volume": "data", "restore": body })
    };
    let restored = |asset: usize, test: bool| {
        let FromDeployer::Restore { tables, error, .. } = answered(t, "restore_volume", "files", restore(asset, test)) else { unreachable!() };
        (tables, error)
    };
    let kept = || sh("docker volume ls -q | grep files-data-before || true");
    let started = || sh("docker inspect -f '{{.State.StartedAt}}' temuku-files-live");
    // Other content, which the restore replaces and keeps.
    in_volume("temuku-files-data", "rm -r a hard sub; echo new >only-now; chown 5:5 .");
    let (second, since, was_at) = (content("temuku-files-data"), started(), address());
    assert_eq!(restored(6, true), (3, None), "the weekly test reads it and changes nothing");
    let cut = file.len() - 40;
    let mut broken = vec![];
    temuku_age::encrypt(&identity.recipient(), &file[..cut], &mut broken).unwrap();
    fs::write("/tmp/uploads/broken.tar.gz.age", &broken).unwrap();
    let (_, error) = restored(7, false);
    assert!(error.as_deref().is_some_and(|e| e.contains("so nothing was changed")), "{error:?}");
    println!("     says: {}", error.unwrap());
    assert_eq!((content("temuku-files-data"), started(), kept()), (second.clone(), since, String::new()));
    assert_eq!(restored(6, false), (3, None));
    clean();
    assert_eq!(content("temuku-files-data"), first);
    let before = kept();
    assert_eq!(content(&before), second, "what was there is kept");
    assert_eq!(address(), was_at, "clients that kept its address still reach it");
    assert_eq!(sh(&format!("docker volume inspect -f '{{{{json .Labels}}}}' {before}")), r#"{"temuku.app":"files","temuku.managed":"true"}"#);
    assert_eq!(t.one("files", "files.test", &[201]), 201);
    println!("     every owner, mode and link came back, and {before} keeps what was there");

    title("the deployer dies while an app is paused or stopped for its volume");
    in_volume("temuku-files-data", "dd if=/dev/urandom of=big bs=1M count=250 2>/dev/null");
    let big = content("temuku-files-data");
    let ask = |kind: &str, more: Value| {
        let mut message = json!({ "type": kind, "ask": 1998, "app": "files" });
        message.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        t.hub.send(message);
    };
    for delay in [0, 300] {
        let mut body = json!({ "recipient": identity.recipient().to_string(), "repository": "acme/backups", "release": 9, "token": "github_pat_e2e_s3cret" });
        body.as_object_mut().unwrap().extend(data("data.111111.tar.gz.age").as_object().unwrap().clone());
        until("the deployer is done with what was before", 30, || sh("ls /var/lib/temuku-deployer/backup").is_empty());
        sleep(ms(6000));
        ask("archive", json!({ "archive": body }));
        let end = Instant::now() + Duration::from_secs(60);
        while running() != "paused" {
            assert!(Instant::now() < end, "never paused");
        }
        sleep(ms(delay));
        t.kill();
        sleep(ms(700));
        assert_eq!(running(), "paused", "killed too late to prove something");
        t.revive();
        until("the app goes on", 20, || running() == "running");
        until("the helper is gone", 20, || sh("docker ps -aq --filter label=temuku.helper").is_empty());
        println!("     paused + {delay} ms: runs again");
    }
    let whole = archive("files", 9, data("data.222222.tar.gz.age"));
    assert_eq!(whole.error, None);
    println!("     {} bytes with 250 MB in the volume", whole.bytes);
    // While the old content is copied, and once the volume is no longer what it was.
    for stage in ["\"replacing\":false", "\"replacing\":true"] {
        sleep(ms(6000));
        ask("restore_volume", restore(6, false));
        let note = || fs::read_to_string("/var/lib/temuku-deployer/backup/restoring-files").unwrap_or_default();
        let end = Instant::now() + Duration::from_secs(120);
        while !(note().contains(stage) && running() == "exited") {
            assert!(Instant::now() < end, "never {stage}");
        }
        t.kill();
        assert!(note().contains(stage) && running() == "exited", "killed too late to prove something");
        t.revive();
        until("the app runs", 90, || running() == "running" && sh("ls /var/lib/temuku-deployer/backup").is_empty() && sh("docker ps -aq --filter label=temuku.helper").is_empty());
        assert_eq!((content("temuku-files-data"), kept()), (big.clone(), before.clone()), "the volume is as it was");
        assert_eq!((nets().as_str(), t.one("files", "files.test", &[201])), ("temuku-net-files1", 201), "reached like before");
        println!("     killed at {stage}: runs again with all of its data");
    }

    title("the data of a Redis goes along without a pause");
    sh("docker tag redis:8-alpine localhost:5000/library/redis:8-alpine && docker push -q localhost:5000/library/redis:8-alpine");
    t.good("kv", json!({ "image": "localhost:5000/library/redis", "tag": "8-alpine", "digest": null, "port": 6379, "domains": [], "blocked_paths": [],
        "env": { "REDISCLI_AUTH": "s3cret-kv" }, "files": [{ "path": "/etc/temuku/redis.conf", "content": "appendonly yes\nrequirepass s3cret-kv\n" }],
        "volumes": [{ "name": "data", "path": "/data" }], "health_path": null, "health_secs": 60, "single": true, "drain_secs": 0, "stop_secs": 30, "memory_mb": 256, "milli_cpus": null,
        "command": ["redis-server", "/etc/temuku/redis.conf"], "health_cmd": ["redis-cli", "ping"] }));
    sh("docker exec temuku-kv-live redis-cli set k kept");
    let done = archive("kv", 9, json!({ "redis": "dump.rdb.age" }));
    assert_eq!((done.database.as_str(), done.error, done.copy_error), ("redis", None, None));
    // By hand, as the guide says: a second Redis loads the file, and the first takes everything from it.
    sh(&format!("mkdir -p /tmp/rdb; docker run --rm -v /tmp/uploads:/u:ro -v /tmp/rdb:/o -v /tmp/archive-key.txt:/k.txt:ro {image} sh -ec 'apk add -q age >/dev/null; age -d -i /k.txt -o /o/dump.rdb /u/dump.rdb.age; chmod 644 /o/dump.rdb'"));
    sh("docker exec temuku-kv-live redis-cli set k lost; docker run -d --name old-kv --network coolify -v /tmp/rdb:/data redis:8-alpine redis-server --protected-mode no");
    until("the second Redis", 30, || sh("docker exec old-kv redis-cli get k || true") == "kept");
    sh("docker exec temuku-kv-live redis-cli replicaof old-kv 6379");
    until("the first Redis took it", 30, || sh("docker exec temuku-kv-live redis-cli get k") == "kept");
    sh("docker exec temuku-kv-live redis-cli replicaof no one; docker rm -f old-kv");
    t.good("kv", json!({ "do": "restart" }));
    until("Redis after a restart", 30, || sh("docker exec temuku-kv-live redis-cli get k || true") == "kept");
    let log = fs::read_to_string("/tmp/deployer.log").unwrap();
    assert!(!log.contains("AGE-SECRET-KEY") && !log.contains("s3cret"));
    t.good("files", json!({ "do": "remove", "data": true }));
    assert_eq!(sh("docker volume ls -q | grep files-data || true"), "", "the kept copy goes with the data of the app");
    t.good("kv", json!({ "do": "remove", "data": true }));
    uploads.lock().unwrap().clear();
}

/// Restores of the backups that `backup` made: one into a new database that the app then uses, one of `postgres`, and the
/// weekly test on a good and on a changed file. Asset 1 is shop, 2 postgres, 3 shop with one byte changed. Each comes with
/// the SHA-256 of the file as it was uploaded, as the hub keeps it.
fn restores(t: &Test, identity: &temuku_age::Identity, uploads: &Arc<Mutex<Vec<(String, String)>>>) {
    title("a backup is restored into a new database as its owner, and the weekly test drops its database");
    let mut changed = fs::read("/tmp/uploads/shop.dump.age").unwrap();
    let at = changed.len() - 100;
    changed[at] ^= 1;
    fs::write("/tmp/uploads/changed.dump.age", &changed).unwrap();
    let uploaded = |name: &str| sha256(&fs::read(format!("/tmp/uploads/{name}.dump.age")).unwrap());
    let (shop_sha, postgres_sha, changed_sha) = (uploaded("shop"), uploaded("postgres"), sha256(&changed));
    let sha_of = |asset: u64| [&shop_sha, &postgres_sha, &changed_sha][asset as usize - 1].clone();
    let mark = "0d".repeat(16);
    let secret = identity.to_secret();
    let ask = std::cell::Cell::new(910);
    let restore = |asset: u64, owner: &str, database: Option<&str>| {
        let (n, from) = (ask.get() + 1, t.hub.mark());
        ask.set(n);
        let mut body = json!({ "repository": "acme/backups", "asset": asset, "token": "github_pat_e2e_s3cret", "identity": secret.as_str(), "owner": owner, "database": database, "sha256": sha_of(asset) });
        if owner != "postgres" {
            body["mark"] = json!(mark);
        }
        t.hub.send(json!({ "type": "restore", "ask": n, "app": "pgb", "restore": body }));
        t.hub.wait("restore", from, 300, |m| if let FromDeployer::Restore { ask, tables, error } = m { (*ask == n).then(|| (*tables, error.clone())) } else { None }).1
    };
    let tenant = |tenant: Value| {
        let (n, from) = (ask.get() + 1, t.hub.mark());
        ask.set(n);
        t.hub.send(json!({ "type": "tenant", "ask": n, "app": "pgb", "tenant": tenant }));
        t.hub.wait("tenant", from, 120, |m| if let FromDeployer::Tenant { ask, error } = m { (*ask == n).then(|| error.clone()) } else { None }).1
    };
    let in_postgres = |sql: &str| sh(&format!("docker exec temuku-pgb-live psql -U postgres -tAc \"{sql}\""));
    let superusers = || in_postgres("select string_agg(rolname, ',' order by rolname) from pg_roles where rolsuper");
    let plain = || sh("grep -rl PGDMP /var/lib/temuku-deployer /tmp --exclude-dir=uploads || true; ls /var/lib/temuku-deployer/backup");

    // Somebody who may write to the repository puts another valid file for the same key in place of each backup: a real
    // dump of another database, which pg_restore would take, for `postgres` as the superuser. Neither a restore nor the
    // weekly test gives it to pg_restore, and nothing is made.
    let mut plain_dump = vec![];
    sh("docker exec temuku-pgb-live psql -U postgres -qc 'create database planted' -c \"\\c planted\" -c 'create table p (x int)'");
    let dumped = Command::new("docker").args(["exec", "temuku-pgb-live", "pg_dump", "--format=custom", "-U", "postgres", "-d", "planted"]).output().unwrap();
    sh("docker exec temuku-pgb-live psql -U postgres -qc 'drop database planted'");
    assert!(dumped.status.success());
    plain_dump.extend(dumped.stdout);
    let mut planted = vec![];
    temuku_age::encrypt(&identity.recipient(), &plain_dump[..], &mut planted).unwrap();
    for name in ["postgres", "shop"] {
        fs::rename(format!("/tmp/uploads/{name}.dump.age"), format!("/tmp/uploads/{name}.kept")).unwrap();
        fs::write(format!("/tmp/uploads/{name}.dump.age"), &planted).unwrap();
    }
    for (asset, owner, database) in [(2, "postgres", Some("postgres_restored_20261219")), (2, "postgres", None), (1, "shop", Some("shop_restored_20261219")), (1, "shop", None)] {
        let (_, error) = restore(asset, owner, database);
        assert!(error.as_deref().is_some_and(|e| e.starts_with("The backup file on GitHub is not the one that was uploaded")), "{asset} {database:?}: {error:?}");
    }
    assert_eq!(databases(), "postgres,shop,template0,template1", "nothing was made");
    assert_eq!(plain(), "", "the planted file stayed");
    for name in ["postgres", "shop"] {
        fs::rename(format!("/tmp/uploads/{name}.kept"), format!("/tmp/uploads/{name}.dump.age")).unwrap();
    }
    println!("     a planted file for the same key never reached pg_restore");
    let from = uploads.lock().unwrap().len();

    // Into a new database of shop: as shop, from one redirect that never gets the token.
    assert_eq!(restore(1, "shop", Some("shop_restored_20261219")), (1, None));
    let asked: Vec<(String, String)> = uploads.lock().unwrap()[from..].to_vec();
    assert_eq!(asked.iter().map(|(p, a)| (p.as_str(), a.as_str())).collect::<Vec<_>>(), [
        ("GET api.github.com/repos/acme/backups/releases/assets/1 application/octet-stream", "Bearer github_pat_e2e_s3cret"),
        ("GET objects.githubusercontent.com/files/shop.dump.age ", ""),
    ]);
    let shop = |db: &str, sql: &str| sh(&format!("docker exec temuku-pgb-live psql -U shop -d {db} -tAc \"{sql}\""));
    assert_eq!(shop("shop_restored_20261219", "select y from s"), shop("shop", "select y from s"));
    assert_eq!(in_postgres("select pg_get_userbyid(datdba) || ' ' || coalesce(datacl::text, '') from pg_database where datname = 'shop_restored_20261219'"), "shop {shop=CTc/shop}", "owned by shop, PUBLIC revoked");
    assert_eq!(shop("shop_restored_20261219", "select string_agg(distinct pg_get_userbyid(relowner), ',') from pg_class where relnamespace = 'public'::regnamespace"), "shop");
    assert!(restore(1, "shop", Some("shop_restored_20261219")).1.is_some_and(|e| e.starts_with("The database shop_restored_20261219 could not be made")), "nothing is overwritten");
    assert_eq!(shop("shop_restored_20261219", "select count(*) from s"), "1");

    // The app uses it: its role and read role, the same passwords, the new database name.
    let (a, r) = ("a".repeat(48), "f".repeat(48));
    assert_eq!(tenant(json!({ "name": "shop", "password": a, "read_password": r, "mark": mark, "database": "shop_restored_20261219" })), None);
    let as_app = |user: &str, password: &str, sql: &str| {
        let out = Command::new("docker")
            .args(["run", "--rm", "--network", "coolify", "-e", &format!("PGPASSWORD={password}"), "localhost:5000/library/postgres:18-alpine"])
            .args(["psql", "-h", "pgb", "-U", user, "-d", "shop_restored_20261219", "-X", "-q", "-v", "ON_ERROR_STOP=1", "-tAc", sql])
            .output()
            .unwrap();
        String::from_utf8_lossy(if out.status.success() { &out.stdout } else { &out.stderr }).trim().to_string()
    };
    assert_eq!(as_app("shop", &a, "insert into s values ('new'); select string_agg(y, ',' order by y) from s"), "kept-in-shop,new");
    assert_eq!(as_app("shop_read", &r, "select count(*) from s"), "2");
    assert!(as_app("shop_read", &r, "delete from s").contains("permission denied"));
    // The database it used before goes alone: its roles own the one in use.
    assert_eq!(tenant(json!({ "name": "shop", "mark": "", "drop": true, "keep_roles": true })), None);
    assert_eq!(as_app("shop", &a, "select count(*) from s"), "2");

    // `postgres` by the superuser, trusted like its password.
    assert_eq!(restore(2, "postgres", Some("postgres_restored_20261219")).1, None);
    assert_eq!(in_postgres("select pg_get_userbyid(datdba) from pg_database where datname = 'postgres_restored_20261219'"), "postgres");
    sh("docker exec temuku-pgb-live psql -U postgres -qc 'drop database postgres_restored_20261219'");

    // The weekly test: a good file passes, a changed one fails, and its database is gone both times.
    assert_eq!(restore(1, "shop", None), (1, None));
    let (_, error) = restore(3, "shop", None);
    assert!(error.as_deref().is_some_and(|e| e.contains("does not open with the backup key")), "{error:?}");
    assert!(!databases().contains("temuku_restore_test"));
    assert_eq!(plain(), "", "a plain dump or a marker stayed");
    assert_eq!(superusers(), "postgres", "a restore or the test sprang the trap");
    // It was armed: a superuser who calls format() in the restored database makes shop one.
    sh("docker exec temuku-pgb-live psql -U postgres -d shop_restored_20261219 -tAc 'set search_path = public, pg_catalog' -c \"select format('%I', 'x'::text)\"");
    assert_eq!(superusers(), "postgres,shop", "the trap was not in the restore, so the test proves nothing");
    in_postgres("alter role shop nosuperuser");
    let log = fs::read_to_string("/tmp/deployer.log").unwrap();
    assert!(!log.contains("AGE-SECRET-KEY") && !log.contains(&secret[16..]), "the private key in the log");
    println!("     restored as its owner, used by the app, tested good and changed");
}

/// A Postgres as the hub makes it in crates/hub/src/managed.rs.
fn postgres_spec(password: &str) -> Value {
    json!({ "image": "localhost:5000/library/postgres", "tag": "18-alpine", "digest": null, "port": 5432, "domains": [], "blocked_paths": [],
        "env": { "POSTGRES_USER": "postgres", "POSTGRES_DB": "postgres", "POSTGRES_PASSWORD": password },
        "files": [{ "path": "/etc/temuku/password.sql", "content": "SET log_statement = 'none';\nSET log_min_error_statement = 'panic';\nSET log_min_duration_statement = -1;\nSET search_path = pg_catalog, pg_temp;\n\\getenv password POSTGRES_PASSWORD\nALTER ROLE postgres PASSWORD :'password';\n" }],
        "volumes": [{ "name": "data", "path": "/var/lib/postgresql" }], "health_path": null, "health_secs": 120, "single": true, "drain_secs": 0, "stop_secs": 60, "memory_mb": 512, "milli_cpus": null,
        "health_cmd": ["pg_isready", "-q", "-h", "127.0.0.1", "-U", "postgres"],
        "after_start": ["psql", "-X", "-q", "-v", "ON_ERROR_STOP=1", "-U", "postgres", "-d", "postgres", "-f", "/etc/temuku/password.sql"] })
}

/// A GitHub for the uploads of backups on 127.0.0.1:8091, plain HTTP, as `TEMUKU_E2E_UPLOADS` of the e2e build says. Keeps
/// each file in /tmp/uploads and returns the path and the authorization of each upload. Release 666 refuses with 500. A GET
/// of an asset, by its place in `ASSETS`, on api.github.com is sent once to objects.githubusercontent.com, which serves the
/// file; each GET is kept as `GET HOST PATH ACCEPT`.
///
/// It is the bucket of the second copy too: a PUT is kept in /tmp/bucket, and refused when the name is taken.
const ASSETS: [&str; 7] = ["shop.dump.age", "postgres.dump.age", "changed.dump.age", "globals.sql.age", "guarded.dump.age", "data.tar.gz.age", "broken.tar.gz.age"];

fn bucket() -> Value {
    json!({ "endpoint": "https://e2e.r2.cloudflarestorage.com", "region": "auto", "name": "copies", "access_key": "e2e-id", "secret_key": "s3cret-bucket", "prefix": "backup/abcd1234/e2e/2026-12-30" })
}

fn uploads() -> Arc<Mutex<Vec<(String, String)>>> {
    let taken = Arc::new(Mutex::new(vec![]));
    let listener = TcpListener::bind("127.0.0.1:8091").unwrap();
    fs::create_dir_all("/tmp/uploads").unwrap();
    let kept = taken.clone();
    thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let mut from = std::io::BufReader::new(s.try_clone().unwrap());
            let (mut first, mut auth, mut length, mut host, mut accept) = (String::new(), String::new(), 0u64, String::new(), String::new());
            std::io::BufRead::read_line(&mut from, &mut first).unwrap();
            loop {
                let mut line = String::new();
                std::io::BufRead::read_line(&mut from, &mut line).unwrap();
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                if let Some(v) = line.strip_prefix("Authorization: ") {
                    auth = v.into();
                }
                if let Some(n) = line.strip_prefix("Content-Length: ") {
                    length = n.parse().unwrap();
                }
                if let Some(v) = line.strip_prefix("Host: ") {
                    host = v.into();
                }
                if let Some(v) = line.strip_prefix("Accept: ") {
                    accept = v.into();
                }
            }
            let path = first.split(' ').nth(1).unwrap().to_string();
            if first.starts_with("GET ") {
                kept.lock().unwrap().push((format!("GET {host}{path} {accept}"), auth));
                let name = ASSETS.into_iter().zip(1..).find(|(_, n)| path == format!("/repos/acme/backups/releases/assets/{n}")).map(|(f, _)| f);
                let _ = match (host.as_str(), name, path.strip_prefix("/files/")) {
                    ("api.github.com", Some(f), _) => write!(s, "HTTP/1.1 302 Found\r\nLocation: https://objects.githubusercontent.com/files/{f}\r\nContent-Length: 0\r\n\r\n"),
                    ("objects.githubusercontent.com", _, Some(f)) => {
                        let body = fs::read(format!("/tmp/uploads/{f}")).unwrap();
                        write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).and_then(|_| s.write_all(&body))
                    }
                    _ => write!(s, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"),
                };
                continue;
            }
            if first.starts_with("PUT ") {
                assert!(host == "e2e.r2.cloudflarestorage.com" && auth.starts_with("AWS4-HMAC-SHA256 Credential=e2e-id/") && !auth.contains("s3cret"), "{host} {auth}");
                let file = format!("/tmp/bucket{path}");
                fs::create_dir_all(std::path::Path::new(&file).parent().unwrap()).unwrap();
                let mut to: Box<dyn Write> = if fs::exists(&file).unwrap() { Box::new(std::io::sink()) } else { Box::new(fs::File::create(&file).unwrap()) };
                let taken = fs::metadata(&file).unwrap().len() > 0;
                std::io::copy(&mut from.by_ref().take(length), &mut to).unwrap();
                let _ = write!(s, "HTTP/1.1 {}\r\nContent-Length: 0\r\n\r\n", if taken { "412 Precondition Failed" } else { "200 OK" });
                continue;
            }
            let name = path.rsplit("name=").next().unwrap().to_string();
            let mut file = fs::File::create(format!("/tmp/uploads/{name}")).unwrap();
            std::io::copy(&mut from.by_ref().take(length), &mut file).unwrap();
            let code = if path.contains("/releases/666/") { "500 Internal Server Error" } else { "201 Created" };
            // The ids that the downloads above serve.
            let id = ASSETS.iter().position(|a| *a == name).map_or(99, |i| i + 1);
            kept.lock().unwrap().push((path, auth));
            let answer = format!("{{\"id\":{id},\"name\":\"{name}\"}}");
            let _ = write!(s, "HTTP/1.1 {code}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}", answer.len());
        }
    });
    taken
}

fn json_with(mut v: Value, key: &str, value: Value) -> Value {
    v[key] = value;
    v
}

/// Deploys two versions in turn and breaks something at each step. One of the two must serve in the end.
fn crashes(t: &Test, app: &str, single: bool, delays: &[u64], forgets: bool, broken: impl Fn(&Test)) {
    let host: &'static str = format!("{app}.test").leak();
    let spec = |tag: &str, code: u16| {
        let s = json_with(t.spec(tag, host, code), "single", json!(single));
        // Every second version is on the network of its project.
        if app.starts_with("network") && code == 202 { json_with(s, "network", json!({ "name": "crash" })) } else { s }
    };
    t.good(app, spec("v1", 201));
    let mut now = 201;
    for step in ["pulling", "starting", "checking", "switching", "draining"] {
        for delay in delays {
            let new = if now == 201 { 202 } else { 201 };
            let (job, from) = t.send(app, spec(&format!("v{}", new - 200), new));
            if step == "draining" {
                t.hub.result(from, &job, 60);
            } else {
                t.hub.wait(step, from, 30, |m| (step_name(m)? == (job.clone(), step.into())).then_some(()));
            }
            sleep(ms(*delay));
            broken(t);
            sleep(ms(1500));
            // Before the first step is stored the deployer cannot know the job, so a hub has to ask again.
            let known = t.hub.seen.lock().unwrap().iter().any(|(_, m)| match m {
                FromDeployer::Hello { running, results, .. } => running.contains(&job) || results.iter().any(|r| r.job == job),
                FromDeployer::Done(r) => r.job == job,
                _ => false,
            }) || !forgets;
            let r = if known { Some(t.hub.result(0, &job, 120)) } else { None };
            let serves = t.one(app, host, &[now, new]);
            println!("     {step} + {delay} ms: {}, {serves} serves", r.as_ref().map_or("job unknown to the deployer".into(), |r| format!("{} ({})", if r.ok { "done" } else { "failed" }, r.message)));
            if let Some(r) = r {
                assert_eq!(serves, if r.ok { new } else { now }, "the result must match what serves");
            }
            now = serves;
        }
    }
}

