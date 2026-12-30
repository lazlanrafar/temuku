# Projects contract

A project groups services on a single server canvas and tracks variable references between them. This builds on [deployer.md](../architecture/deployer.md).

## Model

- **Project**: belongs to one server, has a unique name (max 20 chars), shared variables, and services. Setting `is_shared` (for example, an `infrastructure` project) lets other projects on the same server reference its services.
- **App**: a deployed container app inside a project. Known to the deployer as `PROJECT-NAME` (`slug`, max 40 chars, unique per server, also its Docker hostname). Slugs stay fixed even if you rename the project or app, and remain reserved until deletion.
- **Managed database**: Postgres, pgvector, or Redis created and managed by Temuku as an app (`deploy_apps.managed`).
- **External service**: an existing externally managed service represented with a name, icon, optional container monitor, and variables. Temuku never starts or modifies it.

Service names share one namespace per project (`shared` is reserved). Limits: 50 projects per server, 50 services per project. Activity logs reference services as `PROJECT/NAME`. The apps of an [isolated](#isolation) project have a Docker network of their own; all others share one.

## Isolation

With `isolated`, the apps of a project reach each other and the services of shared projects, and nothing else on the server by container name or address. New projects are isolated. Projects from before 1.5.0 are not, until an admin turns it on.

- Turning it on or off marks the apps of the project as pending (change `network`). Each app moves with its next deploy, and apps that moved and apps that did not still reach each other. Discard does not undo it: switch it back instead.
- The services of an isolated shared project join the network of every project, so its consumers need no deploy. Turning `is_shared` on or off is then a pending change of that project too.
- A container that Temuku did not make (an [external service](#model) on this server, for example) is not on the network of the project. Keep a project that uses one by container name on the shared network, or connect that container yourself once the first app moved: `docker network connect temuku-net-PROJECTID CONTAINER`.
- A rollback keeps the network that the project has now.
- Needs a deployer of 1.5.0 or later (`409 deployer_outdated`). How it works: [deployer.md](../architecture/deployer.md#networks).

## References

Env values in apps, external services, or project shared variables can reference other values using `${SERVICE.KEY}`, `${shared.KEY}`, or `${PROJECT.SERVICE.KEY}` (escape literal `${` as `$${`). Files do not expand references.

- `${PROJECT.SERVICE.KEY}` references a service (or `shared`) inside a shared project on the same server. Referencing a non-shared, missing, or remote project is marked broken.
- Every app exposes virtual keys `HOST` (its slug), `PORT`, and `DOMAIN` (first non-wildcard domain). Explicit env keys with the same name take precedence.
- Managed Postgres exposes `USER`, `PASSWORD`, `DATABASE`, and `DATABASE_URL`; managed Redis exposes `PASSWORD` and `REDIS_URL`. Within its own project, Postgres exposes the superuser. Other projects referencing it receive an isolated per-project database and role.
- Reference chains resolve up to 10 levels deep without re-expanding resolved values.
- Broken or circular references can be saved (highlighted in the UI) but block deploys with `409 broken_reference`.
- Renaming a service or shared project rewrites all references across the project (and dependent projects) plus prior deploy configs in one transaction. Deleting a referenced service or unsharing a referenced project returns `409 in_use`.
- References resolve at deploy time and snapshot into the deploy spec, so rollbacks keep their original credentials.

## Managed databases

Managed databases use fixed images and settings (`single`, restart `always`, no public domain or published port). Admins can only edit the name and memory limit; other config, env, file, or tag edits return `409 managed`.

| Type | Image | Defaults |
|---|---|---|
| `postgres` | `docker.io/library/postgres:18-alpine` | Volume `data` at `/var/lib/postgresql`, port `5432`, 512 MB, `pg_isready -h 127.0.0.1` |
| `pgvector` | `docker.io/pgvector/pgvector:pg18` | Same as `postgres` with pgvector |
| `redis` | `docker.io/library/redis:8-alpine` | Volume `data` at `/data`, port `6379`, 256 MB, `appendonly yes`, `redis-cli ping` |

- **Image allowlist**: the server's `TEMUKU_IMAGES` still applies (for example, `docker.io/library/postgres` or `docker.io/library/*`).
- **Passwords**: 192-bit random hex stored encrypted (`POSTGRES_PASSWORD` or Redis `REDISCLI_AUTH` + mounted config). Never passed as CLI arguments; readable only via audited `GET .../env`.
- **Rotation**: `POST /api/deploy/apps/{id}/password` generates a new password and redeploys immediately (`after_start` updates Postgres via `ALTER ROLE` without statement logging). Dependent apps become `pending`.
- **Updates**: clicking Update redeploys the same tag to pull newer patch builds.
- **Local access**: connect through an SSH tunnel using the container's network IP (`ssh -N -L 15432:ADDRESS:5432 you@SERVER`). Nothing is bound on the host.
- **Deletion**: preserves volumes unless `data: true` is sent.

### A database of its own for each project that uses it

When another project references a shared managed database, Temuku provisions a dedicated tenant (`crates/hub/src/tenants.rs`). The shared project keeps `postgres` (superuser) and Redis DB `0`.

- **Postgres isolation**: each consumer project gets a database and owner role named after the project (for example, `shop`) with login and ownership only (no superuser, `CREATEDB`, `CREATEROLE`, `REPLICATION`, or `BYPASSRLS`). `PUBLIC` `CONNECT` and `TEMPORARY` privileges are revoked on tenant DBs, `postgres`, and `template1`.
- **Read-only role**: referencing `DATABASE_READ_URL` provisions `NAME_read` with `CONNECT`, `USAGE`, `SELECT`, and default privileges for future tables.
- **Naming**: uses the project name at creation (never renamed if the project renames). Collisions or reserved Postgres names append the first 8 chars of the project ID (`shop-k9d9vjhd`; pre-v1.1.0 uses numeric suffixes).
- **Provisioning**: runs via `psql` over Docker exec (`tenant` message) on the first project `apply`. Idempotent on retry. Single-app deploys before provisioning return `409 database_not_ready`.
- **Ownership safety**: Temuku tags managed roles with a superuser-only comment mark and refuses to adopt unmarked, over-privileged, or conflicting roles/databases. Tenant SQL executes as the tenant owner with `search_path = pg_catalog`.
- **Tenant passwords**: 192-bit random hex passed via exec env (`\getenv`), rotated live via `POST /api/deploy/apps/{id}/tenants/{tenant}/password` without restarting Postgres.
- **Redis**: assigns DB numbers `1` to `15` per project (`409 redis_full` on the 16th). All projects share the Redis password; numbers free when a project is deleted.
- **Leftover databases**: deleting a project never drops its tenant database. Admins drop leftovers explicitly via `DELETE /api/deploy/apps/{id}/tenants/{tenant}` with `{name}` confirmation. Deleting a managed database with `data: true` returns `409 in_use` while active tenants exist.
- **Restored databases**: switching a project to a restored backup keeps its existing role and passwords while updating `DATABASE_URL` to the restored database name (`tenants.role`).

## Pending changes

Editing service settings marks affected services `pending` (including downstream services referencing changed values).

- `POST /api/projects/{id}/apply` validates all target pending apps up front and deploys them with their configured `tag` (returning `409 no_tag` if unset, or `[]` if nothing is pending). Already-queued identical deploys are reused.
- `changes` reports diff keys (`env:KEY`, `file:PATH`, `image`, `tag`, etc.) without exposing secret values.
- `POST /api/projects/{id}/discard` reverts pending edits back to the running deploy's config (`409 not_deployed` for named undeployed apps).

## Project file

A project as one JSON file, to keep in git, copy to another server or bring back (`crates/hub/src/project_file.rs`). It holds services, settings, references and the names of variables and files. It never holds a value: only a variable made of nothing but references is written out, one that mixes a reference with other text is only a name.

```ts
type ProjectFile = { temuku: 1; name: string; isolated: boolean; shared: Var[]; services: Service[] }   // sorted by name
type Var = { key: string; value?: string }   // value only when it is nothing but references
type Service =
  | { kind: 'app'; name: string; image: string; tag: string | null; config: AppConfig; env: Var[]; files: string[] }   // config: the settings only
  | { kind: 'postgres' | 'pgvector' | 'redis'; name: string; config: { memory_mb: number | null } }
  | { kind: 'external'; name: string; icon: string; container: string | null; env: Var[] }
```

- **Commands are written out** as they are (start, pre-deploy, scheduled jobs). Keep secrets in variables, never in a command.
- **Import into a project** changes and adds services as pending changes, in one transaction, and deploys nothing. Services, variables, files and volumes that the file does not name stay. The project keeps its name.
- **What the file names wins**: a reference in it takes the place of the value that is set, a setting in `config` that of the current one. Settings, a `tag` of `null` and an `isolated` that the file leaves out stay as they are.
- **Import as a new project** creates it on the given server. Its databases get passwords of their own, and domains must be free there.
- **`missing`** in the answer names each variable and file without a value, as `web.TOKEN`, `shared.KEY` or `web./etc/app.yml`. Nothing is stored for them, so an app that is deployed before they are set runs without them. Import the same file again to see what is still missing.
- **Rules** are those of the other routes, with the same error codes. Also refused: another `temuku` number (`400 other_version`), an unknown field (`400 invalid_file`), a value that is more than references (`400 value_in_file`), and a service that is of another kind in the project (`409 other_kind`).
- **Not in the file**: values, the content of files, places on the canvas, data, backups, deploy tokens and whether the project is shared. Like every request, an import takes at most 64 KB.

## Hub API

Users who can view a server can view its projects; all mutations require admin. Secret values are never returned in project responses.

| Method and path | Body | Result |
|---|---|---|
| `GET /api/projects` | | `ProjectSummary[]` |
| `POST /api/projects` | `{server_id, name}` | `Project`; `409 name_taken`, `no_deployer` |
| `GET /api/projects/{id}` | | `Project` |
| `PATCH /api/projects/{id}` | `{name?, is_shared?, isolated?}` | `Project` (slugs unchanged); `409 in_use` if unsharing while used |
| `DELETE /api/projects/{id}` | `{name}` (typed confirmation) | `204`; `409 has_apps`, `in_use` |
| `PUT /api/projects/{id}/shared` | `{set: {KEY: value}, remove: [KEY]}` | `Project` |
| `GET /api/projects/{id}/shared/env` | | `{env: {KEY: value}}` (audited) |
| `PATCH /api/projects/{id}/layout` | `{services: [{id, x, y}]}` | `204` (`-20000` to `20000`, does not mark pending) |
| `GET /api/projects/{id}/file` | | `ProjectFile` (admin, in the activity log) |
| `POST /api/projects/{id}/file` | `ProjectFile` | `Project & {missing: string[]}` |
| `POST /api/projects/file` | `{server_id, file: ProjectFile}` | `Project & {missing: string[]}` of the new project; `409 name_taken` |
| `POST /api/projects/{id}/apps` | `NewApp & {tag?, x?, y?}` or `{name, managed, x?, y?}` | `DeployApp`; `409 deployer_outdated` (< 0.6.1) |
| `POST /api/deploy/apps/{id}/password` | | `{deploy: Deploy \| null, users: string[]}` |
| `GET /api/deploy/apps/{id}/tenants` | | `Tenant[]` |
| `POST /api/deploy/apps/{id}/tenants/{tenant}/password` | | `{users: string[]}`; `409 left_over` |
| `DELETE /api/deploy/apps/{id}/tenants/{tenant}` | `{name}` | `204`; `409 in_use` |
| `POST /api/deploy/apps/{id}/tenants/{tenant}/use` | `{name}` | `{users: string[]}` ([deployer.md](../architecture/deployer.md#backups)); `409 in_use`, `not_ready`, `no_project`; `400 wrong_name` |
| `POST /api/projects/{id}/externals` | `{name, icon, container?, x?, y?}` | `External` |
| `PATCH /api/projects/externals/{id}` | `{name?, icon?, container?}` | `External` |
| `PUT /api/projects/externals/{id}/env` | `{set, remove}` | `External` |
| `GET /api/projects/externals/{id}/env` | | `{env: {KEY: value}}` (audited) |
| `DELETE /api/projects/externals/{id}` | | `204`; `409 in_use` |
| `POST /api/projects/{id}/apply` | `{apps?: string[]}` | `202 Deploy[]` |
| `POST /api/projects/{id}/discard` | `{apps?: string[]}` | `Project` |

Apps are always created inside a project (`POST /api/servers/{id}/deploy/apps` is removed). `PATCH /api/deploy/apps/{id}` accepts `name`, `image`, and `tag`. SSE streams emit `project` (`{server_id, project_id}`) on project-level updates and shared-project changes.

External services track status (`running`, `down`, `unknown`) by matching `container` against agent container or labeled app names.

```ts
type Ref = { key: string; service: string; service_id: string | null; target: string; broken: boolean; alone: boolean }
  // `key` uses `${service.target}`; `service` is `project.name` for shared projects; service_id is null for `shared` or broken refs
type Change = { what: string; how: 'added' | 'changed' | 'removed'; before: string | null; after: string | null }
  // before/after populated only for non-secret settings and standalone references
type ProjectSummary = { id: string; server_id: string; name: string; is_shared: boolean; isolated: boolean
  services: { id: string; name: string; icon: string; status: string; image: string | null; runtime: string | null }[]; pending: number; last_deploy: number | null }
type Project = { id: string; server_id: string; name: string; is_shared: boolean; isolated: boolean; shared: { keys: string[]; refs: Ref[] } | null   // null for viewer
  apps: DeployApp[]; externals: External[]; linked: Linked[] }
type Tenant = { id: string; name: string | null; redis: number | null; project_id: string | null; project: string | null; ready: boolean }
  // project null = leftover; ready = provisioned in Postgres
type Linked = { id: string; name: string; icon: External['icon'] | 'app'; project_id: string; project: string }
type External = { id: string; project_id: string; name: string; icon: 'postgres' | 'redis' | 'mysql' | 'mongodb' | 'other'
  container: string | null; status: 'running' | 'down' | 'unknown'; x: number; y: number
  env_keys: string[]; refs: Ref[] }                        // empty for viewer
// DeployApp additions: project_id, slug, x, y, volumes, uses, managed
// AppConfig additions: tag, refs, changes, address
```

## Web UI

| Path | Page |
|---|---|
| `/` | Projects (or Servers if no deployer is installed) |
| `/servers` | Server list |
| `/projects/{id}` | Project canvas |
| `/projects/{id}/services/{service}?tab=` | Canvas with service detail drawer open |
| `/projects/{id}/metrics`, `/logs`, `/settings` | Project-wide metrics, logs, and settings |
| `/servers/{id}/deploy` | Server deployer status and projects |

- **Canvas**: dotted background with draggable 288 px service cards, volume strips, dashed reference connectors, and read-only linked cards for shared services. Supports pan/zoom, keyboard card movement (`Alt` + arrows), and a responsive list view. Built without a canvas library so initial JS stays under 80 kB.
- **Service drawer**: slides from the right with tabs for Deployments, Variables (with `${` autocomplete and `.env` bulk editor), Metrics, Logs, and Settings (plus Connection and Backups for managed databases).
- **Pending bar**: summarizes unapplied changes with one-click Apply and Discard.
