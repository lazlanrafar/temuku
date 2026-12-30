import { forecast } from './alerts'
import type { IconName } from './components/atoms/icon.svelte'
import { meters } from './meters'
import type { ServerSummary } from './types'

export type Page = 'overview' | 'apps' | 'storage' | 'deploy' | 'alerts' | 'settings'
export const SERVER_PAGES: [Page, string, IconName][] = [
  ['overview', 'Overview', 'chart'],
  ['apps', 'Apps and processes', 'coolify'],
  ['storage', 'Storage', 'disk'],
  ['deploy', 'Deploy', 'deploy'],
  ['alerts', 'Alerts', 'bell'],
  ['settings', 'Server settings', 'settings'],
]

const decoded = (text: string) => {
  try {
    return decodeURIComponent(text)
  } catch {
    return null
  }
}

export function serverRoute(path: string): { id: string; page: Page } | null {
  const [, raw = '', sub = 'overview'] = path.match(/^\/servers\/([^/]+)(?:\/([a-z]+))?\/?$/) ?? []
  const id = decoded(raw)
  const page = SERVER_PAGES.find(([p]) => p === sub)?.[0]
  return id && page ? { id, page } : null
}

export const PROJECT_PAGES = ['canvas', 'metrics', 'logs', 'settings'] as const
export type ProjectPage = (typeof PROJECT_PAGES)[number]
export const PROJECT_TITLES: Record<ProjectPage, string> = { canvas: 'Canvas', metrics: 'Metrics', logs: 'Logs', settings: 'Project settings' }
export const PROJECT_ICONS: Record<ProjectPage, IconName> = { canvas: 'canvas', metrics: 'chart', logs: 'process', settings: 'settings' }
/** The sections of the settings of a server, in the second side bar. */
export const SERVER_SETTINGS: [string, string, IconName][] = [
  ['general', 'General', 'settings'],
  ['alerts', 'Alert limits', 'bell'],
  ['mute', 'Mute', 'mute'],
  ['token', 'Agent token', 'lock'],
  ['danger', 'Danger', 'alert'],
]
/** The sections of the own account, in the second side bar. */
export const ACCOUNT_SETTINGS: [string, string, IconName][] = [
  ['profile', 'Profile', 'user'],
  ['password', 'Password', 'lock'],
  ['totp', 'Two-step login', 'lock'],
  ['passkeys', 'Passkeys', 'lock'],
]
/** The sections of the hub settings, in the second side bar. */
export const HUB_SETTINGS: [string, string, IconName][] = [
  ['alerts', 'Alerts', 'bell'],
  ['mute', 'Mute every server', 'mute'],
  ['backups', 'Backups', 'disk'],
  ['domains', 'Domains', 'network'],
  ['activity', 'Activity', 'log'],
]
/** The sections of the project settings, in the second side bar. The first one needs no ?section= in the address. */
export const PROJECT_SETTINGS: [string, string, IconName][] = [
  ['general', 'General', 'settings'],
  ['domains', 'Domains', 'network'],
  ['shared', 'Shared variables', 'braces'],
  ['server', 'Server and network', 'server'],
  ['file', 'Project file', 'log'],
  ['danger', 'Danger', 'alert'],
]

/** `service` is set while the panel of one service is open over the canvas. */
export function projectRoute(path: string): { id: string; page: ProjectPage; service?: string } | null {
  const [, raw = '', sub, rawService] = path.match(/^\/projects\/([^/]+)(?:\/(?:(metrics|logs|settings)|services\/([^/]+)))?\/?$/) ?? []
  const [id, service] = [decoded(raw), rawService === undefined ? undefined : decoded(rawService)]
  if (!id || service === null) return null
  return { id, page: PROJECT_PAGES.find((p) => p === sub) ?? 'canvas', ...(service && { service }) }
}

export const serverHref = (id: string, page: Page = 'overview') =>
  `/servers/${encodeURIComponent(id)}${page === 'overview' ? '' : `/${page}`}`

export const projectHref = (id: string, page: ProjectPage = 'canvas') => `/projects/${encodeURIComponent(id)}${page === 'canvas' ? '' : `/${page}`}`

export const serviceHref = (project: string, service: string) => `${projectHref(project)}/services/${encodeURIComponent(service)}`

/** The page of AI agents, or of one proposal. */
export function agentsRoute(path: string): { proposal: string | null } | null {
  const m = path.match(/^\/agents(?:\/proposals\/([^/]+))?\/?$/)
  const proposal = m?.[1] === undefined ? null : decoded(m[1])
  return m && (proposal || !m[1]) ? { proposal } : null
}

export const proposalHref = (id: string) => `/agents/proposals/${encodeURIComponent(id)}`

/** The same page of another server. The open container is dropped: it means nothing over there. */
export function switchHref(id: string, path: string, query: URLSearchParams): string {
  const at = serverRoute(path)
  if (!at) return serverHref(id)
  const kept = new URLSearchParams(query)
  kept.delete('group')
  kept.delete('tab')
  return serverHref(id, at.page) + (kept.size ? `?${kept}` : '')
}

export const inTrouble = (s: ServerSummary) => s.status === 'offline' || s.alerts.length > 0

/** Trouble first, then by name, so servers keep their place while the numbers move. */
export const byTrouble = (servers: ServerSummary[]) =>
  servers.toSorted((a, b) => Number(inTrouble(b)) - Number(inTrouble(a)) || a.name.localeCompare(b.name))

export const statusText = (s: ServerSummary) => ({ online: 'Online', offline: 'Offline', pending: 'Pending' })[s.status]

/** The meter closest to full, or null before the first report. */
export function highest(s: ServerSummary): { label: string; used: number } | null {
  const known = meters(s).flatMap((m) => (m.share ? [{ label: m.label, used: m.share.used }] : []))
  return known.length ? known.reduce((a, b) => (b.used > a.used ? b : a)) : null
}

export function openAlerts(servers: ServerSummary[]): { id: string; name: string; text: string }[] {
  return byTrouble(servers).flatMap((s) =>
    [...new Set(s.alerts)]
      .flatMap((kind) => {
        if (kind === 'app') return s.apps_down.map((app) => `Down: ${app}`)
        if (kind === 'cron') return 'A scheduled job failed'
        if (kind === 'backup') return 'A backup failed'
        if (kind === 'domain') return 'A domain does not work'
        if (kind === 'health') return 'An app is failing'
        if (kind === 'disk_soon') return `SSD ${forecast(s)?.text.toLowerCase() ?? 'full soon'}`
        const m = meters(s).find((m) => m.key === kind)
        return m?.share ? `${m.label} ${m.share.used}% used, limit ${m.limit}%` : 'Offline'
      })
      .map((text) => ({ id: s.id, name: s.name, text })),
  )
}
