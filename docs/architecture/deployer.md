# Deployer contract

`temuku-deployer` runs prebuilt container images on a server. It is optional and separate from the read-only monitoring agent. Protocol types live in `crates/proto/src/deploy.rs` and `web/src/types.ts`.

## Rules

1. The hub never sends raw Docker flags or Compose files. It sends typed structs re-validated by `temuku_proto::deploy::check`. Commands (`pre_deploy`, `command`, `cron`) execute as argv arrays without a shell unless explicitly invoking `sh -c`.
2. The deployer never shells out or invokes the `docker` CLI; it talks directly to the Docker socket API.
3. Allowed images are enforced locally via `TEMUKU_IMAGES` in `/etc/temuku/deployer.env` (an empty list blocks all deploys). The hub can read this list but cannot edit it. Because env values and files come from the hub and containers share networks with Traefik, protect the hub as a privileged control plane.
4. Running versions are untouched until the new image is pulled locally and resolved to a digest.
5. Unknown state never triggers deletion: if Docker or Traefik is unreachable, nothing is stopped or removed.
6. The deployer only modifies containers, volumes, images, and route files it created (matching both container name and `temuku.managed=true` label).
7. Once started, a deploy belongs to the deployer; losing hub connectivity mid-deploy does not abort it.
8. Results persist before notifications or cleanup run, so post-deploy errors never mark a live deploy as failed.
9. Env values, files, tokens, and registry credentials never appear in logs or notifications. Failed `pre_deploy` and cron output tails are scrubbed by both deployer and hub. Only audited browser `GET .../env` requests by an admin can read raw env values.

## Server

Configuration lives in `/etc/temuku/deployer.env` (`0600`):

| Setting | Purpose |
|---|---|
| `TEMUKU_HUB`, `TEMUKU_TOKEN`, `TEMUKU_ALLOW_HTTP` | Hub connection with a deployer token (`tmr_...`) |
| `TEMUKU_IMAGES` | Comma-separated image allowlist (`ghcr.io/acme/shop`, `ghcr.io/acme/*`) |
| `TEMUKU_ROUTES` | Traefik dynamic config directory (auto-detected by installer) |
| `TEMUKU_NETWORK` | Docker network shared with Traefik, for apps of projects that are not isolated |
| `TEMUKU_TRAEFIK` | Name of the Traefik container, which joins the network of every isolated project. Empty: the one on `TEMUKU_NETWORK` that publishes the ports of `TEMUKU_PROXY` |
| `TEMUKU_CERT_RESOLVER`, `TEMUKU_WILDCARD_RESOLVER` | Traefik TLS resolvers (wildcard domains require the second) |
| `TEMUKU_ENTRYPOINTS` | Default `http,https` |
| `TEMUKU_PROXY` | Local Traefik endpoints (`http://127.0.0.1:80,https://127.0.0.1:443`) used to confirm route switches |
| `TEMUKU_METRICS` | Prometheus metrics of the local Traefik, like `http://127.0.0.1:8082/metrics` (auto-detected by installer; empty when it has none) |
| `TEMUKU_CLEANUP` | `weekly` runs cleanup Sundays at 03:00 UTC; off by default |

State persists in `/var/lib/temuku-deployer` (`0700`): `apps/NAME/state.json` and `apps/NAME/files/JOB/`. Private registry logins come from `/root/.docker/config.json` via `docker login`. The installer reuses an existing Traefik instance and only starts its own (3.8) if ports 80 and 443 are free. See [Move Traefik from 3.6 to 3.8](../guides/update-traefik.md) for a proxy that already runs.

## Deploy lifecycle

Deploys serialize per app under `flock`, with at most 2 concurrent pulls per server. Every step has a deadline and writes to `state.json` before starting.

1. **Pulling**: resolves the tag to a digest and pulls it unless already cached locally (allowing offline rollbacks). Refuses pulls below 1 GB or 5% free disk and aborts below 512 MB. If both digest and spec match the active deploy, exits immediately as a no-op.
2. **Starting**: for an isolated project, prepares its [network](#networks) first. Creates `temuku-NAME-JOB` on the network of the app (alias `NAME`, labels `temuku.app`, `temuku.job`, `temuku.managed=true`, `traefik.enable=false`). If `pre_deploy` is set, runs it first in `temuku-NAME-JOB-pre` (deadline `health_secs`; non-zero exit aborts without affecting the live version). For apps with volumes or `single: true`, stops the old container first (keeping it for rollback) after dropping its network alias for 0.3 s.
3. **Checking**: probes the new container directly. With `health_path`: expects HTTP 200 to 399 (no redirects, `Host` set to first domain), two consecutive successes every 500 ms (5 s timeout) within `health_secs` (default 60). Otherwise waits for the image's `HEALTHCHECK`, or open TCP port + 5 s uptime (10 s for portless workers).
4. **Switching**: writes the Traefik route file and verifies every entrypoint every 100 ms for up to 15 s (serialized per server to prevent domain conflicts). Rolls back the route file if unconfirmed.
5. **Draining**: persists and reports the result, then waits `drain_secs` (10), disables restart, sends `SIGTERM`, waits `stop_secs` (30), sends `SIGKILL`, and removes the old container.
6. **Cleanup**: retains images for the active deploy plus the 4 previous good deploys per app, removing older unused digests.

Failures before step 4 remove the new container, restart the previous container if it was stopped (evicting the new image if disk is full), and write the container log tail to `apps/NAME/failed.log` on disk. After a crash or reboot, the deployer recovers from `state.json` and the active route file, rolling back unfinished pre-switch jobs and finishing post-switch drains.

## Health while it serves

The deployer looks at every app about every 30 s, 8 at a time, for as long as it runs. It only tells the hub: nothing is restarted or rolled back.

- **What it asks**: the health path of the version that serves, directly at its container, with the deadline (5 s) and the accepted answers (200 to 399) of a deploy. Three misses in a row make the app `failing`, one good answer ends that. Without a health path, Docker's own health check counts.
- **Restart loops**: a container that Docker started again three times without settling is `failing` too, and stays so between two crashes. It has settled once it ran for a minute and twice as long as the longest time between its last starts, at most 5 minutes.
- **Left out**: apps that are stopped, apps that are paused for a backup of their volumes, and apps with a running job. A container that is paused for any other reason is failing ("its container is paused"). `state.json` of a deployer before 1.5.0 names no health path, so only Docker counts until the next deploy.
- **Alert**: the hub opens a `health` alert (subject `PROJECT/NAME`) after 2 minutes of failing and resolves it after 2 minutes well. A stop, a removal or another version ends it at once. The hub counts by its own clock and keeps the count in its database. It opens nothing while the deployer is offline, or while the `app` alert of the same app is open.

## Container

Every container enforces `no-new-privileges`, drops all Linux capabilities except `CHOWN`, `DAC_OVERRIDE`, `FOWNER`, `KILL`, `NET_BIND_SERVICE`, `SETGID`, and `SETUID`, caps PIDs at 2048, and limits `json-file` logs to 3 x 10 MB.

- **Allowed fields**: image, env, port, memory, CPU, volumes (`temuku-APP-NAME`, local driver with no options), read-only mounted files, `command` (`Cmd`), and `restart` (`always` = `unless-stopped`, `on_failure` 1 to 100 retries, or `never`).
- **Memory**: a new app that does not say `memory_mb` gets 512 MB; an explicit `null` leaves it without a limit.
- **Blocked fields**: host ports, `privileged`, devices, host namespaces, `VolumesFrom`, custom security options, runtimes, sysctls, and entrypoints.
- **Database hooks**: managed databases also use `health_cmd` (Docker `CMD` healthcheck) and `after_start` (runs via `docker exec` once healthy, before route switch). See [projects.md](../features/projects.md).
- **Compatibility**: optional fields (`pre_deploy`, `command`, `restart`, `cron`, `health_cmd`, `after_start`, `noindex`, `network`) are omitted when unused so older deployers stay compatible (`409 deployer_outdated` when required). `maintenance` and `rate_limit` need a deployer of 1.5.0, like `network`. Commands allow up to 50 args of 4096 bytes each.

## Networks

An app without `network` in its spec runs on `TEMUKU_NETWORK`. An app of an [isolated project](../features/projects.md#isolation) runs on `temuku-net-PROJECTID` (a bridge with the label `temuku.managed=true`) and on nothing else (`crates/deployer/src/network.rs`).

- **Who joins**: the Traefik container joins every project network. A service of a shared project (`network.shared`) joins the networks of all projects, and `TEMUKU_NETWORK` while an app of a project that is not isolated is there. `network.guests` names the apps that join while they still run on `TEMUKU_NETWORK`. Consumers never join the network of a shared project, so two projects never meet.
- **Moving**: before a new version starts, the deployer makes the network and connects Traefik and the guests to it, live and under their usual alias. Containers of a project that moved halfway therefore reach each other in both directions. Turning isolation off moves the apps back in the same way.
- **What replaces a container**: a change of the name or of `shared`. A change of the guests does not.
- **Repair**: every 5 seconds, one list of the containers shows who is missing, such as a Traefik container that was made again. Nothing is asked while no project is isolated.
- **Removal**: the network goes with the last version on it, also after a first deploy that failed. While a scheduled job still runs on it, it stays until the next deploy or start of the deployer. A network with a container of somebody else stays.
- **Gateway**: joins use gateway priority -1, so the traffic of a container to the internet stays on its first network. Docker before 28 ignores this and takes the network whose name sorts first. With such a Docker, `TEMUKU_NETWORK` must sort before `temuku-net-` (like `coolify` or `temuku`), or every join cuts the open connections of Traefik.
- **Addresses**: an app with a volume or `single` gets the same address on every network when it is deployed, rolled back, restarted, stopped and started, or has a volume restored (`crates/deployer/src/address.rs`). Clients that look a name up once, such as postgres.js and ioredis on Bun, keep working. If somebody else took the address, the app starts with another one and the job has a warning.
  - *Networks made since 1.5.1*: Docker gives out only the upper half of the range by itself, and such apps have a fixed address in the lower half. It also survives `docker restart`, a crash and a reboot of the server.
  - *Older networks and `TEMUKU_NETWORK`*: Docker refuses fixed addresses there and hands out the lowest free one. So the deployer holds the free ones below the old address with small containers (`temuku-hold-N`) until the app is back, and starts nothing else meanwhile. This does not cover a crash, `docker restart` or a reboot. During a restore, another app may take the address.
  - *To renew an older network without an outage*: turn isolation of the project off, apply, wait until `docker network ls` no longer shows its network, then turn it on and apply again. An app that stops for its deploy pauses twice. Leave a shared project as it is: no other project uses its own network, and its databases would stop twice.
- **Limit**: Docker has address ranges for about 30 networks. For more projects, set `default-address-pools` in `/etc/docker/daemon.json`.

## Scheduled jobs

Apps support up to 10 scheduled jobs in `cron: [{name, schedule, command, limit_secs}]` (`limit_secs` 10 to 86400). Changing only cron jobs updates the schedule without replacing the running container.

- `schedule` uses standard 5-field UTC cron (`*`, lists, ranges, steps; no month/day names or `@daily`). Impossible dates (like Feb 30) are rejected.
- Runs locally on the deployer (surviving hub disconnects), recording each run minute in `apps/NAME/cron.json` so restarts never double-run. Missed minutes during downtime are not backfilled.
- Executes in `temuku-NAME-JOB-cron-JOBNAME` using the serving container's image, env, files, volumes, networks, and limits (no network alias, `restart: no`, removed on exit). Overlapping runs of the same job are skipped, and so are runs while a volume of the app is restored. Removing the app ends its runs, also one that starts at that moment.
- Outcomes (`ok`, `failed`, `time_limit`, `skipped`) and 400-byte scrubbed log tails report to the hub (retaining 20 runs per job, 200 per app). Failures open a `cron` alert; the next `ok` run (or removing the job/app) resolves it.

## Backups

With a backup repository in the hub settings ([contract.md](contract.md#rules)) Temuku backs up what its services keep, on by default, with a switch per service:

| Service | What | Files |
|---|---|---|
| Managed Postgres | every database but the templates and `temuku_restore_test`, and the roles with their passwords and grants | `DATABASE.dump.age`, `globals.sql.age` |
| Managed Redis | its RDB file | `dump.rdb.age` |
| Any other app with volumes | each volume of the version that serves | `VOLUME.tar.gz.age` |

Each service runs every 1, 6 (default), 12 or 24 hours, at whole hours UTC counted from 03:00, and keeps 14 days by default (1 to 90). The hub also backs up [its own data](#hub-data). External databases are not backed up. Volumes, Redis, roles, the second copy and the sandbox test need a deployer of 1.5.0; an older one goes on with its databases.

### Architecture and storage

- **Split responsibilities**: the hub manages schedules and GitHub release metadata (`api.github.com`); the deployer dumps, encrypts, and uploads directly to `uploads.github.com`, so plaintext never touches the hub. Temporary GitHub tokens and the keys of the bucket live in deployer RAM only for the job.
- **Release format**: daily tags follow `backup/KEY8/PROJECT-SERVICE-ID/YYYY-MM-DD`. Another backup of the same day adds its time before the extension (`DATABASE.HHMMSS.dump.age`). `KEY8` is the first 8 chars of the hub's age public key. Retention prunes only after a fully successful backup, counting successful days so failed runs never evict good backups.
- **Second copy**: with an S3 bucket in the settings every file also goes there, after GitHub, as `TAG/ASSET` ([setup](../guides/backup-bucket.md)). `crates/s3` signs one `PUT` per file (SigV4) with `If-None-Match: *`, so nothing is replaced, and the hub never deletes there. A failed copy is the `copy_error` of its file and never fails the backup. When GitHub makes no release or refuses a file, the copy still goes out and the run fails.
- **Databases**: `pg_dump --format=custom --no-password --lock-wait-timeout=300s` runs via Docker exec as each database's owner role (never running foreign DBs as superuser). An owner whose own tables have `FORCE ROW LEVEL SECURITY` needs `ALTER ROLE ... BYPASSRLS`; the error says so. The roles come from `pg_dumpall --globals-only` as the superuser. Output streams through age (X25519) into an unlinked `0600` temp file under `TEMUKU_STATE/backup/` so plaintext never touches disk.
- **Volumes**: a first pass reads them while the app runs and writes nothing. Volumes that are larger than 2 GB as a file, or take longer than 120 seconds together, fail the backup there, so such an app never stands still. Then the container is paused (`docker pause`), all its volumes are read as tar and gzip, and it goes on, after 120 seconds at the latest: then the backup fails. The upload comes after that. Docker reads the volumes through a second container of the same image that is never started, so no shell and no other image is needed. The id of a paused container is on the disk before the pause, and the next start of the deployer unpauses it, or `temuku-deployer unpause`, which systemd runs when the service stops. A stopped app is read as it is. A deploy of the app waits during both passes. A volume with more than about 200,000 symbolic links is refused. A scheduled job that runs beside the app is not paused.
- **Redis**: `BGSAVE`, then the RDB file, without a pause.
- **Limits and alerts**: aborts files >= 2 GB, below 1 GB free disk, or idle for 10 min. One backup runs per server at a time. A run of the schedule that failed or could not start is tried again after an hour, one of volumes at its next time, because the app stands still for it. A failure, no successful backup for two intervals and two hours (at least 8 hours), or a day of failed copies opens a `backup` alert. The hub keeps the latest 100 runs per service, and those that worked for 100 days.

### Restore and weekly tests

- **One-click restore**: admins restore any verified backup file into a new database (`DATABASE_restored_YYYYMMDD`, never overwriting live data). The hub sends the asset ID, expected upload SHA-256, and decrypted age private key in memory for that job. The deployer downloads from GitHub's single verified asset redirect, verifies SHA-256 before decrypting, and streams into `pg_restore --no-owner --no-privileges --single-transaction --exit-on-error` as the verified tenant role (or `postgres` for the `postgres` DB).
- **Cutover**: "Use for PROJECT" switches a project's `DATABASE_URL` to a restored copy (keeping its role and passwords) and marks apps pending.
- **Volume restore**: an admin types the name of the app. The deployer first reads the whole file: a damaged one, or one with a device, a path outside of the volume or a path through a link, changes nothing. Then the app stops, the content of the volume is copied into `temuku-APP-VOLUME-before-YYYYMMDDHHMMSS`, the volume is emptied and the backup unpacked with owners and modes. If a step fails, or the deployer dies, the old content goes back. The app starts again on every path. The copy stays until you delete it with `docker volume rm`, or the app with its data. The disk needs room for both.
- **Weekly test**: on Sundays after the first backup from 03:00 UTC. Each database, also one that Temuku did not make, is restored into a Postgres of its own: a container of the same image without a network, with 512 MB of memory and a volume that goes with it. The roles come first, then `pg_restore` as the superuser of that container, and the tables are counted. It is removed on every path, after a crash by the next start. Each volume archive is decrypted and read to its end. A Redis file is not tested. A deployer before 1.5.0 uses the temporary database `temuku_restore_test` in the real Postgres and leaves out databases that Temuku did not make. A failed test opens a `backup` alert that only a passing test resolves, and is tried again after an hour while it is Sunday.
- **Manual restore**: download `DATABASE.dump.age`, decrypt with `age -d -i key.txt -o DATABASE.dump DATABASE.dump.age`, inspect with `pg_restore --list`, and restore with `pg_restore --no-owner --single-transaction -U ROLE -d NEW DATABASE.dump`. Foreign (non-Temuku) databases restore manually only (`409 restore_by_hand`). After losing a whole server, restore the roles first with `globals.sql.age`. Every kind of file, and Redis, is in [the guide](../guides/backup-bucket.md#restore-from-the-bucket-by-hand).

### Hub data

The hub backs up its own data every 6 hours from 03:00 UTC while a backup repository is connected. The first backup runs within about a minute of the first start with this feature. It has no switch or env variable of its own.

- **Contents**: a consistent copy of `temuku.db` (projects, domains, sealed env values and files, users, history) and the key file that opens the sealed values (`temuku.key` or `TEMUKU_KEY_FILE`). Together they are everything, so they are only uploaded encrypted.
- **Copy and upload**: SQLite `VACUUM INTO` runs over a second connection, so reports and the web app keep working. The plain copy is a `0600` file in the data folder whose name is removed once the copy is written. The hub encrypts each file with age for the same public key as the database backups and uploads it to `uploads.github.com` itself (TLS, no redirects), then to the bucket of the second copy when one is set.
- **Release format**: tag `backup/KEY8/hub/YYYY-MM-DD` with `temuku.db.age` and `temuku.key.age`. Another run on the same day adds `temuku.HHMMSS.db.age` and `temuku.HHMMSS.key.age`; always use two files with the same time.
- **Retention**: keeps the newest 14 days that worked. Older releases go with their tags, only below that prefix.
- **Failures**: retries every hour. Telegram and the webhook get the first failure and the first success after it (event `backup`, `server` null). **Hub settings > Backups** shows the newest result. It opens no alert, because a `backup` alert belongs to a server.
- **Restore**: follow "Restore the hub on a new server" in the [README](../../README.md#update-and-remove). It needs the private key downloaded beforehand.

### Encryption key

The hub encrypts env values, files, deploy snapshots, proposals, database passwords, the secrets of its settings, and TOTP secrets with ChaCha20-Poly1305 (`aws-lc-rs`) and `temuku.key` (or `TEMUKU_KEY_FILE`). Each value is bound to its table, row, and column. `SEALED` in `crates/hub/src/vault.rs` lists the columns, and a test fails when a column of bytes is neither there nor marked as no secret.

`temuku-hub rotate-key` runs beside the hub and gives every value a new key:

1. It takes the write lock of the database and replaces the key file with a copy of itself, which shows whether the file can be replaced.
2. It writes the new key to `temuku.key.new` and syncs it to the disk.
3. One transaction encrypts every value again and changes the fingerprint of the key in the database.
4. `temuku.key.new` takes the place of `temuku.key`. The old key is overwritten and not kept.

The hub reads both files and uses the one that the fingerprint names, so a crash between any two steps leaves a hub that reads everything. At the start it finishes step 4. A value that the hub seals while step 3 runs is refused by SQLite and not stored with the old key. A hub backup takes the key that opens its own copy of the database.

## Stored logs

The deployer keeps what every container of an app writes, also pre-deploy commands and scheduled jobs, in `TEMUKU_STATE/logs/APP` (folders `0700`, files `0600`), for 7 days and at most 200 MB per app. Deploys, rollbacks and failed versions do not end it.

- **One thread** follows all containers and sleeps while none of them writes. An app that writes more than about 1 MB/s is read later than it writes; what Docker rotates away before that (3 x 10 MB per container) is lost.
- **After a restart** of the deployer it goes on after the last stored line, without a gap while Docker still has the lines, and without storing one twice.
- **Hidden values**: env values, files and their lines of 6 characters or more are written as `[hidden]`. The hub hides what else it knows when it answers. A container whose env cannot be read is not stored.
- **Long lines** are cut at 8 KB.
- **Little space**: nothing is stored below twice the free space that a pull needs (2 GB and 10%), so logs never take the room of a deploy. It goes on when there is room.
- **Removing** an app with its data deletes its logs. Otherwise they age out, and an app with the same project and name shows them again until then.
- **Search**: plain text in any case and a time window, the newest line first, at most 5 seconds. A page ends after `limit` lines, but never inside of a millisecond, so it can hold more; `before` with the time of its last line gives the next one. An answer stays below 750 KB: when a millisecond does not fit any more, the page ends before it.

## Requests per app

With `TEMUKU_METRICS` set, the deployer reads the metrics of Traefik at the start of every minute and sends requests, 4xx, 5xx and the estimated 50th and 95th percentile of each app with a route. It does so only after the hub sent `watch`. An app that nobody asked is sent with 0, so a missing minute means that nothing was measured.

- Counted per router (`addrouterslabels`), a request that waits for a restarting app counts once, and an answer of Traefik itself counts too: `429` over a rate limit as 4xx, `503` during maintenance as 5xx. Counted per service, every retry counts.
- After a restart of the proxy its counters begin at 0 again; the deployer notices and counts only what is new.
- The hub keeps minutes for 24 hours and hours for 30 days. Response times of an hour are the average of its minutes, weighted by requests.

[Move Traefik from 3.6 to 3.8](../guides/update-traefik.md#metrics) says how to switch the metrics on.

## Docker cleanup

Cleanup removes deployer-tracked images beyond the active + 4 rollback versions and failed containers. It never touches volumes (except `DELETE` with `data: true` on managed databases) or named images from other container tools.

- Triggered on demand from the UI (previewed first) or weekly with `TEMUKU_CLEANUP=weekly`.
- On-demand cleanup also prunes dangling untagged images (`<none>:<none>`) and build cache unused for 7 days (`docker builder prune --filter until=168h`).
- Server status responses report read-only config (`TEMUKU_IMAGES`, entrypoints, cert resolvers, weekly cleanup) and registry login health (`present`, `missing`, `helper`, `invalid`) without exposing credentials.

## Routing

Each app writes `TEMUKU_ROUTES/temuku-NAME.yml` atomically (temp file beside the watched folder, then rename) using JSON-formatted YAML. A permanent `temuku.yml` prevents empty-config reloads.

- **Cutover proof**: a `/.well-known/temuku/JOB` router returns `418` when live (verified against nonexistent job `0`), so apps with domains cannot block `/.well-known/temuku`.
- **Retries and compression**: retries failed connections 3 times (30 times over ~20 s for `single`/volume apps). Enables gzip/Brotli/zstd compression except on `text/event-stream`. Optional `noindex` adds `X-Robots-Tag: noindex, nofollow, noarchive`.
- **Maintenance**: `maintenance: true` answers `503` to every visitor while the app keeps running (Traefik's `ipAllowList` with an address that nobody has). Proof routes and closed paths answer as before, so deploys go through behind it. A rollback keeps it as it is now, whatever the older version had.
- **Rate limit**: `rate_limit: {average, burst}` lets each visitor address send `average` requests per second and `burst` at once; the rest gets `429`. An IPv6 visitor counts by its /64. Behind a proxy in Traefik's `forwardedHeaders.trustedIPs`, such as Cloudflare, the address is the last one in `X-Forwarded-For`, which that proxy adds; everybody else is counted by connection, and Traefik drops their `X-Forwarded-For`. A proxy that Traefik does not trust, or a second proxy behind the first, counts as one visitor.
- **Without a new container**: changing only `maintenance` or `rate_limit` rewrites the route, also when the app is down or unhealthy. A second proof router (the job of the change) confirms that Traefik uses it; otherwise the old route comes back and the job fails.
- **HTTPS and domain states**: HTTP redirects to HTTPS. The cert resolver attaches only after public proof succeeds (preventing Let's Encrypt rate-limit burn). Background checks track each domain as `waiting`, `issuing`, or `ready` (with cert expiry), firing `domain` alerts if a ready domain fails for 10 min or expires within 14 days.
- **Conflict and path protection**: refuses domains already claimed by other containers or route files. Blocked paths return `418` case-insensitively and reject `%2F`, `%5C`, or `;` bypasses (ranked above wildcards). Broken third-party Traefik files are named if a switch times out.

## Connection

The deployer connects to `GET /api/deployer/live` over TLS with `Authorization: Bearer tmr_...` (rejecting browser `Origin` headers). One connection per server. Telegram and the webhook hear, at most once an hour, when two programs use one token, and when a deployer connects from another public address or reports other public addresses than before. That compares with the last 8 addresses since the token was made. A peer address that is never the server's own and keeps changing (a CDN in front of the hub, a line without a fixed address) is told twice and then ignored. Pings every 20 s, 60 s silence timeout, 2 to 60 s backoff.

- `hello`: verifies protocol version and reports server public IPs (`addresses`) and running container IPs (`address`, on the network of the app).
- `run`: executes or returns cached results for a job ID (CUID2 string since v1.1.0; pre-1.1.0 deployers are rejected).
- `check_domains` (v1.3.0+; viewers may ask too, once in 10 s per app, else `429 too_soon`), `run_cron`, `docker`, `tenant`, `backup` (`others` in v1.0.3+, `globals` and `copy` in v1.5.0+), `archive` and `restore_volume` (v1.5.0+), `restore` (`sandbox` in v1.5.0+), `remove` (`data: true` in v0.6.1+): RPC messages handled concurrently (up to 4 background ops).
- `watch` (v1.5.0+): sent once after `hello`; the deployer then sends `traffic` every minute.
- `find_logs` (v1.5.0+): searches the [stored log](#stored-logs) of one app.
- **Log streams**: max 4 per server, 500-line backlog, 64 KB/s cap (drops and counts overflow). Always follows the app's newest container without blocking deploys.

## Hub API

Deploy states: `queued`, `running`, `succeeded`, `failed`, `superseded`. Each app runs one job and queues at most one next job. Priority: human > CI > AI agent (human stops/rollbacks block CI with `409 stop_waiting` / `rollback_waiting`). Queued jobs time out after 15 min; running jobs after 30 min.

Env values, files, and deploy snapshots are [encrypted](#encryption-key). The last 20 deploy specs are retained for rollback.

| Method and path | Body | Result |
|---|---|---|
| `POST /api/servers/{id}/deployer` (admin) | | `{install_command}` (rotates token) |
| `DELETE /api/servers/{id}/deployer` (admin) | | `204`; `409 has_apps` |
| `GET /api/servers/{id}/deploy` | | `DeployOverview` |
| `GET /api/servers/{id}/deploy/activity?before=` (admin) | | `Activity[]` |
| `POST /api/servers/{id}/deploy/apps` (admin) | `NewApp` | `DeployApp`; `409 name_taken`, `domain_taken` |
| `GET /api/deploy/apps/{id}` | | `DeployApp` (`config` null for viewer) |
| `PATCH /api/deploy/apps/{id}` (admin) | `Partial<AppConfig>` (no env/files) | `DeployApp` |
| `PUT /api/deploy/apps/{id}/env` (admin) | `{set: {KEY: value}, remove: [KEY]}` | `DeployApp` (keys only) |
| `GET /api/deploy/apps/{id}/env` (admin, browser) | | `{env: {KEY: value}}` (audited) |
| `PUT /api/deploy/apps/{id}/files` (admin) | `{set: [{path, content}], remove: [path]}` | `DeployApp` |
| `DELETE /api/deploy/apps/{id}` (admin) | `{name, data?}` | `204` (`data: true` for managed DBs only) |
| `GET /api/deploy/apps/{id}/deploys?before=` | | `Deploy[]` (newest first) |
| `POST /api/deploy/apps/{id}/deploys` (admin) | `{tag}` or `{rollback_to: id}` | `202 Deploy` (successful rollback restores saved config) |
| `POST /api/deploy/apps/{id}/action` (admin) | `{action: "restart" \| "stop" \| "start"}` | `202 Deploy` |
| `POST /api/deploy/apps/{id}/token` (admin) | `{days}` (1 to 365) | `{token, expires_at}` (shown once) |
| `DELETE /api/deploy/apps/{id}/token` (admin) | | `204` |
| `GET /api/deploy/apps/{id}/logs` (admin) | | SSE (`log`, `end`) |
| `GET /api/deploy/apps/{id}/logs/history?text=&from=&before=&limit=` (admin) | | `LogPage`, newest first; `from`, `before` in ms, `limit` 1 to 500 (200). More than `limit` when lines share a millisecond; `400 invalid_search`; `409 deployer_outdated` (< 1.5.0), `deployer_offline`, `logs_not_read` |
| `GET /api/deploy/apps/{id}/traffic?range=24h\|7d\|30d` | | `Traffic`: a point per minute for `24h`, else per hour |
| `GET /api/deploy/apps/{id}/cron` (admin) | | `CronRuns[]` |
| `POST /api/deploy/apps/{id}/domains/cloudflare` (admin) | `{domain}` | `200 {added}` (A/AAAA records, DNS only); `409 dns_record_exists`, `cloudflare_not_set`, `no_address`, `cloudflare_no_zone` |
| `POST /api/deploy/apps/{id}/domains/check` | | `202`; `400 no_domains`; `409 deployer_outdated` (< 1.3.0), `deployer_offline` |
| `POST /api/deploy/apps/{id}/cron/{name}/run` (admin) | | `202`; `409 cron_running`, `deployer_offline` |
| `GET /api/deploy/apps/{id}/backups` (admin) | | `Backups` (`404` without a managed database or a volume) |
| `PATCH /api/deploy/apps/{id}/backups` (admin) | `{on?, keep?, hours?}` (1 to 90 days; every 1, 6, 12 or 24 hours) | `Backups`; `400 invalid_keep`, `invalid_hours` |
| `POST /api/deploy/apps/{id}/backups` (admin) | | `202`; `409 backups_not_set`, `not_deployed`, `backup_running`, `deployer_outdated`, `deployer_offline` |
| `POST /api/deploy/apps/{id}/backups/restore` (admin) | `{run, database}` | `202`; `404 not_found`; `409 role_gone`, `no_checksum`, `restore_by_hand` |
| `POST /api/deploy/apps/{id}/backups/restore-volume` (admin) | `{run, volume, name}` (`name`: the typed name of the app) | `202`; `400 wrong_name`; `404 not_found`; `409 volume_gone`, `no_checksum` |
| `GET /api/servers/{id}/deploy/docker` (admin) | | `DeployerDocker`; `409 deployer_outdated`, `deployer_offline`, `deployer_busy`; `504 deployer_slow` |
| `POST /api/servers/{id}/deploy/cleanup` (admin) | | `DeployerDocker` (`504` after 60 s if still running) |
| `POST /api/ci/deploy` (`Bearer tmd_...`) | `{tag}` | `202 CiDeploy`; `429 too_many_deploys` (10/min); `409 stop_waiting`, `rollback_waiting` |
| `GET /api/ci/deploy/{id}?wait=50` (`Bearer tmd_...`) | | `CiDeploy` |
| `GET /install-deployer.sh`, `GET /download/temuku-deployer-linux-{amd64,arm64}[.sha256]` | | Same as agent installer/downloads |

SSE emits `deploy` (`{server_id, app}`) on changes. Activity retains the latest 500 entries per actor/app. Deploy tokens are scoped to one app, hashed at rest, and trigger `deploy` notifications (never including secret values).

```ts
type DeployOverview = { deployer: { connected: boolean; version: string | null; outdated: boolean; last_seen: number | null; images: string[] } | null
  apps: DeployApp[] }
type DeployApp = { id: string; server_id: string; name: string; image: string; domains: string[]
  status: 'new' | 'running' | 'failing' | 'stopped' | 'unknown'
  exit_code: number | null // exit code while stopped
  domain_states: { domain: string; state: 'waiting' | 'issuing' | 'ready'; expires?: number; checked: number }[]
  failing: { why: string; since: number } | null // while status is 'failing'
  runtime: string | null   // bun, deno, node, python, go, rust, java, php, ruby, or dotnet
  current: Deploy | null   // active deploy
  latest: Deploy | null    // queued, running, or failed
  config: AppConfig | null }
type AppConfig = { port: number | null; domains: string[]; blocked_paths: string[]; health_path: string | null; health_secs: number
  noindex: boolean         // adds X-Robots-Tag
  maintenance: boolean     // 503 for every visitor
  rate_limit: { average: number; burst: number } | null // per second (1 to 10000) and at once (1 to 20000), per visitor address
  single: boolean; drain_secs: number; stop_secs: number; memory_mb: number | null; milli_cpus: number | null
  volumes: { name: string; path: string }[]; env_keys: string[]; file_paths: string[]
  pre_deploy: string[]; command: string[]   // argv arrays, no shell
  restart: { policy: 'always' } | { policy: 'never' } | { policy: 'on_failure'; retries: number }
  cron: { name: string; schedule: string; command: string[]; limit_secs: number }[] // UTC
  pending: boolean
  token: { expires_at: number; last_used: number | null } | null }
type NewApp = { name: string; image: string } & Partial<Omit<AppConfig, 'env_keys' | 'file_paths' | 'pending' | 'token'>>
type Deploy = { id: string; kind: 'deploy' | 'rollback' | 'restart' | 'stop' | 'start' | 'remove'; tag: string; digest: string | null
  status: 'queued' | 'running' | 'succeeded' | 'failed' | 'superseded'; step: 'pulling' | 'starting' | 'checking' | 'switching' | null
  message: string; warnings: string[]; by: string; created_at: number; started_at: number | null; finished_at: number | null
  can_roll_back: boolean }
type Activity = { id: string; at: number; by: string; app: string | null; what: string }
type CiDeploy = { id: string; status: Deploy['status']; finished: boolean; message: string }
type DeployerDocker = { logins: { registry: string; login: 'present' | 'missing' | 'helper' | 'invalid' }[]
  unused: { images: number; containers: number; bytes: number; untagged: number; untagged_bytes: number; build_cache_bytes: number } | null
  entrypoints: string[]; cert_resolver: string; wildcard_resolver: string; weekly_cleanup: boolean
  metrics: boolean }       // the deployer can read the metrics of the proxy
type LogPage = { lines: { at: number; text: string }[]; more: boolean }   // at: unix ms
type Traffic = { metrics: boolean   // whether any app of the server was measured in the last 10 minutes
  points: { t: number; requests: number; client_errors: number; server_errors: number; p50: number | null; p95: number | null }[] } // ms
type CronRuns = { name: string; next: number[]   // next 3 runs, unix seconds
  runs: { started: number; secs: number; outcome: 'running' | 'ok' | 'failed' | 'time_limit' | 'skipped'; exit_code: number | null; log: string }[] }
type Backups = { available: boolean
  repository: string | null; on: boolean; keep: number; hours: 1 | 6 | 12 | 24; next: number | null
  runs: { id: string; started: number; ended: number | null; outcome: 'running' | 'ok' | 'failed'; message: string
    tag: string; by: string | null
    kind: 'backup' | 'test' | 'restore'
    databases: { database: string; asset?: string; bytes: number; error?: string; owner?: string; tables?: number; restored?: string
      asset_id?: number; sha256?: string; mark?: string
      copy_error?: string // the second copy failed, the backup did not
      note?: string; foreign?: true }[] }[] // latest 100; foreign = manual restore only
      // also volumes, redis and the roles (globals), told apart by the end of asset; tables = files of a volume
  test: Run | null
  restored: { id: string; database: string; project: string | null }[]
  targets: Record<string, string> }
```
