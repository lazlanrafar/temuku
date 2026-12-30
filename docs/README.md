# Temuku docs

How Temuku behaves and how it works inside. To install and use it, start with the [README](../README.md).

| Page | What it covers |
|---|---|
| [Projects](features/projects.md) | The canvas, variable references, shared Postgres and Redis |
| [MCP](features/mcp.md) | What AI agents may see and do, and how changes are approved |
| [Core API](architecture/contract.md) | Agent reports, live updates, routes of the browser, alerts |
| [Deployer](architecture/deployer.md) | Deploys, limits, jobs, domains and backups |
| [OAuth](architecture/oauth.md) | Connections of MCP clients that cannot hold a token |
| [Backup bucket](guides/backup-bucket.md) | A second copy of the backups on Cloudflare R2, and how to restore from it by hand |
| [Move Traefik from 3.6 to 3.8](guides/update-traefik.md) | Update a proxy that already runs, the way back, and metrics for the requests of each app |
