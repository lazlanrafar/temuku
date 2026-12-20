# Deployer contract

`temuku-deployer` runs prebuilt container images on one server. It is optional and separate from the agent, which stays read only. Messages: `crates/proto/src/deploy.rs`. Browser types: `web/src/types.ts`.

## Rules that must hold

1. The hub never sends a Docker option or a Compose file. It sends typed fields, and the deployer checks each one again with `temuku_proto::deploy::check`. The commands it sends are what an admin wrote as the pre-deploy command, the start command or a scheduled job of an app, as a list of arguments that Docker runs without a shell (a shell only when the list itself is `sh`, `-c`, ...).
2. No shell and no docker command anywhere in the deployer. It calls the Docker API on its socket.
3. Which images may run is decided on the server: `TEMUKU_IMAGES` in `/etc/temuku/deployer.env`. The hub reads the list, it cannot change it. An empty list refuses everything. The list limits images, not code: env values and files come from the hub and can change what an image does, inside its container. That code runs on the network shared with Traefik, so whoever controls the hub can also reach every other container on that network, such as databases.
4. The running version is never touched before the new image is on the disk and its digest is known.
5. "Unknown" never means "remove". When Docker or Traefik cannot be asked, nothing is stopped or deleted.
6. Only containers, volumes, images and route files that the deployer made are ever changed. For a container, label and name must both fit, because an image can carry any label.
7. A deploy belongs to the deployer. Losing the hub in the middle does not change how it ends.
8. The result is stored before anything else happens with it. A failing message or cleanup never turns a good deploy into a failed one.
9. Env values, files, tokens and registry logins never reach a log, an error or a message. The end of the output of a failed pre-deploy command goes into its message, and that of a scheduled job into its run: whole lines only, with every env value and file hidden by the deployer and again by the hub. The one read of env values is `GET .../env` for an admin in the browser; it is noted in the activity, and tokens of MCP, OAuth and CI have no way to it.

## Server

`/etc/temuku/deployer.env`, mode 0600:

| Setting | Meaning |
|---|---|
| `TEMUKU_HUB`, `TEMUKU_TOKEN`, `TEMUKU_ALLOW_HTTP` | as for the agent, with a token of its own (`tmr_...`) |
| `TEMUKU_IMAGES` | comma list, `ghcr.io/acme/shop` or `ghcr.io/acme/*` |
| `TEMUKU_ROUTES` | the folder Traefik watches. Found by the installer |
| `TEMUKU_NETWORK` | the Docker network shared with Traefik |
| `TEMUKU_CERT_RESOLVER`, `TEMUKU_WILDCARD_RESOLVER` | resolvers of that Traefik. Without the second one wildcard domains are refused |
| `TEMUKU_ENTRYPOINTS` | `http,https` |
| `TEMUKU_PROXY` | `http://127.0.0.1:80,https://127.0.0.1:443`, where the switch is confirmed |
| `TEMUKU_CLEANUP` | `weekly` runs the Docker cleanup on Sundays at 03:00 UTC; empty or `off` by default. The installer keeps it |

State is in `/var/lib/temuku-deployer` (0700): `apps/NAME/state.json` with the current step and the last result, `apps/NAME/files/JOB/`. Registry logins are read from `/root/.docker/config.json`; `docker login` on the server is the only way to add one.

The installer uses the Traefik that is there (a Coolify proxy is recognised). Only when ports 80 and 443 are free and no Traefik runs, it starts its own.

## A deploy

One job per app at a time, under `flock`. At most two pulls at once per server. Every step has a deadline and is written to `state.json` before it starts.

1. **Pulling.** Ask the registry for the digest of the tag, and from here on use the digest only. Pull it, unless it is on the disk already: a rollback works without the registry and on a full disk. Refuse to pull when less than 1 GB or 5% of the disk is free, and stop the pull when less than 512 MB is left: an image can need much more room than its download. Docker with its containerd image store keeps the part it has for up to 8 hours, so that a next pull goes on from there. `docker image prune` removes that part at once. The deployer does not do that, because it would break a pull of somebody else. Same digest and same spec as the running version: done, nothing changes.
2. **Starting.** Container `temuku-NAME-JOB` on the shared network (JOB is the CUID2 of the deploy, like `k3xq9z0p1mmd2c8v7w6r5t4a`; a deployer before 1.1.0 got a number from the hub, and its containers and `state.json` keep that number as their job until the app is deployed again), alias `NAME`, labels `temuku.app`, `temuku.job`, `temuku.managed=true`, `traefik.enable=false`. With a `pre_deploy` command, it first runs once in `temuku-NAME-JOB-pre`: the new image, env, files, volumes and network, no alias on the network, restart `no`, label `temuku.job=JOB-pre`. The old version still serves meanwhile. It has `health_secs` to end; any other exit code than 0, or no end in time, fails the deploy with the end of its output, and the old version keeps serving. That container is removed on every path, after a crash by the undo of the job. With a volume or `single` (also when only the running version has it), the old container gets `restart=no` and is stopped first, but kept. It loses its name 0.3 s before that, so that no request arrives while it stops. Refused for a new app when somebody else on that network already uses the name.
3. **Checking.** From the deployer to the address of the container. With `health_path`: status 200 to 399, no redirects followed, `Host` is the first domain, every 500 ms with a 5 s timeout, two successes in a row, until `health_secs` (60). Without it: the image's own health check if it has one, else the port accepts connections and the container stays up for 5 s without a restart. A worker without a port: own health check, else up for 10 s.
4. **Switching.** Write the route file, confirm through Traefik on every entrypoint, every 100 ms for at most 15 s. Not confirmed: put the old file back, wait until no entrypoint uses the new one, fail. One switch at a time on a server, so that two apps cannot take one domain. Asking whether the domains lead here comes after that, so a slow one holds up no other app.
5. The result is stored and sent. Then **draining**: wait `drain_secs` (10), `restart=no`, SIGTERM, `stop_secs` (30), SIGKILL, remove. A new job for the app waits for this. The job is over by then, so the hub hears nothing about it.
6. **Cleanup.** Keep the images of the current and the 4 previous good deploys of this app, by digest, from our own record. Older ones are removed unless a container uses them. One that Docker does not remove is tried again after the next job, or by the Docker cleanup. Without a current version (the first deploy failed, or the app was removed) none is kept.

Any failure before step 4 removes the new container, and starts the old one again when it was stopped, also when Docker called it unhealthy. If Docker refuses that start, the new image is removed to make room and the start is tried again for a minute. The message says which version is active, or that the old one does not run. The end of its log stays in `apps/NAME/failed.log` on the server, because it can hold secrets.

After a crash or reboot the deployer reads `state.json` and the route file first. The container in the route file stays. An unfinished job before the switch is undone; after it, it is finished. Docker may still create the container of a job that was cut off, so the deployer waits 10 s for it, and every job removes containers of versions that failed. While Docker or Traefik does not answer, the deployer asks again and leaves both versions alone.

## Container

Built from a typed struct. Set by us, not by the hub: `no-new-privileges`, all capabilities dropped but CHOWN, DAC_OVERRIDE, FOWNER, KILL, NET_BIND_SERVICE, SETGID and SETUID, at most 2048 processes, json-file logs of 3 times 10 MB. Taken from the hub: image, env, port, memory, CPU, volumes, files, the start command (`Cmd`, else that of the image) and the restart policy: `always` is `unless-stopped` and the default, `on_failure` with 1 to 100 retries, `never`. A container that gave up stays stopped: the hub shows the app as stopped with its exit code, and the agent's app watch reports it missing. Every container that the deployer stops gets `restart=no` first; one that a failed deploy starts again gets its own policy back.

- Volumes are named `temuku-APP-NAME`, created with the local driver and no options. One of that name that we did not make is refused, because it could hide a host folder.
- Files are written by the deployer and mounted read only. No other host path can be mounted.
- Never sent: ports, privileged, devices, host namespaces, `VolumesFrom`, security options, runtimes, sysctls, entrypoints.
- `health_cmd`: Docker's own health check of the container, as arguments without a shell (`CMD` form): every second for up to `health_secs` while it starts, then every 30 s, 5 s each, unhealthy after 3 failures. The check of step 3 then waits for it, like for the health check of an image.
- `after_start`: a command that runs with `docker exec` in the new container once it is healthy, before the switch, at most `health_secs`. Any other exit code than 0 fails the deploy like a failed check, and the old version comes back. Its output stays in the container (it could hold a secret), the log of the container goes to `failed.log`. The hub uses both only for a database that Temuku runs, see [projects.md](projects.md).
- `pre_deploy`, `command`, `restart`, `cron`, `health_cmd` and `after_start` are left out of the spec when not used, because a deployer before 0.6.1 refuses fields it does not know. The hub refuses a deploy or rollback that uses them with 409 `deployer_outdated` while that server's deployer is older, and fails one that waited when an older deployer connects. `noindex` is left out when off in the same way, and needs a deployer of 1.0.1 or later. Commands: at most 50 arguments of at most 4096 bytes, no NUL, the program first.

## Scheduled jobs

`cron: [{name, schedule, command, limit_secs}]` in the deploy config, so a rollback brings back the jobs of that version. A change of the jobs alone replaces no container: the next deploy of the same version only gives them to the scheduler. At most 10 per app; `name` like an app name and unique in it; `command` as above and not empty; `limit_secs` 10 to 86400. Checked by the hub and again by the deployer.

- `schedule` is five cron fields in UTC: minute, hour, day of the month, month, day of the week (0 or 7 is Sunday). Numbers with `*`, lists, ranges and steps (`*/15`, `1-5`, `10-50/20`, `5/15` from 5 on); no names like `MON` and no `@daily`. As in classic cron, when both day fields are restricted (neither starts with `*`) a day counts that fits either of them, otherwise it has to fit both. A schedule that never comes within five years, like February 30, is refused. The page shows the next runs in the time of the browser.
- The deployer keeps the schedule, so it runs while the hub is away. One thread sleeps until the next minute that a job is due, and wakes when a job of the deployer ends, because the jobs may have changed. The minute is written to `apps/NAME/cron.json` before the run starts, so the same minute never runs twice, also after a restart or a reboot. Minutes that pass while the deployer is down are not caught up.
- A run is the container `temuku-NAME-JOB-cron-JOBNAME` with label `temuku.job=JOB-cron-JOBNAME`: the image of the version that serves, with the env, files, volumes, memory and CPU of its container as Docker has them, the security settings above, no name on the network, restart `no`. It is removed on every path. A deploy leaves it alone, the removal of the app ends it, and so does a start of the deployer, which counts the run as failed.
- One run of a job at a time. A run that is due, or asked for, while the last one still runs is skipped, and the skip is reported. Exit code 0 is `ok`, any other `failed`, and a run that is not over after `limit_secs` is ended and reported as `time_limit`.
- Each run is reported when it starts and when it ends, with the end of its output (400 bytes, hidden as above). The last end of each job is in `cron.json` and repeated in the next `hello`, so a run while the hub was away still counts. The hub keeps the newest 20 runs of each job and 200 of an app.
- The newest end of a job that failed or ran into its time limit opens one `cron` alert for the app, and the next one that works resolves it. A job that is taken out of the app and deployed resolves it too, and so does the removal of the app.

## Backups

A Postgres that Temuku runs is backed up every day at 03:00 UTC once the hub has backup settings ([contract.md](contract.md#rules)), unless an admin turns it off for that database. Every database goes: `postgres` and each database of a project that Postgres has. A database that Postgres has and Temuku did not make (besides the templates) is not backed up; the run names it with a note, which is no failure. The newest 14 days stay on GitHub, 1 to 90 per database. External databases and Redis are not backed up.

- Who does what (D46): the hub keeps the schedule and talks to api.github.com for metadata only: it finds or makes the release of the day, picks the file names, and deletes the releases past the kept days. The deployer dumps, encrypts and uploads to uploads.github.com, so no byte of a database passes through the hub. GitHub has no token for one upload, so the deployer gets the fine-grained token, or a one-hour installation token of the hub's GitHub App (`ghs_`, about 520 characters since 2026, deployer 0.7.4 or newer), of the repository for the job: inside the `backup` message over its TLS connection to the hub, kept in memory for that job, never on a disk, in a log, a message, an argument or the env of a container. The deployer sends it only to `uploads.github.com`, a host fixed in its code, over TLS that checks GitHub's certificate against the public roots of `webpki-roots`. Whoever holds the server can read the token during a backup and could then change or delete every backup in the repository: one repository per hub keeps that to its own backups.
- The release of a day is `backup/KEY8/PROJECT-SERVICE-ID/YYYY-MM-DD`, with one file `DATABASE.dump.age` for each database. The id of the app is part of the tag because the same project and service names can exist on two servers that back up into one repository. An app made before v1.1.0 keeps the number it had then, so its new backups sit beside its old ones; a newer app has its CUID2. KEY8, the first 8 characters of the hub's public key after `age1`, keeps two hubs on one repository apart, like a reinstalled hub whose old numbers started again at 1. Another backup on the same day ("Back up now") adds `DATABASE.HHMMSS.dump.age` with the UTC time of its start, so an earlier one of that day is never replaced; a file that a broken upload left unfinished is deleted first, because GitHub keeps its name.
- After a backup in which every database worked, the hub lists the tags below `backup/KEY8/PROJECT-SERVICE-ID/` and deletes each day that has at least as many newer days whose backup worked, as the hub noted them, as days are kept: each with its release and then its tag. The release of a day is made before the upload, so a day that failed has one too; counting only the days that worked means failing days never push out good ones, and the newest good day always stays. Only tags whose rest is a date are looked at; nothing else in the repository is ever touched. A backup that failed deletes nothing.
- The deployer runs `pg_dump --format=custom --no-password --lock-wait-timeout=300s --username=USER --dbname=DATABASE` with the Docker exec API in the running container, without a shell: as `postgres` in `postgres`, and in the database of a project only as its owner role, like psql above. Database names passed `check::backup`, so none is an option or a connection string. Its stdout streams through age (X25519, `crates/age`) for the public key of the hub into a file under `TEMUKU_STATE/backup/`, mode 0600, whose name is removed as soon as it is open: no plain byte touches the disk, and nothing stays after a success, a failure or a crash. A file left between making and unnaming it is removed at the start of the deployer and before the next backup. One database at a time, so the disk holds at most one encrypted dump.
- A file of 2 GB or more, the most GitHub takes, stops with that reason, and so does one that would leave less than 1 GB free on the disk of `TEMUKU_STATE`. The deployer takes that disk for the one of Docker's volumes, as it is on most servers: on a server where they differ, the disk of the database is not watched. A dump that says nothing for 10 minutes is ended. The deployer answers with the id that GitHub gave each file and the SHA-256 of what it uploaded, and the hub keeps both with the run.
- One backup per server at a time, in the hub and in the deployer. The lock of the app is held only to find its container, so a deploy of the database never waits for a backup; a deploy in the middle makes that backup fail.
- A backup that fails opens one `backup` alert for the database, with the reason, and the next one that works resolves it. So does a database without a backup that worked for 26 hours (counted from when backups were turned on). Turning backups off or removing the database resolves it quietly. A backup that could not start, like with an old or a missing deployer, counts as failed. A restart of the hub fails the backup it was waiting for. A restore that the hub did not see end, after a restart, the 6 hours or a lost connection, keeps its new database as left over and not ready, because the deployer may have finished it: an admin drops it under Other projects by its name. The hub keeps the newest 100 backups of each database.
- The page shows the backups of a database on its Backups tab, with "Back up now", "Restore" for each file, the restored databases and the last weekly test. An AI agent reads them with `get_backups` and the app, with the last test as `last_test`; it cannot restore, not even through a proposal.
- Restore (D44): an admin picks a file of a backup and it goes into a new database on the same Postgres, `DATABASE_restored_YYYYMMDD` (UTC, `_2` to `_99` for another one that day, from a restored copy too). Nothing that exists is overwritten. The hub keeps both age keys (D43) and sends the private one, opened from the vault, to the deployer for that one job inside the `restore` message, with the token. The deployer keeps them in memory only, never on a disk, in a log or an argument, and wipes them when the job ends.
- Only the file that was uploaded is restored. age gives secrecy, not authenticity: every deployer gets the public key, and the token may write to the whole repository, so whoever holds one server, or may push to the repository, could put another file for the same key in place of a backup, and a dump of `postgres` is restored by the superuser. So the hub sends the id that GitHub gave the file at the upload and the SHA-256 that the deployer saw then. The deployer asks `api.github.com/repos/REPOSITORY/releases/assets/ID` with `Accept: application/octet-stream` and the token. GitHub answers with a redirect to where the file is: the deployer follows exactly one, only over https to `objects.githubusercontent.com`, `release-assets.githubusercontent.com` or `github-releases.githubusercontent.com`, and without the token; anything else stops the restore. The encrypted file goes into a file without a name under `TEMUKU_STATE/backup/`, like a dump: refused before the download when its size would leave less than 1 GB free, and stopped like a dump. Its SHA-256 must be the one of the upload, or the restore stops before anything is made. Then the file streams through age into the stdin of `pg_restore` with the Docker exec API, one database at a time, so no plain byte touches the disk and memory stays flat; the free space is looked at every 64 MB on the way, and below 1 GB the restore stops and its database is dropped. A backup without the SHA-256 of its files is never restored (409 `no_checksum`), and its weekly test fails.
- Who restores as whom: the superuser only makes the empty database in `postgres`, `CREATE DATABASE ... OWNER ROLE TEMPLATE template0`, with every right of PUBLIC revoked, after it checked that the role is still the plain role that Temuku made (its mark, no superuser, no CREATEROLE or other right, member of nothing). The hub keeps the mark of each project role with the backup, hashed, and refuses a restore when the role of that name now has another mark (409 `role_gone`): a later project of the same name never gets an old project's data. Then `pg_restore --no-owner --no-privileges --single-transaction --exit-on-error` runs connected as that role, so nothing in the dump runs as superuser, every object belongs to the role, and a dump that fails leaves nothing: the hub drops the new database again. A file of `postgres` is restored by `postgres` into `postgres_restored_YYYYMMDD`. That copy runs code of the dump as superuser, which is safe only because `postgres` belongs to the shared project, whose admins already hold the superuser: the dump of `postgres` is trusted like the superuser password. No project can use that copy.
- "Use this database" (D44): a restored copy of a project's database lists "Use for PROJECT" with the copy's name typed again. The project keeps its role, passwords and mark; the hub gives the role CONNECT on the copy (and the read role SELECT there), the apps of the project wait to be applied with the new database name in `DATABASE_URL`, and the database it used before is left over. Dropping a left over database whose role owns another database drops only the database.
- Weekly test: each Sunday, once the backup of the day ended, the newest backup that worked goes, database by database, into a temporary database `temuku_restore_test`, owned like a restore. It passes when `pg_restore` ends without error; the number of tables (outside `pg_catalog` and `information_schema`) is kept with it. A database without a table passes with `tables: 0`, because an empty project database is not a broken backup. A database whose role was dropped, or whose name now belongs to another project, is left out with a note, which is no failure. The temporary database is dropped after each database, on every path, and the deployer drops one that a crash left at its start (it notes the app in `TEMUKU_STATE/backup/testing-APP` while one exists). A test that fails opens the `backup` alert of the database, and only a test that works resolves it again; a backup that works does not. Restores never open or resolve the alert.
- By hand: download `DATABASE.dump.age` from the release, decrypt it with the private key from the hub settings, `age -d -i key.txt -o DATABASE.dump DATABASE.dump.age`, then `pg_restore --list DATABASE.dump` shows what it holds and `pg_restore -d DATABASE DATABASE.dump` brings it back.

## Docker cleanup and the view of the server

What the deployer made and no longer needs: images in its own record past the ones kept for the current and the 4 previous versions (Docker refused them, or the app was removed), and containers of versions that failed. It never asks Docker for "unused" images, so images and containers of Coolify or other tools are never part of it, and it never removes a volume. Only a removal with `data`, which the hub asks for a database that Temuku runs, deletes the volumes of that app: those named `temuku-APP-*` with our two labels, the local driver and no options, as when they were made.

- Removed per app under its lock, after a job of the app that runs, exactly as step 6 and the sweep after a job do: images by `repo@digest`, so Docker refuses one that a container uses, also a stopped one of somebody else; an image that any app keeps or deploys is left; containers only when label and name fit. An app in the middle of a deploy is skipped.
- The count leaves out images that any container uses and digests that any app keeps; the size is that of the images as Docker lists them, so layers shared with other images stay ("up to"). Two lists of Docker, asked only when the page asks.
- Started from the page, which waits up to 60 s for the answer and then says that it goes on, or weekly with `TEMUKU_CLEANUP=weekly` by the thread of the scheduled jobs. One cleanup at a time.
- A cleanup from the page, after the page listed what goes and the admin confirmed, also takes what others left, never weekly:
  - images without a name (no tag, or only `<none>:<none>`) that no container uses and whose digest no app of ours ever recorded, one by one by id and without force, as `docker image prune` finds them; a named image of another tool, for example a rollback image of Coolify, is never part of it;
  - build cache that is not in use and unused for 7 days, as `docker builder prune --filter until=168h`. The count comes from `GET /system/df?type=build-cache`; a Docker without it counts 0.

The same answer carries what the page shows of the server, read only: the allowed images (from `hello`), `TEMUKU_ENTRYPOINTS`, `TEMUKU_CERT_RESOLVER`, `TEMUKU_WILDCARD_RESOLVER`, the weekly cleanup, and for each registry that the apps of the server use whether `/root/.docker/config.json` has a login for it: `present`, `missing`, `helper` (kept by a credential helper, which is not supported) or `invalid`. Never a user name or a secret: the message type has no field for them. The page warns on an app whose image the list refuses or whose registry has no login ("fine for public images"), and shows the commands to run over SSH: `sudo docker login REGISTRY`, a line that sets `TEMUKU_IMAGES` or `TEMUKU_CLEANUP` in `/etc/temuku/deployer.env` and restarts the deployer. Values with other characters than letters, digits and `.:/_*,-` get no command. Nothing here lets the hub change the list of images or read a login.

## Route file

`TEMUKU_ROUTES/temuku-NAME.yml`, one per app, one server URL with the container name, never an address. An app that stops first has the fixed name `temuku-NAME-live`, which goes to the new container after its check: Traefik keeps asking for the name a request started with, so a name per version would lose every request it holds. JSON is valid YAML, so it is written with `serde_json`; every value passed `check`, none can hold `{{`.

- Written and synced in a temporary file beside the watched folder, then renamed. Beside it, because any event in the watched folder starts a reload.
- A permanent `temuku.yml` makes sure that the configuration never becomes empty: Traefik ignores that, and the last route would stay. It is written at the start when it is missing. If that fails, the deployer does not start, because no route could be written later.
- Proof: a router for the domain and `/.well-known/temuku/JOB` with the service `noop@internal` answers 418 only when the new file is live. A closed path gives the same answer for every job, so 418 counts only when job 0, which never exists, gets another one. For that reason an app with a domain cannot close `/.well-known`, `/.well-known/temuku` or a path below it: such a deploy or rollback is refused with that reason. Stop, start, restart and remove still work. An app that answers 418 to everything cannot be deployed with a domain.
- Retry of failed connections, 3 attempts. For apps that stop first 30 attempts over about 20 seconds, which turns the gap into waiting, and no connection to the container is reused, because Traefik does not retry on those. A longer gap still loses requests.
- Compressed (gzip, Brotli or zstd, as the browser asks), except `text/event-stream`: server-sent events must reach the browser at once. An answer the app compressed itself stays as it is.
- `noindex` (off by default) adds `X-Robots-Tag: noindex, nofollow, noarchive` to every answer of the app. A hand-written file router cannot do it, because a domain that a Temuku app serves cannot be served by another file.
- http redirects to https. The certificate resolver is set only when the proof of the domain was once seen through its public name (which also works behind a proxy like Cloudflare), so that a missing DNS record does not use up the limit of Let's Encrypt.
- A domain that another container or file already serves is refused, with its name. This reads `Host` rules with backticks or double quotes. A pattern of somebody else (`HostRegexp`) is not understood.
- Closed paths answer 418, in any case of letters. Traefik passes `%2F` on while many apps read it as a slash, so a path with `%2F`, `%5C` or `;` is refused as soon as it also holds the last part of a closed path. Closed paths are a second lock: an app must still check who may use its internal pages.
- On a wildcard domain they rank just above the wildcard's own route, so they close nothing on an exact name of another app.
- A broken file of somebody else blocks every change in Traefik. Traefik does not say which one, so when a switch is not confirmed the message names the files of others that changed last.

## Connection

`GET /api/deployer/live`, a WebSocket with `Authorization: Bearer tmr_...`, opened by the deployer over TLS. Refused with an `Origin` header. One per server: a new one ends the old one, and so does a new token. If the old one still answers a ping, two programs use the token: that goes into the history and out as a message, at most once an hour. Pings every 20 s, silence of 60 s ends it, retry from 2 s to 60 s with spread.

- First message `hello`. Another protocol number: the hub answers by closing, and shows that the deployer needs an update.
- `run` with a job id that is finished returns the stored result. One that runs goes on. A job id is a string of 1 to 32 of a-z and 0-9 (a CUID2 from a hub since 1.1.0); a number from an older hub is still taken, and the deployer always sends it back as a string. A hub since 1.1.0 refuses deploys to a deployer before 1.1.0, which would refuse a string.
- `run_cron` asks for a run of a scheduled job now; the deployer answers with `cron` messages like for every run. A deployer only sends `cron` when it has jobs, which only a hub that knows them gives it.
- `docker` with `{ask, registries, clean}` is answered with `docker` and the same `ask`, on a thread of the deployer, at most 4 at once. An older hub never asks, so it never gets the answer, which it could not read. The hub keeps at most 4 questions open per deployer and drops an answer that nobody waits for.
- `tenant` with `{ask, app, tenant: {name, password, read_password?, mark, drop?}}` is answered with `tenant` and the same `ask`, and `error` when it did not work, on a thread like `docker` and counted with it. It runs `psql -X -q -v ON_ERROR_STOP=1 -U postgres -d postgres -f -` with the Docker exec API in the running container of the current version of `app`, under the lock of the app, so after a deploy of it that runs. The SQL comes on stdin and is made by the deployer from the name, which `check::tenant` allows only as an app name that Postgres does not keep for itself; the passwords (hex only) go into the env of the exec, which psql reads with `\getenv`; `mark` (hex only) goes into the comment of the roles. In the database of the project psql works only as its owner (`\connect NAME NAME`, which the image trusts on its socket), never as the superuser. Its output stays in the container, the answer says only the exit code. What the SQL does is in [projects.md](projects.md). A deployer before 0.6.1 does not know the message; the hub never sends it there. A dump of a restored copy has `owner`, the role it is dumped as.
- `restore` with `{ask, app, restore: {repository, asset, token, identity, owner, mark?, database?, sha256}}` is answered with `restore`, the same `ask` and `tables`, or `error`. `asset` is the id of the file on GitHub, `sha256` the hex SHA-256 of the encrypted file as it was uploaded, `identity` the private age key, `owner` the role (`postgres` for that database, then without `mark`). With `database`, a restored name, it restores there; without, it is the weekly test into `temuku_restore_test`. See [Backups](#backups). Not before 0.6.1.
- `backup` with `{ask, app, backup: {recipient, repository, release, token, dumps: [{database, asset}]}}` is answered with `backup`, the same `ask`, `dumps: [{database, bytes, error?, asset_id?, sha256?}]` (the id that GitHub gave the file and the hex SHA-256 of what was uploaded) and `others?`, the other databases that Postgres has besides the templates, or `error` when none could start, on a thread like `docker` and counted with it. See [Backups](#backups). A deployer before 0.6.1 does not know the message; the hub never sends it there.
- `apps` and `hello` carry for each app the address of its running container on the shared network (`address`, left out when there is none). The hub keeps only a valid IP address.
- `remove` with `data: true` also deletes the volumes. A deployer before 0.6.1 refuses the field, so the removal fails and nothing is deleted.
- Logs: at most 4 streams, 500 lines back, 64 KB a second, the rest is dropped and counted. They never hold up a job. A stream shows the newest container of the app by the time Docker made it (a deploy before its pre-deploy and scheduled runs), also one that is not healthy yet, and ends with it.

## Hub

Deploys: `queued`, `running`, `succeeded`, `failed`, `superseded`. A finished one never changes its status. One runs, one waits, a newer one replaces the waiting one. An order of an agent never replaces one of a person. CI does, except a stop and a rollback: until that is done, a deploy of CI gets 409 `stop_waiting` or `rollback_waiting` and its workflow fails. A stop of a person takes the place of a deploy that CI or an agent asked for, so neither can keep an app from being stopped. Otherwise a stop, start or restart is refused with `deploy_waiting` while a deploy or a rollback waits, except when an agent asked for that one and a person asks now. Who asks for the same deploy that already waits joins it, and it then belongs to the highest who asked: a person, then CI, then an agent. Waiting longer than 15 minutes for a deployer, or running longer than 30, ends in `failed`. The hub starts with what the database says and asks the deployer; a restart of the hub fails nothing.

Env values and files are encrypted with ChaCha20-Poly1305 (`ring`), bound to their row, with the key in `temuku.key` beside the database (or `TEMUKU_KEY_FILE`). The key is made once, when the first value is stored. If values exist and the key does not, the hub says so and never makes a new one. A backup needs both files. Each deploy stores its own encrypted spec, so a rollback brings back env, domains and settings too. The last 20 are kept.

| Method and path | Body | Result |
|---|---|---|
| `POST /api/servers/{id}/deployer` (admin) | | `{install_command}`, a new token, the old one stops |
| `DELETE /api/servers/{id}/deployer` (admin) | | 204; 409 `has_apps` |
| `GET /api/servers/{id}/deploy` | | `DeployOverview` |
| `GET /api/servers/{id}/deploy/activity?before=` (admin) | | `Activity[]`, who changed what |
| `POST /api/servers/{id}/deploy/apps` (admin) | `NewApp` | `DeployApp`; 409 `name_taken`, `domain_taken` |
| `GET /api/deploy/apps/{id}` | | `DeployApp`; `config` is null for a viewer |
| `PATCH /api/deploy/apps/{id}` (admin) | `Partial<AppConfig>` without env and files | `DeployApp`, used from the next deploy |
| `PUT /api/deploy/apps/{id}/env` (admin) | `{set: {KEY: value}, remove: [KEY]}` | `DeployApp`, names only |
| `GET /api/deploy/apps/{id}/env` (admin, browser) | | `{env: {KEY: value}}`. Noted as "values of the variables shown" |
| `PUT /api/deploy/apps/{id}/files` (admin) | `{set: [{path, content}], remove: [path]}` | `DeployApp` |
| `DELETE /api/deploy/apps/{id}` (admin) | `{name, data?}`, the name typed again | 204 once the deployer removed it. Volumes stay, unless `data: true` for a database that Temuku runs (400 for an app) |
| `GET /api/deploy/apps/{id}/deploys?before=` | | `Deploy[]`, newest first |
| `POST /api/deploy/apps/{id}/deploys` (admin) | `{tag}` or `{rollback_to: id}` | 202 `Deploy`. A rollback that works makes the saved config that of its version: image, tag, settings, env and files. One that fails leaves it as it was |
| `POST /api/deploy/apps/{id}/action` (admin) | `{action: "restart" \| "stop" \| "start"}` | 202 `Deploy` with that kind |
| `POST /api/deploy/apps/{id}/token` (admin) | `{days}`, 1 to 365 | `{token, expires_at}`, shown once, the old one stops |
| `DELETE /api/deploy/apps/{id}/token` (admin) | | 204 |
| `GET /api/deploy/apps/{id}/logs` (admin) | | SSE: `log` with `string[]`, `end` with a reason |
| `GET /api/deploy/apps/{id}/cron` (admin) | | `CronRuns[]`, one for each saved job |
| `POST /api/deploy/apps/{id}/cron/{name}/run` (admin) | | 202, the deployer runs it in the version that serves; 409 `cron_running` while a run of the job goes on, `deployer_offline`. Noted in the history |
| `GET /api/deploy/apps/{id}/backups` (admin) | | `Backups` of a Postgres that Temuku runs; 404 for another app |
| `PATCH /api/deploy/apps/{id}/backups` (admin) | `{on?, keep?}`, keep 1 to 90 | `Backups`; 400 `invalid_keep`. Noted in the history |
| `POST /api/deploy/apps/{id}/backups` (admin) | | 202, the backup runs now; 409 `backups_not_set`, `not_deployed`, `backup_running` while one runs on the server, `deployer_outdated` before 0.6.1, `deployer_offline`. Noted in the history |
| `POST /api/deploy/apps/{id}/backups/restore` (admin) | `{run, database}` | 202, the file of that database from that backup is restored into the name in `targets`; 404 `not_found` for another run or database, or one that failed; 409 like above, `role_gone` when the role of that database was dropped or its name now belongs to another project, and `no_checksum` for a backup without the SHA-256 of its files. Noted in the history |
| `GET /api/servers/{id}/deploy/docker` (admin) | | `DeployerDocker`, asked from the deployer; 409 `deployer_outdated` before 0.6.1, `deployer_offline`, `deployer_busy`; 504 `deployer_slow` after 15 s |
| `POST /api/servers/{id}/deploy/cleanup` (admin) | | `DeployerDocker` after the cleanup; errors as above, 504 after 60 s while it goes on. Noted in the history |
| `POST /api/ci/deploy` (`Bearer tmd_...`) | `{tag}` | 202 `CiDeploy`; 429 `too_many_deploys` after 10 new ones in a minute; 409 `stop_waiting` or `rollback_waiting` while a stop or a rollback of a person waits. The same tag while it waits or runs returns that deploy |
| `GET /api/ci/deploy/{id}?wait=50` (`Bearer tmd_...`) | | `CiDeploy`, as soon as it is finished or after `wait` seconds |
| `GET /install-deployer.sh`, `GET /download/temuku-deployer-linux-{amd64,arm64}[.sha256]` | | as for the agent |

The event stream gets `deploy` with `{server_id, app: DeployApp}` (`config` null) on every change, only for those who see the server.

The history keeps the last 500 entries of each person and app, so nobody can push out what another one did.

A deploy token belongs to one app, can only deploy it and read its own deploys, is stored as a hash, expires, and shows when it was last used. Telegram and the webhook get one message per finished deploy and per change of env, files, domains, token or deployer, with the user or `GitHub Actions` (event `deploy`). Never a value.

```ts
type DeployOverview = { deployer: { connected: boolean; version: string | null; outdated: boolean; last_seen: number | null; images: string[] } | null
  apps: DeployApp[] }
type DeployApp = { id: string; server_id: string; name: string; image: string; domains: string[]
  status: 'new' | 'running' | 'failing' | 'stopped' | 'unknown'
  exit_code: number | null // how its container ended, while it is stopped
  runtime: string | null   // bun, deno, node, python, go, rust, java, php, ruby or dotnet: read from the config of the serving image
                           // (its command first, then variables such as NODE_VERSION), for the logo; null for a lone binary or an older deployer
  current: Deploy | null   // the good deploy that serves now
  latest: Deploy | null    // may be waiting, running or failed
  config: AppConfig | null }
type AppConfig = { port: number | null; domains: string[]; blocked_paths: string[]; health_path: string | null; health_secs: number
  noindex: boolean         // hidden from search engines: X-Robots-Tag on every answer
  single: boolean; drain_secs: number; stop_secs: number; memory_mb: number | null; milli_cpus: number | null
  volumes: { name: string; path: string }[]; env_keys: string[]; file_paths: string[]
  pre_deploy: string[]; command: string[]   // arguments, no shell. Empty: none, and the command of the image
  restart: { policy: 'always' } | { policy: 'never' } | { policy: 'on_failure'; retries: number } // retries only with on_failure
  cron: { name: string; schedule: string; command: string[]; limit_secs: number }[] // schedule in UTC
  pending: boolean         // changed since the current deploy
  token: { expires_at: number; last_used: number | null } | null }
type NewApp = { name: string; image: string } & Partial<Omit<AppConfig, 'env_keys' | 'file_paths' | 'pending' | 'token'>>
type Deploy = { id: string; kind: 'deploy' | 'rollback' | 'restart' | 'stop' | 'start' | 'remove'; tag: string; digest: string | null
  status: 'queued' | 'running' | 'succeeded' | 'failed' | 'superseded'; step: 'pulling' | 'starting' | 'checking' | 'switching' | null
  message: string; warnings: string[]; by: string; created_at: number; started_at: number | null; finished_at: number | null
  can_roll_back: boolean }
type Activity = { id: string; at: number; by: string; app: string | null; what: string }
type CiDeploy = { id: string; status: Deploy['status']; finished: boolean; message: string }
type DeployerDocker = { logins: { registry: string; login: 'present' | 'missing' | 'helper' | 'invalid' }[]
  unused: { images: number; containers: number; bytes: number; untagged: number; untagged_bytes: number; build_cache_bytes: number } | null // null: Docker or the state of an app could not be read
  entrypoints: string[]; cert_resolver: string; wildcard_resolver: string; weekly_cleanup: boolean }
type CronRuns = { name: string; next: number[]   // the next 3 runs, unix seconds
  runs: { started: number; secs: number; outcome: 'running' | 'ok' | 'failed' | 'time_limit' | 'skipped'; exit_code: number | null; log: string }[] } // newest first
type Backups = { available: boolean // the hub has backup settings
  repository: string | null; on: boolean; keep: number; next: number | null // unix seconds of the next daily one, while on
  runs: { id: string; started: number; ended: number | null; outcome: 'running' | 'ok' | 'failed'; message: string // why it failed, or that old days could not be deleted
    tag: string; by: string | null // null: the daily one
    kind: 'backup' | 'test' | 'restore'
    databases: { database: string; asset?: string; bytes: number; error?: string; owner?: string; tables?: number; restored?: string
      asset_id?: number; sha256?: string; mark?: string // of a file that was uploaded; mark: the hashed mark of its owner role
      note?: string }[] }[] // newest 30 first; bytes encrypted; note: why it was left out, which is no failure
  test: Run | null // the newest weekly test
  restored: { id: string; database: string; project: string | null }[] // copies no project uses; project: the one that can use it
  targets: Record<string, string> } // the name a restore of each database gets now
```
