//! Connections made through the browser. `Program` plays the client.
use super::{deploy::*, mcp::*, *};
use crate::oauth;
use std::collections::HashMap;

const BACK: &str = "https://claude.ai/api/mcp/auth_callback";
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

/// The hub with another address.
fn at_address(url: &str) -> Hub {
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        data_dir: std::env::temp_dir().join(format!("temuku-test-{}", auth::random_hex(8))),
        public_url: url.into(),
        agent_dir: None,
        key_file: None,
    };
    Hub { app: App::new(config, now()).unwrap(), cookie: String::new() }
}

pub async fn post_form(hub: &Hub, path: &str, fields: &[(&str, &str)]) -> Response<Body> {
    let body = fields.iter().map(|(k, v)| format!("{k}={}", escaped(v))).collect::<Vec<_>>().join("&");
    let req = Request::post(path).header("content-type", "application/x-www-form-urlencoded").body(body.into()).unwrap();
    hub.send(req).await
}

fn escaped(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

async fn register(hub: &Hub, body: Value) -> (u16, Value) {
    let req = Request::post("/oauth/register").header("content-type", "application/json").body(body.to_string().into()).unwrap();
    let res = hub.send(req).await;
    (res.status().as_u16(), read(res).await)
}

pub async fn client(hub: &Hub) -> String {
    let (status, made) = register(hub, json!({ "client_name": "Claude", "redirect_uris": [BACK, "http://localhost:3118/cb?a=b"], "grant_types": ["authorization_code"], "token_endpoint_auth_method": "client_secret_post" })).await;
    assert_eq!((status, &made["client_name"], &made["token_endpoint_auth_method"]), (201, &json!("Claude"), &json!("none")));
    made["client_id"].as_str().unwrap().into()
}

/// A right query, with some fields replaced. Empty ones are left out.
fn query(client: &str, other: &[(&str, &str)]) -> String {
    let mut all: Vec<(&str, &str)> = vec![
        ("response_type", "code"),
        ("client_id", client),
        ("redirect_uri", BACK),
        ("code_challenge", CHALLENGE),
        ("code_challenge_method", "S256"),
        ("state", "a b&c=d\"\u{e9}"),
        ("scope", "deploy read offline_access"),
        ("resource", "https://temuku.test/mcp"),
    ];
    for (name, value) in other {
        all.retain(|(n, _)| n != name);
        all.push((name, value));
    }
    all.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("{k}={}", escaped(v))).collect::<Vec<_>>().join("&")
}

fn allow(query: &str, name: &str, rights: &[&str]) -> Value {
    json!({ "query": query, "name": name, "rights": rights, "servers": null, "days": 90 })
}

/// The code that the browser of this person brings back.
pub async fn code_of(hub: &Hub, client: &str, name: &str, rights: &[&str]) -> String {
    let to = hub.json("POST", "/api/oauth/approve", allow(&query(client, &[]), name, rights)).await["redirect"].as_str().unwrap().to_owned();
    to.split("code=").nth(1).unwrap().split('&').next().unwrap().into()
}

pub async fn exchange(hub: &Hub, client: &str, code: &str) -> Response<Body> {
    let fields = [("grant_type", "authorization_code"), ("code", code), ("client_id", client), ("redirect_uri", BACK), ("code_verifier", VERIFIER), ("resource", "https://temuku.test/mcp")];
    post_form(hub, "/oauth/token", &fields).await
}

pub async fn refresh(hub: &Hub, client: &str, token: &str) -> Response<Body> {
    post_form(hub, "/oauth/token", &[("grant_type", "refresh_token"), ("refresh_token", token), ("client_id", client)]).await
}

pub async fn good(res: Response<Body>) -> (String, String, Value) {
    assert_eq!((res.status().as_u16(), res.headers()["cache-control"].to_str().unwrap()), (200, "no-store"));
    let all = read(res).await;
    let text = |key: &str| all[key].as_str().unwrap().to_owned();
    (text("access_token"), text("refresh_token"), all)
}

/// Status and code of an error in the form of RFC 6749.
async fn bad(res: Response<Body>) -> (u16, String) {
    assert_eq!(res.headers()["cache-control"], "no-store");
    let status = res.status().as_u16();
    let all = read(res).await;
    assert!(all["error_description"].is_string());
    (status, all["error"].as_str().unwrap().into())
}

fn invalid_grant() -> (u16, String) {
    (400, "invalid_grant".into())
}

async fn works(hub: &Hub, token: &str) -> bool {
    hub.send(request(token, json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string())).await.status() == 200
}

async fn get(hub: &Hub, path: &str) -> Response<Body> {
    hub.send(Request::get(path).header("host", "evil.test").header("x-forwarded-host", "evil.test").body(Body::empty()).unwrap()).await
}

#[tokio::test]
async fn clients_find_their_way() {
    let hub = Hub::ready().await;
    for path in ["/.well-known/oauth-protected-resource", "/.well-known/oauth-protected-resource/mcp"] {
        let found = read(get(&hub, path).await).await;
        assert_eq!((&found["resource"], &found["authorization_servers"]), (&json!("https://temuku.test/mcp"), &json!(["https://temuku.test"])));
    }
    let found = read(get(&hub, "/.well-known/oauth-authorization-server").await).await;
    assert_eq!((&found["issuer"], &found["code_challenge_methods_supported"], &found["token_endpoint_auth_methods_supported"]), (&json!("https://temuku.test"), &json!(["S256"]), &json!(["none"])));
    for (key, path) in [("authorization_endpoint", "authorize"), ("token_endpoint", "token"), ("registration_endpoint", "register"), ("revocation_endpoint", "revoke")] {
        assert_eq!(found[key], format!("https://temuku.test/oauth/{path}"));
    }
    let res = hub.send(request("x", "{}")).await;
    assert_eq!(res.headers()["www-authenticate"], "Bearer resource_metadata=\"https://temuku.test/.well-known/oauth-protected-resource/mcp\", scope=\"read\"");
    assert_eq!(get(&hub, "/oauth/authorize?client_id=x").await.headers()["content-type"], "text/html; charset=utf-8");
    assert_eq!(get(&hub, "/.well-known/openid-configuration").await.status(), 404);

    // Pages of other sites get no permission for anything.
    for path in ["/oauth/token", "/oauth/register", "/oauth/revoke", "/mcp", "/.well-known/oauth-authorization-server", "/api/oauth/approve"] {
        let req = Request::builder().method("OPTIONS").uri(path).header("origin", "https://evil.test").header("access-control-request-method", "POST");
        let res = hub.send(req.body(Body::empty()).unwrap()).await;
        assert!(res.status().is_client_error() && !res.headers().keys().any(|k| k.as_str().starts_with("access-control")), "{path}");
    }

    for url in ["", "http://temuku.test", "http://192.168.1.5:8090", "http://localhost.evil.test"] {
        let mut off = at_address(url);
        let res = off.call("POST", "/api/setup", json!({ "code": off.setup_code(), "username": "admin", "password": PASSWORD })).await;
        off.cookie = session_cookie(&res);
        for path in ["/.well-known/oauth-protected-resource", "/.well-known/oauth-protected-resource/mcp", "/.well-known/oauth-authorization-server", "/oauth/authorize"] {
            assert_eq!(get(&off, path).await.status(), 404, "{url} {path}");
        }
        assert_eq!(register(&off, json!({ "redirect_uris": [BACK] })).await.0, 404);
        for path in ["/oauth/token", "/oauth/revoke"] {
            assert_eq!(post_form(&off, path, &[("token", "x")]).await.status(), 404);
        }
        for path in ["check", "deny"] {
            assert_eq!(off.call("POST", &format!("/api/oauth/{path}"), json!({ "query": "" })).await.status(), 404);
        }
        assert_eq!(off.call("POST", "/api/oauth/approve", allow("", "x", &[])).await.status(), 404);
        assert_eq!(off.send(request("x", "{}")).await.headers()["www-authenticate"], "Bearer");
    }
    for url in ["http://localhost:8090", "http://127.0.0.1:8090"] {
        assert_eq!(read(get(&at_address(url), "/.well-known/oauth-authorization-server").await).await["issuer"], url);
    }
}

#[tokio::test]
async fn registration_checks_and_keeps_nothing() {
    let hub = Hub::ready().await;
    let changes = || count(&hub, "SELECT total_changes()");
    let before = changes();
    client(&hub).await;
    let (status, made) = register(&hub, json!({ "redirect_uris": ["http://[::1]:9/"] })).await;
    assert_eq!((status, &made["client_name"]), (201, &json!("A program without a name")));
    for (body, error) in [
        (json!({}), "invalid_client_metadata"),
        (json!([]), "invalid_client_metadata"),
        (json!({ "client_name": 5, "redirect_uris": [BACK] }), "invalid_client_metadata"),
        (json!({ "client_name": "x", "redirect_uris": [] }), "invalid_redirect_uri"),
        (json!({ "client_name": "x", "redirect_uris": [BACK, BACK, BACK, BACK, BACK, BACK] }), "invalid_redirect_uri"),
        (json!({ "client_name": "x", "redirect_uris": [BACK, "http://evil.test/"] }), "invalid_redirect_uri"),
        (json!({ "client_name": "x", "redirect_uris": ["https://claude.ai@evil.test/"] }), "invalid_redirect_uri"),
    ] {
        let (status, answer) = register(&hub, body.clone()).await;
        assert_eq!((status, &answer["error"]), (400, &json!(error)), "{body}");
    }
    assert_eq!(register(&hub, json!({ "client_name": "x".repeat(70_000) })).await.0, 413);
    // A name is no reason to refuse a program. It is shown without what could mislead.
    for (name, shown) in [
        ("Claude Code (plugin:a:b)", "Claude Code (plugin a b)"),
        ("a\nb", "a b"),
        ("Temuku\u{202e}x", "Temuku x"),
        ("[log in](evil.example.com)", "log in (evil example com)"),
        ("Go to https://evil.test", "Go to https evil test"),
        ("@everyone", "everyone"),
        ("mcp-remote v1.2", "mcp-remote v1.2"),
        ("\u{275d}::\u{301d}", "A program without a name"),
        (&"x".repeat(101), &"x".repeat(100)),
    ] {
        let (status, made) = register(&hub, json!({ "client_name": name, "redirect_uris": [BACK] })).await;
        assert_eq!((status, &made["client_name"]), (201, &json!(shown)));
        let asked = hub.json("POST", "/api/oauth/check", json!({ "query": query(made["client_id"].as_str().unwrap(), &[]) })).await;
        assert_eq!(asked["client"], shown);
    }
    // Neither do tokens and codes that nobody made.
    for token in ["", "x", "tma_x", &format!("tmf_{}", "0".repeat(96))] {
        assert_eq!(bad(refresh(&hub, "x", token).await).await, invalid_grant());
        assert_eq!(bad(exchange(&hub, "x", token).await).await, invalid_grant());
        assert_eq!(post_form(&hub, "/oauth/revoke", &[("token", token)]).await.status(), 200);
        assert_eq!(hub.send(request(token, "{}")).await.status(), 401);
    }
    assert_eq!(changes(), before);
}

#[tokio::test]
async fn a_wrong_request_leads_nowhere() {
    let hub = Hub::ready().await;
    let id = client(&hub).await;
    let asked = hub.json("POST", "/api/oauth/check", json!({ "query": query(&id, &[]) })).await;
    assert_eq!(asked, json!({ "client": "Claude", "address": "claude.ai", "asks": ["read", "deploy"], "loopback": false }));
    let local = query(&id, &[("redirect_uri", "http://localhost:3118/cb?a=b"), ("scope", ""), ("resource", ""), ("state", "")]);
    assert_eq!(hub.json("POST", "/api/oauth/check", json!({ "query": local })).await, json!({ "client": "Claude", "address": "localhost:3118", "asks": [], "loopback": true }));
    let back = hub.json("POST", "/api/oauth/deny", json!({ "query": local })).await;
    assert_eq!(back["redirect"], "http://localhost:3118/cb?a=b&error=access_denied&iss=https%3A%2F%2Ftemuku.test");

    // An id that somebody wrote by hand is checked like any other.
    let by_hand = |client: &str| {
        let letters = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let bits: String = client.bytes().map(|b| format!("{b:08b}")).collect();
        let text = bits.as_bytes().chunks(6).map(|c| letters[c.iter().chain([b'0'; 5].iter()).take(6).fold(0, |n, b| n * 2 + usize::from(b - b'0'))] as char);
        format!("tmc_{}", text.collect::<String>())
    };
    let right = by_hand(&format!(r#"{{"name":"x","redirect_uris":["{BACK}"]}}"#));
    assert_eq!(hub.json("POST", "/api/oauth/check", json!({ "query": query(&right, &[]) })).await["client"], "x");
    let evil = by_hand(r#"{"name":"x","redirect_uris":["javascript:alert(1)"]}"#);
    let hidden = by_hand(&format!("{{\"name\":\"a\u{200b}b\",\"redirect_uris\":[\"{BACK}\"]}}"));
    assert_eq!(hub.json("POST", "/api/oauth/check", json!({ "query": query(&hidden, &[]) })).await["client"], "a b");
    let unknown = by_hand(&format!(r#"{{"name":"x","redirect_uris":["{BACK}"],"trusted":true}}"#));

    let fine = query(&id, &[]);
    let long = "x".repeat(17_000);
    for (what, query) in [
        ("nothing", String::new()),
        ("no client", query(&id, &[("client_id", "")])),
        ("half a client", query(&id[..id.len() - 3], &[])),
        ("not a client", query("tmc_AAAA", &[])),
        ("a bad address in the client", query(&evil, &[("redirect_uri", "javascript:alert(1)")])),
        ("more than a client", query(&unknown, &[])),
        ("no address", query(&id, &[("redirect_uri", "")])),
        ("another address", query(&id, &[("redirect_uri", "https://claude.ai/api/mcp/auth_callback/")])),
        ("a longer address", query(&id, &[("redirect_uri", "https://claude.ai/api/mcp/auth_callback?x=https://evil.test")])),
        ("another case", query(&id, &[("redirect_uri", "https://claude.ai/API/mcp/auth_callback")])),
        ("a line break", query(&id, &[("redirect_uri", &format!("{BACK}\r\nLocation: https://evil.test"))])),
        ("two addresses", format!("{fine}&redirect_uri={}", escaped("https://evil.test"))),
        ("the same address twice", format!("{fine}&redirect_uri={}", escaped(BACK))),
        ("two states", format!("{fine}&state=x")),
        ("implicit", query(&id, &[("response_type", "token")])),
        ("no type", query(&id, &[("response_type", "")])),
        ("no challenge", query(&id, &[("code_challenge", "")])),
        ("a plain challenge", query(&id, &[("code_challenge_method", "plain")])),
        ("no method", query(&id, &[("code_challenge_method", "")])),
        ("a short challenge", query(&id, &[("code_challenge", "abc")])),
        ("another server", query(&id, &[("resource", "https://evil.test/mcp")])),
        ("our address and more", query(&id, &[("resource", "https://temuku.test/mcp/x")])),
        ("a name that begins like ours", query(&id, &[("resource", "https://temuku.test.evil.test/mcp")])),
        ("very long", format!("{fine}&x={long}")),
        ("a fragment", format!("{fine}#x")),
    ] {
        for path in ["check", "deny", "approve"] {
            let body = if path == "approve" { allow(&query, "x", &[]) } else { json!({ "query": query }) };
            let res = hub.call("POST", &format!("/api/oauth/{path}"), body).await;
            assert_eq!(res.status(), 400, "{what}");
            let answer = read(res).await;
            assert!(answer["error"]["code"] == "invalid_request" && !answer.to_string().contains("evil.test"), "{what}: {answer}");
        }
    }
    assert!(hub.app.codes.lock().unwrap().is_empty());
    // A page of another site cannot answer for the person.
    for (origin, kind) in [("https://evil.test", "application/json"), ("https://temuku.test", "text/plain")] {
        let req = Request::post("/api/oauth/approve").header("cookie", &hub.cookie).header("origin", origin).header("content-type", kind);
        assert_eq!(hub.send(req.body(allow(&fine, "x", &[]).to_string().into()).unwrap()).await.status(), 403);
    }
}

#[tokio::test]
async fn from_the_consent_to_the_first_call() {
    let hub = Hub::ready().await;
    hub.telegram();
    let (server, _) = server(&hub).await;
    let id = client(&hub).await;
    let mut body = allow(&query(&id, &[]), "Claude on the phone", &["deploy"]);
    body["servers"] = json!([server]);
    let to = hub.json("POST", "/api/oauth/approve", body.clone()).await["redirect"].as_str().unwrap().to_owned();
    let (start, code) = to.split_once("code=").unwrap();
    let (code, rest) = code.split_once('&').unwrap();
    assert_eq!((start, rest), ("https://claude.ai/api/mcp/auth_callback?", "state=a%20b%26c%3Dd%22%C3%A9&iss=https%3A%2F%2Ftemuku.test"));
    // Nothing is there before the client comes for it.
    assert_eq!(count(&hub, "SELECT count(*) FROM connections") + hub.messages().iter().filter(|m| m.contains("connection")).count() as i64, 0);

    let (access, refresh_token, all) = good(exchange(&hub, &id, code).await).await;
    assert_eq!((&all["token_type"], &all["expires_in"], &all["scope"]), (&json!("Bearer"), &json!(3600), &json!("read deploy")));
    assert!(access.starts_with("tma_") && access.len() == 68 && refresh_token.starts_with("tmf_") && refresh_token.len() == 100);
    assert_eq!(tools(&hub, &access).await.len(), 13);
    assert_eq!(ids(&tool(&hub, &access, "list_servers", json!({})).await["servers"]), [&server]);

    let shown = hub.json("GET", "/api/connections", Value::Null).await[0].clone();
    assert_eq!((&shown["kind"], &shown["client"], &shown["name"], &shown["rights"]), (&json!("oauth"), &json!("Claude (claude.ai)"), &json!("Claude on the phone"), &json!(["read", "deploy"])));
    let said = "new connection \"Claude on the phone\" for 90 days: read, deploy on web-1; rm -rf /, made in the browser by \"Claude (claude.ai)\"";
    assert_eq!(hub.messages().last().unwrap(), &format!("AI agents: admin: {said}"));
    let history = hub.json("GET", &format!("/api/servers/{server}/deploy/activity"), Value::Null).await;
    assert_eq!((&history[0]["what"], &history[0]["by"], &history[0]["app"]), (&json!(said), &json!("admin"), &Value::Null));

    let file = std::fs::read(hub.app.config.data_dir.join("temuku.db-wal")).unwrap();
    for secret in [&access[4..], &refresh_token[4..], &refresh_token[4..36], &refresh_token[36..], code] {
        assert!(!file.windows(secret.len()).any(|w| w == secret.as_bytes()));
    }
    assert!(works(&restarted(&hub), &access).await);
    // What would fail later fails while the person looks.
    assert_eq!(code_error(&hub, body).await, "name_taken");
    let (_, viewer) = hub.join("viewer", "viewer", &[], &[]).await;
    assert_eq!(code_error(&viewer, allow(&query(&id, &[]), "x", &["deploy"])).await, "admin_only");
    let mut foreign = allow(&query(&id, &[]), "x", &[]);
    foreign["servers"] = json!([server]);
    assert_eq!(code_error(&viewer, foreign).await, "not_found");
    let mut long = allow(&query(&id, &[]), "x", &[]);
    long["days"] = 366.into();
    assert_eq!(code_error(&viewer, long).await, "invalid_days");
    assert!(hub.app.codes.lock().unwrap().is_empty());
}

async fn code_error(hub: &Hub, body: Value) -> String {
    code(hub.call("POST", "/api/oauth/approve", body).await).await
}

#[tokio::test]
async fn a_code_works_once_and_only_where_it_belongs() {
    let hub = Hub::ready().await;
    let id = client(&hub).await;
    let (_, other) = register(&hub, json!({ "client_name": "Claude", "redirect_uris": [BACK] })).await;
    let start = now() / 60 * 60;
    let mut minute = 0;
    let other = other["client_id"].as_str().unwrap();
    let cases: [(&str, &[(&str, &str)]); 11] = [
        ("another client", &[("client_id", other)]),
        ("no client", &[("client_id", "")]),
        ("another address", &[("redirect_uri", "http://localhost:3118/cb?a=b")]),
        ("no address", &[("redirect_uri", "")]),
        ("another verifier", &[("code_verifier", "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXX")]),
        ("no verifier", &[("code_verifier", "")]),
        ("the challenge as verifier", &[("code_verifier", CHALLENGE)]),
        ("another server", &[("resource", "https://evil.test/mcp")]),
        ("another grant", &[("grant_type", "refresh_token")]),
        ("no grant", &[("grant_type", "")]),
        ("a field twice", &[("client_id ", "x")]),
    ];
    for (what, other) in cases {
        minute += 60;
        hub.clock(start + minute);
        let code = code_of(&hub, &id, "a", &[]).await;
        let mut fields = HashMap::from([("grant_type", "authorization_code"), ("code", &code), ("client_id", &id), ("redirect_uri", BACK), ("code_verifier", VERIFIER)]);
        fields.extend(other.iter().copied());
        let mut fields: Vec<(&str, &str)> = fields.into_iter().collect();
        if what == "a field twice" {
            fields.retain(|f| f.0 != "client_id ");
            fields.push(("client_id", &id));
        }
        assert_eq!(bad(post_form(&hub, "/oauth/token", &fields).await).await.0, 400, "{what}");
        assert_eq!(bad(exchange(&hub, &id, &code).await).await, invalid_grant(), "used up by {what}");
    }
    assert_eq!(count(&hub, "SELECT count(*) FROM connections"), 0);

    let code = code_of(&hub, &id, "a", &[]).await;
    hub.clock(start + minute + 60);
    assert_eq!(bad(exchange(&hub, &id, &code).await).await, invalid_grant(), "60 seconds");
    let code = code_of(&hub, &id, "a", &[]).await;
    hub.clock(start + minute + 60 + 59);
    // Two at once.
    let both = tokio::join!(exchange(&hub, &id, &code), exchange(&hub, &id, &code));
    let mut status = [both.0.status().as_u16(), both.1.status().as_u16()];
    status.sort();
    assert_eq!((status, count(&hub, "SELECT count(*) FROM connections")), ([200, 400], 1));

    // One person has at most five, the newest ones, and others keep theirs.
    let (_, second) = hub.join("second", "viewer", &[], &[]).await;
    let theirs = code_of(&second, &id, "b", &[]).await;
    let mut codes = Vec::new();
    for n in 0..7 {
        hub.clock(start + minute + 180 + n);
        codes.push(code_of(&hub, &id, "b", &[]).await);
    }
    assert_eq!(hub.app.codes.lock().unwrap().len(), 5, "that of the other person is over by now");
    assert_eq!(bad(exchange(&hub, &id, &theirs).await).await, invalid_grant());
    assert_eq!(bad(exchange(&hub, &id, &codes[1]).await).await, invalid_grant());
    good(exchange(&hub, &id, &codes[2]).await).await;
    // Codes do not outlive the hub.
    assert_eq!(bad(exchange(&restarted(&hub), &id, &codes[3]).await).await, invalid_grant());
}

#[tokio::test]
async fn a_form_is_a_form() {
    let hub = Hub::ready().await;
    for (kind, body) in [("application/json", "{\"grant_type\":\"refresh_token\"}".to_string()), ("application/x-www-form-urlencoded", "a b\n".into()), ("application/x-www-form-urlencoded", "x".repeat(20_000)), ("application/x-www-form-urlencoded", "x".repeat(70_000))] {
        let req = Request::post("/oauth/token").header("content-type", kind).body(body.into()).unwrap();
        assert_eq!(bad(hub.send(req).await).await, (400, "invalid_request".into()));
    }
    assert_eq!(bad(hub.send(Request::post("/oauth/token").body(Body::empty()).unwrap()).await).await.1, "invalid_request");
    assert_eq!(bad(post_form(&hub, "/oauth/token", &[("grant_type", "password"), ("username", "admin"), ("password", PASSWORD)]).await).await.1, "unsupported_grant_type");
    hub.clock(now() / 60 * 60 + 60);
    for _ in 0..30 {
        assert_eq!(refresh(&hub, "x", "x").await.status(), 400);
    }
    let res = refresh(&hub, "x", "x").await;
    assert_eq!(res.headers()["retry-after"], "60");
    assert_eq!(bad(res).await, (429, "temporarily_unavailable".into()));
    // Another address has its own count.
    let mut req = Request::post("/oauth/token").header("content-type", "application/x-www-form-urlencoded").header("x-forwarded-for", "203.0.113.9").body(Body::from("grant_type=x")).unwrap();
    req.extensions_mut().insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([10, 0, 0, 1], 5))));
    assert_eq!(hub.send(req).await.status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refresh_token_works_once() {
    let hub = Hub::ready().await;
    hub.telegram();
    let (server, _) = server(&hub).await;
    let id = client(&hub).await;
    let start = now();
    hub.clock(start);
    let (first, r1, _) = good(exchange(&hub, &id, &code_of(&hub, &id, "a", ALL).await).await).await;
    hub.clock(start + 3599);
    assert!(works(&hub, &first).await);
    hub.clock(start + 3601);
    assert!(!works(&hub, &first).await);

    // What does not belong together uses nothing up.
    assert_eq!(bad(refresh(&hub, "tmc_other", &r1).await).await, invalid_grant());
    assert_eq!(bad(post_form(&hub, "/oauth/token", &[("grant_type", "refresh_token"), ("refresh_token", &r1), ("client_id", &id), ("resource", "https://evil.test/mcp")]).await).await, (400, "invalid_target".into()));
    let (second, r2, all) = good(refresh(&hub, &id, &r1).await).await;
    assert_eq!((&all["scope"], works(&hub, &second).await), (&json!("read logs deploy propose"), true));
    let (third, r3, _) = good(refresh(&hub, &id, &r2).await).await;
    assert!(!works(&hub, &second).await, "a new one replaces the one before");
    assert_eq!(count(&hub, "SELECT count(*) FROM connections"), 1);

    // An old one comes back: it ends, with one message, however often it comes.
    let told = || hub.messages().iter().filter(|m| m.contains("an old token of it came back")).count();
    assert_eq!(told(), 0);
    for old in [&r1, &r2, &r3, &r1] {
        assert_eq!(bad(refresh(&hub, &id, old).await).await, invalid_grant());
        assert_eq!(told(), 1);
    }
    assert!(!works(&hub, &third).await);
    let history = hub.json("GET", &format!("/api/servers/{server}/deploy/activity"), Value::Null).await;
    assert!(history[0]["by"] == "Temuku" && history[0]["what"].as_str().unwrap().starts_with("connection \"a\" of admin ended: an old token"), "{history}");
    assert!(!format!("{history}{:?}", hub.messages()).contains("tmf_"));

    // Two at once: one wins. The other one is a second use, so the connection ends.
    for n in 0..5 {
        hub.clock(start + 7200 + n * 60);
        let (_, token, _) = good(exchange(&hub, &id, &code_of(&hub, &id, "b", &[]).await).await).await;
        let call = || {
            let (app, id, token) = (hub.app.clone(), id.clone(), token.clone());
            tokio::spawn(async move { refresh(&std::mem::ManuallyDrop::new(Hub { app, cookie: String::new() }), &id, &token).await.status().as_u16() })
        };
        let (one, two) = (call(), call());
        let mut status = [one.await.unwrap(), two.await.unwrap()];
        status.sort();
        assert_eq!((status, count(&hub, "SELECT count(*) FROM connections"), told()), ([200, 400], 0, 2 + n as usize));
    }
}

#[tokio::test]
async fn tokens_end_with_their_connection() {
    let hub = Hub::ready().await;
    hub.telegram();
    let id = client(&hub).await;
    let start = now();
    hub.clock(start);
    // 30 days without use.
    let (_, idle, _) = good(exchange(&hub, &id, &code_of(&hub, &id, "a", &[]).await).await).await;
    hub.clock(start + 30 * 86400 - 1);
    let (_, idle, _) = good(refresh(&hub, &id, &idle).await).await;
    hub.clock(start + 60 * 86400);
    assert_eq!(bad(refresh(&hub, &id, &idle).await).await, invalid_grant());
    // It is over then: its name is free again, and it says nothing more.
    let mut body = allow(&query(&id, &[]), "a", &[]);
    body["days"] = 1.into();
    let to = hub.json("POST", "/api/oauth/approve", body).await["redirect"].as_str().unwrap().to_owned();
    let code = to.split("code=").nth(1).unwrap().split('&').next().unwrap();
    let begin = hub.app.now();
    let (_, short, _) = good(exchange(&hub, &id, code).await).await;
    hub.clock(begin + 86400 - 100);
    let (access, last, all) = good(refresh(&hub, &id, &short).await).await;
    assert_eq!(all["expires_in"], 100);
    hub.clock(begin + 86400);
    assert!(!works(&hub, &access).await);
    for token in [&last, &short] {
        assert_eq!(bad(refresh(&hub, &id, token).await).await, invalid_grant());
    }
    assert_eq!(hub.messages().iter().filter(|m| m.contains("old token")).count(), 0);
    db::maintain(&hub.app.db, begin + 40 * 86400).unwrap();
    assert_eq!(count(&hub, "SELECT count(*) FROM connections"), 0);
}

#[tokio::test]
async fn each_kind_of_token_has_its_own_door() {
    let hub = Hub::ready().await;
    let id = client(&hub).await;
    let (_, made) = connection(&hub, "by hand", &[], Value::Null).await;
    let (access, refresh_token, _) = good(exchange(&hub, &id, &code_of(&hub, &id, "a", &[]).await).await).await;
    let code = code_of(&hub, &id, "b", &[]).await;
    for wrong in [&refresh_token, &code, &format!("tma_{}", &refresh_token[4..]), &access.replace("tma_", "tmm_"), &made.replace("tmm_", "tma_")] {
        assert!(!works(&hub, wrong).await);
    }
    for wrong in [&access, &made, &code, &made.replace("tmm_", "tmf_"), &refresh_token[..99], &refresh_token.to_uppercase(), &format!("{refresh_token}0")] {
        assert_eq!(bad(refresh(&hub, &id, wrong).await).await, invalid_grant());
        assert_eq!(post_form(&hub, "/oauth/revoke", &[("token", if wrong == access.as_str() { "x" } else { wrong })]).await.status(), 200);
    }
    for wrong in [&access, &refresh_token, &made] {
        assert_eq!(bad(exchange(&hub, &id, wrong).await).await, invalid_grant());
        assert_eq!(ci(&hub.with(""), "GET", "/api/servers", wrong, Value::Null).await.status(), 401);
        assert_eq!(ci(&hub.with(""), "POST", "/api/ci/deploy", wrong, json!({ "tag": "v1" })).await.status(), 401);
    }
    assert!(works(&hub, &access).await && works(&hub, &made).await, "none of that ended one");

    // Both kinds end it, and it is told once.
    hub.telegram();
    assert_eq!(post_form(&hub, "/oauth/revoke", &[("token", &access), ("token_type_hint", "refresh_token")]).await.status(), 200);
    assert_eq!((works(&hub, &access).await, bad(refresh(&hub, &id, &refresh_token).await).await), (false, invalid_grant()));
    assert_eq!(post_form(&hub, "/oauth/revoke", &[("token", &access)]).await.status(), 200);
    assert_eq!(hub.messages(), ["AI agents: admin: connection \"a\" of admin ended: the program \"Claude (claude.ai)\" ended it itself"]);
    let (access, refresh_token, _) = good(exchange(&hub, &id, &code).await).await;
    assert_eq!(post_form(&hub, "/oauth/revoke", &[("token", &refresh_token)]).await.status(), 200);
    assert!(!works(&hub, &access).await && works(&hub, &made).await);
}

#[tokio::test]
async fn what_happens_to_the_person_happens_to_the_client() {
    let hub = Hub::ready().await;
    let id = client(&hub).await;
    let (user, second) = hub.join("second", "admin", &[], &[]).await;
    // Demoted between the consent and the exchange, and an admin again later.
    let code = code_of(&second, &id, "a", ALL).await;
    hub.json("PATCH", &format!("/api/users/{user}"), json!({ "role": "viewer" })).await;
    let (access, refresh_token, all) = good(exchange(&hub, &id, &code).await).await;
    assert_eq!(all["scope"], "read");
    hub.json("PATCH", &format!("/api/users/{user}"), json!({ "role": "admin" })).await;
    assert_eq!(tools(&hub, &access).await.len(), 10);
    // Demoted afterwards.
    let (full, full_refresh, _) = good(exchange(&hub, &id, &code_of(&second, &id, "b", ALL).await).await).await;
    assert_eq!(tools(&hub, &full).await.len(), 16);
    hub.json("PATCH", &format!("/api/users/{user}"), json!({ "role": "viewer" })).await;
    assert_eq!(tools(&hub, &full).await.len(), 10);
    assert_eq!(good(refresh(&hub, &id, &full_refresh).await).await.2["scope"], "read");

    // A session that ended allows nothing.
    let (_, third) = hub.join("third", "viewer", &[], &[]).await;
    third.call("POST", "/api/logout", json!({})).await;
    assert_eq!(third.call("POST", "/api/oauth/approve", allow(&query(&id, &[]), "x", &[])).await.status(), 401);

    // A new password of one's own keeps the connections and voids a code on its way.
    let (_, token) = connection(&second, "by hand", &[], Value::Null).await;
    let code = code_of(&second, &id, "c", &[]).await;
    let changed = second.call("POST", "/api/me/password", json!({ "current": PASSWORD, "password": "another long password" })).await;
    assert_eq!(changed.status(), 204);
    assert!(works(&hub, &access).await && works(&hub, &token).await);
    assert_eq!(bad(exchange(&hub, &id, &code).await).await, invalid_grant());

    // A reset ends all of them, by link and on the command line, and those of nobody else.
    let (_, mine) = connection(&hub, "mine", &[], Value::Null).await;
    let code = code_of(&second, &id, "c", &[]).await;
    let link = hub.json("POST", &format!("/api/users/{user}/link"), Value::Null).await;
    assert_eq!(hub.with("").call("POST", "/api/link/accept", json!({ "token": link_token(&link), "password": PASSWORD })).await.status(), 204);
    assert!(!works(&hub, &access).await && !works(&hub, &token).await && works(&hub, &mine).await);
    assert_eq!(bad(refresh(&hub, &id, &refresh_token).await).await, invalid_grant());
    assert_eq!(bad(exchange(&hub, &id, &code).await).await, invalid_grant());
    let code = code_of(&hub, &id, "d", &[]).await;
    let mut conn = rusqlite::Connection::open(hub.app.config.data_dir.join("temuku.db")).unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    auth::reset_password(&mut conn, Some("admin"), "a third long password").unwrap();
    assert_eq!((works(&hub, &mine).await, count(&hub, "SELECT count(*) FROM connections")), (false, 0));
    assert_eq!(bad(exchange(&hub, &id, &code).await).await, invalid_grant());
}

#[tokio::test]
async fn a_connection_made_by_hand_is_told_too() {
    let hub = Hub::ready().await;
    hub.telegram();
    let (server, _) = server(&hub).await;
    let (_, token) = connection(&hub, "Claude Code", ALL, Value::Null).await;
    let told = hub.messages();
    assert_eq!(told.last().unwrap(), "AI agents: admin: new connection \"Claude Code\" for 30 days: read, logs, deploy, propose on all servers that this user sees");
    let history = hub.json("GET", &format!("/api/servers/{server}/deploy/activity"), Value::Null).await;
    assert_eq!(history[0]["what"], "new connection \"Claude Code\" for 30 days: read, logs, deploy, propose on all servers that this user sees");
    assert!(!format!("{told:?}{history}").contains(&token[4..]));
    assert_eq!((&hub.json("GET", "/api/connections", Value::Null).await[0]["kind"], oauth::challenge(&hub.app).is_sensitive()), (&json!("token"), false));
}

/// Connections of a hub that had them before the browser came.
#[test]
fn connections_stay_when_oauth_comes() {
    let dir = std::env::temp_dir().join(format!("temuku-test-{}", auth::random_hex(8)));
    std::fs::create_dir_all(&dir).unwrap();
    let conn = rusqlite::Connection::open(dir.join("temuku.db")).unwrap();
    for sql in &db::MIGRATIONS[..5] {
        conn.execute_batch(sql).unwrap();
    }
    conn.execute_batch(
        "PRAGMA user_version = 5;
         INSERT INTO users (id, username, admin, password_hash) VALUES (1, 'ann', 1, 'hash');
         INSERT INTO connections (user_id, name, token_hash, rights, all_servers, created_at, expires_at) VALUES (1, 'a', x'01', '[\"read\"]', 1, 5, 500), (1, 'b', x'02', '[\"read\"]', 1, 5, 500);",
    )
    .unwrap();
    conn.execute("UPDATE connections SET token_hash = ? WHERE name = 'a'", [auth::sha256("tmm_x")]).unwrap();
    drop(conn);
    let conn = db::open(&dir).unwrap();
    assert!(crate::connections::enter(&conn, &auth::sha256("tmm_x"), 499).is_ok() && crate::connections::enter(&conn, &auth::sha256("tmm_x"), 500).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

// ---- what the second review found

#[tokio::test]
async fn junk_stops_nobody_behind_the_same_address() {
    let hub = Hub::ready().await;
    let id = client(&hub).await;
    hub.clock(now() / 60 * 60);
    let code = code_of(&hub, &id, "a", &[]).await;
    for _ in 0..40 {
        refresh(&hub, "x", &format!("tmf_{}", "0".repeat(96))).await;
    }
    assert_eq!(bad(exchange(&hub, &id, "junk").await).await.0, 429);
    let (_, token, _) = good(exchange(&hub, &id, &code).await).await;
    let (access, token, _) = good(refresh(&hub, &id, &token).await).await;
    assert!(works(&hub, &access).await);
    // Known ones use up nothing of the count.
    hub.clock(now() / 60 * 60 + 60);
    let mut token = token;
    for _ in 0..35 {
        token = good(refresh(&hub, &id, &token).await).await.1;
    }
    assert_eq!(bad(exchange(&hub, &id, "junk").await).await, invalid_grant());
}

#[tokio::test]
async fn every_code_of_a_request_is_used_up() {
    let hub = Hub::ready().await;
    let id = client(&hub).await;
    let (first, second) = (code_of(&hub, &id, "a", &[]).await, code_of(&hub, &id, "b", &[]).await);
    let twice = [("grant_type", "authorization_code"), ("code", first.as_str()), ("code", second.as_str())];
    assert_eq!(bad(post_form(&hub, "/oauth/token", &twice).await).await, (400, "invalid_request".into()));
    for code in [&first, &second] {
        assert_eq!(bad(exchange(&hub, &id, code).await).await, invalid_grant());
    }
}

#[tokio::test]
async fn names_cannot_pass_for_another_entry() {
    let hub = Hub::ready().await;
    let (server, _) = server(&hub).await;
    for name in [
        "web\" stopped", "a\u{201d} b", "a\u{301d}b", "a\u{275d}b", "a\u{2ba}b", "a\u{2ee}b", "a\u{ff9e}b", "a' ended: 'b", "a\u{202e}b", "a\u{3164}b", "a\u{fe0f}b", "a\nb",
        "see https://evil.test", "see evil.example.com/login", "[log in](evil.example.com)", "mailto:a@evil.test", "@everyone", "<!channel>",
        "evil.com", "v1.2 evil.com", "e\u{301}.com", "1.com", "\u{43f}.\u{440}\u{444}", "evil\u{3002}com", "evil.\u{301}com", "\u{301}a",
    ] {
        let body = json!({ "name": name, "rights": [], "servers": null, "days": 5 });
        assert_eq!(code(hub.call("POST", "/api/connections", body).await).await, "invalid_name", "{name:?}");
    }
    // The last four are what the consent page suggests for claude.ai, localhost:3118, 127.0.0.1:3118 and [::1]:9.
    for name in [
        "Ann (old) laptop_2", "Claude v1.2", "Dr. No", ".NET", "a. b", "Gr\u{fc}\u{df}e", "e\u{301}te\u{301}", "\u{939}\u{93f}\u{928}\u{94d}\u{926}\u{940}", "\u{e17}\u{e35}\u{e48}", "\u{65e5}\u{672c}\u{8a9e}", "\u{627}\u{644}\u{639}\u{631}\u{628}\u{64a}\u{629}",
        "claude-ai", "localhost-3118", "127-0-0-1-3118", "1-9",
    ] {
        let body = json!({ "name": name, "rights": [], "servers": null, "days": 5 });
        assert_eq!(hub.call("POST", "/api/connections", body).await.status(), 200, "{name:?}");
    }

    let (_, viewer) = hub.join("viewer", "viewer", &[], &[&server]).await;
    let to = "http://localhost/";
    let id = register(&hub, json!({ "client_name": "X\" ended it. admin: \u{201c}web\u{201d} stopped (by admin)", "redirect_uris": [to] })).await.1["client_id"].as_str().unwrap().to_owned();
    let asked = query(&id, &[("redirect_uri", to)]);
    let back = viewer.json("POST", "/api/oauth/approve", allow(&asked, "a", &[])).await["redirect"].as_str().unwrap().to_owned();
    let code = back.split("code=").nth(1).unwrap().split('&').next().unwrap();
    hub.telegram();
    let fields = [("grant_type", "authorization_code"), ("code", code), ("client_id", &id), ("redirect_uri", to), ("code_verifier", VERIFIER)];
    let (access, ..) = good(post_form(&hub, "/oauth/token", &fields).await).await;
    post_form(&hub, "/oauth/revoke", &[("token", &access)]).await;
    let program = "\"X ended it. admin web stopped (by admin) (localhost)\"";
    let lines = [format!("new connection \"a\" for 90 days: read on all servers that this user sees, made in the browser by {program}"), format!("connection \"a\" of viewer ended: the program {program} ended it itself")];
    assert_eq!(hub.messages(), lines.clone().map(|line| format!("AI agents: viewer: {line}")));
    let history = hub.json("GET", &format!("/api/servers/{server}/deploy/activity"), Value::Null).await;
    for (entry, line) in history.as_array().unwrap().iter().zip(lines.iter().rev()) {
        assert_eq!((&entry["by"], &entry["what"]), (&json!("viewer"), &json!(line)));
    }
}
