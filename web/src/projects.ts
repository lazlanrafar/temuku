import type { IconName } from './components/atoms/icon.svelte'
import { APP_STATUS, isBusy } from './deploy'
import type { AppConfig, Change, DeployApp, External, ExternalIcon, Linked, Managed, Project, ProjectFile, ProjectSummary, Ref, ServerSummary } from './types'

export const EXTERNALS: Record<ExternalIcon, { label: string; icon: IconName; address?: { key: string; example: string } }> = {
  postgres: { label: 'PostgreSQL', icon: 'volume', address: { key: 'DATABASE_URL', example: 'postgres://shop:password@postgres-1:5432/shop' } },
  redis: { label: 'Redis', icon: 'build_cache', address: { key: 'REDIS_URL', example: 'redis://:password@redis-1:6379/0' } },
  mysql: { label: 'MySQL', icon: 'volume', address: { key: 'MYSQL_URL', example: 'mysql://shop:password@mysql-1:3306/shop' } },
  mongodb: { label: 'MongoDB', icon: 'volume', address: { key: 'MONGO_URL', example: 'mongodb://shop:password@mongo-1:27017/shop' } },
  other: { label: 'Other service', icon: 'network' },
}

/** A database that Temuku runs; its label and icon are those of EXTERNALS. password: the variable of the app that holds it. Mirrors the hub. */
export const MANAGED: Record<Managed, { port: number; user: string; database?: string; password: string; keys: string[] }> = {
  postgres: { port: 5432, user: 'postgres', database: 'postgres', password: 'POSTGRES_PASSWORD', keys: ['HOST', 'PORT', 'USER', 'PASSWORD', 'DATABASE', 'DATABASE_URL'] },
  redis: { port: 6379, user: 'default', password: 'REDISCLI_AUTH', keys: ['HOST', 'PORT', 'PASSWORD', 'REDIS_URL'] },
}
/** What the Add dialog offers. The image is fixed once the service exists. */
export const DATABASES = {
  postgres: { label: 'PostgreSQL', note: 'PostgreSQL 18.', kind: 'postgres', image: 'docker.io/library/postgres' },
  pgvector: { label: 'PostgreSQL with extensions', note: 'PostgreSQL 18 with pgvector, for embeddings and vector search.', kind: 'postgres', image: 'docker.io/pgvector/pgvector' },
  redis: { label: 'Redis', note: 'Redis 8.', kind: 'redis', image: 'docker.io/library/redis' },
} satisfies Record<string, { label: string; note: string; kind: Managed; image: string }>
export type Database = keyof typeof DATABASES

export const appIcon = (app: Pick<DeployApp, 'managed'>): IconName => (app.managed ? EXTERNALS[app.managed].icon : 'coolify')

/**
 * Reaches the database from another machine through SSH, without opening a port. Null for an address that is not one.
 * The local port is the usual one plus 10000, so that a database on the machine itself does not get in the way.
 */
export function tunnel(kind: Managed, address: string, server: string): string | null {
  if (!/^[0-9a-f.:]+$/i.test(address)) return null
  const port = MANAGED[kind].port
  return `ssh -N -L ${port + 10000}:${address.includes(':') ? `[${address}]` : address}:${port} you@${/^[A-Za-z0-9.-]+$/.test(server) ? server : 'SERVER'}`
}

/** An app or an external service, the way the canvas and the panel need it. */
export type Service = { id: string; name: string; x: number; y: number; icon: IconName; volumes: string[]; uses: string[]; app?: DeployApp; external?: External }

/** Every word has to be in the name of the project, its server or one of its services. */
export function findProjects(projects: ProjectSummary[], servers: Pick<ServerSummary, 'id' | 'name'>[], search: string): ProjectSummary[] {
  const words = search.toLowerCase().split(/\s+/)
  return projects.filter((p) => {
    const text = [p.name, servers.find((s) => s.id === p.server_id)?.name, ...p.services.map((s) => s.name)].join('\n').toLowerCase()
    return words.every((w) => text.includes(w))
  })
}

export const services = (p: Project): Service[] => [
  ...p.apps.map((app) => ({ id: app.id, name: app.name, x: app.x, y: app.y, icon: appIcon(app), volumes: app.volumes, uses: app.uses, app })),
  ...p.externals.map((external) => ({
    id: external.id, name: external.name, x: external.x, y: external.y, icon: EXTERNALS[external.icon].icon, volumes: [], external,
    uses: external.uses ?? [],
  })),
]

export const linkedIcon = (l: Linked): IconName => (l.icon === 'app' ? 'coolify' : EXTERNALS[l.icon].icon)

export type Look = [text: string, tone: '' | 'ok' | 'warn' | 'bad']
export const EXTERNAL_STATUS: Record<External['status'], Look> = { running: ['Online', 'ok'], down: ['Down', 'bad'], unknown: ['State unknown', ''] }

export function look(s: Service): Look {
  if (s.external) return EXTERNAL_STATUS[s.external.status]
  const { status, latest, exit_code, config } = s.app!
  if (status === 'stopped' && exit_code !== null) return [`Stopped, exit code ${exit_code}`, 'warn']
  // Once the deploy that brings it went out: until then visitors still get the app.
  if (status === 'running' && config?.maintenance && !changeOf(config, 'maintenance')) return ['Maintenance', 'warn']
  return status === 'new' && isBusy(latest) ? ['', ''] : APP_STATUS[status]
}

/** What runs or waits right now: "Deploying", or "" when nothing does. */
export function activity(app: DeployApp): string {
  if (!isBusy(app.latest)) return ''
  if (app.latest!.status === 'queued') return 'Waiting'
  return { deploy: 'Deploying', rollback: 'Rolling back', restart: 'Restarting', stop: 'Stopping', start: 'Starting', remove: 'Removing' }[app.latest!.kind]
}

const REFERENCE = /(\$?)\$\{((?:[a-z0-9][a-z0-9-]*\.)?[a-z0-9][a-z0-9-]*)\.([A-Za-z_][A-Za-z0-9_]*)\}/g
/** The references inside a text. `$${` is a plain `${`. The service of a shared project is `project.service`. */
export const refsIn = (text: string) => [...text.matchAll(REFERENCE)].filter((m) => !m[1]).map((m) => ({ service: m[2]!, target: m[3]! }))

export type Offer = { service: string; key: string; icon: IconName; text: string }
/** Everything a value in this project can refer to. The own variables of the service come last. */
export function offers(p: Project, self: string): Offer[] {
  const of = (service: string, icon: IconName, keys: string[]) => keys.map((key) => ({ service, key, icon, text: `\${${service}.${key}}` }))
  return [
    ...p.externals.flatMap((e) => of(e.name, EXTERNALS[e.icon].icon, e.env_keys)),
    ...of('shared', 'project', p.shared?.keys ?? []),
    ...p.apps.flatMap((a) => of(a.name, appIcon(a), a.managed ? MANAGED[a.managed].keys : [...new Set([...(a.config?.env_keys ?? []), 'HOST', 'PORT', 'DOMAIN'])])),
  ].sort((a, b) => Number(a.service === self) - Number(b.service === self))
}

/** The reference that is being typed before the caret, or null. */
export function typing(text: string, caret: number): { from: number; filter: string } | null {
  const before = text.slice(0, caret)
  const from = before.lastIndexOf('${')
  if (from < 0 || before[from - 1] === '$' || !/^[A-Za-z0-9_.-]*$/.test(before.slice(from + 2))) return null
  return { from, filter: before.slice(from + 2).toLowerCase() }
}

/** Puts a reference at the caret, in place of what was typed of it. */
export function insert(text: string, caret: number, reference: string): { text: string; caret: number } {
  const from = typing(text, caret)?.from ?? caret
  const rest = text.slice(caret).replace(/^\}/, '')
  return { text: text.slice(0, from) + reference + rest, caret: from + reference.length }
}

const decode = (text: string) => {
  try {
    return decodeURIComponent(text)
  } catch {
    return text
  }
}

/**
 * The variables one address stands for, or null when it is not one. Read in the browser.
 * People paste passwords as they are, so everything up to the last @ belongs to the login.
 */
export function fromAddress(icon: ExternalIcon, address: string): Record<string, string> | null {
  const text = address.trim()
  const key = EXTERNALS[icon].address?.key
  if (!key) return null
  if (icon !== 'postgres') return /^[a-z][a-z0-9+]*:\/\/[^\s/]+/.test(text) ? { [key]: text } : null
  const m = text.match(/^postgres(?:ql)?:\/\/(?:([^:@/\s]*)(?::(\S*))?@)?(\[[^\]\s]+\]|[^:/?#@\s]+)(?::(\d{1,5}))?(?:\/([^?#\s]*))?(?:[?#]\S*)?$/)
  if (!m) return null
  const user = decode(m[1] ?? '') || 'postgres'
  return { [key]: text, PGHOST: m[3]!.replace(/^\[|\]$/g, ''), PGPORT: m[4] ?? '5432', PGUSER: user, PGPASSWORD: decode(m[2] ?? ''), PGDATABASE: decode(m[5] ?? '') || user }
}

/** An address that means the container itself and not the server it runs on. */
export const isLocal = (address: string) => /(^|@|\/\/)(localhost|127\.0\.0\.1|\[?::1\]?)(:|\/|\?|$)/.test(address.trim())

/** Docker Hub and others: the part after the last colon is the tag, unless it belongs to a port. */
export function splitImage(text: string): { image: string; tag: string } {
  const m = text.trim().match(/^(.*[^:]):([^:/]+)$/)
  return m ? { image: m[1]!, tag: m[2]! } : { image: text.trim(), tag: '' }
}

const WHAT: Record<string, string> = {
  new: 'New service', image: 'Image', tag: 'Tag', port: 'Port', domains: 'Domains', blocked_paths: 'Closed paths', health_path: 'Health check', health_secs: 'Give up after',
  single: 'One version at a time', drain_secs: 'Finish requests', stop_secs: 'Time to stop', memory_mb: 'Memory limit', milli_cpus: 'CPU limit', volumes: 'Volumes',
  pre_deploy: 'Pre-deploy command', command: 'Start command', restart: 'Restart', cron: 'Scheduled jobs',
  noindex: 'Hidden from search engines', maintenance: 'Maintenance', rate_limit: 'Rate limit', network: 'Network',
}
export const whatText = (what: string) => WHAT[what] ?? what.replace(/^(env|file):/, '')

/** The deploy that runs or waits brings the changes already. */
const onTheWay = (a: DeployApp) => isBusy(a.latest) && a.latest!.kind === 'deploy' && a.latest!.tag === a.config?.tag
/** Apps that wait, each with what waits. A value that changed in another service may be all there is. */
export const waiting = (p: Project) => p.apps.filter((a) => a.config?.pending && !onTheWay(a)).map((app) => ({ app, changes: app.config!.changes }))
export const countChanges = (list: { changes: Change[] }[]) => list.reduce((n, w) => n + Math.max(1, w.changes.length), 0)
export const broken = (refs: Ref[]) => refs.filter((r) => r.broken)
export const changeOf = (config: AppConfig | null | undefined, what: string) => config?.changes.find((c) => c.what === what)

/** The project in a file that somebody chose. Throws in words when it is none. The hub checks the rest. */
export function readProjectFile(text: string): ProjectFile {
  let file: Partial<ProjectFile> | null = null
  try {
    file = JSON.parse(text)
  } catch {}
  if (typeof file?.temuku !== 'number' || typeof file.name !== 'string' || !Array.isArray(file.services ?? [])) throw new Error('This is not a project file of Temuku.')
  if (file.temuku !== 1) throw new Error('This file comes from a newer Temuku. Update this hub first.')
  return { shared: [], services: [], ...file } as ProjectFile
}
