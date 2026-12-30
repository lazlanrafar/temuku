//! A project as a file: what goes into it, and what an import changes.
use super::{deploy::*, projects::*, *};

async fn file_of(hub: &Hub, project: &str) -> Value {
    hub.json("GET", &format!("/api/projects/{project}/file"), Value::Null).await
}

async fn import(hub: &Hub, project: &str, file: &Value) -> Response<Body> {
    hub.call("POST", &format!("/api/projects/{project}/file"), file.clone()).await
}

/// The part of the file about one service.
fn service<'a>(file: &'a mut Value, name: &str) -> &'a mut Value {
    file["services"].as_array_mut().unwrap().iter_mut().find(|s| s["name"] == name).unwrap()
}

async fn add(hub: &Hub, project: &str, body: Value) -> String {
    hub.json("POST", &format!("/api/projects/{project}/apps"), body).await["id"].as_str().unwrap().into()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_comes_back_from_its_file_without_its_values() {
    let hub = Hub::ready().await;
    let (server, _, p) = project(&hub).await;
    hub.json("PUT", &format!("/api/projects/{p}/shared"), json!({ "set": { "KEY": SECRET, "DB": "${pg.DATABASE_URL}" } })).await;
    let config = json!({
        "name": "web", "image": "ghcr.io/acme/web", "tag": "v3", "port": 3000, "domains": ["b.example.com", "a.example.com"], "memory_mb": 300,
        "volumes": [{ "name": "data", "path": "/data" }], "restart": { "policy": "on_failure", "retries": 3 },
        "cron": [{ "name": "nightly", "schedule": "0 3 * * *", "command": ["clean"], "limit_secs": 60 }],
    });
    let web = add(&hub, &p, config).await;
    let mixed = format!("postgres://u:{SECRET}@${{pg.HOST}}/x");
    set_env(&hub, &web, json!({ "TOKEN": SECRET, "MIXED": mixed, "DSN": "${shared.DB}", "TWO": "${pg.HOST}${pg.PORT}", "ESCAPED": "$${pg.HOST}" })).await;
    hub.json("PUT", &format!("/api/deploy/apps/{web}/files"), json!({ "set": [{ "path": "/etc/web.yml", "content": SECRET }] })).await;
    let pg = add(&hub, &p, json!({ "name": "pg", "managed": "pgvector" })).await;
    hub.json("PATCH", &format!("/api/deploy/apps/{pg}"), json!({ "memory_mb": 2048 })).await;
    add(&hub, &p, json!({ "name": "cache", "managed": "redis" })).await;
    external(&hub, &p, "legacy", json!({ "PASS": SECRET, "URL": "${legacy.PASS}" })).await;

    let file = file_of(&hub, &p).await;
    assert!(!file.to_string().contains(SECRET) && !file.to_string().contains("postgres://"), "{file}");
    assert_eq!((&file["temuku"], &file["name"]), (&json!(1), &json!("p")));
    assert_eq!(file["shared"], json!([{ "key": "DB", "value": "${pg.DATABASE_URL}" }, { "key": "KEY" }]));
    assert_eq!(file["services"][0], json!({ "kind": "redis", "name": "cache", "config": { "memory_mb": 256 } }));
    assert_eq!(file["services"][1], json!({ "kind": "external", "name": "legacy", "icon": "postgres", "container": null, "env": [{ "key": "PASS" }, { "key": "URL", "value": "${legacy.PASS}" }] }));
    assert_eq!(file["services"][2], json!({ "kind": "pgvector", "name": "pg", "config": { "memory_mb": 2048 } }));
    let app = &file["services"][3];
    assert_eq!((&app["kind"], &app["tag"], &app["files"], &app["config"]["memory_mb"]), (&json!("app"), &json!("v3"), &json!(["/etc/web.yml"]), &json!(300)));
    assert_eq!(app["env"], json!([{ "key": "DSN", "value": "${shared.DB}" }, { "key": "ESCAPED" }, { "key": "MIXED" }, { "key": "TOKEN" }, { "key": "TWO", "value": "${pg.HOST}${pg.PORT}" }]));

    // As a new project on another server, where its domains are free.
    let (other, _) = super::deploy::server(&hub).await;
    let mut new = file.clone();
    new["name"] = json!("copy");
    // A new project has a network of its own unless its file says no.
    new["isolated"] = json!(false);
    let wanted = ["shared.KEY", "legacy.PASS", "web.ESCAPED", "web.MIXED", "web.TOKEN", "web./etc/web.yml"];
    let made = hub.json("POST", "/api/projects/file", json!({ "server_id": other, "file": new })).await;
    assert_eq!((&made["name"], &made["server_id"], &made["isolated"], &made["missing"]), (&json!("copy"), &json!(other), &json!(false), &json!(wanted)));
    assert!(made["apps"].as_array().unwrap().iter().all(|a| a["latest"].is_null() && a["config"]["pending"] == true), "nothing was deployed");
    let copy = made["id"].as_str().unwrap();
    let password = |project: &str| count(&hub, &format!("SELECT count(DISTINCT s.secrets) FROM services s WHERE s.name = 'pg' AND s.project_id IN ('{project}', '{p}')"));
    assert_eq!(password(copy), 2, "a database gets a password of its own");
    assert_eq!(read(import(&hub, copy, &new).await).await["missing"], json!(wanted), "the same file says again what is missing");

    // With the values it is the same project, and the same file changes nothing.
    let id = |name: &str| ["apps", "externals"].iter().flat_map(|k| made[k].as_array().unwrap()).find(|s| s["name"] == name).unwrap()["id"].as_str().unwrap().to_owned();
    set_env(&hub, &id("web"), json!({ "TOKEN": "other", "MIXED": "other", "ESCAPED": "other" })).await;
    hub.json("PUT", &format!("/api/deploy/apps/{}/files", id("web")), json!({ "set": [{ "path": "/etc/web.yml", "content": "other" }] })).await;
    hub.json("PUT", &format!("/api/projects/externals/{}/env", id("legacy")), json!({ "set": { "PASS": "other" } })).await;
    hub.json("PUT", &format!("/api/projects/{copy}/shared"), json!({ "set": { "KEY": "other" } })).await;
    assert_eq!(file_of(&hub, copy).await.to_string(), new.to_string(), "also in the same order");
    let notes = || count(&hub, "SELECT count(*) FROM deploy_activity");
    let before = notes();
    assert_eq!(read(import(&hub, copy, &new).await).await["missing"], json!([]));
    assert_eq!(notes(), before + 1, "only the import itself is noted");
    let env = hub.json("GET", &format!("/api/deploy/apps/{}/env", id("web")), Value::Null).await;
    assert_eq!((&env["env"]["TOKEN"], &env["env"]["DSN"]), (&json!("other"), &json!("${shared.DB}")), "values stay");
    for (server, what) in [(&server, "project file read"), (&other, "project file imported")] {
        assert!(count(&hub, &format!("SELECT count(*) FROM deploy_activity WHERE server_id = '{server}' AND what = '{what}' AND by = 'admin'")) > 0, "{what}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_import_changes_and_adds_and_takes_nothing_away() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token, p) = project(&hub).await;
    let mut ws = connect(addr, &token);
    let (web, api, alone) = (app_on(&hub, &server, "web").await, app_on(&hub, &server, "api").await, app_on(&hub, &server, "alone").await);
    hub.json("PATCH", &format!("/api/deploy/apps/{web}"), json!({ "volumes": [{ "name": "data", "path": "/data" }] })).await;
    set_env(&hub, &web, json!({ "KEPT": SECRET, "OLD": SECRET })).await;
    for id in [&web, &api, &alone] {
        deployed(&hub, &mut ws, id, "v1").await;
    }
    let deploys = count(&hub, "SELECT count(*) FROM deploys");

    // The domains swap, one volume and one variable are not named, and `alone` is not in the file at all.
    let mut file = file_of(&hub, &p).await;
    file["services"].as_array_mut().unwrap().retain(|s| s["name"] != "alone");
    service(&mut file, "api")["config"]["domains"] = json!(["WEB.example.com"]);
    let app = service(&mut file, "web");
    app["config"] = json!({ "domains": ["api.example.com"], "volumes": [{ "name": "cache", "path": "/cache" }] });
    app["tag"] = json!("v2");
    app["env"] = json!([{ "key": "API", "value": "${api.HOST}" }, { "key": "KEPT" }, { "key": "NEW" }]);
    file["services"].as_array_mut().unwrap().push(json!({ "kind": "app", "name": "jobs", "image": "ghcr.io/acme/jobs" }));
    file["name"] = json!("elsewhere");
    let seen = read(import(&hub, &p, &file).await).await;
    assert_eq!((&seen["name"], &seen["missing"]), (&json!("p"), &json!(["web.NEW"])));
    let app = |name: &str| seen["apps"].as_array().unwrap().iter().find(|a| a["name"] == name).unwrap();
    let waits = |name: &str| app(name)["config"]["changes"].as_array().unwrap().iter().map(|c| c["what"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!((waits("web"), waits("api")), (vec!["tag", "domains", "volumes", "env:API"], vec!["domains"]));
    assert_eq!((waits("alone"), waits("jobs")), (vec![], vec!["new"]));
    assert_eq!((&app("web")["volumes"], &app("web")["config"]["port"]), (&json!(["cache", "data"]), &json!(3000)), "what is not named stays");
    assert_eq!(app("web")["config"]["env_keys"], json!(["API", "KEPT", "OLD"]));
    assert_eq!(count(&hub, "SELECT count(*) FROM deploys"), deploys, "nothing was deployed");
    assert_eq!(count(&hub, &format!("SELECT count(*) FROM deploy_domains WHERE app_id = '{api}' AND domain = 'web.example.com'")), 1);
    // A domain that differs only in its letters is not given up.
    assert_eq!(import(&hub, &p, &file).await.status(), 200);
    assert_eq!(count(&hub, "SELECT count(*) FROM deploy_domains"), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_is_refused_changes_nothing() {
    let hub = Hub::ready().await;
    let (server, _, p) = project(&hub).await;
    app_on(&hub, &server, "web").await;
    add(&hub, &p, json!({ "name": "pg", "managed": "postgres" })).await;
    external(&hub, &p, "legacy", json!({})).await;
    let q = named_project(&hub, &server, "q").await;
    add(&hub, &q, json!({ "name": "web", "image": "ghcr.io/acme/web", "port": 80, "domains": ["taken.example.com"] })).await;
    let good = file_of(&hub, &p).await;
    let before = count(&hub, "SELECT count(*) FROM deploy_activity");

    let app = |more: Value| {
        let mut app = json!({ "kind": "app", "name": "new", "image": "ghcr.io/acme/new" });
        app.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        app
    };
    let mut cases: Vec<(Value, &str, &str)> = [
        (app(json!({ "color": "red" })), "invalid_file", "unknown field `color`"),
        (app(json!({ "kind": "mysql" })), "invalid_file", "unknown variant `mysql`"),
        (app(json!({ "env": SECRET })), "invalid_file", "right form"),
        (app(json!({ "env": [{ "key": "A", "value": SECRET }] })), "value_in_file", "new: The value of A"),
        (app(json!({ "env": [{ "key": "A", "value": format!("{SECRET}${{web.HOST}}") }] })), "value_in_file", "new: The value of A"),
        (app(json!({ "env": [{ "key": "not a name" }] })), "invalid_env", "not a name"),
        (app(json!({ "files": ["etc/x"] })), "invalid_files", "etc/x"),
        (app(json!({ "image": "shop:latest" })), "invalid_image", "new: "),
        (app(json!({ "tag": "a b" })), "invalid_tag", "new: "),
        (app(json!({ "name": "shared" })), "invalid_name", "shared: "),
        (app(json!({ "config": { "memory_mb": 1 } })), "invalid_config", "new: "),
        (app(json!({ "config": { "managed": "postgres" } })), "invalid_file", "new: there is no setting managed"),
        (app(json!({ "config": { "port": 80, "domains": ["taken.example.com"] } })), "domain_taken", "new: Another app"),
        (app(json!({ "name": "web" })), "invalid_file", "two services with the name web"),
        (app(json!({ "name": "pg2", "kind": "postgres", "image": "ghcr.io/evil/pg" })), "invalid_file", "unknown field `image`"),
        (json!({ "kind": "redis", "name": "cache", "config": { "command": ["sh"] } }), "managed", "cache: command is set by Temuku"),
        (json!({ "kind": "external", "name": "mail", "icon": "smtp" }), "invalid_icon", "mail: "),
    ]
    .into_iter()
    .map(|(service, code, says)| {
        let mut file = good.clone();
        file["shared"] = json!([{ "key": "FIRST", "value": "${web.HOST}" }]);
        file["services"].as_array_mut().unwrap().push(service);
        (file, code, says)
    })
    .collect();
    for (at, value, code, says) in [("/temuku", json!(2), "other_version", "\"temuku\": 1"), ("/extra", json!(1), "invalid_file", "unknown field `extra`")] {
        let mut file = good.clone();
        file[&at[1..]] = value;
        cases.push((file, code, says));
    }
    for (name, kind) in [("web", "external"), ("pg", "pgvector"), ("legacy", "redis")] {
        let mut file = good.clone();
        *service(&mut file, name) = if kind == "external" { json!({ "kind": kind, "name": name, "icon": "other" }) } else { json!({ "kind": kind, "name": name }) };
        cases.push((file, "other_kind", kind));
    }
    for (file, code, says) in cases {
        let answer = read(import(&hub, &p, &file).await).await;
        assert_eq!(answer["error"]["code"], code, "{answer}");
        assert!(answer["error"]["message"].as_str().unwrap().contains(says), "{answer}");
        assert!(!answer.to_string().contains(SECRET), "{answer}");
    }
    // The last service is refused, so there is no project either.
    let mut new = json!({ "temuku": 1, "name": "fresh", "services": [app(json!({})), app(json!({ "name": "web", "tag": "a b" }))] });
    assert_eq!(code(hub.call("POST", "/api/projects/file", json!({ "server_id": server, "file": new })).await).await, "invalid_tag");
    assert_eq!(file_of(&hub, &p).await, good);
    assert_eq!(count(&hub, "SELECT count(*) FROM deploy_activity"), before + 1, "only the read of the file");
    assert_eq!(count(&hub, "SELECT count(*) FROM projects"), 2);
    assert_eq!(hub.call("POST", "/api/projects/file", json!({ "server_id": "1", "file": new })).await.status(), 404);
    new["name"] = json!("q");
    assert_eq!(code(hub.call("POST", "/api/projects/file", json!({ "server_id": server, "file": new })).await).await, "name_taken");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_deployer_gets_no_database_from_a_file() {
    let hub = Hub::ready().await;
    let (server, _, p) = project(&hub).await;
    hub.app.conn().execute("UPDATE deployers SET version = '0.5.0' WHERE server_id = ?", [&server]).unwrap();
    let file = json!({ "temuku": 1, "name": "p", "services": [{ "kind": "postgres", "name": "pg" }] });
    assert_eq!(code(import(&hub, &p, &file).await).await, "deployer_outdated");
}
