# Contract between agent, hub and web

Types: `crates/proto/src/lib.rs` (agent report) and `web/src/types.ts` (browser API). JSON, unix seconds, bytes.
Success returns the type directly. Failure returns `{"error":{"code","message"}}` with a fitting status; messages are plain English and say what to do.

## Agent to hub

`POST /api/agent/report`, `Authorization: Bearer tmk_...`, `Content-Encoding: gzip`, body `Report`.
Returns 204; 401 for an unknown or revoked token (the agent keeps retrying slowly); 413 above 1 MB compressed or 8 MB inflated.
The response carries no instructions.

`GET /api/agent/live`, a WebSocket with the same `Authorization` header. The agent opens it, over TLS under the same rule as the reports, and keeps it open. It only adds live numbers: without it, reports, history and alerts work the same.

- Hub to agent: the text `fast` (send a sample every second), the text `normal` (stop), and pings every 20 s. Anything else, a message above 1 KB, or more than 120 messages or 256 KB a minute makes the agent hang up and wait 5 minutes. `fast` comes while at least one event stream is open, `normal` 5 s after the last one closed.
- Agent to hub: binary messages, a gzipped `Report` without `disk_usage`, at most one per second. Above 128 KB of JSON only the totals are passed on. They are shown, never stored, and cannot open or resolve an alert. The size limits are those of a report. Text, an invalid report or more than 100 messages in 20 s end the connection.
- Refused: 401 as above, 403 with an `Origin` header (browsers), 426 without an upgrade. The token is never read from the URL.
- One connection per server: a new one ends the old one. Rotating the token or deleting the server ends it at once.

## Public

| Method and path | Result |
|---|---|
| `GET /healthz` | `ok` |
| `GET /install.sh` | the agent installer (`install/agent.sh`, embedded in the hub) |
| `GET /download/temuku-agent-linux-{amd64,arm64}` and the same plus `.sha256` | from `TEMUKU_AGENT_DIR`, else redirect to the GitHub release of the hub's version. The hub sends at most 16 files at once, each for at most 5 minutes; while all places are taken it redirects too |

## Browser (cookie `temuku_session`, HttpOnly, SameSite=Strict; when the public URL is https it is `__Host-temuku_session` and Secure, and so is `temuku_device`. Changing that name from v1.0 logs everybody out once)

| Method and path | Body | Result |
|---|---|---|
| `GET /api/me` (no login) | | `Me` |
| `POST /api/setup` (no login, while there is no user) | `{code, username, email?, password}`, code is the setup code from the hub log or `setup-code` in the data folder, without case | 204 and a session as the first admin, and the code file is removed; 401 `invalid_setup_code`, counted like a wrong password; 409 `already_set_up` |
| `POST /api/login` (no login) | `{login, password, code?}`, login is a username or an email | 204; 401 `invalid_login`, or `totp_required` when the password is right and a code is missing |
| `POST /api/passkey/challenge` (no login) | | `{challenge, rp_id}` for `navigator.credentials.get`; the hub stores nothing until a login with it works |
| `POST /api/passkey/login` (no login) | `{id, client_data, authenticator_data, signature}`, base64url | 204 and the session cookie, without a TOTP code: the device checked who holds the passkey. 401 `invalid_passkey`, counted like a wrong password. Each challenge logs in once. The relying party is the host of `TEMUKU_PUBLIC_URL`, so passkeys need a domain name or localhost, not an IP address. A password reset removes every passkey of the user |
| `POST /api/link/check` (no login) | `{token}` | `LinkInfo`; 400 `invalid_link` when it is wrong, used or expired |
| `POST /api/link/accept` (no login) | `{token, username?, email?, password}` | 204 and a session; a reset link ignores username and email |
| `PATCH /api/me` | `{username, email}`, an empty email clears it | 204; 409 `username_taken`, `email_taken` |
| `POST /api/me/password` | `{current, password}` | 204; every other session of this user ends; 400 `invalid_password` |
| `POST /api/logout` | | 204 |
| `POST /api/totp/start` | | `{secret, otpauth_url}` |
| `POST /api/totp/enable` | `{code, password}` | 204; 400 `invalid_password`, `invalid_code` |
| `POST /api/totp/disable` | `{password, code}` | 204 |
| `GET /api/passkeys` | | `{id, name, credential, created_at, used_at}[]`, the passkeys of the caller; `credential` is the WebAuthn id in base64url |
| `POST /api/passkeys/challenge` | | `{challenge, rp_id}` for `navigator.credentials.create`, signed by the hub for this user, valid 5 minutes |
| `POST /api/passkeys` | `{name, id, client_data, authenticator_data, public_key, alg}`, base64url; `public_key` from `getPublicKey()` (SPKI), `alg` -7 (ES256) or -8 (EdDSA) | 201 `{id}`; 400 `invalid_passkey` when the origin, the relying party, the challenge or user verification do not match, `unsupported_passkey`; 409 `passkey_exists`, `too_many_passkeys` (20) |
| `DELETE /api/passkeys/{id}` | | 204 |
| `GET /api/servers` | | `ServerSummary[]` |
| `POST /api/servers` (admin) | `{name}` | `Enrolled` (the token is shown once, inside the command) |
| `GET /api/servers/{id}` | | `ServerDetail` |
| `PATCH /api/servers/{id}` (admin) | `{name?, thresholds?, public_address?}`; `public_address` is a public IPv4 or IPv6 that wins over the found ones (behind NAT), '' clears it; 400 `invalid_address` | `ServerSummary`, with `addresses` (where DNS records point) and `public_address` |
| `DELETE /api/servers/{id}` (admin) | | 204 |
| `POST /api/servers/{id}/rotate` (admin) | | `Enrolled`; the old token stops working |
| `GET /api/servers/{id}/history?range=24h` | | `Point[]` |
| `GET /api/servers/{id}/history?range=24h&group=NAME` | | `GroupPoint[]` |
| `GET /api/servers/{id}/apps` | | `WatchedApp[]`, down first, then by label |
| `PUT /api/servers/{id}/apps` (admin) | `{key, watched}` | `WatchedApp[]` |
| `GET /api/servers/{id}/growth?days=7` | days 1 to 30 | `Growth` |
| `POST /api/servers/{id}/mute` (admin) | `{minutes}`, 0 to 10080; 0 ends it | `ServerSummary` |
| `GET /api/alerts?server=ID&before=ID&limit=50` | all optional, limit at most 200; `before` is the `next` of the page before | `AlertPage`, newest first |
| `GET /api/settings` (admin) | | `Settings` |
| `PUT /api/settings` (admin) | `{telegram_token?, webhook_url?, telegram_chat_id, ping_url}`; an omitted token or webhook is kept, an empty one clears it | `Settings` |
| `POST /api/settings/test-telegram`, `POST /api/settings/test-webhook` (admin) | | 204 |
| `PUT /api/settings/cloudflare` (admin) | `{token}`, '' forgets it | 204 once Cloudflare showed the token a zone, sealed like the other secrets; 400 `invalid_cloudflare_token`, `cloudflare_token_refused`, `cloudflare_no_zone`. `GET /api/settings` has `cloudflare_set` |
| `GET /api/settings/backups` (admin) | | `BackupSettings` |
| `PUT /api/settings/backups` (admin) | `{repository, token}`: `owner/name` and a fine-grained token (`github_pat_...`) of that repository with Contents read and write | `BackupSettings`. 400 `invalid_repository`, `invalid_token`, `github_token_refused`, `repository_not_found`, `public_repository`, `missing_rights`, `repository_moved`; 502 `github_unreachable`, `github_busy`, `github_failed`. Nothing is saved on an error |
| `POST /api/settings/backups/key` (admin) | | `{identity}`: the private key as an age identity file (`AGE-SECRET-KEY-1...`). Recorded as the last download and told on Telegram and the webhook; 409 `backups_not_set` |
| `POST /api/settings/backups/github/start` (admin) | `{organization?}` | `{url, manifest, state}`: the browser posts `manifest` to `url` on github.com. The state works once, for 10 minutes, for this admin. 409 `public_url_not_https` |
| `POST /api/settings/backups/github/created` (admin) | `{code, state}` from GitHub's redirect | `{install_url}`; the App id, slug and sealed private key are kept, GitHub's client and webhook secrets dropped. 400 for a state that is unknown, used, expired or of another admin |
| `POST /api/settings/backups/github/installed` (admin) | `{installation_id?, repository?}`; without `installation_id` the kept installation, to list again or pick another repository | `{repositories: [{full_name, private}], settings}`. 400 `foreign_installation` when the App JWT cannot see it; 409 `not_installed` without any installation; a public or unreachable repository is refused. Right after an install, one private repository is chosen by itself |
| `DELETE /api/settings/backups/github` (admin) | | `{app_url, settings}`: the App is uninstalled (best effort) and forgotten; `app_url` is where the owner deletes it on GitHub |
| `POST /api/mute` (admin) | `{minutes}` as above, for every server | `Settings` |
| `GET /api/users` (admin) | | `User[]`, by username |
| `POST /api/users` (admin) | `{username, role, group_ids, server_ids}` | `Invited`; the link is shown once and works once, for 7 days; 409 `username_taken` |
| `PATCH /api/users/{id}` (admin) | `{role?, group_ids?, server_ids?}` | `User`; 409 `last_admin` |
| `DELETE /api/users/{id}` (admin) | | 204; 409 `last_admin` |
| `POST /api/users/{id}/link` (admin) | | `Invited`; a new invitation (7 days), or for an active user a password reset (24 hours). Older links of the user stop working |
| `GET /api/groups` (admin) | | `ServerGroup[]`, by name |
| `POST /api/groups` (admin) | `{name, server_ids}` | `ServerGroup`; 409 `name_taken` |
| `PATCH /api/groups/{id}` (admin) | `{name?, server_ids?}` | `ServerGroup` |
| `DELETE /api/groups/{id}` (admin) | | 204; its servers stay, its users lose them |
| `GET /api/events?server=` | | SSE. Event `server`, data `ServerSummary`, on every report and status change. Event `live`, data `Live`, every second per server with a live channel; it holds the report for the server in the query. A new server comes as `server`. Event `server_deleted`, data `{id}`, when one is gone |

Any other path serves the web app (`index.html` for unknown paths outside `/api`).

```ts
type Role = 'admin' | 'viewer'
type Me = { setup_required: boolean; authenticated: boolean; totp_enabled: boolean; version: string
  user: { id: string; username: string; email: string | null; role: Role } | null } // null before login
type LinkInfo = { kind: 'invite' | 'reset'; username: string; email: string | null }
type User = { id: string; username: string; email: string | null; role: Role; status: 'invited' | 'active'; totp_enabled: boolean
  group_ids: string[]; server_ids: string[] // given directly, without those of the groups
  link_expires_at: number | null }          // of an unused link
type Invited = { user: User; link: string } // https://hub/welcome#TOKEN
type ServerGroup = { id: string; name: string; server_ids: string[]; user_ids: string[] }
type BackupSettings = { set: boolean; repository: string | null
  public_key: string | null // age1..., made with the first repository and kept when the repository changes
  key_downloaded_at: number | null; key_downloaded_by: string | null }
```

## Rules

- Users: an admin sees and changes everything. A viewer reads the servers given to them directly or through a group; every other server answers 404 as if it did not exist, and never shows up in a list, the alert log or the events. Paths marked (admin) answer 403 `admin_only` to a viewer. New paths are for admins unless they are put among the viewer paths.
- The first account of a new hub is its first admin, and needs the setup code: 10 letters and digits made at the first start, printed to the log at every start while there is no user and kept in `setup-code` (mode 0600) in the data folder. `temuku-hub reset-password` needs no code. There is always at least one active admin.
- Username: 2 to 32 of a-z, 0-9, dot, dash and underscore, stored in lower case, so it can never look like an email. Email: optional, at most 254 characters, unique, compared without case.
- Links hold a random 256-bit token behind the `#`, so it reaches no log. Only its hash is stored. Accepting a reset link ends every session of the user and turns two-step login off.
- When an admin is deleted, made a viewer or gets a new password by link or command, every open link of the hub ends: that admin could hold one. Make new ones.
- When the role, the access or a group of a viewer changes, their event streams end at once. After every reconnect the browser loads `/api/me` and `/api/servers` again.
- Samples: machine totals every 10 s, groups every 5 minutes, both kept 24 h; hourly averages kept 30 d. The stored full report (`report` of a server) is written once a minute; the live stream sends a fresh one every second.
- Default thresholds: cpu 90 (for 10 minutes), mem 90 (for 2 minutes), disk 85, offline_secs 120. One Telegram message when an alert opens and one when it resolves; the message names the largest user.
- App down: a Coolify app (key `project/app`, so a new container after a deploy is the same app) is watched by itself once it has been seen for 30 minutes. Other containers and services are watched only when turned on. A watched app missing from reports for 5 minutes opens one `app` alert and resolves when it is back. Time without reports does not count, nor do reports with a container Docker has not named yet (12 hex characters). Apps that go down in the same check share one message. An unwatched app not seen for 7 days is forgotten; turning watching off resolves its alert silently.
- Scheduled job failed: `cron`, one per deployed app, see [deployer.md](deployer.md#scheduled-jobs).
- Backup or weekly restore test failed, or no backup worked for 26 hours: `backup`, one per Postgres that Temuku runs, see [deployer.md](deployer.md#backups).
- SSD forecast: from the hourly averages since the last clear drop (a cleanup), at most 14 days, at least 3 days. `disk_soon` opens at 7 days or less and resolves at 10 or more; it stays closed while `disk` is open.
- Alert log: every alert, kept 90 days. Mute holds messages back, not the log. When a mute ends, alerts that are still open are sent; those that opened and ended inside it never are.
- Growth: the first scan of each day is kept for 30 days and compared with the newest scan. Unchanged items are left out, and so are folders found in only one of the two: agents send only their largest.
- Backups go encrypted with age (X25519, `crates/age`) to releases of one private GitHub repository. At save the hub asks api.github.com (TLS, no redirects, 10 s) for the repository with the token: it must be found and private. Then it posts a release without a tag, which GitHub refuses with 422 only to a token that may write, so nothing is made. GitHub's answers are never shown or logged. The first save makes the key pair; both keys and the token are sealed like env values, and only the public key, the repository and the last key download are shown. A repository needs one commit (a README) before the first release can be made. What is backed up and when: [deployer.md](deployer.md#backups).
- Messages go to Telegram and to the webhook, each with its own retries. The webhook body is `{"content", "allowed_mentions": {"parse": []}}` for Discord, `{"text"}` for Slack, else `{"event": "opened" | "resolved" | "test", "kind", "server", "subject", "message", "at"}`. Other events: `deploy` ([deployer.md](deployer.md)), `connection` ([mcp.md](mcp.md)) and `backup` (a repository saved, the private key downloaded). It must be http(s), gets no redirects and 10 s. Alerts go first and are never left out. Of the others one goes out every 5 seconds on each channel, and at most 50 of one person or program for one app wait there. What is more stands in the history only.
- The Telegram token, the webhook URL and the ping URL are sealed in the database like env values (a value an older hub kept as text is sealed at the start). Webhook and ping URLs may point at private and loopback addresses, on purpose: only an admin sets them, a self-hosted receiver often runs beside the hub, and the hub never shows what they answer, only the HTTP status.
- Failed logins: 10 in 15 minutes per address, 100 in total. A browser that logged in before (cookie `temuku_device`, `__Host-` in front over https, one year, void after a password reset) is counted on its own when it logs in as the same user, so strangers cannot lock anyone out and a viewer cannot use it to guess the password of somebody else. During an attack a new browser may have to wait 15 minutes for a password alone; passkeys, accounts with two-step login, invitations and reset links are left out of the total and work all the time. A wrong username and a wrong password give the same answer in the same time. Restarting the hub clears the counts.
- Hub environment: `TEMUKU_LISTEN` (0.0.0.0:8090), `TEMUKU_DATA_DIR` (./data), `TEMUKU_PUBLIC_URL` (required for the install command; `:443` of https and `:80` of http are dropped), `TEMUKU_AGENT_DIR`.
- Data file: `temuku.db` in the data folder.
- Ids: every id is a CUID2 since v1.1.0, 24 characters, a lowercase letter and then a-z and 0-9, made by the hub from the system's random source. Lists are in the order of their time. The first start of v1.1.0 gives every row of an older hub its new id in one transaction, links and names included, and keeps the old number where it is part of a name outside the hub: a sealed value, a backup release, the job of a running container.
- Agent environment (`/etc/temuku/agent.env`, mode 0600): `TEMUKU_HUB`, `TEMUKU_TOKEN`, `TEMUKU_INTERVAL` (10), `TEMUKU_DISK_SCAN_HOURS` (6).
- https is required for `TEMUKU_HUB` unless the host is loopback or `TEMUKU_ALLOW_HTTP=1`.
