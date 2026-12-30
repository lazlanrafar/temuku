# MCP contract

AI agents inspect servers and deploy apps via `POST /mcp`, scoped to the permissions of the user who created the connection. This complements [deployer.md](../architecture/deployer.md) and [projects.md](projects.md).

## Rules

1. An agent never exceeds its user's permissions, checked on every call. Viewers can only grant `read` on their assigned servers. Deleting the user or revoking the connection cuts off access immediately.
2. Agents can only deploy, roll back, or restart existing apps. Any config change or new app must be submitted as a proposal for an admin to approve in the web app. No tool can approve proposals, delete or stop apps, or manage users, groups, tokens, servers, deployers, or hub settings.
3. Environment values, file contents, and tokens never leave via MCP. Environment variable names are visible.
4. Untrusted text from apps (logs, deploy messages, container names) is isolated in `untrusted_*` fields wrapped in `[untrusted N]...[/untrusted N]` with a random `N` per response so app output cannot break out of its delimiter.
5. Servers outside the connection's scope behave as if they do not exist (`404`).
6. Every deploy, rollback, restart, and proposal is recorded in the activity log with both the user and connection name.

## Connections

Static tokens use `Authorization: Bearer tmm_<64 hex>` (hashed at rest, shown once, never read from URLs). Each connection defines a unique name, rights, server scope (specific list or all visible servers), and expiry (max 365 days). Users can hold up to 20 active connections; expired ones free their slot and name.

- Changing your password keeps connections active. Resetting a password (via link or CLI) revokes all connections.
- Connection creation and manual revocation are logged and sent to Telegram/webhooks (`connection` event: `new` or `ended`, up to 10/hour per user; write-capable connections and refresh-token replay revocations always notify immediately).
- Connection and client names allow Unicode letters, digits, spaces, and `-_.()`, rejecting domain-like patterns (`example.com` is rejected; `v1.2` is allowed).
- Requests with a foreign `Origin` header are rejected.

| Right | Tools |
|---|---|
| `read` (always enabled) | `list_servers`, `get_server`, `get_storage`, `list_alerts`, `list_projects`, `get_project`, `get_app`, `list_deploys`, `get_deploy`, `get_backups` |
| `logs` | `get_logs` |
| `deploy` | `deploy_app`, `rollback_app`, `restart_app` |
| `propose` | `propose_change`, `get_proposal` |

`logs`, `deploy`, and `propose` require an admin account. Disallowed tools are omitted from `tools/list` and return `not_allowed` if called.

| Method and path | Body | Result |
|---|---|---|
| `GET /api/connections` | | `Connection[]` (own connections, or all for admins) |
| `POST /api/connections` | `{name, rights, servers: string[] \| null, days}` | `{connection, token}` (always for caller) |
| `DELETE /api/connections/{id}` | | `204` (owner or admin) |

`POST` errors: `403 admin_only`; `400 invalid_name`, `invalid_days`, `no_servers`; `404` for inaccessible servers; `409 name_taken`, `too_many_connections`.

## Protocol

JSON-RPC 2.0 over a single `POST` returning `application/json` (no sessions, streams, or batches; max 64 KB). `GET` and `DELETE` return `405`.

Supports protocol `2026-07-28` (handshake-free) as well as `initialize` for `2025-06-18` and `2025-11-25`. Supported methods: `ping`, `server/discover`, `tools/list`, `tools/call` (notifications return `202`). Missing or invalid tokens return `401` with `WWW-Authenticate: Bearer` (and OAuth discovery metadata when [OAuth](../architecture/oauth.md) is enabled).

- `2026-07-28` requests must send matching protocol version in `_meta` and `MCP-Protocol-Version`, method in `Mcp-Method`, and tool name in `Mcp-Name` (`400` with `-32020` on mismatch, `-32022` on unknown version).
- Tool input schemas reject unknown fields. Read tools set `readOnlyHint`; only `deploy_app`, `rollback_app`, and `restart_app` set `destructiveHint`.
- Results return concise JSON in `structuredContent` (lists capped at 50). Tool failures return `isError: true` with actionable guidance.
- Rate limit: 120 calls/minute and 4 concurrent calls per connection.

## Tools

IDs match the web API (`app` is the app ID).

| Tool | Input | Notes |
|---|---|---|
| `list_servers` | | Status, CPU, RAM, disk, open alerts, deployer state |
| `get_server` | `server` | Server metrics plus top 10 apps/containers |
| `get_storage` | `server` | Largest folders and Docker usage |
| `list_alerts` | `server?`, `open?` | Alert list |
| `list_projects` | `server?` | Projects with `is_shared` |
| `get_project` | `project` | Services, references (`PROJECT/NAME`), pending changes, `is_shared` |
| `get_app` | `app` | Config (`pre_deploy`, `command`, `restart`, `cron`), domains, env keys, refs, pending changes, active deploy, exit code |
| `list_deploys` | `app` | Latest 20 deploys |
| `get_deploy` | `deploy`, `wait?` | Waits up to 50 s for completion |
| `get_backups` | `app?` | Admin backup settings (`set`, `repository`, `public_key`, and `hub`, the newest [backup of the hub's own data](../architecture/deployer.md#hub-data); never secrets). With an `app` that is a managed database or has volumes: schedule, retention, latest 10 runs, and `last_test` |
| `get_logs` | `app`, `lines?`, `search?`, `since_minutes?` | Max 500 lines / 64 KB. With `search` (plain text, any case) or `since_minutes` (up to 10080) it reads the [stored log](../architecture/deployer.md#stored-logs), each line with its UTC time, and `more` says that older lines match. Env/file values are replaced with `[hidden: KEY]` ([details](#values-in-logs)) |
| `deploy_app` | `app`, `tag` | Queues deploy immediately; notes if pending config changes are included |
| `rollback_app` | `app`, `deploy` | Rolls back to a prior deploy |
| `restart_app` | `app` | Restarts the app |
| `propose_change` | `app` or `project`, `reason`, `change` | Submits a proposal (see below) |
| `get_proposal` | `proposal` | Proposal status and rejection note |

### Deploy guardrails and limits

- Connections are limited to 10 deploy/rollback/restart actions per hour.
- Three consecutive failed MCP deploys on an app lock it with `needs_a_person` until a human deploys it, approves a proposal, or edits its settings. Only a successful MCP deploy resets the counter.
- Counters persist across hub restarts. Requesting a deploy that is already queued or running returns its ID without counting.
- Human-queued actions take priority over agents (`a_person_waits`), while agents can supersede CI deploys. Revoking a connection or demoting its user cancels its queued deploys (`superseded`); running deploys finish.
- `get_deploy` with `wait` allows 5 concurrent waiters per app; `get_logs` uses at most 2 of a server's 4 log streams (`busy` when full).

### Values in logs

Before logs leave the hub, known secrets (saved env/files, running/queued deploys, and referenced service values) are scrubbed across line breaks, URL encoding, JSON and `\x40` escapes, HTML entities, base64, hex, multi-line `key: value` pairs, and URL passwords. Deploy messages are scrubbed the same way before storage.

Truncated lines or partial log windows are marked `[cut]` so partial secrets cannot leak.

Redaction does not catch:

- Values shorter than 6 characters, except short secrets: 3 to 5 characters whose name ends in a word such as `PASSWORD`, `SECRET`, `TOKEN`, `KEY`, `PIN` or `SALT`, or the password of a URL. They are replaced only where they stand alone as a whole word, and not in base64 or hex. Numbers (`3000`) and common words (`true`) always stay.
- Derived or transformed encodings (hashes, hex with spaces, compressed/encrypted data, partial masks, reversed strings).
- Individual fields inside a JSON env value.
- Runtime-generated values (session tokens, database rows) or secrets from pruned deploys.

A search in the stored log never answers a line that matched only inside a hidden value, and does not say that there was one.

Partial substrings are intentionally left unredacted so an agent cannot probe secrets character by character. A secret of 3 to 5 characters can be found by trying all of them in a log, so use longer ones. Grant `logs` only for apps whose log output the agent is trusted to read.

## Proposals

`change` accepts either:

- `{type: "app", settings?, env?, files?}` for an existing app (`settings` matches `PATCH /api/deploy/apps/{id}` minus `name`; setting an env or file value to `null` leaves it for the admin to fill in).
- `{type: "new_app", app: NewApp, env?, files?}` for a new app in a project.

Proposals are validated on submission and again on approval. Hidden or directional Unicode characters are rejected with `invisible_characters` (`HIDDEN` in `web/src/agents.ts`). Proposed secret values are encrypted and shown to the admin for review without revealing current values.

States: `open`, `approved`, `rejected`, `expired` (after 7 days), or `outdated` (if the app changed or was deleted; tag-only deploys only invalidate proposals that change `tag`). Revoking a connection rejects its open proposals; expiry keeps them open. Once decided or expired, proposed env/file values are wiped. Max 10 open proposals per connection. Approved proposals become pending changes waiting to be applied.

| Method and path (admin) | Body | Result |
|---|---|---|
| `GET /api/proposals?status=open` | | Latest 50 `Proposal[]` |
| `GET /api/proposals/{id}` | | `Proposal` |
| `POST /api/proposals/{id}/approve` | `{values: {KEY: value}, files: {path: content}}` for open fields | `Proposal`; `409 outdated`, `already_decided`, `broken_reference`; `400 value_missing` |
| `POST /api/proposals/{id}/reject` | `{note?}` (max 500 chars, visible to agent) | `Proposal` |

Admin SSE streams receive `proposal` events with `{id, open}`.

```ts
type Right = 'read' | 'logs' | 'deploy' | 'propose'
type Connection = { id: string; user: string; name: string; rights: Right[]; servers: string[] | null
  created_at: number; expires_at: number; last_used: number | null; mine: boolean
  kind: 'token' | 'oauth'; client: string | null }   // see oauth.md
type Proposal = { id: string; status: 'open' | 'approved' | 'rejected' | 'expired' | 'outdated'
  by: string                       // "admin through Claude Code"
  server_id: string; project_id: string; app_id: string | null; title: string   // PROJECT/NAME
  reason: string                   // untrusted AI text, render as quote
  new_app: boolean
  changes: { what: string; how: 'added' | 'changed' | 'removed'; before: string | null; after: string | null
    open: boolean }[]              // open: admin fills value; before is null for env/files
  note: string | null; created_at: number; expires_at: number; decided_at: number | null; decided_by: string | null }
// added to External of projects.md: uses: string[], like on DeployApp, also for a viewer
```

## Web UI

- **AI agents** (`/agents`): lists connections and, for admins, open proposals with a sidebar badge.
- Creating a connection defaults to `read` on all servers and displays the token once alongside the Claude Code command (`claude mcp add --transport http --scope user temuku HUB/mcp --header "Authorization: Bearer ..."`).
- Proposal detail (`/agents/proposals/{id}`): shows author, quoted reason, diff, inputs for open fields, and Approve/Reject actions.
- Canvas cards show an indicator when an app has an open proposal.

## Roadmap

URL-based client metadata documents (CIMD).
