// What one service of mock.ts tells: its requests, its stored log and its backups. See mock-deploy.ts for the services.
// METRICS=0 has a proxy without metrics. The second copy of the newest backup of a volume failed, and one Redis backup did too.
import type { BackupRun, Backups, LogPage, Managed, Traffic, TrafficPoint } from './src/types'

type App = { id: string; name: string; managed?: Managed; settings: { domains: string[]; volumes: { name: string }[] } }
const now = () => Math.floor(Date.now() / 1000)
const fail = (status: number, code: string, message: string) => Response.json({ error: { code, message } }, { status })
const missing = () => fail(404, 'not_found', 'This backup does not exist. It may have been deleted.')

function traffic(a: App, range: string): Traffic {
  if (process.env.METRICS === '0') return { metrics: false, points: [] }
  if (!a.settings.domains.length) return { metrics: true, points: [] }
  const [step, n] = range === '24h' ? [60, 1440] : [3600, range === '7d' ? 168 : 720]
  const end = Math.floor(now() / step) * step
  return {
    metrics: true,
    points: Array.from({ length: n }, (_, i): TrafficPoint => {
      const wave = 1 + Math.sin(i / (n / 12)) * 0.6 + ((i * 7919) % 13) / 40
      // The blog has a visitor now and then only.
      const requests = a.name === 'site' ? Number(i % 47 === 5) : Math.round(wave * step * 0.7)
      if (!requests) return { t: end - (n - i) * step, requests, client_errors: 0, server_errors: 0, p50: null, p95: null }
      const slow = i > n * 0.7 && i < n * 0.73
      return { t: end - (n - i) * step, requests, client_errors: Math.round(requests * 0.02), server_errors: slow ? Math.round(requests * 0.12) : 0, p50: Math.round(38 + 12 * wave), p95: Math.round((slow ? 1900 : 160) * wave) }
    }),
  }
}

/** One line each 20 seconds for 7 days, made from its number, so that every page fits the one before. */
function history(a: App, q: URLSearchParams): LogPage {
  const [text, limit] = [(q.get('text') ?? '').toLowerCase(), Number(q.get('limit') ?? 200)]
  const [from, before] = [Number(q.get('from') ?? 0), Number(q.get('before') ?? Date.now() + 1)]
  const first = Date.now() - 7 * 86400_000
  const lines: LogPage['lines'] = []
  for (let i = Math.floor((before - 1) / 20_000); ; i--) {
    const at = i * 20_000 + (i % 997)
    if (at >= before) continue
    if (at < Math.max(from, first)) return { lines, more: false }
    const line = i % 180 === 0 ? `\x1b[31merror\x1b[0m ${a.name} payment 4${i % 997} failed: timeout after 30 s ${'at-a-long-path-without-a-break/'.repeat(5)}` : `info ${a.name} GET /items/${i % 97} 200 ${(i * 7) % 90} ms`
    if (!line.toLowerCase().includes(text)) continue
    if (lines.length === limit) return { lines, more: true }
    lines.push({ at, text: line })
  }
}

const RUNS = new Map<string, Backups>()
function backupsOf(a: App): Backups {
  const known = RUNS.get(a.id)
  if (known) return known
  const file = (database: string, asset: string, bytes: number, over = {}) => ({ database, asset, bytes, ...over })
  const copy_error = 'The bucket did not take the file: 403 AccessDenied.'
  const databases = (i: number): BackupRun['databases'] =>
    a.managed === 'postgres' ? [file('postgres', 'postgres.dump.age', 81_000), file('shop', 'shop.dump.age', 48_300_000, i === 1 ? { copy_error } : {}), file('globals', 'globals.sql.age', 2_100)]
    : a.managed === 'redis' ? [i === 1 ? { database: 'redis', bytes: 0, error: 'Redis did not write its file within 60 seconds.' } : file('redis', 'dump.rdb.age', 3_400_000)]
    : a.settings.volumes.map((v) => file(v.name, `${v.name}.tar.gz.age`, 212_000_000, i === 0 ? { copy_error } : {}))
  const run = (i: number): BackupRun => {
    const list = databases(i)
    const error = list.find((d) => d.error)
    const started = now() - i * 6 * 3600 - 4000
    return { id: `run_${a.id}_${i}`, kind: 'backup', started, ended: started + 40, outcome: error ? 'failed' : 'ok', message: error ? `${error.database}: ${error.error}` : '', tag: `mock-${i}`, by: i === 2 ? 'admin' : null, databases: list }
  }
  const made: Backups = {
    available: true, repository: 'mock/backups', on: true, hours: 6, keep: 14, next: now() + 2 * 3600, runs: Array.from({ length: 5 }, (_, i) => run(i)),
    test: a.managed === 'postgres' ? { ...run(3), kind: 'test', outcome: 'ok' } : null, restored: [], targets: a.managed === 'postgres' ? { shop: 'shop_restored_20261230' } : {},
  }
  RUNS.set(a.id, made)
  return made
}

function backups(req: Request, a: App, sub: string | undefined, body: any, user: string): Response {
  const b = backupsOf(a)
  if (req.method === 'GET') return Response.json(b)
  if (req.method === 'PATCH') {
    if (body.hours && ![1, 6, 12, 24].includes(body.hours)) return fail(400, 'invalid_hours', 'Choose 1, 6, 12 or 24 hours.')
    Object.assign(b, body, { next: (body.on ?? b.on) ? now() + (body.hours ?? b.hours) * 3600 : null })
    return Response.json(b)
  }
  const from = b.runs.find((r) => r.id === body.run)
  if (sub === 'restore-volume') {
    if (!from?.databases.some((d) => d.database === body.volume && !d.error)) return missing()
    if (body.name !== a.name) return fail(400, 'wrong_name', 'This is not the name of the app.')
  }
  const kind = sub ? 'restore' : 'backup'
  const one = kind === 'backup' ? b.runs.find((r) => r.kind === 'backup')!.databases.map(({ copy_error: _, error: __, ...d }) => d) : [{ database: body.volume ?? body.database, bytes: 0, tables: 1204 }]
  const made: BackupRun = { id: `run_${Date.now()}`, kind, started: now(), ended: null, outcome: 'running', message: '', tag: 'mock-now', by: user, databases: [] }
  b.runs.unshift(made)
  setTimeout(() => Object.assign(made, { ended: now(), outcome: 'ok', databases: one }), 3000)
  return Response.json(made, { status: 202 })
}

/** Null for everything else. Callers checked the session and found the app. */
export function serviceMock(req: Request, url: URL, a: App, what: string, body: any, admin: boolean, user: string): Response | null {
  if (what === 'traffic') return Response.json(traffic(a, url.searchParams.get('range') ?? '24h'))
  if (!/^(logs\/history|backups(\/.+)?)$/.test(what)) return null
  if (!admin) return fail(403, 'admin_only', 'Only an admin can do this.')
  if (what === 'logs/history') return process.env.DEPLOYER === 'outdated' ? fail(409, 'deployer_outdated', 'The deployer of this server is too old to search logs. Update it first.') : Response.json(history(a, url.searchParams))
  return backups(req, a, what.split('/')[1], body, user)
}
