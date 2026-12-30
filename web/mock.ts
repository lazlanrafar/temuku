// Fake hub for UI work: `bun mock.ts`, then `bun run dev`, or open http://127.0.0.1:8099 for the built app.
// PORT changes the port; then start the dev server with HUB=http://127.0.0.1:PORT.
// MANY=1 adds nine servers, EMPTY=1 has none.
// SETUP=1 shows the first run, LOGIN=1 starts logged out, ROLE=viewer starts as a viewer.
// Login: "admin", "viewer" or "empty" (a viewer without servers), password "mock-password", code 123456 once two-step login is on.
// Projects and deploys: see mock-deploy.ts. Connections and proposals of AI agents: see mock-agents.ts.
// Unused links: /welcome#mock-link (invitation) and /welcome#mock-reset (password reset).
import { join, normalize } from 'node:path'
import { agentsMock } from './mock-agents'
import { deployMock } from './mock-deploy'
import { visible } from './src/access'
import type { AlertEvent, AlertKind, AuditEntry, BackupSettings, BucketSettings, DiskItem, Group, Growth, Report, ServerDetail, ServerGroup, ServerSummary, Settings, User, WatchedApp } from './src/types'

const GB = 1024 ** 3
const MB = 1024 ** 2
const now = () => Math.floor(Date.now() / 1000)
const thresholds = { cpu: 90, mem: 90, disk: 85, offline_secs: 120 }
let setup = !!process.env.SETUP
const account = (id: string, username: string, over: Partial<User> = {}): User => ({ id, username, email: null, role: 'viewer', status: 'active', totp_enabled: false, group_ids: [], server_ids: [], link_expires_at: null, ...over })
let users: User[] = setup ? [] : [
  account('usr_admin', 'admin', { role: 'admin', email: 'admin@example.com' }),
  account('usr_viewer', 'viewer', { email: 'viewer@example.com', group_ids: ['grp_shop'], server_ids: ['srv_c'] }),
  account('usr_empty', 'empty'),
  account('usr_new', 'new-person', { status: 'invited', group_ids: ['grp_shop'], link_expires_at: now() + 6 * 86400 }),
  account('usr_late', 'late-person', { status: 'invited', link_expires_at: now() - 3600 }),
]
let serverGroups: Omit<ServerGroup, 'user_ids'>[] = setup ? [] : [{ id: 'grp_shop', name: 'Shop', server_ids: ['srv_a', 'srv_b'] }, { id: 'grp_spare', name: 'Spare', server_ids: [] }]
const links = new Map([['mock-link', 'usr_new'], ['mock-reset', 'usr_viewer']])
const passwords = new Map<string, string>()
const passwordOf = (u: User) => passwords.get(u.id) ?? 'mock-password'
// One session for every browser: this is a mock.
let meId: string | null = setup || process.env.LOGIN ? null : process.env.ROLE === 'viewer' ? 'usr_viewer' : 'usr_admin'
const me = () => users.find((u) => u.id === meId)
const groupList = (): ServerGroup[] => serverGroups.map((x) => ({ ...x, user_ids: users.filter((u) => u.group_ids.includes(x.id)).map((u) => u.id) })).sort((a, b) => a.name.localeCompare(b.name))
const sees = (id: string) => me()?.role === 'admin' || (!!me() && visible(me()!, groupList()).has(id))
const randomId = (prefix: string) => `${prefix}_${Math.random().toString(36).slice(2, 8)}`
let settings: Settings = { telegram_token_set: false, telegram_chat_id: '', ping_url: '', webhook_set: false, muted_until: null, cloudflare_set: false }
let backups: BackupSettings = { set: false, repository: null, public_key: null, key_downloaded_at: null, key_downloaded_by: null, app: null, via_app: false,
  hub: { at: now() - 3 * 3600, ok: true, message: '', bytes: 421_888, tag: 'hub-mock', worked_at: now() - 3 * 3600 } }

let bucket: BucketSettings = { set: false, endpoint: '', region: 'auto', name: '', error: '', worked_at: null }
const audit: AuditEntry[] = Array.from({ length: 130 }, (_, i) => {
  const [by, what] = ([['admin', 'Logged in.'], ['admin', 'Changed the hub settings.'], ['', 'A login failed: wrong username or password.'], ['admin', 'Invited viewer.'], ['viewer', 'Logged in with a passkey.'], ['admin', 'Made a new agent token for web-1.'], ['admin', 'Downloaded the private key of the backups.']] as const)[i % 7]!
  return { id: `aud_${String(999 - i)}`, at: now() - 900 - i * 9000, by, address: i % 7 === 3 ? '2001:db8:85a3::8a2e:370:7334' : '198.51.100.24', what }
})

const g = (kind: Group['kind'], name: string, cpu_pct: number, mb: number, project?: string, app?: string): Group =>
  ({ kind, name, cpu_pct, mem_bytes: mb * MB, project, app })
const groups = [
  g('coolify', 'api-k8s0c4w', 12.4, 1420, 'Shop', 'api'), g('coolify', 'web-x4c8k0s', 3.1, 380, 'Shop', 'web'),
  g('coolify', 'postgres-z0k4', 4.2, 910, 'Shop', 'supabase'), g('coolify', 'kong-z0k4', 0.6, 240, 'Shop', 'supabase'),
  g('coolify', 'studio-a-very-long-container-name-z0k4-that-must-not-break-the-table', 0.1, 190, 'Shop', 'supabase'),
  g('coolify', 'blog-w0o8', 0.3, 160, 'Personal', 'blog'), g('container', 'coolify', 2.2, 410), g('container', 'coolify-proxy', 0.8, 60),
  g('coolify', 'temuku-shop-api-118', 9.1, 340, 'Temuku', 'shop-api'), g('coolify', 'temuku-shop-web-120', 2.4, 180, 'Temuku', 'shop-web'),
  ...['docker', 'ssh', 'cron', 'systemd-journald', 'temuku-agent', 'fail2ban', 'containerd', 'rsyslog', 'snapd', 'ufw', 'chrony', 'dbus', 'polkit', 'udisks2', 'getty@tty1'].map((n, i) => g('service', `${n}.service`, 1.2 / (i + 1), 140 / (i + 1))),
]
const d = (kind: DiskItem['kind'], name: string, gb: number, unused = false): DiskItem => ({ kind, name, bytes: gb * GB, unused })
const items = [
  d('image', 'ghcr.io/acme/api:9f2c1ab', 2.1), d('image', 'ghcr.io/acme/api:77d0e1c', 2.1, true), d('image', 'postgres:18', 0.6), d('image', 'ghcr.io/acme/web:1', 0.4),
  d('image', 'redis:8', 0.1), d('image', 'node:24', 1.1, true), d('image', 'traefik:v3', 0.2), d('volume', 'shop_postgres-data', 31.5), d('volume', 'old_minio', 12.2, true), d('volume', 'test_redis-data', 0.4, true), d('volume', 'odd name; reboot', 0.1, true),
  d('build_cache', 'build cache', 24.8, true), d('log', '/var/log/journal', 3.9), d('container', 'api-k8s0c4w', 0.3), d('folder', '/data/coolify/backups', 18.4), d('folder', '/home', 2.2),
]
const summary = (id: string, name: string, over: Partial<ServerSummary>): ServerSummary => ({
  id, name, status: 'online', last_seen: now(), created_at: now() - 9e6, agent_version: '1.3.3', outdated: false, cpu_pct: 24, mem_used: 4.4 * GB, mem_total: 7.75 * GB,
  disk_used: 74 * GB, disk_total: 193 * GB, top: { name: 'Shop / api', cpu_pct: 12.4, mem_bytes: 1420 * MB }, alerts: [], apps_down: [], disk_full_days: null, muted_until: null, thresholds: { ...thresholds }, ...over,
})
const empty = { cpu_pct: null, mem_used: null, mem_total: null, disk_used: null, disk_total: null, top: null, agent_version: null, last_seen: null }
const found: Record<string, string[]> = {}
let servers = [
  summary('srv_a', 'coolify-main', { addresses: ['203.0.113.7', '2001:db8::7'], public_address: '', disk_used: 171 * GB, alerts: ['disk', 'app', 'health'], apps_down: ['Shop / worker', 'nightly-report'], disk_full_days: 5.2 }),
  summary('srv_b', 'web-1', { addresses: [], public_address: '', outdated: true, agent_version: '0.0.9', cpu_pct: 92, disk_full_days: 18.4, created_at: now() - 86400, muted_until: now() + 5400 }),
  summary('srv_c', 'backup-sg', { status: 'offline', last_seen: now() - 5400, alerts: ['offline'], cpu_pct: 3 }),
]
if (process.env.EMPTY) servers = []
if (process.env.MANY) {
  const names = ['api-eu-west', 'api-us-east', 'db-primary', 'db-replica', 'build-runner-with-a-really-long-name-01', 'mail', 'cache', 'staging', 'git']
  servers.push(...names.map((name, i) => summary(`srv_m${i}`, name, { cpu_pct: 8 + i * 7, mem_used: (2 + i * 0.6) * GB, disk_used: (30 + i * 14) * GB })))
}

const report = (s: ServerSummary): Report => ({
  v: 1, agent_version: s.agent_version!, hostname: s.name, os: 'Ubuntu 24.04.3 LTS', arch: 'x86_64', kernel: '6.8.0-71-generic', uptime_secs: 3456789, cores: 4, interval_secs: 10,
  cpu_pct: s.cpu_pct!, load: [0.92, 1.1, 0.87], mem_total: s.mem_total!, mem_used: s.mem_used!, swap_total: 2 * GB, swap_used: 0.3 * GB,
  disks: [{ mount: '/', fs: 'ext4', total: s.disk_total!, used: s.disk_used! }, { mount: '/mnt/backup', fs: 'xfs', total: 100 * GB, used: 22 * GB }],
  net_rx_bps: 2e5, net_tx_bps: 9e4, groups, procs: ['postgres', 'node', 'dockerd', 'traefik', 'temuku-agent'].map((name, i) => ({ pid: 1200 + i * 317, name, cpu_pct: 9 / (i + 1), mem_bytes: (800 * MB) / (i + 1) })),
})
const apps: WatchedApp[] = [
  ...['Shop / api', 'Shop / web', 'Shop / supabase', 'Personal / blog'].map((label) => ({ key: label.replace(' / ', '/'), kind: 'coolify' as const, label, running: true, watched: true, last_seen: now(), down_since: null })),
  ...groups.filter((x) => x.kind !== 'coolify').map((x) => ({ key: x.name, kind: x.kind, label: x.name, running: true, watched: x.name === 'docker.service', last_seen: now(), down_since: null })),
  { key: 'Shop/worker', kind: 'coolify', label: 'Shop / worker', running: false, watched: true, last_seen: now() - 7900, down_since: now() - 7600 },
  { key: 'nightly-report', kind: 'container', label: 'nightly-report', running: false, watched: true, last_seen: now() - 90000, down_since: now() - 89700 },
  { key: 'queue', kind: 'container', label: 'queue', running: false, watched: true, last_seen: now() - 120, down_since: null },
]
const sortedApps = () => apps.toSorted((a, b) => Number(a.running) - Number(b.running) || a.label.localeCompare(b.label))

const event = (id: number, s: [string, string], kind: AlertKind, text: string, hours: number, minutes: number | null, subject: string | null = null): AlertEvent => ({
  id: String(id), server_id: s[0], server_name: s[1], kind, subject, message: `${s[1]}: ${text}`, opened_at: now() - hours * 3600, resolved_at: minutes === null ? null : now() - hours * 3600 + minutes * 60, muted: false,
})
const [A, B, C] = [['srv_a', 'coolify-main'], ['srv_b', 'web-1'], ['srv_c', 'backup-sg']] as [string, string][]
const events: AlertEvent[] = process.env.EMPTY ? [] : [
  event(0, C!, 'offline', 'no report for 2 minutes', 1.5, null),
  event(0, A!, 'app', 'app Shop / worker is down', 2.1, null, 'Shop / worker'),
  event(0, B!, 'cpu', 'CPU 96% used for 10 minutes (limit 90%). Largest: Shop / api', 5, 14),
  event(0, A!, 'app', 'app nightly-report is down', 25, null, 'nightly-report'),
  event(0, A!, 'health', 'shop / worker is failing: It restarted 6 times in the last 10 minutes. The last exit code was 1.', 0.4, null, 'shop/worker'),
  event(0, A!, 'domain', 'shop / web: the certificate of shop.example.com ends on 2026-12-30 and was not renewed.', 30, 95, 'shop.example.com'),
  ...Array.from({ length: 170 }, (_, i) => event(i, [A!, B!, C!][i % 3]!, (['mem', 'cpu', 'offline', 'disk_soon'] as const)[i % 4]!, ['RAM 93% used (limit 90%). Largest: Shop / api, 1.4 GB', 'CPU 97% used for 10 minutes (limit 90%)', 'no report for 2 minutes', 'SSD full in about 6 days'][i % 4]!, 27 + i * 9, 4 + i * 7)),
  event(0, A!, 'disk', 'disk 87% used (limit 85%). Largest: shop_postgres-data', 700, null),
].sort((a, b) => b.opened_at - a.opened_at).map((e, i, all) => ({ ...e, id: `a${String(all.length - i).padStart(3, '0')}`, muted: i % 7 === 5 }))

function growth(days: number): Growth {
  const c = (kind: DiskItem['kind'], name: string, gb: number, change: number, added = false) => ({ kind, name, bytes: gb * GB, change: change * GB, added })
  return { since: now() - days * 86400, items: [c('volume', 'shop_postgres-data', 31.5, days * 0.6), c('build_cache', 'build cache', 24.8, 3.9), c('image', 'ghcr.io/acme/api:9f2c1ab', 2.1, 2.1, true), c('log', '/var/log/journal', 3.9, 0.2), c('folder', '/home', 2.2, -0.4), c('image', 'ghcr.io/acme/api:old', 0, -2.1)] }
}

const spans: Record<string, number> = { '1h': 3600, '24h': 86400, '7d': 604800, '30d': 2592000 }
function history(range: string, group: boolean, seed: number) {
  const span = spans[range] ?? 86400
  const step = span / 360
  return Array.from({ length: 361 }, (_, i) => now() - span + i * step)
    .filter((_, i) => i < 200 || i > 225) // downtime
    .map((t, i) => {
      const w = Math.sin(i / (25 + seed * 3) + seed) + Math.sin(i / 7 + seed) / 3
      return group ? { t, cpu: 8 + 4 * w, mem_bytes: (900 + 120 * w) * MB } : { t, cpu: 26 + seed * 5 + 18 * w, mem: 40 + seed * 4 + 6 * w, disk: 88 - seed * 6 + i / 90, rx: (3 + 2 * w) * 1e5, tx: (1.5 + w) * 8e4 }
    })
}

const listeners = new Map<ReadableStreamDefaultController, string | null>()
const emit = (s: ServerSummary) => sees(s.id) && listeners.forEach((_, c) => c.enqueue(`event: server\ndata: ${JSON.stringify(s)}\n\n`))
setInterval(() => {
  for (const s of servers) {
    if (s.status === 'pending' && now() - s.created_at > 8) Object.assign(s, summary(s.id, s.name, { created_at: s.created_at }))
    if (s.status !== 'online') continue
    s.last_seen = now()
    s.cpu_pct = Math.min(99, Math.max(2, s.cpu_pct! + (Math.random() - 0.5) * 6))
    emit(s)
  }
}, 10_000)
setInterval(() => {
  for (const s of servers) {
    if (s.status !== 'online' || !sees(s.id)) continue
    const { id, mem_used, mem_total, disk_used, disk_total, top } = s
    const cpu_pct = Math.min(99, Math.max(2, s.cpu_pct! + (Math.random() - 0.5) * 6))
    const live = { id, cpu_pct, mem_used, mem_total, disk_used, disk_total, top }
    const full = { ...live, report: { ...report(s), interval_secs: 1, net_rx_bps: Math.round(Math.random() * 4e6), net_tx_bps: Math.round(Math.random() * 1e6) } }
    listeners.forEach((chosen, c) => c.enqueue(`event: live\ndata: ${JSON.stringify(chosen === id ? full : live)}\n\n`))
  }
}, 1000)

const deploys = deployMock({
  emit: (server, event, data) => sees(server) && listeners.forEach((_, c) => c.enqueue(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`)),
  admin: () => me()?.role === 'admin',
  user: () => me()?.username ?? '',
  sees,
})

const agents = agentsMock({
  emit: (data) => me()?.role === 'admin' && listeners.forEach((_, c) => c.enqueue(`event: proposal\ndata: ${JSON.stringify(data)}\n\n`)),
  admin: () => me()?.role === 'admin',
  user: () => me()?.username ?? '',
  stamp: deploys.stamp,
  apply: deploys.apply,
})

const fail = (status: number, code: string, message: string) => Response.json({ error: { code, message } }, { status })
const none = () => new Response(null, { status: 204 })
/** Ends the event streams, as the hub does when somebody's access changes. */
const kick = () => {
  for (const c of listeners.keys()) c.close()
  listeners.clear()
}
const taken = () => fail(409, 'username_taken', 'This username is taken. Choose another one.')
const badName = (name: unknown) => !/^[a-z0-9._-]{2,32}$/.test(String(name))
const invalidName = () => fail(400, 'invalid_username', 'A username has 2 to 32 letters, numbers, dots, dashes or underscores.')
const shortPassword = (p: unknown) => String(p ?? '').length < 10
const weak = () => fail(400, 'invalid_password', 'The password needs at least 10 characters.')
const lastAdmin = (u: User) => u.role === 'admin' && users.filter((x) => x.role === 'admin' && x.status === 'active').length < 2
const invited = (u: User) => {
  for (const [token, id] of links) if (id === u.id) links.delete(token)
  const token = randomId('mock')
  links.set(token, u.id)
  u.link_expires_at = now() + (u.status === 'invited' ? 7 : 1) * 86400
  return Response.json({ user: u, link: `http://127.0.0.1:${process.env.LINK_PORT ?? process.env.PORT ?? 8099}/welcome#${token}` })
}

function usersRoute(req: Request, url: URL, body: any): Response | null {
  const [, kind, id, sub] = url.pathname.match(/^\/api\/(users|groups)(?:\/([^/]+))?(?:\/(link))?$/) ?? []
  if (!kind) return null
  if (kind === 'groups') {
    if (!id && req.method === 'GET') return Response.json(groupList())
    const group = serverGroups.find((x) => x.id === id)
    if (id && !group) return fail(404, 'not_found', 'This group does not exist. It may have been deleted.')
    if (req.method === 'DELETE') {
      serverGroups = serverGroups.filter((x) => x !== group)
      for (const u of users) u.group_ids = u.group_ids.filter((x) => x !== id)
      return kick(), none()
    }
    if (body.name && serverGroups.some((x) => x !== group && x.name.toLowerCase() === body.name.toLowerCase())) return fail(409, 'name_taken', 'A group with this name exists already.')
    const saved = group ? Object.assign(group, body) : { id: randomId('grp'), name: body.name, server_ids: body.server_ids }
    if (!group) serverGroups.push(saved)
    kick()
    return Response.json(groupList().find((x) => x.id === saved.id))
  }
  if (!id && req.method === 'GET') return Response.json(users.toSorted((a, b) => a.username.localeCompare(b.username)))
  if (!id) {
    const username = String(body.username).toLowerCase()
    if (badName(username)) return invalidName()
    if (users.some((u) => u.username === username)) return taken()
    const u = account(randomId('usr'), username, { status: 'invited', role: body.role, group_ids: body.group_ids, server_ids: body.server_ids })
    users.push(u)
    return invited(u)
  }
  const u = users.find((x) => x.id === id)
  if (!u) return fail(404, 'not_found', 'This user does not exist. They may have been deleted.')
  if (sub) return invited(u)
  if ((req.method === 'DELETE' || body.role === 'viewer') && u.status === 'active' && lastAdmin(u)) return fail(409, 'last_admin', 'This is the last admin. Make somebody else an admin first.')
  if (req.method === 'DELETE') return (users = users.filter((x) => x !== u)), kick(), none()
  Object.assign(u, body)
  kick()
  return Response.json(u)
}

const enrolled = (server: ServerSummary) => ({ server, install_command: `(echo temuku_token=tmk_mock_${server.id}; curl -fsSL https://temuku.example.com/install.sh) | sudo sh -s -- --hub https://temuku.example.com` })

async function apiRoute(req: Request, url: URL): Promise<Response> {
  const key = `${req.method} ${url.pathname.slice(4)}`
  const body = await req.json().catch(() => ({}))
  if (key === 'GET /me') return Response.json({ setup_required: setup, authenticated: !!me(), totp_enabled: me()?.totp_enabled ?? false, version: '1.0.0', user: me() ? { id: me()!.id, username: me()!.username, email: me()!.email, role: me()!.role } : null })
  if (key === 'POST /setup') {
    if (!setup) return fail(409, 'already_set_up', 'This hub is set up already. Log in.')
    const username = String(body.username).toLowerCase()
    if (badName(username)) return invalidName()
    if (shortPassword(body.password)) return weak()
    users.push(account('usr_admin', username, { role: 'admin', email: body.email || null }))
    passwords.set('usr_admin', body.password)
    return (setup = false), (meId = 'usr_admin'), none()
  }
  if (key === 'POST /link/check' || key === 'POST /link/accept') {
    const u = users.find((x) => x.id === links.get(body.token))
    if (!u || (u.link_expires_at && u.link_expires_at < now())) return fail(400, 'invalid_link', 'This link is wrong, used or expired. Ask an admin for a new one.')
    const invite = u.status === 'invited'
    if (key.endsWith('check')) return Response.json({ kind: invite ? 'invite' : 'reset', username: u.username, email: u.email })
    if (shortPassword(body.password)) return weak()
    const username = String(body.username).toLowerCase()
    if (invite && badName(username)) return invalidName()
    if (invite && users.some((x) => x !== u && x.username === username)) return taken()
    Object.assign(u, { status: 'active', link_expires_at: null, totp_enabled: false }, invite ? { username, email: body.email || null } : {})
    passwords.set(u.id, body.password)
    links.delete(body.token)
    kick()
    return (meId = u.id), none()
  }
  if (key === 'POST /login') {
    const login = String(body.login).toLowerCase()
    const u = users.find((x) => x.status === 'active' && (x.username === login || x.email?.toLowerCase() === login))
    if (!u || body.password !== passwordOf(u)) return fail(401, 'invalid_login', 'The username or the password is wrong. Try again.')
    if (u.totp_enabled && !body.code) return fail(401, 'totp_required', 'Enter the code from your authenticator app.')
    if (u.totp_enabled && body.code !== '123456') return fail(401, 'bad_code', 'The code is wrong or expired. Try the next one.')
    return (meId = u.id), none()
  }
  const fromCi = await deploys.ci(req, url, body)
  if (fromCi) return fromCi
  const own = me()
  if (!own) return fail(401, 'unauthorized', 'Your session ended. Log in again.')
  if (key === 'POST /logout') return (meId = null), kick(), none()
  if (key === 'PATCH /me') {
    const [username, email] = [String(body.username).toLowerCase(), body.email || null]
    if (badName(username)) return invalidName()
    if (users.some((x) => x !== own && x.username === username)) return taken()
    if (email && users.some((x) => x !== own && x.email?.toLowerCase() === email.toLowerCase())) return fail(409, 'email_taken', 'Another user has this email.')
    return Object.assign(own, { username, email }), none()
  }
  if (key === 'POST /me/password') {
    if (body.current !== passwordOf(own)) return fail(400, 'invalid_password', 'The current password is wrong.')
    if (shortPassword(body.password)) return weak()
    return passwords.set(own.id, body.password), none()
  }
  if (key === 'POST /totp/start') return Response.json({ secret: 'JBSWY3DPEHPK3PXP', otpauth_url: 'otpauth://totp/Temuku?secret=JBSWY3DPEHPK3PXP&issuer=Temuku' })
  if (key === 'POST /totp/enable' || key === 'POST /totp/disable') {
    if (body.code !== '123456') return fail(401, 'bad_code', 'The code is wrong or expired. Try the next one.')
    return (own.totp_enabled = key.endsWith('enable')), none()
  }
  const deployed = await deploys.route(req, url, body)
  if (deployed) return agents.check(), deployed
  const fromAgents = agents.route(req, url, body)
  if (fromAgents) return fromAgents
  // As in the hub: what is not listed here is for admins.
  if (own.role !== 'admin' && !/^GET \/(alerts|events|servers(\/[^/]+(\/(history|apps|growth))?)?)$/.test(key)) return fail(403, 'admin_only', 'Only an admin can do this.')
  const answer = usersRoute(req, url, body)
  if (answer) return answer
  if (key === 'GET /settings') return Response.json(settings)
  if (key === 'PUT /settings') {
    settings = { ...settings, webhook_set: body.webhook_url === undefined ? settings.webhook_set : !!body.webhook_url, telegram_token_set: body.telegram_token === undefined ? settings.telegram_token_set : !!body.telegram_token, telegram_chat_id: body.telegram_chat_id, ping_url: body.ping_url }
    return Response.json(settings)
  }
  if (key === 'PUT /settings/cloudflare') {
    if (body.token === 'bad') return fail(400, 'cloudflare_token_refused', 'Cloudflare refused this token. It needs Zone Read and DNS Edit on the zones of your domains.')
    settings = { ...settings, cloudflare_set: !!body.token }
    return none()
  }
  if (key === 'POST /settings/test-telegram') return fail(502, 'telegram', 'Telegram refused the message: chat not found. Check the chat id.')
  if (key === 'POST /settings/test-webhook') return none()
  if (key === 'GET /settings/backups') return Response.json(backups)
  if (key === 'PUT /settings/backups') {
    if (!/^[\w-]+\/[\w.-]+$/.test(body.repository)) return fail(400, 'invalid_repository', 'Write the repository as owner/name, for example acme/backups.')
    if (body.repository.endsWith('/public')) return fail(400, 'public_repository', `${body.repository} is public. Backups go only to a private repository.`)
    backups = { ...backups, set: true, repository: body.repository, public_key: backups.public_key ?? 'age1mockmockmockmockmockmockmockmockmockmockmockmockmockmockmo' }
    return Response.json(backups)
  }
  if (url.pathname === '/api/settings/bucket') {
    if (req.method === 'PUT') {
      if (!/^https:\/\/[^/]+$/.test(body.endpoint)) return fail(400, 'invalid_endpoint', 'Write the endpoint as https://HOST, without a path.')
      if (body.name === 'refused') return fail(400, 'bucket_refused', 'The bucket refused the test upload: 403 AccessDenied. Check the keys and what they may do.')
      bucket = { set: true, endpoint: body.endpoint, region: body.region || 'auto', name: body.name, error: body.name === 'failing' ? '503 SlowDown: the bucket asked to slow down.' : '', worked_at: now() - 7200 }
    }
    if (req.method === 'DELETE') return (bucket = { set: false, endpoint: '', region: 'auto', name: '', error: '', worked_at: null }), none()
    return Response.json(bucket)
  }
  if (key === 'GET /audit') {
    const from = url.searchParams.has('before') ? audit.findIndex((a) => a.id === url.searchParams.get('before')) + 1 : 0
    return Response.json(audit.slice(from, from + 100))
  }
  // GitHub cannot be reached from here: open /settings?section=backups&github=created&code=x&state=y to walk the rest.
  if (key === 'POST /settings/backups/github/start') return fail(409, 'public_url_not_https', 'GitHub sends you back only to an https address. Set TEMUKU_PUBLIC_URL to one, or use a token instead.')
  if (key === 'POST /settings/backups/github/created') {
    backups = { ...backups, app: 'temuku-backups-mock' }
    return Response.json({ install_url: '/settings?section=backups&github=installed&installation_id=1&setup_action=install' })
  }
  if (key === 'POST /settings/backups/github/installed') {
    const repositories = [...['backups', 'archive', 'db-dumps', 'infra', 'notes', 'shop', 'billing', 'old-backups'].map((n) => ({ full_name: `mock/${n}`, private: true })), { full_name: 'mock/site', private: false }]
    if (body.repository) backups = { ...backups, set: true, via_app: true, repository: body.repository, public_key: backups.public_key ?? 'age1mockmockmockmockmockmockmockmockmockmockmockmockmockmockmo' }
    return Response.json({ repositories, settings: backups })
  }
  if (key === 'DELETE /settings/backups/github') {
    const app_url = `https://github.com/settings/apps/${backups.app}`
    backups = { ...backups, app: null, set: backups.set && !backups.via_app, via_app: false }
    return Response.json({ app_url, settings: backups })
  }
  if (key === 'POST /settings/backups/key') {
    backups = { ...backups, key_downloaded_at: now(), key_downloaded_by: 'admin' }
    return Response.json({ identity: `# public key: ${backups.public_key}\nAGE-SECRET-KEY-1MOCK\n` })
  }
  if (key === 'POST /mute') {
    settings.muted_until = body.minutes ? now() + body.minutes * 60 : null
    for (const s of servers) s.muted_until = settings.muted_until
    return Response.json(settings)
  }
  if (key === 'GET /alerts') {
    const q = url.searchParams
    const found = events.filter((e) => sees(e.server_id) && (!q.get('server') || e.server_id === q.get('server')) && (!q.get('before') || e.id < q.get('before')!))
    const page = found.slice(0, Number(q.get('limit') ?? 50))
    return Response.json({ items: page, next: page.length < found.length ? page.at(-1)!.id : null })
  }
  if (key === 'GET /events') {
    let stop: ReadableStreamDefaultController
    const stream = new ReadableStream({ start: (c) => (listeners.set((stop = c), url.searchParams.get('server')), c.enqueue(': hi\n\n')), cancel: () => void listeners.delete(stop) })
    return new Response(stream, { headers: { 'Content-Type': 'text/event-stream' } })
  }
  if (key === 'GET /servers') return Response.json(servers.filter((s) => sees(s.id)))
  if (key === 'POST /servers') {
    const s = summary(`srv_${Math.random().toString(36).slice(2, 8)}`, body.name, { ...empty, status: 'pending', created_at: now() })
    servers.push(s)
    return Response.json(enrolled(s))
  }
  const [, id, sub] = url.pathname.match(/^\/api\/servers\/([^/]+)\/?(\w*)$/) ?? []
  const s = servers.find((x) => x.id === id && sees(x.id))
  if (!s) return fail(404, 'not_found', 'This server does not exist. It may have been deleted.')
  if (sub === 'history') return Response.json(s.status === 'pending' ? [] : history(url.searchParams.get('range')!, url.searchParams.has('group'), servers.indexOf(s)))
  if (sub === 'apps') {
    const app = apps.find((a) => a.key === body.key)
    if (app) app.watched = body.watched
    return Response.json(sortedApps())
  }
  if (sub === 'growth') return Response.json(s.id === 'srv_b' ? { since: null, items: [] } : growth(Number(url.searchParams.get('days'))))
  if (sub === 'mute') return Response.json(Object.assign(s, { muted_until: body.minutes ? now() + body.minutes * 60 : null }))
  if (sub === 'rotate') return Response.json(enrolled(s))
  if (req.method === 'PATCH') {
    // The hub shows the address set, or again what the deployer found once it is cleared.
    if (body.public_address !== undefined) found[s.id] ??= s.addresses ?? []
    const addresses = body.public_address === undefined ? s.addresses : body.public_address ? [body.public_address] : found[s.id]
    return Response.json(Object.assign(s, body, { addresses }))
  }
  if (req.method === 'DELETE') {
    servers = servers.filter((x) => x !== s)
    for (const x of [...users, ...serverGroups]) x.server_ids = x.server_ids.filter((i) => i !== id)
    return none()
  }
  const live = s.status !== 'pending'
  return Response.json({ server: s, report: live ? report(s) : null, disk_usage: live ? { scanned_at: now() - 8000, items } : null } satisfies ServerDetail)
}

Bun.serve({
  port: Number(process.env.PORT ?? 8099),
  hostname: '127.0.0.1',
  idleTimeout: 0,
  async fetch(req) {
    const url = new URL(req.url)
    if (url.pathname.startsWith('/api/')) return apiRoute(req, url)
    const dist = join(import.meta.dir, 'dist')
    const file = Bun.file(join(dist, normalize(url.pathname)))
    const found = url.pathname !== '/' && (await file.exists())
    // Same strictness as the hub, so a CSP problem shows up here.
    return new Response(found ? file : Bun.file(join(dist, 'index.html')), { headers: { 'Content-Security-Policy': "default-src 'self'; img-src 'self' data:" } })
  },
})
