import { dayLabel, when } from './format'
import type { IconName } from './components/atoms/icon.svelte'
import type { AlertEvent, AlertKind, ServerSummary } from './types'

export const ALERTS: Record<AlertKind, [label: string, icon: IconName]> = {
  cpu: ['CPU', 'cpu'],
  mem: ['RAM', 'ram'],
  disk: ['SSD', 'disk'],
  disk_soon: ['SSD full soon', 'disk'],
  offline: ['Offline', 'server'],
  app: ['App down', 'coolify'],
  cron: ['Job failed', 'process'],
  backup: ['Backup failed', 'volume'],
  domain: ['Domain', 'network'],
  health: ['App failing', 'coolify'],
}

/** Minutes, as the hub takes them. */
export const MUTES = [
  [60, '1 hour'],
  [240, '4 hours'],
  [1440, '1 day'],
  [10080, '1 week'],
] as const

/** "Muted until 14:30", or an empty text when nothing is muted. */
export const mutedText = (until: number | null | undefined, now: number) => (until && until > now ? `Muted until ${when(until, now)}` : '')

export function forecast(s: ServerSummary): { text: string; soon: boolean } | null {
  // Missing on a hub before 0.2.
  if (s.disk_full_days == null) return null
  const days = Math.round(s.disk_full_days)
  const time = days < 1 ? 'less than a day' : days === 1 ? 'about 1 day' : days > 365 ? 'more than a year' : `about ${days} days`
  return { text: `Full in ${time}`, soon: s.disk_full_days <= 7 }
}

/** Keeps the order of the list, which is newest first. */
export const byDay = (events: AlertEvent[], now: number): [day: string, events: AlertEvent[]][] => [
  ...Map.groupBy(events, (e) => dayLabel(e.opened_at, now)),
]

/** The message as sent starts with the server name, which the page shows on its own. */
export const shortMessage = (e: AlertEvent) =>
  e.message.startsWith(`${e.server_name}: `) ? e.message.slice(e.server_name.length + 2) : e.message
