//! A hub of 1.0.x, every table filled, upgraded to CUID2 ids.
use super::*;
use crate::{deploy, projects, proposals, tenants, vault};
use axum::extract::{Path, State};
use rusqlite::Connection;
use std::collections::BTreeMap;

/// Every row of every table that holds an id, with each id written as the rowid of the row it names. The same before and
/// after means the same rows, the same values and the same links.
/// Columns that migrations after the new ids add, which a hub of 1.0 never had.
const LATER: &[&str] = &["domain_states", "addresses", "public_address", "domain_watch", "isolated", "failing", "health_alert", "backup_hours", "seen_from"];

fn rows(conn: &Connection) -> BTreeMap<String, Vec<String>> {
    let mut tables: Vec<&str> = db::INTEGER_IDS.iter().map(|(table, _, _)| *table).collect();
    tables.dedup();
    let mut all = BTreeMap::new();
    for table in tables {
        let columns: Vec<String> = conn.prepare(&format!("SELECT name FROM pragma_table_info('{table}')")).unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        let shown: Vec<String> = columns
            .iter()
            .filter(|c| *c != "old_id" && !LATER.contains(&c.as_str()))
            .map(|c| match db::INTEGER_IDS.iter().find(|(t, column, _)| *t == table && column == c) {
                Some((_, _, target)) => format!("quote((SELECT rowid FROM {target} WHERE id = t.{c}))"),
                None => format!("quote(t.{c})"),
            })
            .collect();
        let mut found: Vec<String> = conn.prepare(&format!("SELECT {} FROM {table} t", shown.join(" || '|' || "))).unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        found.sort();
        all.insert(table.to_string(), found);
    }
    all
}

#[tokio::test]
async fn a_hub_of_1_0_keeps_every_row_link_name_and_secret_with_its_new_ids() {
    // The values are sealed by a hub with the key, at the places of their old numbers.
    let sealer = Hub::fresh();
    let seal = |place: &str, plain: &str| {
        let mut conn = sealer.app.conn();
        let tx = conn.transaction().unwrap();
        let sealed = vault::seal(&sealer.app, &tx, place, plain.as_bytes()).unwrap();
        tx.commit().unwrap();
        sealed
    };
    let project = seal("projects/21/secrets", r#"{"env":{"A":"project"},"files":{}}"#);
    let service = seal("services/31/secrets", r#"{"env":{"A":"service"},"files":{}}"#);
    let spec = seal("deploys/42/spec", "spec");
    let content = seal("proposals/60/content", r#"{"settings":{},"env":{"set":{"A":"proposed"},"remove":[]},"files":{"set":{},"remove":[]}}"#);
    let passwords = seal("tenants/80/secrets", r#"{"password":"p","read_password":null,"mark":"m"}"#);
    let check: Vec<u8> = sealer.app.conn().query_row("SELECT key_check FROM settings", [], |r| r.get(0)).unwrap();

    let dir = std::env::temp_dir().join(format!("temuku-test-{}", auth::random_hex(8)));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(sealer.app.config.data_dir.join("temuku.key"), dir.join("temuku.key")).unwrap();
    let old = Connection::open(dir.join("temuku.db")).unwrap();
    for sql in &db::MIGRATIONS[..19] {
        old.execute_batch(sql).unwrap();
    }
    old.execute_batch(
        r#"PRAGMA user_version = 19;
         INSERT INTO users (id, username, admin, password_hash, told) VALUES (4, 'ann', 1, 'hash', '[]'), (6, 'bob', 0, 'hash', '[]');
         INSERT INTO user_sessions (token_hash, user_id, expires_at) VALUES (x'01', 4, 9999999999);
         INSERT INTO user_links (user_id, token_hash, expires_at) VALUES (6, x'02', 9999999999);
         INSERT INTO servers (id, name, token_hash, created_at) VALUES (3, 'web', x'03', 5), (9, 'db', x'04', 5);
         INSERT INTO server_groups (id, name) VALUES (2, 'client');
         INSERT INTO server_group_servers (group_id, server_id) VALUES (2, 9);
         INSERT INTO user_server_groups (user_id, group_id) VALUES (6, 2);
         INSERT INTO user_servers (user_id, server_id) VALUES (6, 3);
         INSERT INTO latest_report (server_id, json) VALUES (3, '{}');
         INSERT INTO latest_disk_usage (server_id, json) VALUES (3, '{}');
         INSERT INTO samples (server_id, t, cpu, mem, disk, rx, tx) VALUES (3, 60, 1, 2, 3, 4, 5), (9, 60, 1, 2, 3, 4, 5);
         INSERT INTO samples_hourly (server_id, t, cpu, mem, disk, rx, tx) VALUES (3, 3600, 1, 2, 3, 4, 5);
         INSERT INTO groups (id, server_id, name) VALUES (5, 3, 'web');
         INSERT INTO group_samples (group_id, t, cpu, mem) VALUES (5, 60, 1, 2);
         INSERT INTO group_samples_hourly (group_id, t, cpu, mem) VALUES (5, 3600, 1, 2);
         INSERT INTO over_limit (server_id, kind, since) VALUES (3, 'cpu', 5);
         INSERT INTO alerts (id, server_id, kind, message, opened_at) VALUES (7, 3, 'disk', 'a', 100), (8, 3, 'cpu', 'b', 100), (12, 9, 'backup', 'c', 50);
         INSERT INTO apps (id, server_id, key, kind, label, last_seen, up_since, alert_id) VALUES (3, 3, 'Shop/web', 'coolify', 'Shop / web', 5, 5, 7);
         INSERT INTO disk_snapshots (server_id, day, json) VALUES (3, 1, '{}');
         INSERT INTO outbox (id, event, next_at, channel, who) VALUES (4, '{"message":"x"}', 5, 'telegram', 'connections of 4');
         INSERT INTO deployers (server_id, token_hash, version) VALUES (3, x'05', '1.0.1');
         INSERT INTO connections (id, user_id, name, token_hash, rights, all_servers, created_at, expires_at) VALUES (11, 4, 'agent', x'06', '["read"]', 0, 5, 9999999999);
         INSERT INTO connection_servers (connection_id, server_id) VALUES (11, 3);
         INSERT INTO projects (id, server_id, name) VALUES (21, 3, 'shop'), (22, 9, 'infra');
         INSERT INTO services (id, project_id, name) VALUES (31, 21, 'web'), (32, 22, 'db'), (33, 21, 'ext');
         INSERT INTO externals (id, icon) VALUES (33, 'x');
         INSERT INTO deploy_apps (id, server_id, slug, image, config, current_id, cron_alert, backup_alert, managed) VALUES
           (31, 3, 'shop-web', 'ghcr.io/acme/shop', '{}', 42, 8, NULL, NULL), (32, 9, 'infra-db', 'postgres', '{}', NULL, NULL, 12, 'postgres');
         INSERT INTO deploy_domains (server_id, domain, app_id) VALUES (3, 'shop.example.com', 31);
         INSERT INTO deploys (id, app_id, kind, tag, by, created_at, status, connection_id) VALUES
           (40, 31, 'deploy', 'v1', 'ann', 100, 'succeeded', NULL), (41, 31, 'deploy', 'v2', 'ann', 200, 'succeeded', 11), (42, 31, 'deploy', 'v3', 'ann', 200, 'succeeded', NULL);
         INSERT INTO deploy_activity (id, server_id, at, by, what) VALUES (50, 3, 100, 'ann', 'a'), (51, 3, 100, 'ann', 'b');
         INSERT INTO proposals (id, connection_id, by, server_id, project_id, app_id, new_app, title, reason, changes, created_at, expires_at, user_id, status, revision) VALUES
           (60, 11, 'ann', 3, 21, 31, 0, 'shop/web', 'r', '[{"what":"env:A","how":"added","before":null,"after":null,"open":false}]', 5, 9999999999, 4, 'open', 0);
         INSERT INTO cron_runs (id, app_id, name, started, secs, outcome, log) VALUES (70, 31, 'nightly', 5, 1, 'ok', '');
         INSERT INTO tenants (id, app_id, project_id, name, version, done) VALUES (80, 32, 21, 'shop-21', 1, 1);
         INSERT INTO tenants (id, app_id, project_id, redis, version, done) VALUES (81, 32, 22, 4, 1, 1);
         INSERT INTO backups (id, app_id, started, outcome, tag) VALUES (90, 32, 5, 'ok', 'backup/abcdefgh/infra-db-32/2026-12-01');
         INSERT INTO passkeys (id, user_id, name, credential, public_key, alg, created_at) VALUES (95, 4, 'phone', x'07', x'08', -7, 5);"#,
    )
    .unwrap();
    for (sql, value) in [
        ("UPDATE projects SET secrets = ? WHERE id = 21", &project),
        ("UPDATE services SET secrets = ? WHERE id = 31", &service),
        ("UPDATE deploys SET spec = ? WHERE id = 42", &spec),
        ("UPDATE proposals SET content = ? WHERE id = 60", &content),
        ("UPDATE tenants SET secrets = ? WHERE id = 80", &passwords),
        ("UPDATE settings SET key_check = ?", &check),
    ] {
        old.execute(sql, [value]).unwrap();
    }
    let before = rows(&old);
    assert!(before.values().all(|rows| !rows.is_empty()), "every table is filled: {before:?}");
    drop(old);

    let config = Config { listen: "127.0.0.1:0".parse().unwrap(), data_dir: dir.clone(), public_url: "https://temuku.test".into(), agent_dir: None, key_file: None, behind_proxy: true };
    let app = App::new(config, now()).unwrap();
    let (web, db_app, v3, proposal) = {
        let conn = app.conn();
        assert_eq!(rows(&conn), before, "the same rows and links");

        // No integer id is left, in the tables this list knows and in any other.
        for (table, column, _) in db::INTEGER_IDS {
            let bad: i64 = conn.query_row(&format!("SELECT count(*) FROM {table} WHERE {column} IS NOT NULL AND NOT (typeof({column}) = 'text' AND length({column}) = 24 AND {column} GLOB '[a-z]*' AND {column} NOT GLOB '*[^a-z0-9]*')"), [], |r| r.get(0)).unwrap();
            assert_eq!(bad, 0, "{table}.{column}");
        }
        let typed: Vec<(String, String, String)> = conn
            .prepare("SELECT m.name, c.name, c.type FROM sqlite_schema m JOIN pragma_table_info(m.name) c WHERE m.type = 'table' AND m.name NOT IN ('settings', 'sqlite_sequence') AND (c.name = 'id' OR c.name LIKE '%\\_id' ESCAPE '\\') AND c.name <> 'old_id'")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(typed.len() > 40 && typed.iter().all(|(_, _, kind)| kind == "TEXT"), "{typed:?}");
        assert_eq!(conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r.get::<_, i64>(0)).unwrap(), 0);

        let new = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap();
        let (shop, web, db_app) = (new("SELECT id FROM projects WHERE old_id = 21"), new("SELECT id FROM services WHERE old_id = 31"), new("SELECT id FROM services WHERE old_id = 32"));

        // Sealed values open at the places of their old numbers.
        assert_eq!(projects::secrets(&app, &conn, projects::Owner::Shared(shop.clone())).unwrap().env["A"], "project");
        assert_eq!(projects::secrets(&app, &conn, projects::Owner::Service(web.clone())).unwrap().env["A"], "service");
        let v3 = new("SELECT id FROM deploys WHERE old_id = 42");
        assert_eq!(vault::open(&app, &conn, &deploy::spec_place(&conn, &v3).unwrap(), &spec).unwrap(), b"spec");
        assert_eq!(tenants::mark_of(&app, &conn, &db_app, "shop-21").unwrap().as_deref(), Some("m"));
        let proposal = new("SELECT id FROM proposals WHERE old_id = 60");
        (web, db_app, v3, proposal)
    };
    let shown = serde_json::to_value(proposals::get(State(app.clone()), Path(proposal)).await.unwrap().0).unwrap();
    assert_eq!((&shown["status"], &shown["changes"][0]["after"]), (&json!("open"), &json!("proposed")));
    let conn = app.conn();
    let new = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap();

    // Names made from the old numbers stay: the role and database of the project, its Redis number, the backups.
    assert_eq!(new("SELECT name FROM tenants WHERE old_id = 80"), "shop-21");
    assert_eq!(conn.query_row("SELECT redis FROM tenants WHERE old_id = 81", [], |r| r.get::<_, i64>(0)).unwrap(), 4);
    let db_row = deploy::by_id(&conn, &db_app).unwrap().unwrap();
    assert!(new("SELECT tag FROM backups").starts_with(&format!("backup/abcdefgh/{}-{}/", db_row.slug, db_row.named_as)));
    assert_eq!(deploy::by_id(&conn, &web).unwrap().unwrap().current_id, Some(v3.clone()));

    // What was in the order of the ids is in the same order now.
    let tags = |before: Option<&str>| deploy::deploys(&conn, &web, before).unwrap().into_iter().map(|d| serde_json::to_value(d).unwrap()["tag"].clone()).collect::<Vec<_>>();
    assert_eq!(tags(None), ["v3", "v2", "v1"]);
    let v2 = new("SELECT id FROM deploys WHERE old_id = 41");
    assert_eq!(tags(Some(&v2)), ["v1"]);
    let page = serde_json::to_value(crate::alerts::page(&conn, None, None, false, None, 10).unwrap()).unwrap();
    let messages: Vec<&str> = page["items"].as_array().unwrap().iter().map(|a| a["message"].as_str().unwrap()).collect();
    assert_eq!(messages, ["b", "a", "c"]);
    let activity: Vec<String> = deploy::activity(&conn, &new("SELECT id FROM servers WHERE name = 'web'"), None).unwrap().into_iter().map(|a| serde_json::to_value(a).unwrap()["what"].as_str().unwrap().to_string()).collect();
    assert_eq!(activity, ["b", "a"]);
    // A job of before is found by its number, as a deployer of before reports it.
    assert_eq!(new("SELECT id FROM deploys WHERE id = '42' OR old_id = '42'"), v3);

    // New rows get a CUID2 by themselves.
    conn.execute("INSERT INTO server_groups (name) VALUES ('later')", []).unwrap();
    let later = new("SELECT id FROM server_groups WHERE name = 'later'");
    assert!(later.len() == 24 && later.starts_with(|c: char| c.is_ascii_lowercase()), "{later}");
    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_new_id_is_a_cuid2() {
    let ids: Vec<String> = (0..2000).map(|_| db::cuid()).collect();
    assert!(ids.iter().all(|id| id.len() == 24 && id.starts_with(|c: char| c.is_ascii_lowercase()) && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())));
    assert!(ids.iter().all(|id| temuku_proto::deploy::check::job(id)), "a deployer takes it as a job");
    assert_eq!(ids.iter().collect::<std::collections::HashSet<_>>().len(), ids.len());
}
