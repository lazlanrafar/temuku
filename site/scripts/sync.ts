// README.md and docs/ stay the only source of the docs: this turns them into pages before every dev and build.
// The README is split at its `##` headings into the Guide, each file in a folder of docs/ is one Reference page.
// The folder is left out of its address, so file names are unique in docs/.
import { cpSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { basename } from 'node:path'

const repo = new URL('../../', import.meta.url)
const out = new URL('../src/content/docs/', import.meta.url)
const GITHUB = 'https://github.com/lazlanrafar/temuku/blob/main/'

/** GitHub's anchor for a heading. */
export const slug = (heading: string) =>
  heading
    .toLowerCase()
    .replace(/[^\p{L}\p{N} _-]/gu, '')
    .trim()
    .replace(/ /g, '-')

/** The `##` headings of a markdown text, outside code blocks. */
export function sections(text: string): string[] {
  let code = false
  const found: string[] = []
  for (const line of text.split('\n')) {
    if (line.startsWith('```')) code = !code
    else if (!code && line.startsWith('## ')) found.push(line.slice(3).trim())
  }
  return found
}

/** Pages of the guide, by the anchor of their README heading. */
const guide = new Map<string, string>()

/** Friendly titles and concise 1-line lead descriptions for guide & reference pages. */
const pageMeta: Record<string, { title?: string; description: string }> = {
  'install-the-hub': {
    title: 'Install the hub',
    description: 'Run the Temuku hub with Docker Compose, a container image, or natively on Ubuntu/Debian behind an HTTPS proxy.',
  },
  'add-a-server': {
    title: 'Add a server',
    description: 'Install the lightweight read-only agent on any Linux VPS with one command.',
  },
  'deploy-apps': {
    title: 'Deploy your first app',
    description: 'Set up the optional deployer, organize services on a project canvas, and ship from CI.',
  },
  users: {
    title: 'Users & permissions',
    description: 'Invite read-only viewers, organize servers into groups, and manage access.',
  },
  'ai-agents': {
    title: 'AI agents (MCP)',
    description: 'Connect Claude Code, Codex, or Claude web/mobile to inspect servers and propose changes.',
  },
  alerts: {
    title: 'Alerts & notifications',
    description: 'Configure CPU, RAM, SSD, and app-downtime thresholds for Telegram, Discord, Slack, or webhooks.',
  },
  'update-and-remove': {
    title: 'Updates & backups',
    description: 'Upgrade the hub and agents safely, back up temuku.key, or uninstall cleanly.',
  },
  'forgot-the-password': {
    title: 'Password recovery',
    description: 'Reset an admin password via an invite link or directly on the hub server.',
  },
  security: {
    title: 'Security model',
    description: 'Trust boundaries, agent privileges, encryption at rest, and login rate limiting.',
  },
  develop: {
    title: 'Contributing',
    description: 'Run local checks, develop the Svelte web app with mock data, and preview the docs site.',
  },
  contract: {
    title: 'Core API',
    description: 'Agent report protocol, live WebSocket stream, browser endpoints, and alert rules.',
  },
  deployer: {
    title: 'Deployer',
    description: 'Zero-downtime rollout lifecycle, container limits, cron jobs, Traefik routing, and Postgres backups.',
  },
  projects: {
    title: 'Projects & databases',
    description: 'Service canvas model, variable references, managed Postgres/Redis, and tenant isolation.',
  },
  mcp: {
    title: 'MCP protocol',
    description: 'JSON-RPC transport, connection scopes, tool schemas, log redaction, and approval proposals.',
  },
  oauth: {
    title: 'OAuth',
    description: 'Stateless dynamic client registration, PKCE flow, token rotation, and consent screens.',
  },
}

const gettingStartedBody = `Temuku is a lightweight, self-hosted monitor and deployer for Linux servers. Run one small hub, enroll your VPSs with a single command, and optionally deploy container apps with HTTPS, managed Postgres/Redis, and encrypted backups.

<div class="qs-grid">
  <a class="qs-card" href="/guide/install-the-hub/">
    <strong>Install the hub</strong>
    <span>Deploy the hub with Docker Compose, a container image, or native Ubuntu/Debian in under a minute.</span>
  </a>
  <a class="qs-card" href="/guide/add-a-server/">
    <strong>Add a server</strong>
    <span>Connect your first Linux VPS using an outbound-only agent (2 MB RAM, no open ports).</span>
  </a>
  <a class="qs-card" href="/guide/deploy-apps/">
    <strong>Deploy your first app</strong>
    <span>Install the optional deployer to run container apps, Traefik HTTPS, and managed databases.</span>
  </a>
  <a class="qs-card" href="/guide/ai-agents/">
    <strong>Connect AI agents</strong>
    <span>Let Claude Code or Claude web inspect servers, read redacted logs, and propose changes.</span>
  </a>
</div>

## How Temuku fits together

1. **Hub**: the central web app and SQLite store (13 MB RAM for 50 servers). Runs behind your HTTPS reverse proxy.
2. **Agent**: a read-only Rust daemon (2 MB RAM) installed on each VPS that streams 1-second metrics and disk breakdowns.
3. **Deployer (optional)**: a separate daemon that talks directly to the Docker socket for zero-downtime rollouts, scheduled jobs, and encrypted Postgres backups.

## Next steps

Start by [installing the hub](/guide/install-the-hub/), [adding your first server](/guide/add-a-server/), or reading how [Temuku compares to Coolify, Dokploy, CapRover, and Beszel](/guide/compare/).
`

const compareBody = `Temuku combines lightweight server monitoring with an optional, prebuilt-image container deployer. Here is how it compares to other self-hosted open-source tools.

| Capability | Temuku | Coolify | Dokploy | CapRover | Beszel |
|---|---|---|---|---|---|
| Focus | Monitoring + deployer | Full PaaS + Git builds | PaaS + Compose/Swarm | Docker Swarm PaaS | Monitoring only |
| Runtime | Rust binaries + SQLite | PHP/Laravel + Postgres + Redis | Node.js + Postgres + Redis | Node.js + Docker Swarm | Go hub + agent |
| Hub & agent RAM | ~13 MB hub / 2 MB agent | ~500 MB+ stack | ~300 MB+ stack | ~200 MB+ stack | ~20 MB hub / ~10 MB agent |
| 1-second live metrics & disk forecast | Built-in | Basic stats | Basic stats | Basic stats | Built-in |
| Zero-downtime container deploy & HTTPS | Optional daemon (Traefik) | Built-in | Built-in | Built-in | No |
| Managed Postgres/Redis + backups | age-encrypted to GitHub + weekly restore test | S3 backups | S3 backups | Manual | No |
| AI agent (MCP) + approval proposals | Built-in with log redaction | No | No | No | No |
| In-server Git / Nixpacks builds | No (uses prebuilt images from CI) | Yes | Yes | Yes | No |

## When to pick Temuku

- **Minimal overhead**: You want to monitor 10 to 50+ VPSs and deploy prebuilt Docker images without dedicating gigabytes of RAM to a control plane.
- **Monitoring first, deployer optional**: You can run read-only agents on servers where you never want remote deploy access.
- **Tight security boundaries**: Deployers only talk to the Docker socket (no shell), enforce a server-side image allowlist, and isolate tenant databases automatically.
- **AI-assisted ops with guardrails**: You want Claude or other MCP agents to inspect metrics, read redacted logs, and propose config diffs that require human approval.

## When to pick another tool

- **Coolify or Dokploy**: Better fit if you want in-server Git/Nixpacks builds, PR preview environments, or a catalog of 100+ one-click self-hosted app templates.
- **CapRover**: Better fit if you specifically want a Docker Swarm-based PaaS workflow.
- **Beszel**: Better fit if you only need server monitoring and never plan to deploy apps or manage databases from the same hub.
`

/** A link of the file at `from` (a path in the repo) as a link of the site. */
export function link(target: string, from: string, pages: Map<string, string>): string {
  if (/^[a-z]+:|^\/\//.test(target)) return target
  const [path, anchor] = target.split('#') as [string, string | undefined]
  const hash = anchor ? `#${anchor}` : ''
  if (!path) return from === 'README.md' && anchor && pages.has(anchor) ? `/guide/${pages.get(anchor)}/` : hash
  const full = new URL(path, new URL(from, 'file:///')).pathname.slice(1)
  if (full.startsWith('docs/images/')) return `/images/${full.slice('docs/images/'.length)}`
  const reference = full.match(/^docs\/[^/]+\/([^/]+)\.md$/)
  if (reference) return `/reference/${reference[1]}/${hash}`
  if (full === 'README.md') return anchor && pages.has(anchor) ? `/guide/${pages.get(anchor)}/` : '/'
  return GITHUB + full + hash
}

const links = (text: string, from: string) => text.replace(/\]\(([^)\s]+)\)/g, (_, target) => `](${link(target, from, guide)})`)
const page = (title: string, description: string | undefined, order: number, body: string) =>
  `---\ntitle: ${JSON.stringify(title)}${description ? `\ndescription: ${JSON.stringify(description)}` : ''}\nsidebar:\n  order: ${order}\n---\n\n${body.trim()}\n`

if (import.meta.main) {
  for (const part of ['guide', 'reference']) rmSync(new URL(part, out), { recursive: true, force: true }), mkdirSync(new URL(part, out), { recursive: true })

  // Generate the Getting Started and Compare pages for docs.
  writeFileSync(
    new URL('guide/getting-started.md', out),
    page('Getting Started', 'Monitor your Linux servers and deploy container apps from one lightweight self-hosted hub.', 0, gettingStartedBody),
  )
  writeFileSync(
    new URL('guide/compare.md', out),
    page('Compare', 'How Temuku compares to Coolify, Dokploy, CapRover, and Beszel.', 1, compareBody),
  )

  const readme = readFileSync(new URL('README.md', repo), 'utf8')
  const readmeSections = readme.split(/^## /m).slice(1).map((s) => [s.slice(0, s.indexOf('\n')).trim(), s.slice(s.indexOf('\n') + 1)] as const)
  for (const [title] of readmeSections) guide.set(slug(title), slug(title))
  readmeSections.forEach(([rawTitle, body], i) => {
    const key = slug(rawTitle)
    const meta = pageMeta[key]
    writeFileSync(new URL(`guide/${key}.md`, out), page(meta?.title ?? rawTitle, meta?.description, i + 1, links(body, 'README.md')))
  })

  const docs = readdirSync(new URL('docs/', repo), { recursive: true, encoding: 'utf8' })
    .filter((f) => /^[^/]+\/[^/]+\.md$/.test(f))
    .sort()
  docs.forEach((file, i) => {
    const text = readFileSync(new URL(`docs/${file}`, repo), 'utf8')
    const [first, ...rest] = text.split('\n')
    const rawTitle = first!.replace(/^#\s+/, '').replace(/ contract$/, '')
    const key = basename(file, '.md')
    const meta = pageMeta[key]
    writeFileSync(new URL(`reference/${key}.md`, out), page(meta?.title ?? rawTitle, meta?.description, i + 1, links(rest.join('\n'), `docs/${file}`)))
  })
  cpSync(new URL('docs/images/', repo), new URL('../public/images/', import.meta.url), { recursive: true })
  console.log(`sync: ${readmeSections.length + 1} guide pages, ${docs.length} reference pages`)
}
