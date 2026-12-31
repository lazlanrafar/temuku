# Temuku

A lightweight monitor and deployer for Linux servers. It tracks CPU, RAM, and SSD usage across your VPSs, shows what consumes the rest, and deploys container apps with HTTPS domains, managed databases, and encrypted backups. It ships as three Rust binaries (2 to 7 MB each) and a small web app.

The name comes from Bali, where a *temuku* divides irrigation water across rice fields.

![All servers with their use over 24 hours](docs/images/servers.jpg)

### Monitoring

- One hub and one lightweight agent per server, installed with a single command.
- Usage breakdown by project, app, container, systemd service, and process, including externally managed containers.
- Disk breakdown across Docker images, volumes, build cache, logs, and folders, plus weekly growth and a disk-full forecast.
- Live 1-second updates while you watch, 10-second polling in the background, and 30 days of history.
- Alerts to Telegram, Discord, Slack, or any webhook when a threshold trips, a server goes offline, or an app stops.

### Deployment (optional)

- Visual project canvas for container apps, managed Postgres and Redis, and variable references between services.
- Automatic HTTPS through Traefik (reusing an existing Traefik instance if present), health-checked cutovers, and instant rollbacks from local images.
- GitHub Actions deploys with per-image tokens, scheduled cron jobs, and encrypted environment variables and config files.
- Backups of managed Postgres and Redis, app volumes and the hub's own data every 6 hours (or 1, 12 or 24), encrypted with age to a private GitHub repository, with an optional second copy in a [locked S3 bucket](docs/guides/backup-bucket.md). Databases and volumes get a weekly restore test.
- On-demand Docker cleanup that previews what will be removed and how much space it frees.

### Access and AI agents

- Read-only viewer accounts scoped to specific servers or groups.
- Passkey login or password with TOTP two-step verification.
- MCP integration so Claude and other AI agents can inspect servers, read redacted logs, deploy tags, or submit proposals for admin approval.

![Projects with the services they run](docs/images/projects.jpg)

### Footprint

On arm64 with 10 containers, the agent uses about 2 MB of RAM and 0.1% of one core (0.6% during live viewing). A hub monitoring 50 servers uses 13 MB of RAM and 4% of one core with five open sessions. The deployer idles at 1.7 MB of RAM. In local end-to-end tests at 50 requests/second, 10 consecutive deploys averaged 0.9 s from pull to switch with zero dropped requests.

![A project on its canvas: an app and the shared Postgres and Redis it uses](docs/images/canvas.jpg)

## Install the hub

The hub requires an HTTPS URL and a reverse proxy that supports WebSockets (Traefik and Caddy both do by default). Pick one installation method:

### Docker container

Run the hub image on any Docker host or container platform:

| Setting | Value |
|---|---|
| Image | `ghcr.io/lazlanrafar/temuku:latest` |
| Port | `8090` |
| Volume | `/data` |
| Domain | Your HTTPS domain |
| Environment | `TEMUKU_PUBLIC_URL=https://temuku.example.com` |

### Docker Compose

Using [docker-compose.yml](docker-compose.yml):

```sh
TEMUKU_PUBLIC_URL=https://temuku.example.com docker compose up -d
```

### Ubuntu or Debian (without Docker)

```sh
curl -fsSL https://github.com/lazlanrafar/temuku/releases/latest/download/install-hub.sh | sudo sh -s -- --url https://temuku.example.com
```

### Reverse proxy and first login

Both Docker Compose and native installs listen on `127.0.0.1:8090`. Put an HTTPS proxy in front and do not expose port `8090` directly: the hub speaks no TLS itself. A minimal Caddy config:

```
temuku.example.com {
	encode zstd gzip
	reverse_proxy 127.0.0.1:8090
}
```

With an `https://` address the hub expects the proxy and takes the address of a visitor from its `X-Forwarded-For`. Set `TEMUKU_BEHIND_PROXY=1` if you use a proxy with an `http://` address, or `0` if the hub has no proxy. Without a proxy anybody could write that header.

Open your URL and create the first admin account using the setup code. Until a user exists, the hub prints the code on startup and stores it in `setup-code` inside its data directory:

- Docker: `docker logs CONTAINER`
- Native install: `journalctl -u temuku-hub` or `sudo cat /var/lib/temuku/setup-code`

Once signed in, enable two-step login under **Account**.

## Add a server

Open the server menu, click **Add server**, and run the generated command on your server. The agent initiates an outbound connection to the hub, so you do not need to open any inbound ports.

Supports Ubuntu and Debian on `amd64` and `arm64`. Docker is optional.

## Deploy apps

1. Open the server page, go to **Deploy**, and run the deployer install command with `--images` to allowlist images (for example, `--images 'ghcr.io/acme/*'`). This list lives on the server in `TEMUKU_IMAGES`; the hub can read it but cannot modify it.
2. Under **Projects**, create a project on that server and add container apps or managed Postgres and Redis. Shared projects can lend databases to other projects on the same server.
3. Configure domains, ports, health checks, and database variable references. Edits stay pending until you apply them, and every deploy snapshots its config for rollback.
4. For CI, generate a deploy token scoped to one image and call the hub from GitHub Actions after pushing a tag.

The deployer talks directly to the Docker socket API without shelling out, and only modifies resources it created. See [docs/architecture/deployer.md](docs/architecture/deployer.md) and [docs/features/projects.md](docs/features/projects.md) for details.

## Users

- Admins have full read and write access across the hub.
- Viewers have read-only access to the individual servers or groups (**Groups**) you assign them.

To add someone, open **Users**, click **Invite**, and send them the link yourself (Temuku does not send email). Invite links work once and expire after 7 days. You can also generate password reset links from the same page.

Alert notifications go to the hub's configured Telegram chat or webhook. Viewers see alerts for their assigned servers inside the web app.

## AI agents

Claude Code, Codex, and other MCP clients can inspect servers and deploy apps. Open **AI agents**, click **New connection**, and run the setup command it generates.

For Claude on web or mobile, add `https://temuku.example.com/mcp` as a connector and approve the OAuth consent page. This requires `TEMUKU_PUBLIC_URL` to use HTTPS.

Connections start as read-only on your chosen servers. Admins can also grant:

- `logs`: read container logs with env values and files redacted.
- `deploy`: deploy a tag, roll back, or restart existing apps.
- `propose`: submit config changes that do nothing until an admin approves them.

Agents never see raw environment values or file contents, and you can revoke any connection immediately.

Log redaction catches most secrets, though [some formats cannot be matched](docs/features/mcp.md#values-in-logs). Because application logs can contain prompt injection text, Temuku wraps untrusted output in random delimiters, and you should only grant `deploy` to agents whose actions you review.

## Alerts

Temuku sends one notification when an alert opens and another when it resolves. Default thresholds are 90% CPU for 10 minutes, 90% RAM for 2 minutes, 85% SSD, and 2 minutes offline. You can override these per server under **Server settings**. Temuku also alerts when the SSD is projected to fill within 7 days.

### App downtime

Labeled project apps are watched automatically after running for 30 minutes. An alert fires if a watched app disappears for 5 minutes, avoiding noise during normal deploys. Toggle watching per app, container, or service under **Apps and processes**.

Apps that Temuku deploys are also checked every 30 seconds while they run. An alert opens when one fails its health check or keeps restarting for 2 minutes. Temuku only tells you; it does not restart or roll back.

### Maintenance

Mute a single server or all servers during maintenance. Alerts are still logged; any alert still open when the mute expires is sent then.

### Webhooks (Discord, Slack, and custom)

Paste a webhook URL under **Hub settings**. Discord and Slack URLs are formatted automatically; other URLs receive JSON ([format](docs/architecture/contract.md#rules)).

### Telegram

1. Message `@BotFather` with `/newbot` and copy the bot token.
2. Send any message to your new bot.
3. Open `https://api.telegram.org/bot<TOKEN>/getUpdates` and copy `chat.id`.
4. Save both under **Hub settings** and send a test message.

### Dead-man's switch

If the hub's own host goes down, it cannot send alerts. Add a check at a service like Healthchecks.io and enter its ping URL under **Hub settings**. Enter the final address: the hub does not follow redirects.

## Update and remove

| Component | Update | Remove |
|---|---|---|
| Hub (Docker) | Pull the new image and recreate the container | Remove the container and volume |
| Hub (native) | Re-run `install-hub.sh` with no flags | Run with `--uninstall` (data remains in `/var/lib/temuku`) |
| Agent | Re-run `install.sh` from the hub with no flags | Run with `--uninstall`, then delete the server in the hub |

### Upgrade notes

- `1.5` encrypts the secrets of two-step login with `temuku.key`. Without that file, two-step login no longer works (a passkey or `reset-password` still does).
- `1.5` backs up apps with volumes and Redis by itself, every 6 hours from 03:00 UTC, once a backup repository is connected and the deployer is updated. An app with volumes stands still while they are read, usually for less than a second and never longer than 2 minutes. Turn its backups off first if it cannot stand that.
- `1.5` cannot be undone by starting an older image. To go back, restore the copy of `temuku.db` and `temuku.key` that you made before the update.
- `1.5` no longer follows redirects of the ping URL. If yours answers with one (for example from `http` to `https`), save the address it leads to.
- `1.5` takes the address of a visitor from `X-Forwarded-For` only behind a proxy. If your proxy serves the hub at an `http://` address, set `TEMUKU_BEHIND_PROXY=1`.
- Upgrading from `0.7` or older to `1.0` over HTTPS renames the session cookie, so everyone signs in again once.
- Upgrading from `0.3` or older renames the initial account to `admin` (same password). You can rename it under **Account**.
- Always update the hub before updating agents. The hub flags outdated agents, and you can update them with:

```sh
curl -fsSL https://temuku.example.com/install.sh | sudo sh
```

### Backing up hub data

Once you connect a repository under **Hub settings > Backups**, the hub backs up its own data every 6 hours from 03:00 UTC, and to the [bucket of the second copy](docs/guides/backup-bucket.md) when you set one. It uploads `temuku.db` and `temuku.key`, both encrypted, and keeps the newest 14 days that worked. Details are in [docs/architecture/deployer.md](docs/architecture/deployer.md#hub-data).

**Download the private key on the same page now and keep it offline.** Only that key opens the backups. The hub's own copy is lost together with the hub, and Temuku cannot recover it.

The newest copy can be 6 hours old. Also stop the hub and back up your data volume or `/var/lib/temuku` before upgrading, since older hub versions cannot read newer database schemas.

Include `temuku.key` alongside the database. Environment variables, files, tokens of the hub settings, and two-step login secrets are encrypted with this key; without it they cannot be recovered, and the hub will never regenerate it. Anyone with both files can decrypt all secrets, so store backups securely. To store the key separately (for example, on another volume), set `TEMUKU_KEY_FILE`.

### Change the key of the stored values

Do this when somebody may have seen `temuku.key`. It works while the hub runs and takes a few seconds. Something you save at that very moment can fail once; save it again:

```sh
docker exec CONTAINER /temuku-hub rotate-key
sudo runuser -u temuku -- env TEMUKU_DATA_DIR=/var/lib/temuku temuku-hub rotate-key
```

If you set `TEMUKU_KEY_FILE` on a native install, add it to that command too.

- Every stored value is encrypted again with a new key, in one step. If it is cut off at any point, the hub starts and reads everything; run it again.
- The old key is overwritten and not kept. Backups of the hub from before still need the old key, and each of them holds its own: always restore `temuku.db` and `temuku.key` of the same backup. The next daily backup has the new key. If you copy the data folder yourself, make a new copy now.
- The new key protects what the hub stores from now on. Whoever had the old key and a copy of the database knows the values in it, so change those too: tokens, passwords, and environment variables.
- The hub must be able to replace the file. A key on a read-only or single-file mount is refused and nothing changes.

### Restore the hub on a new server

You need [age](https://github.com/FiloSottile/age), access to the backup repository, and the private key you downloaded (`temuku-backup-key.txt`).

1. In the backup repository, or in the [bucket](docs/guides/backup-bucket.md#restore-from-the-bucket-by-hand), open the newest `backup/KEY8/hub/YYYY-MM-DD` release that has both files. Download `temuku.db.age` and `temuku.key.age`. If names contain a time (`temuku.HHMMSS.db.age`), take two files with the same time.
2. Decrypt both:

   ```sh
   age -d -i temuku-backup-key.txt -o temuku.db temuku.db.age
   age -d -i temuku-backup-key.txt -o temuku.key temuku.key.age
   ```

3. Make sure the old hub is stopped and stays stopped. Never run the old and the restored hub at the same time.
4. [Install the hub](#install-the-hub) with the same version or a newer one and the same `TEMUKU_PUBLIC_URL`, but do not let it run yet. Its data folder must hold no other `temuku.db`, `temuku.db-wal`, or `temuku.db-shm`. Put both files there with mode `0600`, owned by the user the hub runs as.

   Docker (user `65532`): create the container without starting it (`docker compose create` or `docker create`), then run:

   ```sh
   docker run --rm --volumes-from CONTAINER -v "$PWD:/from:ro" alpine \
     install -m 600 -o 65532 -g 65532 /from/temuku.db /from/temuku.key /data/
   ```

   Native (user `temuku`): the installer starts an empty hub, so stop it and remove its database first. Run this only on the new server:

   ```sh
   sudo systemctl stop temuku-hub
   sudo sh -c 'rm -f /var/lib/temuku/temuku.*'
   sudo install -m 600 -o temuku -g temuku temuku.db temuku.key /var/lib/temuku/
   ```

   If you set `TEMUKU_KEY_FILE`, put the key at that path instead.
5. Point DNS and your HTTPS proxy to the new server, then start the hub (`docker compose up -d`, `docker start CONTAINER`, or `sudo systemctl start temuku-hub`). Agents and deployers reconnect with the tokens they have.
6. Sign in, check your servers and projects, then delete the decrypted `temuku.db` and `temuku.key` from the folder you worked in.

This restores the hub only. For app databases, see [Restore and weekly tests](docs/architecture/deployer.md#restore-and-weekly-tests).

## Forgot the password

Ask another admin for a reset link. If you are the only admin, run `reset-password` on the hub host to set a new password, disable two-step login, and end active sessions (append your username if multiple admins exist):

```sh
docker exec -i CONTAINER /temuku-hub reset-password
sudo runuser -u temuku -- env TEMUKU_DATA_DIR=/var/lib/temuku temuku-hub reset-password
```

### Somebody has your password

If you get a message that somebody enters wrong codes of your two-step login, that person already has your password. The codes still stop them, and after 5 wrong ones in 15 minutes the hub takes none from any browser it does not know. Change your password at once. You get in with one of these:

- A browser you logged in with before, with password and code as usual. Wrong codes of others do not count for it. In a session that is still open you can change the password right away under **Account**.
- A passkey. Add one now under **Account**, so that you have it then.
- A reset link of another admin, or `reset-password` on the hub host (above). Both also turn two-step login off, so turn it on again.

With the new password the wrong codes of before no longer count.

## Security

- **Monitoring-only servers**: Without the deployer installed, the hub cannot run anything on a server. Agents open an outbound WebSocket for live metrics and only accept `"fast"` or `"normal"`, disconnecting on anything else. The install script trusts the hub it downloads from.
- **Deployer trust boundary**: Anyone who controls the hub or an admin account can run containers on deployer-enabled servers. `TEMUKU_IMAGES` restricts which images can start, while env values and files come from the hub. Containers do not get host access, though they share the Traefik Docker network. Protect the hub like production infrastructure and enable two-step login for every admin.
- **CI tokens**: Scoped to one image, able to deploy any tag of that image (including older tags), rate-limited to 10 deploys per minute.
- **Agent privileges**: Runs as root to read Docker stats and folder sizes. Its systemd unit blocks direct filesystem writes, though Docker socket access still implies root; the agent only sends read requests.
- **Tokens and credentials**: Each server has a rotatable token. Processes are reported by name only, never with arguments. Passwords use argon2id; session, invite, and agent tokens are stored as SHA-256 hashes.
- **Backups**: The hub uploads its database and key file only encrypted. Whoever has the downloaded private key and access to the repository can open every stored secret, so keep that key offline.
- **Cookies and transport**: Over HTTPS, login cookies use the `__Host-` prefix (blocking sibling subdomain injection) and the hub sends HSTS.
- **Release provenance**: Installers verify SHA-256 checksums for download integrity. Since v1.3.4 releases are built on the maintainer's computer, without signed provenance. Releases up to v1.3.3 were built by GitHub Actions; verify those with `gh attestation verify FILE --repo lazlanrafar/temuku`.
- **Login rate limiting**: Failed logins are capped, with a separate count for browsers that signed in before, so brute-force attacks cannot lock you out. Those browsers, open sessions and passkeys also never wait behind strangers. From a new browser, restart the hub to reset counters. Wrong codes of the second step also count for the account, whatever the address, and [you are told](#somebody-has-your-password).
- **Audit log**: Admins can read who logged in (and from which address), and who changed users, groups, settings, servers, tokens, passkeys, two-step login, and AI connections. It never holds a value or the name typed for a failed login, and is kept for 90 days.
- **Stolen deployer token**: You get a message when a deployer connects from another public address or machine than before, or when two programs use its token. If it was not you, make a new install command and change the secrets of its apps.
- **Outgoing calls**: The hub never calls link-local or cloud metadata addresses, whatever URL an admin saves. Private and loopback addresses are allowed, for receivers you host yourself.

## Develop

Run `scripts/check.sh` before pushing to lint, test, and build everything (requires Rust, bun, and Docker). It also fails on a known vulnerability in a Rust or web dependency (`scripts/audit.sh`, needs the network). Set `SKIP_AUDIT=1` to work offline. An accepted advisory goes into `scripts/audit-ignore.txt` with a reason and a last day.

- **Web app (`web/`)**: Run `bun install`, start mock data with `PORT=8099 bun mock.ts`, and run `bun run dev` in a second terminal. API reference: [docs/architecture/contract.md](docs/architecture/contract.md).
- **Docs site (`site/`)**: Run `bun install` then `bun run dev`. Guide pages sync from this `README.md`, Reference pages sync from `docs/`, and landing copy lives in `site/src/content/i18n/en.json`.

MIT licensed.
