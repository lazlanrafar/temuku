//! The Cloudflare of these tests: one zone, example.com, that only the token `good` reaches.
use super::*;
use crate::tests::deploy::{app_on, server};
use std::sync::{Arc, Mutex};

type Records = Arc<Mutex<Vec<Value>>>;

fn fake(records: Records) -> crate::cloudflare::Cloudflare {
    Box::new(move |path, token, body| {
        if token != "good" {
            return Ok((403, json!({ "success": false })));
        }
        let ok = |result: Value| Ok((200, json!({ "success": true, "result": result })));
        let mut records = records.lock().unwrap();
        match (path, body) {
            ("/zones?per_page=1" | "/zones?name=example.com&per_page=1", None) => ok(json!([{ "id": "z1", "name": "example.com" }])),
            (p, None) if p.starts_with("/zones?name=") => ok(json!([])),
            (p, None) if p.starts_with("/zones/z1/dns_records?name=") => {
                let name = p.trim_start_matches("/zones/z1/dns_records?name=").trim_end_matches("&per_page=100");
                ok(json!(records.iter().filter(|r| r["name"] == name).cloned().collect::<Vec<_>>()))
            }
            ("/zones/z1/dns_records", Some(record)) => {
                records.push(record.clone());
                ok(record.clone())
            }
            _ => Ok((404, json!({ "success": false }))),
        }
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn one_click_adds_the_records_of_a_domain_and_never_replaces_another() {
    let mut hub = Hub::ready().await;
    let records: Records = Arc::default();
    records.lock().unwrap().push(json!({ "type": "CNAME", "name": "www.example.com", "content": "elsewhere.example.net" }));
    Arc::get_mut(&mut hub.app).unwrap().cloudflare = fake(records.clone());
    let (server, _) = server(&hub).await;
    let id = app_on(&hub, &server, "shop").await;
    let path = format!("/api/deploy/apps/{id}/domains/cloudflare");
    let add = |domain: &str| hub.call("POST", &path, json!({ "domain": domain }));

    assert_eq!(code(add("shop.example.com").await).await, "cloudflare_not_set");
    assert_eq!(code(hub.call("PUT", "/api/settings/cloudflare", json!({ "token": "bad" })).await).await, "cloudflare_token_refused");
    assert_eq!(hub.json("GET", "/api/settings", Value::Null).await["cloudflare_set"], false);
    assert_eq!(hub.call("PUT", "/api/settings/cloudflare", json!({ "token": " good " })).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(hub.json("GET", "/api/settings", Value::Null).await["cloudflare_set"], true);
    let kind: String = hub.app.conn().query_row("SELECT typeof(cloudflare_token) FROM settings", [], |r| r.get(0)).unwrap();
    assert_eq!(kind, "blob", "sealed");

    assert_eq!(code(add("shop.example.com").await).await, "no_address");
    hub.json("PATCH", &format!("/api/servers/{server}"), json!({ "public_address": "198.18.0.9" })).await;
    assert_eq!(read(add("shop.example.com").await).await["added"], 1);
    assert_eq!(read(add("shop.example.com").await).await["added"], 0, "once is enough");
    let made = records.lock().unwrap().last().cloned().unwrap();
    assert_eq!((&made["type"], &made["content"], &made["proxied"]), (&json!("A"), &json!("198.18.0.9"), &json!(false)));

    hub.json("PATCH", &format!("/api/deploy/apps/{id}"), json!({ "domains": ["shop.example.com", "www.example.com", "shop.example.org"] })).await;
    let res = add("www.example.com").await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let said = read(res).await;
    assert!(said.to_string().contains("CNAME elsewhere.example.net"), "{said}");
    assert_eq!(code(add("shop.example.org").await).await, "cloudflare_no_zone");
    assert_eq!(code(add("blog.example.com").await).await, "unknown_domain");
    assert_eq!(records.lock().unwrap().len(), 2, "nothing else was made");
}
