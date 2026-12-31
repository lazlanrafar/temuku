//! What an assessment of 1.4.0 asked for.
use super::*;
use crate::{deployer, listen};
use std::{net::SocketAddr, os::unix::fs::PermissionsExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// The whole hub on a free port, with its own limits.
async fn serve(hub: &Hub, most: usize, first: Duration) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    (addr, tokio::spawn(listen::serve(listener, hub.app.clone(), most, first)))
}

async fn within<T>(what: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), what).await.expect("nothing happened in a minute")
}

/// Sends one request on an open connection and reads its answer up to `end`.
async fn asks(tcp: &mut TcpStream, request: &str, end: &str) -> String {
    tcp.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    while !answer.ends_with(end) {
        let mut part = [0; 4096];
        let n = within(tcp.read(&mut part)).await.unwrap();
        assert!(n > 0, "it ended after {answer:?}");
        answer += std::str::from_utf8(&part[..n]).unwrap();
    }
    answer
}

const HEALTH: &str = "GET /healthz HTTP/1.1\r\nhost: a\r\n\r\n";

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_that_never_asks_ends_and_a_slow_one_goes_on() {
    let hub = Hub::ready().await;
    let (addr, _) = serve(&hub, 10, Duration::from_secs(4)).await;
    let mut slow = TcpStream::connect(addr).await.unwrap();
    slow.write_all(b"GET /healthz HTTP/1.1\r\n").await.unwrap();
    let mut silent = TcpStream::connect(addr).await.unwrap();
    let mut honest = TcpStream::connect(addr).await.unwrap();
    assert!(asks(&mut honest, HEALTH, "ok").await.starts_with("HTTP/1.1 200"));
    // A body that takes longer than the headers may, and an event stream.
    let body = json!({ "login": "admin", "password": PASSWORD }).to_string();
    let mut upload = TcpStream::connect(addr).await.unwrap();
    let head = format!("POST /api/login HTTP/1.1\r\nhost: a\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n", body.len());
    upload.write_all(head.as_bytes()).await.unwrap();
    let mut events = TcpStream::connect(addr).await.unwrap();
    let watch = format!("GET /api/events HTTP/1.1\r\nhost: a\r\ncookie: {}\r\n\r\n", hub.cookie);
    assert!(asks(&mut events, &watch, "\r\n\r\n").await.starts_with("HTTP/1.1 200"));
    for tcp in [&mut slow, &mut silent] {
        assert_eq!(within(tcp.read(&mut [0; 100])).await.unwrap_or(0), 0, "it is cut without an answer");
    }
    for part in body.as_bytes().chunks(20) {
        tokio::time::sleep(Duration::from_millis(100)).await;
        upload.write_all(part).await.unwrap();
    }
    assert!(asks(&mut upload, "", "\r\n\r\n").await.starts_with("HTTP/1.1 204"));
    assert!(asks(&mut honest, HEALTH, "ok").await.starts_with("HTTP/1.1 200"), "an idle connection stays open");
    hub.enroll().await;
    assert!(asks(&mut events, "", "\n\n\r\n").await.contains("event: server\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_have_a_limit_and_end_when_the_hub_stops() {
    let hub = Hub::ready().await;
    let (addr, server) = serve(&hub, 2, Duration::from_secs(60)).await;
    let mut open = [TcpStream::connect(addr).await.unwrap(), TcpStream::connect(addr).await.unwrap()];
    for tcp in &mut open {
        asks(tcp, HEALTH, "ok").await;
    }
    let mut third = TcpStream::connect(addr).await.unwrap();
    third.write_all(HEALTH.as_bytes()).await.unwrap();
    let early = tokio::time::timeout(Duration::from_millis(400), third.read(&mut [0; 100])).await;
    assert!(early.is_err(), "it waits for a place");
    let [first, mut second] = open;
    drop(first);
    assert!(asks(&mut third, "", "ok").await.starts_with("HTTP/1.1 200"));
    let watch = format!("GET /api/events HTTP/1.1\r\nhost: a\r\ncookie: {}\r\n\r\n", hub.cookie);
    asks(&mut second, &watch, "\r\n\r\n").await;
    hub.app.stopping.send_replace(true);
    within(server).await.unwrap();
    assert!(TcpStream::connect(addr).await.is_err());
}

/// Behind no proxy the header is only a claim: a new one for every guess must not give a new count.
#[tokio::test]
async fn a_forwarded_address_counts_only_behind_a_declared_proxy() {
    for (behind_proxy, last) in [(true, 401), (false, 429)] {
        let mut hub = Hub::ready().await;
        std::sync::Arc::get_mut(&mut hub.app).unwrap().config.behind_proxy = behind_proxy;
        let mut status = 0;
        for n in 0..11 {
            let req = Request::post("/api/login").header("content-type", "application/json").header("x-forwarded-for", format!("9.9.9.{n}"));
            let mut req = req.body(Body::from(json!({ "login": "admin", "password": "wrong" }).to_string())).unwrap();
            req.extensions_mut().insert(axum::extract::ConnectInfo(SocketAddr::from(([172, 18, 0, 1], 5000))));
            status = hub.send(req).await.status().as_u16();
        }
        assert_eq!(status, last, "{behind_proxy}");
    }
}

/// Somebody who keeps the check of strangers busy holds up strangers, for a while, and nobody else.
#[tokio::test(start_paused = true)]
async fn strangers_do_not_hold_up_people_who_use_the_hub() {
    let hub = Hub::ready().await;
    let login = json!({ "login": "admin", "password": PASSWORD });
    let res = hub.with("").call("POST", "/api/login", login.clone()).await;
    let device = res.headers().get_all("set-cookie").iter().find_map(|c| c.to_str().unwrap().split(';').next().filter(|c| c.contains("temuku_device="))).unwrap();
    let _busy = hub.app.hashing_strangers.acquire().await.unwrap();
    assert_eq!(hub.with(device).call("POST", "/api/login", login.clone()).await.status(), 204, "a browser that logged in before");
    let change = json!({ "current": PASSWORD, "password": PASSWORD });
    assert_eq!(hub.call("POST", "/api/me/password", change).await.status(), 204, "an open session");
    for _ in 0..12 {
        let res = hub.with("").call("POST", "/api/login", login.clone()).await;
        assert_eq!((res.status().as_u16(), code(res).await.as_str()), (429, "busy"), "it is told after some seconds, and that is no failed attempt");
    }
}

#[tokio::test]
async fn event_streams_have_a_limit_per_login_and_user() {
    let hub = Hub::ready().await;
    let mut open = Vec::new();
    let mut logins = Vec::new();
    for _ in 0..4 {
        logins.push(session_cookie(&hub.with("").call("POST", "/api/login", json!({ "login": "admin", "password": PASSWORD })).await));
    }
    for cookie in &logins[..3] {
        for _ in 0..20 {
            let res = hub.with(cookie).call("GET", "/api/events", Value::Null).await;
            assert_eq!(res.status(), 200);
            open.push(res);
        }
        assert_eq!(code(hub.with(cookie).call("GET", "/api/events", Value::Null).await).await, "too_many_streams");
    }
    assert_eq!(hub.with(&logins[3]).call("GET", "/api/events", Value::Null).await.status(), 429, "60 of one user");
    let (_, dana) = hub.join("dana", "viewer", &[], &[]).await;
    assert_eq!(dana.call("GET", "/api/events", Value::Null).await.status(), 200, "somebody else");
    open.pop();
    assert_eq!(hub.with(&logins[2]).call("GET", "/api/events", Value::Null).await.status(), 200, "free again");
}

/// It then connects again and asks for everything, as after any break.
#[tokio::test]
async fn a_browser_that_does_not_read_loses_its_stream() {
    let hub = Hub::ready().await;
    let mut stream = hub.call("GET", "/api/events", Value::Null).await.into_body().into_data_stream();
    for _ in 0..300 {
        hub.app.events.send(live::Event::Deleted { id: "x".into() }).ok().unwrap();
    }
    assert!(within(stream.next()).await.is_none());
}

#[test]
fn the_data_folder_is_closed_for_others() {
    let mode = |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let dir = std::env::temp_dir().join(format!("temuku-test-{}", auth::random_hex(8)));
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..2 {
        let conn = db::open(&dir).unwrap();
        assert_eq!((mode(&dir), mode(&dir.join("temuku.db")), mode(&dir.join("temuku.db-wal"))), (0o700, 0o600, 0o600));
        drop(conn);
        std::fs::set_permissions(dir.join("temuku.db"), std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// A deployer that connects from `from`, and what the owner hears of it.
async fn hello(hub: &Hub, token: &str, from: &str, addresses: &[&str]) -> usize {
    let hash = auth::sha256(token);
    let text = json!({ "type": "hello", "protocol": 1, "version": "1.5.0", "images": [], "apps": [], "results": [], "running": [], "addresses": addresses }).to_string();
    let from = auth::network(from.parse().unwrap());
    hub.app
        .blocking(move |app| {
            let server = deployer::server_of(app, &hash)?;
            deployer::welcome(app, &server, from, &text)
        })
        .await
        .unwrap();
    hub.messages().iter().filter(|m| m.contains("connected from another address or machine")).count()
}

#[tokio::test]
async fn the_owner_hears_of_a_deployer_that_turns_up_elsewhere() {
    const HOME: &str = "93.184.216.34";
    const HOME6: &str = "2606:4700:4700::1111";
    const THIEF: &str = "198.41.0.4";
    let hub = Hub::ready().await;
    hub.telegram();
    let t = now();
    hub.clock(t);
    let (server, token) = deploy::server(&hub).await;
    let own = [HOME, HOME6];
    // The first time, an update, a reboot, a network of both kinds, an IPv6 address with another end, and the gateway of Docker.
    for (from, addresses) in [(HOME, &own[..]), (HOME, &own), (HOME6, &own), ("2606:4700:4700::99", &own), (HOME, &[HOME]), (HOME6, &own), ("172.18.0.1", &own), (HOME, &[])] {
        assert_eq!(hello(&hub, &token, from, addresses).await, 0, "{from} {addresses:?}");
    }
    assert_eq!(hello(&hub, &token, HOME, &own).await, 0);
    assert_eq!(hello(&hub, &token, THIEF, &own).await, 1, "it says the addresses of the server, but comes from elsewhere");
    assert_eq!(hello(&hub, &token, "199.7.91.13", &[]).await, 1, "once an hour");
    hub.clock(t + 3601);
    assert_eq!(hello(&hub, &token, HOME, &own).await, 1, "the right one comes back");
    assert_eq!(hello(&hub, &token, "172.18.0.1", &[THIEF]).await, 2, "another machine behind the same proxy");
    let said = hub.json("GET", &format!("/api/servers/{server}/deploy/activity"), Value::Null).await.to_string();
    assert!(said.contains(&format!("It came from {THIEF}.")), "{said}");

    // A new token is for a new start.
    let install = hub.json("POST", &format!("/api/servers/{server}/deployer"), Value::Null).await;
    hub.clock(t + 9999);
    assert_eq!(hello(&hub, &token_in(install["install_command"].as_str().unwrap()), "199.7.91.13", &["199.7.91.13"]).await, 2);
}

/// A CDN in front of the hub, or a line without a fixed address.
#[tokio::test]
async fn an_address_that_always_changes_is_told_twice_and_not_for_ever() {
    let hub = Hub::ready().await;
    hub.telegram();
    let (_, token) = deploy::server(&hub).await;
    let mut told = 0;
    for n in 1..20 {
        hub.clock(now() + n * 4000);
        told = hello(&hub, &token, &format!("104.16.0.{n}"), &[]).await;
    }
    assert_eq!(told, 2);
}

/// Enabled before 1.5.0: the code of the same phone works before and after the hub sealed the secret.
#[tokio::test]
async fn an_old_two_factor_secret_is_sealed_and_still_works() {
    let hub = Hub::ready().await;
    let t = now();
    hub.clock(t);
    let secret = hub.json("POST", "/api/totp/start", Value::Null).await["secret"].as_str().unwrap().to_owned();
    let raw = || hub.app.conn().query_row("SELECT typeof(totp_secret), totp_secret, typeof(totp_pending) FROM users", [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, rusqlite::types::Value>(1)?, r.get::<_, String>(2)?))).unwrap();
    assert_eq!((raw().0.as_str(), raw().2.as_str()), ("null", "blob"));
    let bits: String = secret.bytes().map(|c| format!("{:05b}", if c.is_ascii_uppercase() { c - b'A' } else { c - b'2' + 26 })).collect();
    let hex: String = bits.as_bytes().chunks(8).map(|b| format!("{:02X}", b.iter().fold(0u8, |n, b| n << 1 | (b - b'0')))).collect();
    hub.app.conn().execute("UPDATE users SET totp_secret = ?, totp_pending = NULL", [&hex]).unwrap();
    let login = async |offset| hub.with("").call("POST", "/api/login", json!({ "login": "admin", "password": PASSWORD, "code": auth::current_code(&secret, offset, t) })).await.status().as_u16();
    assert_eq!(login(0).await, 204);
    auth::seal_totp(&hub.app).unwrap();
    let (kind, stored, _) = raw();
    let rusqlite::types::Value::Blob(sealed) = stored else { panic!("{kind}") };
    assert!(sealed.len() == 20 + 28 && !sealed.windows(4).any(|w| hex.contains(&w.iter().map(|b| format!("{b:02X}")).collect::<String>())));
    assert_eq!(login(1).await, 204);
    // The key belongs to it now. Without the key only a reset or a passkey helps, and a stranger learns nothing of that.
    std::fs::remove_file(hub.app.config.data_dir.join("temuku.key")).unwrap();
    assert_eq!(login(0).await, 409);
    let wrong = hub.with("").call("POST", "/api/login", json!({ "login": "admin", "password": "wrong", "code": "123456" })).await;
    assert_eq!(code(wrong).await, "invalid_login");
    auth::reset_password(&mut hub.app.conn(), None, "another password").unwrap();
    assert_eq!(hub.with("").call("POST", "/api/login", json!({ "login": "admin", "password": "another password" })).await.status(), 204);
}

/// Somebody found out the password and tries codes, each from another address.
#[tokio::test]
async fn wrong_codes_count_for_the_account_and_not_for_the_address() {
    let hub = Hub::ready().await;
    let t = now();
    hub.clock(t);
    let login = |password: &str, code: &str| json!({ "login": "admin", "password": password, "code": code });
    let res = hub.with("").call("POST", "/api/login", login(PASSWORD, "")).await;
    let device = res.headers().get_all("set-cookie").iter().find_map(|c| c.to_str().unwrap().split(';').next().filter(|c| c.contains("temuku_device="))).unwrap().to_owned();
    let secret = hub.json("POST", "/api/totp/start", Value::Null).await["secret"].as_str().unwrap().to_owned();
    let enable = json!({ "password": PASSWORD, "code": auth::current_code(&secret, 0, t) });
    assert_eq!(hub.call("POST", "/api/totp/enable", enable).await.status(), 204);
    hub.telegram();
    let addresses = std::sync::atomic::AtomicU32::new(0);
    let from = async |cookie: &str, path: &str, body: Value| {
        let n = addresses.fetch_add(1, Ordering::Relaxed);
        let req = Request::post(path).header("content-type", "application/json").header("cookie", cookie).header("x-forwarded-for", format!("198.41.0.{n}"));
        let mut req = req.body(Body::from(body.to_string())).unwrap();
        req.extensions_mut().insert(axum::extract::ConnectInfo(SocketAddr::from(([172, 18, 0, 1], 5000))));
        let res = hub.send(req).await;
        let status = res.status().as_u16();
        (status, if status == 204 { String::new() } else { code(res).await })
    };
    let is = |status: u16, code: &str| (status, code.to_owned());
    let good = |offset: i64, t: i64| auth::current_code(&secret, offset, t);
    let told = || hub.messages().iter().filter(|m| m.contains("somebody has the password of \"admin\"")).count();

    // Two slips and the right code of the owner on a new computer: that is nothing to tell, and the right one does not count.
    let t = t + 60;
    hub.clock(t);
    for _ in 0..2 {
        assert_eq!(from("", "/api/login", login(PASSWORD, "000 000")).await, is(401, "invalid_code"));
    }
    assert_eq!(from("", "/api/login", login(PASSWORD, &good(-1, t))).await.0, 204);
    assert_eq!(told(), 0);
    for _ in 0..3 {
        assert_eq!(from("", "/api/login", login(PASSWORD, "000000")).await, is(401, "invalid_code"));
    }
    assert_eq!(told(), 1);
    // Neither a right code nor an open session helps now, and the answers to a wrong password and to no code are as before.
    assert_eq!(from("", "/api/login", login(PASSWORD, &good(0, t))).await, is(429, "too_many_codes"));
    assert_eq!(from(&hub.cookie, "/api/totp/disable", json!({ "password": PASSWORD, "code": good(0, t) })).await, is(429, "too_many_codes"));
    assert_eq!(from("", "/api/login", login("wrong", "000000")).await, is(401, "invalid_login"));
    assert_eq!(from("", "/api/login", login(PASSWORD, "")).await, is(401, "totp_required"));
    // The owner's own browser goes on, also after a wrong code.
    assert_eq!(from(&device, "/api/login", login(PASSWORD, "000000")).await, is(401, "invalid_code"));
    assert_eq!(from(&device, "/api/login", login(PASSWORD, &good(0, t))).await.0, 204);

    let log = hub.json("GET", "/api/audit", Value::Null).await;
    let entries: Vec<&Value> = log.as_array().unwrap().iter().filter(|e| e["what"].as_str().unwrap().starts_with("somebody has the password")).collect();
    assert_eq!((entries.len(), &entries[0]["by"]), (1, &json!("")));
    assert!(entries[0]["address"].as_str().unwrap().starts_with("198.41.0."));

    // 15 minutes later it begins again, and the owner hears of it again.
    let t = t + 900;
    hub.clock(t);
    for _ in 0..5 {
        assert_eq!(from("", "/api/login", login(PASSWORD, "000000")).await, is(401, "invalid_code"));
    }
    assert_eq!((from("", "/api/login", login(PASSWORD, "000000")).await, told()), (is(429, "too_many_codes"), 2));

    // A new password has a count of its own, so the old one cannot stand in the way of the owner on a new computer.
    let change = json!({ "current": PASSWORD, "password": "another password" });
    assert_eq!(from(&format!("{}; {device}", hub.cookie), "/api/me/password", change).await.0, 204);
    assert_eq!(from("", "/api/login", login("another password", &good(0, t))).await.0, 204);
}

/// The way in without a known browser: whoever has the server sets a new password.
#[tokio::test]
async fn a_reset_on_the_server_opens_an_account_under_attack() {
    let hub = Hub::ready().await;
    let t = now();
    hub.clock(t);
    let secret = hub.json("POST", "/api/totp/start", Value::Null).await["secret"].as_str().unwrap().to_owned();
    assert_eq!(hub.call("POST", "/api/totp/enable", json!({ "password": PASSWORD, "code": auth::current_code(&secret, 0, t) })).await.status(), 204);
    for _ in 0..5 {
        hub.with("").call("POST", "/api/login", json!({ "login": "admin", "password": PASSWORD, "code": "000000" })).await;
    }
    let right = json!({ "login": "admin", "password": PASSWORD, "code": auth::current_code(&secret, 1, t) });
    assert_eq!(code(hub.with("").call("POST", "/api/login", right).await).await, "too_many_codes");
    auth::reset_password(&mut hub.app.conn(), None, "another password").unwrap();
    assert_eq!(hub.with("").call("POST", "/api/login", json!({ "login": "admin", "password": "another password" })).await.status(), 204);
}
