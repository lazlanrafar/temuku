import { expect, test } from 'bun:test'
import { byDay, forecast, mutedText, shortMessage } from './alerts'
import { cleanup, safeName } from './cleanup'
import { dayLabel } from './format'
import type { AlertEvent, DiskItem, ServerSummary } from './types'

const at = (day: number, hour: number) => new Date(2026, 2, day, hour).getTime() / 1000
const now = at(10, 15)
const item = (kind: DiskItem['kind'], name: string, bytes: number, unused = true): DiskItem => ({ kind, name, bytes, unused })
const GB = 1024 ** 3

test('days', () => {
  expect(dayLabel(at(10, 0), now)).toBe('Today')
  expect(dayLabel(at(9, 23), now)).toBe('Yesterday')
  expect(dayLabel(at(8, 23), now)).toBe('8 Mar')
  const event = (id: string, opened_at: number) => ({ id, opened_at }) as AlertEvent
  expect(byDay([event('d', at(10, 9)), event('c', at(10, 1)), event('b', at(9, 5)), event('a', at(2, 5))], now).map(([day, e]) => [day, e.map((x) => x.id)])).toEqual([
    ['Today', ['d', 'c']],
    ['Yesterday', ['b']],
    ['2 Mar', ['a']],
  ])
})

test('mute', () => {
  expect(mutedText(at(10, 16), now)).toBe('Muted until 16:00')
  expect(mutedText(at(11, 16), now)).toMatch(/^Muted until 11 Mar\D+16:00$/)
  expect(mutedText(now, now)).toBe('')
  expect(mutedText(undefined, now)).toBe('')
})

test('forecast', () => {
  const text = (disk_full_days: number | null) => forecast({ disk_full_days } as ServerSummary)
  expect(text(null)).toBeNull()
  expect(text(18.2)).toEqual({ text: 'Full in about 18 days', soon: false })
  expect(text(7)?.soon).toBe(true)
  expect(text(7.4)?.soon).toBe(false)
  expect(text(0.2)?.text).toBe('Full in less than a day')
  expect(text(1)?.text).toBe('Full in about 1 day')
  expect(text(900)?.text).toBe('Full in more than a year')
})

test('messages lose the server name only at the start', () => {
  expect(shortMessage({ server_name: 'web-1', message: 'web-1: disk 87% used' } as AlertEvent)).toBe('disk 87% used')
  expect(shortMessage({ server_name: 'web', message: 'web-1: down' } as AlertEvent)).toBe('web-1: down')
})

test('names that could carry shell code never reach a command', () => {
  for (const ok of ['shop_data', 'a', '0.1-x']) expect(safeName(ok)).toBe(true)
  for (const bad of ['', '-f', '.x', 'a b', 'a;reboot', '$(id)', 'a`b', 'a\nreboot', 'a\n', 'ü']) expect(safeName(bad)).toBe(false)
})

test('cleanup commands', () => {
  const steps = cleanup([
    item('build_cache', 'build cache', 5), item('image', 'a', 3), item('image', 'b', 4, false), item('volume', 'old', 1), item('volume', 'bigger', 2),
    item('volume', 'x; reboot', 7), item('volume', 'live', 9, false), item('log', '/var/log/journal/ab', 2 * GB, false), item('log', '/var/log/journals', 9 * GB, false),
  ])
  expect(steps.map((s) => [s.kind, s.bytes, s.skipped, s.commands.map((c) => c.text)])).toEqual([
    ['build_cache', 5, 0, ['docker builder prune']],
    ['image', 3, 0, ['docker image prune -a']],
    ['log', 2 * GB - 500 * 1024 ** 2, 0, ['sudo journalctl --vacuum-size=500M']],
    ['volume', 10, 1, ['docker volume rm bigger', 'docker volume rm old']],
  ])
  expect(cleanup([item('volume', 'live', 9, false), item('log', '/var/log/journal', GB, false)])).toEqual([])
})
