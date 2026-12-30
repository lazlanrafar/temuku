//! Alerts of apps that run but do not work, and the settings that change only their route.
use super::{deploy::*, *};
use crate::{deploy, deployer, health};

const WHY: &str = "/health on port 3000: status 502";

/// Alerts of the kind `health`, oldest first: what they said, and at the end what that was.
fn told(hub: &Hub) -> Vec<(String, Option<String>)> {
    let conn = hub.app.conn();
    let mut q = conn.prepare("SELECT message, iif(resolved_at IS NULL, NULL, resolve_message) FROM alerts WHERE kind = 'health' ORDER BY rowid").unwrap();
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_that_fails_alerts_once_until_it_is_well() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    let mut ws = connect(addr, &token);
    let first = ask(&hub, &id, json!({ "tag": "v1" })).await;
    hear(&mut ws);
    say(&mut ws, done(&first, true));
    until(&hub, &id, "/current/id", first.clone()).await;
    let t0 = now();
    let heard = |at: i64, status: &str, job: &str| {
        hub.clock(t0 + at);
        let mut state = json!({ "app": "p-shop", "status": status, "job": job });
        if status == "failing" {
            state["failing"] = json!({ "why": WHY, "since": t0 + at - 60 });
        }
        deploy::states(&hub.app, &server, &[serde_json::from_value(state).unwrap()], false).unwrap();
    };
    let tick = |at: i64| {
        hub.clock(t0 + at);
        health::tick(&hub.app, t0 + at).unwrap();
        told(&hub)
    };

    heard(0, "failing", &first);
    heard(60, "failing", &first);
    assert_eq!(app(&hub, &id).await["failing"], json!({ "why": WHY, "since": t0 - 60 }));
    assert!(tick(119).is_empty(), "a short failure passes");
    assert_eq!(tick(120), [(format!("web-1; rm -rf /: p/shop is failing for 2 minutes: {WHY}."), None)]);
    assert_eq!((tick(500).len(), hub.log().await[0]["subject"].clone()), (1, json!("p/shop")), "one, with the name of the app");
    assert_eq!(hub.json("GET", &format!("/api/servers/{server}"), Value::Null).await["server"]["alerts"], json!(["health"]));

    // Well for a moment in between does not end it.
    heard(600, "running", &first);
    assert_eq!(app(&hub, &id).await["failing"], Value::Null);
    heard(700, "failing", &first);
    heard(710, "running", &first);
    assert_eq!(tick(829)[0].1, None);
    assert_eq!(tick(830)[0].1.as_deref(), Some("web-1; rm -rf /: p/shop works again."));
    // Nor does failing for a moment now and then open one.
    for at in [900, 1000, 1100, 1200] {
        heard(at, "failing", &first);
        assert_eq!(tick(at + 90).len(), 1);
        heard(at + 95, "running", &first);
    }

    // What nobody knows changes nothing, and what a deployer that is away said last opens nothing.
    heard(2000, "failing", &first);
    heard(2050, "unknown", &first);
    assert_eq!(tick(2130).len(), 1);
    heard(2140, "failing", &first);
    drop(ws);
    while deployer::connected(&hub.app, &server) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(tick(9000).len(), 1);
    let mut ws = dial_deployer(addr, &token, hello(json!([]), json!([{ "app": "p-shop", "status": "failing", "job": first, "failing": { "why": WHY, "since": 0 } }])));
    until(&hub, &id, "/status", "failing").await;
    while !deployer::connected(&hub.app, &server) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(tick(9001).len(), 2, "it still fails");

    // A new version ends the alert at once, and has 2 minutes of its own. The same one again is no new version.
    let again = ask(&hub, &id, json!({ "tag": "v1" })).await;
    hear(&mut ws);
    say(&mut ws, done(&again, true));
    until(&hub, &id, "/current/id", again).await;
    heard(9100, "failing", &first);
    assert_eq!(tick(9100)[1].1, None);
    let second = ask(&hub, &id, json!({ "tag": "v2" })).await;
    hear(&mut ws);
    say(&mut ws, done(&second, true));
    until(&hub, &id, "/current/id", second.clone()).await;
    heard(9200, "failing", &second);
    assert_eq!(told(&hub)[1].1.as_deref(), Some("web-1; rm -rf /: p/shop was replaced by another version."));
    assert_eq!((tick(9319).len(), tick(9320).len()), (2, 3));

    // Docker gave up on it: it did not end on purpose. The stop that a person asked for does.
    heard(9400, "stopped", &second);
    assert_eq!(tick(9900)[2].1, None);
    let res = hub.call("POST", &format!("/api/deploy/apps/{id}/action"), json!({ "action": "stop" })).await;
    let stop = read(res).await["id"].as_str().unwrap().to_owned();
    hear(&mut ws);
    say(&mut ws, json!({ "type": "done", "job": stop, "ok": true, "message": "p-shop stopped.", "digest": null, "warnings": [] }));
    until(&hub, &id, "/latest/status", "succeeded").await;
    assert_eq!(tick(9901)[2].1.as_deref(), Some("web-1; rm -rf /: p/shop was stopped."));
    heard(9902, "stopped", &second);
    assert_eq!(tick(12_000).len(), 3);

    // An app that is deleted takes its alert along without a message.
    heard(13_000, "failing", &second);
    assert_eq!(tick(13_120).len(), 4);
    let mut ws = Some(ws);
    let path = format!("/api/deploy/apps/{id}");
    let gone = hub.call("DELETE", &path, json!({ "name": "shop" }));
    let answer = async {
        let job = hear_aside(&mut ws).await["job"].clone();
        say(ws.as_mut().unwrap(), json!({ "type": "done", "job": job, "ok": true, "message": "gone", "digest": null, "warnings": [] }));
    };
    assert_eq!(tokio::join!(gone, answer).0.status(), 204);
    assert_eq!(told(&hub)[3].1.as_deref(), Some(""));
    hub.clock(0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_that_is_missing_has_one_alert() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let agent = token_in(hub.json("POST", &format!("/api/servers/{server}/rotate"), Value::Null).await["install_command"].as_str().unwrap());
    let (id, other) = (app_on(&hub, &server, "shop").await, app_on(&hub, &server, "blog").await);
    let _ws = connect(addr, &token);
    while !deployer::connected(&hub.app, &server) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let t0 = now();
    let of_temuku = |apps: &[&str]| {
        let mut r = running(apps);
        r.groups.iter_mut().filter(|g| g.app.is_some()).for_each(|g| g.project = Some("Temuku".into()));
        r
    };
    hub.at(t0, &agent, &of_temuku(&["p-shop", "p-blog"])).await;
    for key in ["Temuku/p-shop", "Temuku/p-blog"] {
        hub.json("PUT", &format!("/api/servers/{server}/apps"), json!({ "key": key, "watched": true })).await;
    }
    let heard = |at: i64, app: &str, status: &str| {
        hub.clock(t0 + at);
        deploy::states(&hub.app, &server, &[serde_json::from_value(json!({ "app": app, "status": status, "job": "x" })).unwrap()], false).unwrap();
    };
    // shop keeps stopping until Docker gives up. blog is gone at once, and somebody calls it failing later.
    heard(0, "p-shop", "failing");
    health::tick(&hub.app, t0 + 120).unwrap();
    assert_eq!(told(&hub).len(), 1);
    heard(130, "p-shop", "stopped");
    for at in (10..=600).step_by(10) {
        hub.at(t0 + at, &agent, &of_temuku(&["other"])).await;
    }
    heard(610, "p-blog", "failing");
    health::tick(&hub.app, t0 + 900).unwrap();
    let kinds: Vec<(Value, Value)> = hub.log().await.iter().map(|a| (a["kind"].clone(), a["subject"].clone())).collect();
    assert_eq!(kinds, [(json!("health"), json!("p/shop")), (json!("app"), json!("Temuku / p-blog"))]);
    assert_eq!((app(&hub, &id).await["failing"].clone(), app(&hub, &other).await["failing"]["why"].clone()), (Value::Null, json!("Docker starts its container again, or calls it unhealthy")), "a deployer before 1.5.0 gives no reason");
    hub.clock(0);
}

#[tokio::test(flavor = "multi_thread")]
async fn maintenance_and_a_rate_limit_need_a_new_deployer_and_a_rollback_lets_nobody_in_or_out() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    let path = format!("/api/deploy/apps/{id}");
    for wrong in [json!({ "average": 0, "burst": 1 }), json!({ "average": 10_001, "burst": 1 }), json!({ "average": 1, "burst": 0 }), json!({ "average": 1, "burst": 20_001 })] {
        assert_eq!(code(hub.call("PATCH", &path, json!({ "rate_limit": wrong })).await).await, "invalid_config", "{wrong}");
    }
    assert_eq!(code(hub.call("PATCH", &path, json!({ "rate_limit": { "average": 1 } })).await).await, "invalid_body");
    let mut old = hello(json!([]), json!([{ "app": "p-shop", "status": "running" }]));
    old["version"] = json!("1.4.0");
    let ws = dial_deployer(addr, &token, old);
    until(&hub, &id, "/status", "running").await;
    let limit = json!({ "average": 5, "burst": 10 });
    for (on, off) in [(json!({ "maintenance": true }), json!({ "maintenance": false })), (json!({ "rate_limit": limit }), json!({ "rate_limit": null }))] {
        hub.json("PATCH", &path, on).await;
        assert_eq!(code(hub.call("POST", &format!("{path}/deploys"), json!({ "tag": "v1" })).await).await, "deployer_outdated");
        hub.json("PATCH", &path, off).await;
    }
    drop(ws);
    let mut ws = dial_deployer(addr, &token, hello(json!([]), json!([{ "app": "p-shop", "status": "stopped" }])));
    until(&hub, &id, "/status", "stopped").await;
    let mut deploy = async |body: Value| {
        let job = ask(&hub, &id, body).await;
        let action = hear(&mut ws)["action"].clone();
        say(&mut ws, done(&job, true));
        until(&hub, &id, "/current/id", job.clone()).await;
        (job, action)
    };
    let (first, action) = deploy(json!({ "tag": "v1" })).await;
    assert!(action.get("maintenance").is_none() && action.get("rate_limit").is_none(), "left out when not used: {action}");
    let seen = hub.json("PATCH", &path, json!({ "maintenance": true, "rate_limit": limit })).await;
    let waits: Vec<&str> = seen["config"]["changes"].as_array().unwrap().iter().map(|c| c["what"].as_str().unwrap()).collect();
    assert_eq!(waits, ["maintenance", "rate_limit"]);
    let (closed, action) = deploy(json!({ "tag": "v1" })).await;
    assert_eq!((&action["maintenance"], &action["rate_limit"]), (&json!(true), &limit));
    // Back to a version from before: its other settings return, and the visitors still wait.
    let (_, action) = deploy(json!({ "rollback_to": first })).await;
    assert!(action["maintenance"] == true && action.get("rate_limit").is_none(), "{action}");
    let seen = app(&hub, &id).await;
    assert_eq!((&seen["config"]["maintenance"], &seen["config"]["pending"]), (&json!(true), &json!(false)));
    // And to one that was closed at that time: nobody is shut out.
    hub.json("PATCH", &path, json!({ "maintenance": false })).await;
    deploy(json!({ "tag": "v2" })).await;
    let (_, action) = deploy(json!({ "rollback_to": closed })).await;
    assert!(action.get("maintenance").is_none() && action["rate_limit"] == limit, "{action}");
}

#[tokio::test]
async fn a_new_app_gets_a_memory_limit_unless_it_wants_none() {
    let hub = Hub::ready().await;
    let (server, _) = server(&hub).await;
    let path = format!("/api/projects/{}/apps", project_on(&hub, &server).await);
    for (n, (memory, kept)) in [(None, json!(512)), (Some(Value::Null), Value::Null), (Some(json!(64)), json!(64))].into_iter().enumerate() {
        let mut body = json!({ "name": format!("a{n}"), "image": "ghcr.io/acme/shop" });
        if let Some(memory) = memory {
            body["memory_mb"] = memory;
        }
        let made = hub.json("POST", &path, body).await;
        assert_eq!(made["config"]["memory_mb"], kept);
        // Another change leaves it.
        let changed = hub.json("PATCH", &format!("/api/deploy/apps/{}", made["id"].as_str().unwrap()), json!({ "single": true })).await;
        assert_eq!(changed["config"]["memory_mb"], kept);
    }
    let redis = hub.json("POST", &path, json!({ "name": "cache", "managed": "redis" })).await;
    assert_eq!(redis["config"]["memory_mb"], 256, "a database has its own");
}
