//! The audit log: who logged in and who changed users, settings, servers and tokens.
use super::*;
use crate::audit;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

/// `BY WHAT`, oldest first.
async fn entries(hub: &Hub) -> Vec<String> {
    let mut all: Vec<String> = hub.json("GET", "/api/audit", Value::Null).await.as_array().unwrap().iter().map(|e| format!("{} {}", e["by"].as_str().unwrap(), e["what"].as_str().unwrap())).collect();
    all.reverse();
    all
}

/// The same request as if from this address.
async fn from(hub: &Hub, address: &str, method: &str, path: &str, body: Value) -> Response<Body> {
    let req = Request::builder().method(method).uri(path).header("cookie", &hub.cookie).header("content-type", "application/json");
    let mut req = req.body(if body.is_null() { Body::empty() } else { Body::from(body.to_string()) }).unwrap();
    req.extensions_mut().insert(axum::extract::ConnectInfo(SocketAddr::new(address.parse().unwrap(), 5000)));
    hub.send(req).await
}

#[tokio::test]
async fn it_says_who_did_what_and_never_a_value() {
    let hub = Hub::ready().await;
    let login = |login: &str, password: &str| json!({ "login": login, "password": password });
    // The password in the wrong field, twice.
    for _ in 0..2 {
        assert_eq!(from(&hub.with(""), "198.41.0.4", "POST", "/api/login", login("hunter2-typed", "admin")).await.status(), 401);
    }
    assert_eq!(from(&hub.with(""), "2606:4700:4700::1111", "POST", "/api/login", login("admin", PASSWORD)).await.status(), 204);
    let (dana, browser) = hub.join("dana", "viewer", &[], &[]).await;
    let (server, _) = hub.enroll().await;
    let group = hub.json("POST", "/api/groups", json!({ "name": "clients", "server_ids": [server] })).await["id"].as_str().unwrap().to_owned();
    hub.json("PATCH", &format!("/api/users/{dana}"), json!({ "role": "viewer", "group_ids": [group] })).await;
    hub.json("PATCH", &format!("/api/users/{dana}"), json!({ "role": "admin", "group_ids": [group] })).await;
    hub.json("POST", &format!("/api/users/{dana}/link"), Value::Null).await;
    assert_eq!(browser.call("PATCH", "/api/me", json!({ "username": "dan", "email": "dan@a.test" })).await.status(), 204);
    let settings = json!({ "telegram_token": "123:hidden-token", "telegram_chat_id": "777", "ping_url": "https://hc.test/hidden-ping" });
    hub.json("PUT", "/api/settings", settings).await;
    hub.json("PUT", "/api/settings", json!({ "telegram_chat_id": "777", "ping_url": "https://hc.test/hidden-ping" })).await;
    hub.json("POST", "/api/mute", json!({ "minutes": 5 })).await;
    hub.json("POST", &format!("/api/servers/{server}/rotate"), Value::Null).await;
    hub.json("POST", &format!("/api/servers/{server}/deployer"), Value::Null).await;
    let made = hub.json("POST", "/api/connections", json!({ "name": "agent", "rights": [], "servers": null, "days": 30 })).await;
    let ended = from(&hub, "9.9.9.9", "DELETE", &format!("/api/connections/{}", made["connection"]["id"].as_str().unwrap()), Value::Null).await;
    assert_eq!(ended.status(), 204);
    assert_eq!(hub.call("DELETE", &format!("/api/groups/{group}"), Value::Null).await.status(), 204);
    assert_eq!(hub.call("DELETE", &format!("/api/servers/{server}"), Value::Null).await.status(), 204);
    assert_eq!(hub.call("DELETE", &format!("/api/users/{dana}"), Value::Null).await.status(), 204);
    assert_eq!(hub.call("POST", "/api/me/password", json!({ "current": PASSWORD, "password": "another password" })).await.status(), 204);
    auth::reset_password(&mut hub.app.conn(), None, PASSWORD).unwrap();
    let res = hub.with("").call("POST", "/api/login", login("admin", PASSWORD)).await;
    let hub = hub.with(&session_cookie(&res));

    let all = entries(&hub).await;
    assert_eq!(all, [
        "admin made the first account",
        " a login failed",
        "admin logged in with a password",
        "admin invited \"dana\" as a viewer",
        "dana accepted the invitation",
        "admin added the server \"web-1; rm -rf /\"",
        "admin made the group \"clients\"",
        "admin changed which servers \"dana\" sees",
        "admin made \"dana\" an admin",
        "admin made a new password reset link for \"dana\"",
        "dana changed the own name to \"dan\"",
        "dana changed the own email address",
        "admin changed the Telegram token",
        "admin changed the Telegram chat",
        "admin changed the ping URL",
        "admin muted all alerts",
        "admin made a new agent token for the server \"web-1; rm -rf /\"",
        "admin made a new deployer token for the server \"web-1; rm -rf /\"",
        "admin new connection \"agent\" for 30 days: read on all servers that this user sees",
        "admin connection \"agent\" of admin ended: somebody ended it on the page AI agents",
        "admin deleted the group \"clients\"",
        "admin deleted the server \"web-1; rm -rf /\"",
        "admin deleted the user \"dan\"",
        "admin changed the own password, which ended the other sessions",
        "the command line set a new password for \"admin\"",
        "admin logged in with a password",
    ]);
    let raw = hub.json("GET", "/api/audit", Value::Null).await;
    assert!(!["hidden", "777", "hunter2", "a.test", PASSWORD].iter().any(|value| raw.to_string().contains(value)), "{raw}");
    let of = |what: &str| raw.as_array().unwrap().iter().rfind(|e| e["what"].as_str().unwrap().contains(what)).unwrap()["address"].as_str().unwrap().to_owned();
    assert_eq!((of("login failed"), of("logged in"), of("ended: ")), ("198.41.0.4".into(), "2606:4700:4700::/64".into(), "9.9.9.9".into()));
    // What a deploy changes stays where it was.
    assert!(!raw.to_string().contains("deploy token"));
}

#[tokio::test]
async fn only_admins_read_it_page_by_page() {
    let hub = Hub::ready().await;
    let (_, viewer) = hub.join("dana", "viewer", &[], &[]).await;
    assert_eq!(viewer.call("GET", "/api/audit", Value::Null).await.status(), 403);
    assert_eq!(hub.with("").call("GET", "/api/audit", Value::Null).await.status(), 401);
    let t = now();
    for n in 0..150 {
        audit::record(&hub.app.conn(), "u", "u", None, &format!("n{n}"), t + n / 7).unwrap();
    }
    let first = hub.json("GET", "/api/audit", Value::Null).await;
    let first = first.as_array().unwrap();
    assert_eq!((first.len(), &first[0]["what"], &first[99]["what"]), (100, &json!("n149"), &json!("n50")));
    let rest = hub.json("GET", &format!("/api/audit?before={}", first[99]["id"].as_str().unwrap()), Value::Null).await;
    assert_eq!((rest.as_array().unwrap().len(), &rest[0]["what"]), (53, &json!("n49")));
    assert_eq!(hub.json("GET", "/api/audit?before=nothing", Value::Null).await, json!([]));
    db::maintain(&hub.app.db, t + 90 * db::DAY + 10).unwrap();
    let left = deploy::count(&hub, "SELECT count(*) FROM audit");
    assert!((70..100).contains(&left), "older than 90 days is gone, and only that: {left}");
}

/// Neither strangers nor somebody with an account can fill it or push out what is older.
#[tokio::test]
async fn it_cannot_be_flooded() {
    let hub = Hub::ready().await;
    let count = || deploy::count(&hub, "SELECT count(*) FROM audit");
    let (before, t) = (count(), now());
    hub.clock(t);
    let address = |n: u32| IpAddr::V4(Ipv4Addr::from(0x0909_0000 + n));
    for n in 0..500 {
        audit::login_failed(&hub.app, address(n)).unwrap();
        audit::login_failed(&hub.app, address(1)).unwrap();
    }
    assert_eq!(count() - before, 101);
    let conn = || hub.app.conn();
    for n in 0..500 {
        audit::record(&conn(), "dana's id", &format!("name{n}"), None, "x", t).unwrap();
    }
    assert_eq!(count() - before, 101 + 201);
    let last = entries(&hub).await;
    assert!(last.last().unwrap().contains("not listed") && last[0].contains("x"), "{last:?}");
    // Somebody else, and the next day.
    audit::record(&conn(), "other", "other", None, "y", t).unwrap();
    hub.clock(t + db::DAY);
    audit::login_failed(&hub.app, address(900)).unwrap();
    audit::record(&conn(), "dana's id", "dana", None, "x", t + db::DAY).unwrap();
    assert_eq!(count() - before, 101 + 201 + 3);
}
