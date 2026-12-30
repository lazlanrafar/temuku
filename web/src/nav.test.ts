import { expect, test } from 'bun:test'
import { byTrouble, highest, openAlerts, projectRoute, serverRoute, serviceHref, switchHref } from './nav'
import type { DiskItem, ServerSummary } from './types'
import { alone, bucket, chartStart, spread, stepText, storage, tipAt, topApps } from './usage'

const server = (id: string, over: Partial<ServerSummary> = {}): ServerSummary => ({
  id, name: id, status: 'online', last_seen: 1, created_at: 1, agent_version: '1', outdated: false,
  cpu_pct: 10, mem_used: 50, mem_total: 100, disk_used: 30, disk_total: 100, top: null, alerts: [], apps_down: [], disk_full_days: null, muted_until: null,
  thresholds: { cpu: 90, mem: 90, disk: 85, offline_secs: 120 }, ...over,
})

test('server routes', () => {
  expect(serverRoute('/servers/7')).toEqual({ id: '7', page: 'overview' })
  expect(serverRoute('/servers/a%20b/storage/')).toEqual({ id: 'a b', page: 'storage' })
  expect(serverRoute('/servers/7/nope')).toBeNull()
  expect(serverRoute('/servers/%')).toBeNull()
  expect(serverRoute('/settings')).toBeNull()
  expect(serverRoute('/servers/7/deploy')).toEqual({ id: '7', page: 'deploy' })
  expect(serverRoute('/servers/7/apps/app_1')).toBeNull()
  expect(serverRoute('/servers')).toBeNull()
})

test('project routes', () => {
  expect(projectRoute('/projects/p1')).toEqual({ id: 'p1', page: 'canvas' })
  expect(projectRoute('/projects/p1/logs/')).toEqual({ id: 'p1', page: 'logs' })
  expect(projectRoute(serviceHref('p 1', 'app_1'))).toEqual({ id: 'p 1', page: 'canvas', service: 'app_1' })
  for (const bad of ['/projects', '/projects/p1/nope', '/projects/p1/services', '/projects/p1/services/%', '/servers/1']) expect(projectRoute(bad)).toBeNull()
})

test('switching keeps the page and its query, but not the open container', () => {
  expect(switchHref('2', '/servers/1/apps', new URLSearchParams('sort=cpu&group=web&range=7d'))).toBe('/servers/2/apps?sort=cpu&range=7d')
  expect(switchHref('2', '/servers/1', new URLSearchParams())).toBe('/servers/2')
  expect(switchHref('2', '/servers/1/deploy', new URLSearchParams('tab=logs'))).toBe('/servers/2/deploy')
  expect(switchHref('2', '/', new URLSearchParams('meter=mem'))).toBe('/servers/2')
})

test('trouble comes first, then the name', () => {
  const list = [server('c'), server('b'), server('z', { alerts: ['disk'] }), server('y', { status: 'offline' })]
  expect(byTrouble(list).map((s) => s.id)).toEqual(['y', 'z', 'b', 'c'])
})

test('highest meter and alerts', () => {
  expect(highest(server('a'))).toEqual({ label: 'RAM', used: 50 })
  expect(highest(server('a', { cpu_pct: null, mem_used: null, disk_used: null }))).toBeNull()
  expect(openAlerts([server('a'), server('b', { disk_used: 90, alerts: ['disk'] }), server('c', { status: 'offline', alerts: ['offline'] })]).map((a) => a.text)).toEqual([
    'SSD 90% used, limit 85%',
    'Offline',
  ])
  expect(openAlerts([server('a', { alerts: ['app', 'health', 'cron', 'backup', 'disk_soon'], apps_down: ['shop / api', 'blog / web'], disk_full_days: 5 })]).map((a) => a.text)).toEqual([
    'Down: shop / api',
    'Down: blog / web',
    'An app is failing',
    'A scheduled job failed',
    'A backup failed',
    'SSD full in about 5 days',
  ])
})

test('storage shows what the scan missed, and never less than it found', () => {
  const item = (kind: DiskItem['kind'], bytes: number, unused = false): DiskItem => ({ kind, name: 'x', bytes, unused })
  const disk = { mount: '/', fs: 'ext4', total: 100, used: 50 }
  const s = storage([disk], [item('log', 5), item('image', 10, true), item('image', 20)])
  expect(s.parts.map((p) => [p.kind, p.bytes, p.unused])).toEqual([['image', 30, 10], ['log', 5, 0]])
  expect([s.rest, s.whole]).toEqual([15, 50])
  expect(storage([disk], [item('image', 80)])).toMatchObject({ rest: 0, whole: 80 })
})

test('top apps count one Coolify app once', () => {
  const g = (kind: 'coolify' | 'service', name: string, mem_bytes: number, app?: string) => ({ kind, name, mem_bytes, cpu_pct: 1, project: 'p', app })
  expect(topApps([g('coolify', 'a1', 4, 'api'), g('coolify', 'a2', 4, 'api'), g('service', 'ssh', 5)], 2).map((r) => [r.label, r.mem])).toEqual([['api', 8], ['ssh', 5]])
})

test('a young server gets a short chart', () => {
  expect(chartStart(0, 86400, undefined)).toBe(0)
  expect(chartStart(0, 86400, 200)).toBe(0)
  expect(chartStart(0, 86400, 80000)).toBe(80000)
  expect(chartStart(0, 86400, 86390)).toBe(85800)
})

test('buckets keep holes, labels keep apart', () => {
  expect(bucket([{ t: 0, v: 2 }, { t: 5, v: 4 }, { t: 25, v: 9 }, { t: 99, v: 1 }], 'v', 0, 10, 3)).toEqual([3, null, 9])
  expect(spread([50, 52, 10], 10, 0, 60)).toEqual([50, 60, 10])
  expect(spread([58, 59], 10, 0, 60)).toEqual([50, 60])
})

test('a chart tooltip sits beside the point, flips at the edge and stays in the plot', () => {
  expect(tipAt(10, 50, 100, 40, 300, 130)).toEqual({ left: 22, top: 30 })
  expect(tipAt(250, 5, 100, 40, 300, 130)).toEqual({ left: 138, top: 0 })
  expect(tipAt(150, 120, 200, 40, 300, 130)).toEqual({ left: 50, top: 68 })
  expect(tipAt(150, 20, 200, 40, 300, 130)).toEqual({ left: 50, top: 32 })
})

test('a chart names its step and shows a value without neighbours', () => {
  const every = (step: number, n = 4) => Array.from({ length: n }, (_, i) => ({ t: i * step }))
  expect([every(60), every(300), every(3600), every(7200), every(60, 1), []].map(stepText)).toEqual(['minute', '5 minutes', 'hour', '2 hours', 'minute', 'minute'])
  // A hole does not change the step.
  expect(stepText([{ t: 0 }, { t: 600 }, { t: 660 }])).toBe('minute')
  expect(alone([null, 3, null, 4, 5, undefined, 0])).toEqual([1, 6])
})
