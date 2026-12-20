# Projects contract

A project is one canvas of services on one server. Services use each other's variables, and the canvas draws a line for each use. This page adds to [deployer.md](deployer.md); what it does not mention stays as it is there.

## Model

- **Project**: belongs to one server, has a name (`check::name`, at most 20 characters, unique per server), shared variables and services. A project that `is_shared`, for example `infrastructure` with Postgres and Redis, lends its services to the other projects of its server.
- **App**: what deployer.md calls an app, now inside a project. `name` is unique in the project. The deployer knows it as `PROJECT-NAME` (`slug`), which is also its host name for the other containers. It has at most 40 characters and is unique per server: `a-b` with `c` and `a` with `b-c` would be the same, so the second one gets `name_taken`. The slug never changes, also when the project or the app gets another name, and stays taken until the app is deleted.
- **Database that Temuku runs** (`managed`): Postgres or Redis that Temuku creates and deploys as an app, see below.
- **External service**: a database or another service that runs already, for example in Coolify. It has a name, an icon and variables. Temuku never starts, stops or changes it.
- Names share one space per project. `shared` is reserved. A server has at most 50 projects, a project at most 50 services.
- The history and the messages name an app or an external service as `PROJECT/NAME`.

All services of a server are on one Docker network, so projects are not shielded from each other there.

## References

An env value of an app, an external service or the shared variables may hold `${SERVICE.KEY}`, `${shared.KEY}` or `${PROJECT.SERVICE.KEY}`, alone or inside a longer text. `$${` gives a plain `${`. Everything else, such as `${HOME}` or `$5`, stays as it is. Files hold no references.

- `SERVICE` is the name of a service in the same project.
- `${PROJECT.SERVICE.KEY}` is `${SERVICE.KEY}` of a project that is shared, on the same server; `SERVICE` may be `shared`. Names hold no dot, so two parts and three parts are never unclear. What the value of the shared project references is read in that project: there `${db.KEY}` is its own `db`. A project that is not shared, does not exist or is on another server lends nothing, also not to itself: the reference is broken.
- Every app also offers `HOST` (its slug), `PORT` and `DOMAIN` (its first domain that has no `*`). They can be referenced, they are not put into the container, and an env value of the same name wins.
- A database that Temuku runs also offers, for Postgres, `USER`, `PASSWORD`, `DATABASE` and `DATABASE_URL` (`postgres://USER:PASSWORD@HOST:5432/DATABASE`), for Redis `PASSWORD` and `REDIS_URL` (`redis://default:PASSWORD@HOST:6379`). They are references to its own env, so they are resolved, hidden and followed like any value. Its own project gets the superuser. Another project that uses it through `${PROJECT.SERVICE.KEY}` gets a database of its own, see below: never the superuser.
- References are followed, at most 10 deep. What an inserted value holds was resolved where it is stored, so text that comes out of it is never read as a reference again.
- Saving a reference to something that does not exist is allowed and shown as broken. A deploy with a broken reference or a circle is refused: 409 `broken_reference`, with the key and the reference, never a value. The reference can be one further down the chain.
- Renaming a service rewrites the references to it, in the same transaction. That includes the configs of earlier deploys, so that a rollback and `discard` find the service. Deleting one that others use, an app too, answers 409 `in_use` with their names; `shared` can be one of them.
- In a shared project, renaming a service or the project itself rewrites the references of the other projects of the server too, with the configs of their earlier deploys. Deleting a service that another project uses answers `in_use` with `PROJECT/NAME` of the users, and so does turning `is_shared` off or deleting the project while one is used.
- The hub resolves them when it makes the deploy. The deployer gets plain values, as before. The deploy keeps the values of that moment, so a rollback does not change when Postgres gets a new password.

## Databases that Temuku runs

Postgres and Redis as an app whose image, settings, env and files the hub makes (`deploy_apps.managed`), so deploys, rollbacks, start, stop, restart, logs, what waits and Apply work as for every app. People change only its name and memory: other settings get 409 `managed`, and so do its env and files (whoever set them could choose the password) and a deploy of another tag, through the browser, MCP and proposals alike.

| Choice | Image and tag | Container |
|---|---|---|
| `postgres` | `docker.io/library/postgres:18-alpine` | volume `data` at `/var/lib/postgresql`, port 5432, 512 MB, `pg_isready -h 127.0.0.1` as health check |
| `pgvector` | `docker.io/pgvector/pgvector:pg18`, the same with extensions | as `postgres` |
| `redis` | `docker.io/library/redis:8-alpine` | volume `data` at `/data`, port 6379, 256 MB, `redis-server /etc/temuku/redis.conf` with `appendonly yes`, `redis-cli ping` as health check |

The choice is fixed. Always `single`, restart `always`, no domain and no published port: other containers reach it by its slug on the shared network.

- **Images.** The list on the server stays the only rule (rule 3 of deployer.md): the hub adds nothing to it. The page names the entry that is missing, for example `docker.io/library/postgres` (or `docker.io/library/*`), and the Deploy page of the server shows the command that sets the list.
- **Password.** 192 random bits as hex, made by the hub and kept in the vault as an env value: `POSTGRES_PASSWORD`, or for Redis `REDISCLI_AUTH` and the line `requirepass` of its config file, which is mounted like every file. It is never an argument, so `ps` and `docker inspect` of the command do not show it. No answer of the hub holds it but `GET .../env`, the noted read of an admin in the browser that the Copy button of the page uses; the page never shows it.
- **New password.** `POST /api/deploy/apps/{id}/password` stores a new one and deploys the database at once. Postgres takes it after every start: `after_start` runs `psql -f /etc/temuku/password.sql`, which reads it with `\getenv` from the env of the container and runs `ALTER ROLE postgres PASSWORD` with logging of the statement turned off. So the database always has the password of the deploy that serves, also after a rollback. Redis reads its new config file. The apps that use it wait with the new value until they are applied; the answer names them.
- **Version.** The page shows the tag and the digest that serves. Update deploys the same tag again, which brings the newest image of that major version or answers that it already runs. Whether a newer image exists is not known before that: it would take a question to the registry.
- **From the owner's machine.** The port stays closed. The deployer reports the address of the container on the shared network, which the server itself reaches, and the page gives `ssh -N -L 15432:ADDRESS:5432 you@SERVER`; TablePlus, DBeaver or psql then use `127.0.0.1:15432`. Nothing is published on the server, not even on 127.0.0.1. The address changes with a new container.
- **Delete.** As for an app; the volume stays unless `data: true` is sent.

### A database of its own for each project that uses it

A shared project lends its database to the other projects of its server, and each of them gets its own (`tenants` in the hub, `crates/hub/src/tenants.rs`). The shared project itself keeps the superuser and the database `postgres`, and Redis number 0.

- **Postgres.** A database and an owner role, both named after the project, for example `shop`. `USER`, `PASSWORD`, `DATABASE` and `DATABASE_URL` (`postgres://shop:PASSWORD@HOST:5432/shop`) give that project these values; so does `POSTGRES_PASSWORD` and the other keys of its env. The role can log in and owns its database, nothing else: no superuser, no CREATEDB, no CREATEROLE, no REPLICATION, no BYPASSRLS. CONNECT and TEMPORARY of PUBLIC on that database are revoked, so no other role can connect to it, and so are those on the databases `postgres` (the data of the shared project) and `template1`: only the superuser connects there.
- **Read only.** `DATABASE_READ_URL` (`postgres://shop_read:PASSWORD@HOST:5432/shop`) is the role `shop_read`: CONNECT to that database, USAGE on `public` and on the schemas of the owner, SELECT on their tables, and through `ALTER DEFAULT PRIVILEGES FOR ROLE shop` also on the schemas and tables that the owner makes later. It is made with the first apply that references it, not before.
- **Names.** The name of the project when the database is made, `-` included and always quoted in SQL. It never changes: a renamed project keeps its database and roles, because they are found by the id of the project. A name that is taken in this database (by a project of that name before) or that Postgres keeps for itself (`postgres`, `template0`, `template1`, `public`, `none`, `pg`) gets the first 8 characters of the project's id: `shop-k9d9vjhd`. A name made before the ids were CUID2s (v1.1.0) keeps its number, like `shop-12`. A project name holds no `_`, so `NAME_read` never meets another project's name.
- **When.** The first apply of the project that needs it makes it: before any app deploys, the hub asks the deployer to run psql in the running container of the database (deployer.md, `tenant`) and waits for the answer. Every statement can run again, so a lost answer only repeats it. After that nothing runs until a password changes or a read role is wanted. Using only `HOST` and `PORT` needs no database. A deploy of one app (CI, an agent, the Deploy button) that would use a database that is not made yet is refused with 409 `database_not_ready`: apply the project first. Psql that fails stops the apply with 409 `database_refused` and its reason, for example that the database does not run; a deployer before 0.6.1 gets 409 `deployer_outdated`.
- **Not ours.** Temuku marks its roles with a comment that only a superuser can change: `temuku` and a random mark that the hub makes once for each database it keeps. A role of that name without this mark (a hand-made one, or one of an older database of the same name in a volume that is used again), a role with more rights than above or that is a member of another role, or a database of that name that its role does not own is never taken over: the apply fails and names the conflict. When Postgres refuses a name that it never had for this project, the next apply takes the name with the id (`shop-12`), and the error says so. Each psql run sets the attributes above again, and works in the database of the project only as its owner, never as the superuser, with `search_path` set to `pg_catalog` and every built-in named with its schema: functions and settings that its owner puts there never run with more rights.
- **Passwords.** 192 random bits as hex, made by the hub and kept in the vault, one for each role. They reach psql through the env of the exec, which reads them with `\getenv`; they are never an argument or part of the SQL text, and logging is off for those statements. `POST /api/deploy/apps/{id}/tenants/{tenant}/password` makes new ones for both roles of a project, which Postgres takes at once, without a restart. That project's apps then wait to be applied; the answer names them. The hub runs one such job at a time, with the passwords it keeps when the job starts, so two quick new passwords never leave Postgres on the older one.
- **Redis.** A database number from 1 to 15 for each project, kept by the hub: `REDIS_URL` ends in `/NUMBER`. The 16th project gets 409 `redis_full`. There is no shield between projects in Redis, by the owner's choice: every project gets the same password. A number is free again when its project is deleted, with the keys that are left in it.
- **Left over.** Deleting a project never drops its database. The Connection section of the database lists it as left over, and an admin drops it, with its roles and all its data, by typing its name: `DELETE /api/deploy/apps/{id}/tenants/{tenant}` with `{name}`. Deleting the database that Temuku runs forgets them all and keeps its volume; `data: true` is refused with 409 `in_use`, naming them, while a project still has its database in it.
- **Database and role.** A project's database and role have the same name until it uses a database restored from a backup: then the role (and `ROLE_read`) keeps its name and passwords, and `DATABASE_URL` names the restored database. The hub keeps the role apart from the database name (`tenants.role`, null while the same).

## Changes wait until they are applied

Saving changes nothing on the server. A service with changes since its current deploy is `pending`. That includes a changed value in another service that it references, also through a third one or in a shared project, and an app that was never deployed. `POST .../apply` deploys every pending app of the project, or the ones that are named, with the tag it wants (`tag` in its config). It checks all of them first and starts none when one is refused; the message names the app. Without a wanted tag an app is refused with 409 `no_tag`. A deploy that already waits or runs with the same content is returned, not started again. When nothing waits the answer is `[]`.

`changes` names what is different, without values: `env:KEY`, `file:PATH`, `image`, `tag`, `port`, `domains`, and so on as in `AppConfig`, or `new`. For env it says `added`, `changed` or `removed`, and shows the text only when it is exactly one reference. When only the value behind a reference changed, it says `changed` with the same text twice. `POST .../discard` brings back the config of the current deploy, references included. It is refused with 409 `not_deployed` for a named app that was never deployed; without names such apps stay as they are. A changed value in another service is no change of this app, so it keeps waiting. A rollback does not change the wanted tag or the config.

## Hub

Who sees the server sees its projects. Everything that changes something is for admins. No value ever comes back, only references that stand alone.

| Method and path | Body | Result |
|---|---|---|
| `GET /api/projects` | | `ProjectSummary[]` |
| `POST /api/projects` | `{server_id, name}` | `Project`; 409 `name_taken`, `no_deployer` |
| `GET /api/projects/{id}` | | `Project` |
| `PATCH /api/projects/{id}` | `{name?, is_shared?}` | `Project`. Slugs stay. 409 `in_use` for `is_shared: false` while another project uses it |
| `DELETE /api/projects/{id}` | `{name}`, typed again | 204; 409 `has_apps` while an app is left, `in_use` while another project uses it. External services go with it |
| `PUT /api/projects/{id}/shared` | `{set: {KEY: value}, remove: [KEY]}` | `Project` |
| `GET /api/projects/{id}/shared/env` | | `{env: {KEY: value}}`, noted like the env of an app |
| `PATCH /api/projects/{id}/layout` | `{services: [{id, x, y}]}` | 204. Whole numbers from -20000 to 20000. Not a change that waits |
| `POST /api/projects/{id}/apps` | `NewApp & {tag?, x?, y?}`, or `{name, managed: 'postgres' \| 'pgvector' \| 'redis', x?, y?}` | `DeployApp`; 409 `deployer_outdated` for a database on a deployer before 0.6.1 |
| `POST /api/deploy/apps/{id}/password` | | `{deploy: Deploy \| null, users: string[]}`: a new password for a database, deployed at once; `users` are `PROJECT/NAME` of the apps that wait for it now |
| `GET /api/deploy/apps/{id}/tenants` | | `Tenant[]`, the databases or Redis numbers that it keeps for other projects |
| `POST /api/deploy/apps/{id}/tenants/{tenant}/password` | | `{users: string[]}`: new passwords for the roles of one project, taken at once; 409 `left_over` |
| `DELETE /api/deploy/apps/{id}/tenants/{tenant}` | `{name}`, typed again | 204 once Postgres dropped it; 409 `in_use` while its project exists |
| `POST /api/deploy/apps/{id}/tenants/{tenant}/use` | `{name}`, typed again | `{users: string[]}`: the project uses this restored database from now on ([deployer.md](deployer.md#backups)); 409 `in_use`, `not_ready`, `no_project`, 400 `wrong_name` |
| `POST /api/projects/{id}/externals` | `{name, icon, container?, x?, y?}` | `External` |
| `PATCH /api/projects/externals/{id}` | `{name?, icon?, container?}` | `External` |
| `PUT /api/projects/externals/{id}/env` | `{set, remove}` | `External` |
| `GET /api/projects/externals/{id}/env` | | `{env: {KEY: value}}`, noted like the env of an app |
| `DELETE /api/projects/externals/{id}` | | 204; 409 `in_use` |
| `POST /api/projects/{id}/apply` | `{apps?: string[]}` | 202 `Deploy[]` |
| `POST /api/projects/{id}/discard` | `{apps?: string[]}` | `Project` |

`POST /api/servers/{id}/deploy/apps` is gone: an app is always made in a project. `PATCH /api/deploy/apps/{id}` also takes `name`, `image` and `tag`. A changed image is checked like a new one. A deploy with `{tag}`, by a person or CI, also sets the wanted `tag`. The event stream gets `project` with `{server_id, project_id}` on every change of a project that is not the `deploy` of one app, and for the projects that use it when it is shared; the browser then reads the project again.

`container` is the name under which the agent reports the container of an external service, or the name of its app: Coolify gives a container a new name with each deploy. Its state comes from there: `running`, `down`, or `unknown` without a container, without a report, or when the server is silent.

```ts
type Ref = { key: string; service: string; service_id: string | null; target: string; broken: boolean; alone: boolean }
  // `key` uses `${service.target}`; `service` is `project.name` for one of a shared project. service_id is null for `shared` and for a broken one. broken: the service or the variable does not exist. alone: the value is only this reference
type Change = { what: string; how: 'added' | 'changed' | 'removed'; before: string | null; after: string | null }
  // before and after only for settings that are no secret, and for a reference that stands alone
type ProjectSummary = { id: string; server_id: string; name: string; is_shared: boolean
  services: { id: string; name: string; icon: string; status: string; image: string | null; runtime: string | null }[]; pending: number; last_deploy: number | null }
type Project = { id: string; server_id: string; name: string; is_shared: boolean; shared: { keys: string[]; refs: Ref[] } | null   // null for a viewer
  apps: DeployApp[]; externals: External[]; linked: Linked[] }
type Tenant = { id: string; name: string | null; redis: number | null; project_id: string | null; project: string | null; ready: boolean }
  // name for Postgres, redis for Redis. project null: left over. ready: Postgres has it as the hub keeps it
type Linked = { id: string; name: string; icon: External['icon'] | 'app'; project_id: string; project: string }
  // the services of shared projects that it uses, also for a viewer: names and lines only
type External = { id: string; project_id: string; name: string; icon: 'postgres' | 'redis' | 'mysql' | 'mongodb' | 'other'
  container: string | null; status: 'running' | 'down' | 'unknown'; x: number; y: number
  env_keys: string[]; refs: Ref[] }                        // both empty for a viewer
// added to DeployApp: project_id: string; slug: string; x: number; y: number; volumes: string[]; uses: string[]; managed: 'postgres' | 'redis' | null
//   `uses`: ids of the services it references, also for a viewer, because the lines show no secret. A line stays when only the variable is missing
// added to AppConfig: tag: string | null; refs: Ref[]; changes: Change[]; address: string | null   // of its running container on the shared network
```

## Web

The arrangement follows Railway; name, logo, icons and texts are our own.

| Path | Page |
|---|---|
| `/` | Projects, or Servers when no server has a deployer |
| `/servers` | Servers, with everything that was on `/` |
| `/projects/{id}` | Canvas |
| `/projects/{id}/services/{service}?tab=` | The same canvas with the panel of that service |
| `/projects/{id}/metrics`, `/logs`, `/settings` | Of the whole project |
| `/servers/{id}/deploy` | The deployer of this server and its projects |

- **Frame**: a top bar without a line (logo, names with menus, live state, bell, theme), a side bar without a line, and the page in one framed panel. Inside a project the side bar is a narrow rail with icons and labels for screen readers.
- **Canvas**: dots, cards of 288 px, a volume as a strip under its card, dashed lines with corners and an arrow from the user to the used service. A used service of a shared project gets a card of its own, "postgres, from infrastructure", that opens that project and does not move. Move by dragging the ground, zoom with the buttons, the wheel with Ctrl, or two fingers. Cards move by dragging and, for the keyboard, with Alt and the arrow keys. A list view has the same content for small screens and screen readers.
- **Panel**: slides over the canvas from the right, the whole page on small screens. Tabs: Deployments, Variables, Metrics, Logs, Settings. For an external service: Variables, Metrics, Settings. For a database that Temuku runs: Deployments, Connection (user, password to copy, references, a new password, the SSH tunnel, version and update, and in a shared project the databases of the other projects with a new password for each and a drop for those left over), Metrics, Logs, Settings (name, memory, delete).
- **Variables**: a name, a value or a reference. Typing `${` or using the button opens the list of everything that can be referenced. An editor for the whole .env text. Values show as dots, references as text.
- **Bar for waiting changes**: "Apply 2 changes", with the details and Deploy.
- **Settings** of a service, a project, a server and the hub share one layout: sections on a line with icons, a filter on top, and a list of the sections on the right.
- No canvas library. The first load stays under 80 kB of JavaScript, the canvas loads when it is opened.
