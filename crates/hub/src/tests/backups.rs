//! The backup repository and key. GitHub is never called: the check is replaced.
use super::{mcp::*, *};
use crate::api::ApiError;
use rusqlite::params;

const TOKEN: &str = "github_pat_11AAAA_secretpart";

/// Answers as GitHub would for these names.
fn github(repository: &str, token: &str) -> Result<(), ApiError> {
    assert!(token.starts_with("github_pat_"));
    match (repository, &token[11..]) {
        (_, "wrong") => Err(ApiError::bad("github_token_refused", "GitHub does not accept this token.")),
        ("acme/missing", _) => Err(ApiError::bad("repository_not_found", "GitHub finds no repository acme/missing.")),
        ("acme/open", _) => Err(ApiError::bad("public_repository", "acme/open is public.")),
        (_, "readonly") => Err(ApiError::bad("missing_rights", "This token may not write.")),
        _ => Ok(()),
    }
}

async fn hub() -> Hub {
    let mut hub = Hub::ready().await;
    Arc::get_mut(&mut hub.app).unwrap().check_repository = github;
    hub
}

fn unset() -> Value {
    json!({ "set": false, "repository": null, "public_key": null, "key_downloaded_at": null, "key_downloaded_by": null, "app": null, "via_app": false, "hub": null })
}

#[tokio::test]
async fn refuses_what_does_not_work_and_saves_nothing() {
    let hub = hub().await;
    let save = |repository: &str, token: &str| hub.call("PUT", "/api/settings/backups", json!({ "repository": repository, "token": token }));
    for (repository, token, expected) in [
        ("acme", TOKEN, "invalid_repository"),
        ("acme/b/c", TOKEN, "invalid_repository"),
        ("../acme/x", TOKEN, "invalid_repository"),
        ("acme/backups", "ghp_classictoken", "invalid_token"),
        ("acme/backups", "github_pat_wrong", "github_token_refused"),
        ("acme/missing", TOKEN, "repository_not_found"),
        ("acme/open", TOKEN, "public_repository"),
        ("acme/backups", "github_pat_readonly", "missing_rights"),
    ] {
        let res = save(repository, token).await;
        assert_eq!(res.status(), 400, "{repository} {token}");
        assert_eq!(code(res).await, expected, "{repository} {token}");
    }
    assert_eq!(hub.json("GET", "/api/settings/backups", Value::Null).await, unset());
    let row: (Option<Vec<u8>>, Option<Vec<u8>>) = hub.app.conn().query_row("SELECT backup_token, backup_identity FROM settings", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(row, (None, None));
    assert_eq!(code(hub.call("POST", "/api/settings/backups/key", Value::Null).await).await, "backups_not_set");
}

#[tokio::test]
async fn keeps_the_token_and_the_key_sealed() {
    let hub = hub().await;
    hub.telegram();
    let saved = hub.json("PUT", "/api/settings/backups", json!({ "repository": " acme/backups ", "token": TOKEN })).await;
    let public = saved["public_key"].as_str().unwrap().to_owned();
    assert!(public.starts_with("age1") && public.len() == 62, "{public}");
    assert_eq!(saved, json!({ "set": true, "repository": "acme/backups", "public_key": public, "key_downloaded_at": null, "key_downloaded_by": null, "app": null, "via_app": false, "hub": null }));
    assert_eq!(hub.json("GET", "/api/settings/backups", Value::Null).await, saved);

    // Another repository and token: the same key, so that older backups still open with it.
    let moved = hub.json("PUT", "/api/settings/backups", json!({ "repository": "acme/other", "token": "github_pat_second" })).await;
    assert_eq!((&moved["repository"], &moved["public_key"]), (&json!("acme/other"), &json!(public)));

    // Sealed at rest: neither the token nor the identity is in the database as text.
    let (token, identity): (Vec<u8>, Vec<u8>) = hub.app.conn().query_row("SELECT backup_token, backup_identity FROM settings", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    for sealed in [&token, &identity] {
        let text = String::from_utf8_lossy(sealed);
        assert!(!text.contains("github_pat") && !text.contains("AGE-SECRET-KEY"));
    }
    assert_eq!(hub.messages(), ["Backups: they now go to the GitHub repository acme/backups (by admin)", "Backups: they now go to the GitHub repository acme/other (by admin)"]);
    // Nothing a viewer, the settings or an AI agent sees holds a secret.
    let (_, token) = connection(&hub, "bot", &["read"], Value::Null).await;
    let shown = tool(&hub, &token, "get_backups", json!({})).await;
    assert_eq!(shown, json!({ "set": true, "repository": "acme/other", "public_key": public, "hub": null }));
    for answer in [hub.json("GET", "/api/settings/backups", Value::Null).await, hub.json("GET", "/api/settings", Value::Null).await, shown] {
        let text = answer.to_string();
        assert!(!text.contains("github_pat") && !text.contains("AGE-SECRET-KEY"), "{text}");
    }

    // The download: an identity file that age reads, for the public key shown, recorded and told.
    hub.clock(5000);
    let file = hub.json("POST", "/api/settings/backups/key", Value::Null).await["identity"].as_str().unwrap().to_owned();
    let secret = file.lines().find(|l| l.starts_with("AGE-SECRET-KEY-1")).unwrap();
    assert!(file.starts_with(&format!("# public key: {public}\n")));
    assert_eq!(secret.parse::<temuku_age::Identity>().unwrap().recipient().to_string(), public);
    let after = hub.json("GET", "/api/settings/backups", Value::Null).await;
    assert_eq!((&after["key_downloaded_at"], &after["key_downloaded_by"]), (&json!(5000), &json!("admin")));
    assert_eq!(hub.messages().last().unwrap(), "Backups: the private key was downloaded (by admin)");
    assert!(!hub.messages().concat().contains("AGE-SECRET-KEY"));
}

#[tokio::test]
async fn only_an_admin_sees_it() {
    let hub = hub().await;
    hub.json("PUT", "/api/settings/backups", json!({ "repository": "acme/backups", "token": TOKEN })).await;
    let (_, viewer) = hub.join("vera", "viewer", &[], &[]).await;
    for (method, path) in [("GET", "/api/settings/backups"), ("PUT", "/api/settings/backups"), ("POST", "/api/settings/backups/key")] {
        assert_eq!(viewer.call(method, path, json!({ "repository": "acme/x", "token": TOKEN })).await.status(), 403, "{method} {path}");
    }
    assert!(hub.app.conn().query_row("SELECT backup_key_read_at IS NULL FROM settings", [], |r| r.get::<_, bool>(0)).unwrap());
    let (_, token) = connection(&viewer, "bot", &["read"], Value::Null).await;
    assert_eq!(tool(&hub, &token, "get_backups", json!({})).await, json!({ "note": "Only an admin's connection sees where the backups go." }));
}

// ---- daily backups

type Release = (u64, String, Vec<(u64, String, &'static str)>);

/// A GitHub with releases, their assets and tags, as far as the backups use it.
#[derive(Default)]
struct Gh {
    /// id, tag, assets as (id, name, state).
    releases: Vec<Release>,
    tags: Vec<String>,
    /// `METHOD path` with the token of each call.
    calls: Vec<(String, String)>,
    next: u64,
}

fn fake_github(gh: Arc<std::sync::Mutex<Gh>>) -> crate::backups::GitHub {
    Box::new(move |method, path, token, body| {
        let mut g = gh.lock().unwrap();
        g.calls.push((format!("{method} {path}"), token.into()));
        let path = path.strip_prefix("/repos/acme/backups").expect("only the saved repository");
        let shown = |r: &Release| json!({ "id": r.0, "tag_name": r.1, "assets": r.2.iter().map(|(id, name, state)| json!({ "id": id, "name": name, "state": state })).collect::<Vec<_>>() });
        let tail = |prefix: &str| path.strip_prefix(prefix).map(str::to_owned);
        Ok(match method {
            "GET" if path.starts_with("/releases/tags/") => {
                let tag = tail("/releases/tags/").unwrap();
                g.releases.iter().find(|r| r.1 == tag).map_or((404, Value::Null), |r| (200, shown(r)))
            }
            "GET" if path.starts_with("/git/matching-refs/tags/") => {
                let prefix = tail("/git/matching-refs/tags/").unwrap();
                (200, g.tags.iter().filter(|t| t.starts_with(&prefix)).map(|t| json!({ "ref": format!("refs/tags/{t}") })).collect())
            }
            "POST" if path == "/releases" => {
                let body = body.unwrap();
                // The front page of the repository shows only the release marked latest.
                assert_eq!(body["make_latest"], "true");
                let tag = body["tag_name"].as_str().unwrap().to_owned();
                g.next += 1;
                let made = (g.next, tag.clone(), vec![]);
                let answer = shown(&made);
                g.releases.push(made);
                g.tags.push(tag);
                (201, answer)
            }
            "DELETE" if path.starts_with("/releases/assets/") => {
                let id: u64 = tail("/releases/assets/").unwrap().parse().unwrap();
                g.releases.iter_mut().for_each(|r| r.2.retain(|a| a.0 != id));
                (204, Value::Null)
            }
            "DELETE" if path.starts_with("/releases/") => {
                let id: u64 = tail("/releases/").unwrap().parse().unwrap();
                g.releases.retain(|r| r.0 != id);
                (204, Value::Null)
            }
            "DELETE" if path.starts_with("/git/refs/tags/") => {
                let tag = tail("/git/refs/tags/").unwrap();
                let before = g.tags.len();
                g.tags.retain(|t| *t != tag);
                (if g.tags.len() < before { 204 } else { 422 }, Value::Null)
            }
            _ => panic!("GitHub was not asked this: {method} {path}"),
        })
    })
}

/// 2026-12-19 03:00:00 UTC.
const DAY_ONE: i64 = 1_797_649_200;

/// A hub with backup settings, a deployer and a deployed Postgres `p/db`. Returns the app, its server and the deployer.
async fn with_postgres(hub: &Hub, version: &str) -> (String, String, Option<Agent>) {
    hub.json("PUT", "/api/settings/backups", json!({ "repository": "acme/backups", "token": TOKEN })).await;
    let addr = listen(hub).await;
    let (server, token) = super::deploy::server(hub).await;
    let p = super::deploy::project_on(hub, &server).await;
    let db = hub.json("POST", &format!("/api/projects/{p}/apps"), json!({ "name": "db", "managed": "postgres" })).await["id"].as_str().unwrap().to_owned();
    let mut raw = super::deploy::connect(addr, &token);
    super::projects::deployed(hub, &mut raw, &db, "18-alpine").await;
    if version != crate::VERSION {
        raw = older(hub, addr, &server, &token, version).await;
    }
    (db, server, Some(raw))
}

/// The deployer comes back as one of an older version.
async fn older(hub: &Hub, addr: std::net::SocketAddr, server: &str, token: &str, version: &str) -> Agent {
    let mut old = super::deploy::hello(json!([]), json!([]));
    old["version"] = json!(version);
    let raw = super::deploy::dial_deployer(addr, token, old);
    while hub.json("GET", &format!("/api/servers/{server}/deploy"), Value::Null).await["deployer"]["version"] != version {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    raw
}

/// Answers the next backup question of the hub with these errors per database, and returns the question.
async fn back_up(ws: &mut Option<Agent>, errors: &[Option<&str>]) -> Value {
    back_up_with(ws, errors, &[]).await
}

/// As the deployer answers: an upload that worked with the id that GitHub gave it and its SHA-256, and the other
/// databases that Postgres has. Asked for `others`, it dumps those as the role `keeper`, with the errors that follow those
/// of the databases asked for by name, and leaves out the database of the weekly test. Asked for the roles, it sends them.
async fn back_up_with(ws: &mut Option<Agent>, errors: &[Option<&str>], others: &[&str]) -> Value {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(500);
    let asked = super::deploy::hear_aside(ws).await;
    assert_eq!(asked["type"], "backup", "{asked}");
    let named = asked["backup"]["dumps"].as_array().unwrap().iter().map(|d| (d["database"].as_str().unwrap().to_owned(), None));
    let time = asked["backup"]["others"].as_str();
    let foreign = others.iter().filter(|_| time.is_some()).filter(|n| **n != "temuku_restore_test").map(|n| (n.to_string(), Some(format!("{n}{}.dump.age", time.unwrap_or_default()))));
    let named_count = asked["backup"]["dumps"].as_array().unwrap().len();
    let mut dumps: Vec<Value> = named
        .chain(foreign)
        .zip(errors)
        .map(|((database, asset), e)| {
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut d = match e {
                None => json!({ "database": database, "bytes": 1000, "asset_id": id, "sha256": format!("{id:064}") }),
                Some(e) => json!({ "database": database, "bytes": 1000, "error": e }),
            };
            if let Some(asset) = asset {
                (d["owner"], d["asset"]) = (json!("keeper"), json!(asset));
            }
            d
        })
        .collect();
    if let Some(asset) = asked["backup"]["globals"].as_str() {
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        dumps.insert(named_count.min(dumps.len()), json!({ "database": "globals", "asset": asset, "bytes": 1000, "asset_id": id, "sha256": format!("{id:064}") }));
    }
    let others = if time.is_some() { &[][..] } else { others };
    super::deploy::say(ws.as_mut().unwrap(), json!({ "type": "backup", "ask": asked["ask"], "dumps": dumps, "others": others }));
    asked
}

/// The first 8 characters of the hub's public key after `age1`, in the tag of each backup.
async fn key8(hub: &Hub) -> String {
    hub.json("GET", "/api/settings/backups", Value::Null).await["public_key"].as_str().unwrap()[4..12].to_owned()
}

/// The databases of a run without what changes from run to run: the id on GitHub and the SHA-256.
fn plain(databases: &Value) -> Value {
    let mut v = databases.clone();
    for d in v.as_array_mut().unwrap() {
        let d = d.as_object_mut().unwrap();
        if d.contains_key("asset_id") {
            assert_eq!(d.remove("sha256").unwrap(), json!(format!("{:064}", d.remove("asset_id").unwrap().as_u64().unwrap())));
        }
    }
    v
}

async fn view(hub: &Hub, db: &str) -> Value {
    hub.json("GET", &format!("/api/deploy/apps/{db}/backups"), Value::Null).await
}

/// Waits until the newest run ended.
async fn ended(hub: &Hub, db: &str) -> Value {
    for _ in 0..200 {
        let v = view(hub, db).await;
        if v["runs"][0]["outcome"] != "running" {
            return v["runs"][0].clone();
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the backup never ended");
}

fn open_backup_alerts(hub: &Hub) -> Vec<String> {
    let conn = hub.app.conn();
    let mut q = conn.prepare("SELECT message FROM alerts WHERE kind = 'backup' AND resolved_at IS NULL").unwrap();
    q.query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn backs_up_daily_alerts_and_deletes_only_its_own_old_days() {
    let mut hub = hub().await;
    let gh = Arc::new(std::sync::Mutex::new(Gh::default()));
    Arc::get_mut(&mut hub.app).unwrap().github = fake_github(gh.clone());
    hub.telegram();
    let (db, server, mut ws) = with_postgres(&hub, crate::VERSION).await;
    let made = "INSERT INTO tenants (app_id, project_id, name, done) VALUES (?, NULL, ?, ?)";
    hub.app.conn().execute(made, params![db, "shop", 1]).unwrap();
    hub.app.conn().execute(made, params![db, "later", 0]).unwrap();
    // Fifteen old days of this service, the newest 13 with a backup that worked as the hub noted it, and tags that are
    // not, or not of it: of another hub on the same repository (another key), or from before the key was in the tag.
    let key8 = key8(&hub).await;
    let prefix = format!("backup/{key8}/p-db-{db}/");
    {
        let mut g = gh.lock().unwrap();
        for day in 1..=15 {
            g.next += 1;
            let tag = format!("{prefix}2026-11-{day:02}");
            let id = g.next;
            g.releases.push((id, tag.clone(), vec![]));
            g.tags.push(tag.clone());
            if day >= 3 {
                let at = DAY_ONE - (49 - day) * 86_400;
                hub.app.conn().execute("INSERT INTO backups (app_id, started, ended, outcome, tag) VALUES (?, ?, ?, 'ok', ?)", params![db, at, at, tag]).unwrap();
            }
        }
        let others = [format!("{prefix}latest"), format!("{prefix}2026-01-01/x"), format!("backup/{key8}/p-db-{db}0/2026-01-01"), format!("backup/{key8}/p-db/2026-01-01")];
        for other in others.into_iter().chain([format!("backup/abcdefgh/p-db-{db}/2026-11-01"), format!("backup/p-db-{db}/2026-11-01"), "v1.0".into()]) {
            g.tags.push(other);
        }
    }
    let others = |g: &Gh| g.tags.iter().filter(|t| !t.starts_with(&prefix) || t.ends_with("/x") || t.ends_with("latest")).count();

    hub.clock(DAY_ONE - 60);
    assert_eq!(view(&hub, &db).await["hours"], 6);
    hub.json("PATCH", &format!("/api/deploy/apps/{db}/backups"), json!({ "hours": 12 })).await;
    let before = view(&hub, &db).await;
    let today = |v: &Value| v["runs"].as_array().unwrap().iter().filter(|r| r["started"].as_i64().unwrap() >= DAY_ONE).count();
    assert_eq!((&before["available"], &before["on"], &before["keep"], &before["next"], today(&before)), (&json!(true), &json!(true), &json!(14), &json!(DAY_ONE), 0));
    crate::backup_runs::tick(&hub.app).await.unwrap();
    assert_eq!(today(&view(&hub, &db).await), 0, "nothing before 03:00 UTC");

    // Day one: every database that Temuku made, each with its name, to the release of the day. Postgres also has one
    // that Temuku did not make, which the deployer dumps as its owner, and the temporary one of a test, which it does not.
    hub.clock(DAY_ONE + 30);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    let asked = back_up_with(&mut ws, &[None, None, None], &["stray", "temuku_restore_test"]).await;
    let tag = format!("{prefix}2026-12-19");
    let release = gh.lock().unwrap().releases.iter().find(|r| r.1 == tag).unwrap().0;
    assert_eq!(asked["app"], "p-db");
    assert_eq!(asked["backup"], json!({ "recipient": hub.json("GET", "/api/settings/backups", Value::Null).await["public_key"], "repository": "acme/backups", "release": release, "token": TOKEN,
        "dumps": [{ "database": "postgres", "asset": "postgres.dump.age" }, { "database": "shop", "asset": "shop.dump.age" }], "others": "", "globals": "globals.sql.age" }));
    let run = ended(&hub, &db).await;
    assert_eq!((&run["outcome"], &run["tag"], &run["message"], &run["by"]), (&json!("ok"), &json!(tag), &json!(""), &Value::Null));
    assert_eq!(plain(&run["databases"]), json!([
        { "database": "postgres", "asset": "postgres.dump.age", "bytes": 1000 },
        { "database": "shop", "asset": "shop.dump.age", "bytes": 1000 },
        { "database": "globals", "asset": "globals.sql.age", "bytes": 1000 },
        { "database": "stray", "asset": "stray.dump.age", "bytes": 1000, "owner": "keeper", "foreign": true },
    ]));
    {
        // Fourteen days that worked stay: today and the newest thirteen. The two oldest went with their releases, nothing
        // else did, not even the same service of another key.
        let g = gh.lock().unwrap();
        let dates: Vec<&str> = g.tags.iter().filter_map(|t| t.strip_prefix(&prefix)).filter(|d| d.len() == 10).collect();
        assert_eq!((dates.len(), dates.contains(&"2026-11-01"), dates.contains(&"2026-11-02"), dates.contains(&"2026-11-03")), (14, false, false, true));
        assert_eq!(others(&g), 7);
        assert!(!g.releases.iter().any(|r| r.1.ends_with("2026-11-01") || r.1.ends_with("2026-11-02")));
        assert!(g.calls.iter().all(|(_, token)| token == TOKEN));
    }
    crate::backup_runs::tick(&hub.app).await.unwrap();
    assert_eq!(today(&view(&hub, &db).await), 1, "once a day");
    // An agent reads them, without a secret.
    let (_, bot) = connection(&hub, "bot", &["read"], Value::Null).await;
    let shown = tool(&hub, &bot, "get_backups", json!({ "app": db })).await;
    assert_eq!((&shown["on"], &shown["keep_days"], &shown["backups"][0]["outcome"], &shown["backups"][0]["tag"]), (&json!(true), &json!(14), &json!("ok"), &json!(tag)));
    assert!(!shown.to_string().contains("github_pat"), "{shown}");

    // Day two: a database fails. The alert opens, and no old day goes.
    hub.clock(DAY_ONE + 86_400 + 30);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    back_up(&mut ws, &[None, Some("pg_dump of shop ended with exit code 1.")]).await;
    let run = ended(&hub, &db).await;
    assert_eq!((&run["outcome"], &run["message"]), (&json!("failed"), &json!("shop: pg_dump of shop ended with exit code 1.")));
    assert_eq!(open_backup_alerts(&hub), ["web-1; rm -rf /: p/db: the backup failed. shop: pg_dump of shop ended with exit code 1."]);
    hub.tick(DAY_ONE + 86_400 + 31);
    assert_eq!(hub.messages().last().unwrap(), "web-1; rm -rf /: p/db: the backup failed. shop: pg_dump of shop ended with exit code 1.");
    assert_eq!(gh.lock().unwrap().tags.iter().filter(|t| t.starts_with(&prefix) && t.len() == prefix.len() + 10).count(), 15);

    // Back up now, the same day: a database whose file is there gets the time in its name, an unfinished upload goes.
    {
        let mut g = gh.lock().unwrap();
        let today = g.releases.iter_mut().find(|r| r.1.ends_with("2026-12-20")).unwrap();
        today.2 = vec![(900, "postgres.dump.age".into(), "uploaded"), (901, "shop.dump.age".into(), "starter")];
    }
    hub.clock(DAY_ONE + 86_400 + 3723);
    let now = format!("/api/deploy/apps/{db}/backups");
    let (res, asked) = tokio::join!(hub.call("POST", &now, Value::Null), back_up(&mut ws, &[None, None]));
    assert_eq!(res.status(), 202);
    assert_eq!(asked["backup"]["dumps"], json!([{ "database": "postgres", "asset": "postgres.040203.dump.age" }, { "database": "shop", "asset": "shop.dump.age" }]));
    assert!(gh.lock().unwrap().calls.iter().any(|(c, _)| c == "DELETE /repos/acme/backups/releases/assets/901"));
    let run = ended(&hub, &db).await;
    assert_eq!((&run["outcome"], &run["by"]), (&json!("ok"), &json!("admin")));
    assert_eq!(open_backup_alerts(&hub), Vec::<String>::new());
    hub.tick(DAY_ONE + 86_400 + 3724);
    let told = hub.messages();
    assert!(told.iter().any(|m| m.contains("p/db: the backups work again.")), "{told:?}");

    // None worked for 26 hours, two intervals and two more: the safety net opens the alert too.
    let failed = |at: i64| hub.app.conn().execute("INSERT INTO backups (app_id, started, ended, outcome, tag) VALUES (?1, ?2, ?2, 'failed', 'x')", params![db, at]).unwrap();
    failed(DAY_ONE + 2 * 86_400 + 7000);
    hub.clock(DAY_ONE + 2 * 86_400 + 2 * 3600);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    assert_eq!(open_backup_alerts(&hub), Vec::<String>::new(), "25 hours");
    failed(DAY_ONE + 2 * 86_400 + 14_000);
    hub.clock(DAY_ONE + 2 * 86_400 + 4 * 3600);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    assert_eq!(open_backup_alerts(&hub), ["web-1; rm -rf /: p/db: no backup worked for 26 hours."]);
    let summary = hub.json("GET", "/api/servers", Value::Null).await;
    assert!(summary.to_string().contains("\"backup\""), "{summary}");

    // Turned off: its alert goes quietly, nothing is due. The token is never shown, kept in the history or told.
    let off = hub.json("PATCH", &format!("/api/deploy/apps/{db}/backups"), json!({ "on": false, "keep": 30 })).await;
    assert_eq!((&off["on"], &off["keep"], &off["next"]), (&json!(false), &json!(30), &Value::Null));
    assert_eq!(open_backup_alerts(&hub), Vec::<String>::new());
    hub.clock(DAY_ONE + 3 * 86_400 + 60);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    assert_eq!(view(&hub, &db).await["runs"][0]["tag"], "x");
    let stored: String = hub.app.conn().query_row("SELECT group_concat(databases || message || tag, '') FROM backups", [], |r| r.get(0)).unwrap();
    let activity = hub.json("GET", &format!("/api/servers/{server}/deploy/activity"), Value::Null).await;
    assert!(activity.to_string().contains("backups keep 30 days, backups off") && activity.to_string().contains("backup asked"), "{activity}");
    for text in [view(&hub, &db).await.to_string(), hub.log().await.iter().map(Value::to_string).collect(), told.concat(), stored, activity.to_string()] {
        assert!(!text.contains("github_pat"), "{text}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_deployer_gets_no_backup_and_bad_changes_are_refused() {
    let mut hub = hub().await;
    let gh = Arc::new(std::sync::Mutex::new(Gh::default()));
    Arc::get_mut(&mut hub.app).unwrap().github = fake_github(gh.clone());
    let (db, _, _ws) = with_postgres(&hub, "0.5.0").await;
    let path = format!("/api/deploy/apps/{db}/backups");
    assert_eq!(code(hub.call("POST", &path, Value::Null).await).await, "deployer_outdated");
    for keep in [0, 91] {
        assert_eq!(code(hub.call("PATCH", &path, json!({ "keep": keep })).await).await, "invalid_keep");
    }
    for hours in [0, 2, 48] {
        assert_eq!(code(hub.call("PATCH", &path, json!({ "hours": hours })).await).await, "invalid_hours");
    }
    assert_eq!(hub.call("PATCH", &path, json!({ "when": "now" })).await.status(), 400);
    // The daily one says why it did not run, and GitHub was never asked.
    hub.clock(DAY_ONE - 60);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    hub.clock(DAY_ONE + 30);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    let run = ended(&hub, &db).await;
    assert_eq!((&run["outcome"], &run["message"]), (&json!("failed"), &json!("The deployer on this server is too old for backups. Update it with its install command.")));
    assert_eq!(open_backup_alerts(&hub).len(), 1);
    assert!(gh.lock().unwrap().calls.is_empty());
    crate::backup_runs::tick(&hub.app).await.unwrap();
    hub.clock(DAY_ONE + 30 + 3599);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    assert_eq!(view(&hub, &db).await["runs"].as_array().unwrap().len(), 1, "not again at once");
    hub.clock(DAY_ONE + 30 + 3600);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    assert_eq!(view(&hub, &db).await["runs"].as_array().unwrap().len(), 2, "after an hour");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deployer_before_1_0_3_only_names_what_temuku_did_not_make() {
    let mut hub = hub().await;
    let gh = Arc::new(std::sync::Mutex::new(Gh::default()));
    Arc::get_mut(&mut hub.app).unwrap().github = fake_github(gh.clone());
    let (db, _, mut ws) = with_postgres(&hub, "1.0.0").await;
    hub.app.conn().execute("INSERT INTO tenants (app_id, project_id, name, done) VALUES (?, NULL, 'later', 0)", [&db]).unwrap();
    hub.clock(DAY_ONE - 60);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    hub.clock(DAY_ONE + 30);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    // It would refuse the field, so it never gets it; the run names the database without failing, as before.
    let asked = back_up_with(&mut ws, &[None], &["later", "stray", "temuku_restore_test"]).await;
    assert_eq!(asked["backup"].get("others"), None, "{asked}");
    let run = ended(&hub, &db).await;
    assert_eq!((&run["outcome"], &run["message"]), (&json!("ok"), &json!("")));
    assert_eq!(plain(&run["databases"]), json!([
        { "database": "postgres", "asset": "postgres.dump.age", "bytes": 1000 },
        { "database": "stray", "bytes": 0, "note": "Not backed up: Temuku did not make this database." },
    ]));
}

// ---- restores and the weekly test

/// Backup settings, a shared project `infra` with a deployed Postgres `db`, and a project `shop` whose app `web` uses its own
/// database there and its read role, made by an apply.
struct Shop {
    db: String,
    server: String,
    shop: String,
    web: String,
    ws: Option<Agent>,
    password: String,
    ro: String,
    mark: String,
}

async fn shop(hub: &Hub) -> Shop {
    shop_on(hub, crate::VERSION).await
}

async fn shop_on(hub: &Hub, version: &str) -> Shop {
    use super::projects::{applied, named_project, ran, set_env, share};
    hub.json("PUT", "/api/settings/backups", json!({ "repository": "acme/backups", "token": TOKEN })).await;
    let addr = listen(hub).await;
    let (server, token) = super::deploy::server(hub).await;
    let infra = named_project(hub, &server, "infra").await;
    let db = hub.json("POST", &format!("/api/projects/{infra}/apps"), json!({ "name": "db", "managed": "postgres" })).await["id"].as_str().unwrap().to_owned();
    assert_eq!(share(hub, &infra, true).await.status(), 200);
    let mut raw = super::deploy::connect(addr, &token);
    super::projects::deployed(hub, &mut raw, &db, "18-alpine").await;
    let mut ws = Some(raw);
    let shop = named_project(hub, &server, "shop").await;
    let web = hub.json("POST", &format!("/api/projects/{shop}/apps"), json!({ "name": "web", "image": "ghcr.io/acme/shop", "tag": "v1" })).await["id"].as_str().unwrap().to_owned();
    set_env(hub, &web, json!({ "DB": "${infra.db.DATABASE_URL}", "RO": "${infra.db.DATABASE_READ_URL}" })).await;
    let (res, asked) = applied(hub, &mut ws, &shop, None).await;
    assert_eq!(res.status(), 202);
    let text = |key: &str| asked["tenant"][key].as_str().unwrap().to_owned();
    let (password, ro, mark) = (text("password"), text("read_password"), text("mark"));
    ran(hub, &mut ws, &web).await;
    if version != crate::VERSION {
        ws = Some(older(hub, addr, &server, &token, version).await);
    }
    // Backups count as on from here, so the first is due at 03:00.
    hub.clock(DAY_ONE - 60);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    Shop { db, server, shop, web, ws, password, ro, mark }
}

/// The daily backup at `at`, answered as worked, with its files on GitHub as the deployer would have uploaded them.
async fn daily(hub: &Hub, gh: &Arc<std::sync::Mutex<Gh>>, ws: &mut Option<Agent>, db: &str, at: i64) -> Value {
    hub.clock(at);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    let asked = back_up(ws, &[None; 8]).await;
    assert_eq!(ended(hub, db).await["outcome"], "ok");
    let mut g = gh.lock().unwrap();
    let first = g.next;
    let assets: Vec<String> = asked["backup"]["dumps"].as_array().unwrap().iter().map(|d| d["asset"].as_str().unwrap().to_owned()).collect();
    g.next += assets.len() as u64;
    let release = g.releases.iter_mut().find(|r| json!(r.0) == asked["backup"]["release"]).unwrap();
    release.2.extend(assets.into_iter().enumerate().map(|(i, name)| (first + 1 + i as u64, name, "uploaded")));
    asked
}

/// The id on GitHub and the SHA-256 of the file of `database` in the newest backup of the view.
fn uploaded(view: &Value, database: &str) -> (Value, Value) {
    let run = view["runs"].as_array().unwrap().iter().find(|r| r["kind"] == "backup").unwrap();
    let d = run["databases"].as_array().unwrap().iter().find(|d| d["database"] == database).unwrap();
    (d["asset_id"].clone(), d["sha256"].clone())
}

/// Answers the next restore question of the hub with these tables or this error, and returns the question.
async fn restored(ws: &mut Option<Agent>, answer: Result<u64, &str>) -> Value {
    let asked = super::deploy::hear_aside(ws).await;
    assert_eq!(asked["type"], "restore", "{asked}");
    let body = match answer {
        Ok(tables) => json!({ "type": "restore", "ask": asked["ask"], "tables": tables }),
        Err(e) => json!({ "type": "restore", "ask": asked["ask"], "error": e }),
    };
    super::deploy::say(ws.as_mut().unwrap(), body);
    asked
}

#[tokio::test(flavor = "multi_thread")]
async fn restores_into_a_new_database_that_its_project_can_use() {
    use super::projects::psql;
    let mut hub = hub().await;
    let gh = Arc::new(std::sync::Mutex::new(Gh::default()));
    Arc::get_mut(&mut hub.app).unwrap().github = fake_github(gh.clone());
    hub.telegram();
    let Shop { db, server, shop, web, mut ws, password, ro, mark } = shop(&hub).await;
    let asked = daily(&hub, &gh, &mut ws, &db, DAY_ONE + 30).await;
    assert_eq!(asked["backup"]["dumps"], json!([{ "database": "postgres", "asset": "postgres.dump.age" }, { "database": "shop", "asset": "shop.dump.age" }]));
    let before = view(&hub, &db).await;
    // The run keeps the hashed mark of shop's role, never the mark.
    assert_eq!(before["runs"][0]["databases"][1]["mark"], json!(format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(mark.as_bytes()))));
    assert!(!before.to_string().contains(&mark));
    let run = before["runs"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(before["targets"], json!({ "postgres": "postgres_restored_20261219", "shop": "shop_restored_20261219" }));
    assert_eq!((&before["restored"], &before["test"]), (&json!([]), &Value::Null));
    let public = hub.json("GET", "/api/settings/backups", Value::Null).await["public_key"].clone();
    let path = format!("/api/deploy/apps/{db}/backups/restore");
    let restore = |database: &str| hub.call("POST", &path, json!({ "run": run, "database": database }));

    // The file of shop goes into a new database of its role, with the private key for that one job.
    let calls = gh.lock().unwrap().calls.len();
    hub.clock(DAY_ONE + 600);
    let (res, asked) = tokio::join!(restore("shop"), restored(&mut ws, Ok(2)));
    assert_eq!(res.status(), 202);
    let identity = asked["restore"]["identity"].as_str().unwrap().to_owned();
    assert_eq!(json!(identity.parse::<temuku_age::Identity>().unwrap().recipient().to_string()), public);
    // The file by the id that GitHub gave it at the upload, with the SHA-256 that the deployer checks before pg_restore.
    let (shop_file, sha256) = uploaded(&before, "shop");
    assert_eq!(asked["restore"], json!({ "repository": "acme/backups", "asset": shop_file, "token": TOKEN, "identity": identity, "owner": "shop", "mark": mark, "database": "shop_restored_20261219", "sha256": sha256 }));
    assert_eq!(gh.lock().unwrap().calls.len(), calls, "the hub asks GitHub nothing for a restore");
    let done = ended(&hub, &db).await;
    assert_eq!((&done["kind"], &done["outcome"], &done["by"]), (&json!("restore"), &json!("ok"), &json!("admin")));
    assert_eq!(done["databases"], json!([{ "database": "shop", "asset": "shop.dump.age", "bytes": 0, "tables": 2, "restored": "shop_restored_20261219" }]));
    let after = view(&hub, &db).await;
    let copy = after["restored"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(after["restored"], json!([{ "id": copy, "database": "shop_restored_20261219", "project": "shop" }]));
    assert_eq!(after["targets"]["shop"], "shop_restored_20261219_2");

    // Another one that day gets the next name. One that fails keeps nothing and opens no alert.
    let (_, asked) = tokio::join!(restore("shop"), restored(&mut ws, Err("pg_restore ended with exit code 1.")));
    assert_eq!(asked["restore"]["database"], "shop_restored_20261219_2");
    let failed = ended(&hub, &db).await;
    assert_eq!((&failed["outcome"], &failed["message"]), (&json!("failed"), &json!("shop: pg_restore ended with exit code 1.")));
    assert_eq!(view(&hub, &db).await["restored"].as_array().unwrap().len(), 1);
    assert!(open_backup_alerts(&hub).is_empty());

    // `postgres` is restored by the superuser, into a copy that no project can use.
    let (_, asked) = tokio::join!(restore("postgres"), restored(&mut ws, Ok(1)));
    assert_eq!((&asked["restore"]["owner"], asked["restore"].get("mark"), &asked["restore"]["database"]), (&json!("postgres"), None, &json!("postgres_restored_20261219")));
    ended(&hub, &db).await;
    for bad in [json!({ "run": run, "database": "nothere" }), json!({ "run": "x", "database": "shop" }), json!({ "run": "0", "database": "shop" })] {
        assert_eq!(hub.call("POST", &path, bad.clone()).await.status(), 404, "{bad}");
    }
    let tenants = hub.json("GET", &format!("/api/deploy/apps/{db}/tenants"), Value::Null).await;
    let id_of = |name: &str| tenants.as_array().unwrap().iter().find(|t| t["name"] == name).unwrap()["id"].as_str().unwrap().to_owned();
    let (old, postgres_copy) = (id_of("shop"), id_of("postgres_restored_20261219"));
    let use_path = |t: &str| format!("/api/deploy/apps/{db}/tenants/{t}/use");
    assert_eq!(code(hub.call("POST", &use_path(&postgres_copy), json!({ "name": "postgres_restored_20261219" })).await).await, "no_project");
    assert_eq!(code(hub.call("POST", &use_path(&old), json!({ "name": "shop" })).await).await, "in_use");
    assert_eq!(code(hub.call("POST", &use_path(&copy), json!({ "name": "shop" })).await).await, "wrong_name");

    // Used by shop: the role, its passwords and its mark stay, Postgres gives the role its database there, and shop's app
    // waits for the new database name, with the read role too.
    let used = use_path(&copy);
    let (res, asked) = tokio::join!(hub.call("POST", &used, json!({ "name": "shop_restored_20261219" })), psql(&mut ws, None));
    assert_eq!(read(res).await["users"], json!(["shop/web"]));
    assert_eq!(asked["tenant"], json!({ "name": "shop", "password": password, "read_password": ro, "mark": mark, "database": "shop_restored_20261219" }));
    assert_eq!(hub.call("POST", &format!("/api/projects/{shop}/apply"), json!({})).await.status(), 202);
    let env = super::projects::ran(&hub, &mut ws, &web).await;
    assert_eq!(env, json!({ "DB": format!("postgres://shop:{password}@infra-db:5432/shop_restored_20261219"), "RO": format!("postgres://shop_read:{ro}@infra-db:5432/shop_restored_20261219") }));
    let tenants = hub.json("GET", &format!("/api/deploy/apps/{db}/tenants"), Value::Null).await;
    let shown: Vec<String> = tenants.as_array().unwrap().iter().map(|t| format!("{} {} {}", t["name"], t["project"], t["ready"]).replace('"', "")).collect();
    assert_eq!(shown, ["postgres_restored_20261219 null true", "shop null true", "shop_restored_20261219 shop true"]);
    assert_eq!(view(&hub, &db).await["restored"], json!([{ "id": postgres_copy, "database": "postgres_restored_20261219", "project": null }]));

    // The next backup dumps the database that shop uses as its role, and leaves the copy of `postgres` out.
    let asked = daily(&hub, &gh, &mut ws, &db, DAY_ONE + 86_400 + 30).await;
    assert_eq!(asked["backup"]["dumps"], json!([
        { "database": "postgres", "asset": "postgres.dump.age" },
        { "database": "shop", "asset": "shop.dump.age" },
        { "database": "shop_restored_20261219", "asset": "shop_restored_20261219.dump.age", "owner": "shop" },
    ]));

    // The database shop used before is left over, and goes alone: its role owns the one in use. So does the copy.
    let (old_path, copy_path) = (format!("/api/deploy/apps/{db}/tenants/{old}"), format!("/api/deploy/apps/{db}/tenants/{postgres_copy}"));
    let (res, asked) = tokio::join!(hub.call("DELETE", &old_path, json!({ "name": "shop" })), psql(&mut ws, None));
    assert_eq!(res.status(), 204);
    assert_eq!(asked["tenant"], json!({ "name": "shop", "mark": "", "drop": true, "keep_roles": true }));
    let (res, asked) = tokio::join!(hub.call("DELETE", &copy_path, json!({ "name": "postgres_restored_20261219" })), psql(&mut ws, None));
    assert_eq!(res.status(), 204);
    assert_eq!(asked["tenant"], json!({ "name": "postgres", "mark": "", "drop": true, "database": "postgres_restored_20261219", "keep_roles": true }));

    // Neither the private key nor the token is ever shown, kept or told.
    let stored: String = hub.app.conn().query_row("SELECT group_concat(databases || message || tag, '') FROM backups", [], |r| r.get(0)).unwrap();
    let activity = hub.json("GET", &format!("/api/servers/{server}/deploy/activity"), Value::Null).await.to_string();
    assert!(activity.contains(&format!("restore of shop from backup/{}/infra-db-", key8(&hub).await)) && activity.contains("into shop_restored_20261219 asked") && activity.contains("the restored database shop_restored_20261219 is used from now on"), "{activity}");
    let secret = &identity["AGE-SECRET-KEY-1".len()..];
    for text in [view(&hub, &db).await.to_string(), hub.log().await.iter().map(Value::to_string).collect(), hub.messages().concat(), stored, activity] {
        assert!(!text.contains("github_pat") && !text.contains("AGE-SECRET-KEY") && !text.contains(secret), "{text}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tests_the_newest_backup_on_sundays_and_alerts_until_one_works() {
    let mut hub = hub().await;
    let gh = Arc::new(std::sync::Mutex::new(Gh::default()));
    Arc::get_mut(&mut hub.app).unwrap().github = fake_github(gh.clone());
    let Shop { db, mut ws, .. } = shop(&hub).await;
    let tick = |at: i64| {
        hub.clock(at);
        crate::backup_runs::tick(&hub.app)
    };
    let runs = |v: &Value| v["runs"].as_array().unwrap().len();

    // Saturday: a backup and no test.
    daily(&hub, &gh, &mut ws, &db, DAY_ONE + 30).await;
    tick(DAY_ONE + 600).await.unwrap();
    assert_eq!(runs(&view(&hub, &db).await), 1);

    // Sunday, once the backup of the day ended: each database of it goes into a temporary database, one after the other.
    daily(&hub, &gh, &mut ws, &db, DAY_ONE + 86_400 + 30).await;
    tick(DAY_ONE + 86_400 + 90).await.unwrap();
    let first = restored(&mut ws, Ok(3)).await;
    let (file, sha256) = uploaded(&view(&hub, &db).await, "postgres");
    assert_eq!((&first["restore"]["owner"], first["restore"].get("database"), &first["restore"]["asset"], &first["restore"]["sha256"]), (&json!("postgres"), None, &file, &sha256));
    let second = restored(&mut ws, Err("The backup file does not open with the backup key: the age file was changed.")).await;
    // Each in a Postgres of its own, which gets the roles of the same backup first.
    assert_eq!((&second["restore"]["owner"], second["restore"].get("mark"), second["restore"].get("database")), (&json!("shop"), None, None));
    let (roles, sha256) = uploaded(&view(&hub, &db).await, "globals");
    assert_eq!((&first["restore"]["sandbox"], &second["restore"]["sandbox"]), (&json!({ "globals": [roles, sha256] }), &json!({ "globals": [roles, sha256] })));
    let test = ended(&hub, &db).await;
    assert_eq!((&test["kind"], &test["outcome"], &test["by"]), (&json!("test"), &json!("failed"), &Value::Null));
    assert_eq!(test["message"], "shop: The backup file does not open with the backup key: the age file was changed.");
    let alert = "web-1; rm -rf /: infra/db: the weekly restore test failed. shop: The backup file does not open with the backup key: the age file was changed.";
    assert_eq!(open_backup_alerts(&hub), [alert]);
    let shown = view(&hub, &db).await;
    assert_eq!((&shown["test"]["id"], &shown["test"]["outcome"]), (&test["id"], &json!("failed")));
    let (_, bot) = connection(&hub, "bot", &["read"], Value::Null).await;
    let told = tool(&hub, &bot, "get_backups", json!({ "app": db })).await;
    assert_eq!((&told["last_test"]["outcome"], &told["last_test"]["databases"][0]["tables"]), (&json!("failed"), &json!(3)));
    assert!(!told.to_string().contains("AGE-SECRET-KEY") && !told.to_string().contains("github_pat"));
    tick(DAY_ONE + 86_400 + 600).await.unwrap();
    assert_eq!(runs(&view(&hub, &db).await), runs(&shown), "not again at once");
    // Tried again after an hour, and once it worked not until the next Sunday.
    tick(DAY_ONE + 86_400 + 90 + 3600).await.unwrap();
    restored(&mut ws, Ok(3)).await;
    restored(&mut ws, Err("still damaged")).await;
    let test = ended(&hub, &db).await;
    assert_eq!((&test["kind"], &test["message"]), (&json!("test"), &json!("shop: still damaged")));

    // Monday's backup works, and the alert stays: only a test that works resolves it.
    daily(&hub, &gh, &mut ws, &db, DAY_ONE + 2 * 86_400 + 30).await;
    assert_eq!(open_backup_alerts(&hub), [alert]);

    // The next Sunday it works. A database without a table restores to none, and that passes.
    daily(&hub, &gh, &mut ws, &db, DAY_ONE + 8 * 86_400 + 30).await;
    tick(DAY_ONE + 8 * 86_400 + 90).await.unwrap();
    restored(&mut ws, Ok(3)).await;
    restored(&mut ws, Ok(0)).await;
    let test = ended(&hub, &db).await;
    assert_eq!((&test["kind"], &test["outcome"], &test["databases"][1]["tables"]), (&json!("test"), &json!("ok"), &json!(0)));
    assert!(open_backup_alerts(&hub).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn failing_days_never_push_out_the_good_ones() {
    let mut hub = hub().await;
    let gh = Arc::new(std::sync::Mutex::new(Gh::default()));
    Arc::get_mut(&mut hub.app).unwrap().github = fake_github(gh.clone());
    let (db, _, mut ws) = with_postgres(&hub, crate::VERSION).await;
    let prefix = format!("backup/{}/p-db-{db}/", key8(&hub).await);
    // Fourteen days that worked, then thirteen that failed: each has its release, which is made before the upload.
    for day in 1..=27 {
        let tag = format!("{prefix}2026-11-{day:02}");
        let mut g = gh.lock().unwrap();
        g.next += 1;
        let id = g.next;
        g.releases.push((id, tag.clone(), vec![]));
        g.tags.push(tag.clone());
        let at = DAY_ONE - (49 - day) * 86_400;
        let outcome = if day <= 14 { "ok" } else { "failed" };
        hub.app.conn().execute("INSERT INTO backups (app_id, started, ended, outcome, tag) VALUES (?, ?, ?, ?, ?)", params![db, at, at, outcome, tag]).unwrap();
    }
    hub.clock(DAY_ONE - 60);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    hub.clock(DAY_ONE + 30);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    back_up(&mut ws, &[None]).await;
    assert_eq!(ended(&hub, &db).await["outcome"], "ok");
    // With today, 15 days worked: only the oldest of them goes. The failed days stay until 14 newer days worked.
    let g = gh.lock().unwrap();
    let dates: Vec<&str> = g.tags.iter().filter_map(|t| t.strip_prefix(&prefix)).collect();
    assert_eq!((dates.len(), dates.contains(&"2026-11-01"), dates.contains(&"2026-11-02"), dates.contains(&"2026-11-27")), (27, false, true, true));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_temuku_did_not_make_is_backed_up_alerts_and_restores_by_hand() {
    let mut hub = hub().await;
    let gh = Arc::new(std::sync::Mutex::new(Gh::default()));
    Arc::get_mut(&mut hub.app).unwrap().github = fake_github(gh.clone());
    let Shop { db, mut ws, .. } = shop(&hub).await;
    let path = format!("/api/deploy/apps/{db}/backups");

    // Saturday: it goes into the release of the day as its owner, with its size and no note.
    hub.clock(DAY_ONE + 30);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    assert_eq!(back_up_with(&mut ws, &[None; 3], &["legacy"]).await["backup"]["others"], "");
    let run = ended(&hub, &db).await;
    assert_eq!(run["outcome"], "ok");
    assert_eq!(plain(&run["databases"])[3], json!({ "database": "legacy", "asset": "legacy.dump.age", "bytes": 1000, "owner": "keeper", "foreign": true }));
    // Temuku keeps no role of it, so the page cannot restore it and says how to by hand.
    let refused = read(hub.call("POST", &format!("{path}/restore"), json!({ "run": run["id"], "database": "legacy" })).await).await;
    let message = refused["error"]["message"].as_str().unwrap_or_default();
    assert_eq!(refused["error"]["code"], "restore_by_hand", "{refused}");
    assert!(message.contains("download legacy.dump.age from the release backup/") && message.contains("age -d -i key.txt -o legacy.dump legacy.dump.age") && message.contains("owned by keeper"), "{message}");

    // Back up now the same day: every other database gets the time, an unfinished upload of one goes first. One that
    // fails, as when row-level security keeps rows from its owner, fails the run and opens the alert like any other.
    {
        let mut g = gh.lock().unwrap();
        let today = g.releases.iter_mut().find(|r| r.1.ends_with("2026-12-19")).unwrap();
        today.2 = vec![(900, "postgres.dump.age".into(), "uploaded"), (901, "legacy.040203.dump.age".into(), "starter")];
    }
    hub.clock(DAY_ONE + 3723);
    let why = "pg_dump of legacy ended with exit code 1. pg_dump: error: query would be affected by row-level security policy for table \"t\"";
    let errors = [None, None, Some(why)];
    let (res, asked) = tokio::join!(hub.call("POST", &path, Value::Null), back_up_with(&mut ws, &errors, &["legacy"]));
    assert_eq!((res.status().as_u16(), &asked["backup"]["others"]), (202, &json!(".040203")));
    assert!(gh.lock().unwrap().calls.iter().any(|(c, _)| c == "DELETE /repos/acme/backups/releases/assets/901"));
    let run = ended(&hub, &db).await;
    assert_eq!((&run["outcome"], &run["message"]), (&json!("failed"), &json!(format!("legacy: {why}"))));
    assert_eq!(run["databases"][3], json!({ "database": "legacy", "asset": "legacy.040203.dump.age", "bytes": 1000, "error": why, "owner": "keeper", "foreign": true }));
    assert_eq!(open_backup_alerts(&hub), [format!("web-1; rm -rf /: infra/db: the backup failed. legacy: {why}")]);

    // Sunday: it is backed up again, and the weekly test restores it like any other, because its roles come along.
    hub.clock(DAY_ONE + 86_400 + 30);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    back_up_with(&mut ws, &[None; 3], &["legacy"]).await;
    assert_eq!(ended(&hub, &db).await["outcome"], "ok");
    assert!(open_backup_alerts(&hub).is_empty());
    hub.clock(DAY_ONE + 86_400 + 90);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    restored(&mut ws, Ok(3)).await;
    restored(&mut ws, Ok(2)).await;
    assert_eq!(restored(&mut ws, Ok(5)).await["restore"]["owner"], "keeper");
    let test = ended(&hub, &db).await;
    assert_eq!((&test["kind"], &test["outcome"]), (&json!("test"), &json!("ok")));
    assert_eq!(test["databases"], json!([
        { "database": "postgres", "asset": "postgres.dump.age", "bytes": 0, "tables": 3 },
        { "database": "shop", "asset": "shop.dump.age", "bytes": 0, "tables": 2 },
        { "database": "legacy", "asset": "legacy.dump.age", "bytes": 0, "tables": 5 },
    ]));
}

/// Sets `key` of `database` in the newest backup run, or removes it with Null.
fn change_run(hub: &Hub, db: &str, database: &str, key: &str, value: Value) {
    let conn = hub.app.conn();
    let (id, text): (String, String) = conn.query_row("SELECT id, databases FROM backups WHERE app_id = ? AND kind = 'backup' ORDER BY started DESC, rowid DESC LIMIT 1", [db], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    let mut databases: Value = serde_json::from_str(&text).unwrap();
    let d = databases.as_array_mut().unwrap().iter_mut().find(|d| d["database"] == database).unwrap().as_object_mut().unwrap();
    match value {
        Value::Null => drop(d.remove(key)),
        value => drop(d.insert(key.into(), value)),
    }
    conn.execute("UPDATE backups SET databases = ? WHERE id = ?", params![databases.to_string(), id]).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_without_its_checksum_or_for_another_role_is_never_restored() {
    let mut hub = hub().await;
    let gh = Arc::new(std::sync::Mutex::new(Gh::default()));
    Arc::get_mut(&mut hub.app).unwrap().github = fake_github(gh.clone());
    // A deployer before 1.5.0 tests in the real Postgres, where the role matters.
    let Shop { db, mut ws, .. } = shop_on(&hub, "1.4.0").await;
    let path = format!("/api/deploy/apps/{db}/backups/restore");
    let newest = |v: &Value| v["runs"].as_array().unwrap().iter().find(|r| r["kind"] == "backup").unwrap()["id"].clone();

    // A role named shop that is not the one the backup was made with, like that of a later project of the same name, never
    // gets the copy: the restore is refused, and the weekly test leaves that database out with a note, without an alert.
    daily(&hub, &gh, &mut ws, &db, DAY_ONE + 30).await;
    change_run(&hub, &db, "shop", "mark", json!("0".repeat(64)));
    let run = newest(&view(&hub, &db).await);
    assert_eq!(code(hub.call("POST", &path, json!({ "run": run, "database": "shop" })).await).await, "role_gone");
    daily(&hub, &gh, &mut ws, &db, DAY_ONE + 86_400 + 30).await;
    change_run(&hub, &db, "shop", "mark", Value::Null);
    hub.clock(DAY_ONE + 86_400 + 90);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    assert_eq!(restored(&mut ws, Ok(3)).await["restore"]["owner"], "postgres");
    let test = ended(&hub, &db).await;
    assert_eq!((&test["kind"], &test["outcome"]), (&json!("test"), &json!("ok")));
    assert_eq!(test["databases"][1], json!({ "database": "shop", "asset": "shop.dump.age", "bytes": 0, "note": "Not tested: the role shop that owned it was dropped, or its name now belongs to another project." }));
    assert!(open_backup_alerts(&hub).is_empty());

    // A file whose SHA-256 the hub does not have cannot be told from one put in its place: no restore, and the weekly test
    // fails with the alert.
    daily(&hub, &gh, &mut ws, &db, DAY_ONE + 8 * 86_400 + 30).await;
    change_run(&hub, &db, "postgres", "sha256", Value::Null);
    let run = newest(&view(&hub, &db).await);
    assert_eq!(code(hub.call("POST", &path, json!({ "run": run, "database": "postgres" })).await).await, "no_checksum");
    hub.clock(DAY_ONE + 8 * 86_400 + 90);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    let test = ended(&hub, &db).await;
    assert_eq!((&test["kind"], &test["outcome"]), (&json!("test"), &json!("failed")));
    assert!(test["message"].as_str().unwrap().starts_with("This backup holds no checksum of its files"), "{test}");
    assert_eq!(open_backup_alerts(&hub).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restore_that_nobody_saw_end_leaves_its_database_over() {
    use super::projects::psql;
    let mut hub = hub().await;
    let gh = Arc::new(std::sync::Mutex::new(Gh::default()));
    Arc::get_mut(&mut hub.app).unwrap().github = fake_github(gh.clone());
    let Shop { db, mut ws, .. } = shop(&hub).await;
    daily(&hub, &gh, &mut ws, &db, DAY_ONE + 30).await;
    let run = view(&hub, &db).await["runs"][0]["id"].clone();
    let path = format!("/api/deploy/apps/{db}/backups/restore");
    let copy = |hub: &Hub| {
        let tenants = hub.app.conn().prepare("SELECT id, project_id IS NULL, done >= version FROM tenants WHERE name = 'shop_restored_20261219'").unwrap().query_row([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?, r.get::<_, bool>(2)?))).ok();
        tenants
    };

    // The hub restarts while the deployer restores: the run failed, and the new database stays as left over, not ready.
    let (res, _) = tokio::join!(hub.call("POST", &path, json!({ "run": run, "database": "shop" })), super::deploy::hear_aside(&mut ws));
    assert_eq!(res.status(), 202);
    crate::backup_runs::restarted(&hub.app).unwrap();
    let done = view(&hub, &db).await["runs"][0].clone();
    assert_eq!((&done["outcome"], &done["message"]), (&json!("failed"), &json!("The hub restarted during the restore. Its new database is left over: drop it under Other projects when it is not needed.")));
    let (tenant, left_over, ready) = copy(&hub).unwrap();
    assert!(left_over && !ready);
    // An admin drops it by its name.
    let drop_path = format!("/api/deploy/apps/{db}/tenants/{tenant}");
    let (res, asked) = tokio::join!(hub.call("DELETE", &drop_path, json!({ "name": "shop_restored_20261219" })), psql(&mut ws, None));
    assert_eq!(res.status(), 204);
    assert_eq!(asked["tenant"]["database"], "shop_restored_20261219");
    assert_eq!(copy(&hub), None);

    // The deployer goes away during a restore: nobody knows whether it finished, so the database stays as left over too.
    let (res, _) = tokio::join!(hub.call("POST", &path, json!({ "run": run, "database": "shop" })), super::deploy::hear_aside(&mut ws));
    assert_eq!(res.status(), 202);
    drop(ws.take());
    let done = ended(&hub, &db).await;
    assert!(done["message"].as_str().unwrap().contains("lost its connection") && done["message"].as_str().unwrap().ends_with("The database shop_restored_20261219 is left over: drop it under Other projects when it is not needed."), "{done}");
    let (_, left_over, ready) = copy(&hub).unwrap();
    assert!(left_over && !ready);
}

// ---- through the GitHub App

/// Made for these tests only (openssl genrsa 2048); it opens nothing.
const APP_KEY: &str = include_str!("github_app_key.pem");

type Asked = Arc<std::sync::Mutex<Vec<(String, String, Value)>>>;

/// Whether `token` is a JWT of the App 7.
fn app_jwt(token: &str) -> bool {
    let claims = token.split('.').nth(1).and_then(crate::oauth::unbase64).and_then(|c| serde_json::from_slice::<Value>(&c).ok());
    token.split('.').count() == 3 && claims.is_some_and(|c| c["iss"] == "7")
}

/// GitHub as the App flow sees it, then the releases of `fake_github`. The App 7 is `temuku-backups-hub`; its installation
/// 70 reaches acme/backups (private) and acme/open (public); any other installation is one of another App.
fn fake_app_github(gh: Arc<std::sync::Mutex<Gh>>, asked: Asked) -> crate::backups::GitHub {
    let releases = fake_github(gh);
    Box::new(move |method, path, token, body| {
        let mut log = asked.lock().unwrap();
        log.push((format!("{method} {path}"), token.into(), body.cloned().unwrap_or(Value::Null)));
        Ok(match (method, path) {
            ("POST", "/app-manifests/good-code/conversions") if token.is_empty() => {
                (201, json!({ "id": 7, "slug": "temuku-backups-hub", "pem": APP_KEY, "client_id": "Iv1.abc", "client_secret": "cs_secret", "webhook_secret": "wh_secret" }))
            }
            ("POST", p) if p.starts_with("/app-manifests/") => (404, Value::Null),
            ("GET", "/app/installations/70") if app_jwt(token) => (200, json!({ "id": 70 })),
            ("GET", p) if p.starts_with("/app/installations/") => (404, Value::Null),
            ("POST", "/app/installations/70/access_tokens") if app_jwt(token) => (201, json!({ "token": format!("ghs_minted{}", log.len()), "expires_at": "2026-12-19T04:00:00Z" })),
            ("GET", "/installation/repositories?per_page=100") if token.starts_with("ghs_minted") => (200, json!({ "repositories": [
                { "full_name": "acme/backups", "private": true }, { "full_name": "acme/open", "private": false }, { "full_name": "../x", "private": true },
            ] })),
            ("DELETE", "/app/installations/70") if app_jwt(token) => (204, Value::Null),
            _ => {
                drop(log);
                return releases(method, path, token, body);
            }
        })
    })
}

async fn app_hub() -> (Hub, Arc<std::sync::Mutex<Gh>>, Asked) {
    let mut hub = hub().await;
    let (gh, asked) = (Arc::new(std::sync::Mutex::new(Gh::default())), Asked::default());
    Arc::get_mut(&mut hub.app).unwrap().github = fake_app_github(gh.clone(), asked.clone());
    (hub, gh, asked)
}

/// Makes and installs the App as the web app does after each return from GitHub.
async fn connect_app(hub: &Hub) -> Value {
    let started = hub.json("POST", "/api/settings/backups/github/start", json!({})).await;
    hub.json("POST", "/api/settings/backups/github/created", json!({ "code": "good-code", "state": started["state"] })).await;
    hub.json("POST", "/api/settings/backups/github/installed", json!({ "installation_id": 70 })).await
}

#[tokio::test]
async fn connects_through_a_github_app_without_a_token() {
    let (hub, _, asked) = app_hub().await;
    hub.telegram();
    let installed = |body: Value| hub.call("POST", "/api/settings/backups/github/installed", body);
    assert_eq!(code(installed(json!({ "installation_id": 70 })).await).await, "no_github_app", "an App made here comes first");

    let started = hub.json("POST", "/api/settings/backups/github/start", json!({})).await;
    let state = started["state"].as_str().unwrap();
    assert!(state.len() == 64 && state.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(started["url"], json!(format!("https://github.com/settings/apps/new?state={state}")));
    let manifest: Value = serde_json::from_str(started["manifest"].as_str().unwrap()).unwrap();
    let name = manifest["name"].as_str().unwrap();
    assert!(name.starts_with("Temuku backups ") && name.len() <= 34, "{name}");
    assert_eq!(manifest, json!({
        "name": name, "url": "https://temuku.test", "public": false, "setup_on_update": true,
        "redirect_url": "https://temuku.test/settings?section=backups&github=created",
        "setup_url": "https://temuku.test/settings?section=backups&github=installed",
        "default_permissions": { "contents": "write", "metadata": "read" }, "default_events": [],
        "hook_attributes": { "url": "https://temuku.test", "active": false },
    }));
    let org = hub.json("POST", "/api/settings/backups/github/start", json!({ "organization": "acme" })).await;
    assert!(org["url"].as_str().unwrap().starts_with("https://github.com/organizations/acme/settings/apps/new?state="));
    assert_eq!(code(hub.call("POST", "/api/settings/backups/github/start", json!({ "organization": "acme/x" })).await).await, "invalid_organization");

    let made = hub.json("POST", "/api/settings/backups/github/created", json!({ "code": "good-code", "state": state })).await;
    assert_eq!(code(installed(json!({})).await).await, "not_installed", "nothing to list before GitHub installed it");
    assert_eq!(made, json!({ "install_url": "https://github.com/apps/temuku-backups-hub/installations/new" }));
    assert_eq!(code(hub.call("POST", "/api/settings/backups/github/start", json!({})).await).await, "github_app_exists");
    let sealed: Vec<u8> = hub.app.conn().query_row("SELECT backup_app_key FROM settings", [], |r| r.get(0)).unwrap();
    assert!(!String::from_utf8_lossy(&sealed).contains("PRIVATE KEY"));

    // Somebody else's installation, sent in a link, is not one of this App.
    assert_eq!(code(installed(json!({ "installation_id": 666 })).await).await, "foreign_installation");
    assert_eq!(code(installed(json!({ "installation_id": 70, "repository": "acme/open" })).await).await, "public_repository");
    assert_eq!(code(installed(json!({ "installation_id": 70, "repository": "acme/else" })).await).await, "repository_not_found");
    assert!(!hub.json("GET", "/api/settings/backups", Value::Null).await["set"].as_bool().unwrap());

    // The only private repository is taken at once.
    let done = hub.json("POST", "/api/settings/backups/github/installed", json!({ "installation_id": 70 })).await;
    assert_eq!(done["repositories"], json!([{ "full_name": "acme/backups", "private": true }, { "full_name": "acme/open", "private": false }]));
    let settings = &done["settings"];
    assert_eq!((&settings["set"], &settings["repository"], &settings["app"], &settings["via_app"]), (&json!(true), &json!("acme/backups"), &json!("temuku-backups-hub"), &json!(true)));
    assert!(settings["public_key"].as_str().unwrap().starts_with("age1"));
    let listed = asked.lock().unwrap().iter().find(|(call, ..)| call == "POST /app/installations/70/access_tokens").unwrap().2.clone();
    assert_eq!(listed, json!({ "permissions": { "metadata": "read" } }), "listing needs no more");
    assert_eq!(hub.messages(), [
        "Backups: the GitHub App temuku-backups-hub was made (by admin)",
        "Backups: they now go to the GitHub repository acme/backups through the GitHub App (by admin)",
    ]);

    // Later the list comes again from the kept installation, and another pick is taken without GitHub's return.
    let again = hub.json("POST", "/api/settings/backups/github/installed", json!({})).await;
    assert_eq!((&again["repositories"], &again["settings"]["repository"]), (&done["repositories"], &json!("acme/backups")));
    assert_eq!(hub.messages().len(), 2, "listing changes nothing");
    assert_eq!(code(installed(json!({ "repository": "acme/open" })).await).await, "public_repository");
    let picked = hub.json("POST", "/api/settings/backups/github/installed", json!({ "repository": "acme/backups" })).await;
    assert_eq!(picked["settings"]["repository"], "acme/backups");

    // Neither the private key nor GitHub's secrets are in any answer.
    let (_, token) = connection(&hub, "bot", &["read"], Value::Null).await;
    let shown = tool(&hub, &token, "get_backups", json!({})).await;
    assert_eq!(shown, json!({ "set": true, "repository": "acme/backups", "public_key": settings["public_key"], "hub": null }));
    let middle = APP_KEY.lines().nth(5).unwrap();
    for answer in [made, done.clone(), hub.json("GET", "/api/settings/backups", Value::Null).await, hub.json("GET", "/api/settings", Value::Null).await, shown] {
        let text = answer.to_string();
        assert!(!text.contains("PRIVATE KEY") && !text.contains(middle) && !text.contains("cs_secret") && !text.contains("wh_secret"), "{text}");
    }

    // Disconnected: uninstalled, forgotten, and the owner is told where to delete the App.
    let gone = hub.json("DELETE", "/api/settings/backups/github", Value::Null).await;
    assert_eq!(gone["app_url"], "https://github.com/settings/apps/temuku-backups-hub");
    assert_eq!((&gone["settings"]["set"], &gone["settings"]["app"]), (&json!(false), &Value::Null));
    assert!(asked.lock().unwrap().iter().any(|(call, token, _)| call == "DELETE /app/installations/70" && app_jwt(token)));
    let key: Option<Vec<u8>> = hub.app.conn().query_row("SELECT backup_app_key FROM settings", [], |r| r.get(0)).unwrap();
    assert!(key.is_none());
    assert_eq!(code(hub.call("DELETE", "/api/settings/backups/github", Value::Null).await).await, "no_github_app");
}

async fn created(hub: &Hub, state: &str) -> Response<Body> {
    hub.call("POST", "/api/settings/backups/github/created", json!({ "code": "good-code", "state": state })).await
}

#[tokio::test]
async fn the_answer_of_github_counts_once_for_its_admin_within_10_minutes() {
    let (hub, _, _) = app_hub().await;
    let start = || hub.json("POST", "/api/settings/backups/github/start", json!({}));
    assert_eq!(code(created(&hub, &"0".repeat(64)).await).await, "github_state", "forged");

    let (_, other) = hub.join("ada", "admin", &[], &[]).await;
    let state = start().await["state"].as_str().unwrap().to_owned();
    assert_eq!(code(created(&other, &state).await).await, "github_state", "another admin");
    assert_eq!(code(created(&hub, &state).await).await, "github_state", "used once, also when refused");

    hub.clock(10_000);
    let state = start().await["state"].as_str().unwrap().to_owned();
    hub.clock(10_600);
    assert_eq!(code(created(&hub, &state).await).await, "github_state", "expired");

    let state = start().await["state"].as_str().unwrap().to_owned();
    hub.clock(11_199);
    assert_eq!(created(&hub, &state).await.status(), 200);
    assert_eq!(code(created(&hub, &state).await).await, "github_state", "replayed");
    // A code that GitHub does not know any more makes nothing.
    hub.json("DELETE", "/api/settings/backups/github", Value::Null).await;
    let state = start().await["state"].as_str().unwrap().to_owned();
    let res = hub.call("POST", "/api/settings/backups/github/created", json!({ "code": "old-code", "state": state })).await;
    assert_eq!((res.status(), code(res).await), (StatusCode::BAD_GATEWAY, "github_failed".to_string()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_through_the_app_gets_a_token_made_for_it() {
    let (hub, gh, asked) = app_hub().await;
    let (db, _, mut ws) = with_postgres(&hub, crate::VERSION).await;
    connect_app(&hub).await;
    let token: Option<Vec<u8>> = hub.app.conn().query_row("SELECT backup_token FROM settings", [], |r| r.get(0)).unwrap();
    assert!(token.is_none(), "the token saved before is dropped");
    let minted = |asked: &Asked| asked.lock().unwrap().iter().filter(|(call, ..)| call == "POST /app/installations/70/access_tokens").map(|(.., body)| body.clone()).collect::<Vec<_>>();
    let before = minted(&asked).len();

    hub.clock(DAY_ONE - 60);
    crate::backup_runs::tick(&hub.app).await.unwrap();
    let backup = daily(&hub, &gh, &mut ws, &db, DAY_ONE + 30).await;
    let sent = backup["backup"]["token"].as_str().unwrap().to_owned();
    assert!(sent.starts_with("ghs_minted"), "{sent}");
    let write = json!({ "repositories": ["backups"], "permissions": { "contents": "write" } });
    // One for the release and the upload, a new one for deleting old days.
    assert_eq!(minted(&asked)[before..], [write.clone(), write]);
    let calls = gh.lock().unwrap().calls.clone();
    assert!(calls.iter().any(|(_, t)| *t == sent) && calls.iter().all(|(_, t)| t.starts_with("ghs_minted")), "{calls:?}");

    // A restore downloads only, with a token of its own.
    let run = view(&hub, &db).await["runs"][0]["id"].as_str().unwrap().to_owned();
    let path = format!("/api/deploy/apps/{db}/backups/restore");
    let (res, restore) = tokio::join!(hub.call("POST", &path, json!({ "run": run, "database": "postgres" })), restored(&mut ws, Ok(2)));
    assert_eq!(res.status(), 202);
    let used = restore["restore"]["token"].as_str().unwrap();
    assert!(used.starts_with("ghs_minted") && used != sent);
    assert_eq!(minted(&asked).last().unwrap(), &json!({ "repositories": ["backups"], "permissions": { "contents": "read" } }));
    ended(&hub, &db).await;

    // No token of an hour is kept, nor shown.
    let text = format!("{}{}", view(&hub, &db).await, hub.json("GET", "/api/settings/backups", Value::Null).await);
    assert!(!text.contains("ghs_") && !text.contains("PRIVATE KEY"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_deployer_gets_no_token_of_the_app() {
    let (hub, gh, _) = app_hub().await;
    let (db, _, _ws) = with_postgres(&hub, "0.7.1").await;
    connect_app(&hub).await;
    let res = hub.call("POST", &format!("/api/deploy/apps/{db}/backups"), Value::Null).await;
    assert_eq!(code(res).await, "deployer_outdated");
    assert!(gh.lock().unwrap().calls.is_empty());
}

// ---- the second copy in a bucket

type Copies = Arc<std::sync::Mutex<Vec<(String, usize)>>>;

/// Keeps `BUCKET/PREFIX/ASSET` and the size of each object, and refuses what the text says.
fn fake_bucket(copies: Copies, refuse: Arc<std::sync::Mutex<Option<&'static str>>>) -> crate::bucket::Put {
    Box::new(move |b, asset, body, size, sha256| {
        assert_eq!((b.access_key.as_str(), b.secret_key.as_str(), b.endpoint.as_str()), ("key-id", "s3cret/key+x=", "https://abc.r2.cloudflarestorage.com"));
        let mut bytes = vec![];
        body.read_to_end(&mut bytes).unwrap();
        assert_eq!((bytes.len() as u64, format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&bytes))), (size, sha256.to_string()));
        if let Some(why) = *refuse.lock().unwrap() {
            return Err(why.into());
        }
        let name = format!("{}/{}/{asset}", b.name, b.prefix);
        let mut all = copies.lock().unwrap();
        assert!(!all.iter().any(|(n, _)| *n == name), "{name} was written twice");
        all.push((name, bytes.len()));
        Ok(())
    })
}

fn bucket_body() -> Value {
    json!({ "endpoint": "https://ABC.r2.cloudflarestorage.com/", "name": "temuku", "access_key": " key-id ", "secret_key": "s3cret/key+x=" })
}

#[tokio::test]
async fn a_bucket_is_saved_once_a_file_could_be_written() {
    let mut hub = hub().await;
    let (copies, refuse) = (Copies::default(), Arc::new(std::sync::Mutex::new(Some("There is no bucket of that name at this endpoint. Check both."))));
    Arc::get_mut(&mut hub.app).unwrap().bucket = fake_bucket(copies.clone(), refuse.clone());
    hub.telegram();
    let path = "/api/settings/bucket";
    let unset = json!({ "set": false, "endpoint": "", "region": "auto", "name": "", "error": "", "worked_at": null });
    assert_eq!(hub.json("GET", path, Value::Null).await, unset);
    let with = |key: &str, value: Value| {
        let mut body = bucket_body();
        body[key] = value;
        hub.call("PUT", path, body)
    };
    for (key, value, expected) in [
        ("endpoint", json!("http://abc.r2.cloudflarestorage.com"), "invalid_endpoint"),
        ("endpoint", json!("https://abc.r2.cloudflarestorage.com/temuku"), "invalid_endpoint"),
        ("endpoint", json!("https://127.0.0.1"), "invalid_endpoint"),
        ("name", json!("a/b"), "invalid_bucket"),
        ("secret_key", json!(""), "missing_keys"),
    ] {
        assert_eq!(code(with(key, value.clone()).await).await, expected, "{key} {value}");
    }
    let res = read(hub.call("PUT", path, bucket_body()).await).await;
    assert_eq!(res["error"], json!({ "code": "bucket_refused", "message": "Nothing was saved. There is no bucket of that name at this endpoint. Check both." }));
    assert_eq!(hub.json("GET", path, Value::Null).await, unset);

    *refuse.lock().unwrap() = None;
    let set = json!({ "set": true, "endpoint": "https://abc.r2.cloudflarestorage.com", "region": "auto", "name": "temuku", "error": "", "worked_at": null });
    assert_eq!(hub.json("PUT", path, bucket_body()).await, set);
    // Without the keys the saved ones stay, and each test has a name of its own, because the one before is locked.
    assert_eq!(hub.json("PUT", path, json!({ "endpoint": "https://abc.r2.cloudflarestorage.com", "region": "", "name": "temuku", "access_key": "" })).await, set);
    assert!(copies.lock().unwrap().len() == 2 && copies.lock().unwrap().iter().all(|(n, _)| n.starts_with("temuku/temuku-test/")));
    let (access, secret): (Vec<u8>, Vec<u8>) = hub.app.conn().query_row("SELECT bucket_access_key, bucket_secret_key FROM settings", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert!(!String::from_utf8_lossy(&access).contains("key-id") && !String::from_utf8_lossy(&secret).contains("s3cret"));
    let (_, viewer) = hub.join("vera", "viewer", &[], &[]).await;
    assert_eq!(viewer.call("GET", path, Value::Null).await.status(), 403);
    assert_eq!(hub.call("DELETE", path, Value::Null).await.status(), 204);
    assert_eq!(hub.json("GET", path, Value::Null).await, unset);
    assert_eq!(hub.messages().last().unwrap(), "Backups: no second copy goes to a bucket any more (by admin)");
    let audit = hub.json("GET", "/api/audit", Value::Null).await;
    let what: Vec<&str> = audit.as_array().unwrap().iter().filter_map(|a| a["what"].as_str()).filter(|w| w.contains("bucket")).collect();
    assert_eq!(what, ["removed the backup bucket", "changed the backup bucket", "changed the backup bucket"]);
    assert!(!hub.messages().concat().contains("s3cret") && !audit.to_string().contains("s3cret"));
}

/// Answers the next backup of volumes, Redis or databases as `answer` says for each file.
async fn copied(ws: &mut Option<Agent>, answer: impl Fn(&str) -> Value) -> Value {
    let asked = super::deploy::hear_aside(ws).await;
    let (kind, list) = match asked["type"].as_str().unwrap() {
        "backup" => ("dumps", asked["backup"]["dumps"].as_array().unwrap().iter().map(|d| d["database"].clone()).collect::<Vec<_>>()),
        _ => ("files", asked["archive"]["volumes"].as_array().map_or(vec![json!("redis")], |v| v.iter().map(|v| v["name"].clone()).collect())),
    };
    let files: Vec<Value> = list
        .iter()
        .map(|name| {
            let mut d = json!({ "database": name, "bytes": 1000, "asset_id": 77, "sha256": "7".repeat(64) });
            d.as_object_mut().unwrap().extend(answer(name.as_str().unwrap()).as_object().unwrap().clone());
            d
        })
        .collect();
    super::deploy::say(ws.as_mut().unwrap(), json!({ "type": asked["type"], "ask": asked["ask"], kind: files }));
    asked
}

#[tokio::test(flavor = "multi_thread")]
async fn copies_go_to_the_bucket_and_alert_only_after_a_day() {
    let mut hub = hub().await;
    let gh = Arc::new(std::sync::Mutex::new(Gh::default()));
    let down = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (github, off) = (fake_github(gh.clone()), down.clone());
    let app = Arc::get_mut(&mut hub.app).unwrap();
    app.github = Box::new(move |method, path, token, body| if off.load(Ordering::Relaxed) { Ok((503, Value::Null)) } else { github(method, path, token, body) });
    app.bucket = fake_bucket(Copies::default(), Arc::default());
    let (db, _, mut ws) = with_postgres(&hub, crate::VERSION).await;
    hub.json("PUT", "/api/settings/bucket", bucket_body()).await;
    let tick = |at: i64| {
        hub.clock(at);
        crate::backup_runs::tick(&hub.app)
    };
    let bucket = async || {
        let b = hub.json("GET", "/api/settings/bucket", Value::Null).await;
        (b["error"].as_str().unwrap().to_owned(), b["worked_at"].clone())
    };
    tick(DAY_ONE - 60).await.unwrap();
    tick(DAY_ONE).await.unwrap();
    let asked = copied(&mut ws, |_| json!({})).await;
    let tag = format!("backup/{}/p-db-{db}/2026-12-19", key8(&hub).await);
    assert_eq!(asked["backup"]["copy"], json!({ "endpoint": "https://abc.r2.cloudflarestorage.com", "region": "auto", "name": "temuku", "access_key": "key-id", "secret_key": "s3cret/key+x=", "prefix": tag }));
    assert_eq!(ended(&hub, &db).await["outcome"], "ok");
    assert_eq!(bucket().await, (String::new(), json!(DAY_ONE)));

    // The copies fail from 09:00: the backups work all the same, and the alert waits for a whole day of it.
    let why = "The bucket answered with HTTP 503.";
    for n in 1..=5 {
        let at = DAY_ONE + n * 6 * 3600;
        tick(at).await.unwrap();
        let asked = copied(&mut ws, |_| json!({ "copy_error": why })).await;
        // The names of the day may be in the bucket already, whatever GitHub has.
        let first = n % 4 == 0;
        assert_eq!(asked["backup"]["dumps"][0]["asset"] == "postgres.dump.age", first, "{asked}");
        assert_eq!(asked["backup"]["globals"] == "globals.sql.age", first);
        let run = ended(&hub, &db).await;
        assert_eq!((&run["outcome"], &run["databases"][0]["copy_error"]), (&json!("ok"), &json!(why)));
        assert_eq!(bucket().await, (why.to_string(), json!(DAY_ONE)));
        let alerts = open_backup_alerts(&hub);
        assert_eq!(alerts.len(), usize::from(n == 5), "{n}: {alerts:?}");
    }
    assert!(open_backup_alerts(&hub)[0].ends_with("the copies in the bucket fail for a day. postgres: The bucket answered with HTTP 503."));
    let at = DAY_ONE + 6 * 6 * 3600;
    // The weekly test of Sunday comes first.
    tick(at - 60).await.unwrap();
    restored(&mut ws, Ok(3)).await;
    ended(&hub, &db).await;
    tick(at).await.unwrap();
    copied(&mut ws, |_| json!({})).await;
    ended(&hub, &db).await;
    assert!(open_backup_alerts(&hub).is_empty());
    assert_eq!(bucket().await, (String::new(), json!(at)));

    // GitHub is away: the files go to the bucket alone, which still is a failure, and it is tried again.
    down.store(true, Ordering::Relaxed);
    tick(at + 6 * 3600).await.unwrap();
    let asked = copied(&mut ws, |_| json!({ "bytes": 0, "asset_id": null, "sha256": null, "error": "GitHub made no release for it. The copy in the bucket worked." })).await;
    assert_eq!((&asked["backup"]["release"], &asked["backup"]["dumps"][0]["asset"]), (&json!(0), &json!("postgres.210000.dump.age")));
    let run = ended(&hub, &db).await;
    assert_eq!((&run["outcome"], &run["message"]), (&json!("failed"), &json!("GitHub answered with HTTP 503. The next backup tries again. What the deployer could back up is in the bucket only.")));
    assert_eq!(bucket().await, (String::new(), json!(at + 6 * 3600)));
    for text in [view(&hub, &db).await.to_string(), hub.json("GET", "/api/settings/bucket", Value::Null).await.to_string()] {
        assert!(!text.contains("s3cret") && !text.contains("key-id"), "{text}");
    }
}

// ---- volumes and Redis

#[tokio::test(flavor = "multi_thread")]
async fn volumes_and_redis_are_backed_up_tested_and_restored() {
    let mut hub = hub().await;
    let gh = Arc::new(std::sync::Mutex::new(Gh::default()));
    Arc::get_mut(&mut hub.app).unwrap().github = fake_github(gh.clone());
    hub.json("PUT", "/api/settings/backups", json!({ "repository": "acme/backups", "token": TOKEN })).await;
    let addr = listen(&hub).await;
    let (server, token) = super::deploy::server(&hub).await;
    let p = super::deploy::project_on(&hub, &server).await;
    let add = async |body: Value| hub.json("POST", &format!("/api/projects/{p}/apps"), body).await["id"].as_str().unwrap().to_owned();
    let files = add(json!({ "name": "files", "image": "ghcr.io/acme/files", "volumes": [{ "name": "data", "path": "/data" }] })).await;
    let cache = add(json!({ "name": "cache", "managed": "redis" })).await;
    let plain_app = add(json!({ "name": "web", "image": "ghcr.io/acme/web" })).await;
    let mut raw = super::deploy::connect(addr, &token);
    super::projects::deployed(&hub, &mut raw, &files, "v1").await;
    super::projects::deployed(&hub, &mut raw, &cache, "8-alpine").await;
    super::projects::deployed(&hub, &mut raw, &plain_app, "v1").await;
    // A volume that waits for the next deploy is not there yet, so nobody asks for it.
    hub.json("PATCH", &format!("/api/deploy/apps/{files}"), json!({ "volumes": [{ "name": "data", "path": "/data" }, { "name": "later", "path": "/later" }] })).await;
    assert_eq!(hub.call("GET", &format!("/api/deploy/apps/{plain_app}/backups"), Value::Null).await.status(), 404);

    // A deployer before 1.5.0 is not asked, and that alone opens no alert.
    let _old = older(&hub, addr, &server, &token, "1.4.0").await;
    let tick = |at: i64| {
        hub.clock(at);
        crate::backup_runs::tick(&hub.app)
    };
    tick(DAY_ONE - 60).await.unwrap();
    tick(DAY_ONE).await.unwrap();
    tick(DAY_ONE + 20 * 3600).await.unwrap();
    assert_eq!((view(&hub, &files).await["runs"].clone(), open_backup_alerts(&hub)), (json!([]), vec![]));
    assert_eq!(code(hub.call("POST", &format!("/api/deploy/apps/{files}/backups"), Value::Null).await).await, "deployer_outdated");
    let mut ws = Some(older(&hub, addr, &server, &token, crate::VERSION).await);

    // One after the other, because a server has one at a time.
    let sunday = DAY_ONE + 86_400;
    let mut seen = vec![];
    for n in 0..2 {
        tick(sunday + n * 60).await.unwrap();
        let asked = copied(&mut ws, |_| json!({})).await;
        assert_eq!(asked["type"], "archive");
        seen.push((asked["app"].as_str().unwrap().to_owned(), asked["archive"]["volumes"].clone(), asked["archive"]["redis"].clone()));
        for app in [&files, &cache] {
            ended(&hub, app).await;
        }
    }
    seen.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(seen, [("p-cache".into(), Value::Null, json!("dump.rdb.age")), ("p-files".into(), json!([{ "name": "data", "asset": "data.tar.gz.age" }]), Value::Null)]);
    let shown = view(&hub, &files).await;
    assert_eq!((&shown["hours"], &shown["targets"], &shown["runs"][0]["databases"]), (&json!(6), &json!({}), &json!([{ "database": "data", "asset": "data.tar.gz.age", "bytes": 1000, "asset_id": 77, "sha256": "7".repeat(64) }])));
    assert_eq!(view(&hub, &cache).await["runs"][0]["databases"][0]["asset"], "dump.rdb.age");

    // The weekly test reads the archive to its end: `sandbox` says that nothing is written. Redis has none.
    tick(sunday + 180).await.unwrap();
    let test = super::deploy::hear_aside(&mut ws).await;
    assert_eq!((&test["type"], &test["volume"], &test["restore"]["sandbox"], &test["restore"]["owner"]), (&json!("restore_volume"), &json!("data"), &json!({}), &json!("")));
    super::deploy::say(ws.as_mut().unwrap(), json!({ "type": "restore", "ask": test["ask"], "tables": 12 }));
    let run = ended(&hub, &files).await;
    assert_eq!((&run["kind"], &run["outcome"], &run["databases"]), (&json!("test"), &json!("ok"), &json!([{ "database": "data", "asset": "data.tar.gz.age", "bytes": 0, "tables": 12 }])));
    tick(sunday + 240).await.unwrap();
    assert_eq!(view(&hub, &cache).await["runs"].as_array().unwrap().len(), 1);

    // A restore needs the typed name of the app, and says where the old data is.
    let run = shown["runs"][0]["id"].clone();
    let path = format!("/api/deploy/apps/{files}/backups/restore-volume");
    let body = |volume: &str, name: &str| json!({ "run": run, "volume": volume, "name": name });
    assert_eq!(code(hub.call("POST", &path, body("data", "p/files")).await).await, "wrong_name");
    assert_eq!(hub.call("POST", &path, body("later", "files")).await.status(), 404);
    assert_eq!(hub.call("POST", &format!("/api/deploy/apps/{cache}/backups/restore-volume"), body("redis", "cache")).await.status(), 404);
    let (res, asked) = tokio::join!(hub.call("POST", &path, body("data", "files")), super::deploy::hear_aside(&mut ws));
    assert_eq!((res.status().as_u16(), &asked["type"], &asked["app"], &asked["volume"], asked["restore"].get("sandbox"), &asked["restore"]["asset"]), (202, &json!("restore_volume"), &json!("p-files"), &json!("data"), None, &json!(77)));
    super::deploy::say(ws.as_mut().unwrap(), json!({ "type": "restore", "ask": asked["ask"], "tables": 12 }));
    let run = ended(&hub, &files).await;
    assert_eq!((&run["kind"], &run["outcome"], &run["databases"][0]["tables"]), (&json!("restore"), &json!("ok"), &json!(12)));
    assert!(run["databases"][0]["note"].as_str().unwrap().contains("temuku-p-files-data-before-"));
    let activity = hub.json("GET", &format!("/api/servers/{server}/deploy/activity"), Value::Null).await.to_string();
    assert!(activity.contains("restore of the volume data from backup/"), "{activity}");

    // An app stands still for its volumes, so one that failed waits for its next time and not for the next hour.
    hub.app.conn().execute("UPDATE backups SET outcome = 'failed' WHERE kind = 'backup'", []).unwrap();
    let runs = async |app: &str| view(&hub, app).await["runs"].as_array().unwrap().len();
    let before = (runs(&files).await, runs(&cache).await);
    tick(sunday + 2 * 3600).await.unwrap();
    assert_eq!(copied(&mut ws, |_| json!({})).await["app"], "p-cache");
    ended(&hub, &cache).await;
    tick(sunday + 2 * 3600 + 60).await.unwrap();
    assert_eq!((runs(&files).await, runs(&cache).await), (before.0, before.1 + 1));
    for n in 0..2 {
        tick(sunday + 6 * 3600 + n * 60).await.unwrap();
        copied(&mut ws, |_| json!({})).await;
        ended(&hub, &files).await;
        ended(&hub, &cache).await;
    }
    assert_eq!((runs(&files).await, runs(&cache).await), (before.0 + 1, before.1 + 2));
}

// ---- the backup of the hub itself

type Sent = Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>>;

/// Takes the files of the hub, or answers with `status` as GitHub would to one that it refuses.
fn fake_upload(gh: Arc<std::sync::Mutex<Gh>>, sent: Sent, status: Arc<std::sync::atomic::AtomicU16>) -> crate::backups::Upload {
    Box::new(move |path, token, mut file| {
        assert_eq!(token, TOKEN);
        let status = status.load(Ordering::Relaxed);
        if status != 201 {
            return Ok((status, Value::Null));
        }
        let (release, name) = path.strip_prefix("/repos/acme/backups/releases/").unwrap().split_once("/assets?name=").unwrap();
        let mut bytes = vec![];
        file.read_to_end(&mut bytes).unwrap();
        let mut g = gh.lock().unwrap();
        g.next += 1;
        let id = g.next;
        g.releases.iter_mut().find(|r| r.0.to_string() == release).unwrap().2.push((id, name.into(), "uploaded"));
        let size = bytes.len();
        sent.lock().unwrap().push((name.into(), bytes));
        Ok((201, json!({ "id": id, "state": "uploaded", "size": size })))
    })
}

#[tokio::test]
async fn the_hub_backs_itself_up_and_the_copy_opens_again() {
    use crate::hub_backup::tick;
    let mut hub = hub().await;
    let (gh, sent, status) = (Arc::new(std::sync::Mutex::new(Gh::default())), Sent::default(), Arc::new(std::sync::atomic::AtomicU16::new(201)));
    let app = Arc::get_mut(&mut hub.app).unwrap();
    app.github = fake_github(gh.clone());
    app.upload = fake_upload(gh.clone(), sent.clone(), status.clone());
    hub.telegram();
    let names = || sent.lock().unwrap().drain(..).map(|(name, _)| name).collect::<Vec<_>>();
    let shown = async || hub.json("GET", "/api/settings/backups", Value::Null).await["hub"].clone();
    hub.clock(DAY_ONE + 600);
    tick(&hub.app).await.unwrap();
    assert!(sent.lock().unwrap().is_empty(), "nothing without a repository");

    // At once, and not again before 09:00. The old days beside it: 15 that worked, and tags that are not of the hub.
    hub.json("PUT", "/api/settings/backups", json!({ "repository": "acme/backups", "token": TOKEN })).await;
    let prefix = format!("backup/{}/hub/", key8(&hub).await);
    for day in 1..=15 {
        let (tag, at) = (format!("{prefix}2026-11-{day:02}"), DAY_ONE - (49 - day) * 86_400);
        hub.app.conn().execute("INSERT INTO hub_backups (started, ended, ok, tag) VALUES (?1, ?1, 1, ?2)", params![at, tag]).unwrap();
        gh.lock().unwrap().tags.push(tag);
    }
    let others = [format!("{prefix}latest"), prefix.replace("/hub/", "/hub-1/") + "2026-01-01", "backup/abcdefgh/hub/2026-01-01".into()];
    gh.lock().unwrap().tags.extend(others.clone());
    tick(&hub.app).await.unwrap();
    tick(&hub.app).await.unwrap();
    let files = std::mem::take(&mut *sent.lock().unwrap());
    assert_eq!(files.iter().map(|f| f.0.as_str()).collect::<Vec<_>>(), ["temuku.db.age", "temuku.key.age"]);
    let (now, tag) = (DAY_ONE + 600, format!("{prefix}2026-12-19"));
    let bytes = files.iter().map(|f| f.1.len()).sum::<usize>();
    assert_eq!(shown().await, json!({ "at": now, "ok": true, "message": "", "bytes": bytes, "tag": tag, "worked_at": now }));
    let tags = gh.lock().unwrap().tags.clone();
    let days: Vec<&str> = tags.iter().filter_map(|t| t.strip_prefix(&prefix)).filter(|d| *d != "latest").collect();
    assert_eq!((days.len(), days[0], days[13]), (14, "2026-11-03", "2026-12-19"));
    assert!(others.iter().all(|t| tags.contains(t)));

    // Both files with the private key alone, in the folder of a new hub: the login and the sealed values are there.
    let identity: temuku_age::Identity = hub.json("POST", "/api/settings/backups/key", Value::Null).await["identity"].as_str().unwrap().lines().last().unwrap().parse().unwrap();
    let mut new = Hub::fresh();
    let dir = std::env::temp_dir().join(format!("temuku-test-{}", auth::random_hex(8)));
    std::fs::create_dir(&dir).unwrap();
    for (name, bytes) in &files {
        assert!(bytes.starts_with(b"age-encryption.org/v1"));
        let mut plain = vec![];
        temuku_age::decrypt(&identity, &bytes[..], &mut plain).unwrap();
        std::fs::write(dir.join(name.strip_suffix(".age").unwrap()), plain).unwrap();
    }
    let config = Config { listen: hub.app.config.listen, data_dir: dir, public_url: hub.app.config.public_url.clone(), agent_dir: None, key_file: None, behind_proxy: true };
    std::fs::remove_dir_all(&new.app.config.data_dir).unwrap();
    new.app = App::new(config, now).unwrap();
    let res = new.call("POST", "/api/login", json!({ "login": "admin", "password": PASSWORD })).await;
    assert_eq!(res.status(), 204);
    let target = crate::backups::target(&new.app, &new.app.conn()).unwrap().unwrap();
    assert_eq!(target.token.as_str(), TOKEN);
    // Nothing of a backup stays beside the database.
    let left: Vec<String> = std::fs::read_dir(&hub.app.config.data_dir).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).filter(|f| !f.starts_with("temuku.")).collect();
    assert!(left.iter().all(|f| f == auth::SETUP_CODE_FILE), "{left:?}");

    // A failure is told once, shown with its reason and tried again after an hour, not before.
    let told = || hub.messages().into_iter().filter(|m| m.contains("of the hub")).collect::<Vec<_>>();
    status.store(403, Ordering::Relaxed);
    for at in [0, 600, 3600] {
        hub.clock(DAY_ONE + 86_400 + at);
        tick(&hub.app).await.unwrap();
    }
    let tries = |n: i64| assert_eq!(hub.app.conn().query_row("SELECT count(*) FROM hub_backups WHERE ok = 0", [], |r| r.get::<_, i64>(0)).unwrap(), n);
    tries(2);
    let failed = shown().await;
    assert_eq!((&failed["ok"], &failed["worked_at"]), (&json!(false), &json!(now)));
    assert!(failed["message"].as_str().unwrap().starts_with("GitHub refused it (HTTP 403)."), "{failed}");
    assert_eq!(told().len(), 1, "{:?}", told());
    status.store(201, Ordering::Relaxed);
    hub.clock(DAY_ONE + 86_400 + 7200);
    tick(&hub.app).await.unwrap();
    assert_eq!(names(), ["temuku.db.age", "temuku.key.age"]);
    assert_eq!(told()[1..], ["Backups: the backup of the hub works again."]);

    // Another one of the same day never takes the place of the first.
    hub.app.conn().execute("DELETE FROM hub_backups WHERE started > ?", [DAY_ONE + 86_400]).unwrap();
    hub.clock(DAY_ONE + 86_400 + 7205);
    tick(&hub.app).await.unwrap();
    assert_eq!(names(), ["temuku.050005.db.age", "temuku.050005.key.age"]);
}

#[tokio::test]
async fn the_backup_of_the_hub_also_goes_to_the_bucket() {
    use crate::hub_backup::tick;
    let mut hub = hub().await;
    let (gh, sent, status) = (Arc::new(std::sync::Mutex::new(Gh::default())), Sent::default(), Arc::new(std::sync::atomic::AtomicU16::new(201)));
    let (copies, refuse) = (Copies::default(), Arc::new(std::sync::Mutex::new(None)));
    let app = Arc::get_mut(&mut hub.app).unwrap();
    (app.github, app.upload, app.bucket) = (fake_github(gh.clone()), fake_upload(gh.clone(), sent.clone(), status.clone()), fake_bucket(copies.clone(), refuse.clone()));
    hub.json("PUT", "/api/settings/backups", json!({ "repository": "acme/backups", "token": TOKEN })).await;
    hub.json("PUT", "/api/settings/bucket", bucket_body()).await;
    copies.lock().unwrap().clear();
    let prefix = format!("temuku/backup/{}/hub/2026-12-19/", key8(&hub).await);
    let names = || copies.lock().unwrap().drain(..).map(|(n, _)| n.strip_prefix(&prefix).unwrap().to_owned()).collect::<Vec<_>>();
    let shown = async || hub.json("GET", "/api/settings/backups", Value::Null).await["hub"].clone();
    let run = |at: i64| {
        hub.clock(at);
        tick(&hub.app)
    };
    // GitHub refuses: the copy goes out, the run failed, and the next one gets other names, because nothing is replaced.
    status.store(500, Ordering::Relaxed);
    run(DAY_ONE).await.unwrap();
    assert_eq!(names(), ["temuku.db.age", "temuku.key.age"]);
    let failed = shown().await;
    assert_eq!((&failed["ok"], failed["message"].as_str().unwrap().ends_with("The copy in the bucket worked.")), (&json!(false), true), "{failed}");
    status.store(201, Ordering::Relaxed);
    run(DAY_ONE + 3600).await.unwrap();
    assert_eq!(names(), ["temuku.040000.db.age", "temuku.040000.key.age"]);
    assert_eq!(sent.lock().unwrap().drain(..).map(|(n, _)| n).collect::<Vec<_>>(), ["temuku.040000.db.age", "temuku.040000.key.age"]);
    // Every 6 hours. A copy that fails is said, and the backup worked.
    run(DAY_ONE + 6 * 3600 - 1).await.unwrap();
    assert!(names().is_empty());
    *refuse.lock().unwrap() = Some("The bucket answered with HTTP 503.");
    run(DAY_ONE + 6 * 3600).await.unwrap();
    let worked = shown().await;
    assert_eq!((&worked["ok"], &worked["message"]), (&json!(true), &json!("The copy in the bucket failed: The bucket answered with HTTP 503.")));
    let bucket = hub.json("GET", "/api/settings/bucket", Value::Null).await;
    assert_eq!((&bucket["error"], &bucket["worked_at"]), (&json!("The bucket answered with HTTP 503."), &json!(DAY_ONE + 3600)));
}
