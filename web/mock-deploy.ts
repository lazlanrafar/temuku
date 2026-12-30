// The deployer part of mock.ts. srv_a has the projects shop, blog and empty, srv_b has no deployer, srv_c has one that is offline.
// shop: a deploy of web that runs, a broken reference in worker, changes that wait. blog: a failed deploy and an app that was never deployed.
// A deploy runs through its steps in about 12 seconds. A tag with "bad" fails its health check, one with "warn" ends with a warning, one with "slow" takes minutes.
// shop/worker keeps restarting.
// Requests, stored logs and backups: see mock-service.ts. blog has a Postgres and a Redis, worker a volume.
// DEPLOYER=outdated shows an old deployer, DEPLOYER=locked one whose image list is empty. OLD=1 answers like a hub without projects.
// GitHub Actions: POST /api/ci/deploy with "Authorization: Bearer tmd_mock" deploys api.
import { serviceMock } from './mock-service'
import { DEFAULTS } from './src/deploy'
import { refsIn } from './src/projects'
import type { AppConfig, AppSettings, Change, Deploy, DeployApp, DeployOverview, DomainState, External, ExternalIcon, Managed, Project, ProjectFile, ProjectSummary, Proposal, Ref } from './src/types'

const now = () => Math.floor(Date.now() / 1000)
const wait = (ms: number) => new Promise((done) => setTimeout(done, ms))
const fail = (status: number, code: string, message: string) => Response.json({ error: { code, message } }, { status })
const none = () => new Response(null, { status: 204 })
let last = 100
let clock = 0

const deploy = (tag: string, hoursAgo: number, over: Partial<Deploy> = {}): Deploy => {
  // Whole seconds would give two deploys of one test the same time.
  const at = now() - hoursAgo * 3600
  return { id: `dep_${++last}`, kind: 'deploy', tag, digest: `sha256:${'0a'.repeat(32)}`, status: 'succeeded', step: null, message: `${tag} serves now.`, warnings: [], by: 'GitHub Actions', created_at: at, started_at: at + 1, finished_at: at + 43, can_roll_back: true, ...over }
}

type Env = Record<string, string>
type Config = { image: string; tag: string | null; settings: AppSettings; env: Env; files: Env }
type App = Config & {
  id: string; server_id: string; project_id: string; slug: string; name: string; x: number; y: number
  status: DeployApp['status']; current: Deploy | null; latest: Deploy | null; deploys: Deploy[]; token: AppConfig['token']
  /** What the current deploy was made of, with its env filled in. */
  served: (Config & { filled: Env; isolated: boolean }) | null
  failing?: DeployApp['failing']
  managed?: Managed
}
/** As the hub makes them. */
const MANAGED_IMAGES: Record<string, [Managed, string, string]> = {
  postgres: ['postgres', 'docker.io/library/postgres', '18-alpine'],
  pgvector: ['postgres', 'docker.io/pgvector/pgvector', 'pg18'],
  redis: ['redis', 'docker.io/library/redis', '8-alpine'],
}
const password = () => crypto.randomUUID().replaceAll('-', '')
const managedEnv = (kind: Managed): Env => (kind === 'postgres' ? { POSTGRES_USER: 'postgres', POSTGRES_PASSWORD: password(), POSTGRES_DB: 'postgres' } : { REDISCLI_AUTH: password() })
type Ext = Omit<External, 'env_keys' | 'refs' | 'uses' | 'status'> & { env: Env }
type Proj = { id: string; server_id: string; name: string; shared: Env; isolated: boolean }

const deployers = new Map<string, NonNullable<DeployOverview['deployer']>>([
  ['srv_a', { connected: true, version: process.env.DEPLOYER === 'outdated' ? '0.5.0' : '1.3.3', outdated: process.env.DEPLOYER === 'outdated', last_seen: now(), images: process.env.DEPLOYER === 'locked' ? [] : ['ghcr.io/acme/*', 'ghcr.io/example/tools'] }],
  ['srv_c', { connected: false, version: '0.6.0', outdated: false, last_seen: now() - 5400, images: ['ghcr.io/acme/*'] }],
])
let projects: Proj[] = [
  { id: 'prj_shop', server_id: 'srv_a', name: 'shop', shared: { LOG_LEVEL: 'info', SENTRY_DSN: 'https://key@sentry.example.com/1' }, isolated: false },
  { id: 'prj_blog', server_id: 'srv_a', name: 'blog', shared: {}, isolated: true },
  { id: 'prj_empty', server_id: 'srv_a', name: 'empty', shared: {}, isolated: true },
  { id: 'prj_backup', server_id: 'srv_c', name: 'backup', shared: {}, isolated: true },
]
let externals: Ext[] = [
  { id: 'ext_pg', project_id: 'prj_shop', name: 'postgres', icon: 'postgres', container: 'postgres-z0k4', x: -180, y: 480, env: { DATABASE_URL: 'postgres://shop:secret@postgres-z0k4:5432/shop', PGHOST: 'postgres-z0k4', PGPORT: '5432', PGUSER: 'shop', PGPASSWORD: 'secret', PGDATABASE: 'shop' } },
  { id: 'ext_redis', project_id: 'prj_shop', name: 'redis', icon: 'redis', container: null, x: 240, y: 480, env: { REDIS_URL: 'redis://redis-1:6379', REDIS_HOST: 'redis-1' } },
]
let apps: App[] = []

const serviceOf = (project: string, name: string) => apps.find((a) => a.project_id === project && a.name === name) ?? externals.find((e) => e.project_id === project && e.name === name)
const projectOf = (id: string) => projects.find((p) => p.id === id)!
const extras = (a: App): Env => ({ HOST: a.slug, PORT: a.settings.port ? String(a.settings.port) : '', DOMAIN: a.settings.domains.find((d) => !d.startsWith('*')) ?? '' })

function lookup(project: string, service: string, key: string): string | undefined {
  if (service === 'shared') return projectOf(project).shared[key]
  const found = serviceOf(project, service)
  return found && (found.env[key] ?? ('slug' in found ? extras(found)[key] || undefined : undefined))
}
/** Undefined when a reference is broken or goes in a circle. */
function fill(project: string, text: string, depth = 0): string | undefined {
  let good = true
  const out = text.replace(/(\$?)\$\{([a-z0-9][a-z0-9-]*)\.(\w+)\}/g, (all, escaped, service, key) => {
    if (escaped) return all.slice(1)
    const value = lookup(project, service, key)
    const inner = value === undefined || depth > 9 ? undefined : fill(project, value, depth + 1)
    if (inner === undefined) good = false
    return inner ?? ''
  })
  return good ? out : undefined
}
const refsOf = (project: string, env: Env): Ref[] =>
  Object.entries(env).flatMap(([key, value]) =>
    refsIn(value).map(({ service, target }) => ({
      key, service, target, service_id: service === 'shared' ? null : serviceOf(project, service)?.id ?? null,
      broken: lookup(project, service, target) === undefined, alone: value === `\${${service}.${target}}`,
    })))

const configOf = (a: App): Config => structuredClone({ image: a.image, tag: a.tag, settings: a.settings, env: a.env, files: a.files })
const filled = (a: App): Env => Object.fromEntries(Object.entries(a.env).map(([k, v]) => [k, fill(a.project_id, v) ?? '']))

function changesOf(a: App): Change[] {
  const s = a.served
  if (!s) return [{ what: 'new', how: 'added', before: null, after: null }]
  const ref = (v: string | undefined) => (v !== undefined && /^\$\{[a-z0-9-]+\.\w+\}$/.test(v) ? v : null)
  const differ = (kind: string, before: Env, after: Env, same: (k: string) => boolean): Change[] =>
    [...new Set([...Object.keys(before), ...Object.keys(after)])].sort().flatMap((k): Change[] =>
      !(k in before) ? [{ what: `${kind}:${k}`, how: 'added' as const, before: null, after: ref(after[k]) }]
      : !(k in after) ? [{ what: `${kind}:${k}`, how: 'removed' as const, before: ref(before[k]), after: null }]
      : same(k) ? [] : [{ what: `${kind}:${k}`, how: 'changed' as const, before: ref(before[k]), after: ref(after[k]) }])
  const text = (v: unknown): string | null => v === null || (Array.isArray(v) && !v.length) ? null : Array.isArray(v) ? v.map((x) => (typeof x === 'object' ? `${x.name} at ${x.path}` : x)).join(', ') : v && Object.hasOwn(v, 'burst') ? `${(v as NonNullable<AppSettings['rate_limit']>).average} per second, ${(v as NonNullable<AppSettings['rate_limit']>).burst} at once` : String(v)
  const now = filled(a)
  const plain = (c: Config) => ({ image: c.image, tag: c.tag, ...c.settings }) as Record<string, unknown>
  const [before, after] = [plain(s), plain(a)]
  const network = (isolated: boolean) => (isolated ? 'Of this project' : 'Of the whole server')
  const isolated = projectOf(a.project_id).isolated
  return [
    ...(s.isolated === isolated ? [] : [{ what: 'network', how: 'changed' as const, before: network(s.isolated), after: network(isolated) }]),
    ...Object.keys(after).filter((k) => JSON.stringify(before[k]) !== JSON.stringify(after[k])).map((k): Change => {
      const [b, n] = [text(before[k]), text(after[k])]
      return { what: k, how: b === null ? 'added' : n === null ? 'removed' : 'changed', before: b, after: n }
    }),
    ...differ('env', s.env, a.env, (k) => s.env[k] === a.env[k] && s.filled[k] === now[k]),
    ...differ('file', s.files, a.files, (k) => s.files[k] === a.files[k]),
  ]
}

const app = (project: string, name: string, at: [number, number], status: App['status'], tag: string | null, settings: Partial<AppSettings>, env: Env, deploys: Deploy[], over: Partial<App> = {}) => {
  const p = projectOf(project)
  const a: App = {
    id: `app_${p.name}_${name}`, server_id: p.server_id, project_id: project, slug: `${p.name}-${name}`, name, image: `ghcr.io/acme/${name}`, tag, x: at[0], y: at[1], status, env, files: {}, token: null,
    settings: { ...structuredClone(DEFAULTS), ...settings }, deploys, latest: deploys[0] ?? null, current: deploys.find((d) => d.status === 'succeeded') ?? null, served: null, ...over,
  }
  apps.push(a)
  return a
}
const serve = (a: App, over: Partial<Config> = {}) => (a.served = { ...configOf(a), filled: filled(a), isolated: projectOf(a.project_id).isolated, ...over })

const api = app('prj_shop', 'api', [30, 240], 'running', 'v1.8.1', { port: 8080, domains: ['api.example.com'], blocked_paths: ['/internal'], health_path: '/healthz', memory_mb: 512 },
  { DATABASE_URL: '${postgres.DATABASE_URL}', REDIS_URL: '${redis.REDIS_URL}', LOG_LEVEL: '${shared.LOG_LEVEL}', SESSION_SECRET: 'x', A_VERY_LONG_NAME_THAT_MUST_NOT_PUSH_THE_BUTTONS_OUT_OF_THE_PAGE: 'x', WEB_ORIGIN: 'https://${web.DOMAIN}' },
  [deploy('v1.8.0', 2), deploy('v1.7.2', 30, { warnings: ['The image of v1.6.0 could not be removed: it is in use by another container.'] }), deploy('v1.7.1', 31, { status: 'superseded', message: 'v1.7.2 came before this one started.', started_at: null, finished_at: null, can_roll_back: false }), deploy('v1.7.0', 52, { kind: 'rollback', by: 'admin' }), ...Array.from({ length: 22 }, (_, i) => deploy(`v1.6.${22 - i}`, 80 + i * 20, { can_roll_back: i < 6 }))],
  { files: { '/run/secrets/key.pem': 'x' }, token: { expires_at: now() + 60 * 86400, last_used: now() - 7200 } })
const web = app('prj_shop', 'web', [30, 0], 'running', 'v2.4.0', { port: 3000, domains: ['shop.example.com', '*.shop.example.com'], health_path: '/' }, { API_URL: 'http://${api.HOST}:${api.PORT}', LOG_LEVEL: '${shared.LOG_LEVEL}' }, [deploy('v2.4.0', 26)])
const worker = app('prj_shop', 'worker', [-420, 240], 'failing', 'v1.8.0', { single: true, volumes: [{ name: 'jobs', path: '/app/jobs' }] }, { DATABASE_URL: '${postgres.DATABASE_URL}', QUEUE_URL: '${redis.QUEUE_URL}' }, [deploy('v1.8.0', 3)], { image: 'ghcr.io/acme/api', failing: { why: 'It restarted 6 times in the last 10 minutes. The last exit code was 1.', since: now() - 1500 } })
const db = app('prj_blog', 'db', [0, 0], 'running', '18-alpine', { memory_mb: 512, volumes: [{ name: 'data', path: '/var/lib/postgresql' }] }, managedEnv('postgres'), [deploy('18-alpine', 200)], { image: 'docker.io/library/postgres', managed: 'postgres' })
const cache = app('prj_blog', 'cache', [0, 0], 'running', '8-alpine', { memory_mb: 256, volumes: [{ name: 'data', path: '/data' }] }, managedEnv('redis'), [deploy('8-alpine', 200)], { image: 'docker.io/library/redis', managed: 'redis' })
const site = app('prj_blog', 'site', [0, 0], 'running', '0f3c9d1a7be24c58a91d6f0b3e7728c4d5a1e902', { port: 80, domains: ['blog.example.com'], health_path: '/healthz' }, {}, [deploy('0f3c9d1a7be24c58a91d6f0b3e7728c4d5a1e902', 0.3, { status: 'failed', message: 'The new version did not pass its health check: /healthz answered 503 for 60 seconds. 4c1d22e still serves, visitors noticed nothing. Look at its logs, then deploy again.', can_roll_back: false }), deploy('4c1d22e', 26)])
app('prj_blog', 'comments', [0, 0], 'new', 'v1', { port: 4000 }, { SITE: '${site.DOMAIN}' }, [])
const mailer = app('prj_blog', 'mailer', [0, 0], 'stopped', '2.1', { port: 25 }, {}, [deploy('2.1', 9, { kind: 'stop', by: 'admin', message: 'Stopped.', can_roll_back: false }), deploy('2.1', 99)])
const copies = app('prj_backup', 'copies', [0, 0], 'unknown', 'v3', {}, {}, [deploy('v3', 400), deploy('v2', 900)])
serve(web), serve(mailer), serve(copies), serve(db), serve(cache)
serve(site, { tag: '4c1d22e' })
serve(api, { tag: 'v1.8.0', env: { ...api.env, REDIS_URL: 'redis://old:6379', OLD_FLAG: '1' } })
serve(worker, { env: { DATABASE_URL: '${postgres.DATABASE_URL}' } })

// One domain in each state. A domain added in the mock stays not checked yet.
const DAY = 86400
const domainStates: Record<string, DomainState> = Object.fromEntries(
  ([
    ['api.example.com', 'ready', 64 * DAY],
    ['shop.example.com', 'ready', 9 * DAY],
    ['*.shop.example.com', 'issuing'],
    ['blog.example.com', 'waiting'],
  ] as const).map(([domain, state, left]) => [domain, { domain, state, ...(left && { expires: now() + left }), checked: now() - 40 }]),
)

type Hooks = { emit: (server: string, event: string, data: unknown) => void; admin: () => boolean; user: () => string; sees: (server: string) => boolean }

const usesOf = (refs: Ref[]) => [...new Set(refs.flatMap((r) => r.service_id ?? []))]
function shown(a: App, full: boolean): DeployApp {
  const changes = changesOf(a)
  const refs = refsOf(a.project_id, a.env)
  const { id, server_id, project_id, name, slug, image, status, current, latest, x, y } = a
  return {
    id, server_id, project_id, name, slug, image, status, exit_code: null, failing: status === 'failing' ? a.failing : null, current, latest, x, y, domains: a.settings.domains, domain_states: a.settings.domains.flatMap((d) => domainStates[d] ?? []), volumes: a.settings.volumes.map((v) => v.name), uses: usesOf(refs),
    managed: a.managed ?? null,
    config: full
      ? { ...a.settings, tag: a.tag, env_keys: Object.keys(a.env).sort(), file_paths: Object.keys(a.files).sort(), token: a.token, refs, changes, pending: changes.length > 0, address: status === 'running' ? `172.18.0.${apps.indexOf(a) + 2}` : null }
      : null,
  }
}
const shownExternal = ({ env, ...e }: Ext, full: boolean): External => ({ ...e, status: e.container ? (e.container === 'gone' ? 'down' : 'running') : 'unknown', uses: usesOf(refsOf(e.project_id, env)), env_keys: full ? Object.keys(env).sort() : [], refs: full ? refsOf(e.project_id, env) : [] })
const shownProject = (p: Proj, full: boolean): Project => ({
  id: p.id, server_id: p.server_id, name: p.name, is_shared: false, isolated: p.isolated, linked: [], shared: full ? { keys: Object.keys(p.shared).sort(), refs: refsOf(p.id, p.shared) } : null,
  apps: apps.filter((a) => a.project_id === p.id).map((a) => shown(a, full)), externals: externals.filter((e) => e.project_id === p.id).map((e) => shownExternal(e, full)),
})

export function deployMock(hooks: Hooks) {
  const changed = (a: App) => hooks.emit(a.server_id, 'deploy', { server_id: a.server_id, app: shown(a, false) })
  const moved = (id: string) => hooks.emit(projectOf(id).server_id, 'project', { server_id: projectOf(id).server_id, project_id: id })

  async function run(a: App, d: Deploy) {
    while (a.deploys.some((x) => x !== d && x.status === 'running')) await wait(300)
    while (!deployers.get(a.server_id)?.connected) await wait(1000)
    if (d.status !== 'queued') return
    Object.assign(d, { status: 'running', started_at: now() })
    const end = (status: Deploy['status'], message: string, over: Partial<Deploy> = {}) => {
      Object.assign(d, { status, message, step: null, finished_at: now(), ...over })
      changed(a)
    }
    if (d.kind !== 'deploy' && d.kind !== 'rollback') {
      changed(a)
      await wait(2000)
      if (d.kind === 'remove') apps = apps.filter((x) => x !== a)
      else a.status = d.kind === 'stop' ? 'stopped' : 'running'
      return end('succeeded', { stop: 'Stopped.', start: 'Started.', restart: 'Restarted.' }[d.kind as string] ?? '')
    }
    const old = a.current
    const making = { ...configOf(a), tag: d.tag, filled: filled(a), isolated: projectOf(a.project_id).isolated }
    for (const step of ['pulling', 'starting', 'checking', 'switching'] as const) {
      d.step = step
      changed(a)
      await wait(d.tag.includes('slow') ? 60_000 : step === 'switching' ? 1200 : 2700)
      if (step === 'checking' && d.tag.includes('bad')) {
        return end('failed', `The new version did not pass its health check: ${a.settings.health_path ?? 'the port'} did not answer for ${a.settings.health_secs} seconds. ${old ? `${old.tag} still serves, visitors noticed nothing.` : 'Nothing serves yet.'}`)
      }
      if (step === 'switching') [a.current, a.status, a.served] = [d, 'running', making]
    }
    end('succeeded', `${d.tag} serves now.`, { can_roll_back: true, digest: `sha256:${'1b'.repeat(32)}`, warnings: d.tag.includes('warn') ? ['http://shop.example.com does not point at this server, so it has no certificate yet.'] : [] })
  }

  function add(a: App, kind: Deploy['kind'], tag: string, by: string): Deploy {
    for (const x of a.deploys) if (x.status === 'queued') Object.assign(x, { status: 'superseded', message: `${tag} came before this one started.` })
    const d = deploy(tag, 0, { kind, by, status: 'queued', digest: null, message: '', started_at: null, finished_at: null, can_roll_back: false })
    d.created_at = clock = Math.max(now(), clock + 1)
    a.deploys.unshift(d)
    a.latest = d
    if (kind === 'deploy') a.tag = tag
    changed(a)
    run(a, d)
    return { ...d }
  }
  setTimeout(() => add(web, 'deploy', 'v2.4.1-slow', 'GitHub Actions'), 500)

  const brokenIn = (a: App) => refsOf(a.project_id, a.env).find((r) => r.broken) ?? Object.keys(a.env).find((k) => fill(a.project_id, a.env[k]!) === undefined)
  const refused = (a: App): Response | null => {
    const bad = brokenIn(a)
    if (a.latest?.kind === 'remove') return fail(409, 'being_removed', `${a.name} is being removed. Wait until that is done.`)
    if (!a.tag) return fail(400, 'no_tag', `Choose a version of ${a.name} first.`)
    return bad ? fail(409, 'broken_reference', typeof bad === 'string' ? `${bad} of ${a.name} refers to itself.` : `${bad.key} of ${a.name} uses \${${bad.service}.${bad.target}}, which does not exist.`) : null
  }

  function logs(a: App) {
    let timer: Timer
    let n = 0
    const line = () => `${new Date().toISOString()} \x1b[32minfo\x1b[0m ${a.name} request ${++n} GET /items/${n % 97} 200 ${(n * 7) % 90} ms${n % 40 ? '' : ` ${'a-long-word-without-a-break-'.repeat(12)}`}`
    const stream = new ReadableStream({
      start(c) {
        const send = (event: string, data: unknown) => c.enqueue(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`)
        if (a.status !== 'running' && a.status !== 'failing') {
          send('end', a.status === 'stopped' ? 'The app is stopped.' : 'The app does not run.')
          return
        }
        send('log', Array.from({ length: 500 }, line))
        timer = setInterval(() => send('log', Array.from({ length: 1 + (n % 3) }, line)), 150)
      },
      cancel: () => clearInterval(timer),
    })
    return new Response(stream, { headers: { 'Content-Type': 'text/event-stream' } })
  }

  /** GitHub Actions has no session. */
  async function ci(req: Request, url: URL, body: any): Promise<Response | null> {
    const [, id] = url.pathname.match(/^\/api\/ci\/deploy(?:\/([^/]+))?$/) ?? [null]
    if (!url.pathname.startsWith('/api/ci/deploy')) return null
    if (req.headers.get('authorization') !== 'Bearer tmd_mock') return fail(401, 'unauthorized', 'The deploy token is wrong or ended. Make a new one on the page of the app.')
    const answer = (d: Deploy) => ({ id: d.id, status: d.status, finished: !['queued', 'running'].includes(d.status), message: d.message })
    if (!id) {
      const same = api.deploys.find((d) => d.tag === body.tag && ['queued', 'running'].includes(d.status))
      return Response.json(answer(same ?? add(api, 'deploy', String(body.tag), 'GitHub Actions')), { status: 202 })
    }
    const d = api.deploys.find((x) => x.id === id)
    if (!d) return fail(404, 'not_found', 'This deploy does not exist.')
    for (let i = 0; i < Number(url.searchParams.get('wait') ?? 0) * 4 && !answer(d).finished; i++) await wait(250)
    return Response.json(answer(d))
  }

  const only = () => fail(403, 'admin_only', 'Only an admin can do this.')
  const change = (have: Env, body: any): Env => Object.fromEntries(Object.entries({ ...have, ...(body.set as Env) }).filter(([k]) => !body.remove.includes(k)))
  const usersOf = (project: string, name: string) => [...apps, ...externals].filter((s) => s.project_id === project && s.name !== name && refsOf(project, s.env).some((r) => r.service === name)).map((s) => s.name)
  const inUse = (project: string, name: string) => {
    const users = usersOf(project, name)
    return users.length ? fail(409, 'in_use', `${users.join(', ')} ${users.length > 1 ? 'use' : 'uses'} variables of ${name}. Change that first.`) : null
  }
  function rename(project: string, from: string, to: string): Response | null {
    if (to === from) return null
    if (to === 'shared' || serviceOf(project, to)) return fail(409, 'name_taken', `This project has a service with the name ${to} already.`)
    const all = [projectOf(project).shared, ...[...apps, ...externals].filter((s) => s.project_id === project).map((s) => s.env)]
    for (const env of all) for (const k in env) env[k] = env[k]!.replaceAll(`\${${from}.`, `\${${to}.`)
    return null
  }

  const VALUE = /^(\$\{[a-z0-9.-]+\.\w+\})+$/
  const vars = (env: Env) => Object.entries(env).map(([key, value]) => ({ key, ...(VALUE.test(value) && { value }) }))
  const fileOf = (p: Proj): ProjectFile => ({
    temuku: 1, name: p.name, isolated: p.isolated, shared: vars(p.shared),
    services: [
      ...apps.filter((a) => a.project_id === p.id).map((a) => (a.managed ? { name: a.name, kind: a.managed } : { name: a.name, kind: 'app' as const, image: a.image, tag: a.tag, config: a.settings, env: vars(a.env), files: Object.keys(a.files) })),
      ...externals.filter((e) => e.project_id === p.id).map((e) => ({ name: e.name, kind: 'external' as const, icon: e.icon, container: e.container, env: vars(e.env) })),
    ],
  })
  /** Adds and updates, never deletes. Answers what still has no value. */
  function take(p: Proj, file: any): string[] {
    const missing: string[] = []
    const fillEnv = (of: string, env: Env, list: { key: string; value?: string }[] = []) => list.forEach(({ key, value }) => (value !== undefined ? (env[key] = value) : key in env || missing.push(`${of}.${key}`)))
    p.isolated = file.isolated ?? p.isolated
    fillEnv('shared', p.shared, file.shared)
    for (const s of file.services) {
      let known: App | Ext | undefined = serviceOf(p.id, s.name)
      if (s.kind === 'external') {
        if (!known) externals.push((known = { id: `ext_${++last}`, project_id: p.id, name: s.name, icon: s.icon, container: s.container, x: 0, y: 0, env: {} }))
      } else if (!known) {
        const [kind, image, tag] = MANAGED_IMAGES[s.kind] ?? []
        const a = app(p.id, s.name, [0, 0], 'new', tag ?? s.tag, s.config ?? {}, kind ? managedEnv(kind) : {}, [], { image: image ?? s.image, managed: kind })
        a.id = `app_${++last}`
        known = a
      } else if ('settings' in known && s.kind === 'app') Object.assign(known, { image: s.image, tag: s.tag, settings: { ...known.settings, ...s.config } })
      fillEnv(s.name, known.env, s.env)
      for (const path of s.files ?? []) if (!('files' in known && path in known.files)) missing.push(`${s.name}.${path}`)
    }
    return missing
  }

  async function projectRoute(req: Request, url: URL, body: any): Promise<Response | null> {
    const [, id, sub] = url.pathname.match(/^\/api\/projects(?:\/([^/]+))?(?:\/(.+))?$/) ?? [null]
    if (!url.pathname.startsWith('/api/projects') || process.env.OLD) return null
    const admin = hooks.admin()
    if (!id) {
      if (req.method === 'GET') {
        return Response.json(projects.filter((p) => hooks.sees(p.server_id)).map((p): ProjectSummary => {
          const { apps, externals } = shownProject(p, true)
          return {
            id: p.id, server_id: p.server_id, name: p.name, is_shared: false, isolated: p.isolated, services: [...apps.map((a) => ({ id: a.id, name: a.name, icon: 'app', image: a.image, status: a.status })), ...externals.map((e) => ({ id: e.id, name: e.name, icon: e.icon as string, status: e.status as string }))],
            pending: apps.filter((a) => a.config!.pending).length, last_deploy: apps.map((a) => a.latest?.created_at ?? 0).sort((a, b) => b - a)[0] || null,
          }
        }))
      }
      if (!admin) return only()
      if (!deployers.has(body.server_id)) return fail(409, 'no_deployer', 'This server has no deployer yet. Install it first.')
      if (projects.some((p) => p.server_id === body.server_id && p.name === body.name)) return fail(409, 'name_taken', 'This server has a project with this name already.')
      const p: Proj = { id: `prj_${++last}`, server_id: body.server_id, name: body.name, shared: {}, isolated: true }
      projects.push(p)
      moved(p.id)
      return Response.json(shownProject(p, true))
    }
    if (id === 'file') {
      if (!admin) return only()
      if (projects.some((p) => p.server_id === body.server_id && p.name === body.file.name)) return fail(409, 'name_taken', 'This server has a project with this name already.')
      const p: Proj = { id: `prj_${++last}`, server_id: body.server_id, name: body.file.name, shared: {}, isolated: true }
      projects.push(p)
      const missing = take(p, body.file)
      moved(p.id)
      return Response.json({ ...shownProject(p, true), missing })
    }
    if (id === 'externals') {
      const [external, what] = sub!.split('/')
      const e = externals.find((x) => x.id === external)
      if (!admin) return only()
      if (!e) return fail(404, 'not_found', 'This service does not exist. It may have been deleted.')
      if (req.method === 'GET' && what === 'env') return Response.json({ env: e.env })
      if (req.method === 'DELETE') {
        const used = inUse(e.project_id, e.name)
        if (used) return used
        externals = externals.filter((x) => x !== e)
        return moved(e.project_id), none()
      }
      if (what === 'env') e.env = change(e.env, body)
      else {
        const taken = body.name && rename(e.project_id, e.name, body.name)
        if (taken) return taken
        Object.assign(e, body)
      }
      moved(e.project_id)
      return Response.json(shownExternal(e, true))
    }
    const p = projects.find((x) => x.id === id && hooks.sees(x.server_id))
    if (!p) return fail(404, 'not_found', 'This project does not exist. It may have been deleted.')
    const own = () => apps.filter((a) => a.project_id === p.id)
    if (req.method === 'GET' && sub === 'shared/env') return admin ? Response.json({ env: p.shared }) : only()
    if (req.method === 'GET' && sub === 'file') return admin ? Response.json(fileOf(p)) : only()
    if (req.method === 'GET') return Response.json(shownProject(p, admin))
    if (!admin) return only()
    if (sub === 'file') {
      const missing = take(p, body)
      moved(p.id)
      return Response.json({ ...shownProject(p, true), missing })
    }
    if (!sub && req.method === 'DELETE') {
      if (own().length) return fail(409, 'has_apps', 'Delete the apps of this project first.')
      if (body.name !== p.name) return fail(400, 'wrong_name', 'This is not the name of the project.')
      moved(p.id)
      externals = externals.filter((e) => e.project_id !== p.id)
      return (projects = projects.filter((x) => x !== p)), none()
    }
    if (!sub) {
      if (body.name !== undefined) {
        if (projects.some((x) => x !== p && x.server_id === p.server_id && x.name === body.name)) return fail(409, 'name_taken', 'This server has a project with this name already.')
        p.name = body.name
      }
      if (body.isolated !== undefined) p.isolated = body.isolated
    } else if (sub === 'shared') p.shared = change(p.shared, body)
    else if (sub === 'layout') {
      for (const { id, x, y } of body.services) Object.assign([...apps, ...externals].find((s) => s.id === id) ?? {}, { x, y })
      return none()
    } else if (sub === 'apps') {
      const { name, image, tag = null, x = 0, y = 0, ...settings } = body
      if (name === 'shared' || serviceOf(p.id, name)) return fail(409, 'name_taken', `This project has a service with the name ${name} already.`)
      if (body.managed) {
        const [kind, image, tag] = MANAGED_IMAGES[body.managed]!
        const a = app(p.id, name, [x, y], 'new', tag, { volumes: [{ name: 'data', path: kind === 'postgres' ? '/var/lib/postgresql' : '/data' }] }, managedEnv(kind), [], { image, managed: kind })
        a.id = `app_${++last}`
        return changed(a), Response.json(shown(a, true))
      }
      const allowed = deployers.get(p.server_id)!.images
      if (!allowed.some((i) => i === image || (i.endsWith('*') && image.startsWith(i.slice(0, -1))))) return fail(400, 'invalid_image', 'This server does not take that image. Add it to TEMUKU_IMAGES on the server.')
      const a = app(p.id, name, [x, y], 'new', tag, { memory_mb: 512, ...settings }, {}, [], { image })
      a.id = `app_${++last}`
      return changed(a), Response.json(shown(a, true))
    } else if (sub === 'externals') {
      if (body.name === 'shared' || serviceOf(p.id, body.name)) return fail(409, 'name_taken', `This project has a service with the name ${body.name} already.`)
      const e: Ext = { id: `ext_${++last}`, project_id: p.id, name: body.name, icon: body.icon as ExternalIcon, container: body.container ?? null, x: body.x ?? 0, y: body.y ?? 0, env: {} }
      externals.push(e)
      return moved(p.id), Response.json(shownExternal(e, true))
    } else if (sub === 'apply') {
      const todo = own().filter((a) => (body.apps ? body.apps.includes(a.id) : changesOf(a).length))
      for (const a of todo) {
        const no = refused(a)
        if (no) return no
      }
      return Response.json(todo.map((a) => add(a, 'deploy', a.tag!, hooks.user())), { status: 202 })
    } else if (sub === 'discard') {
      for (const a of own().filter((a) => (body.apps ? body.apps.includes(a.id) : changesOf(a).length))) {
        if (!a.served) {
          if (body.apps) return fail(409, 'not_deployed', `${a.name} was never deployed, so there is nothing to go back to.`)
          continue
        }
        const { filled: _, isolated: __, ...config } = structuredClone(a.served)
        Object.assign(a, config)
      }
    } else return null
    moved(p.id)
    return Response.json(shownProject(p, true))
  }

  /** Null for everything that has nothing to do with deploys. Callers checked the session. */
  async function route(req: Request, url: URL, body: any): Promise<Response | null> {
    const admin = hooks.admin()
    const [, server, what] = url.pathname.match(/^\/api\/servers\/([^/]+)\/(deployer|deploy)$/) ?? []
    if (process.env.OLD) return null
    if (server && what && hooks.sees(server)) {
      if (what === 'deployer') {
        if (!admin) return only()
        if (req.method === 'DELETE') return deployers.delete(server), none()
        deployers.set(server, { connected: false, version: null, outdated: false, last_seen: null, images: [], ...deployers.get(server) })
        setTimeout(() => {
          deployers.set(server, { connected: true, version: '0.6.0', outdated: false, last_seen: now(), images: ['ghcr.io/acme/*'] })
          for (const a of apps) if (a.server_id === server && a.status === 'unknown') (a.status = 'running'), changed(a)
        }, 9000)
        return Response.json({ install_command: `(echo temuku_token=tmr_mock_${server}; curl -fsSL https://temuku.example.com/install-deployer.sh) | sudo sh -s -- --hub https://temuku.example.com` })
      }
      const found = deployers.get(server) ?? null
      if (found?.connected) found.last_seen = now()
      return Response.json({ deployer: found && { ...found, images: admin ? found.images : [] }, apps: apps.filter((a) => a.server_id === server).map((a) => shown(a, admin)) } satisfies DeployOverview)
    }
    const project = await projectRoute(req, url, body)
    if (project) return project
    const [, checkOf] = url.pathname.match(/^\/api\/deploy\/apps\/([^/]+)\/domains\/check$/) ?? []
    if (checkOf && req.method === 'POST') {
      const a = apps.find((x) => x.id === checkOf && hooks.sees(x.server_id))
      if (!a) return fail(404, 'not_found', 'This app does not exist. It may have been deleted.')
      // As a deployer would: a moment later, the domains come back looked at.
      setTimeout(() => (a.settings.domains.forEach((d) => domainStates[d] && (domainStates[d].checked = now())), changed(a)), 1500)
      return new Response(null, { status: 202 })
    }
    const [, cloudflareOf] = url.pathname.match(/^\/api\/deploy\/apps\/([^/]+)\/domains\/cloudflare$/) ?? []
    if (cloudflareOf && req.method === 'POST') {
      // The blog stands for a name that already has another record.
      if (String(body.domain).startsWith('blog.')) return fail(409, 'dns_record_exists', `${body.domain} already has CNAME elsewhere.example.net in Cloudflare. Temuku leaves it as it is: change it there.`)
      return Response.json({ added: 1 })
    }
    const [, cronOf, runNow] = url.pathname.match(/^\/api\/deploy\/apps\/([^/]+)\/cron(?:\/([^/]+)\/run)?$/) ?? []
    if (cronOf) {
      const a = apps.find((x) => x.id === cronOf && hooks.sees(x.server_id))
      if (!a) return fail(404, 'not_found', 'This app does not exist. It may have been deleted.')
      if (!admin) return only()
      if (runNow) return new Response(null, { status: 202 })
      const hour = Math.ceil(now() / 3600) * 3600
      return Response.json(a.settings.cron.map((j) => ({ name: j.name, next: [hour, hour + 3600, hour + 7200], runs: [] })))
    }
    const [, told, whatOf] = url.pathname.match(/^\/api\/deploy\/apps\/([^/]+)\/(.+)$/) ?? []
    const teller = apps.find((x) => x.id === told && hooks.sees(x.server_id))
    const answer = teller && serviceMock(req, url, teller, whatOf!, body, admin, hooks.user())
    if (answer) return answer
    const [, id, sub] = url.pathname.match(/^\/api\/deploy\/apps\/([^/]+)(?:\/(\w+))?$/) ?? []
    if (!id) return null
    const a = apps.find((x) => x.id === id && hooks.sees(x.server_id))
    if (!a) return fail(404, 'not_found', 'This app does not exist. It may have been deleted.')
    if (req.method === 'GET' && !sub) return Response.json(shown(a, admin))
    if (req.method === 'GET' && sub === 'deploys') {
      const from = url.searchParams.has('before') ? a.deploys.findIndex((d) => d.id === url.searchParams.get('before')) + 1 : 0
      return Response.json(a.deploys.slice(from, from + 10))
    }
    if (!admin) return only()
    if (req.method === 'GET' && sub === 'env') return Response.json({ env: a.env })
    if (sub === 'logs') return logs(a)
    if (sub === 'deploys') {
      const old = a.deploys.find((d) => d.id === body.rollback_to)
      // As on the hub, the saved tag becomes that of the version that comes back.
      if (old) return (a.tag = old.tag), Response.json(add(a, 'rollback', old.tag, hooks.user()), { status: 202 })
      a.tag = body.tag
      return refused(a) ?? Response.json(add(a, 'deploy', body.tag, hooks.user()), { status: 202 })
    }
    if (sub === 'action') {
      if (a.latest?.status === 'queued') return fail(409, 'deploy_waiting', 'A deploy of this app waits. Let it finish first.')
      return Response.json(add(a, body.action, a.current!.tag, hooks.user()), { status: 202 })
    }
    // The mock has no other project with a database of its own.
    if (sub === 'tenants') return Response.json([])
    if (sub === 'password') {
      a.env = managedEnv(a.managed!)
      const deploy = a.current ? add(a, 'deploy', a.tag!, hooks.user()) : null
      changed(a)
      return Response.json({ deploy, users: usersOf(a.project_id, a.name) })
    }
    if (sub === 'token') {
      a.token = req.method === 'DELETE' ? null : { expires_at: now() + body.days * 86400, last_used: null }
      changed(a)
      return req.method === 'DELETE' ? none() : Response.json({ token: `tmd_${'mock'.repeat(10)}`, expires_at: a.token!.expires_at })
    }
    if (req.method === 'DELETE') {
      if (body.name !== a.name) return fail(400, 'wrong_name', 'This is not the name of the app.')
      const used = inUse(a.project_id, a.name)
      if (used) return used
      if (!deployers.get(a.server_id)!.connected) return fail(409, 'deployer_offline', 'The deployer is offline, so the app cannot be removed now.')
      add(a, 'remove', a.current?.tag ?? '', hooks.user())
      await wait(2500)
      return none()
    }
    if (sub === 'env') a.env = change(a.env, body)
    else if (sub === 'files') a.files = change(a.files, { set: Object.fromEntries(body.set.map((f: { path: string; content: string }) => [f.path, f.content])), remove: body.remove })
    else {
      const { name, image, tag, ...settings } = body
      if (settings.port === 666) return fail(400, 'invalid_port', 'This port is not allowed.')
      const taken = name && rename(a.project_id, a.name, name)
      if (taken) return taken
      if (name) a.name = name
      if (image) a.image = image
      if (tag !== undefined) a.tag = tag
      Object.assign(a.settings, settings)
    }
    changed(a)
    moved(a.project_id)
    return Response.json(shown(a, true))
  }

  const stamp = (id: string) => JSON.stringify(apps.filter((a) => a.id === id).map((a) => ({ ...configOf(a), tag: null })))
  /** What an approved proposal changes. Of the settings only those that the mock proposes. */
  function apply(p: Proposal) {
    const of = (what: string) => p.changes.find((c) => c.what === what)?.after
    const a = apps.find((x) => x.id === p.app_id) ?? app(p.project_id, p.title.split('/')[1]!, [420, 240], 'new', of('tag') ?? null, { port: Number(of('port')) || null }, {}, [])
    for (const { what, after } of p.changes) {
      const [, kind, key = ''] = what.match(/^(env|file):(.+)$/) ?? []
      const all = kind === 'env' ? a.env : a.files
      if (kind && after === null) delete all[key]
      else if (kind) all[key] = after!
      else if (what === 'image') a.image = after!
      else if (what === 'domains' || what === 'blocked_paths') a.settings[what] = after?.split(', ') ?? []
      else if (what === 'memory_mb' || what === 'drain_secs') Object.assign(a.settings, { [what]: after && Number(after) })
    }
    changed(a)
    moved(a.project_id)
  }
  return { ci, route, stamp, apply }
}
