# Temuku

A light monitor and deployer for your Linux servers. It shows how much CPU, RAM and SSD is left on each VPS and what uses the rest, and it runs your container apps there with domains, databases and backups. Think of it as a small replacement for Coolify: three Rust programs of 2 to 7 MB and a web app.

The name comes from Bali: a *temuku* divides the water of an irrigation channel over the rice fields. Until v0.4 this app was called Ronda; see [Coming from Ronda](#coming-from-ronda).

![All servers with their use over 24 hours](docs/images/servers.jpg)

**Watch**

- One hub, one small agent per server. Adding a server is one command.
- Usage per project and app, container, systemd service and process, also for apps that Coolify runs.
- What fills the SSD: images, volumes, build cache, logs and folders. Which of those grew this week, and when the SSD will be full at that pace.
- Live numbers every second while you look, every 10 seconds otherwise. 30 days of history.
- Alerts to Telegram, Discord, Slack or any webhook, also when an app stops.

**Deploy** (optional, with the deployer on a server)

- Projects on a canvas: apps from container images, Postgres and Redis that Temuku runs for you, and the references between them.
- Domains with https through Traefik, also the one Coolify already runs. A new version gets traffic only after its health check, and the last versions stay on the server for a rollback without the registry.
- Deploys from GitHub Actions with a token per image, scheduled jobs, env values and files encrypted at rest.
- Daily database backups, encrypted with age, to a private GitHub repository you connect with one button.
- Docker cleanup from the page: it lists what goes and how much space that frees before anything is removed.

**People and agents**

- Invite people to look at chosen servers or groups of servers, read only.
- Log in with a passkey, or a password with two-step login.
- AI agents such as Claude connect through MCP to watch, read logs, deploy or propose changes that an admin approves.

![Projects with the services they run](docs/images/projects.jpg)

**Measured.** The agent took about 2 MB of RAM and 0.1% of one core on arm64 with 10 containers, or 0.6% while somebody looked. A hub with 50 servers took 13 MB and 4% of one core with five pages open. The deployer idles at about 1.7 MB of RAM and no CPU. In our end-to-end test (Docker in Docker on a Mac, registry on the same machine), 10 deploys in a row under 50 requests a second took 0.9 s each from pull to switch, and not one request failed.

![A project on its canvas: an app and the shared Postgres and Redis it uses](docs/images/canvas.jpg)

## Install the hub

The hub needs an https address. Pick one way. A proxy in front must allow WebSockets for the live numbers; Traefik (Coolify) and Caddy do by default.

**Coolify.** Add a Docker image resource:

| Setting | Value |
|---|---|
| Image | `ghcr.io/lazlanrafar/temuku:latest` |
| Port | `8090` |
| Volume | `/data` |
| Domain | your address |
| Environment | `TEMUKU_PUBLIC_URL=https://temuku.example.com` |

**Docker Compose.** With [docker-compose.yml](docker-compose.yml):

```sh
TEMUKU_PUBLIC_URL=https://temuku.example.com docker compose up -d
```

**Without Docker**, on Ubuntu or Debian:

```sh
curl -fsSL https://github.com/lazlanrafar/temuku/releases/latest/download/install-hub.sh | sudo sh -s -- --url https://temuku.example.com
```

The last two listen on `127.0.0.1:8090` and need an https proxy in front. Never open that port to the internet itself: the hub does not cut off clients that never finish a request, the proxy does. With Caddy, this is the whole configuration:

```
temuku.example.com {
	encode zstd gzip
	reverse_proxy 127.0.0.1:8090
}
```

Then open the address and create your account with the setup code. While the hub has no user it prints that code in its log at every start, and keeps it in the file `setup-code` in its data folder until the first account exists. Find it with `docker logs CONTAINER` (Coolify shows the same log), or `journalctl -u temuku-hub` or `sudo cat /var/lib/temuku/setup-code` without Docker. Turn on two-step login under **Account** (your name at the bottom of the menu).

## Add a server

Open the server menu, choose **Add server** and run the command it shows on that server. The agent connects out to the hub, so the server opens no port. It supports Ubuntu and Debian on amd64 and arm64. Docker and Coolify are optional.

## Deploy apps

1. On the server page, open **Deploy** and run the install command of the deployer on that server, with `--images` for the images that may run there, for example `--images 'ghcr.io/acme/*'`. That list stays on the server (`TEMUKU_IMAGES`): the hub can read it but never change it.
2. Under **Projects**, make a project on that server and add services: an app from one of those images, or Postgres and Redis that Temuku runs. A project can share its databases with other projects on the same server.
3. Give an app its domain, port and health check, and reference a database from its variables. Changes wait until you apply them, and each deploy keeps the values of its time for a rollback.
4. To deploy from CI, make a deploy token for the image and call the hub from GitHub Actions after the push. The token can deploy tags of that one image and nothing else.

The deployer talks to the Docker API only (no shell, no docker command), and changes only what it made itself. Details: [docs/deployer.md](docs/deployer.md) and [docs/projects.md](docs/projects.md).

## Users

An admin sees and changes everything. A viewer reads the servers you share with them, and nothing else. Share single servers, or put servers in a group under **Groups** and share that.

Under **Users**, choose **Invite**, then send the link yourself: Temuku sends no email. The link works once, for 7 days. If somebody forgets their password, make a reset link there.

Alerts go to the one Telegram chat or webhook of the hub. Viewers see the alerts of their servers in Temuku.

## AI agents

Claude Code, Codex and other programs with MCP can watch your servers and deploy your apps. Open **AI agents**, choose **New connection** and run the command it shows.

Claude on the web and on your phone connects without a token: add `https://temuku.example.com/mcp` as a connector and answer the page that opens. This needs `TEMUKU_PUBLIC_URL` with https.

A connection only reads, on the servers you choose. An admin can also let it read logs, deploy a tag of an app that exists, and propose changes. A proposal changes nothing until an admin approves it in Temuku. An agent never sees the values of env variables and files, and you can end a connection at any time.

Logs are searched for those values before an agent gets them, but [not every form is found](docs/mcp.md#values-in-logs). And an app can write text into its logs to mislead an agent: Temuku marks such text, but give **deploy** only to an agent whose work you look at.

## Alerts

Temuku sends one message when an alert opens and one when it ends. The limits are 90% CPU for 10 minutes, 90% RAM for 2 minutes, 85% SSD and 2 minutes offline. Change them per server under **Server settings**. It also warns when the SSD will be full within 7 days.

**Apps that stop.** Coolify apps are watched by themselves after 30 minutes. Temuku tells you when one is gone for 5 minutes, so a normal deploy stays silent. Turn watching on or off per app, container or service under **Apps and processes**.

**Maintenance.** Mute one server or all of them for a while. Alerts are still logged, and those still open are sent when the mute ends.

**Discord, Slack and others.** Enter a webhook address under **Hub settings**. Discord and Slack addresses work as they are, others get JSON ([format](docs/contract.md#rules)).

**Telegram:**

1. In Telegram, send `/newbot` to @BotFather and copy the token.
2. Send any message to your new bot.
3. Open `https://api.telegram.org/bot<TOKEN>/getUpdates` and copy the number at `chat`, `id`.
4. Enter both under **Hub settings**, save, and send a test message.

When the hub's own server goes down, its alerts stop too. Create a check at a service such as Healthchecks.io and enter its ping URL under **Hub settings**. That service then tells you.

## Update and remove

| | Update | Remove |
|---|---|---|
| Hub in Docker | pull the new image and start it again | remove the container and the volume |
| Hub without Docker | run `install-hub.sh` again, without options | the same script with `--uninstall`; data stays in `/var/lib/temuku` |
| Agent | run `install.sh` from the hub again, without options | the same script with `--uninstall`, then delete the server in the hub |

From 0.7 or older to 1.0 over https: the login cookie gets a new name, so everybody logs in once more.

From 0.3 or older: your account is now called `admin`. Log in with that name and your old password, and change the name under **Account**.

Back up the hub's data before you update it: an older hub cannot open the data of a newer one. Stop the hub, then copy the volume or `/var/lib/temuku`.

The copy must hold `temuku.key`, which is beside the database once you deploy apps. Env values and files are encrypted with it. Without it they cannot be read again, and the hub never makes a second one. Whoever has both files can read every value, so keep the copy as safe as the server. To keep the key somewhere else, set `TEMUKU_KEY_FILE` to its path, for example on a mounted secret, and back it up on its own.

Update the hub first. It marks agents that are behind. The agent script is at `https://temuku.example.com/install.sh`:

```sh
curl -fsSL https://temuku.example.com/install.sh | sudo sh
```

## Coming from Ronda

v0.5.0 only changes the name. Your users, servers, history and agent tokens stay, and everybody logs in once more. Back up the data, then update the hub before the agents.

- **Coolify:** change the image to `ghcr.io/lazlanrafar/temuku` and keep the volume on `/data`. Rename `RONDA_PUBLIC_URL` to `TEMUKU_PUBLIC_URL`; the other settings change the same way. The hub still reads the old names until v0.6.
- **Docker Compose:** use the new [docker-compose.yml](docker-compose.yml) in the **same folder** as before. Compose puts the folder name in front of the volume name, so from another folder the hub starts empty. If the folder has to change, add `-p` with the old folder name.
- **Without Docker:** run the new `install-hub.sh` without options. It moves the data to `/var/lib/temuku`. If the new hub does not start, the old one comes back.
- **Agents:** run `install.sh` from the hub again on each server, without options. Old agents keep reporting until you do.

Does the hub ask for a first account after the update? Then it does not see your old data: stop it and check the volume. The data file keeps the name `ronda.db`, and v0.4.0 can still open it. The old image `ghcr.io/lazlanrafar/ronda` gets no updates after v0.4.0.

## Forgot the password

Ask an admin for a reset link. The only admin can do it on the hub's server. This sets a new password, turns two-step login off and ends your sessions. With several admins, add your username at the end.

```sh
docker exec -i CONTAINER /temuku-hub reset-password
sudo runuser -u temuku -- env TEMUKU_DATA_DIR=/var/lib/temuku temuku-hub reset-password
```

## Security

- A server without the deployer runs nothing for the hub. Agents open a WebSocket to it for the live numbers, and the only words they accept there are "fast" and "normal". On anything else they hang up. The install command does trust the hub, because it downloads the program from it.
- With the deployer, whoever controls the hub or an admin account can run code in containers on that server: the list of images limits which image starts, not what its env values and files make it do. The containers get no access to the server itself. So protect the hub like the servers behind it, and turn on two-step login for every admin.
- A deploy token for GitHub Actions can deploy every tag of its one image, also an old one, at most 10 a minute.
- The agent runs as root, because Docker access and folder sizes need it. Its systemd unit blocks direct writes to the file system, but access to the Docker socket still equals root. The agent only sends read requests to it.
- Each server has its own token, which you can rotate. Processes are reported by name, never with arguments.
- Passwords are stored as argon2id hashes, and session, invitation and agent tokens as SHA-256 hashes.
- Over https the login cookies carry the `__Host-` prefix, so an app on a sibling subdomain cannot plant its own, and the hub sends HSTS.
- Every release file is built by GitHub Actions with a signed provenance. The installers check a SHA-256 sum from the same place, which catches a broken download only; to prove where a file comes from, run `gh attestation verify FILE --repo lazlanrafar/temuku`.
- Failed logins are limited. A browser you logged in with before keeps its own limit, so an attack does not lock you out of it. From a new browser, restart the hub to clear the limit.

## Develop

Run `scripts/check.sh` before a push: it lints, tests and builds everything. It needs Rust, bun and Docker.

For the UI, in `web`: `bun install`, then `PORT=8099 bun mock.ts` for made-up data and `bun run dev` in a second terminal. The API is in [docs/contract.md](docs/contract.md).

MIT licensed.
