//! Requests of the apps, from the metrics that the proxy counts. Read once a minute, only while a hub asks for them.
use crate::{cron::now, job::Deployer, web::Timed};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{atomic::Ordering::SeqCst, Arc},
    thread,
    time::{Duration, Instant},
};
use temuku_proto::deploy::{check, FromDeployer, Traffic};

const LIMIT: Duration = Duration::from_secs(10);
const MAX_METRICS: u64 = 16 << 20;
/// Two readings further apart than this do not tell what happened in one minute.
const MAX_APART: Duration = Duration::from_secs(90);

/// What the proxy counted for one app since it started.
#[derive(Default, Clone, PartialEq, Debug)]
struct Count {
    requests: u64,
    client_errors: u64,
    server_errors: u64,
    /// Requests that took at most this many microseconds. The last one has no limit.
    buckets: BTreeMap<u64, u64>,
}

/// The value of a label in `name{code="200",service="temuku-shop@file"} 12`.
fn label<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let at = [format!("{{{name}=\""), format!(",{name}=\"")].iter().find_map(|l| Some(line.find(l.as_str())? + l.len()))?;
    line[at..].split('"').next()
}

/// The counts of each app. Per router, when the proxy counts those: per service it also counts each time that it tries a
/// request again while an app restarts.
fn parse(from: impl BufRead) -> io::Result<HashMap<String, Count>> {
    let (mut routers, mut services) = (HashMap::new(), HashMap::new());
    for line in from.lines() {
        let line = line?;
        let (all, rest) = match (line.strip_prefix("traefik_router_request"), line.strip_prefix("traefik_service_request")) {
            (Some(rest), _) => (&mut routers, rest),
            (_, Some(rest)) => (&mut services, rest),
            _ => continue,
        };
        let bucket = rest.starts_with("_duration_seconds_bucket{");
        if !bucket && !rest.starts_with("s_total{") {
            continue;
        }
        let app = label(rest, "service").and_then(|s| s.strip_prefix("temuku-")?.strip_suffix("@file")).filter(|a| check::name(a));
        let value = rest.rsplit_once("} ").and_then(|(_, v)| v.split(' ').next()?.parse::<f64>().ok());
        let (Some(app), Some(value)) = (app, value) else { continue };
        let (count, value): (&mut Count, u64) = (all.entry(app.to_string()).or_default(), value as u64);
        if bucket {
            // Also of `+Inf`, which ends as the largest number.
            let Some(most) = label(rest, "le").and_then(|le| le.parse::<f64>().ok()) else { continue };
            let sum = count.buckets.entry((most * 1e6) as u64).or_default();
            *sum = sum.saturating_add(value);
            continue;
        }
        let errors = match label(rest, "code").and_then(|c| c.bytes().next()) {
            Some(b'4') => Some(&mut count.client_errors),
            Some(b'5') => Some(&mut count.server_errors),
            _ => None,
        };
        for sum in errors.into_iter().chain([&mut count.requests]) {
            *sum = sum.saturating_add(value);
        }
    }
    Ok(if routers.is_empty() { services } else { routers })
}

impl Count {
    /// What came since `old`. A smaller number means that the proxy started again, so all it counted is new.
    fn since(&self, old: &Count) -> Count {
        let less = |new: &Count| {
            let buckets = new.buckets.iter().map(|(most, n)| Some((*most, n.checked_sub(*old.buckets.get(most).unwrap_or(&0))?)));
            Some(Count {
                requests: new.requests.checked_sub(old.requests)?,
                client_errors: new.client_errors.checked_sub(old.client_errors)?,
                server_errors: new.server_errors.checked_sub(old.server_errors)?,
                buckets: buckets.collect::<Option<_>>()?,
            })
        };
        less(self).unwrap_or_else(|| self.clone())
    }

    /// Milliseconds that this part of the requests stayed below, as if they were spread evenly over their bucket. In the
    /// last one, without a limit, its start.
    fn percentile(&self, part: f64) -> Option<u32> {
        let rank = *self.buckets.values().last().filter(|n| **n > 0)? as f64 * part;
        let mut below = (0, 0);
        for (most, sum) in &self.buckets {
            if *sum as f64 >= rank && *sum > below.1 {
                let most = if *most == u64::MAX { below.0 } else { *most };
                let within = (rank - below.1 as f64) / (*sum - below.1) as f64;
                return Some(((below.0 as f64 + (most - below.0) as f64 * within) / 1000.0).round() as u32);
            }
            below = (*most, *sum);
        }
        None
    }

    fn traffic(&self, app: String) -> Traffic {
        Traffic { app, requests: self.requests, client_errors: self.client_errors, server_errors: self.server_errors, p50: self.percentile(0.5), p95: self.percentile(0.95) }
    }
}

fn read(address: &str, path: &str) -> io::Result<HashMap<String, Count>> {
    let end = Instant::now() + LIMIT;
    let to = address.to_socket_addrs()?.next().ok_or(io::ErrorKind::NotFound)?;
    let mut s = Timed { tcp: TcpStream::connect_timeout(&to, LIMIT)?, end };
    // HTTP/1.0 keeps the answer unchunked.
    s.write_all(format!("GET {path} HTTP/1.0\r\nHost: {address}\r\nUser-Agent: temuku-deployer\r\n\r\n").as_bytes())?;
    let mut from = BufReader::new(s.take(MAX_METRICS));
    let mut status = String::new();
    from.read_line(&mut status)?;
    if status.split(' ').nth(1) != Some("200") {
        return Err(io::Error::other("the answer is not 200"));
    }
    let counts = parse(&mut from)?;
    if from.get_ref().limit() == 0 { Err(io::Error::other("the answer is too large")) } else { Ok(counts) }
}

impl Deployer {
    /// Sleeps until the next minute starts, then says what happened in the one that ended.
    pub fn count_traffic(self: &Arc<Self>) {
        let Some((address, path)) = self.cfg.metrics.clone() else { return };
        let d = self.clone();
        let spawned = thread::Builder::new().name("traffic".into()).spawn(move || {
            let (mut before, mut failed): (Option<(Instant, HashMap<String, Count>)>, _) = (None, false);
            loop {
                thread::sleep(Duration::from_secs(60 - now().rem_euclid(60) as u64));
                if !d.traffic.load(SeqCst) {
                    before = None;
                    continue;
                }
                let counts = match read(&address, &path) {
                    Ok(counts) => counts,
                    Err(e) => {
                        if !std::mem::replace(&mut failed, true) {
                            eprintln!("requests are not counted, because the metrics of the proxy cannot be read ({e})");
                        }
                        continue;
                    }
                };
                failed = false;
                let (at, mut old) = before.take().map_or((None, HashMap::new()), |(at, old)| (Some(at), old));
                if at.is_some_and(|at| at.elapsed() <= MAX_APART) {
                    let apps = d.routed().into_iter().chain(counts.keys().cloned()).collect::<HashSet<_>>();
                    let none = Count::default();
                    let apps = apps.into_iter().map(|app| counts.get(&app).unwrap_or(&none).since(old.get(&app).unwrap_or(&none)).traffic(app)).collect();
                    d.hub.offer(&FromDeployer::Traffic { at: (now() / 60 - 1) * 60, apps });
                }
                // Kept for an app that is missing this time: when it comes back, only what is new counts.
                old.extend(counts);
                before = Some((Instant::now(), old));
            }
        });
        if let Err(e) = spawned {
            eprintln!("requests are not counted: {e}");
        }
    }

    /// Apps with a route. One that nobody asked yet is not in the metrics, but has 0 requests.
    fn routed(&self) -> Vec<String> {
        let files = fs::read_dir(&self.cfg.routes).into_iter().flatten().flatten().filter_map(|e| e.file_name().into_string().ok());
        files.filter_map(|f| f.strip_prefix("temuku-")?.strip_suffix(".yml").filter(|a| check::name(a)).map(str::to_string)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(per: &str, ok: u64, bad: u64, slow: u64) -> String {
        let of = format!("method=\"GET\",protocol=\"http\",{}service=\"temuku-p-shop@file\"", if per == "router" { "router=\"temuku-p-shop-0@file\"," } else { "" });
        let mut text = format!("# HELP x y\ntraefik_{per}_requests_total{{code=\"200\",{of}}} {ok}\ntraefik_{per}_requests_total{{code=\"404\",{of}}} 2\ntraefik_{per}_requests_total{{code=\"502\",{of}}} {bad}\n");
        for (le, n) in [("0.01", ok), ("0.1", ok), ("1", ok + slow), ("+Inf", ok + slow)] {
            text += &format!("traefik_{per}_request_duration_seconds_bucket{{code=\"200\",{of},le=\"{le}\"}} {n}\n");
        }
        text + "traefik_router_requests_total{code=\"200\",router=\"x\",service=\"noop@internal\"} 9\ntraefik_service_requests_total{code=\"200\",service=\"web@docker\"} 9\ngo_goroutines 7\n"
    }

    fn count(text: &str) -> Count {
        let mut all = parse(text.as_bytes()).unwrap();
        assert_eq!(all.len(), 1, "only apps of ours");
        all.remove("p-shop").unwrap()
    }

    #[test]
    fn a_minute_is_what_came_since_the_last_reading() {
        let old = count(&metrics("router", 100, 1, 0));
        let new = count(&metrics("router", 190, 4, 10));
        let t = new.since(&old).traffic("p-shop".into());
        assert_eq!((t.requests, t.client_errors, t.server_errors), (93, 0, 3));
        // 90 below 10 ms and 10 from 100 ms to 1 s: the middle one is the 50th of the first 90.
        assert_eq!((t.p50, t.p95), (Some(6), Some(550)));
        let none = new.since(&new).traffic("p-shop".into());
        assert_eq!((none.requests, none.p50, none.p95), (0, None, None));
    }

    #[test]
    fn a_proxy_that_started_again_gives_no_strange_number() {
        let (old, new) = (count(&metrics("router", 1_000_000, 500, 0)), count(&metrics("router", 7, 501, 0)));
        assert_eq!(new.since(&old), new, "one number that is smaller tells it for all");
        assert_eq!(Count::default().since(&old), Count::default());
        assert_eq!(Count { buckets: [(u64::MAX, 3)].into(), ..Default::default() }.percentile(0.5), Some(0));
        assert_eq!(count("traefik_router_requests_total{code=\"200\",service=\"temuku-p-shop@file\"} NaN\n").requests, 0);
        assert_eq!(count("traefik_router_requests_total{code=\"200\",service=\"temuku-p-shop@file\"} 1.5e+06\n").requests, 1_500_000);
    }

    #[test]
    fn retries_count_once_when_the_proxy_counts_per_router() {
        let both = metrics("service", 100, 30, 0) + &metrics("router", 100, 1, 0);
        assert_eq!(count(&both).server_errors, 1);
        assert_eq!(count(&metrics("service", 100, 30, 0).replace("traefik_router_requests_total{code=\"200\",router=\"x\",service=\"noop@internal\"} 9\n", "")).server_errors, 30);
    }

    #[test]
    fn reads_only_a_good_answer_in_time() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        thread::spawn(move || {
            for (mut s, status) in listener.incoming().flatten().zip(["200 OK", "404 Not Found"]) {
                let _ = s.read(&mut [0; 1024]);
                let _ = s.write_all(format!("HTTP/1.0 {status}\r\n\r\n{}", metrics("router", 5, 0, 0)).as_bytes());
            }
        });
        assert_eq!(read(&address, "/metrics").unwrap()["p-shop"].requests, 7);
        assert!(read(&address, "/metrics").is_err());
    }
}
