//! The database and roles of one project in a Postgres that Temuku runs: psql in its running container through the Docker
//! exec API, without a shell and without a restart. The SQL is made here from a name that passed `check::tenant`. The
//! passwords go through the env of the exec and psql reads them with `\getenv`, so no argument, no SQL that a log keeps
//! and no answer holds one.
use crate::{docker, job::Deployer, state::Folder};
use std::{sync::Arc, time::Duration};
use temuku_proto::deploy::{check, FromDeployer, Tenant};

/// As the superuser over the socket of the container, which the image trusts. `-f -` reads the SQL from stdin.
pub const PSQL: [&str; 11] = ["psql", "-X", "-q", "-v", "ON_ERROR_STOP=1", "-U", "postgres", "-d", "postgres", "-f", "-"];
const LIMIT: Duration = Duration::from_secs(60);

impl Deployer {
    pub fn tenant(self: &Arc<Self>, ask: u32, app: String, tenant: Tenant) {
        self.answer(move |d| FromDeployer::Tenant { ask, error: d.run_tenant(&app, &tenant).err() });
    }

    fn run_tenant(&self, app: &str, t: &Tenant) -> Result<(), String> {
        if !check::name(app) || !check::tenant(t) {
            return Err("The hub asked for a database with a name or a password that is not allowed.".into());
        }
        // Waits for a job of the database that runs, so that psql never meets a container that is being replaced.
        let folder = Folder::lock(&self.cfg.state, app).map_err(|e| format!("The state of {app} cannot be read ({e})."))?;
        let current = folder.load().ok().and_then(|s| s.current).ok_or_else(|| format!("{app} was not deployed yet."))?;
        let running = docker::find(app, &current.job).map_err(|e| e.to_string())?.filter(|c| c.state == "running");
        let c = running.ok_or_else(|| format!("{app} does not run. Start it, then try again."))?;
        let mut env = Vec::new();
        if !t.drop {
            env.push(format!("TEMUKU_PASSWORD={}", t.password));
            env.extend(t.read_password.iter().map(|p| format!("TEMUKU_READ_PASSWORD={p}")));
        }
        match docker::exec(&c.id, &PSQL.map(String::from), &env, Some(sql(t).as_bytes()), LIMIT) {
            Ok(0) => Ok(()),
            Ok(code) => Err(format!("psql ended with exit code {code}: Postgres refused a statement. A role or a database named {} that Temuku did not make may be in the way.", t.name)),
            Err(e) => Err(format!("psql could not run. {e}.")),
        }
    }
}

/// The name passed `check::tenant_name` or `check::restored`, so it holds no quote. They are doubled anyway.
pub fn ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

pub fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Only built-ins, also where a role set another search_path for itself or its database: a function of the same name in
/// `public` never runs instead (CVE-2018-1058). Built-ins are qualified all the same.
pub const SAFE_PATH: &str = "SET search_path = pg_catalog, pg_temp;\n";

/// Raises unless each role of `names` (SQL literals) that exists carries the mark of this database, and has no more rights
/// than a project needs and no other role: a hand-made one, or one of an older database of the same name in a reused
/// volume, is never taken over. Only a superuser sets the comment of a role.
pub fn ours(names: &str, mark: &str) -> String {
    let mark = literal(&format!("temuku {mark}"));
    format!(
        "  IF EXISTS (SELECT FROM pg_catalog.pg_roles r WHERE r.rolname IN ({names}) AND (r.rolsuper OR r.rolcreaterole OR r.rolcreatedb OR r.rolreplication
      OR r.rolbypassrls OR pg_catalog.shobj_description(r.oid, 'pg_authid') IS DISTINCT FROM {mark}
      OR EXISTS (SELECT FROM pg_catalog.pg_auth_members m WHERE m.member = r.oid))) THEN
    RAISE EXCEPTION 'temuku: a role of this name was not made by Temuku for this database';
  END IF;
"
    )
}

/// Every statement can run again: what exists stays, the passwords, the attributes and the rights are set again. The
/// database is `name` unless it is a restored one, which its role owns all the same.
pub fn sql(t: &Tenant) -> String {
    let read = format!("{}_read", t.name);
    let (role, reader, name, read_name, mark) = (ident(&t.name), ident(&read), literal(&t.name), literal(&read), literal(&format!("temuku {}", t.mark)));
    let db = t.database.as_deref().unwrap_or(&t.name);
    let (database, db_name) = (ident(db), literal(db));
    // Statements with a password are never logged, also not when they fail.
    let mut sql = String::from("SET log_statement = 'none';\nSET log_min_error_statement = 'panic';\nSET log_min_duration_statement = -1;\n") + SAFE_PATH;
    // A database of this name that its role does not own is never taken over. The database is ours through its owner, so
    // its own comment, which its owner can change, is not asked.
    let owned = format!(
        "  IF EXISTS (SELECT FROM pg_catalog.pg_database WHERE datname = {db_name} AND datdba IS DISTINCT FROM (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = {name})) THEN
    RAISE EXCEPTION 'temuku: a database of this name was not made by Temuku';
  END IF;
"
    );
    if t.keep_roles {
        // Another database of the role stays, or the role is `postgres`: only this one goes, and its roles are not asked.
        return sql + &format!("DO $$ BEGIN\n{owned}END $$;\nDROP DATABASE IF EXISTS {database} WITH (FORCE);\n");
    }
    sql += &format!("DO $$ BEGIN\n{}{owned}END $$;\n", ours(&format!("{name}, {read_name}"), &t.mark));
    if t.drop {
        sql += &format!("DROP DATABASE IF EXISTS {database} WITH (FORCE);\nDROP ROLE IF EXISTS {reader};\nDROP ROLE IF EXISTS {role};\n");
        return sql;
    }
    // A role without rights but to log in, owner of its own database only. Nobody else may connect to that database, and
    // no project to `postgres`, which holds the data of the shared project, or to `template1`; a superuser still may.
    let make = |role: &str, name: &str, password: &str| {
        format!(
            "SELECT 'CREATE ROLE {role}' WHERE NOT EXISTS (SELECT FROM pg_catalog.pg_roles WHERE rolname = {name}) \\gexec
COMMENT ON ROLE {role} IS {mark};
ALTER ROLE {role} WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS PASSWORD :'{password}';
"
        )
    };
    sql += "\\getenv password TEMUKU_PASSWORD\n";
    sql += &make(&role, &name, "password");
    sql += &format!("SELECT 'CREATE DATABASE {database} OWNER {role}' WHERE NOT EXISTS (SELECT FROM pg_catalog.pg_database WHERE datname = {db_name}) \\gexec\n");
    sql += &format!("COMMENT ON DATABASE {database} IS {mark};\nREVOKE ALL ON DATABASE {database} FROM PUBLIC;\nREVOKE CONNECT, TEMPORARY ON DATABASE postgres, template1 FROM PUBLIC;\n");
    if t.read_password.is_some() {
        sql += "\\getenv read_password TEMUKU_READ_PASSWORD\n";
        sql += &make(&reader, &read_name, "read_password");
        // In the database of the project only as its owner, never as the superuser: its owner can put functions and
        // settings there that run in every session. The image trusts every role on the socket.
        sql += &format!("GRANT CONNECT ON DATABASE {database} TO {reader};\n\\connect {database} {role}\n{SAFE_PATH}");
        // SELECT on every table of its schemas, also on those that its owner makes later, and nothing else.
        sql += &format!(
            "DO $$ DECLARE s text; BEGIN
  FOR s IN SELECT nspname FROM pg_catalog.pg_namespace WHERE nspname = 'public' OR nspowner = (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = {name}) LOOP
    EXECUTE pg_catalog.format('GRANT USAGE ON SCHEMA %I TO {reader}', s);
    EXECUTE pg_catalog.format('GRANT SELECT ON ALL TABLES IN SCHEMA %I TO {reader}', s);
  END LOOP;
END $$;
ALTER DEFAULT PRIVILEGES FOR ROLE {role} GRANT USAGE ON SCHEMAS TO {reader};
ALTER DEFAULT PRIVILEGES FOR ROLE {role} GRANT SELECT ON TABLES TO {reader};
"
        );
    }
    sql
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        fake::{container, Fake},
        state::State,
    };
    use temuku_proto::deploy::Restart;

    fn tenant(read: bool, drop: bool) -> Tenant {
        let secret = |c: &str| c.repeat(48);
        Tenant { name: "shop-2".into(), password: if drop { String::new() } else { secret("a") }, read_password: (read && !drop).then(|| secret("b")), mark: "0c".repeat(16), drop, database: None, keep_roles: false }
    }

    fn serving(fake: &Fake) {
        let version = crate::state::Version { job: "1".into(), image: "ghcr.io/acme/pg".into(), tag: "v1".into(), digest: "sha256:1".into(), spec: 0, stop_secs: 1, single: true, domains: vec![], restart: Restart::Always, cron: vec![], network: None, health: None };
        Folder::lock(&fake.deployer.cfg.state, "shop").unwrap().save(&State { current: Some(version), ..Default::default() }).unwrap();
    }

    #[test]
    fn the_sql_holds_no_password_and_quotes_every_name() {
        for t in [tenant(false, false), tenant(true, false), tenant(false, true)] {
            let sql = sql(&t);
            assert!(!sql.contains(&"a".repeat(48)) && !sql.contains(&"b".repeat(48)), "{sql}");
            assert!(sql.starts_with("SET log_statement = 'none';") && sql.contains("r.rolsuper OR r.rolcreaterole"), "{sql}");
            assert!(!sql.contains(" shop-2") && !sql.contains("(shop-2"), "a name without quotes: {sql}");
        }
        let read = sql(&tenant(true, false));
        let attributes = "WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS PASSWORD";
        assert!(read.contains(&format!("ALTER ROLE \"shop-2_read\" {attributes} :'read_password';")) && read.contains(&format!("ALTER ROLE \"shop-2\" {attributes} :'password';")));
        assert!(read.contains("ALTER DEFAULT PRIVILEGES FOR ROLE \"shop-2\" GRANT SELECT ON TABLES TO \"shop-2_read\";"));
        assert!(read.contains("REVOKE ALL ON DATABASE \"shop-2\" FROM PUBLIC;") && read.contains("REVOKE CONNECT, TEMPORARY ON DATABASE postgres, template1 FROM PUBLIC;"));
        let mark = format!("'temuku {}'", "0c".repeat(16));
        assert!(read.contains(&format!("IS DISTINCT FROM {mark}")) && read.contains(&format!("COMMENT ON ROLE \"shop-2_read\" IS {mark};")) && read.contains("m.member = r.oid"));
        // In the database of the project only as its owner, and only built-ins, also where its owner chose another path.
        let (before, inside) = read.split_once("\\connect \"shop-2\" \"shop-2\"\nSET search_path = pg_catalog, pg_temp;\n").expect("connects as the owner");
        assert!(before.starts_with("SET log_statement = 'none';\nSET log_min_error_statement = 'panic';\nSET log_min_duration_statement = -1;\nSET search_path = pg_catalog, pg_temp;\n"));
        assert!(!inside.contains("\\connect") && inside.contains("pg_catalog.format(") && !inside.replace("pg_catalog.format(", "").contains("format("));
        for name in ["pg_roles", "pg_database", "pg_namespace", "pg_auth_members", "shobj_description"] {
            assert!(!read.contains(&format!(" {name}")), "{name} without its schema: {read}");
        }
        assert!(!sql(&tenant(false, false)).contains("_read\" WITH"), "no read role unless it is asked for");
        assert!(sql(&tenant(false, true)).contains("DROP DATABASE IF EXISTS \"shop-2\" WITH (FORCE);"));
        // A restored database: the same role, rights and checks, in the database of that name.
        let mut moved = tenant(true, false);
        moved.database = Some("shop-2_restored_20261219".into());
        let moved = sql(&moved);
        assert!(moved.contains("WHERE datname = 'shop-2_restored_20261219' AND datdba IS DISTINCT FROM (SELECT oid FROM pg_catalog.pg_roles WHERE rolname = 'shop-2')"), "{moved}");
        assert!(moved.contains("\\connect \"shop-2_restored_20261219\" \"shop-2\"\n") && moved.contains("GRANT CONNECT ON DATABASE \"shop-2_restored_20261219\" TO \"shop-2_read\";"));
        assert!(moved.contains("CREATE DATABASE \"shop-2_restored_20261219\" OWNER \"shop-2\"") && !moved.contains("DATABASE \"shop-2\""), "{moved}");
        // Only the database, while another one of its role stays.
        let mut kept = tenant(false, true);
        (kept.database, kept.keep_roles, kept.mark) = (Some("shop-2_restored_20261219".into()), true, String::new());
        let kept = sql(&kept);
        assert!(kept.ends_with("DROP DATABASE IF EXISTS \"shop-2_restored_20261219\" WITH (FORCE);\n") && kept.contains("datdba IS DISTINCT FROM") && !kept.contains("DROP ROLE"), "{kept}");
        assert_eq!(ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(literal("a'b"), "'a''b'");
    }

    #[test]
    fn psql_gets_the_passwords_through_its_env_and_the_sql_on_stdin() {
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |_| None);
        serving(&fake);
        assert_eq!(fake.deployer.run_tenant("shop", &tenant(true, false)), Ok(()));
        let execs = fake.execs.lock().unwrap();
        let (body, input) = &execs[0];
        assert_eq!(body["Cmd"], serde_json::json!(PSQL));
        assert_eq!(body["Env"], serde_json::json!([format!("TEMUKU_PASSWORD={}", "a".repeat(48)), format!("TEMUKU_READ_PASSWORD={}", "b".repeat(48))]));
        assert_eq!((body["AttachStdin"].as_bool(), body["AttachStdout"].as_bool()), (Some(true), Some(false)));
        assert_eq!(input, &sql(&tenant(true, false)));
        drop(execs);
        assert!(fake.deployer.run_tenant("shop", &tenant(false, true)).is_ok());
        assert_eq!(fake.execs.lock().unwrap()[1].0["Env"], serde_json::json!([]), "a drop needs no password");
    }

    #[test]
    fn nothing_runs_without_a_running_database_or_with_a_bad_name() {
        let fake = Fake::start(vec![container("1", "temuku-shop-live", "exited", "Exited (0)")], |_| None);
        assert_eq!(fake.deployer.run_tenant("shop", &tenant(false, false)).unwrap_err(), "shop was not deployed yet.");
        serving(&fake);
        assert_eq!(fake.deployer.run_tenant("shop", &tenant(false, false)).unwrap_err(), "shop does not run. Start it, then try again.");
        let mut bad = tenant(false, false);
        bad.name = "postgres".into();
        assert!(fake.deployer.run_tenant("shop", &bad).unwrap_err().contains("not allowed"));
        assert!(fake.execs.lock().unwrap().is_empty());

        let fake = Fake::start(vec![container("1", "temuku-shop-live", "running", "Up")], |asked| asked.ends_with("/exec").then_some("no such file"));
        serving(&fake);
        assert_eq!(fake.deployer.run_tenant("shop", &tenant(false, false)).unwrap_err(), "psql could not run. Docker says: no such file.");
    }
}
