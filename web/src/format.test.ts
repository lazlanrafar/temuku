import { expect, test } from 'bun:test'
import { ago, bytes, duration, localInput, millis, pct, uncoloured, usedLeft, whole } from './format'
import type { Group } from './types'
import { usageSections, withGaps } from './usage'

test('bytes', () => {
  expect(bytes(0)).toBe('0 B')
  expect(bytes(1023.6)).toBe('1 KB')
  expect(bytes(512 * 1024 ** 2)).toBe('512 MB')
  expect(bytes(7.75 * 1024 ** 3)).toBe('7.8 GB')
  expect(bytes(193 * 1024 ** 3)).toBe('193 GB')
})

test('percent', () => {
  expect(pct(0)).toBe('0%')
  expect(pct(0.42)).toBe('0.4%')
  expect(pct(0.04)).toBe('<0.1%')
  expect(pct(9.97)).toBe('10%')
  expect(usedLeft(2, 3)).toEqual({ used: 67, left: 33 })
  expect(usedLeft(120)).toEqual({ used: 100, left: 0 })
  expect(usedLeft(1, 0)).toEqual({ used: 0, left: 100 })
})

test('time', () => {
  expect(duration(59)).toBe('59 s')
  expect(duration(3660)).toBe('1 h 1 min')
  expect(duration(90000)).toBe('1 d 1 h')
  expect(ago(100, 90)).toBe('just now')
})

test('usage goes project, app, container, then the rest', () => {
  const g = (kind: Group['kind'], name: string, mem_bytes: number, project?: string, app?: string): Group =>
    ({ kind, name, mem_bytes, cpu_pct: 1, project, app })
  const sections = usageSections(
    [g('service', 'ssh', 1), g('coolify', 'a1', 2, 'shop', 'api'), g('coolify', 'a2', 3, 'shop', 'api'), g('coolify', 'b1', 9, 'blog', 'web')],
    'mem',
  )
  expect(sections.map((s) => s.rows.map((r) => `${r.depth}${r.label}`))).toEqual([
    ['0blog', '1web', '0shop', '1api', '2a2', '2a1'],
    ['0ssh'],
  ])
})

test('downtime becomes a gap', () => {
  expect(withGaps([{ t: 0 }, { t: 10 }, { t: 20 }, { t: 100 }]).map((p) => p.t)).toEqual([0, 10, 20, 30, 100])
})

test('counts, response times and log lines', () => {
  expect([whole(1200), whole(0.5)]).toEqual(['1,200', ''])
  expect([millis(48.4), millis(1240)]).toEqual(['48 ms', '1.2 s'])
  expect(uncoloured('\x1b[31merror\x1b[0m 5')).toBe('error 5')
  const at = new Date(2026, 11, 30, 9, 5).getTime()
  expect(Date.parse(localInput(at))).toBe(at)
})
