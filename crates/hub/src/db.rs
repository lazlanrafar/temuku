//! SQLite schema, rollups and retention. Times are unix seconds of the hub's clock.
use rusqlite::{params, Connection, OpenFlags};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

pub const HOUR: i64 = 3600;
pub const DAY: i64 = 24 * HOUR;

/// One entry per `user_version`. Only ever append.
pub const MIGRATIONS: &[&str] = &["
CREATE TABLE admin (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  password_hash TEXT NOT NULL,
  totp_secret BLOB,
  totp_pending BLOB,
  totp_last_step INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE sessions (token_hash BLOB PRIMARY KEY, expires_at INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE settings (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  telegram_token TEXT NOT NULL DEFAULT '',
  telegram_chat_id TEXT NOT NULL DEFAULT '',
  ping_url TEXT NOT NULL DEFAULT ''
);
INSERT INTO settings (id) VALUES (1);
CREATE TABLE servers (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL,
  token_hash BLOB NOT NULL UNIQUE,
  created_at INTEGER NOT NULL,
  last_seen INTEGER,
  groups_at INTEGER NOT NULL DEFAULT 0,
  cpu_limit REAL NOT NULL DEFAULT 90,
  mem_limit REAL NOT NULL DEFAULT 90,
  disk_limit REAL NOT NULL DEFAULT 85,
  offline_secs INTEGER NOT NULL DEFAULT 120
);
CREATE TABLE latest_report (
  server_id INTEGER PRIMARY KEY REFERENCES servers(id) ON DELETE CASCADE,
  json TEXT NOT NULL
);
CREATE TABLE latest_disk_usage (
  server_id INTEGER PRIMARY KEY REFERENCES servers(id) ON DELETE CASCADE,
  json TEXT NOT NULL
);
CREATE TABLE samples (
  server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
  t INTEGER NOT NULL,
  cpu REAL NOT NULL, mem REAL NOT NULL, disk REAL NOT NULL, rx REAL NOT NULL, tx REAL NOT NULL,
  PRIMARY KEY (server_id, t)
) WITHOUT ROWID;
CREATE TABLE samples_hourly (
  server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
  t INTEGER NOT NULL,
  cpu REAL NOT NULL, mem REAL NOT NULL, disk REAL NOT NULL, rx REAL NOT NULL, tx REAL NOT NULL,
  PRIMARY KEY (server_id, t)
) WITHOUT ROWID;
CREATE TABLE groups (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  UNIQUE (server_id, name)
);
CREATE TABLE group_samples (
  group_id INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
  t INTEGER NOT NULL, cpu REAL NOT NULL, mem REAL NOT NULL,
  PRIMARY KEY (group_id, t)
) WITHOUT ROWID;
CREATE TABLE group_samples_hourly (
  group_id INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
  t INTEGER NOT NULL, cpu REAL NOT NULL, mem REAL NOT NULL,
  PRIMARY KEY (group_id, t)
) WITHOUT ROWID;
-- open = 0 means over the limit, but not yet for long enough.
CREATE TABLE alerts (
  server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  since INTEGER NOT NULL,
  open INTEGER NOT NULL,
  PRIMARY KEY (server_id, kind)
) WITHOUT ROWID;
-- Written in the transaction that changes the alert, so a restart loses no message.
CREATE TABLE outbox (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  text TEXT NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0,
  next_at INTEGER NOT NULL
);
",
"
ALTER TABLE settings ADD COLUMN webhook_url TEXT NOT NULL DEFAULT '';
ALTER TABLE settings ADD COLUMN muted_until INTEGER NOT NULL DEFAULT 0;
ALTER TABLE servers ADD COLUMN muted_until INTEGER NOT NULL DEFAULT 0;
-- The fullest disk, since when, and the days until it is full at the recent pace.
ALTER TABLE servers ADD COLUMN disk_mount TEXT;
ALTER TABLE servers ADD COLUMN disk_since INTEGER NOT NULL DEFAULT 0;
ALTER TABLE servers ADD COLUMN disk_full_days REAL;
-- Over a limit, but not yet for long enough to be an alert.
CREATE TABLE over_limit (
  server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  since INTEGER NOT NULL,
  PRIMARY KEY (server_id, kind)
) WITHOUT ROWID;
INSERT INTO over_limit (server_id, kind, since) SELECT server_id, kind, since FROM alerts WHERE open = 0;
ALTER TABLE alerts RENAME TO alerts_v1;
-- open_state and resolve_state: 0 waits to be told, 1 told, 2 will not be told.
CREATE TABLE alerts (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  subject TEXT,
  message TEXT NOT NULL,
  resolve_message TEXT NOT NULL DEFAULT '',
  opened_at INTEGER NOT NULL,
  resolved_at INTEGER,
  muted INTEGER NOT NULL DEFAULT 0,
  open_state INTEGER NOT NULL DEFAULT 0,
  resolve_state INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX alerts_server ON alerts (server_id);
CREATE INDEX alerts_open ON alerts (server_id, kind) WHERE resolved_at IS NULL;
CREATE INDEX alerts_waiting ON alerts (id) WHERE (open_state = 0 OR (resolved_at IS NOT NULL AND resolve_state = 0));
-- v0.1.0 told an opening at once, so these are told already, unless there was no Telegram.
INSERT INTO alerts (server_id, kind, message, opened_at, open_state)
SELECT a.server_id, a.kind,
  s.name || ': ' || CASE a.kind WHEN 'offline' THEN 'offline' WHEN 'mem' THEN 'memory over the limit' ELSE a.kind || ' over the limit' END
    || ' (opened before the update).',
  a.since + CASE a.kind WHEN 'cpu' THEN 600 WHEN 'mem' THEN 120 WHEN 'offline' THEN s.offline_secs ELSE 0 END,
  (SELECT iif(telegram_token <> '' AND telegram_chat_id <> '', 1, 2) FROM settings)
FROM alerts_v1 a JOIN servers s ON s.id = a.server_id WHERE a.open = 1;
DROP TABLE alerts_v1;
ALTER TABLE outbox RENAME COLUMN text TO event;
ALTER TABLE outbox ADD COLUMN channel TEXT NOT NULL DEFAULT 'telegram';
UPDATE outbox SET event = json_object('message', event);
CREATE TABLE apps (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
  key TEXT NOT NULL,
  kind TEXT NOT NULL,
  label TEXT NOT NULL,
  watched INTEGER,
  last_seen INTEGER NOT NULL,
  up_since INTEGER NOT NULL,
  missing_secs INTEGER,
  alert_id INTEGER REFERENCES alerts(id) ON DELETE SET NULL,
  UNIQUE (server_id, key)
);
CREATE INDEX apps_alert ON apps (alert_id) WHERE alert_id IS NOT NULL;
-- The first disk scan of each day.
CREATE TABLE disk_snapshots (
  server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
  day INTEGER NOT NULL,
  json TEXT NOT NULL,
  PRIMARY KEY (server_id, day)
);
INSERT INTO disk_snapshots (server_id, day, json)
SELECT server_id, json_extract(json, '$.scanned_at') / 86400, json FROM latest_disk_usage;
",
"
-- password_hash is NULL until the invitation is accepted.
CREATE TABLE users (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  username TEXT NOT NULL UNIQUE,
  email TEXT UNIQUE COLLATE NOCASE,
  admin INTEGER NOT NULL,
  password_hash TEXT,
  totp_secret BLOB,
  totp_pending BLOB,
  totp_last_step INTEGER NOT NULL DEFAULT 0
);
INSERT INTO users (id, username, admin, password_hash, totp_secret, totp_pending, totp_last_step)
SELECT 1, 'admin', 1, password_hash, totp_secret, totp_pending, totp_last_step FROM admin;
CREATE TABLE user_sessions (
  token_hash BLOB PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  expires_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX user_sessions_user ON user_sessions (user_id);
INSERT INTO user_sessions SELECT s.token_hash, u.id, s.expires_at FROM sessions s JOIN users u;
DROP TABLE sessions;
DROP TABLE admin;
-- An invitation or a password reset. At most one per user.
CREATE TABLE user_links (
  user_id INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
  token_hash BLOB NOT NULL UNIQUE,
  expires_at INTEGER NOT NULL
);
CREATE TABLE server_groups (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE COLLATE NOCASE);
CREATE TABLE server_group_servers (
  group_id INTEGER NOT NULL REFERENCES server_groups(id) ON DELETE CASCADE,
  server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
  PRIMARY KEY (group_id, server_id)
) WITHOUT ROWID;
CREATE INDEX server_group_servers_server ON server_group_servers (server_id);
CREATE TABLE user_server_groups (
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  group_id INTEGER NOT NULL REFERENCES server_groups(id) ON DELETE CASCADE,
  PRIMARY KEY (user_id, group_id)
) WITHOUT ROWID;
CREATE INDEX user_server_groups_group ON user_server_groups (group_id);
CREATE TABLE user_servers (
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
  PRIMARY KEY (user_id, server_id)
) WITHOUT ROWID;
CREATE INDEX user_servers_server ON user_servers (server_id);
-- What a viewer may see. The one place that says so.
CREATE VIEW visible AS
  SELECT user_id, server_id FROM user_servers
  UNION
  SELECT u.user_id, s.server_id FROM user_server_groups u JOIN server_group_servers s ON s.group_id = u.group_id;
",
"
-- Recognises the key file that the encrypted columns below need.
ALTER TABLE settings ADD COLUMN key_check BLOB;
CREATE TABLE deployers (
  server_id INTEGER PRIMARY KEY REFERENCES servers(id) ON DELETE CASCADE,
  token_hash BLOB NOT NULL UNIQUE,
  protocol INTEGER,
  version TEXT,
  images TEXT NOT NULL DEFAULT '[]',
  last_seen INTEGER
);
CREATE TABLE projects (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  -- The shared variables, like those of a service.
  secrets BLOB,
  env_keys TEXT NOT NULL DEFAULT '[]',
  refs TEXT NOT NULL DEFAULT '[]',
  UNIQUE (server_id, name)
);
-- What an app and an external service have in common. Each one has a row with the same id in deploy_apps or externals.
CREATE TABLE services (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  x INTEGER NOT NULL DEFAULT 0,
  y INTEGER NOT NULL DEFAULT 0,
  -- Encrypted env values and files. Their names and references are kept apart, so that showing them needs no key.
  secrets BLOB,
  env_keys TEXT NOT NULL DEFAULT '[]',
  refs TEXT NOT NULL DEFAULT '[]',
  UNIQUE (project_id, name)
);
CREATE TABLE externals (
  id INTEGER PRIMARY KEY REFERENCES services(id) ON DELETE CASCADE,
  icon TEXT NOT NULL,
  container TEXT,
  -- From the last report of the server.
  status TEXT NOT NULL DEFAULT 'unknown'
);
CREATE TABLE deploy_apps (
  id INTEGER PRIMARY KEY REFERENCES services(id) ON DELETE CASCADE,
  server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
  -- The name of the app for the deployer. Never changes.
  slug TEXT NOT NULL,
  image TEXT NOT NULL,
  -- The tag that the next deploy brings.
  tag TEXT,
  config TEXT NOT NULL,
  file_paths TEXT NOT NULL DEFAULT '[]',
  -- What the next deploy would change. Worked out when something in the project changes, not when somebody looks.
  changes TEXT NOT NULL DEFAULT '[]',
  status TEXT NOT NULL DEFAULT 'new',
  -- The deploy that serves now, as the deployer says.
  current_id INTEGER,
  token_hash BLOB UNIQUE,
  token_expires_at INTEGER,
  token_last_used INTEGER,
  UNIQUE (server_id, slug)
);
CREATE TABLE deploy_domains (
  server_id INTEGER NOT NULL,
  domain TEXT NOT NULL,
  app_id INTEGER NOT NULL REFERENCES deploy_apps(id) ON DELETE CASCADE,
  PRIMARY KEY (server_id, domain)
) WITHOUT ROWID;
CREATE INDEX deploy_domains_app ON deploy_domains (app_id);
-- The id is the job number on the server, so it must never be used twice.
CREATE TABLE deploys (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  app_id INTEGER NOT NULL REFERENCES deploy_apps(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  tag TEXT NOT NULL,
  digest TEXT,
  status TEXT NOT NULL DEFAULT 'queued',
  step TEXT,
  message TEXT NOT NULL DEFAULT '',
  warnings TEXT NOT NULL DEFAULT '[]',
  by TEXT NOT NULL,
  -- Encrypted: what the deployer gets, and the config it was made from. Empty once nobody can go back to it.
  spec BLOB,
  created_at INTEGER NOT NULL,
  started_at INTEGER,
  finished_at INTEGER
);
CREATE INDEX deploys_app ON deploys (app_id, id);
CREATE UNIQUE INDEX deploys_queued ON deploys (app_id) WHERE status = 'queued';
CREATE UNIQUE INDEX deploys_running ON deploys (app_id) WHERE status = 'running';
CREATE TABLE deploy_activity (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
  at INTEGER NOT NULL,
  by TEXT NOT NULL,
  app TEXT,
  what TEXT NOT NULL
);
CREATE INDEX deploy_activity_server ON deploy_activity (server_id, id);
",
"
-- An AI agent that may do a part of what its user may.
CREATE TABLE connections (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  token_hash BLOB NOT NULL UNIQUE,
  rights TEXT NOT NULL,
  -- 0: only those in connection_servers. Kept apart, so that a list whose last server is deleted does not turn into all.
  all_servers INTEGER NOT NULL,
  -- When it started something in the last hour, as a list of times.
  starts TEXT NOT NULL DEFAULT '[]',
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  last_used INTEGER,
  UNIQUE (user_id, name)
);
CREATE TABLE connection_servers (
  connection_id INTEGER NOT NULL REFERENCES connections(id) ON DELETE CASCADE,
  server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
  PRIMARY KEY (connection_id, server_id)
) WITHOUT ROWID;
CREATE INDEX connection_servers_server ON connection_servers (server_id);
DROP VIEW visible;
-- What was given to a viewer.
CREATE VIEW granted AS
  SELECT user_id, server_id FROM user_servers
  UNION
  SELECT u.user_id, s.server_id FROM user_server_groups u JOIN server_group_servers s ON s.group_id = u.group_id;
-- What somebody who is not an admin in the web app may see. The one place that says so.
-- A connection has the negative of its id here: its servers are those of its list that its user sees now.
CREATE VIEW visible AS
  SELECT user_id, server_id FROM granted
  UNION ALL
  SELECT -c.id, s.id FROM connections c JOIN users u ON u.id = c.user_id JOIN servers s
  WHERE (c.all_servers OR EXISTS (SELECT 1 FROM connection_servers l WHERE l.connection_id = c.id AND l.server_id = s.id))
    AND (u.admin OR EXISTS (SELECT 1 FROM granted g WHERE g.user_id = c.user_id AND g.server_id = s.id));
-- Started through a connection.
ALTER TABLE deploys ADD COLUMN agent INTEGER NOT NULL DEFAULT 0;
-- Failed ones in a row that were started through a connection.
ALTER TABLE deploy_apps ADD COLUMN agent_failures INTEGER NOT NULL DEFAULT 0;
-- Counts the changes of settings, env and files, so that a proposal knows that it is out of date.
ALTER TABLE deploy_apps ADD COLUMN revision INTEGER NOT NULL DEFAULT 0;
CREATE TABLE proposals (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  connection_id INTEGER REFERENCES connections(id) ON DELETE SET NULL,
  by TEXT NOT NULL,
  server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
  -- Without REFERENCES: a proposal for something that was deleted ends as outdated.
  project_id INTEGER NOT NULL,
  app_id INTEGER,
  new_app INTEGER NOT NULL,
  title TEXT NOT NULL,
  reason TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'open',
  -- For the page, without a value of env and files.
  changes TEXT NOT NULL,
  -- Encrypted: the change with its values. Empty once it is decided.
  content BLOB,
  revision INTEGER,
  -- The tag at that time, when the proposal changes it. A deploy moves the tag and nothing else.
  tag TEXT,
  note TEXT,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  decided_at INTEGER,
  decided_by TEXT
);
CREATE INDEX proposals_open ON proposals (connection_id) WHERE status = 'open';
",
"
-- Set for a connection made through the browser: who asked, with the address. Its token_hash is that of the access token.
ALTER TABLE connections ADD COLUMN client TEXT;
ALTER TABLE connections ADD COLUMN client_hash BLOB;
ALTER TABLE connections ADD COLUMN access_ends INTEGER;
-- All refresh tokens of a connection have one part in common. One with that part and another hash was used before.
ALTER TABLE connections ADD COLUMN refresh_family BLOB;
ALTER TABLE connections ADD COLUMN refresh_hash BLOB;
-- Without a new token until then the connection is over, as at expires_at.
ALTER TABLE connections ADD COLUMN refresh_ends INTEGER;
CREATE UNIQUE INDEX connections_refresh ON connections (refresh_family);
-- Who stands behind a proposal, also after its connection expired and is gone. Empty when somebody ended the connection.
ALTER TABLE proposals ADD COLUMN user_id INTEGER;
UPDATE proposals SET user_id = (SELECT user_id FROM connections c WHERE c.id = connection_id);
","
-- The connection of an agent that asked for it, so that what still waits ends with it.
ALTER TABLE deploys ADD COLUMN connection_id INTEGER;
-- Who caused a message that is not an alert. Empty for alerts, which go first.
ALTER TABLE outbox ADD COLUMN who TEXT;
-- When this user's connections sent a message within the last hour.
ALTER TABLE users ADD COLUMN told TEXT NOT NULL DEFAULT '[]';
","
-- Asked for before the hub wrote down by which connection, so the end of that connection would not drop them.
UPDATE deploys SET status = 'superseded', message = 'It waited while the hub was updated. Ask for it again.', finished_at = unixepoch(), spec = NULL
  WHERE agent AND connection_id IS NULL AND status = 'queued';
-- The history keeps so many lines of each person and app.
CREATE INDEX deploy_activity_by ON deploy_activity (server_id, by, app, id);
","
-- How the container of a stopped app ended, as its deployer says.
ALTER TABLE deploy_apps ADD COLUMN exit_code INTEGER;
","
-- The runs of scheduled jobs as the deployer reports them, the newest few of each job.
CREATE TABLE cron_runs (
  id INTEGER PRIMARY KEY,
  app_id INTEGER NOT NULL REFERENCES deploy_apps(id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  started INTEGER NOT NULL,
  secs INTEGER NOT NULL,
  -- running, ok, failed, time_limit or skipped
  outcome TEXT NOT NULL,
  exit_code INTEGER,
  log TEXT NOT NULL,
  UNIQUE (app_id, name, started)
);
-- Open while the newest end of one of its jobs failed.
ALTER TABLE deploy_apps ADD COLUMN cron_alert INTEGER;
","
-- The other projects of the server may use its services as ${project.service.KEY}.
ALTER TABLE projects ADD COLUMN shared INTEGER NOT NULL DEFAULT 0;
","
-- postgres or redis for a database that Temuku runs: the hub makes its image, settings, env and files.
ALTER TABLE deploy_apps ADD COLUMN managed TEXT;
-- Its address on the shared Docker network while it runs, for an SSH tunnel from the owner's machine.
ALTER TABLE deploy_apps ADD COLUMN address TEXT;
-- A removal that deletes the volumes too.
ALTER TABLE deploys ADD COLUMN with_data INTEGER NOT NULL DEFAULT 0;
","
-- What a database that Temuku runs in a shared project keeps for each other project that uses it.
CREATE TABLE tenants (
  id INTEGER PRIMARY KEY,
  app_id INTEGER NOT NULL REFERENCES deploy_apps(id) ON DELETE CASCADE,
  -- NULL once that project is deleted: its database is left over until an admin drops it.
  project_id INTEGER REFERENCES projects(id) ON DELETE SET NULL,
  -- Postgres: the database and its owner role, fixed when made, so a renamed project keeps them. Redis: NULL.
  name TEXT,
  -- Redis: the database number, 1 to 15.
  redis INTEGER,
  -- Postgres: the passwords of the owner role and of the read role once one is used, sealed.
  secrets BLOB,
  -- Counts each change of the passwords; done is the one that Postgres has.
  version INTEGER NOT NULL DEFAULT 1,
  done INTEGER NOT NULL DEFAULT 0,
  UNIQUE (app_id, project_id),
  UNIQUE (app_id, name),
  UNIQUE (app_id, redis)
);
",
"
-- Where the backups go (owner/name on GitHub), and its fine-grained token, sealed.
ALTER TABLE settings ADD COLUMN backup_repository TEXT NOT NULL DEFAULT '';
ALTER TABLE settings ADD COLUMN backup_token BLOB;
-- The age key pair of every backup, made once: the identity (AGE-SECRET-KEY-1...) sealed, the recipient (age1...) plain.
ALTER TABLE settings ADD COLUMN backup_identity BLOB;
ALTER TABLE settings ADD COLUMN backup_recipient TEXT NOT NULL DEFAULT '';
-- The last download of the identity.
ALTER TABLE settings ADD COLUMN backup_key_read_at INTEGER;
ALTER TABLE settings ADD COLUMN backup_key_read_by TEXT;
","
-- Daily backups of a Postgres that Temuku runs: on unless turned off, the newest `backup_keep` days are kept on GitHub.
ALTER TABLE deploy_apps ADD COLUMN backup_off INTEGER NOT NULL DEFAULT 0;
ALTER TABLE deploy_apps ADD COLUMN backup_keep INTEGER NOT NULL DEFAULT 14;
-- Since when backups are due: set when they are turned on, or first seen on with backup settings.
ALTER TABLE deploy_apps ADD COLUMN backup_since INTEGER;
-- Open while the last backup failed or none worked for 26 hours.
ALTER TABLE deploy_apps ADD COLUMN backup_alert INTEGER;
CREATE TABLE backups (
  id INTEGER PRIMARY KEY,
  app_id INTEGER NOT NULL REFERENCES deploy_apps(id) ON DELETE CASCADE,
  started INTEGER NOT NULL,
  ended INTEGER,
  -- running, ok or failed
  outcome TEXT NOT NULL,
  -- Why it failed, in plain English, never a value.
  message TEXT NOT NULL DEFAULT '',
  -- The GitHub release, and [{database, asset, bytes, error}].
  tag TEXT NOT NULL,
  databases TEXT NOT NULL DEFAULT '[]',
  -- Who asked; NULL for the daily one.
  by TEXT
);
CREATE INDEX backups_of_app ON backups (app_id, started);
","
-- Postgres: the owner role of a database restored from a backup, whose name (`name`) is not that of its role. NULL: `name`.
ALTER TABLE tenants ADD COLUMN role TEXT;
-- backup, test (the weekly restore of the newest backup into a temporary database) or restore.
ALTER TABLE backups ADD COLUMN kind TEXT NOT NULL DEFAULT 'backup';
","
-- A GitHub App that the hub settings made for the backups instead of a token: its id and slug, the organization that owns
-- it ('' for the owner's own account), its private key sealed, and once installed the installation. backup_token wins
-- while it is set.
ALTER TABLE settings ADD COLUMN backup_app_id INTEGER;
ALTER TABLE settings ADD COLUMN backup_app_slug TEXT NOT NULL DEFAULT '';
ALTER TABLE settings ADD COLUMN backup_app_org TEXT NOT NULL DEFAULT '';
ALTER TABLE settings ADD COLUMN backup_app_key BLOB;
ALTER TABLE settings ADD COLUMN backup_installation INTEGER;
","
-- What the serving image of an app runs (bun, node, python...), as its deployer read the image, for the logo on the page.
ALTER TABLE deploy_apps ADD COLUMN runtime TEXT;
","
-- Passkeys: the credential id and the public key (the P-256 point or the Ed25519 key) of each.
CREATE TABLE passkeys (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    credential BLOB NOT NULL UNIQUE,
    public_key BLOB NOT NULL,
    alg INTEGER NOT NULL,
    sign_count INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    used_at INTEGER
);
CREATE INDEX passkeys_user ON passkeys (user_id);
","
-- Every integer id becomes a CUID2: cuid_ids() rebuilds the tables after this. The old number stays in old_id where it is
-- part of a name outside the row: the place of a sealed value, a backup release, the job of a container.
ALTER TABLE projects ADD COLUMN old_id INTEGER;
ALTER TABLE services ADD COLUMN old_id INTEGER;
ALTER TABLE deploys ADD COLUMN old_id INTEGER;
ALTER TABLE proposals ADD COLUMN old_id INTEGER;
ALTER TABLE tenants ADD COLUMN old_id INTEGER;
UPDATE projects SET old_id = id;
UPDATE services SET old_id = id;
UPDATE deploys SET old_id = id;
UPDATE proposals SET old_id = id;
UPDATE tenants SET old_id = id;
CREATE INDEX deploys_old ON deploys (old_id) WHERE old_id IS NOT NULL;
-- Lists that were in the order of the id are in that of the time now, with the rowid after it.
DROP INDEX deploys_app;
CREATE INDEX deploys_app ON deploys (app_id, created_at);
DROP INDEX deploy_activity_server;
CREATE INDEX deploy_activity_server ON deploy_activity (server_id, at);
DROP INDEX deploy_activity_by;
CREATE INDEX deploy_activity_by ON deploy_activity (server_id, by, app, at);
DROP VIEW visible;
DROP VIEW granted;
","
-- What the deployer last saw of each domain of an app: waiting for its DNS record, issuing or ready, with the end of the
-- certificate. A JSON list of DomainState.
ALTER TABLE deploy_apps ADD COLUMN domain_states TEXT NOT NULL DEFAULT '[]';
-- The public addresses the deployer found on its server, and one the owner set that wins over them (behind NAT).
ALTER TABLE deployers ADD COLUMN addresses TEXT NOT NULL DEFAULT '[]';
ALTER TABLE servers ADD COLUMN public_address TEXT NOT NULL DEFAULT '';
","
-- Each domain of an app that worked once, with the time it started to fail or 0, for the alerts of domains.
ALTER TABLE deploy_apps ADD COLUMN domain_watch TEXT NOT NULL DEFAULT '{}';
","
-- The Cloudflare API token that adds DNS records, sealed like the other secrets of the settings; '' is none.
ALTER TABLE settings ADD COLUMN cloudflare_token TEXT NOT NULL DEFAULT '';
","
-- The backups of the hub itself. ok: NULL until it ended. message: why it failed, or why older ones could not be deleted.
CREATE TABLE hub_backups (
  started INTEGER NOT NULL,
  ended INTEGER,
  ok INTEGER,
  bytes INTEGER NOT NULL DEFAULT 0,
  message TEXT NOT NULL DEFAULT '',
  -- The GitHub release.
  tag TEXT NOT NULL
);
","
-- 1.5.0. Apps of an isolated project have a Docker network of their own. Existing projects are switched on one by one.
ALTER TABLE projects ADD COLUMN isolated INTEGER NOT NULL DEFAULT 0;
-- Why the serving version fails and since when, a JSON Failing or 'null', and the open alert about it.
ALTER TABLE deploy_apps ADD COLUMN failing TEXT NOT NULL DEFAULT 'null';
ALTER TABLE deploy_apps ADD COLUMN health_alert TEXT;
-- Hours between two backups of a service: 1, 6, 12 or 24.
ALTER TABLE deploy_apps ADD COLUMN backup_hours INTEGER NOT NULL DEFAULT 6;
-- Requests of each app per minute, kept a day, and per hour, kept 30 days. Response times in milliseconds.
CREATE TABLE app_traffic (
  app_id TEXT NOT NULL REFERENCES deploy_apps(id) ON DELETE CASCADE,
  t INTEGER NOT NULL,
  requests INTEGER NOT NULL, client_errors INTEGER NOT NULL, server_errors INTEGER NOT NULL,
  p50 INTEGER, p95 INTEGER,
  PRIMARY KEY (app_id, t)
) WITHOUT ROWID;
CREATE TABLE app_traffic_hourly (
  app_id TEXT NOT NULL REFERENCES deploy_apps(id) ON DELETE CASCADE,
  t INTEGER NOT NULL,
  requests INTEGER NOT NULL, client_errors INTEGER NOT NULL, server_errors INTEGER NOT NULL,
  p50 INTEGER, p95 INTEGER,
  PRIMARY KEY (app_id, t)
) WITHOUT ROWID;
-- Who logged in and who changed users, settings, servers and tokens. Never a value. Deploys stay in deploy_activity.
CREATE TABLE audit (
  id TEXT PRIMARY KEY NOT NULL DEFAULT (cuid()),
  at INTEGER NOT NULL,
  -- The name at that time: the user may be gone later. The name that was typed for a login that failed is never stored.
  by TEXT NOT NULL,
  -- Whose entries are counted together: the id of a user, '' for strangers. A new name gives no new count.
  user_id TEXT NOT NULL DEFAULT '',
  address TEXT NOT NULL DEFAULT '',
  what TEXT NOT NULL
);
CREATE INDEX audit_at ON audit (at);
CREATE INDEX audit_user ON audit (user_id, at);
-- The S3 bucket for the second copy of backups. The keys are sealed. bucket_error: why the last copy failed, '' when it worked.
ALTER TABLE settings ADD COLUMN bucket_endpoint TEXT NOT NULL DEFAULT '';
ALTER TABLE settings ADD COLUMN bucket_region TEXT NOT NULL DEFAULT 'auto';
ALTER TABLE settings ADD COLUMN bucket_name TEXT NOT NULL DEFAULT '';
ALTER TABLE settings ADD COLUMN bucket_access_key BLOB;
ALTER TABLE settings ADD COLUMN bucket_secret_key BLOB;
ALTER TABLE settings ADD COLUMN bucket_error TEXT NOT NULL DEFAULT '';
ALTER TABLE settings ADD COLUMN bucket_worked_at INTEGER;
-- The addresses that a deployer with this token connected from, the newest last: a stolen token shows up as another one.
ALTER TABLE deployers ADD COLUMN seen_from TEXT NOT NULL DEFAULT '[]';
-- TOTP secrets are sealed: a blob is, and text is the hex of an older one that the hub seals at the start.
UPDATE users SET totp_secret = hex(totp_secret) WHERE totp_secret IS NOT NULL;
UPDATE users SET totp_pending = hex(totp_pending) WHERE totp_pending IS NOT NULL;
"];

/// The migration after which `cuid_ids` runs.
const CUID_IDS: usize = 20;

/// Each column that held an integer id, with the table whose id it is. Columns without REFERENCES are here too.
pub(crate) const INTEGER_IDS: &[(&str, &str, &str)] = &[
    ("servers", "id", "servers"),
    ("latest_report", "server_id", "servers"),
    ("latest_disk_usage", "server_id", "servers"),
    ("samples", "server_id", "servers"),
    ("samples_hourly", "server_id", "servers"),
    ("groups", "id", "groups"),
    ("groups", "server_id", "servers"),
    ("group_samples", "group_id", "groups"),
    ("group_samples_hourly", "group_id", "groups"),
    ("outbox", "id", "outbox"),
    ("over_limit", "server_id", "servers"),
    ("alerts", "id", "alerts"),
    ("alerts", "server_id", "servers"),
    ("apps", "id", "apps"),
    ("apps", "server_id", "servers"),
    ("apps", "alert_id", "alerts"),
    ("disk_snapshots", "server_id", "servers"),
    ("users", "id", "users"),
    ("user_sessions", "user_id", "users"),
    ("user_links", "user_id", "users"),
    ("server_groups", "id", "server_groups"),
    ("server_group_servers", "group_id", "server_groups"),
    ("server_group_servers", "server_id", "servers"),
    ("user_server_groups", "user_id", "users"),
    ("user_server_groups", "group_id", "server_groups"),
    ("user_servers", "user_id", "users"),
    ("user_servers", "server_id", "servers"),
    ("deployers", "server_id", "servers"),
    ("projects", "id", "projects"),
    ("projects", "server_id", "servers"),
    ("services", "id", "services"),
    ("services", "project_id", "projects"),
    ("externals", "id", "services"),
    ("deploy_apps", "id", "services"),
    ("deploy_apps", "server_id", "servers"),
    ("deploy_apps", "current_id", "deploys"),
    ("deploy_apps", "cron_alert", "alerts"),
    ("deploy_apps", "backup_alert", "alerts"),
    ("deploy_domains", "server_id", "servers"),
    ("deploy_domains", "app_id", "services"),
    ("deploys", "id", "deploys"),
    ("deploys", "app_id", "services"),
    ("deploys", "connection_id", "connections"),
    ("deploy_activity", "id", "deploy_activity"),
    ("deploy_activity", "server_id", "servers"),
    ("connections", "id", "connections"),
    ("connections", "user_id", "users"),
    ("connection_servers", "connection_id", "connections"),
    ("connection_servers", "server_id", "servers"),
    ("proposals", "id", "proposals"),
    ("proposals", "connection_id", "connections"),
    ("proposals", "server_id", "servers"),
    ("proposals", "project_id", "projects"),
    ("proposals", "app_id", "services"),
    ("proposals", "user_id", "users"),
    ("cron_runs", "id", "cron_runs"),
    ("cron_runs", "app_id", "services"),
    ("tenants", "id", "tenants"),
    ("tenants", "app_id", "services"),
    ("tenants", "project_id", "projects"),
    ("backups", "id", "backups"),
    ("backups", "app_id", "services"),
    ("passkeys", "id", "passkeys"),
    ("passkeys", "user_id", "users"),
];

/// What somebody who is not an admin in the web app may see, as `granted` and `visible` say it since ids are CUID2s.
const VIEWS: &str = "
-- What was given to a viewer.
CREATE VIEW granted AS
  SELECT user_id, server_id FROM user_servers
  UNION
  SELECT u.user_id, s.server_id FROM user_server_groups u JOIN server_group_servers s ON s.group_id = u.group_id;
-- What somebody who is not an admin in the web app may see. The one place that says so.
-- A connection is here under its own id: its servers are those of its list that its user sees now.
CREATE VIEW visible AS
  SELECT user_id, server_id FROM granted
  UNION ALL
  SELECT c.id, s.id FROM connections c JOIN users u ON u.id = c.user_id JOIN servers s
  WHERE (c.all_servers OR EXISTS (SELECT 1 FROM connection_servers l WHERE l.connection_id = c.id AND l.server_id = s.id))
    AND (u.admin OR EXISTS (SELECT 1 FROM granted g WHERE g.user_id = c.user_id AND g.server_id = s.id));
";

/// A new id: a CUID2 of 24 characters, a letter and then a-z and 0-9, from the system's random source.
pub fn cuid() -> String {
    const ALPHABET: &[u8; 36] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut id = String::with_capacity(24);
    while id.len() < 24 {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).expect("the system has no random source");
        for b in bytes {
            let range = if id.is_empty() { 26 } else { 36 };
            // A byte past the last whole multiple would make the first characters likelier.
            if usize::from(b) < 256 / range * range && id.len() < 24 {
                id.push(char::from(ALPHABET[usize::from(b) % range]));
            }
        }
    }
    id
}

/// `col INTEGER` as a column, not as the end of a longer name.
fn column_at(sql: &str, column: &str, from: usize) -> Option<usize> {
    let wanted = format!("{column} INTEGER");
    let mut at = from;
    while let Some(found) = sql[at..].find(&wanted).map(|i| i + at) {
        if sql[..found].ends_with(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
            return Some(found);
        }
        at = found + 1;
    }
    None
}

/// Rebuilds every table with an integer id or a column that points at one: each old number gets one new CUID2, also a
/// number that points at a row that is gone, so that every link stays as it was. Rows keep their rowid, so their order
/// stays. Foreign keys are off while it runs; the caller checks them after.
fn cuid_ids(tx: &rusqlite::Transaction) -> Result<(), Box<dyn std::error::Error>> {
    let mut targets: Vec<&str> = INTEGER_IDS.iter().map(|(_, _, target)| *target).collect();
    targets.sort_unstable();
    targets.dedup();
    for target in &targets {
        let used: Vec<String> = INTEGER_IDS.iter().filter(|(_, _, t)| t == target)
            .map(|(table, column, _)| format!("SELECT {column} AS old FROM {table} WHERE {column} IS NOT NULL")).collect();
        tx.execute_batch(&format!(
            "CREATE TEMP TABLE ids_{target} (old INTEGER PRIMARY KEY, new TEXT NOT NULL UNIQUE);
             INSERT INTO ids_{target} (old, new) SELECT old, cuid() FROM ({});",
            used.join(" UNION ")
        ))?;
    }
    let mut tables: Vec<&str> = INTEGER_IDS.iter().map(|(table, _, _)| *table).collect();
    tables.sort_unstable();
    tables.dedup();
    let mut indexes = Vec::new();
    for table in &tables {
        let sql: String = tx.query_row("SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?", [table], |r| r.get(0))?;
        let mut new = sql.replacen(&format!("CREATE TABLE {table} "), &format!("CREATE TABLE {table}__new "), 1);
        assert_ne!(new, sql, "the table {table} is made as CREATE TABLE {table} (");
        let mut copied = Vec::new();
        for (_, column, target) in INTEGER_IDS.iter().filter(|(t, _, _)| t == table) {
            let at = column_at(&new, column, 0).ok_or_else(|| format!("{table}.{column} is not an INTEGER column"))?;
            let rest = &new[at + column.len() + " INTEGER".len()..];
            let own = target == table;
            let replaced = if let Some(rest) = rest.strip_prefix(" PRIMARY KEY AUTOINCREMENT").or_else(|| rest.strip_prefix(" PRIMARY KEY")) {
                let default = if own { " DEFAULT (cuid())" } else { "" };
                format!("{column} TEXT NOT NULL PRIMARY KEY{default}{rest}")
            } else {
                format!("{column} TEXT{rest}")
            };
            new = format!("{}{replaced}", &new[..at]);
            copied.push((*column, *target));
        }
        tx.execute_batch(&new)?;
        let columns: Vec<String> = tx.prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        let values: Vec<String> = columns.iter().map(|c| match copied.iter().find(|(column, _)| column == c) {
            Some((_, target)) => format!("(SELECT new FROM ids_{target} WHERE old = t.{c})"),
            None => format!("t.{c}"),
        }).collect();
        let rowid = !sql.contains("WITHOUT ROWID");
        let (into, from) = if rowid { ("rowid, ", "t.rowid, ") } else { ("", "") };
        tx.execute_batch(&format!(
            "INSERT INTO {table}__new ({into}{}) SELECT {from}{} FROM {table} t;",
            columns.join(", "),
            values.join(", ")
        ))?;
        let mut stmt = tx.prepare("SELECT sql FROM sqlite_schema WHERE type = 'index' AND tbl_name = ? AND sql IS NOT NULL")?;
        indexes.extend(stmt.query_map([&table], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?);
    }
    for table in &tables {
        tx.execute_batch(&format!("DROP TABLE {table}; ALTER TABLE {table}__new RENAME TO {table};"))?;
    }
    for index in indexes {
        tx.execute_batch(&index)?;
    }
    tx.execute_batch(VIEWS)?;
    for target in &targets {
        tx.execute_batch(&format!("DROP TABLE ids_{target};"))?;
    }
    Ok(())
}

/// For the migration and for the DEFAULT of every id.
fn add_cuid(conn: &Connection) -> rusqlite::Result<()> {
    use rusqlite::functions::FunctionFlags;
    conn.create_scalar_function("cuid", 0, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_INNOCUOUS, |_| Ok(cuid()))
}

pub fn open(dir: &Path) -> Result<Connection, Box<dyn std::error::Error>> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    if fs::metadata(dir)?.permissions().mode() & 0o077 != 0 {
        // A folder that somebody mounted can belong to another user. The files in it are closed all the same.
        if let Err(e) = fs::set_permissions(dir, fs::Permissions::from_mode(0o700)) {
            eprintln!("Other users of this computer can look into {}, and the hub may not change that ({e}). Close it with chmod 700.", dir.display());
        }
    }
    let path = dir.join("temuku.db");
    // Made here, because SQLite would make it readable for everybody first. The WAL files inherit this mode.
    fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let mut conn = Connection::open(&path)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    // The image has no /tmp: temporary tables and sorts (the migration to CUID2) stay in memory.
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.set_prepared_statement_cache_capacity(64);
    add_cuid(&conn)?;
    migrate(&mut conn)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    Ok(conn)
}

/// Writes the database as it is now into the empty file `to`. Over a connection of its own, so nothing waits for it.
pub fn copy(dir: &Path, to: &Path) -> rusqlite::Result<()> {
    let conn = Connection::open_with_flags(dir.join("temuku.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    // The defaults of the tables name it.
    add_cuid(&conn)?;
    conn.execute("VACUUM INTO ?", [to.to_string_lossy()]).map(drop)
}

/// Off while it runs: a rebuilt table is dropped, which would delete what points at it.
fn migrate(conn: &mut Connection) -> Result<(), Box<dyn std::error::Error>> {
    conn.pragma_update(None, "foreign_keys", false)?;
    let version: usize = conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? as usize;
    if version > MIGRATIONS.len() {
        return Err("the database was written by a newer version of temuku-hub".into());
    }
    let broken = |tx: &rusqlite::Transaction| tx.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r.get::<_, i64>(0));
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(version) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        if i + 1 == CUID_IDS {
            // A row that pointed at nothing before still does: the hub starts, as it did with it.
            let before = broken(&tx)?;
            cuid_ids(&tx)?;
            if broken(&tx)? > before {
                return Err("the new ids left a row that points at nothing; the database stays as it was".into());
            }
        }
        tx.pragma_update(None, "user_version", i as i64 + 1)?;
        tx.commit()?;
    }
    Ok(())
}

fn ids(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<String>> {
    conn.prepare_cached(sql)?.query_map([], |r| r.get(0))?.collect()
}

/// Drops what is older or newer. Two statements, because one with OR would read every row.
pub fn keep(conn: &Connection, table: &str, owner: &str, id: &str, from: i64, to: i64) -> rusqlite::Result<()> {
    conn.prepare_cached(&format!("DELETE FROM {table} WHERE {owner} = ? AND t < ?"))?.execute(params![id, from])?;
    conn.prepare_cached(&format!("DELETE FROM {table} WHERE {owner} = ? AND t > ?"))?.execute(params![id, to]).map(drop)
}

/// Recomputes hourly averages from the last stored hour on, drops what is past retention and renews the disk forecasts.
/// `lock` is taken once per server, so reports are not held up for long.
pub fn maintain(lock: &std::sync::Mutex<Connection>, now: i64) -> rusqlite::Result<()> {
    // In whole hours: the last stored hour is computed again at every run, from what is still there.
    let (day, month) = ((now - DAY) / 3600 * 3600, now - 30 * DAY);
    // Left by a clock that was wrong. They would count as the last stored hour until that time comes.
    let ahead = now + 3600;
    let servers = ids(&crate::lock(lock), "SELECT id FROM servers")?;
    for id in servers {
        let mut conn = crate::lock(lock);
        let tx = conn.transaction()?;
        tx.prepare_cached(
            "INSERT OR REPLACE INTO samples_hourly
             SELECT server_id, t / 3600 * 3600, avg(cpu), avg(mem), avg(disk), avg(rx), avg(tx) FROM samples
             WHERE server_id = ?1 AND t >= coalesce((SELECT max(t) FROM samples_hourly WHERE server_id = ?1), 0)
             GROUP BY t / 3600",
        )?
        .execute([&id])?;
        keep(&tx, "samples", "server_id", &id, day, ahead)?;
        keep(&tx, "samples_hourly", "server_id", &id, month, ahead)?;
        let groups: Vec<String> = tx
            .prepare_cached("SELECT id FROM groups WHERE server_id = ?")?
            .query_map([&id], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for group in groups {
            tx.prepare_cached(
                "INSERT OR REPLACE INTO group_samples_hourly
                 SELECT group_id, t / 3600 * 3600, avg(cpu), avg(mem) FROM group_samples
                 WHERE group_id = ?1 AND t >= coalesce((SELECT max(t) FROM group_samples_hourly WHERE group_id = ?1), 0)
                 GROUP BY t / 3600",
            )?
            .execute([&group])?;
            keep(&tx, "group_samples", "group_id", &group, day, ahead)?;
            keep(&tx, "group_samples_hourly", "group_id", &group, month, ahead)?;
        }
        crate::traffic::rollup(&tx, &id, day, month, ahead)?;
        // Containers get a new name on each deploy: forget the ones with no history left.
        tx.execute(
            "DELETE FROM groups WHERE server_id = ?
             AND NOT EXISTS (SELECT 1 FROM group_samples WHERE group_id = groups.id)
             AND NOT EXISTS (SELECT 1 FROM group_samples_hourly WHERE group_id = groups.id)",
            [&id],
        )?;
        tx.execute("DELETE FROM alerts WHERE server_id = ? AND resolved_at IS NOT NULL AND opened_at < ?", params![id, now - 90 * DAY])?;
        tx.execute("DELETE FROM disk_snapshots WHERE server_id = ? AND day < ?", params![id, now / DAY - 30])?;
        tx.execute(
            "DELETE FROM apps WHERE server_id = ? AND watched IS NOT 1 AND missing_secs IS NOT NULL AND last_seen < ?",
            params![id, now - 7 * DAY],
        )?;
        crate::disk::refresh_forecast(&tx, &id, now)?;
        tx.commit()?;
    }
    let conn = crate::lock(lock);
    conn.execute("DELETE FROM user_sessions WHERE expires_at < ?", [&now])?;
    // They stay in the list for a while, so that somebody can see why an agent stopped.
    conn.execute("DELETE FROM connections WHERE coalesce(refresh_ends, expires_at) < ?", [now - 30 * DAY])?;
    conn.execute("DELETE FROM proposals WHERE status <> 'open' AND created_at < ?", [now - 90 * DAY])?;
    crate::audit::forget_old(&conn, now)?;
    Ok(())
}
