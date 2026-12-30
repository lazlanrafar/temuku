//! Projects: references, what waits to be applied, and external services.
use super::{deploy::*, *};

/// A server with a deployer and an empty project `p`.
pub async fn project(hub: &Hub) -> (String, String, String) {
    let (server, token) = server(hub).await;
    let project = project_on(hub, &server).await;
    (server, token, project)
}

pub async fn external(hub: &Hub, project: &str, name: &str, env: Value) -> String {
    let made = hub.json("POST", &format!("/api/projects/{project}/externals"), json!({ "name": name, "icon": "postgres" })).await;
    let id = made["id"].as_str().unwrap().to_owned();
    hub.json("PUT", &format!("/api/projects/externals/{id}/env"), json!({ "set": env })).await;
    id
}

pub async fn set_env(hub: &Hub, app: &str, set: Value) -> Value {
    hub.json("PUT", &format!("/api/deploy/apps/{app}/env"), json!({ "set": set })).await
}

async fn read_project(hub: &Hub, id: &str) -> Value {
    hub.json("GET", &format!("/api/projects/{id}"), Value::Null).await
}

/// Deploys a tag and lets it succeed.
pub async fn deployed(hub: &Hub, ws: &mut Agent, app: &str, tag: &str) -> (String, Value) {
    let job = ask(hub, app, json!({ "tag": tag })).await;
    let run = hear(ws);
    say(ws, done(&job, true));
    until(hub, app, "/current/id", job.clone()).await;
    (job, run["action"].clone())
}

/// The names of what waits for an app.
fn waits(app: &Value) -> Vec<String> {
    let list = app["config"]["changes"].as_array().unwrap();
    assert_eq!(app["config"]["pending"], !list.is_empty());
    list.iter().map(|c| format!("{} {}", c["what"].as_str().unwrap(), c["how"].as_str().unwrap())).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn services_use_each_other() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token, p) = project(&hub).await;
    let db = external(&hub, &p, "postgres", json!({ "PASS": SECRET, "URL": "postgres://u:${postgres.PASS}@${shared.DB_HOST}/x" })).await;
    hub.json("PUT", &format!("/api/projects/{p}/shared"), json!({ "set": { "DB_HOST": "10.0.0.5", "ENV": "live" } })).await;
    let (web, api) = (app_on(&hub, &server, "web").await, app_on(&hub, &server, "api").await);
    set_env(&hub, &api, json!({ "PORT": "9999", "DATABASE_URL": "${postgres.URL}", "SELF": "${api.HOST}" })).await;
    let seen = set_env(&hub, &web, json!({ "API": "http://${api.HOST}:${api.PORT}", "DSN": "${postgres.URL}", "SITE": "https://${web.DOMAIN}", "HOME_DIR": "${HOME}", "RAW": "$${api.HOST}" })).await;
    let refs: Vec<_> = seen["config"]["refs"].as_array().unwrap().iter().map(|r| format!("{} {}.{} {}", r["key"], r["service"], r["target"], r["alone"]).replace('"', "")).collect();
    assert_eq!(refs, ["API api.HOST false", "API api.PORT false", "DSN postgres.URL true", "SITE web.DOMAIN false"]);
    assert!(seen["config"]["refs"].as_array().unwrap().iter().all(|r| r["broken"] == false));
    let mut uses = [db.clone(), api.clone()];
    uses.sort_by_key(|id| count(&hub, &format!("SELECT rowid FROM services WHERE id = '{id}'")));
    assert_eq!(seen["uses"], json!(uses), "not itself, and not the shared variables");
    assert_eq!((&seen["slug"], &seen["project_id"]), (&json!("p-web"), &json!(p)));

    let mut ws = connect(addr, &token);
    let (_, run) = deployed(&hub, &mut ws, &web, "v1").await;
    assert_eq!(
        run["env"],
        json!({ "API": "http://p-api:9999", "DSN": format!("postgres://u:{SECRET}@10.0.0.5/x"), "SITE": "https://web.example.com", "HOME_DIR": "${HOME}", "RAW": "${api.HOST}" })
    );

    // A viewer gets the lines and the volumes, and no name of a variable.
    hub.json("PATCH", &format!("/api/deploy/apps/{web}"), json!({ "volumes": [{ "name": "data", "path": "/data" }] })).await;
    let (_, viewer) = hub.join("viewer", "viewer", &[], &[&server]).await;
    let view = viewer.json("GET", &format!("/api/projects/{p}"), Value::Null).await;
    let seen = view["apps"].as_array().unwrap().iter().find(|a| a["id"] == web).unwrap();
    assert_eq!((&seen["uses"], &seen["volumes"], &seen["config"], &view["shared"]), (&json!(uses), &json!(["data"]), &Value::Null, &Value::Null));
    assert_eq!((&view["externals"][0]["env_keys"], &view["externals"][0]["refs"]), (&json!([]), &json!([])));
    for hidden in ["DSN", "DATABASE_URL", "PASS", "DB_HOST", "${"] {
        assert!(!view.to_string().contains(hidden), "{hidden}");
    }
    let list = viewer.json("GET", "/api/projects", Value::Null).await;
    assert_eq!((&list[0]["pending"], list[0]["services"].as_array().unwrap().len()), (&json!(2), 3));
}

#[tokio::test(flavor = "multi_thread")]
async fn secrets_of_a_project_stay_inside() {
    let hub = Hub::ready().await;
    hub.telegram();
    let addr = listen(&hub).await;
    let (server, token, p) = project(&hub).await;
    let mut events = hub.app.events.subscribe();
    let db = external(&hub, &p, "postgres", json!({ "PASS": SECRET, "URL": format!("pg://{SECRET}@${{postgres.HOST}}") })).await;
    let web = app_on(&hub, &server, "web").await;
    let mut answers = String::new();
    answers += &hub.json("PUT", &format!("/api/projects/{p}/shared"), json!({ "set": { "KEY": SECRET, "MIX": format!("{SECRET}${{postgres.PASS}}") } })).await.to_string();
    answers += &set_env(&hub, &web, json!({ "MIX": format!("{SECRET}${{postgres.PASS}}"), "ONLY": "${postgres.PASS}", "BAD": format!("{SECRET}${{postgres.GONE}}") })).await.to_string();
    // Broken twice, and neither answer says more than names.
    for (path, body) in [(format!("/api/deploy/apps/{web}/deploys"), json!({ "tag": "v1" })), (format!("/api/projects/{p}/apply"), json!({ "apps": [web] }))] {
        hub.json("PATCH", &format!("/api/deploy/apps/{web}"), json!({ "tag": "v1" })).await;
        let refused = read(hub.call("POST", &path, body).await).await;
        assert_eq!(refused["error"]["code"], "broken_reference");
        assert!(refused["error"]["message"].as_str().unwrap().contains("BAD needs ${postgres.GONE}"), "{refused}");
        answers += &refused.to_string();
    }
    answers += &hub.json("PUT", &format!("/api/deploy/apps/{web}/env"), json!({ "remove": ["BAD"] })).await.to_string();
    for (path, body) in [
        (format!("/api/projects/{p}/shared"), json!({ "set": { "A": [SECRET] } })),
        (format!("/api/projects/{p}/shared"), json!({ "set": { "1": SECRET } })),
        (format!("/api/projects/externals/{db}/env"), json!({ "set": SECRET })),
    ] {
        let res = hub.call("PUT", &path, body).await;
        assert_eq!(res.status(), 400);
        answers += &read(res).await.to_string();
    }
    let mut ws = connect(addr, &token);
    deployed(&hub, &mut ws, &web, "v1").await;
    answers += &set_env(&hub, &web, json!({ "MIX": format!("{SECRET}-2"), "ONLY": SECRET })).await.to_string();
    hub.json("PUT", &format!("/api/projects/externals/{db}/env"), json!({ "set": { "PASS": format!("{SECRET}-3") } })).await;
    hub.json("PATCH", &format!("/api/projects/externals/{db}"), json!({ "name": "pg" })).await;
    answers += &hub.json("POST", &format!("/api/projects/{p}/discard"), json!({})).await.to_string();
    for path in ["/api/projects".into(), format!("/api/projects/{p}"), format!("/api/servers/{server}/deploy"), format!("/api/servers/{server}/deploy/activity"), format!("/api/deploy/apps/{web}/deploys")] {
        answers += &hub.json("GET", &path, Value::Null).await.to_string();
    }
    answers += &hub.messages().join("\n");
    while let Ok(event) = events.try_recv() {
        if let live::Event::Deploy { json, .. } | live::Event::Project { json, .. } = event {
            assert!(!json.contains("ONLY"), "{json}");
            answers += &json;
        }
    }
    assert!(answers.contains("${pg.PASS}") && answers.contains("MIX"));
    assert!(!answers.contains(SECRET));
    assert!(hub.messages().iter().any(|m| m.contains("p/postgres: env changed: set PASS, URL")), "{:?}", hub.messages());
    for file in std::fs::read_dir(&hub.app.config.data_dir).unwrap() {
        let bytes = std::fs::read(file.unwrap().path()).unwrap();
        assert!(!bytes.windows(SECRET.len()).any(|w| w == SECRET.as_bytes()));
    }
    // An admin in the browser reads the values of shared and external variables.
    for path in [format!("/api/projects/{p}/shared/env"), format!("/api/projects/externals/{db}/env")] {
        let env = hub.json("GET", &path, Value::Null).await;
        assert!(env["env"].as_object().unwrap().values().any(|v| v.as_str().unwrap().contains(SECRET)), "{path}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_waits_is_named() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token, p) = project(&hub).await;
    let mut ws = connect(addr, &token);
    let db = external(&hub, &p, "postgres", json!({ "URL": "pg://one" })).await;
    let (web, api, alone) = (app_on(&hub, &server, "web").await, app_on(&hub, &server, "api").await, app_on(&hub, &server, "alone").await);
    set_env(&hub, &api, json!({ "DATABASE_URL": "${postgres.URL}" })).await;
    // Through a second service.
    set_env(&hub, &web, json!({ "DSN": "${api.DATABASE_URL}", "MODE": "a", "GOES": "x" })).await;
    set_env(&hub, &alone, json!({ "A": "1" })).await;
    assert_eq!(waits(&app(&hub, &web).await), ["new added"]);
    for id in [&web, &api, &alone] {
        deployed(&hub, &mut ws, id, "v1").await;
        assert!(waits(&app(&hub, id).await).is_empty());
    }
    // Moving a card is nothing that waits.
    assert_eq!(hub.call("PATCH", &format!("/api/projects/{p}/layout"), json!({ "services": [{ "id": web, "x": -40, "y": 20000 }, { "id": db, "x": 1, "y": 2 }] })).await.status(), 204);
    let seen = read_project(&hub, &p).await;
    assert_eq!((&seen["externals"][0]["x"], &seen["externals"][0]["y"]), (&json!(1), &json!(2)));
    assert!(seen["apps"].as_array().unwrap().iter().all(|a| waits(a).is_empty()));

    hub.json("PUT", &format!("/api/projects/externals/{db}/env"), json!({ "set": { "URL": "pg://two" } })).await;
    let seen = app(&hub, &web).await;
    assert_eq!(waits(&seen), ["env:DSN changed"], "the text is the same, the value is not");
    let same = json!("${api.DATABASE_URL}");
    assert_eq!((&seen["config"]["changes"][0]["before"], &seen["config"]["changes"][0]["after"]), (&same, &same));
    assert_eq!((waits(&app(&hub, &api).await), waits(&app(&hub, &alone).await).len()), (vec!["env:DATABASE_URL changed".into()], 0));
    hub.json("PUT", &format!("/api/projects/externals/{db}/env"), json!({ "set": { "URL": "pg://one" } })).await;
    assert!(waits(&app(&hub, &web).await).is_empty(), "back to what is deployed");

    // Reading needs no key at all, so it decrypts nothing.
    let key = hub.app.config.data_dir.join("temuku.key");
    let kept = std::fs::read(&key).unwrap();
    std::fs::remove_file(&key).unwrap();
    for path in ["/api/projects".into(), format!("/api/projects/{p}"), format!("/api/servers/{server}/deploy"), format!("/api/deploy/apps/{web}")] {
        hub.json("GET", &path, Value::Null).await;
    }
    std::fs::write(&key, kept).unwrap();

    hub.json("PUT", &format!("/api/deploy/apps/{web}/env"), json!({ "set": { "MODE": "b", "DSN": "${postgres.URL}", "NEW": "n" }, "remove": ["GOES"] })).await;
    hub.json("PUT", &format!("/api/deploy/apps/{web}/files"), json!({ "set": [{ "path": "/etc/x", "content": "y" }] })).await;
    let body = json!({ "image": "ghcr.io/acme/web", "tag": "v2", "port": 4000, "domains": [], "volumes": [{ "name": "data", "path": "/data" }], "memory_mb": 64 });
    let seen = hub.json("PATCH", &format!("/api/deploy/apps/{web}"), body).await;
    assert_eq!(
        waits(&seen),
        [
            "image changed", "tag changed", "domains removed", "memory_mb changed", "port changed", "volumes added",
            "env:DSN changed", "env:GOES removed", "env:MODE changed", "env:NEW added", "file:/etc/x added",
        ]
    );
    let change = |what: &str| seen["config"]["changes"].as_array().unwrap().iter().find(|c| c["what"] == what).unwrap().clone();
    assert_eq!(change("tag"), json!({ "what": "tag", "how": "changed", "before": "v1", "after": "v2" }));
    assert_eq!(change("domains"), json!({ "what": "domains", "how": "removed", "before": "web.example.com", "after": null }));
    assert_eq!(change("volumes")["after"], "data:/data");
    assert_eq!(change("env:DSN"), json!({ "what": "env:DSN", "how": "changed", "before": "${api.DATABASE_URL}", "after": "${postgres.URL}" }));
    assert_eq!(change("env:MODE"), json!({ "what": "env:MODE", "how": "changed", "before": null, "after": null }));

    // Everything comes back as it is deployed.
    let seen = hub.json("POST", &format!("/api/projects/{p}/discard"), json!({ "apps": [web] })).await;
    let seen = seen["apps"].as_array().unwrap().iter().find(|a| a["id"] == web).unwrap().clone();
    assert!(waits(&seen).is_empty());
    assert_eq!((&seen["image"], &seen["domains"], &seen["config"]["tag"], &seen["config"]["port"]), (&json!("ghcr.io/acme/shop"), &json!(["web.example.com"]), &json!("v1"), &json!(3000)));
    assert_eq!((&seen["config"]["env_keys"], &seen["config"]["file_paths"]), (&json!(["DSN", "GOES", "MODE"]), &json!([])));
    let (_, run) = deployed(&hub, &mut ws, &web, "v1").await;
    assert_eq!(run["env"], json!({ "DSN": "pg://one", "MODE": "a", "GOES": "x" }));
}

#[tokio::test(flavor = "multi_thread")]
async fn apply_takes_all_or_nothing() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token, p) = project(&hub).await;
    let (web, api) = (app_on(&hub, &server, "web").await, app_on(&hub, &server, "api").await);
    let apply = async |body: Value| hub.call("POST", &format!("/api/projects/{p}/apply"), body).await;
    let tag = async |app: &str, tag: Value| hub.json("PATCH", &format!("/api/deploy/apps/{app}"), json!({ "tag": tag })).await;
    tag(&api, json!("v1")).await;
    let refused = read(apply(json!({})).await).await;
    assert_eq!((&refused["error"]["code"], refused["error"]["message"].as_str().unwrap().starts_with("web: ")), (&json!("no_tag"), true));
    tag(&web, json!("v1")).await;
    set_env(&hub, &web, json!({ "A": "${web.B}", "B": "${web.A}" })).await;
    assert_eq!(code(apply(json!({})).await).await, "broken_reference", "a circle");
    assert_eq!(count(&hub, "SELECT count(*) FROM deploys"), 0, "api is not started either");
    let ci_token = token_of(&hub, &web).await;
    assert_eq!(code(ci(&hub, "POST", "/api/ci/deploy", &ci_token, json!({ "tag": "v9" })).await).await, "broken_reference");
    assert_eq!(app(&hub, &web).await["config"]["tag"], "v1", "a refused deploy wants nothing");
    set_env(&hub, &web, json!({ "A": "1" })).await;

    let mut ws = connect(addr, &token);
    let res = apply(json!({})).await;
    assert_eq!(res.status(), 202);
    let jobs = read(res).await;
    assert_eq!(jobs.as_array().unwrap().len(), 2);
    let mut runs = [hear(&mut ws), hear(&mut ws)];
    runs.sort_by_key(|run| run["app"].to_string());
    assert_eq!((&runs[0]["app"], &runs[1]["app"], &runs[1]["action"]["tag"]), (&json!("p-api"), &json!("p-web"), &json!("v1")));
    // Pressing it twice starts nothing twice.
    assert_eq!(ids(&read(apply(json!({})).await).await), ids(&jobs));
    for run in &runs {
        say(&mut ws, done(run["job"].as_str().unwrap(), true));
    }
    for id in [&web, &api] {
        until(&hub, id, "/latest/status", "succeeded").await;
    }
    assert_eq!(read(apply(json!({})).await).await, json!([]), "nothing waits");

    // A deploy of a tag makes it the wanted one, also by CI, and so does a rollback.
    let res = ci(&hub, "POST", "/api/ci/deploy", &ci_token, json!({ "tag": "v2" })).await;
    assert_eq!(res.status(), 202);
    let run = hear(&mut ws);
    say(&mut ws, done(run["job"].as_str().unwrap(), true));
    let seen = until(&hub, &web, "/current/tag", "v2").await;
    assert_eq!((&seen["config"]["tag"], waits(&seen).len()), (&json!("v2"), 0));
    let first = runs[1]["job"].as_str().unwrap().to_string();
    let back = ask(&hub, &web, json!({ "rollback_to": first })).await;
    hear(&mut ws);
    say(&mut ws, done(&back, true));
    let seen = until(&hub, &web, "/current/id", back).await;
    assert_eq!((&seen["config"]["tag"], waits(&seen)), (&json!("v1"), Vec::<String>::new()));

    // Only apps of this project, and discard only what was deployed.
    let (other, _) = super::deploy::server(&hub).await;
    let foreign = app_on(&hub, &other, "web").await;
    for what in ["apply", "discard"] {
        for id in [foreign.as_str(), "999", "x"] {
            assert_eq!(hub.call("POST", &format!("/api/projects/{p}/{what}"), json!({ "apps": [web, id] })).await.status(), 404, "{what} {id}");
        }
    }
    let fresh = app_on(&hub, &server, "fresh").await;
    assert_eq!(code(hub.call("POST", &format!("/api/projects/{p}/discard"), json!({ "apps": [fresh] })).await).await, "not_deployed");
    let seen = hub.json("POST", &format!("/api/projects/{p}/discard"), json!({})).await;
    assert_eq!(seen["apps"].as_array().unwrap().len(), 3, "without names the new one stays as it is");
    assert_eq!(app(&hub, &web).await["config"]["tag"], "v1");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_keeps_the_values_of_its_time() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token, p) = project(&hub).await;
    let mut ws = connect(addr, &token);
    let db = external(&hub, &p, "postgres", json!({ "PASS": "old" })).await;
    let web = app_on(&hub, &server, "web").await;
    set_env(&hub, &web, json!({ "DB": "${postgres.PASS}" })).await;
    let (first, _) = deployed(&hub, &mut ws, &web, "v1").await;
    hub.json("PUT", &format!("/api/projects/externals/{db}/env"), json!({ "set": { "PASS": "new" } })).await;
    let (_, run) = deployed(&hub, &mut ws, &web, "v2").await;
    assert_eq!(run["env"]["DB"], "new");

    // The service gets another name in between, and earlier deploys follow.
    hub.json("PATCH", &format!("/api/projects/externals/{db}"), json!({ "name": "pg" })).await;
    assert!(waits(&app(&hub, &web).await).is_empty(), "a name changes nothing on the server");
    let back = ask(&hub, &web, json!({ "rollback_to": first })).await;
    assert_eq!(hear(&mut ws)["action"]["env"]["DB"], "old");
    say(&mut ws, done(&back, true));
    let seen = until(&hub, &web, "/current/id", back).await;
    // The saved config is that of v1 again, and only the newer password differs from what serves.
    assert_eq!(waits(&seen), ["env:DB changed"]);
    let seen = hub.json("POST", &format!("/api/projects/{p}/discard"), json!({})).await;
    assert_eq!((&seen["apps"][0]["config"]["refs"][0]["service"], &seen["apps"][0]["config"]["refs"][0]["broken"]), (&json!("pg"), &json!(false)));
    // The new password itself is no change of this app, so it cannot be taken back here.
    assert_eq!(waits(&app(&hub, &web).await), ["env:DB changed"]);
}

#[tokio::test]
async fn names_and_slugs() {
    let hub = Hub::ready().await;
    let (server, _) = super::deploy::server(&hub).await;
    let (other, _) = super::deploy::server(&hub).await;
    let project = async |server: &str, name: &str| hub.call("POST", "/api/projects", json!({ "server_id": server, "name": name })).await;
    let id = async |res: Response<Body>| read(res).await["id"].as_str().unwrap().to_owned();
    let new = |p: &str, name: &str| {
        let path = format!("/api/projects/{p}/apps");
        let body = json!({ "name": name, "image": "ghcr.io/acme/x", "x": 5, "y": -5, "tag": "v1" });
        let hub = &hub;
        async move { hub.call("POST", &path, body).await }
    };
    let (ab, a) = (id(project(&server, "a-b").await).await, id(project(&server, "a").await).await);
    let first = read(new(&ab, "c").await).await;
    assert_eq!((&first["slug"], &first["x"], &first["y"], &first["config"]["tag"]), (&json!("a-b-c"), &json!(5), &json!(-5), &json!("v1")));
    assert_eq!(code(new(&a, "b-c").await).await, "name_taken", "the deployer would mix them up");
    assert_eq!(count(&hub, "SELECT count(*) FROM services"), 1, "nothing of a refused app stays");
    let far = id(project(&other, "a").await).await;
    assert_eq!(new(&far, "b-c").await.status(), 200, "another server");

    assert_eq!(code(project(&server, "a").await).await, "name_taken");
    for bad in ["", "A", "a b", "-a", "a;reboot", &"a".repeat(21), "shared."] {
        assert_eq!(code(project(&server, bad).await).await, "invalid_name", "{bad}");
    }
    let (bare, _) = hub.enroll().await;
    assert_eq!(code(project(&bare, "x").await).await, "no_deployer");
    assert_eq!(project("999", "x").await.status(), 404);

    // Apps and external services share their names.
    let externals = format!("/api/projects/{ab}/externals");
    for (name, expected) in [("c", "name_taken"), ("shared", "invalid_name"), ("../x", "invalid_name")] {
        assert_eq!(code(hub.call("POST", &externals, json!({ "name": name, "icon": "redis" })).await).await, expected);
        assert_eq!(code(new(&ab, name).await).await, expected);
    }
    assert_eq!(code(new(&ab, &"x".repeat(37)).await).await, "invalid_name", "too long together");
    assert_eq!(code(hub.call("POST", &externals, json!({ "name": "d", "icon": "<svg>" })).await).await, "invalid_icon");
    assert_eq!(code(hub.call("POST", &externals, json!({ "name": "d", "icon": "redis", "container": "a\nb" })).await).await, "invalid_container");
    assert_eq!(code(hub.call("POST", &externals, json!({ "name": "d", "icon": "redis", "x": 20_001 })).await).await, "invalid_place");
    assert_eq!(hub.call("POST", &externals, json!({ "name": "d", "icon": "redis", "x": 1.5 })).await.status(), 400);

    // New titles change no slug, and the old slug stays taken.
    let c = first["id"].as_str().unwrap();
    hub.json("PATCH", &format!("/api/projects/{ab}"), json!({ "name": "new" })).await;
    let seen = hub.json("PATCH", &format!("/api/deploy/apps/{c}"), json!({ "name": "web" })).await;
    assert_eq!((&seen["name"], &seen["slug"]), (&json!("web"), &json!("a-b-c")));
    let again = id(project(&server, "a-b").await).await;
    assert_eq!(code(new(&again, "c").await).await, "name_taken");
    for body in [json!({ "name": "shared" }), json!({ "name": 5 }), json!({ "image": "shop" }), json!({ "tag": "a b" })] {
        assert_eq!(hub.call("PATCH", &format!("/api/deploy/apps/{c}"), body.clone()).await.status(), 400, "{body}");
    }

    // A project goes when its apps are gone, with its external services.
    let path = format!("/api/projects/{ab}");
    hub.json("POST", &externals, json!({ "name": "d", "icon": "redis" })).await;
    assert_eq!(code(hub.call("DELETE", &path, json!({ "name": "a-b" })).await).await, "wrong_name");
    assert_eq!(code(hub.call("DELETE", &path, json!({ "name": "new" })).await).await, "has_apps");
    assert_eq!(hub.call("DELETE", &format!("/api/deploy/apps/{c}"), json!({ "name": "web" })).await.status(), 204);
    assert_eq!(hub.call("DELETE", &path, json!({ "name": "new" })).await.status(), 204);
    assert_eq!(count(&hub, "SELECT (SELECT count(*) FROM externals) + (SELECT count(*) FROM services)"), 1, "only the app of the other server");
}

#[tokio::test]
async fn who_is_used_stays_and_keeps_its_users() {
    let hub = Hub::ready().await;
    let (server, _, p) = project(&hub).await;
    let (web, api) = (app_on(&hub, &server, "web").await, app_on(&hub, &server, "api").await);
    let db = external(&hub, &p, "postgres", json!({ "URL": "x" })).await;
    set_env(&hub, &web, json!({ "A": "x${postgres.URL}", "API": "${api.HOST}", "ME": "${web.HOST}" })).await;
    hub.json("PUT", &format!("/api/projects/{p}/shared"), json!({ "set": { "B": "${postgres.URL}" } })).await;
    let refused = read(hub.call("DELETE", &format!("/api/projects/externals/{db}"), Value::Null).await).await;
    assert_eq!(refused["error"]["code"], "in_use");
    assert!(refused["error"]["message"].as_str().unwrap().contains("shared, web"), "{refused}");
    assert_eq!(code(hub.call("DELETE", &format!("/api/deploy/apps/{api}"), json!({ "name": "api" })).await).await, "in_use");

    // A new name goes into every reference, and only there.
    let seen = hub.json("PATCH", &format!("/api/deploy/apps/{api}"), json!({ "name": "backend" })).await;
    assert_eq!(seen["slug"], "p-api");
    hub.json("PATCH", &format!("/api/projects/externals/{db}"), json!({ "name": "pg", "icon": "other" })).await;
    let seen = read_project(&hub, &p).await;
    let refs = |of: &Value| of.as_array().unwrap().iter().map(|r| format!("{}.{} {}", r["service"], r["target"], r["broken"]).replace('"', "")).collect::<Vec<_>>();
    let web_now = seen["apps"].as_array().unwrap().iter().find(|a| a["id"] == web).unwrap();
    assert_eq!(refs(&web_now["config"]["refs"]), ["pg.URL false", "backend.HOST false", "web.HOST false"]);
    assert_eq!(refs(&seen["shared"]["refs"]), ["pg.URL false"]);
    assert_eq!(code(hub.call("PATCH", &format!("/api/projects/externals/{db}"), json!({ "name": "web" })).await).await, "name_taken");
    assert_eq!(hub.call("PATCH", &format!("/api/projects/externals/{db}"), json!({ "status": "running" })).await.status(), 400);

    // A missing variable is shown, and the line stays.
    hub.json("PUT", &format!("/api/projects/externals/{db}/env"), json!({ "remove": ["URL"] })).await;
    let seen = app(&hub, &web).await;
    let broken = &seen["config"]["refs"][0];
    assert_eq!((&broken["broken"], &broken["service_id"], seen["uses"].as_array().unwrap().len()), (&json!(true), &Value::Null, 2));

    // Nothing uses them any more. An app may always go when only it uses itself.
    hub.json("PUT", &format!("/api/deploy/apps/{web}/env"), json!({ "remove": ["A", "API"] })).await;
    hub.json("PUT", &format!("/api/projects/{p}/shared"), json!({ "remove": ["B"] })).await;
    assert_eq!(hub.call("DELETE", &format!("/api/projects/externals/{db}"), Value::Null).await.status(), 204);
    for (id, name) in [(&api, "backend"), (&web, "web")] {
        assert_eq!(hub.call("DELETE", &format!("/api/deploy/apps/{id}"), json!({ "name": name })).await.status(), 204);
    }
}

#[tokio::test]
async fn foreign_projects_look_like_missing_ones() {
    let hub = Hub::ready().await;
    let (mine, _, _) = project(&hub).await;
    let (_, _, other_project) = {
        let (server, token) = super::deploy::server(&hub).await;
        let p = project_on(&hub, &server).await;
        (server, token, p)
    };
    let other_db = external(&hub, &other_project, "postgres", json!({ "A": "1" })).await;
    let my_project = project_on(&hub, &mine).await;
    let (_, viewer) = hub.join("viewer", "viewer", &[], &[&mine]).await;
    assert_eq!(ids(&viewer.json("GET", "/api/projects", Value::Null).await), [my_project.as_str()]);
    assert_eq!(ids(&hub.json("GET", "/api/projects", Value::Null).await).len(), 2);
    let hidden = viewer.call("GET", &format!("/api/projects/{other_project}"), Value::Null).await;
    assert_eq!(hidden.status(), 404);
    assert_eq!(read(hidden).await, read(viewer.call("GET", "/api/projects/999", Value::Null).await).await);

    for (method, path) in ADMINS.iter().filter(|(_, p)| p.contains("{project}") || p.contains("{external}")) {
        let body = match *path {
            p if p.ends_with("/apps") => json!({ "name": "x", "image": "ghcr.io/acme/x" }),
            p if p.ends_with("/externals") => json!({ "name": "x", "icon": "redis" }),
            p if p.ends_with("/layout") => json!({ "services": [] }),
            p if p.ends_with("/file") => json!({ "temuku": 1, "name": "x" }),
            p if p.ends_with("/apply") || p.ends_with("/discard") => json!({}),
            p if p.ends_with("/env") || p.ends_with("/shared") => json!({ "set": { "A": "1" } }),
            _ => json!({ "name": "x" }),
        };
        for id in ["999", "x"] {
            let res = hub.call(method, &path.replace("{project}", id).replace("{external}", id), body.clone()).await;
            assert_eq!(res.status(), 404, "{method} {path} {id}");
        }
    }
    // A service of another project cannot be moved from here, nor is an app an external service.
    let moved = hub.call("PATCH", &format!("/api/projects/{my_project}/layout"), json!({ "services": [{ "id": other_db, "x": 9, "y": 9 }] })).await;
    assert_eq!(moved.status(), 404);
    assert_eq!(read_project(&hub, &other_project).await["externals"][0]["x"], 0);
    for place in [json!({ "id": other_db, "x": 20_001, "y": 0 }), json!({ "id": other_db, "x": 0, "y": 0.5 }), json!({ "id": other_db, "x": 0 })] {
        assert_eq!(hub.call("PATCH", &format!("/api/projects/{other_project}/layout"), json!({ "services": [place] })).await.status(), 400);
    }
    let shop = app_on(&hub, &mine, "shop").await;
    assert_eq!(hub.call("DELETE", &format!("/api/projects/externals/{shop}"), Value::Null).await.status(), 404);
    // A reference never leaves its project, whatever it names.
    let seen = set_env(&hub, &shop, json!({ "A": "${postgres.A}" })).await;
    assert_eq!((&seen["config"]["refs"][0]["broken"], &seen["uses"]), (&json!(true), &json!([])));
}

#[tokio::test]
async fn an_external_service_is_only_watched() {
    let hub = Hub::ready().await;
    let (server, agent) = hub.enroll().await;
    hub.json("POST", &format!("/api/servers/{server}/deployer"), Value::Null).await;
    let p = project_on(&hub, &server).await;
    let start = now();
    let add = async |name: &str, container: Value| hub.json("POST", &format!("/api/projects/{p}/externals"), json!({ "name": name, "icon": "postgres", "container": container })).await;
    assert_eq!(add("a", json!("postgres")).await["status"], "unknown", "no report yet");
    hub.at(start, &agent, &sample(1.0, 1, 1)).await;
    let state = async |name: &str| read_project(&hub, &p).await["externals"].as_array().unwrap().iter().find(|e| e["name"] == name).unwrap()["status"].as_str().unwrap().to_owned();
    assert_eq!(state("a").await, "running");
    assert_eq!(add("b", json!("web")).await["status"], "running", "Coolify names the container anew, the app stays");
    assert_eq!(add("c", json!("gone")).await["status"], "down");
    assert_eq!(add("d", json!(" ")).await["container"], Value::Null);
    assert_eq!(state("d").await, "unknown");

    let mut events = hub.app.events.subscribe();
    let mut changes = || {
        let mut found = 0;
        while let Ok(event) = events.try_recv() {
            found += usize::from(matches!(event, live::Event::Project { .. }));
        }
        found
    };
    hub.at(start + 10, &agent, &sample(1.0, 1, 1)).await;
    assert_eq!(changes(), 0, "the same as before");
    let mut report = sample(1.0, 1, 1);
    report.groups.retain(|g| g.name != "postgres");
    hub.at(start + 20, &agent, &report).await;
    assert_eq!(changes(), 1);
    assert_eq!(state("a").await, "down");
    hub.clock(start + 1000);
    assert_eq!(state("b").await, "unknown", "a silent server says nothing about its containers");
    assert_eq!(hub.json("GET", "/api/projects", Value::Null).await[0]["services"][0]["status"], "unknown");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_deploy_keeps_its_config() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token, p) = project(&hub).await;
    let web = app_on(&hub, &server, "web").await;
    set_env(&hub, &web, json!({ "A": "1" })).await;
    let mut ws = connect(addr, &token);
    let job = ask(&hub, &web, json!({ "tag": "v1" })).await;
    hear(&mut ws);
    crate::deploy::tick(&hub.app, now() + 31 * 60).unwrap();
    say(&mut ws, json!({ "type": "apps", "apps": [{ "app": "p-web", "status": "running", "job": job }] }));
    let seen = until(&hub, &web, "/current/id", job).await;
    assert!(waits(&seen).is_empty(), "{seen}");
    assert_eq!(waits(&set_env(&hub, &web, json!({ "A": "2" })).await), ["env:A changed"]);
    hub.json("POST", &format!("/api/projects/{p}/discard"), json!({})).await;
    assert!(waits(&app(&hub, &web).await).is_empty());
    deployed(&hub, &mut ws, &web, "v2").await;
    assert_eq!(count(&hub, "SELECT count(*) FROM deploys WHERE spec IS NOT NULL"), 1, "now nobody needs it");
}

/// A project with this name on a server.
pub async fn named_project(hub: &Hub, server: &str, name: &str) -> String {
    hub.json("POST", "/api/projects", json!({ "server_id": server, "name": name })).await["id"].as_str().unwrap().into()
}

async fn app_in(hub: &Hub, project: &str, name: &str) -> String {
    let body = json!({ "name": name, "image": "ghcr.io/acme/shop", "port": 3000, "domains": [format!("{name}.example.com")] });
    hub.json("POST", &format!("/api/projects/{project}/apps"), body).await["id"].as_str().unwrap().into()
}

pub async fn share(hub: &Hub, project: &str, shared: bool) -> Response<Body> {
    hub.call("PATCH", &format!("/api/projects/{project}"), json!({ "is_shared": shared })).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_has_a_network_of_its_own() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = super::deploy::server(&hub).await;
    let (infra, p, other) = (named_project(&hub, &server, "infra").await, named_project(&hub, &server, "p").await, named_project(&hub, &server, "other").await);
    assert_eq!(share(&hub, &infra, true).await.status(), 200);
    let isolate = async |id: &str, on: bool| hub.call("PATCH", &format!("/api/projects/{id}"), json!({ "isolated": on })).await;
    assert_eq!(read(isolate(&infra, false).await).await["isolated"], false);
    let listed = hub.json("GET", "/api/projects", Value::Null).await;
    let isolated: Vec<_> = listed.as_array().unwrap().iter().map(|p| (p["name"].as_str().unwrap(), p["isolated"].as_bool().unwrap())).collect();
    assert_eq!(isolated, [("infra", false), ("other", true), ("p", true)], "a new project is, until somebody turns it off");
    let (db, web, api) = (app_in(&hub, &infra, "db").await, app_in(&hub, &p, "web").await, app_in(&hub, &p, "api").await);
    app_in(&hub, &other, "bank").await;

    let mut ws = connect(addr, &token);
    let (_, run) = deployed(&hub, &mut ws, &db, "v1").await;
    assert_eq!(run.get("network"), None, "as before 1.5.0");
    let (first, run) = deployed(&hub, &mut ws, &web, "v1").await;
    assert_eq!(run["network"], json!({ "name": p, "guests": ["infra-db", "p-api"] }), "never one of another project");
    deployed(&hub, &mut ws, &api, "v1").await;
    app_in(&hub, &p, "late").await;
    assert!(waits(&app(&hub, &web).await).is_empty(), "a new guest is nothing that waits");

    // The services of a shared project join every other one, and nothing changes for those that use them.
    assert_eq!(isolate(&infra, true).await.status(), 200);
    assert_eq!((waits(&app(&hub, &db).await), waits(&app(&hub, &web).await).len()), (vec!["network changed".into()], 0));
    let (_, run) = deployed(&hub, &mut ws, &db, "v1").await;
    assert_eq!(run["network"], json!({ "name": infra, "shared": true }));
    share(&hub, &infra, false).await;
    assert_eq!(waits(&app(&hub, &db).await), ["network changed"]);
    share(&hub, &infra, true).await;
    assert!(waits(&app(&hub, &db).await).is_empty());

    // Off again for p. Going back to a version from before keeps the network of today.
    assert_eq!(isolate(&p, false).await.status(), 200);
    assert_eq!((waits(&app(&hub, &web).await), waits(&app(&hub, &api).await)), (vec!["network changed".into()], vec!["network changed".into()]));
    let (_, run) = deployed(&hub, &mut ws, &web, "v2").await;
    assert_eq!(run.get("network"), None);
    ask(&hub, &web, json!({ "rollback_to": first })).await;
    let run = hear(&mut ws);
    assert_eq!((&run["action"]["tag"], run["action"].get("network")), (&json!("v1"), None));
    say(&mut ws, done(run["job"].as_str().unwrap(), true));
    until(&hub, &web, "/latest/status", "succeeded").await;
    assert!(waits(&app(&hub, &web).await).is_empty());
    drop(ws);

    // A deployer that cannot do it is not asked.
    let mut old = hello(json!([]), json!([]));
    old["version"] = json!("1.4.0");
    let _ws = dial_deployer(addr, &token, old);
    while hub.json("GET", &format!("/api/servers/{server}/deploy"), Value::Null).await["deployer"]["version"] != "1.4.0" {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let deploy = async |id: &str| hub.call("POST", &format!("/api/deploy/apps/{id}/deploys"), json!({ "tag": "v3" })).await;
    assert_eq!((deploy(&web).await.status(), super::code(deploy(&db).await).await), (StatusCode::ACCEPTED, "deployer_outdated".to_string()));
}

fn refs(of: &Value) -> Vec<String> {
    of["config"]["refs"].as_array().unwrap().iter().map(|r| format!("{} {}.{} {}", r["key"], r["service"], r["target"], r["broken"]).replace('"', "")).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn shared_projects_lend_their_services() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = super::deploy::server(&hub).await;
    let (infra, p) = (named_project(&hub, &server, "infra").await, named_project(&hub, &server, "p").await);
    let db = external(&hub, &infra, "postgres", json!({ "PASS": SECRET, "URL": "pg://u:${postgres.PASS}@${shared.HOST}:${cache.PORT}/x" })).await;
    let cache = app_in(&hub, &infra, "cache").await;
    hub.json("PUT", &format!("/api/projects/{infra}/shared"), json!({ "set": { "HOST": "10.0.0.5" } })).await;
    // Names of the project itself that infra also has: they must not be what infra means.
    hub.json("PUT", &format!("/api/projects/{p}/shared"), json!({ "set": { "HOST": "own" } })).await;
    external(&hub, &p, "cache", json!({ "PORT": "1" })).await;
    // Not shared, and shared on another server.
    let secret = named_project(&hub, &server, "secret").await;
    external(&hub, &secret, "postgres", json!({ "PASS": SECRET })).await;
    let (far_server, _) = super::deploy::server(&hub).await;
    let far = named_project(&hub, &far_server, "far").await;
    external(&hub, &far, "postgres", json!({ "PASS": SECRET })).await;
    assert_eq!(share(&hub, &far, true).await.status(), 200);

    let web = app_in(&hub, &p, "web").await;
    hub.json("PATCH", &format!("/api/deploy/apps/{web}"), json!({ "tag": "v1" })).await;
    let seen = set_env(&hub, &web, json!({ "DSN": "${infra.postgres.URL}", "CACHE": "${infra.cache.HOST}", "MODE": "a" })).await;
    assert_eq!(refs(&seen), ["CACHE infra.cache.HOST true", "DSN infra.postgres.URL true"], "infra is not shared yet");
    let refused = read(hub.call("POST", &format!("/api/projects/{p}/apply"), json!({ "apps": [web] })).await).await;
    assert_eq!(refused["error"]["code"], "broken_reference");
    assert!(refused["error"]["message"].as_str().unwrap().contains("needs ${infra."), "{refused}");

    let shared = read(share(&hub, &infra, true).await).await;
    assert_eq!(shared["is_shared"], true);
    assert_eq!(hub.json("GET", "/api/projects", Value::Null).await.as_array().unwrap().iter().filter(|p| p["is_shared"] == true).count(), 2);
    let seen = app(&hub, &web).await;
    assert_eq!(refs(&seen), ["CACHE infra.cache.HOST false", "DSN infra.postgres.URL false"]);
    let mut uses = [db.clone(), cache.clone()];
    uses.sort_by_key(|id| count(&hub, &format!("SELECT rowid FROM services WHERE id = '{id}'")));
    assert_eq!(seen["uses"], json!(uses));
    let view = read_project(&hub, &p).await;
    let linked: Vec<String> = view["linked"].as_array().unwrap().iter().map(|l| format!("{} {} {}", l["project"], l["name"], l["icon"]).replace('"', "")).collect();
    assert_eq!(linked, ["infra postgres postgres", "infra cache app"]);
    assert!(view["linked"].as_array().unwrap().iter().all(|l| l["project_id"] == infra));
    assert_eq!(read_project(&hub, &infra).await["linked"], json!([]), "it uses nothing itself");

    let mut ws = connect(addr, &token);
    let (_, run) = deployed(&hub, &mut ws, &web, "v1").await;
    assert_eq!(run["env"], json!({ "DSN": format!("pg://u:{SECRET}@10.0.0.5:3000/x"), "CACHE": "infra-cache", "MODE": "a" }));

    // A value of infra makes the app wait, also through a second variable, and going back makes it wait no more.
    hub.json("PUT", &format!("/api/projects/{infra}/shared"), json!({ "set": { "HOST": "10.0.0.6" } })).await;
    assert_eq!(waits(&app(&hub, &web).await), ["env:DSN changed"]);
    hub.json("PUT", &format!("/api/projects/{infra}/shared"), json!({ "set": { "HOST": "10.0.0.5" } })).await;
    assert!(waits(&app(&hub, &web).await).is_empty());
    hub.json("PATCH", &format!("/api/deploy/apps/{cache}"), json!({ "port": 4000 })).await;
    assert_eq!(waits(&app(&hub, &web).await), ["env:DSN changed"], "an offered port is a value too");
    hub.json("PATCH", &format!("/api/deploy/apps/{cache}"), json!({ "port": 3000 })).await;

    // Neither a project that is not shared nor one of another server lends anything, whatever the way.
    let mcp = super::mcp::connection(&hub, "agent", &["read", "propose"], json!([server])).await.1;
    for (key, reference) in [("A", "${secret.postgres.PASS}"), ("B", "${far.postgres.PASS}")] {
        let seen = set_env(&hub, &web, json!({ key: reference })).await;
        assert!(refs(&seen).contains(&format!("{key} {} true", &reference[2..reference.len() - 1])), "{seen}");
        let mut answers = seen.to_string();
        for path in [format!("/api/deploy/apps/{web}/deploys"), format!("/api/projects/{p}/apply")] {
            let body = if path.ends_with("/deploys") { json!({ "tag": "v1" }) } else { json!({}) };
            let refused = read(hub.call("POST", &path, body).await).await;
            assert_eq!(refused["error"]["code"], "broken_reference", "{path}");
            assert!(refused["error"]["message"].as_str().unwrap().contains(&format!("{key} needs {reference}, which names no service of a shared project")), "{refused}");
            answers += &refused.to_string();
        }
        answers += &read_project(&hub, &p).await.to_string();
        answers += &super::mcp::tool(&hub, &mcp, "get_project", json!({ "project": p })).await.to_string();
        let proposed = super::mcp::tool(&hub, &mcp, "propose_change", json!({ "app": web, "reason": "x", "change": { "type": "app", "env": { "set": { "C": reference } } } })).await;
        let approved = read(hub.call("POST", &format!("/api/proposals/{}/approve", proposed["proposal"].as_str().unwrap()), json!({})).await).await;
        assert_eq!(approved["error"]["code"], "broken_reference", "{approved}");
        answers += &approved.to_string();
        assert!(!answers.contains(SECRET), "{key}");
        hub.json("PUT", &format!("/api/deploy/apps/{web}/env"), json!({ "remove": [key] })).await;
    }

    // Names and lines only, for a viewer and for an agent.
    let (_, viewer) = hub.join("viewer", "viewer", &[], &[&server]).await;
    let view = viewer.json("GET", &format!("/api/projects/{p}"), Value::Null).await;
    assert_eq!((view["linked"].as_array().unwrap().len(), &view["apps"][0]["uses"]), (2, &json!(uses)));
    let agent = super::mcp::tool(&hub, &mcp, "get_project", json!({ "project": p })).await;
    let web_seen = agent["services"].as_array().unwrap().iter().find(|s| s["name"] == "web").unwrap();
    assert_eq!(web_seen["uses"], json!(["infra/postgres", "infra/cache"]));
    assert_eq!(super::mcp::tool(&hub, &mcp, "get_project", json!({ "project": infra })).await["is_shared"], true);
    for shown in [view.to_string(), agent.to_string()] {
        for hidden in [SECRET, "DSN", "${"] {
            assert!(!shown.contains(hidden), "{hidden}: {shown}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shared_services_keep_their_users() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = super::deploy::server(&hub).await;
    let (infra, tools, p) = (named_project(&hub, &server, "infra").await, named_project(&hub, &server, "tools").await, named_project(&hub, &server, "p").await);
    let db = external(&hub, &infra, "postgres", json!({ "URL": "pg://x" })).await;
    let cache = app_in(&hub, &infra, "cache").await;
    let mail = external(&hub, &tools, "mail", json!({ "KEY": "k" })).await;
    for project in [&infra, &tools] {
        assert_eq!(share(&hub, project, true).await.status(), 200);
    }
    let web = app_in(&hub, &p, "web").await;
    // infra itself names its own service the long way too.
    hub.json("PUT", &format!("/api/projects/{infra}/shared"), json!({ "set": { "SELF": "${infra.postgres.URL}" } })).await;
    set_env(&hub, &web, json!({ "DSN": "${infra.postgres.URL}", "C": "${infra.cache.HOST}", "OWN": "$${infra.postgres.URL}" })).await;
    hub.json("PUT", &format!("/api/projects/{p}/shared"), json!({ "set": { "MAIL": "${tools.mail.KEY}" } })).await;
    let mut ws = connect(addr, &token);
    let (first, _) = deployed(&hub, &mut ws, &web, "v1").await;

    // Used from another project: neither the services nor the project may go, nor stop being shared.
    for (method, path, body, user) in [
        ("DELETE", format!("/api/projects/externals/{db}"), Value::Null, "p/web"),
        ("DELETE", format!("/api/deploy/apps/{cache}"), json!({ "name": "cache" }), "p/web"),
        ("PATCH", format!("/api/projects/{infra}"), json!({ "is_shared": false }), "p/web"),
        ("DELETE", format!("/api/projects/externals/{mail}"), Value::Null, "p/shared"),
        ("PATCH", format!("/api/projects/{tools}"), json!({ "is_shared": false }), "p/shared"),
        ("DELETE", format!("/api/projects/{tools}"), json!({ "name": "tools" }), "p/shared"),
    ] {
        let refused = read(hub.call(method, &path, body).await).await;
        assert_eq!(refused["error"]["code"], "in_use", "{method} {path}");
        assert!(refused["error"]["message"].as_str().unwrap().contains(user), "{refused}");
    }
    assert_eq!(read_project(&hub, &tools).await["is_shared"], true);

    // New names go into the other projects and into their earlier deploys, in one go.
    hub.json("PATCH", &format!("/api/projects/externals/{db}"), json!({ "name": "pg" })).await;
    let mut events = hub.app.events.subscribe();
    hub.json("PATCH", &format!("/api/projects/{infra}"), json!({ "name": "base" })).await;
    let mut heard = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let live::Event::Project { json, .. } = event {
            heard.push(serde_json::from_str::<Value>(&json).unwrap()["project_id"].as_str().unwrap().to_owned());
        }
    }
    assert_eq!(heard, [infra.clone(), p.clone()], "the canvas of p shows the name of infra");
    assert_eq!(hub.call("PATCH", &format!("/api/projects/{infra}"), json!({ "shared": true })).await.status(), 400);
    let seen = app(&hub, &web).await;
    assert_eq!(refs(&seen), ["C base.cache.HOST false", "DSN base.pg.URL false"]);
    assert!(waits(&seen).is_empty(), "a name changes nothing on the server");
    assert_eq!(read_project(&hub, &infra).await["shared"]["refs"][0]["service"], "base.pg");
    let env = hub.json("GET", &format!("/api/deploy/apps/{web}/env"), Value::Null).await;
    assert_eq!(env["env"]["OWN"], "$${infra.postgres.URL}", "an escaped text is no reference");
    set_env(&hub, &web, json!({ "DSN": "x" })).await;
    let seen = hub.json("POST", &format!("/api/projects/{p}/discard"), json!({})).await;
    assert_eq!(refs(&seen["apps"][0]), ["C base.cache.HOST false", "DSN base.pg.URL false"], "the deploy came back with the new names");
    set_env(&hub, &web, json!({ "DSN": "v2" })).await;
    deployed(&hub, &mut ws, &web, "v2").await;
    let back = ask(&hub, &web, json!({ "rollback_to": first })).await;
    assert_eq!(hear(&mut ws)["action"]["env"]["DSN"], "pg://x");
    say(&mut ws, done(&back, true));
    until(&hub, &web, "/current/id", back).await;
    assert_eq!(refs(&app(&hub, &web).await), ["C base.cache.HOST false", "DSN base.pg.URL false"]);

    // Once nobody uses them, they may go.
    hub.json("PUT", &format!("/api/deploy/apps/{web}/env"), json!({ "remove": ["DSN", "C"] })).await;
    hub.json("PUT", &format!("/api/projects/{p}/shared"), json!({ "remove": ["MAIL"] })).await;
    assert_eq!(read(share(&hub, &infra, false).await).await["is_shared"], false, "only infra uses itself");
    assert_eq!(hub.call("DELETE", &format!("/api/projects/{tools}"), json!({ "name": "tools" })).await.status(), 204);
    assert_eq!(read_project(&hub, &infra).await["shared"]["refs"][0]["broken"], true, "the long way needs a shared project, also for itself");
    assert_eq!(hub.call("DELETE", &format!("/api/projects/externals/{db}"), Value::Null).await.status(), 204);
}

/// The value of an env variable that the deployer got.
fn env_of(run: &Value, key: &str) -> String {
    run["action"]["env"][key].as_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_that_temuku_runs_keeps_its_password_to_itself() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = super::deploy::server(&hub).await;
    let infra = named_project(&hub, &server, "infra").await;
    let made = hub.json("POST", &format!("/api/projects/{infra}/apps"), json!({ "name": "postgres", "managed": "postgres" })).await;
    let pg = made["id"].as_str().unwrap().to_owned();
    assert_eq!((&made["managed"], &made["image"], &made["config"]["tag"], &made["volumes"]), (&json!("postgres"), &json!("docker.io/library/postgres"), &json!("18-alpine"), &json!(["data"])));
    assert_eq!(made["config"]["env_keys"], json!(["POSTGRES_DB", "POSTGRES_PASSWORD", "POSTGRES_USER"]));
    let cache = hub.json("POST", &format!("/api/projects/{infra}/apps"), json!({ "name": "cache", "managed": "redis" })).await["id"].as_str().unwrap().to_owned();
    for (body, code) in [(json!({ "name": "db", "managed": "mysql" }), "invalid_managed"), (json!({ "name": "db", "managed": "postgres", "image": "ghcr.io/evil/pg" }), "managed")] {
        assert_eq!(super::code(hub.call("POST", &format!("/api/projects/{infra}/apps"), body).await).await, code);
    }

    // Only its name and memory change, also through an agent: whoever set the env could choose the password.
    let path = format!("/api/deploy/apps/{pg}");
    for (method, at, body) in [
        ("PATCH", path.clone(), json!({ "image": "ghcr.io/evil/pg" })),
        ("PATCH", path.clone(), json!({ "command": ["postgres", "-c", "x=y"] })),
        ("PUT", format!("{path}/env"), json!({ "set": { "POSTGRES_PASSWORD": "chosen" } })),
        ("PUT", format!("{path}/files"), json!({ "set": [{ "path": "/etc/temuku/password.sql", "content": "x" }] })),
        ("POST", format!("{path}/deploys"), json!({ "tag": "17-alpine" })),
    ] {
        assert_eq!(super::code(hub.call(method, &at, body).await).await, "managed", "{method} {at}");
    }
    assert_eq!(hub.json("PATCH", &path, json!({ "memory_mb": 768 })).await["config"]["memory_mb"], 768);
    let mcp = super::mcp::connection(&hub, "agent", &["read", "propose"], json!([server])).await.1;
    let change = json!({ "app": pg, "reason": "x", "change": { "type": "app", "env": { "set": { "POSTGRES_PASSWORD": "chosen" } } } });
    assert_eq!(super::mcp::fails(&hub, &mcp, "propose_change", change).await, "managed");
    // A proposal of what may change, without any secret, is carried out.
    let change = json!({ "app": pg, "reason": "x", "change": { "type": "app", "settings": { "memory_mb": 1024 } } });
    let proposal = super::mcp::tool(&hub, &mcp, "propose_change", change).await["proposal"].as_str().unwrap().to_owned();
    assert_eq!(hub.call("POST", &format!("/api/proposals/{proposal}/approve"), json!({})).await.status(), 200);
    assert_eq!(hub.json("GET", &path, Value::Null).await["config"]["memory_mb"], 1024);

    let web = app_in(&hub, &infra, "web").await;
    hub.json("PATCH", &format!("/api/deploy/apps/{web}"), json!({ "tag": "v1" })).await;
    let seen = set_env(&hub, &web, json!({ "DB": "${postgres.DATABASE_URL}", "PW": "${postgres.PASSWORD}", "CACHE": "${cache.REDIS_URL}" })).await;
    assert_eq!(refs(&seen), ["CACHE cache.REDIS_URL false", "DB postgres.DATABASE_URL false", "PW postgres.PASSWORD false"]);

    let mut ws = connect(addr, &token);
    let (_, run) = deployed(&hub, &mut ws, &pg, "18-alpine").await;
    let password = run["env"]["POSTGRES_PASSWORD"].as_str().unwrap().to_owned();
    let action = run.to_string();
    assert_eq!((&run["health_cmd"][0], &run["after_start"][0], &run["volumes"][0]["path"]), (&json!("pg_isready"), &json!("psql"), &json!("/var/lib/postgresql")));
    assert_eq!((&run["single"], &run["memory_mb"], &run["files"][0]["path"]), (&json!(true), &json!(1024), &json!("/etc/temuku/password.sql")));
    for args in ["health_cmd", "after_start", "command"] {
        assert!(!run[args].to_string().contains(&password), "{args}: {action}");
    }
    let (_, run) = deployed(&hub, &mut ws, &cache, "8-alpine").await;
    let redis = run["env"]["REDISCLI_AUTH"].as_str().unwrap().to_owned();
    assert_eq!((&run["command"], &run["files"][0]["content"]), (&json!(["redis-server", "/etc/temuku/redis.conf"]), &json!(format!("appendonly yes\nrequirepass {redis}\n"))));
    let (_, run) = deployed(&hub, &mut ws, &web, "v1").await;
    assert_eq!(run["env"], json!({ "DB": format!("postgres://postgres:{password}@infra-postgres:5432/postgres"), "PW": password, "CACHE": format!("redis://default:{redis}@infra-cache:6379") }));

    // Another project of the server never gets the superuser: it gets a database of its own when it is applied.
    assert_eq!(share(&hub, &infra, true).await.status(), 200);
    let p = named_project(&hub, &server, "p").await;
    let shop = app_in(&hub, &p, "shop").await;
    hub.json("PATCH", &format!("/api/deploy/apps/{shop}"), json!({ "tag": "v1" })).await;
    set_env(&hub, &shop, json!({ "DB": "${infra.postgres.DATABASE_URL}" })).await;
    assert_eq!(super::code(hub.call("POST", &format!("/api/deploy/apps/{shop}/deploys"), json!({ "tag": "v1" })).await).await, "database_not_ready");
    let linked = &read_project(&hub, &p).await["linked"][0];
    assert_eq!((&linked["name"], &linked["icon"]), (&json!("postgres"), &json!("postgres")));

    // No answer but the read that is noted holds a password.
    let mut answers = hub.json("GET", &path, Value::Null).await.to_string();
    answers += &read_project(&hub, &infra).await.to_string();
    answers += &super::mcp::tool(&hub, &mcp, "get_project", json!({ "project": infra })).await.to_string();
    answers += &super::mcp::tool(&hub, &mcp, "get_app", json!({ "app": pg })).await.to_string();
    for secret in [&password, &redis] {
        assert!(!answers.contains(secret.as_str()), "{answers}");
    }

    // A new password is deployed at once, and the apps that use it wait for it.
    let res = read(hub.call("POST", &format!("{path}/password"), Value::Null).await).await;
    let mut users: Vec<&str> = res["users"].as_array().unwrap().iter().map(|u| u.as_str().unwrap()).collect();
    users.sort();
    assert_eq!(users, ["infra/web"], "p/shop has a role of its own");
    assert!(!res.to_string().contains(&password));
    let run = hear(&mut ws);
    let new = env_of(&run, "POSTGRES_PASSWORD");
    assert!(new != password && new.len() == 48 && res["deploy"]["id"] == run["job"]);
    say(&mut ws, done(run["job"].as_str().unwrap(), true));
    until(&hub, &pg, "/latest/status", "succeeded").await;
    assert_eq!(waits(&app(&hub, &web).await), ["network changed", "env:DB changed", "env:PW changed"], "its project was shared meanwhile");
    assert!(waits(&app(&hub, &pg).await).is_empty(), "its own new password serves");
    assert_eq!(hub.call("POST", &format!("/api/projects/{infra}/apply"), json!({ "apps": [web] })).await.status(), 202);
    let run = hear(&mut ws);
    assert_eq!(env_of(&run, "PW"), new);
    say(&mut ws, done(run["job"].as_str().unwrap(), true));
    until(&hub, &web, "/latest/status", "succeeded").await;
    assert!(waits(&app(&hub, &web).await).is_empty());

    // The address of a running database, and nothing that is not an address.
    let job = app(&hub, &pg).await["current"]["id"].clone();
    for (sent, kept) in [(json!("172.18.0.7"), json!("172.18.0.7")), (json!("1.2.3.4; rm -rf /"), Value::Null)] {
        say(&mut ws, json!({ "type": "apps", "apps": [{ "app": "infra-postgres", "status": "running", "job": job, "address": sent }] }));
        until(&hub, &pg, "/config/address", kept).await;
    }

    // Its data goes only when the admin asks for that, and only a database has data that the hub may delete.
    let spare = hub.json("POST", &format!("/api/projects/{infra}/apps"), json!({ "name": "spare", "managed": "redis" })).await["id"].as_str().unwrap().to_owned();
    deployed(&hub, &mut ws, &spare, "8-alpine").await;
    assert_eq!(super::code(hub.call("DELETE", &format!("/api/deploy/apps/{web}"), json!({ "name": "web", "data": true })).await).await, "invalid_body");
    let mut ws = Some(ws);
    let gone = format!("/api/deploy/apps/{spare}");
    let (res, ()) = tokio::join!(hub.call("DELETE", &gone, json!({ "name": "spare", "data": true })), async {
        let run = hear_aside(&mut ws).await;
        assert_eq!(run["action"], json!({ "do": "remove", "data": true }));
        say(ws.as_mut().unwrap(), done(run["job"].as_str().unwrap(), true));
    });
    assert_eq!(res.status(), 204);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_deployer_runs_no_database() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = super::deploy::server(&hub).await;
    let p = named_project(&hub, &server, "p").await;
    let mut old = super::deploy::hello(json!([]), json!([]));
    old["version"] = json!("0.5.0");
    let _ws = super::deploy::dial_deployer(addr, &token, old);
    while hub.json("GET", &format!("/api/servers/{server}/deploy"), Value::Null).await["deployer"]["version"] != "0.5.0" {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(super::code(hub.call("POST", &format!("/api/projects/{p}/apps"), json!({ "name": "postgres", "managed": "postgres" })).await).await, "deployer_outdated");
    assert_eq!(count(&hub, "SELECT count(*) FROM services"), 0, "nothing was made");
}

/// Answers the next question of the hub for psql in a database, and returns it.
pub async fn psql(ws: &mut Option<Agent>, error: Option<&str>) -> Value {
    let asked = hear_aside(ws).await;
    assert_eq!(asked["type"], "tenant", "{asked}");
    say(ws.as_mut().unwrap(), json!({ "type": "tenant", "ask": asked["ask"], "error": error }));
    asked
}

/// An apply that makes a database first, and the run of the app that follows.
pub async fn applied(hub: &Hub, ws: &mut Option<Agent>, project: &str, error: Option<&str>) -> (Response<Body>, Value) {
    let path = format!("/api/projects/{project}/apply");
    tokio::join!(hub.call("POST", &path, json!({})), psql(ws, error))
}

/// Lets the next run succeed and returns its env.
pub async fn ran(hub: &Hub, ws: &mut Option<Agent>, app: &str) -> Value {
    let run = hear_aside(ws).await;
    say(ws.as_mut().unwrap(), done(run["job"].as_str().unwrap(), true));
    until(hub, app, "/latest/status", "succeeded").await;
    run["action"]["env"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn each_project_gets_its_own_database_and_redis_number() {
    let hub = Hub::ready().await;
    let addr = listen(&hub).await;
    let (server, token) = super::deploy::server(&hub).await;
    let infra = named_project(&hub, &server, "infra").await;
    let db = hub.json("POST", &format!("/api/projects/{infra}/apps"), json!({ "name": "db", "managed": "postgres" })).await["id"].as_str().unwrap().to_owned();
    let cache = hub.json("POST", &format!("/api/projects/{infra}/apps"), json!({ "name": "cache", "managed": "redis" })).await["id"].as_str().unwrap().to_owned();
    assert_eq!(share(&hub, &infra, true).await.status(), 200);
    let mut raw = connect(addr, &token);
    let superuser = deployed(&hub, &mut raw, &db, "18-alpine").await.1["env"]["POSTGRES_PASSWORD"].as_str().unwrap().to_owned();
    let redis = deployed(&hub, &mut raw, &cache, "8-alpine").await.1["env"]["REDISCLI_AUTH"].as_str().unwrap().to_owned();
    let mut ws = Some(raw);
    let user = |name: &str, app: &str, env: Value| {
        let hub = &hub;
        let server = server.clone();
        let (name, app) = (name.to_owned(), app.to_owned());
        async move {
            let p = named_project(hub, &server, &name).await;
            let body = json!({ "name": app, "image": "ghcr.io/acme/shop", "tag": "v1" });
            let web = hub.json("POST", &format!("/api/projects/{p}/apps"), body).await["id"].as_str().unwrap().to_owned();
            set_env(hub, &web, env).await;
            (p, web)
        }
    };
    let both = json!({ "DB": "${infra.db.DATABASE_URL}", "PW": "${infra.db.PASSWORD}", "RAW": "${infra.db.POSTGRES_PASSWORD}", "CACHE": "${infra.cache.REDIS_URL}" });

    // The first apply makes a database and a role named after the project, then deploys with them.
    let (shop, web) = user("shop", "web", both.clone()).await;
    let (res, asked) = applied(&hub, &mut ws, &shop, None).await;
    assert_eq!(res.status(), 202);
    let password = asked["tenant"]["password"].as_str().unwrap().to_owned();
    assert_eq!((&asked["app"], &asked["tenant"]["name"], asked["tenant"].get("read_password")), (&json!("infra-db"), &json!("shop"), None));
    assert!(password.len() == 48 && password != superuser);
    let mark = asked["tenant"]["mark"].as_str().unwrap().to_owned();
    assert!(mark.len() == 32 && mark.bytes().all(|b| b.is_ascii_hexdigit()), "{mark}");
    let env = ran(&hub, &mut ws, &web).await;
    let url = format!("postgres://shop:{password}@infra-db:5432/shop");
    assert_eq!(env, json!({ "DB": url, "PW": password, "RAW": password, "CACHE": format!("redis://default:{redis}@infra-cache:6379/1") }));

    // Again: nothing to make, so the next run comes at once.
    set_env(&hub, &web, json!({ "X": "1" })).await;
    let res = hub.call("POST", &format!("/api/projects/{shop}/apply"), json!({})).await;
    assert_eq!(res.status(), 202);
    assert_eq!(ran(&hub, &mut ws, &web).await["DB"], url.as_str());

    // A second project gets another database and the next Redis number.
    let (blog, blog_web) = user("blog", "web", both.clone()).await;
    let (_, asked) = applied(&hub, &mut ws, &blog, None).await;
    assert_eq!(asked["tenant"]["name"], "blog");
    let blog_password = asked["tenant"]["password"].as_str().unwrap().to_owned();
    assert_ne!(blog_password, password);
    let blog_mark = asked["tenant"]["mark"].as_str().unwrap().to_owned();
    assert_ne!(blog_mark, mark, "each database has a mark of its own");
    assert!(ran(&hub, &mut ws, &blog_web).await["CACHE"].as_str().unwrap().ends_with("/2"));

    // A renamed project keeps its database and role.
    assert_eq!(hub.call("PATCH", &format!("/api/projects/{shop}"), json!({ "name": "store" })).await.status(), 200);
    assert!(waits(&app(&hub, &web).await).is_empty());
    let list = hub.json("GET", &format!("/api/deploy/apps/{db}/tenants"), Value::Null).await;
    let shown: Vec<String> = list.as_array().unwrap().iter().map(|t| format!("{} {} {}", t["name"], t["project"], t["ready"]).replace('"', "")).collect();
    assert_eq!(shown, ["blog blog true", "shop store true"]);
    let tenant = list[1]["id"].as_str().unwrap().to_owned();
    assert_eq!(hub.json("GET", &format!("/api/deploy/apps/{cache}/tenants"), Value::Null).await[0]["redis"], 1);

    // The read role comes with the first reference to it, with SELECT only.
    set_env(&hub, &web, json!({ "RO": "${infra.db.DATABASE_READ_URL}" })).await;
    assert_eq!(super::code(hub.call("POST", &format!("/api/deploy/apps/{web}/deploys"), json!({ "tag": "v1" })).await).await, "database_not_ready");
    let (_, asked) = applied(&hub, &mut ws, &shop, None).await;
    assert_eq!(asked["tenant"]["password"], password.as_str(), "the role keeps its password");
    assert_eq!(asked["tenant"]["mark"], mark.as_str(), "and its mark");
    let ro = asked["tenant"]["read_password"].as_str().unwrap().to_owned();
    assert_eq!(ran(&hub, &mut ws, &web).await["RO"], format!("postgres://shop_read:{ro}@infra-db:5432/shop"));

    // New passwords for the roles of one project: Postgres takes them, and only that project's apps wait.
    let path = format!("/api/deploy/apps/{db}/tenants/{tenant}/password");
    let (res, asked) = tokio::join!(hub.call("POST", &path, Value::Null), psql(&mut ws, None));
    let res = read(res).await;
    assert_eq!(res["users"], json!(["store/web"]));
    let new = asked["tenant"]["password"].as_str().unwrap().to_owned();
    assert!(new != password && asked["tenant"]["read_password"].as_str().is_some_and(|r| r != ro) && asked["tenant"]["mark"] == mark.as_str());
    assert_eq!(waits(&app(&hub, &web).await), ["env:DB changed", "env:PW changed", "env:RAW changed", "env:RO changed"]);
    assert!(waits(&app(&hub, &blog_web).await).is_empty());

    // Two new passwords whose jobs run in the other order: Postgres gets the newer one, once, and so do the apps.
    let admin = crate::auth::User { id: hub.app.conn().query_row("SELECT id FROM users ORDER BY rowid LIMIT 1", [], |r| r.get(0)).unwrap(), admin: true, session: [0; 32], connection: None, address: None };
    let (db_id, tenant_id) = (db.clone(), tenant.clone());
    let (older, newer) = hub
        .app
        .blocking(move |app| {
            let mut conn = app.conn();
            let tx = conn.transaction()?;
            let row = crate::deploy::find(&tx, &admin, &db_id)?;
            let both = (crate::tenants::regenerate(app, &tx, &row, &tenant_id)?, crate::tenants::regenerate(app, &tx, &row, &tenant_id)?);
            tx.commit()?;
            Ok(both)
        })
        .await
        .unwrap();
    let (res, asked) = tokio::join!(crate::tenants::run(&hub.app, vec![newer, older]), psql(&mut ws, None));
    res.unwrap();
    let newest = asked["tenant"]["password"].as_str().unwrap().to_owned();
    assert_eq!(hub.call("POST", &format!("/api/projects/{shop}/apply"), json!({})).await.status(), 202);
    assert_eq!(ran(&hub, &mut ws, &web).await["PW"], newest.as_str());

    // Psql that fails stops the apply before any app deploys.
    let (broken, broken_web) = user("broken", "web", json!({ "DB": "${infra.db.DATABASE_URL}" })).await;
    // A reference to a database that is made at the next apply is no broken one, also in a proposal.
    let mcp = super::mcp::connection(&hub, "agent", &["read", "propose"], json!([server])).await.1;
    let change = json!({ "app": broken_web, "reason": "x", "change": { "type": "app", "env": { "set": { "RO": "${infra.db.DATABASE_READ_URL}" } } } });
    let proposal = super::mcp::tool(&hub, &mcp, "propose_change", change).await["proposal"].as_str().unwrap().to_owned();
    assert_eq!(hub.call("POST", &format!("/api/proposals/{proposal}/approve"), json!({})).await.status(), 200);
    let (res, _) = applied(&hub, &mut ws, &broken, Some("infra-db does not run. Start it, then try again.")).await;
    assert_eq!(res.status(), 409);
    let body = read(res).await;
    assert_eq!((body["error"]["code"].as_str(), body["error"]["message"].as_str()), (Some("database_refused"), Some("infra/db: infra-db does not run. Start it, then try again.")));
    assert!(app(&hub, &broken_web).await["latest"].is_null(), "nothing was deployed");

    // A name that Postgres refuses (a role of that name that Temuku did not make) is not refused for ever: the next apply
    // takes the other one.
    let (taken, taken_web) = user("taken", "web", json!({ "DB": "${infra.db.DATABASE_URL}" })).await;
    let refusal = "psql ended with exit code 3: Postgres refused a statement. A role or a database named taken that Temuku did not make may be in the way.";
    let (res, asked) = applied(&hub, &mut ws, &taken, Some(refusal)).await;
    assert_eq!(asked["tenant"]["name"], "taken");
    let message = read(res).await["error"]["message"].as_str().unwrap().to_owned();
    assert_eq!(message, format!("infra/db: {refusal} The next apply makes it as taken-{}.", &taken[..8]));
    let (res, asked) = applied(&hub, &mut ws, &taken, None).await;
    assert_eq!((res.status().as_u16(), &asked["tenant"]["name"]), (202, &json!(format!("taken-{}", &taken[..8]))));
    assert_eq!(ran(&hub, &mut ws, &taken_web).await["DB"].as_str().unwrap().split('/').next_back(), Some(format!("taken-{}", &taken[..8]).as_str()));

    // Its data does not go while other projects keep theirs in it.
    let res = read(hub.call("DELETE", &format!("/api/deploy/apps/{db}"), json!({ "name": "db", "data": true })).await).await;
    assert_eq!(res["error"]["code"], "in_use");
    assert!(res["error"]["message"].as_str().unwrap().contains(": blog, broken, store, taken."), "{res}");

    // No answer, view or tool shows a password of a database, and no other project gets the superuser.
    let mut answers = read_project(&hub, &shop).await.to_string() + &app(&hub, &web).await.to_string() + &list.to_string();
    answers += &super::mcp::tool(&hub, &mcp, "get_project", json!({ "project": shop })).await.to_string();
    answers += &super::mcp::tool(&hub, &mcp, "get_app", json!({ "app": web })).await.to_string();
    for secret in [&superuser, &password, &new, &ro, &blog_password] {
        assert!(!answers.contains(secret.as_str()), "{answers}");
    }

    // Redis gives out the numbers 1 to 15.
    for n in 3..=15 {
        hub.app.conn().execute("INSERT INTO tenants (app_id, redis, done) VALUES (?, ?, 1)", rusqlite::params![cache, n]).unwrap();
    }
    let (full, _) = user("full", "web", json!({ "CACHE": "${infra.cache.REDIS_URL}" })).await;
    assert_eq!(super::code(hub.call("POST", &format!("/api/projects/{full}/apply"), json!({})).await).await, "redis_full");

    // A deleted project leaves its database, which only goes with its name typed again.
    let blog_path = format!("/api/deploy/apps/{blog_web}");
    let (res, ()) = tokio::join!(hub.call("DELETE", &blog_path, json!({ "name": "web" })), async {
        let run = hear_aside(&mut ws).await;
        say(ws.as_mut().unwrap(), done(run["job"].as_str().unwrap(), true));
    });
    assert_eq!(res.status(), 204);
    let blog_tenant = list[0]["id"].as_str().unwrap().to_owned();
    let gone = format!("/api/deploy/apps/{db}/tenants");
    assert_eq!(super::code(hub.call("DELETE", &format!("{gone}/{tenant}"), json!({ "name": "shop" })).await).await, "in_use");
    assert_eq!(hub.call("DELETE", &format!("/api/projects/{blog}"), json!({ "name": "blog" })).await.status(), 204);
    let left = hub.json("GET", &gone, Value::Null).await;
    assert_eq!((&left[0]["name"], &left[0]["project"]), (&json!("blog"), &Value::Null));
    assert_eq!(count(&hub, "SELECT count(*) FROM tenants WHERE redis = 2"), 0, "its Redis number is free again");
    assert_eq!(super::code(hub.call("DELETE", &format!("{gone}/{blog_tenant}"), json!({ "name": "shop" })).await).await, "wrong_name");
    let drop_path = format!("{gone}/{blog_tenant}");
    let (res, asked) = tokio::join!(hub.call("DELETE", &drop_path, json!({ "name": "blog" })), psql(&mut ws, None));
    assert_eq!(res.status(), 204);
    assert_eq!(asked["tenant"], json!({ "name": "blog", "mark": blog_mark, "drop": true }));
    let names: Vec<Value> = hub.json("GET", &gone, Value::Null).await.as_array().unwrap().iter().map(|t| t["name"].clone()).collect();
    assert_eq!(names, [json!("broken"), json!("shop"), json!(format!("taken-{}", &taken[..8]))], "a refusal that is not one of Postgres keeps the name");

    // A new project with the old name of a renamed one gets another name.
    // Its app gets another name too: the slug shop-web stays with the renamed project.
    let (again, again_web) = user("shop", "api", json!({ "DB": "${infra.db.DATABASE_URL}" })).await;
    let (_, asked) = applied(&hub, &mut ws, &again, None).await;
    assert_eq!(asked["tenant"]["name"], format!("shop-{}", &again[..8]));
    ran(&hub, &mut ws, &again_web).await;

    // An older deployer cannot make one.
    drop(ws);
    let mut old = super::deploy::hello(json!([]), json!([]));
    old["version"] = json!("0.5.0");
    let _old = super::deploy::dial_deployer(addr, &token, old);
    while hub.json("GET", &format!("/api/servers/{server}/deploy"), Value::Null).await["deployer"]["version"] != "0.5.0" {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(super::code(hub.call("POST", &format!("/api/projects/{broken}/apply"), json!({})).await).await, "deployer_outdated");
}
