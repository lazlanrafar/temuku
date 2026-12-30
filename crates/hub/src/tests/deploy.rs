//! The deployer side of the hub. A WebSocket of the test plays the deployer.
use super::*;
use crate::{deploy, vault};
use temuku_proto::deploy::{DEPLOY_PROTOCOL, MAX_DEPLOY_MESSAGE};
use tungstenite::Message;

pub const SECRET: &str = "hunter2-very-secret";
pub const DIGEST: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// A server with a deployer token. Returns both.
pub async fn server(hub: &Hub) -> (String, String) {
    let (id, _) = hub.enroll().await;
    let install = hub.json("POST", &format!("/api/servers/{id}/deployer"), Value::Null).await;
    let command = install["install_command"].as_str().unwrap();
    let token = token_in(command);
    assert_eq!(command, format!("(echo temuku_token={token}; curl -fsSL https://temuku.test/install-deployer.sh) | sudo sh -s -- --hub https://temuku.test"));
    assert!(token.starts_with("tmr_"));
    (id, token)
}

pub async fn app_on(hub: &Hub, server: &str, name: &str) -> String {
    let body = json!({ "name": name, "image": "ghcr.io/acme/shop", "port": 3000, "domains": [format!("{name}.example.com")] });
    hub.json("POST", &format!("/api/projects/{}/apps", project_on(hub, server).await), body).await["id"].as_str().unwrap().into()
}

/// The project `p` of a server, where the deployer calls the app `shop` `p-shop`.
pub async fn project_on(hub: &Hub, server: &str) -> String {
    let all = hub.json("GET", "/api/projects", Value::Null).await;
    if let Some(project) = all.as_array().unwrap().iter().find(|p| p["server_id"] == server) {
        return project["id"].as_str().unwrap().into();
    }
    hub.json("POST", "/api/projects", json!({ "server_id": server, "name": "p" })).await["id"].as_str().unwrap().into()
}

/// Asks for a deploy and returns its id.
pub async fn ask(hub: &Hub, app: &str, body: Value) -> String {
    let res = hub.call("POST", &format!("/api/deploy/apps/{app}/deploys"), body).await;
    assert_eq!(res.status(), 202);
    read(res).await["id"].as_str().unwrap().into()
}

pub async fn token_of(hub: &Hub, app: &str) -> String {
    hub.json("POST", &format!("/api/deploy/apps/{app}/token"), json!({ "days": 30 })).await["token"].as_str().unwrap().into()
}

pub async fn ci(hub: &Hub, method: &str, path: &str, token: &str, body: Value) -> Response<Body> {
    let req = Request::builder().method(method).uri(path).header("authorization", format!("Bearer {token}"));
    hub.send(req.body(if body.is_null() { Body::empty() } else { body.to_string().into() }).unwrap()).await
}

pub async fn app(hub: &Hub, id: &str) -> Value {
    hub.json("GET", &format!("/api/deploy/apps/{id}"), Value::Null).await
}

pub fn hello(results: Value, apps: Value) -> Value {
    json!({ "type": "hello", "protocol": DEPLOY_PROTOCOL, "version": crate::VERSION, "images": ["ghcr.io/acme/*"], "apps": apps, "results": results, "running": [] })
}

pub fn dial_deployer(addr: std::net::SocketAddr, token: &str, hello: Value) -> Agent {
    let mut ws = dial(addr, "/api/deployer/live", &[("authorization", format!("Bearer {token}"))]).unwrap();
    say(&mut ws, hello);
    ws
}

pub fn connect(addr: std::net::SocketAddr, token: &str) -> Agent {
    dial_deployer(addr, token, hello(json!([]), json!([])))
}

pub fn say(ws: &mut Agent, message: Value) {
    ws.send(Message::text(message.to_string())).unwrap();
}

pub fn hear(ws: &mut Agent) -> Value {
    serde_json::from_str(&heard(ws).expect("the hub ended the connection")).unwrap()
}

/// Like `hear`, for a test that has a request open at the same time.
pub async fn hear_aside(ws: &mut Option<Agent>) -> Value {
    let mut taken = ws.take().unwrap();
    let (back, message) = tokio::task::spawn_blocking(move || {
        let message = hear(&mut taken);
        (taken, message)
    })
    .await
    .unwrap();
    *ws = Some(back);
    message
}

/// Whether the hub let go. Under load a kernel can lose the reset that says so, and the next byte then brings another one.
fn hung_up(ws: &mut Agent) -> bool {
    // Fails on a connection that is already reset.
    let _ = ws.get_ref().set_read_timeout(Some(Duration::from_secs(2)));
    let mut silent = 0;
    while silent < 5 {
        match ws.read() {
            Ok(Message::Text(text)) if is_watch(&text) => {}
            Ok(Message::Text(_)) => return false,
            Ok(Message::Close(_)) => return true,
            Ok(_) => {}
            Err(tungstenite::Error::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                silent += 1;
                let _ = ws.send(Message::Ping(Default::default()));
            }
            Err(_) => return true,
        }
    }
    false
}

pub fn done(job: &str, ok: bool) -> Value {
    json!({ "type": "done", "job": job, "ok": ok, "message": if ok { "Serves now." } else { "The health check failed." },
            "digest": ok.then_some(DIGEST), "warnings": [] })
}

/// The hub takes messages in on its own time.
pub async fn until(hub: &Hub, id: &str, path: &str, value: impl Into<Value>) -> Value {
    let value = value.into();
    for _ in 0..200 {
        let app = app(hub, id).await;
        if app.pointer(path) == Some(&value) {
            return app;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{path} never became {value}: {}", app(hub, id).await);
}

pub fn count(hub: &Hub, sql: &str) -> i64 {
    hub.app.conn().query_row(sql, [], |r| r.get(0)).unwrap()
}

/// The same data after a restart of the hub.
pub fn restarted(hub: &Hub) -> Visitor {
    let config = Config {
        listen: hub.app.config.listen,
        data_dir: hub.app.config.data_dir.clone(),
        public_url: hub.app.config.public_url.clone(),
        agent_dir: None,
        key_file: None,
        behind_proxy: true,
    };
    let app = App::new(config, now()).unwrap();
    Visitor(std::mem::ManuallyDrop::new(Hub { app, cookie: hub.cookie.clone() }))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deploy_runs_from_the_button_to_the_result() {
    let hub = Hub::ready().await;
    hub.telegram();
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    assert_eq!(app(&hub, &id).await["status"], "new");
    let mut ws = connect(addr, &token);
    let saved = hub.json("PATCH", &format!("/api/deploy/apps/{id}"), json!({ "noindex": true })).await;
    assert_eq!(saved["config"]["noindex"], true);
    let job = ask(&hub, &id, json!({ "tag": "v1" })).await;
    let run = hear(&mut ws);
    assert_eq!((run["type"].as_str(), run["app"].as_str(), run["action"]["tag"].as_str()), (Some("run"), Some("p-shop"), Some("v1")));
    assert_eq!(run["action"]["noindex"], true);
    assert_eq!(run["job"].as_str().unwrap().to_string(), job);
    say(&mut ws, json!({ "type": "step", "job": run["job"], "step": "checking" }));
    let seen = until(&hub, &id, "/latest/step", "checking").await;
    assert_eq!((&seen["latest"]["status"], &seen["current"]), (&json!("running"), &Value::Null));
    let mut first = done(&job, true);
    first["runtime"] = json!("bun");
    say(&mut ws, first);
    let seen = until(&hub, &id, "/latest/status", "succeeded").await;
    assert_eq!((&seen["status"], &seen["current"]["id"], &seen["current"]["digest"]), (&json!("running"), &json!(job), &json!(DIGEST)));
    // What the image runs is kept for its logo.
    assert_eq!(seen["runtime"], "bun");
    assert_eq!(count(&hub, "SELECT count(*) FROM deploy_apps WHERE runtime = 'bun'"), 1);
    assert_eq!(seen["latest"]["step"], Value::Null);
    let overview = hub.json("GET", &format!("/api/servers/{server}/deploy"), Value::Null).await;
    assert_eq!((&overview["deployer"]["connected"], &overview["deployer"]["images"]), (&json!(true), &json!(["ghcr.io/acme/*"])));
    assert_eq!(hub.messages().last().unwrap(), "web-1; rm -rf /, p/shop: v1 is deployed (by admin)");

    // A finished deploy does not change, not even by its own deployer. Only a warning may come later.
    let mut late = done(&job, true);
    late["warnings"] = json!(["An old image could not be removed."]);
    say(&mut ws, done(&job, false));
    say(&mut ws, late);
    let seen = until(&hub, &id, "/latest/warnings/0", "An old image could not be removed.").await;
    assert_eq!((&seen["latest"]["status"], &seen["latest"]["message"]), (&json!("succeeded"), &json!("Serves now.")));
    assert_eq!(hub.messages().len(), 2, "the deployer token and one deploy");

    // Actions go the same way.
    let res = hub.call("POST", &format!("/api/deploy/apps/{id}/action"), json!({ "action": "stop" })).await;
    assert_eq!(read(res).await["kind"], "stop");
    let run = hear(&mut ws);
    assert_eq!(run["action"], json!({ "do": "stop" }));
    say(&mut ws, done(run["job"].as_str().unwrap(), true));
    let seen = until(&hub, &id, "/status", "stopped").await;
    assert_eq!(seen["current"]["id"], json!(job));
}

#[tokio::test]
async fn foreign_ids_look_like_missing_ones() {
    let hub = Hub::ready().await;
    let (mine, _) = server(&hub).await;
    let (other, _) = server(&hub).await;
    let (my_app, other_app) = (app_on(&hub, &mine, "shop").await, app_on(&hub, &other, "bank").await);
    let (_, viewer) = hub.join("viewer", "viewer", &[], &[&mine]).await;
    for (method, path) in EVERYONE.iter().filter(|(_, p)| p.contains("{app}")) {
        let status = viewer.call(method, &path.replace("{app}", &my_app), Value::Null).await.status();
        // A POST here may meet a deployer that is not connected, but it reaches the app.
        assert!(if *method == "GET" { status == 200 } else { status != 403 && status != 404 }, "{path}: {status}");
        let hidden = viewer.call(method, &path.replace("{app}", &other_app), Value::Null).await;
        let missing = viewer.call(method, &path.replace("{app}", "999"), Value::Null).await;
        assert_eq!(hidden.status(), 404, "{path}");
        assert_eq!(read(hidden).await, read(missing).await, "{path}");
    }
    // Every admin route looks its server or app up, so none of them works on what is not there.
    for (method, path) in ADMINS.iter().filter(|(_, p)| p.contains("{app}") || p.contains("/deploy")) {
        let body = match *path {
            p if p.ends_with("/deploys") => json!({ "tag": "v1" }),
            p if p.ends_with("/action") => json!({ "action": "stop" }),
            p if p.ends_with("/token") => json!({ "days": 1 }),
            p if p.ends_with("/backups") => json!({ "keep": 14 }),
            p if p.ends_with("/restore") => json!({ "run": "1", "database": "postgres" }),
            p if p.ends_with("/restore-volume") => json!({ "run": "1", "volume": "data", "name": "x" }),
            _ => json!({ "name": "x" }),
        };
        for id in ["999", "x"] {
            let res = hub.call(method, &path.replace("{app}", id).replace("{id}", id), body.clone()).await;
            let expected = if *method != "GET" && (path.ends_with("/env") || path.ends_with("/files")) { 400 } else { 404 };
            assert_eq!(res.status(), expected, "{method} {path} {id}");
        }
    }
    for path in ["env", "files"] {
        assert_eq!(hub.call("PUT", &format!("/api/deploy/apps/999/{path}"), json!({ "remove": ["A"] })).await.status(), 404);
    }
    // A rollback reaches only deploys of the same app.
    let deploy = ask(&hub, &other_app, json!({ "tag": "v1" })).await;
    hub.app.conn().execute("UPDATE deploys SET status = 'succeeded', finished_at = 1, digest = ?", [DIGEST]).unwrap();
    let res = hub.call("POST", &format!("/api/deploy/apps/{my_app}/deploys"), json!({ "rollback_to": deploy })).await;
    assert_eq!(code(res).await, "cannot_roll_back");
    // A deploy token reads the deploys of its own app only.
    let (my_token, other_token) = (token_of(&hub, &my_app).await, token_of(&hub, &other_app).await);
    let path = format!("/api/ci/deploy/{deploy}");
    assert_eq!(ci(&hub, "GET", &path, &other_token, Value::Null).await.status(), 200);
    let hidden = ci(&hub, "GET", &path, &my_token, Value::Null).await;
    assert_eq!(hidden.status(), 404);
    assert_eq!(read(hidden).await, read(ci(&hub, "GET", "/api/ci/deploy/999", &my_token, Value::Null).await).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn secrets_stay_inside() {
    let hub = Hub::ready().await;
    hub.telegram();
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    let (_, viewer) = hub.join("viewer", "viewer", &[], &[&server]).await;
    let mut events = hub.app.events.subscribe();
    let mut ws = connect(addr, &token);
    let path = format!("/api/deploy/apps/{id}");
    let mut answers = String::new();
    answers += &hub.json("PUT", &format!("{path}/env"), json!({ "set": { "DB_URL": SECRET, "OLD": SECRET } })).await.to_string();
    answers += &hub.json("PUT", &format!("{path}/env"), json!({ "remove": ["OLD"] })).await.to_string();
    let seen = hub.json("PUT", &format!("{path}/files"), json!({ "set": [{ "path": "/etc/app/key.pem", "content": SECRET }] })).await;
    assert_eq!((&seen["config"]["env_keys"], &seen["config"]["file_paths"]), (&json!(["DB_URL"]), &json!(["/etc/app/key.pem"])));
    for (kind, body) in [
        ("env", json!({ "set": SECRET })),
        ("env", json!({ "set": { "A": { "x": SECRET } } })),
        ("env", json!({ "set": { "1A": SECRET } })),
        ("env", json!({ "set": { "A": format!("{SECRET}\0") } })),
        ("files", json!({ "set": [{ "path": "/proc/x", "content": SECRET }] })),
        ("files", json!({ "set": [{ "path": "/a", "content": [SECRET] }] })),
        ("files", json!({ "set": [SECRET] })),
    ] {
        let res = hub.call("PUT", &format!("{path}/{kind}"), body.clone()).await;
        assert_eq!(res.status(), 400, "{body}");
        answers += &read(res).await.to_string();
    }
    let token = token_of(&hub, &id).await;
    let job = ask(&hub, &id, json!({ "tag": "v1" })).await;
    let run = hear(&mut ws);
    assert_eq!((&run["action"]["env"], &run["action"]["files"][0]["content"]), (&json!({ "DB_URL": SECRET }), &json!(SECRET)), "the deployer gets them");
    say(&mut ws, done(&job, true));
    until(&hub, &id, "/latest/status", "succeeded").await;
    ask(&hub, &id, json!({ "tag": "v2" })).await;
    for who in [&viewer.0, &std::mem::ManuallyDrop::new(hub.with(&hub.cookie)).0] {
        for path in [path.clone(), format!("{path}/deploys"), format!("/api/servers/{server}/deploy"), format!("/api/servers/{server}/deploy/activity")] {
            answers += &read(who.call("GET", &path, Value::Null).await).await.to_string();
        }
    }
    answers += &read(ci(&hub, "GET", &format!("/api/ci/deploy/{job}"), &token, Value::Null).await).await.to_string();
    answers += &hub.messages().join("\n");
    while let Ok(event) = events.try_recv() {
        let live::Event::Deploy { json, .. } = event else { continue };
        assert!(json.contains(r#""config":null"#) && !json.contains("DB_URL"), "an event goes to viewers too: {json}");
        answers += &json;
    }
    assert!(answers.contains("DB_URL") && !answers.contains(SECRET), "names only");
    assert!(!answers.contains(&token));

    let folder = std::fs::read_dir(&hub.app.config.data_dir).unwrap().map(|f| f.unwrap().path()).collect::<Vec<_>>();
    assert!(folder.len() > 1);
    for file in folder {
        let bytes = std::fs::read(&file).unwrap();
        for secret in [SECRET, &token] {
            assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()), "{}", file.display());
        }
    }

    // What a viewer sees of the same app.
    let seen = viewer.json("GET", &path, Value::Null).await;
    assert_eq!((&seen["config"], &seen["name"]), (&Value::Null, &json!("shop")));
    let overview = viewer.json("GET", &format!("/api/servers/{server}/deploy"), Value::Null).await;
    assert_eq!(overview["apps"][0]["config"], Value::Null);
    assert!(!overview.to_string().contains("DB_URL"));

    // An admin in the browser reads the values, and that is noted; a viewer does not.
    assert_eq!(viewer.call("GET", &format!("{path}/env"), Value::Null).await.status(), 403);
    assert_eq!(hub.json("GET", &format!("{path}/env"), Value::Null).await, json!({ "env": { "DB_URL": SECRET } }));
    let activity = hub.json("GET", &format!("/api/servers/{server}/deploy/activity"), Value::Null).await.to_string();
    assert!(activity.contains("values of the variables shown") && !activity.contains(SECRET));
}

#[tokio::test]
async fn deploy_events_stay_inside_the_servers_of_a_viewer() {
    let hub = Hub::ready().await;
    let (mine, _) = server(&hub).await;
    let (other, _) = server(&hub).await;
    let (_, viewer) = hub.join("viewer", "viewer", &[], &[&mine]).await;
    let mut stream = viewer.call("GET", "/api/events", Value::Null).await.into_body().into_data_stream();
    app_on(&hub, &other, "bank").await;
    app_on(&hub, &mine, "shop").await;
    for event in ["project", "deploy", "project"] {
        let text = String::from_utf8(stream.next().await.unwrap().unwrap().to_vec()).unwrap();
        assert!(text.starts_with(&format!("event: {event}\n")) && text.contains(&format!(r#""server_id":"{mine}""#)) && !text.contains("bank"), "{text}");
    }
}

#[tokio::test]
async fn the_key_file_is_made_once() {
    use std::os::unix::fs::PermissionsExt;
    let hub = Hub::ready().await;
    let (server, _) = server(&hub).await;
    let (id, second) = (app_on(&hub, &server, "shop").await, app_on(&hub, &server, "bank").await);
    let file = hub.app.config.data_dir.join("temuku.key");
    assert!(!file.exists(), "without a value there is nothing to protect");
    let env = format!("/api/deploy/apps/{id}/env");
    hub.json("PUT", &env, json!({ "set": { "A": SECRET } })).await;
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let key = std::fs::read(&file).unwrap();
    assert!(vault::check(&hub.app).is_ok());

    std::fs::remove_file(&file).unwrap();
    for (method, path, body) in [("PUT", env.clone(), json!({ "set": { "B": "x" } })), ("POST", format!("/api/deploy/apps/{id}/deploys"), json!({ "tag": "v1" }))] {
        assert_eq!(code(hub.call(method, &path, body.clone()).await).await, "key_missing");
        assert!(!file.exists(), "a second key would hide that the first one is gone");
    }
    assert_eq!(vault::check(&hub.app).unwrap_err().code, "key_missing");
    std::fs::write(&file, auth::random_hex(32)).unwrap();
    assert_eq!(code(hub.call("PUT", &env, json!({ "set": { "B": "x" } })).await).await, "key_missing", "another key");
    std::fs::write(&file, "").unwrap();
    assert_eq!(code(hub.call("PUT", &env, json!({ "set": { "B": "x" } })).await).await, "key_missing", "an empty file");
    assert_eq!(app(&hub, &id).await["config"]["env_keys"], json!(["A"]), "reading still works");
    std::fs::write(&file, key).unwrap();
    hub.json("PUT", &env, json!({ "set": { "B": "x" } })).await;

    // A value copied to another row does not open there.
    hub.app.conn().execute("UPDATE services SET secrets = (SELECT secrets FROM services WHERE id = ?) WHERE id = ?", [&id, &second]).unwrap();
    assert_eq!(hub.call("PUT", &format!("/api/deploy/apps/{second}/env"), json!({ "remove": ["A"] })).await.status(), 500);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_right_token_opens_a_door() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (id, agent_token) = hub.enroll().await;
    let install = hub.json("POST", &format!("/api/servers/{id}/deployer"), Value::Null).await;
    let token = token_in(install["install_command"].as_str().unwrap());
    let shop = app_on(&hub, &id, "shop").await;
    let deploy_token = token_of(&hub, &shop).await;

    let path = "/api/deployer/live";
    let bearer = |t: &str| ("authorization", format!("Bearer {t}"));
    assert_eq!(dial(addr, path, &[]).err(), Some(401));
    for wrong in ["", "tmr_wrong", &agent_token, &deploy_token] {
        assert_eq!(dial(addr, path, &[bearer(wrong)]).err(), Some(401), "{wrong}");
    }
    assert_eq!(dial(addr, path, &[bearer(&token), ("origin", "https://temuku.test".into())]).err(), Some(403));
    assert_eq!(dial(addr, "/api/agent/live", &[bearer(&token)]).err(), Some(401), "not the token of an agent");

    let deploy = |token: String| {
        let hub = &hub;
        async move { ci(hub, "POST", "/api/ci/deploy", &token, json!({ "tag": "v1" })).await }
    };
    for wrong in ["", "tmd_wrong", &agent_token, &token] {
        assert_eq!(code(deploy(wrong.into()).await).await, "invalid_token", "{wrong}");
    }
    assert_eq!(hub.call("POST", "/api/ci/deploy", json!({ "tag": "v1" })).await.status(), 401, "a login is not a deploy token");
    assert_eq!(deploy(deploy_token.clone()).await.status(), 202);
    assert!(app(&hub, &shop).await["config"]["token"]["last_used"].is_i64());
    // It opens nothing else.
    let req = Request::get("/api/servers").header("authorization", format!("Bearer {deploy_token}")).body(Body::empty()).unwrap();
    assert_eq!(hub.send(req).await.status(), 401);

    hub.clock(now() + 31 * db::DAY);
    assert_eq!(code(deploy(deploy_token.clone()).await).await, "invalid_token", "expired");
    hub.clock(0);
    let second = token_of(&hub, &shop).await;
    assert_eq!(deploy(deploy_token).await.status(), 401, "replaced");
    assert_eq!(deploy(second.clone()).await.status(), 202);
    assert_eq!(hub.call("DELETE", &format!("/api/deploy/apps/{shop}/token"), Value::Null).await.status(), 204);
    assert_eq!(deploy(second).await.status(), 401, "revoked");
    assert_eq!(app(&hub, &shop).await["config"]["token"], Value::Null);
    for days in [0, 366] {
        assert_eq!(hub.call("POST", &format!("/api/deploy/apps/{shop}/token"), json!({ "days": days })).await.status(), 400);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_ends_with_its_token() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (id, token) = server(&hub).await;
    let connected = async || hub.json("GET", &format!("/api/servers/{id}/deploy"), Value::Null).await["deployer"]["connected"] == true;
    let wait = async |state: bool| {
        for _ in 0..200 {
            if connected().await == state {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("connected never became {state}");
    };
    let mut first = connect(addr, &token);
    wait(true).await;
    let mut second = connect(addr, &token);
    assert_eq!(heard(&mut first), None, "one connection per server");
    assert!(connected().await);
    let install = hub.json("POST", &format!("/api/servers/{id}/deployer"), Value::Null).await;
    assert_eq!(heard(&mut second), None, "a new token ends the old connection");
    let mut third = connect(addr, &token_in(install["install_command"].as_str().unwrap()));
    wait(true).await;
    let app = app_on(&hub, &id, "shop").await;
    let path = format!("/api/servers/{id}/deployer");
    assert_eq!(code(hub.call("DELETE", &path, Value::Null).await).await, "has_apps");
    assert_eq!(hub.call("DELETE", &format!("/api/deploy/apps/{app}"), json!({ "name": "shop" })).await.status(), 204);
    assert_eq!(hub.call("DELETE", &path, Value::Null).await.status(), 204);
    assert_eq!(heard(&mut third), None);
    assert_eq!(hub.json("GET", &format!("/api/servers/{id}/deploy"), Value::Null).await["deployer"], Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn one_runs_and_one_waits() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    let ci_token = token_of(&hub, &id).await;
    let by_ci = async |tag: &str| {
        let res = ci(&hub, "POST", "/api/ci/deploy", &ci_token, json!({ "tag": tag })).await;
        assert_eq!(res.status(), 202);
        read(res).await
    };
    let v1 = by_ci("v1").await;
    assert_eq!((&v1["status"], &v1["finished"]), (&json!("queued"), &json!(false)), "queued is not deployed");
    assert_eq!(by_ci("v1").await["id"], v1["id"], "waiting: the same deploy");
    let mut ws = connect(addr, &token);
    let first = hear(&mut ws);
    assert_eq!(first["job"].as_str().unwrap().to_string(), v1["id"].as_str().unwrap());
    assert_eq!(by_ci("v1").await["id"], v1["id"], "running: the same deploy");

    let (v2, v3) = (by_ci("v2").await, by_ci("v3").await);
    let status = async |d: &Value| read(ci(&hub, "GET", &format!("/api/ci/deploy/{}", d["id"].as_str().unwrap()), &ci_token, Value::Null).await).await;
    let replaced = status(&v2).await;
    assert_eq!((&replaced["status"], &replaced["finished"]), (&json!("superseded"), &json!(true)));
    assert_eq!((status(&v1).await["status"].as_str(), status(&v3).await["status"].as_str()), (Some("running"), Some("queued")));

    // CI waits for the result, and gets it as soon as it is there.
    let path = format!("/api/ci/deploy/{}?wait=50", v1["id"].as_str().unwrap());
    let (waited, ()) = tokio::join!(ci(&hub, "GET", &path, &ci_token, Value::Null), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        say(&mut ws, done(v1["id"].as_str().unwrap(), false));
    });
    assert_eq!(read(waited).await, json!({ "id": v1["id"], "status": "failed", "finished": true, "message": "The health check failed." }));
    let next = hear(&mut ws);
    assert_eq!(next["action"]["tag"], "v3", "v2 never reaches the server");
    say(&mut ws, done(v2["id"].as_str().unwrap(), true));
    say(&mut ws, done(v3["id"].as_str().unwrap(), true));
    until(&hub, &id, "/latest/status", "succeeded").await;
    assert_eq!(status(&v2).await["status"], "superseded", "a finished one stays");
    assert_eq!(app(&hub, &id).await["current"]["id"], v3["id"]);
    // A changed config makes the same tag something new.
    let again = by_ci("v3").await;
    assert_ne!(again["id"], v3["id"]);
    hear(&mut ws);
    hub.json("PATCH", &format!("/api/deploy/apps/{id}"), json!({ "port": 4000 })).await;
    assert_ne!(by_ci("v3").await["id"], again["id"]);
    // A deploy that waits is not lost to a restart.
    let res = hub.call("POST", &format!("/api/deploy/apps/{id}/action"), json!({ "action": "restart" })).await;
    assert_eq!(code(res).await, "deploy_waiting");

    // Waiting costs the hub a connection, so a token has five of them.
    let held = async || ci(&hub, "GET", &format!("/api/ci/deploy/{}?wait=1", again["id"].as_str().unwrap()), &ci_token, Value::Null).await.status();
    let (a, b, c, d, e, f) = tokio::join!(held(), held(), held(), held(), held(), held());
    assert_eq!([a, b, c, d, e, f].iter().filter(|s| s.as_u16() == 429).count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_of_the_hub_fails_nothing() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let (shop, bank) = (app_on(&hub, &server, "shop").await, app_on(&hub, &server, "bank").await);
    hub.json("PUT", &format!("/api/deploy/apps/{shop}/env"), json!({ "set": { "A": SECRET } })).await;
    let mut ws = connect(addr, &token);
    let job = ask(&hub, &shop, json!({ "tag": "v1" })).await;
    let before = hear(&mut ws);
    let other = ask(&hub, &bank, json!({ "tag": "v1" })).await;
    hear(&mut ws);
    let waiting = ask(&hub, &shop, json!({ "tag": "v2" })).await;
    drop(ws);

    let hub = restarted(&hub);
    // It ran for longer than allowed, but the deployer could not say how it ended.
    let later = now() + 800;
    hub.app.conn().execute("UPDATE deploys SET started_at = started_at - 5000 WHERE started_at IS NOT NULL", []).unwrap();
    deploy::tick(&hub.app, later).unwrap();
    assert_eq!(count(&hub, "SELECT count(*) FROM deploys WHERE status = 'failed'"), 0);
    let addr = listen(&hub).await;
    // One finished while the hub was away, the other still runs.
    let result = json!({ "job": other, "ok": true, "message": "Serves now.", "digest": DIGEST, "warnings": [] });
    let mut ws = dial_deployer(addr, &token, hello(json!([result]), json!([{ "app": "p-bank", "status": "running", "job": other }])));
    assert_eq!(hear(&mut ws), before, "the same job again, which changes nothing for a deployer that has it");
    let seen = until(&hub, &bank, "/latest/status", "succeeded").await;
    assert_eq!(seen["current"]["id"], json!(other));
    say(&mut ws, done(&job, true));
    assert_eq!(hear(&mut ws)["job"].as_str().unwrap().to_string(), waiting);

    // The deployer restarts and repeats its last results. Nothing happens twice.
    drop(ws);
    let old = json!({ "job": job, "ok": false, "message": "x", "digest": null, "warnings": [] });
    let mut ws = dial_deployer(addr, &token, hello(json!([result, old]), json!([])));
    assert_eq!(hear(&mut ws)["job"].as_str().unwrap().to_string(), waiting);
    let seen = app(&hub, &shop).await;
    assert_eq!((&seen["current"]["id"], &seen["current"]["status"]), (&json!(job), &json!("succeeded")));
    assert_eq!(seen["status"], "unknown", "the deployer did not name it, which does not mean that it is gone");
}

#[tokio::test(flavor = "multi_thread")]
async fn late_deploys_fail() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    let start = now();
    ask(&hub, &id, json!({ "tag": "v1" })).await;
    deploy::tick(&hub.app, start + 14 * 60).unwrap();
    assert_eq!(app(&hub, &id).await["latest"]["status"], "queued");
    deploy::tick(&hub.app, start + 16 * 60).unwrap();
    let seen = app(&hub, &id).await;
    assert_eq!(seen["latest"]["status"], "failed");
    assert!(seen["latest"]["message"].as_str().unwrap().contains("not connected"), "{seen}");

    let mut ws = connect(addr, &token);
    let job = ask(&hub, &id, json!({ "tag": "v2" })).await;
    hear(&mut ws);
    let waiting = ask(&hub, &id, json!({ "tag": "v3" })).await;
    deploy::tick(&hub.app, start + 29 * 60).unwrap();
    assert_eq!(app(&hub, &id).await["latest"]["status"], "queued", "behind another deploy it may wait as long as that takes");
    deploy::tick(&hub.app, start + 31 * 60).unwrap();
    assert_eq!(hear(&mut ws)["job"].as_str().unwrap().to_string(), waiting, "the next one starts");
    // The slow one worked after all. It stays failed, but the page says what serves.
    say(&mut ws, done(&job, true));
    say(&mut ws, json!({ "type": "apps", "apps": [{ "app": "p-shop", "status": "running", "job": job }] }));
    let seen = until(&hub, &id, "/current/id", job).await;
    assert_eq!(seen["current"]["status"], "failed");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deploy_that_replaced_nothing_stays_current() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    let mut ws = connect(addr, &token);
    let first = ask(&hub, &id, json!({ "tag": "v1" })).await;
    hear(&mut ws);
    say(&mut ws, done(&first, true));
    until(&hub, &id, "/current/id", first.clone()).await;
    // The same spec again: the deployer keeps the container of the first one and answers that nothing was replaced.
    let again = ask(&hub, &id, json!({ "tag": "v1" })).await;
    hear(&mut ws);
    say(&mut ws, done(&again, true));
    until(&hub, &id, "/current/id", again.clone()).await;
    // Its report still names the first job. That must not bring the first deploy back as what serves.
    say(&mut ws, json!({ "type": "apps", "apps": [{ "app": "p-shop", "status": "failing", "job": first }] }));
    let seen = until(&hub, &id, "/status", "failing").await;
    assert_eq!(seen["current"]["id"], json!(again), "{seen}");
    // A rollback is a newer deploy of its own, so the deployer naming it moves the current one as usual.
    say(&mut ws, json!({ "type": "apps", "apps": [{ "app": "p-shop", "status": "running", "job": again }] }));
    until(&hub, &id, "/status", "running").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn domains_show_what_the_deployer_saw_and_can_be_checked_again() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    let path = format!("/api/deploy/apps/{id}/domains/check");
    let check = || hub.call("POST", &path, Value::Null);
    let with_version = |version: &str, apps: Value| {
        let mut h = hello(json!([]), apps);
        h["version"] = json!(version);
        h
    };
    {
        let _old = dial_deployer(addr, &token, with_version("1.1.0", json!([{ "app": "p-shop", "status": "running" }])));
        until(&hub, &id, "/status", "running").await;
        assert_eq!(code(check().await).await, "deployer_outdated");
    }
    let seen = json!([
        { "domain": "shop.example.com", "state": "ready", "expires": 2_000_000_000, "checked": 100 },
        { "domain": "other.example.com", "state": "ready", "checked": 100 },
    ]);
    let mut ws = dial_deployer(addr, &token, with_version(deploy::DOMAINS_SINCE, json!([{ "app": "p-shop", "status": "running", "domains": seen }])));
    let shown = until(&hub, &id, "/domain_states/0/state", "ready").await;
    assert_eq!(shown["domain_states"], json!([{ "domain": "shop.example.com", "state": "ready", "expires": 2_000_000_000, "checked": 100 }]), "only domains of the app");
    say(&mut ws, json!({ "type": "apps", "apps": [{ "app": "p-shop", "status": "running", "domains": [{ "domain": "shop.example.com", "state": "waiting", "checked": 160 }] }] }));
    until(&hub, &id, "/domain_states/0/state", "waiting").await;
    assert_eq!(check().await.status(), 202);
    assert_eq!(hear(&mut ws), json!({ "type": "check_domains", "app": "p-shop" }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_points_dns_at_the_addresses_its_deployer_found_or_the_one_set() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let mut h = hello(json!([]), json!([]));
    h["addresses"] = json!(["93.184.216.34", "10.0.0.1", "2606:4700:4700::1111", "nonsense"]);
    let _ws = dial_deployer(addr, &token, h);
    let path = format!("/api/servers/{server}");
    let mut shown = Value::Null;
    for _ in 0..200 {
        shown = hub.json("GET", &path, Value::Null).await;
        if shown["server"]["addresses"] != json!([]) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(shown["server"]["addresses"], json!(["93.184.216.34", "2606:4700:4700::1111"]), "only public ones: {shown}");
    let set = hub.json("PATCH", &path, json!({ "public_address": " 198.18.0.9 " })).await;
    assert_eq!((set["addresses"].clone(), set["public_address"].clone()), (json!(["198.18.0.9"]), json!("198.18.0.9")), "the one set wins");
    for wrong in ["10.0.0.300", "127.0.0.1", "shop.example.com"] {
        assert_eq!(code(hub.call("PATCH", &path, json!({ "public_address": wrong })).await).await, "invalid_address", "{wrong}");
    }
    let cleared = hub.json("PATCH", &path, json!({ "public_address": "" })).await;
    assert_eq!(cleared["addresses"], json!(["93.184.216.34", "2606:4700:4700::1111"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_domain_that_worked_alerts_when_it_breaks_or_its_certificate_is_not_renewed() {
    let hub = Hub::ready().await;
    let (server, _) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    let t0 = now();
    let report = |at: i64, state: &str, expires: Option<i64>| {
        hub.clock(t0 + at);
        let mut domain = json!({ "domain": "shop.example.com", "state": state, "checked": t0 + at });
        if let Some(end) = expires {
            domain["expires"] = json!(t0 + end);
        }
        let s = serde_json::from_value(json!({ "app": "p-shop", "status": "running", "domains": [domain] })).unwrap();
        deploy::states(&hub.app, &server, &[s], false).unwrap();
    };
    let alerts = || -> Vec<(String, Option<String>, i64)> {
        let conn = hub.app.conn();
        let mut q = conn.prepare("SELECT message, CASE WHEN resolved_at IS NULL THEN NULL ELSE resolve_message END, resolve_state FROM alerts WHERE kind = 'domain' ORDER BY rowid").unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect()
    };
    const DAY: i64 = 86_400;

    // Waiting for its DNS record from the start: it never worked, so no alert.
    report(0, "waiting", None);
    report(700, "waiting", None);
    assert!(alerts().is_empty(), "a new domain without its record yet");

    report(800, "ready", Some(60 * DAY));
    report(900, "waiting", None);
    report(1400, "waiting", None);
    assert!(alerts().is_empty(), "under 10 minutes passes");
    report(1500, "waiting", None);
    let open = alerts();
    assert_eq!(open.len(), 1);
    assert!(open[0].0.contains("shop.example.com no longer leads to this server"), "{open:?}");
    report(1600, "waiting", None);
    assert_eq!(alerts().len(), 1, "one alert while it stays broken");
    report(1700, "ready", Some(60 * DAY));
    assert!(alerts()[0].1.as_deref().is_some_and(|m| m.ends_with("shop.example.com works again.")));

    // A certificate that was not renewed, and then was.
    report(1800, "ready", Some(5 * DAY));
    assert!(alerts()[1].0.contains("the certificate of shop.example.com ends on"), "{:?}", alerts());
    report(1900, "issuing", None);
    assert!(alerts()[1].1.is_none(), "a short failure leaves the alert as it is");
    report(2000, "ready", Some(89 * DAY));
    assert!(alerts()[1].1.as_deref().is_some_and(|m| m.ends_with("works again.")));

    // A domain taken off the app ends its alert without a message.
    report(2100, "ready", Some(5 * DAY));
    assert_eq!(alerts().len(), 3);
    hub.json("PATCH", &format!("/api/deploy/apps/{id}"), json!({ "domains": ["other.example.com"] })).await;
    report(2200, "ready", Some(5 * DAY));
    let gone = &alerts()[2];
    assert_eq!((gone.1.as_deref(), gone.2), (Some(""), 2), "resolved, never told: {gone:?}");
    hub.clock(0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hostile_deployer_reaches_only_its_own_server() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (bad, bad_token) = server(&hub).await;
    let (good, good_token) = server(&hub).await;
    let (evil, shop) = (app_on(&hub, &bad, "shop").await, app_on(&hub, &good, "shop").await);
    let mut victim = connect(addr, &good_token);
    let job = ask(&hub, &shop, json!({ "tag": "v1" })).await;
    hear(&mut victim);
    let number = job.clone();
    let mine = ask(&hub, &evil, json!({ "tag": "v1" })).await;

    let lie = json!({ "job": number, "ok": true, "message": "mine", "digest": DIGEST, "warnings": [] });
    let states = json!([{ "app": "p-shop", "status": "failing", "job": number }, { "app": "nobody", "status": "running", "job": 1 }]);
    let mut ws = dial_deployer(addr, &bad_token, hello(json!([lie]), states.clone()));
    hear(&mut ws);
    say(&mut ws, json!({ "type": "step", "job": number, "step": "switching" }));
    say(&mut ws, done(&job, true));
    say(&mut ws, json!({ "type": "apps", "apps": states }));
    say(&mut ws, json!({ "type": "log", "stream": 7, "lines": ["nobody asked"] }));
    let mut long = done(&mine, false);
    long["message"] = json!(format!("line\nline {}", "x".repeat(100_000)));
    long["warnings"] = json!(vec!["w"; 5000]);
    say(&mut ws, long);
    let seen = until(&hub, &evil, "/latest/status", "failed").await;
    assert!(seen["latest"]["message"].as_str().unwrap().len() <= 1000 && !seen["latest"]["message"].as_str().unwrap().contains('\n'));
    assert_eq!(seen["latest"]["warnings"].as_array().unwrap().len(), 10);
    assert_eq!((&seen["status"], &seen["current"]), (&json!("failing"), &Value::Null), "a deploy of another app is never its current one");
    let seen = app(&hub, &shop).await;
    assert_eq!((&seen["latest"]["status"], &seen["latest"]["step"], &seen["status"]), (&json!("running"), &Value::Null, &json!("new")));

    for (what, messages) in [
        ("not JSON", vec![Message::text("{")]),
        ("binary", vec![Message::binary(&b"x"[..])]),
        ("an unknown type", vec![Message::text(r#"{"type":"run_shell"}"#)]),
        ("a second hello", vec![Message::text(hello(json!([]), json!([])).to_string())]),
        ("too large", vec![Message::text("x".repeat(MAX_DEPLOY_MESSAGE + 1))]),
        ("a flood", vec![Message::text(r#"{"type":"apps","apps":[]}"#); 2000]),
        ("a flood of pings", vec![Message::Ping(Default::default()); 2000]),
        ("a flood of logs", vec![Message::text(format!(r#"{{"type":"log","stream":1,"lines":["{}"]}}"#, "x".repeat(1_000_000))); 20]),
    ] {
        let mut ws = connect(addr, &bad_token);
        for m in messages {
            if ws.send(m).is_err() {
                break;
            }
        }
        assert!(hung_up(&mut ws), "{what}");
    }
    say(&mut victim, done(&job, true));
    until(&hub, &shop, "/latest/status", "succeeded").await;
    // Not even a good deploy of somebody else can be claimed.
    let mut ws = connect(addr, &bad_token);
    say(&mut ws, json!({ "type": "apps", "apps": [{ "app": "p-shop", "status": "stopped", "job": number }] }));
    let seen = until(&hub, &evil, "/status", "stopped").await;
    assert_eq!(seen["current"], Value::Null);
    assert_eq!(count(&hub, "SELECT count(current_id) FROM deploy_apps"), 1, "nor is it stored");
    assert_eq!(app(&hub, &shop).await["status"], "running");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restored_hub_takes_the_jobs_of_before_for_none_of_its_own() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    for claimed in [json!(41), json!(i64::MAX), json!("k8vq2m1x0c7w5r3t9y6u4p2n")] {
        let result = json!({ "job": claimed, "ok": true, "message": "x", "digest": DIGEST, "warnings": [] });
        let mut ws = dial_deployer(addr, &token, hello(json!([result]), json!([])));
        let seen = async || hub.json("GET", &format!("/api/servers/{server}/deploy"), Value::Null).await;
        while seen().await["deployer"]["connected"] == false {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        // The answer to a log request shows that hello is done.
        let logs = hub.call("GET", &format!("/api/deploy/apps/{id}/logs"), Value::Null).await;
        hear(&mut ws);
        drop(logs);
        drop(ws);
        let job = ask(&hub, &id, json!({ "tag": "v1" })).await;
        assert!(job.len() == 24 && job.starts_with(|c: char| c.is_ascii_lowercase()) && claimed != json!(job), "{claimed}");
        while seen().await["deployer"]["connected"] == true {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn another_protocol_is_turned_away() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    ask(&hub, &id, json!({ "tag": "v1" })).await;
    // Only the two fields that every version has.
    let mut ws = dial_deployer(addr, &token, json!({ "type": "hello", "protocol": DEPLOY_PROTOCOL + 1, "version": "9.0.0" }));
    assert_eq!(heard(&mut ws), None, "no job for it");
    let seen = hub.json("GET", &format!("/api/servers/{server}/deploy"), Value::Null).await;
    assert_eq!((&seen["deployer"]["outdated"], &seen["deployer"]["connected"], &seen["deployer"]["version"]), (&json!(true), &json!(false), &json!("9.0.0")));
    assert_eq!(seen["apps"][0]["latest"]["status"], "queued");
    for first in [json!({ "type": "apps", "apps": [] }), json!([])] {
        let mut ws = dial_deployer(addr, &token, first);
        assert_eq!(heard(&mut ws), None, "hello comes first");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_brings_everything_back() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    let path = format!("/api/deploy/apps/{id}");
    let mut ws = connect(addr, &token);
    hub.json("PUT", &format!("{path}/env"), json!({ "set": { "MODE": "old" } })).await;
    let jobs = json!([{ "name": "nightly", "schedule": "0 3 * * *", "command": ["rake", "cleanup"], "limit_secs": 600 }]);
    let old = json!({ "pre_deploy": ["rake", "db:migrate"], "command": ["web", "--old"], "restart": { "policy": "on_failure", "retries": 3 }, "cron": jobs });
    hub.json("PATCH", &path, old.clone()).await;
    let first = ask(&hub, &id, json!({ "tag": "v1" })).await;
    let before = hear(&mut ws);
    assert_eq!((&before["action"]["pre_deploy"], &before["action"]["command"], &before["action"]["restart"]), (&old["pre_deploy"], &old["command"], &old["restart"]));
    assert_eq!(before["action"]["cron"], jobs);
    say(&mut ws, done(&first, true));
    until(&hub, &id, "/current/id", first.clone()).await;
    let cannot = hub.call("POST", &format!("{path}/deploys"), json!({ "rollback_to": first })).await;
    assert_eq!(code(cannot).await, "cannot_roll_back", "it serves already");

    hub.json("PUT", &format!("{path}/env"), json!({ "set": { "MODE": "new" } })).await;
    let new = json!({ "port": 4000, "domains": ["new.example.com"], "memory_mb": 256, "pre_deploy": [], "command": ["web", "--new"], "restart": { "policy": "always" }, "cron": [] });
    let seen = hub.json("PATCH", &path, new).await;
    assert_eq!(seen["config"]["pending"], true);
    let second = ask(&hub, &id, json!({ "tag": "v2" })).await;
    let run = hear(&mut ws);
    assert_eq!((&run["action"]["env"], &run["action"]["command"]), (&json!({ "MODE": "new" }), &json!(["web", "--new"])));
    assert!(["pre_deploy", "restart", "cron"].iter().all(|k| run["action"].get(k).is_none()), "left out when not used: {run}");
    say(&mut ws, done(&second, true));
    let seen = until(&hub, &id, "/current/id", second.clone()).await;
    assert_eq!(seen["config"]["pending"], false);

    // A rollback that fails leaves the saved config of v2 alone.
    let failed = ask(&hub, &id, json!({ "rollback_to": first })).await;
    hear(&mut ws);
    say(&mut ws, done(&failed, false));
    let seen = until(&hub, &id, "/latest/status", "failed").await;
    assert_eq!((&seen["current"]["id"], &seen["config"]["tag"], &seen["config"]["port"], &seen["config"]["pending"]), (&json!(second), &json!("v2"), &json!(4000), &json!(false)));

    let third = ask(&hub, &id, json!({ "rollback_to": first })).await;
    let run = hear(&mut ws);
    let mut expected = before["action"].clone();
    expected["digest"] = json!(DIGEST);
    assert_eq!(run["action"], expected, "env, domain, port and memory of v1, by digest");
    say(&mut ws, done(&third, true));
    let seen = until(&hub, &id, "/current/id", third).await;
    // The saved config is that of v1 again, so nothing waits that would bring v2 back.
    assert_eq!((&seen["current"]["kind"], &seen["current"]["tag"], &seen["config"]["pending"]), (&json!("rollback"), &json!("v1"), &json!(false)));
    assert_eq!((&seen["config"]["tag"], &seen["config"]["port"], &seen["config"]["domains"]), (&json!("v1"), &json!(3000), &json!(["shop.example.com"])));
    assert_eq!((&seen["config"]["pre_deploy"], &seen["config"]["command"], &seen["config"]["restart"]), (&old["pre_deploy"], &old["command"], &old["restart"]));
    assert_eq!(seen["config"]["cron"], jobs, "the jobs of that version are back");
    assert_eq!(hub.json("GET", &format!("{path}/env"), json!(null)).await["env"], json!({ "MODE": "old" }));

    // Its old domain belongs to somebody else by now.
    hub.json("PATCH", &path, json!({ "domains": ["elsewhere.example.com"] })).await;
    let other = app_on(&hub, &server, "shop2").await;
    hub.json("PATCH", &format!("/api/deploy/apps/{other}"), json!({ "domains": ["shop.example.com"] })).await;
    let res = hub.call("POST", &format!("{path}/deploys"), json!({ "rollback_to": first })).await;
    assert_eq!(code(res).await, "domain_taken");

    // Only what can come back keeps its encrypted copy.
    for n in 0..25 {
        let job = ask(&hub, &id, json!({ "tag": format!("n{n}") })).await;
        hear(&mut ws);
        say(&mut ws, done(&job, n % 5 != 0));
        until(&hub, &id, "/latest/status", if n % 5 != 0 { "succeeded" } else { "failed" }).await;
    }
    for _ in 0..200 {
        if count(&hub, "SELECT count(*) FROM deploys WHERE spec IS NOT NULL") == 20 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("not 20 deploys with a spec");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_deployer_gets_no_command_and_a_stopped_app_says_how_it_ended() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    let path = format!("/api/deploy/apps/{id}");
    let mut old = hello(json!([]), json!([]));
    old["version"] = json!("0.5.0");
    let ws = dial_deployer(addr, &token, old);
    while hub.json("GET", &format!("/api/servers/{server}/deploy"), Value::Null).await["deployer"]["version"] != "0.5.0" {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    hub.json("PATCH", &path, json!({ "command": ["web", "--token=s3cret-arg"] })).await;
    let jobs = json!([{ "name": "nightly", "schedule": "0 3 * * *", "command": ["rake", "cleanup"], "limit_secs": 600 }]);
    hub.json("PATCH", &path, json!({ "command": [], "cron": jobs })).await;
    assert_eq!(code(hub.call("POST", &format!("{path}/deploys"), json!({ "tag": "v1" })).await).await, "deployer_outdated", "scheduled jobs too");
    hub.json("PATCH", &path, json!({ "cron": [], "noindex": true })).await;
    assert_eq!(code(hub.call("POST", &format!("{path}/deploys"), json!({ "tag": "v1" })).await).await, "deployer_outdated", "hidden from search engines too");
    hub.json("PATCH", &path, json!({ "command": ["web", "--token=s3cret-arg"], "noindex": false })).await;
    let res = hub.call("POST", &format!("{path}/deploys"), json!({ "tag": "v1" })).await;
    assert_eq!(res.status(), 409);
    let body = read(res).await;
    assert!(body["error"]["code"] == "deployer_outdated" && !body.to_string().contains("s3cret"), "{body}");
    // Without the new settings too: a deployer before 1.1.0 refuses a CUID2 as its job.
    hub.json("PATCH", &path, json!({ "command": [] })).await;
    let res = hub.call("POST", &format!("{path}/deploys"), json!({ "tag": "v1" })).await;
    assert_eq!((res.status(), code(res).await), (StatusCode::CONFLICT, "deployer_outdated".to_string()));
    drop(ws);
    let mut ws = dial_deployer(addr, &token, hello(json!([]), json!([])));
    let job = ask(&hub, &id, json!({ "tag": "v1" })).await;
    let run = hear(&mut ws);
    assert!(["pre_deploy", "command", "restart", "noindex"].iter().all(|k| run["action"].get(k).is_none()), "{run}");
    say(&mut ws, done(&job, true));
    until(&hub, &id, "/current/id", job.clone()).await;

    // Docker gave up restarting it.
    say(&mut ws, json!({ "type": "apps", "apps": [{ "app": "p-shop", "status": "stopped", "job": job, "exit_code": 3 }] }));
    let seen = until(&hub, &id, "/exit_code", 3).await;
    assert_eq!(seen["status"], "stopped");
    say(&mut ws, json!({ "type": "apps", "apps": [{ "app": "p-shop", "status": "running", "job": job }] }));
    until(&hub, &id, "/exit_code", Value::Null).await;
}

#[tokio::test]
async fn hostile_input_is_refused() {
    let hub = Hub::ready().await;
    let (server, _) = server(&hub).await;
    let apps = format!("/api/projects/{}/apps", project_on(&hub, &server).await);
    let image = "ghcr.io/acme/shop";
    for name in ["", "Shop", "-a", "a b", "../x", "a;reboot", "a\n", "ä", &"a".repeat(41)] {
        // Spaces around a name are cut, so a line break at the end is harmless.
        let expected = if name == "a\n" { 200 } else { 400 };
        assert_eq!(hub.call("POST", &apps, json!({ "name": name, "image": image })).await.status(), expected, "{name:?}");
    }
    for bad in ["", "shop", "ghcr.io/acme/shop:v1", "ghcr.io/acme/shop@sha256:1", "ghcr.io/../x", "GHCR.io/a/b", "ghcr.io/a/b --privileged", "http://ghcr.io/a/b"] {
        assert_eq!(code(hub.call("POST", &apps, json!({ "name": "x", "image": bad })).await).await, "invalid_image", "{bad}");
    }
    for config in [
        json!({ "port": 80, "domains": ["a.com`) || HostRegexp(`.*"] }),
        json!({ "port": 80, "domains": ["localhost"] }),
        json!({ "port": 80, "domains": ["10.0.0.1"] }),
        json!({ "port": 80, "domains": ["*.*.example.com"] }),
        json!({ "port": 80, "domains": ["{{ env }}.example.com"] }),
        json!({ "domains": ["a.example.com"] }),
        json!({ "port": 0 }),
        json!({ "port": 70000 }),
        json!({ "port": "80; reboot" }),
        json!({ "port": 80, "health_path": "http://169.254.169.254/" }),
        json!({ "port": 80, "blocked_paths": ["/a`)"] }),
        json!({ "port": 80, "blocked_paths": ["/../etc"] }),
        json!({ "volumes": [{ "name": "data", "path": "/proc/self" }] }),
        json!({ "volumes": [{ "name": "/etc", "path": "/data" }] }),
        json!({ "volumes": [{ "name": "data", "path": "/a" }, { "name": "data", "path": "/b" }] }),
        json!({ "volumes": [{ "name": "a", "path": "/a" }, { "name": "b", "path": "/a" }] }),
        json!({ "volumes": [{ "name": "a", "path": "/a", "driver_opts": {} }] }),
        json!({ "health_secs": 0 }),
        json!({ "stop_secs": 0 }),
        json!({ "port": 80, "blocked_paths": ["/"] }),
        json!({ "port": 80, "domains": ["a.test"], "blocked_paths": ["/.well-known"] }),
        json!({ "stop_secs": 100_000 }),
        json!({ "memory_mb": 1 }),
        json!({ "privileged": true }),
        json!({ "env_keys": ["A"] }),
        json!({ "command": "rake db:migrate" }),
        json!({ "command": ["", "x"] }),
        json!({ "pre_deploy": ["rake\0x"] }),
        json!({ "pre_deploy": vec!["a"; 51] }),
        json!({ "command": ["a".repeat(4097)] }),
        json!({ "restart": "always" }),
        json!({ "restart": { "policy": "sometimes" } }),
        json!({ "restart": { "policy": "on_failure" } }),
        json!({ "restart": { "policy": "on_failure", "retries": 0 } }),
        json!({ "restart": { "policy": "on_failure", "retries": 101 } }),
        json!({ "restart": { "policy": "never", "retries": 3 } }),
        json!({ "restart": { "policy": "always", "retries": 3 } }),
        json!({ "cron": "0 3 * * * rake" }),
        json!({ "cron": [{ "name": "x", "schedule": "* * * *", "command": ["x"], "limit_secs": 60 }] }),
        json!({ "cron": [{ "name": "x", "schedule": "0 0 30 2 *", "command": ["x"], "limit_secs": 60 }] }),
        json!({ "cron": [{ "name": "x", "schedule": "* * * * *", "command": ["x"], "limit_secs": 5 }] }),
        json!({ "cron": [{ "name": "x", "schedule": "* * * * *", "command": "x", "limit_secs": 60 }] }),
        json!({ "cron": [{ "name": "X Y", "schedule": "* * * * *", "command": ["x"], "limit_secs": 60 }] }),
        json!({ "cron": [{ "name": "x", "schedule": "* * * * *", "command": ["x"], "limit_secs": 60, "user": "root" }] }),
        json!({ "cron": (0..11).map(|i| json!({ "name": format!("j{i}"), "schedule": "* * * * *", "command": ["x"], "limit_secs": 60 })).collect::<Vec<_>>() }),
    ] {
        let mut body = config.clone();
        body["name"] = json!("x");
        body["image"] = json!(image);
        assert_eq!(hub.call("POST", &apps, body).await.status(), 400, "{config}");
        // The same rules hold for a change.
        assert_eq!(hub.call("PATCH", &format!("/api/deploy/apps/{}", hub.first("deploy_apps")), config.clone()).await.status(), 400, "{config}");
    }
    assert_eq!(count(&hub, "SELECT count(*) FROM deploy_apps"), 1, "only the one named a");
    let id = app_on(&hub, &server, "shop").await;
    for tag in ["", "v1 v2", "v1;reboot", "../x", "-v", "v1@sha256:a", &"a".repeat(129)] {
        assert_eq!(code(hub.call("POST", &format!("/api/deploy/apps/{id}/deploys"), json!({ "tag": tag })).await).await, "invalid_tag", "{tag}");
    }
    for body in [json!({}), json!({ "tag": "v1", "rollback_to": "1" }), json!({ "tag": "v1", "privileged": true })] {
        assert_eq!(hub.call("POST", &format!("/api/deploy/apps/{id}/deploys"), body).await.status(), 400);
    }
    let action = format!("/api/deploy/apps/{id}/action");
    assert_eq!(code(hub.call("POST", &action, json!({ "action": "remove" })).await).await, "invalid_action");
    assert_eq!(code(hub.call("POST", &action, json!({ "action": "stop" })).await).await, "not_deployed");

    // Names are free per server, domains too, whatever their case.
    assert_eq!(code(hub.call("POST", &apps, json!({ "name": "shop", "image": image })).await).await, "name_taken");
    let same = json!({ "name": "b", "image": image, "port": 80, "domains": ["free.example.com", "SHOP.example.com"] });
    assert_eq!(code(hub.call("POST", &apps, same).await).await, "domain_taken");
    assert_eq!(count(&hub, "SELECT count(*) FROM deploy_domains"), 1, "nothing of a refused app stays");
    // A file and a volume on the same path would hide each other.
    hub.json("PATCH", &format!("/api/deploy/apps/{id}"), json!({ "volumes": [{ "name": "data", "path": "/data" }] })).await;
    let file = json!({ "set": [{ "path": "/data", "content": "x" }] });
    assert_eq!(hub.call("PUT", &format!("/api/deploy/apps/{id}/files"), file).await.status(), 400);
    let patched = hub.json("PATCH", &format!("/api/deploy/apps/{id}"), json!({ "memory_mb": 64 })).await;
    let cleared = hub.json("PATCH", &format!("/api/deploy/apps/{id}"), json!({ "memory_mb": null })).await;
    assert_eq!((&patched["config"]["memory_mb"], &cleared["config"]["memory_mb"], &cleared["config"]["port"]), (&json!(64), &Value::Null, &json!(3000)));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_goes_only_with_its_containers() {
    let hub = Hub::ready().await;
    hub.telegram();
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    let path = format!("/api/deploy/apps/{id}");
    let mut ws = Some(connect(addr, &token));
    let job = ask(&hub, &id, json!({ "tag": "v1" })).await;
    hear(ws.as_mut().unwrap());
    say(ws.as_mut().unwrap(), done(&job, true));
    until(&hub, &id, "/latest/status", "succeeded").await;
    assert_eq!(code(hub.call("DELETE", &path, json!({ "name": "Shop" })).await).await, "wrong_name");

    let typed = json!({ "name": "shop" });
    let (res, ()) = tokio::join!(hub.call("DELETE", &path, typed.clone()), async {
        let run = hear_aside(&mut ws).await;
        assert_eq!(run["action"], json!({ "do": "remove" }));
        // Nobody may bring it back while it goes.
        assert_eq!(code(hub.call("POST", &format!("{path}/deploys"), json!({ "tag": "v2" })).await).await, "being_removed");
        say(ws.as_mut().unwrap(), done(run["job"].as_str().unwrap(), false));
    });
    assert_eq!((res.status().as_u16(), code(res).await.as_str()), (409, "remove_failed"));
    assert_eq!(app(&hub, &id).await["current"]["id"], json!(job), "it is still there");

    let mut events = hub.app.events.subscribe();
    let (res, ()) = tokio::join!(hub.call("DELETE", &path, typed.clone()), async {
        let run = hear_aside(&mut ws).await;
        say(ws.as_mut().unwrap(), done(run["job"].as_str().unwrap(), true));
    });
    assert_eq!(res.status(), 204);
    assert_eq!(hub.call("GET", &path, Value::Null).await.status(), 404);
    let mut last = Value::Null;
    while let Ok(event) = events.try_recv() {
        if let live::Event::Deploy { json, .. } = event {
            last = serde_json::from_str(&json).unwrap();
        }
    }
    assert_eq!((&last["app"]["latest"]["kind"], &last["app"]["latest"]["status"]), (&json!("remove"), &json!("succeeded")));
    assert!(hub.messages().last().unwrap().contains("p/shop: remove is done"));

    // Without a deployer it would go on running with nobody who knows about it.
    let id = app_on(&hub, &server, "bank").await;
    let job = ask(&hub, &id, json!({ "tag": "v1" })).await;
    hear(ws.as_mut().unwrap());
    say(ws.as_mut().unwrap(), done(&job, true));
    until(&hub, &id, "/latest/status", "succeeded").await;
    drop(ws);
    for _ in 0..200 {
        if !crate::deployer::connected(&hub.app, &server) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(code(hub.call("DELETE", &format!("/api/deploy/apps/{id}"), json!({ "name": "bank" })).await).await, "deployer_offline");
}

#[tokio::test(flavor = "multi_thread")]
async fn logs_reach_admins_only_while_they_look() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    let path = format!("/api/deploy/apps/{id}/logs");
    assert_eq!(code(hub.call("GET", &path, Value::Null).await).await, "deployer_offline");
    let mut ws = connect(addr, &token);
    let (user, second) = hub.join("second", "admin", &[], &[]).await;
    for _ in 0..200 {
        if crate::deployer::connected(&hub.app, &server) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let mut stream = second.call("GET", &path, Value::Null).await.into_body().into_data_stream();
    let asked = hear(&mut ws);
    assert_eq!((&asked["type"], &asked["app"], &asked["tail"]), (&json!("logs"), &json!("p-shop"), &json!(500)));
    let text = async |stream: &mut axum::body::BodyDataStream| String::from_utf8(stream.next().await.unwrap().unwrap().to_vec()).unwrap();
    say(&mut ws, json!({ "type": "log", "stream": asked["stream"], "lines": ["one\r\nevent: server", "two"] }));
    assert_eq!(text(&mut stream).await, "event: log\ndata: [\"one\\r\\nevent: server\",\"two\"]\n\n");
    say(&mut ws, json!({ "type": "log_end", "stream": asked["stream"], "reason": "The container stopped.\nevent: x" }));
    assert_eq!(text(&mut stream).await, "event: end\ndata: The container stopped. event: x\n\n");
    assert!(stream.next().await.is_none());

    // Closing the window stops the stream on the server.
    let stream = second.call("GET", &path, Value::Null).await;
    let asked = hear(&mut ws);
    drop(stream);
    assert_eq!(hear(&mut ws), json!({ "type": "stop_logs", "stream": asked["stream"] }));

    // So does losing the role.
    let mut stream = second.call("GET", &path, Value::Null).await.into_body().into_data_stream();
    let asked = hear(&mut ws);
    hub.json("PATCH", &format!("/api/users/{user}"), json!({ "role": "viewer" })).await;
    assert!(tokio::time::timeout(Duration::from_secs(5), stream.next()).await.unwrap().is_none());
    drop(stream);
    assert_eq!(hear(&mut ws), json!({ "type": "stop_logs", "stream": asked["stream"] }));

    let mut open = Vec::new();
    for _ in 0..4 {
        open.push(hub.call("GET", &path, Value::Null).await);
        hear(&mut ws);
    }
    let mut fifth = hub.call("GET", &path, Value::Null).await.into_body().into_data_stream();
    assert!(text(&mut fifth).await.starts_with("event: end\ndata: Four log windows"));

    // A browser that does not read loses lines, and the jobs go on.
    for n in 0..100 {
        say(&mut ws, json!({ "type": "log", "stream": 7, "lines": [format!("line {n}")] }));
    }
    ask(&hub, &id, json!({ "tag": "v1" })).await;
    assert_eq!(hear(&mut ws)["type"], "run");
}

#[tokio::test]
async fn who_changed_what() {
    let hub = Hub::ready().await;
    hub.telegram();
    let (server, _) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    let path = format!("/api/deploy/apps/{id}");
    hub.json("PUT", &format!("{path}/env"), json!({ "set": { "B": "1", "A": "2" } })).await;
    hub.json("PATCH", &path, json!({ "domains": ["new.example.com"] })).await;
    hub.json("PATCH", &path, json!({ "stop_secs": 5 })).await;
    hub.json("PATCH", &path, json!({ "stop_secs": 5 })).await; // changes nothing
    let token = token_of(&hub, &id).await;
    ci(&hub, "POST", "/api/ci/deploy", &token, json!({ "tag": "v1" })).await;
    let list = hub.json("GET", &format!("/api/servers/{server}/deploy/activity"), Value::Null).await;
    let what: Vec<_> = list.as_array().unwrap().iter().map(|a| format!("{}: {}", a["by"].as_str().unwrap(), a["what"].as_str().unwrap())).collect();
    assert_eq!(
        what,
        [
            "GitHub Actions: deploy of v1 asked",
            "admin: new deploy token for 30 days",
            "admin: settings changed: stop_secs",
            "admin: domains are now new.example.com",
            "admin: env changed: set A, B",
            "admin: app added with the image ghcr.io/acme/shop, set: domains, memory_mb, port",
            "admin: project added",
            "admin: new deployer token",
        ]
    );
    let before = list[4]["id"].as_str().unwrap();
    let older = hub.json("GET", &format!("/api/servers/{server}/deploy/activity?before={before}"), Value::Null).await;
    assert_eq!(older.as_array().unwrap().len(), 3);
    // A setting is no message, and neither is a deploy that only waits.
    assert_eq!(hub.messages().len(), 4, "{:?}", hub.messages());
}

// With one worker the old connection always hears of everything at once that ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn two_programs_with_one_token_are_reported() {
    let hub = Hub::ready().await;
    hub.telegram();
    let addr = listen(&hub).await;
    let (_, token) = server(&hub).await;
    let seen = || count(&hub, "SELECT count(*) FROM deploy_activity WHERE what LIKE 'Two programs%'");
    // It connects again and does not answer on the old connection any more.
    let left = connect(addr, &token);
    let mut first = connect(addr, &token);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(seen(), 0);
    for _ in 0..2 {
        let second = connect(addr, &token);
        assert_eq!(heard(&mut first), None);
        first = second;
    }
    let reported = async || {
        for _ in 0..200 {
            if seen() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        seen()
    };
    assert_eq!(reported().await, 1, "once, although they go on");
    assert_eq!(hub.messages().iter().filter(|m| m.to_string().contains("Two programs")).count(), 1);
    for _ in 0..8 {
        hub.app.conn().execute("DELETE FROM deploy_activity", []).unwrap();
        let second = connect(addr, &token);
        assert_eq!(heard(&mut first), None);
        first = second;
        assert_eq!(reported().await, 1, "every time");
    }
    drop(left);
}

#[tokio::test]
async fn a_deploy_token_hides_nothing() {
    let hub = Hub::ready().await;
    let (server, _) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    let token = token_of(&hub, &id).await;
    let tag = async |n: i64| ci(&hub, "POST", "/api/ci/deploy", &token, json!({ "tag": format!("v{n}") })).await.status().as_u16();
    for n in 0..10 {
        assert_eq!(tag(n).await, 202);
    }
    assert_eq!((tag(9).await, tag(11).await), (202, 429), "the same tag is no new deploy");
    for n in 0..60 {
        hub.app.conn().execute("UPDATE deploys SET created_at = created_at - 61", []).unwrap();
        for m in 0..10 {
            assert_eq!(tag(100 + 10 * n + m).await, 202);
        }
    }
    assert_eq!(count(&hub, "SELECT count(*) FROM deploy_activity WHERE by = 'GitHub Actions'"), 500);
    assert_eq!(count(&hub, "SELECT count(*) FROM deploy_activity WHERE by = 'admin'"), 4, "what people did stays");
    assert!(count(&hub, "SELECT count(*) FROM deploys") <= 201);
}

#[tokio::test]
async fn files_of_the_deployer() {
    let hub = Hub::ready().await;
    let script = hub.call("GET", "/install-deployer.sh", Value::Null).await;
    assert_eq!((script.status().as_u16(), script.headers()["content-type"].to_str().unwrap()), (200, "text/x-shellscript; charset=utf-8"));
    let file = hub.call("GET", "/download/temuku-deployer-linux-arm64.sha256", Value::Null).await;
    assert_eq!(file.status(), 302);
    assert!(file.headers()["location"].to_str().unwrap().ends_with("/temuku-deployer-linux-arm64.sha256"));
    assert_eq!(hub.call("GET", "/download/temuku-deployer-linux-riscv", Value::Null).await.status(), 404);
}

#[test]
fn data_of_v0_5_0_stays() {
    let dir = std::env::temp_dir().join(format!("temuku-test-{}", auth::random_hex(8)));
    std::fs::create_dir_all(&dir).unwrap();
    let conn = rusqlite::Connection::open(dir.join("temuku.db")).unwrap();
    for sql in &db::MIGRATIONS[..3] {
        conn.execute_batch(sql).unwrap();
    }
    conn.execute_batch(
        "PRAGMA user_version = 3;
         UPDATE settings SET webhook_url = 'https://hooks.test/x';
         INSERT INTO users (username, admin, password_hash) VALUES ('ann', 1, 'hash');
         INSERT INTO servers (name, token_hash, created_at) VALUES ('web', x'02', 5);
         INSERT INTO apps (server_id, key, kind, label, watched, last_seen, up_since) VALUES (1, 'k', 'container', 'shop', 1, 5, 5);",
    )
    .unwrap();
    drop(conn);
    let conn = db::open(&dir).unwrap();
    let kept: (String, String, String, i64) = conn
        .query_row(
            "SELECT webhook_url, (SELECT username FROM users), (SELECT label FROM apps WHERE watched = 1), (SELECT count(*) FROM servers) FROM settings WHERE key_check IS NULL",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(kept, ("https://hooks.test/x".into(), "ann".into(), "shop".into(), 1));
    assert!(deploy::list(&conn, None, None).unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn failed_deploys_do_not_push_out_what_worked() {
    let hub = Hub::ready().await;
    let (server, _) = server(&hub).await;
    let app = app_on(&hub, &server, "shop").await;
    let mut good = Vec::new();
    for tag in ["v1", "v2"] {
        good.push(ask(&hub, &app, json!({ "tag": tag })).await);
        let conn = hub.app.conn();
        conn.execute("UPDATE deploys SET status = 'succeeded', started_at = 1, finished_at = 2, digest = ? WHERE id = ?", [DIGEST, &good[good.len() - 1]]).unwrap();
        conn.execute("UPDATE deploy_apps SET current_id = ? WHERE id = ?", [good.last().unwrap(), &app]).unwrap();
    }
    hub.app.conn().execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 250)
         INSERT INTO deploys (app_id, kind, tag, by, status, created_at, started_at, finished_at) SELECT ?, 'deploy', 'bad', 'GitHub Actions', 'failed', ?, 1, 2 FROM n",
        rusqlite::params![app, hub.app.now()],
    ).unwrap();
    ask(&hub, &app, json!({ "tag": "v3" })).await;
    assert_eq!(count(&hub, "SELECT count(*) FROM deploys"), 202, "the last 200, and what can be brought back");
    ask(&hub, &app, json!({ "rollback_to": good[0] })).await;
}

/// The runs of the app's jobs, once `ready` holds.
async fn cron_until(hub: &Hub, id: &str, ready: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..200 {
        let jobs = hub.json("GET", &format!("/api/deploy/apps/{id}/cron"), Value::Null).await;
        if ready(&jobs[0]) {
            return jobs[0].clone();
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the runs never got there: {}", hub.json("GET", &format!("/api/deploy/apps/{id}/cron"), Value::Null).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn scheduled_jobs_report_their_runs_and_alert_until_one_works() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    let path = format!("/api/deploy/apps/{id}");
    let mut ws = connect(addr, &token);
    hub.json("PUT", &format!("{path}/env"), json!({ "set": { "TOKEN": SECRET } })).await;
    let jobs = json!([{ "name": "nightly", "schedule": "0 3 * * *", "command": ["rake", "cleanup"], "limit_secs": 600 }]);
    hub.json("PATCH", &path, json!({ "cron": jobs })).await;
    let job = ask(&hub, &id, json!({ "tag": "v1" })).await;
    assert_eq!(hear(&mut ws)["action"]["cron"], jobs);
    say(&mut ws, done(&job, true));
    until(&hub, &id, "/current/id", job.clone()).await;

    let shown = cron_until(&hub, &id, |j| j["name"] == "nightly").await;
    let next: Vec<i64> = shown["next"].as_array().unwrap().iter().map(|t| t.as_i64().unwrap()).collect();
    assert!(next.len() == 3 && next.iter().all(|t| t % 86_400 == 3 * 3600) && next.windows(2).all(|w| w[1] - w[0] == 86_400), "at 03:00 UTC: {next:?}");
    assert_eq!(shown["runs"], json!([]));

    let run = |started: i64, outcome: &str, code: Value, log: &str| {
        json!({ "type": "cron", "app": "p-shop", "name": "nightly", "started": started, "secs": 2, "outcome": outcome, "exit_code": code, "log": log })
    };
    let open = |hub: &Hub| count(hub, "SELECT count(*) FROM alerts WHERE kind = 'cron' AND resolved_at IS NULL");
    say(&mut ws, run(1000, "running", Value::Null, ""));
    cron_until(&hub, &id, |j| j["runs"][0]["outcome"] == "running").await;
    say(&mut ws, run(1000, "failed", json!(3), &format!("connecting with {SECRET} / refused")));
    let shown = cron_until(&hub, &id, |j| j["runs"][0]["outcome"] == "failed").await;
    assert_eq!((shown["runs"].as_array().unwrap().len(), &shown["runs"][0]["exit_code"]), (1, &json!(3)), "the end of the same run");
    let log = shown["runs"][0]["log"].as_str().unwrap();
    assert!(log.contains("refused") && !log.contains(SECRET), "{log}");
    assert_eq!(open(&hub), 1);
    let message: String = hub.app.conn().query_row("SELECT message FROM alerts WHERE kind = 'cron'", [], |r| r.get(0)).unwrap();
    assert!(message.ends_with("p/shop: the scheduled job nightly failed with exit code 3."), "{message}");

    // Said again by a deployer that connects, then skipped: nothing changes.
    say(&mut ws, run(1000, "failed", json!(3), "another text"));
    say(&mut ws, run(1060, "skipped", Value::Null, "The run before was still going."));
    let shown = cron_until(&hub, &id, |j| j["runs"][0]["outcome"] == "skipped").await;
    assert_eq!((shown["runs"][1]["log"].as_str().unwrap(), open(&hub)), (log, 1));
    say(&mut ws, run(2000, "time_limit", Value::Null, ""));
    cron_until(&hub, &id, |j| j["runs"][0]["outcome"] == "time_limit").await;
    assert_eq!(open(&hub), 1, "one alert for the app");
    say(&mut ws, run(3000, "ok", json!(0), "done"));
    cron_until(&hub, &id, |j| j["runs"][0]["outcome"] == "ok").await;
    assert_eq!(open(&hub), 0, "resolved by the next run that works");

    for i in 0..25 {
        say(&mut ws, run(4000 + i, "ok", json!(0), ""));
    }
    let shown = cron_until(&hub, &id, |j| j["runs"][0]["started"] == 4024).await;
    let started: Vec<i64> = shown["runs"].as_array().unwrap().iter().map(|r| r["started"].as_i64().unwrap()).collect();
    assert_eq!(started, (4005..4025).rev().collect::<Vec<_>>(), "the newest 20");
    assert_eq!(count(&hub, "SELECT count(*) FROM cron_runs"), 20);

    let now = format!("{path}/cron/nightly/run");
    assert_eq!(hub.call("POST", &now, Value::Null).await.status(), 202);
    assert_eq!(hear(&mut ws), json!({ "type": "run_cron", "app": "p-shop", "name": "nightly" }));
    say(&mut ws, run(hub.app.now(), "running", Value::Null, ""));
    cron_until(&hub, &id, |j| j["runs"][0]["outcome"] == "running").await;
    assert_eq!(code(hub.call("POST", &now, Value::Null).await).await, "cron_running");
    assert_eq!(hub.call("POST", &format!("{path}/cron/weekly/run"), Value::Null).await.status(), 404);

    // A job that is taken out fails no more.
    say(&mut ws, run(hub.app.now() + 1, "failed", json!(1), ""));
    cron_until(&hub, &id, |j| j["runs"][0]["outcome"] == "failed").await;
    assert_eq!(open(&hub), 1);
    hub.json("PATCH", &path, json!({ "cron": [] })).await;
    let job = ask(&hub, &id, json!({ "tag": "v2" })).await;
    assert!(hear(&mut ws)["action"].get("cron").is_none());
    say(&mut ws, done(&job, true));
    until(&hub, &id, "/current/id", job.clone()).await;
    assert_eq!(open(&hub), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn docker_answers_hold_no_login_and_wait_for_a_new_deployer() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    app_on(&hub, &server, "shop").await;
    let (look, clean) = (format!("/api/servers/{server}/deploy/docker"), format!("/api/servers/{server}/deploy/cleanup"));
    assert_eq!(code(hub.call("GET", &look, Value::Null).await).await, "deployer_offline");
    let overview = format!("/api/servers/{server}/deploy");
    let connected = async |version: &str| {
        while hub.json("GET", &overview, Value::Null).await["deployer"]["version"] != version {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };
    let mut old = hello(json!([]), json!([]));
    old["version"] = json!("0.5.0");
    let ws = dial_deployer(addr, &token, old);
    connected("0.5.0").await;
    for (method, path) in [("GET", &look), ("POST", &clean)] {
        assert_eq!(code(hub.call(method, path, Value::Null).await).await, "deployer_outdated", "{path}");
    }
    drop(ws);

    let mut ws = Some(connect(addr, &token));
    connected(crate::VERSION).await;
    let answer = |ask: &Value| {
        json!({ "type": "docker", "ask": ask, "unused": { "images": 2, "containers": 1, "bytes": 4000 }, "entrypoints": ["web", "a`b"],
                "cert_resolver": "letsencrypt", "wildcard_resolver": "{{x}}", "weekly_cleanup": true,
                "logins": [{ "registry": "ghcr.io", "login": "present", "password": SECRET }, { "registry": "evil.test", "login": "missing" }] })
    };
    let (res, asked) = tokio::join!(hub.call("GET", &look, Value::Null), async {
        let asked = hear_aside(&mut ws).await;
        say(ws.as_mut().unwrap(), answer(&asked["ask"]));
        asked
    });
    assert_eq!(asked, json!({ "type": "docker", "ask": 1, "registries": ["ghcr.io"], "clean": false }));
    assert_eq!(res.status(), 200);
    let shown = read(res).await;
    assert!(!shown.to_string().contains(SECRET), "{shown}");
    assert_eq!(shown["logins"], json!([{ "registry": "ghcr.io", "login": "present" }]), "only what was asked");
    assert_eq!((&shown["entrypoints"], &shown["cert_resolver"], &shown["wildcard_resolver"]), (&json!(["web"]), &json!("letsencrypt"), &json!("")));
    // A deployer that does not count what others left says 0 for it.
    assert_eq!(shown["unused"], json!({ "images": 2, "containers": 1, "bytes": 4000, "untagged": 0, "untagged_bytes": 0, "build_cache_bytes": 0 }));

    let (res, asked) = tokio::join!(hub.call("POST", &clean, Value::Null), async {
        let asked = hear_aside(&mut ws).await;
        // An answer to nobody is dropped, and the connection stays.
        say(ws.as_mut().unwrap(), answer(&json!(99)));
        say(ws.as_mut().unwrap(), answer(&asked["ask"]));
        asked
    });
    assert_eq!((res.status(), &asked["clean"], &asked["ask"]), (StatusCode::OK, &json!(true), &json!(2)));
    let activity = hub.json("GET", &format!("/api/servers/{server}/deploy/activity"), Value::Null).await;
    assert_eq!(activity[0]["what"], "Docker cleanup asked");
}
