# Core API

Shared types live in `crates/proto/src/lib.rs` (agent reports) and `web/src/types.ts` (browser API). All payloads use JSON, Unix timestamps in seconds, and sizes in bytes.

Successful responses return the payload directly. Errors return `{"error":{"code","message"}}` with an appropriate HTTP status and plain-English guidance.

## Agent to hub

### Periodic reports

`POST /api/agent/report` with `Authorization: Bearer tmk_...`, `Content-Encoding: gzip`, and body `Report`.

- Returns `204` on success, `401` for unknown or revoked tokens (the agent retries slowly), and `413` above 1 MB compressed or 8 MB inflated.
- Responses carry no commands.

### Live WebSocket

`GET /api/agent/live` with the same `Authorization` header over TLS. This channel is optional and only powers 1-second live metrics; reports, history, and alerts work without it.

- **Hub to agent**: sends `"fast"` (stream 1-second samples while any browser event stream is open), `"normal"` (stop, sent 5 s after the last stream closes), and pings every 20 s. On any unexpected message, payload over 1 KB, or more than 120 messages / 256 KB per minute, the agent disconnects and waits 5 minutes.
- **Agent to hub**: sends binary gzipped `Report` frames without `disk_usage`, at most once per second. Above 128 KB JSON, only machine totals are forwarded. Live frames are displayed only, never persisted, and never trigger alerts. Text frames, invalid reports, or more than 100 messages in 20 s close the socket.
- **Rejection**: `401` for bad tokens, `403` if an `Origin` header is present, `426` without WebSocket upgrade. Tokens are never read from query strings.
- **Concurrency**: one live socket per server. A new connection, token rotation, or server deletion immediately closes the previous socket.

## Public

| Method and path | Result |
|---|---|
| `GET /healthz` | `ok` |
| `GET /install.sh` | Embedded agent installer (`install/agent.sh`) |
| `GET /download/temuku-agent-linux-{amd64,arm64}[.sha256]` | Serves from `TEMUKU_AGENT_DIR` or redirects to the matching GitHub release. Caps concurrent downloads at 16 (5 min max each) and redirects overflow |

## Browser

Browser endpoints authenticate with the `temuku_session` cookie (`HttpOnly`, `SameSite=Strict`). When `TEMUKU_PUBLIC_URL` uses HTTPS, both `temuku_session` and `temuku_device` use the `__Host-` prefix and `Secure` flag (upgrading to v1.0 logs users out once).

| Method and path | Body | Result |
|---|---|---|
| `GET /api/me` (public) | | `Me` |
| `POST /api/setup` (public, first user only) | `{code, username, email?, password}` (case-insensitive setup code) | `204`, creates first admin session, deletes `setup-code`; `401 invalid_setup_code`, `409 already_set_up` |
| `POST /api/login` (public) | `{login, password, code?}` (`login` is username or email) | `204`; `401 invalid_login`, `totp_required` or `invalid_code`; `429 too_many_attempts`, `too_many_codes` or `busy` |
| `POST /api/passkey/challenge` (public) | | `{challenge, rp_id}` for `navigator.credentials.get` |
| `POST /api/passkey/login` (public) | `{id, client_data, authenticator_data, signature}` (base64url) | `204` + session (no TOTP needed); `401 invalid_passkey`. Single-use challenge; RP is `TEMUKU_PUBLIC_URL` host (domain or localhost). Password reset removes all passkeys |
| `POST /api/link/check` (public) | `{token}` | `LinkInfo`; `400 invalid_link` |
| `POST /api/link/accept` (public) | `{token, username?, email?, password}` | `204` + session (reset links ignore username/email) |
| `PATCH /api/me` | `{username, email}` (empty clears email) | `204`; `409 username_taken`, `email_taken` |
| `POST /api/me/password` | `{current, password}` | `204` (ends other sessions); `400 invalid_password` |
| `POST /api/logout` | | `204` |
| `POST /api/totp/start` | | `{secret, otpauth_url}` |
| `POST /api/totp/enable` | `{code, password}` | `204`; `400 invalid_password`, `invalid_code` |
| `POST /api/totp/disable` | `{password, code}` | `204` |
| `GET /api/passkeys` | | `{id, name, credential, created_at, used_at}[]` (`credential` is base64url WebAuthn ID) |
| `POST /api/passkeys/challenge` | | `{challenge, rp_id}` for `navigator.credentials.create` (valid 5 min) |
| `POST /api/passkeys` | `{name, id, client_data, authenticator_data, public_key, alg}` (`alg` `-7` ES256 or `-8` EdDSA) | `201 {id}`; `400 invalid_passkey`, `unsupported_passkey`; `409 passkey_exists`, `too_many_passkeys` (max 20) |
| `DELETE /api/passkeys/{id}` | | `204` |
| `GET /api/servers` | | `ServerSummary[]` |
| `POST /api/servers` (admin) | `{name}` | `Enrolled` (token shown once in install command) |
| `GET /api/servers/{id}` | | `ServerDetail` |
| `PATCH /api/servers/{id}` (admin) | `{name?, thresholds?, public_address?}` (`public_address` overrides detected IPs; `""` clears) | `ServerSummary`; `400 invalid_address` |
| `DELETE /api/servers/{id}` (admin) | | `204` |
| `POST /api/servers/{id}/rotate` (admin) | | `Enrolled` (revokes old token) |
| `GET /api/servers/{id}/history?range=24h` | | `Point[]` (add `&group=NAME` for `GroupPoint[]`) |
| `GET /api/servers/{id}/apps` | | `WatchedApp[]` (down first, then by label) |
| `PUT /api/servers/{id}/apps` (admin) | `{key, watched}` | `WatchedApp[]` |
| `GET /api/servers/{id}/growth?days=7` | `days` 1 to 30 | `Growth` |
| `POST /api/servers/{id}/mute` (admin) | `{minutes}` (0 to 10080; `0` unmutes) | `ServerSummary` |
| `GET /api/alerts?server=ID&before=ID&limit=50` | All optional (max `limit` 200) | `AlertPage` (newest first) |
| `GET /api/settings` (admin) | | `Settings` |
| `PUT /api/settings` (admin) | `{telegram_token?, webhook_url?, telegram_chat_id, ping_url}` (omit to keep, `""` to clear) | `Settings` |
| `POST /api/settings/test-telegram`, `POST /api/settings/test-webhook` (admin) | | `204` |
| `PUT /api/settings/cloudflare` (admin) | `{token}` (`""` clears) | `204` after verifying zone access; `400 invalid_cloudflare_token`, `cloudflare_token_refused`, `cloudflare_no_zone` |
| `GET /api/settings/backups` (admin) | | `BackupSettings` |
| `PUT /api/settings/backups` (admin) | `{repository, token}` (`owner/name` + fine-grained `github_pat_...` with Contents R/W) | `BackupSettings`; `400` validation errors or `502` GitHub errors (nothing saved on error) |
| `GET /api/settings/bucket` (admin) | | `BucketSettings` ([setup](../guides/backup-bucket.md)) |
| `PUT /api/settings/bucket` (admin) | `{endpoint, region?, name, access_key?, secret_key?}` (left out or empty keys stay) | `BucketSettings` after a test file was written; `400 bucket_refused`, `invalid_endpoint`, `invalid_bucket`, `missing_keys` |
| `DELETE /api/settings/bucket` (admin) | | `204` (its files stay) |
| `POST /api/settings/backups/key` (admin) | | `{identity}` (`AGE-SECRET-KEY-1...`), logged and alerted; `409 backups_not_set` |
| `POST /api/settings/backups/github/start` (admin) | `{organization?}` | `{url, manifest, state}` (state valid 10 min, single use); `409 public_url_not_https` |
| `POST /api/settings/backups/github/created` (admin) | `{code, state}` | `{install_url}` (seals App private key, drops client/webhook secrets); `400` on invalid state |
| `POST /api/settings/backups/github/installed` (admin) | `{installation_id?, repository?}` | `{repositories: [{full_name, private}], settings}`; `400 foreign_installation`, `409 not_installed`. Auto-selects if one private repo exists |
| `DELETE /api/settings/backups/github` (admin) | | `{app_url, settings}` (best-effort uninstall) |
| `POST /api/mute` (admin) | `{minutes}` (global mute) | `Settings` |
| `GET /api/users` (admin) | | `User[]` (sorted by username) |
| `POST /api/users` (admin) | `{username, role, group_ids, server_ids}` | `Invited` (single-use 7-day link); `409 username_taken` |
| `PATCH /api/users/{id}` (admin) | `{role?, group_ids?, server_ids?}` | `User`; `409 last_admin` |
| `DELETE /api/users/{id}` (admin) | | `204`; `409 last_admin` |
| `POST /api/users/{id}/link` (admin) | | `Invited` (7-day invite or 24-hour password reset; revokes prior links) |
| `GET /api/groups` (admin) | | `ServerGroup[]` (sorted by name) |
| `POST /api/groups` (admin) | `{name, server_ids}` | `ServerGroup`; `409 name_taken` |
| `PATCH /api/groups/{id}` (admin) | `{name?, server_ids?}` | `ServerGroup` |
| `DELETE /api/groups/{id}` (admin) | | `204` (servers remain, group members lose access) |
| `GET /api/audit?before=ID` (admin) | | `{id, at, by, address, what}[]`, newest first, 100 a page ([rules](#audit-log)) |
| `GET /api/events?server=` | | SSE stream: `server` (`ServerSummary`), `live` (`Live`, 1 s updates), `server_deleted` (`{id}`) |

Unknown non-`/api` paths serve `index.html` for the web app.

```ts
type Role = 'admin' | 'viewer'
type Me = { setup_required: boolean; authenticated: boolean; totp_enabled: boolean; version: string
  user: { id: string; username: string; email: string | null; role: Role } | null } // null before login
type LinkInfo = { kind: 'invite' | 'reset'; username: string; email: string | null }
type User = { id: string; username: string; email: string | null; role: Role; status: 'invited' | 'active'; totp_enabled: boolean
  group_ids: string[]; server_ids: string[] // direct assignments only
  link_expires_at: number | null }          // unused link expiry
type Invited = { user: User; link: string } // https://hub/welcome#TOKEN
type ServerGroup = { id: string; name: string; server_ids: string[]; user_ids: string[] }
type BucketSettings = { set: boolean; endpoint: string; region: string; name: string // never the keys
  error: string; worked_at: number | null } // why the last copy failed, or ''
type BackupSettings = { set: boolean; repository: string | null
  public_key: string | null // age1..., created on first save and kept across repo changes
  key_downloaded_at: number | null; key_downloaded_by: string | null
  hub: null | { at: number; ok: boolean; message: string; bytes: number // newest backup of the hub's own data
    tag: string; worked_at: number | null } }
```

## Rules

### Access and accounts

- Admins have full access. Viewers only read servers assigned directly or via a group; all other servers return `404` and are hidden from lists, alerts, and events. Admin routes return `403 admin_only` to viewers.
- First-time setup requires a 10-character alphanumeric code printed on startup and saved in `setup-code` (`0600`) until the first admin is created. `temuku-hub reset-password` bypasses it. At least one active admin must always exist.
- Usernames are 2 to 32 lowercase characters (`a-z`, `0-9`, `.`, `-`, `_`). Emails are optional, case-insensitive, unique, and up to 254 characters.
- Invite and reset links carry a random 256-bit token in the URL fragment (`#`) so it never hits logs; only its hash is stored. Accepting a reset link ends all sessions and disables TOTP.
- Deleting an admin, demoting them, or resetting their password invalidates all open invite/reset links across the hub.
- Changing a viewer's role or server access immediately closes their SSE streams; browsers reload `/api/me` and `/api/servers` on reconnect.
- Failed logins are limited to 10 within the last 15 minutes per IP (IPv6: per /64) and 100 globally. Returning browsers (`temuku_device` cookie, valid 1 year, cleared on password reset) get a count of their own for that user. Passkeys, TOTP accounts, invites, and resets bypass the global cap. Unknown usernames and wrong passwords return the same response in constant time. Restarting the hub resets counters.
- Wrong TOTP codes after the right password also count for the account: 5 within 15 minutes from browsers without its `temuku_device` cookie, whatever their address. Then their codes get `429 too_many_codes` without being checked, at login and when TOTP is turned off. Returning browsers and passkeys are not affected, and a new password starts a new count. From the third wrong code on, at most once in 15 minutes, the owner gets a message (event `login`, sent like an alert) and the audit log an entry.
- Passwords are checked one at a time for returning browsers, open sessions, and links, and separately one at a time for strangers. Whoever waits longer than 10 s gets `429 busy`, which is not a failed attempt. Passkeys never wait.
- The IP comes from the last entry of `X-Forwarded-For` when the peer has a private or loopback address and a proxy is declared (`TEMUKU_BEHIND_PROXY`). Otherwise it is that of the peer.
- Event streams are limited to 20 per login and 60 per user (`429 too_many_streams`). A browser that falls 256 events behind loses its stream, connects again, and reloads everything, as after any break.

### Audit log

- Holds logins, failed logins, and changes of passwords, TOTP, passkeys, invites, users, roles, groups, settings (which one, never its value), mutes, servers, agent and deployer tokens, and AI connections, downloads of the backup key, and key rotation. What happens to apps, projects, and proposals is in the activity of the server only ([deployer.md](deployer.md#hub-api)). New deployer tokens and connections are in both, because that activity goes with the server and holds no address.
- `by` is the name at that time, `the command line` for `temuku-hub` commands, and empty for a failed login, whose typed name is never stored. `address` is an IPv4 address, an IPv6 /64, or empty.
- Kept for 90 days. Failed logins: one entry per address in 15 minutes and 100 in 24 hours in total. Everything else: 200 in 24 hours per user. One more entry says that the rest is not listed, so nobody can fill the disk or push out older entries.

### Telemetry, alerts, and notifications

- Machine totals are sampled every 10 s and groups every 5 min (kept 24 h); hourly averages are kept 30 d. Full server reports persist once per minute.
- Default thresholds: CPU 90% (10 min), RAM 90% (2 min), disk 85%, offline 120 s. Notifications name the top consumer.
- Labeled project apps (`project/app`) are watched automatically after 30 min; other containers and services require opt-in. Missing for 5 min opens an `app` alert (excluding offline gaps and unnamed 12-hex containers). Unwatched apps unseen for 7 d are pruned; turning watching off silently resolves open alerts.
- An app that runs but does not work opens a `health` alert after 2 minutes ([deployer.md](deployer.md#health-while-it-serves)).
- Scheduled job failures open a `cron` alert ([deployer.md](deployer.md#scheduled-jobs)); backup or restore-test failures, two intervals without a successful backup, or a day of failed copies in the bucket open a `backup` alert ([deployer.md](deployer.md#backups)). A failed backup of the hub's own data only notifies ([deployer.md](deployer.md#hub-data)).
- SSD forecast uses 3 to 14 days of hourly averages since the last drop. `disk_soon` opens at 7 days or fewer, resolves at 10 days or more, and stays suppressed while `disk` is open.
- Alert history is kept for 90 days. Muting suppresses notifications without stopping logging; alerts still open when mute ends are sent then.
- Disk growth compares the newest scan against the first scan of each day (up to 30 days), omitting unchanged items and folders present in only one scan.
- Notifications deliver independently to Telegram and the webhook (10 s timeout, no redirects, private/loopback allowed for self-hosted receivers; link-local and cloud metadata addresses refused, also when a name leads there). Discord receives `{"content", "allowed_mentions": {"parse": []}}`, Slack receives `{"text"}`, and custom webhooks receive `{"event": "opened" | "resolved" | "test", "kind", "server", "subject", "message", "at"}`. Other events are `deploy`, `connection`, `backup`, and `login`. Non-alert events (`deploy`, `connection`, `backup`) pace at 1 per 5 s per channel (max 50 queued per actor/app).
- Telegram tokens, webhook URLs, ping URLs, and TOTP secrets are encrypted at rest in the database ([key and rotation](deployer.md#encryption-key)).

### Backups, IDs, and environment

- Backups encrypt with age (X25519) and upload to GitHub Releases in a private repository (requires at least one commit). On save, the hub verifies repository privacy and write permissions via `api.github.com` (10 s timeout, no redirects) without exposing GitHub error bodies. The deployer uploads databases, volumes and roles; the hub uploads its own database and key file. A second copy goes to an S3 bucket when one is set, whose keys are sealed like the token. See [deployer.md](deployer.md#backups).
- Since v1.1.0, IDs are 24-character CUID2 strings (`[a-z][a-z0-9]{23}`). Existing pre-1.1.0 hubs migrate IDs in one transaction while preserving legacy numeric IDs used externally (sealed values, backup releases, running container jobs).
- **Hub env**: `TEMUKU_LISTEN` (`0.0.0.0:8090`), `TEMUKU_DATA_DIR` (`./data`, holds `temuku.db`), `TEMUKU_PUBLIC_URL`, `TEMUKU_AGENT_DIR`, `TEMUKU_KEY_FILE` (`temuku.key` in the data folder), `TEMUKU_BEHIND_PROXY` (`1` or `0`; unset: `1` when the public URL is https).
- **Listener**: 768 connections at once (WebSockets not counted; more wait), the first request within 30 s, each later one within 150 s, headers up to 64 KB, bodies within 30 s.
- **Agent env** (`/etc/temuku/agent.env`, `0600`): `TEMUKU_HUB` (HTTPS required unless loopback or `TEMUKU_ALLOW_HTTP=1`), `TEMUKU_TOKEN`, `TEMUKU_INTERVAL` (`10`), `TEMUKU_DISK_SCAN_HOURS` (`6`).
