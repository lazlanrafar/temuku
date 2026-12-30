//! Postgres and Redis that Temuku runs in a project. Each is an app whose image, settings, env and files the hub makes, so
//! deploys, rollbacks, start, stop, logs and what waits work as for every app. People change only its name and memory.
//! Its password is made here, kept in the vault like every env value, and only reaches other services by reference.
use crate::{api::ApiError, auth::random_hex, deploy::Config, projects::Secrets};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub const POSTGRES: &str = "postgres";
pub const REDIS: &str = "redis";

/// Read by psql in the container after every start, so the database always has the password of the deploy, also after a
/// rollback. It holds no secret: psql takes the value from the env of the container, and the statement is never logged.
/// Only built-ins, like the SQL of the deployer's tenant.rs.
const PASSWORD_SQL: &str = "SET log_statement = 'none';\nSET log_min_error_statement = 'panic';\nSET log_min_duration_statement = -1;\nSET search_path = pg_catalog, pg_temp;\n\\getenv password POSTGRES_PASSWORD\nALTER ROLE postgres PASSWORD :'password';\n";
const SQL_PATH: &str = "/etc/temuku/password.sql";
const REDIS_CONF: &str = "/etc/temuku/redis.conf";

/// What a new one is made of: kind, image, tag, settings and secrets.
pub struct Made {
    pub kind: &'static str,
    pub image: &'static str,
    pub tag: &'static str,
    pub config: Config,
    pub secrets: Secrets,
}

/// `postgres`, `pgvector` (Postgres with extensions) or `redis`. The image stays what was chosen here.
pub fn make(choice: &str) -> Result<Made, ApiError> {
    let (kind, image, tag) = match choice {
        "postgres" => (POSTGRES, "docker.io/library/postgres", "18-alpine"),
        "pgvector" => (POSTGRES, "docker.io/pgvector/pgvector", "pg18"),
        "redis" => (REDIS, "docker.io/library/redis", "8-alpine"),
        _ => return Err(ApiError::bad("invalid_managed", "Choose postgres, pgvector or redis.")),
    };
    let settings = match kind {
        // The image keeps its data in /var/lib/postgresql since version 18.
        POSTGRES => json!({ "port": 5432, "volumes": [{ "name": "data", "path": "/var/lib/postgresql" }], "memory_mb": 512, "health_secs": 120, "stop_secs": 60, "drain_secs": 0 }),
        _ => json!({ "port": 6379, "volumes": [{ "name": "data", "path": "/data" }], "memory_mb": 256, "health_secs": 60, "drain_secs": 0, "command": ["redis-server", REDIS_CONF] }),
    };
    let settings: Map<String, Value> = settings.as_object().cloned().unwrap_or_default();
    let secrets = with_password(kind, Secrets::default(), &password());
    let paths: Vec<String> = secrets.files.keys().cloned().collect();
    Ok(Made { kind, image, tag, config: Config::default().with(settings, &paths)?, secrets })
}

/// What `make` was asked for, to ask for the same again.
pub fn choice<'a>(kind: &'a str, image: &str) -> &'a str {
    if image == "docker.io/pgvector/pgvector" { "pgvector" } else { kind }
}

/// 192 random bits as hex: nothing in a URL, a config file or SQL needs to be escaped.
pub fn password() -> String {
    random_hex(24)
}

/// Env and files with this password. Redis reads it from its config file, never from its command line, where `ps` and
/// `docker inspect` would show it; redis-cli of the health check reads it from the env.
pub fn with_password(kind: &str, mut secrets: Secrets, password: &str) -> Secrets {
    match kind {
        POSTGRES => {
            secrets.env.extend([("POSTGRES_USER", "postgres"), ("POSTGRES_DB", "postgres"), ("POSTGRES_PASSWORD", password)].map(|(k, v)| (k.to_string(), v.to_string())));
            secrets.files.insert(SQL_PATH.into(), PASSWORD_SQL.into());
        }
        _ => {
            secrets.env.insert("REDISCLI_AUTH".into(), password.into());
            secrets.files.insert(REDIS_CONF.into(), format!("appendonly yes\nrequirepass {password}\n"));
        }
    }
    secrets
}

/// Docker's health check, and what runs in the container once it is healthy. Neither uses a shell.
pub fn extras(kind: Option<&str>) -> (Vec<String>, Vec<String>) {
    let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    match kind {
        // Over TCP: while the image sets itself up, Postgres listens only on its socket.
        Some(POSTGRES) => (args(&["pg_isready", "-q", "-h", "127.0.0.1", "-U", "postgres"]), args(&["psql", "-X", "-q", "-v", "ON_ERROR_STOP=1", "-U", "postgres", "-d", "postgres", "-f", SQL_PATH])),
        Some(_) => (args(&["redis-cli", "ping"]), vec![]),
        None => (vec![], vec![]),
    }
}

/// What other services can reference beside HOST and PORT. Values are references to its own env, so they are resolved,
/// hidden and followed like every other value. `name` is the service in its own project. For another project (`tenant`)
/// that env holds the values of its own database and role, or its Redis number, see tenants.rs.
pub fn offers(kind: &str, name: &str, slug: &str, tenant: bool) -> BTreeMap<String, String> {
    let own = |key: &str| format!("${{{name}.{key}}}");
    let url = |user: &str, password: &str| format!("postgres://{}:{}@{slug}:5432/{}", own(user), own(password), own("POSTGRES_DB"));
    let mut pairs = match kind {
        POSTGRES => vec![("USER", own("POSTGRES_USER")), ("PASSWORD", own("POSTGRES_PASSWORD")), ("DATABASE", own("POSTGRES_DB")), ("DATABASE_URL", url("POSTGRES_USER", "POSTGRES_PASSWORD"))],
        _ => vec![("PASSWORD", own("REDISCLI_AUTH")), ("REDIS_URL", format!("redis://default:{}@{slug}:6379", own("REDISCLI_AUTH")))],
    };
    match (kind, tenant) {
        (POSTGRES, true) => pairs.push(("DATABASE_READ_URL", url("POSTGRES_READ_USER", "POSTGRES_READ_PASSWORD"))),
        (_, true) => pairs[1].1 += &format!("/{}", own("REDIS_DB")),
        _ => {}
    }
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// The settings that people may change. Everything else is made by the hub.
pub const CHANGEABLE: [&str; 1] = ["memory_mb"];

/// People may also rename it.
pub fn check_change(body: &Map<String, Value>) -> Result<(), ApiError> {
    match body.keys().find(|k| *k != "name" && !CHANGEABLE.contains(&k.as_str())) {
        Some(key) => Err(refused(&format!("{} is set by Temuku for a database it runs. Only the name and the memory can change.", crate::deploy::plain(key)))),
        None => Ok(()),
    }
}

pub fn refused(message: &str) -> ApiError {
    ApiError::conflict("managed", message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_password_stays_out_of_arguments_and_files_of_postgres() {
        for choice in ["postgres", "pgvector", "redis"] {
            let made = make(choice).unwrap();
            let password = made.secrets.env.get("POSTGRES_PASSWORD").or(made.secrets.env.get("REDISCLI_AUTH")).unwrap().clone();
            assert_eq!((password.len(), super::choice(made.kind, made.image)), (48, choice));
            let (health, after) = extras(Some(made.kind));
            let args = serde_json::to_string(&(made.config.fields(), health, after)).unwrap();
            assert!(!args.contains(&password), "{choice}: {args}");
            if made.kind == POSTGRES {
                let sql = &made.secrets.files[SQL_PATH];
                assert!(!sql.contains(&password));
                for off in ["log_statement = 'none'", "log_min_error_statement = 'panic'", "log_min_duration_statement = -1", "search_path = pg_catalog, pg_temp"] {
                    assert!(sql.contains(&format!("SET {off};\n")), "{off}: {sql}");
                }
            }
        }
        assert_ne!(password(), password());
        assert!(make("mysql").is_err());
    }

    #[test]
    fn a_new_password_replaces_the_old_one_everywhere() {
        let made = make("redis").unwrap();
        let new = with_password(REDIS, made.secrets, "new");
        assert_eq!((new.env["REDISCLI_AUTH"].as_str(), new.files[REDIS_CONF].as_str()), ("new", "appendonly yes\nrequirepass new\n"));
        assert_eq!(offers(REDIS, "cache", "p-cache", false)["REDIS_URL"], "redis://default:${cache.REDISCLI_AUTH}@p-cache:6379");
        assert_eq!(offers(REDIS, "cache", "p-cache", true)["REDIS_URL"], "redis://default:${cache.REDISCLI_AUTH}@p-cache:6379/${cache.REDIS_DB}");
        let pg = offers(POSTGRES, "db", "p-db", true);
        assert_eq!(pg["DATABASE_READ_URL"], "postgres://${db.POSTGRES_READ_USER}:${db.POSTGRES_READ_PASSWORD}@p-db:5432/${db.POSTGRES_DB}");
        assert!(!offers(POSTGRES, "db", "p-db", false).contains_key("DATABASE_READ_URL"), "the superuser has no read role");
    }
}
