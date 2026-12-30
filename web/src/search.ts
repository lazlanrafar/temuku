import type { IconName } from './components/atoms/icon.svelte'
import { projectHref, PROJECT_ICONS, PROJECT_PAGES, PROJECT_TITLES, serverHref, SERVER_PAGES, serviceHref } from './nav'
import type { ProjectSummary, ServerSummary } from './types'

/** words: more that leads here. deep: only shown when somebody looks for it. */
export type Place = { href: string; title: string; note: string; icon: IconName; words?: string; deep?: boolean }

type Known = { servers: Pick<ServerSummary, 'id' | 'name'>[]; projects: ProjectSummary[] | null; agents: boolean; admin: boolean }

const PROJECT_PLACES: [section: string, title: string, icon: IconName, words?: string][] = [
  ['shared', 'Shared variables', 'braces'],
  ['domains', 'Domains', 'network'],
  ['server', 'Isolated network', 'network', 'isolation server share services'],
  ['file', 'Project file', 'log', 'export import save template json'],
]

/** Every place the user may open, from what the browser knows already. */
export function places({ servers, projects, agents, admin }: Known): Place[] {
  const page = (href: string, title: string, icon: IconName, words?: string): Place => ({ href, title, note: '', icon, words })
  return [
    page('/', 'Servers', 'server'),
    ...(projects ? [page('/projects', 'Projects', 'canvas')] : []),
    ...(agents ? [page('/agents', 'AI agents', 'agent', 'mcp token connection proposal claude')] : []),
    page('/alerts', 'Alerts', 'bell'),
    ...(admin
      ? [
          page('/users', 'Users', 'users', 'invite member'),
          page('/groups', 'Groups', 'project'),
          page('/settings', 'Hub settings', 'settings', 'telegram webhook discord slack ping alerts test messages'),
          { ...page('/settings?section=mute', 'Mute every server', 'mute', 'quiet maintenance'), note: 'Hub settings', deep: true },
          { ...page('/settings?section=backups', 'Backups', 'disk', 'github repository second copy bucket s3 r2 key'), note: 'Hub settings', deep: true },
          { ...page('/settings?section=activity', 'Activity', 'log', 'audit log login history who'), note: 'Hub settings', deep: true },
          { ...page('/settings?section=domains', 'Domains', 'network', 'dns records certificate ssl'), note: 'Hub settings', deep: true },
        ]
      : []),
    page('/account', 'Your account', 'user', 'password two-step login'),
    ...servers.map((s) => ({ href: serverHref(s.id), title: s.name, note: 'Server', icon: 'server' as const })),
    ...(projects ?? []).map((p) => {
      const server = servers.find((s) => s.id === p.server_id)
      return { href: projectHref(p.id), title: p.name, note: server ? `Project on ${server.name}` : 'Project', icon: 'canvas' as const }
    }),
    ...(projects ?? []).flatMap((p) => p.services.map((s) => ({ href: serviceHref(p.id, s.id), title: s.name, note: `Service in ${p.name}`, icon: 'coolify' as const, deep: true }))),
    ...servers.flatMap((s) =>
      SERVER_PAGES.filter(([page]) => page !== 'overview' && (page !== 'settings' || admin)).map(([page, title, icon]) => ({ href: serverHref(s.id, page), title, note: s.name, icon, deep: true })),
    ),
    ...(projects ?? []).flatMap((p) =>
      PROJECT_PAGES.filter((page) => page === 'metrics' || (page !== 'canvas' && admin)).map((page) => ({ href: projectHref(p.id, page), title: PROJECT_TITLES[page], note: p.name, icon: PROJECT_ICONS[page], deep: true })),
    ),
    ...(admin
      ? (projects ?? []).flatMap((p) =>
          PROJECT_PLACES.map(([section, title, icon, words]) => ({ href: `${projectHref(p.id, 'settings')}?section=${section}`, title, note: p.name, icon, words, deep: true })),
        )
      : []),
  ]
}

/** Every word has to fit. A title that starts with the text comes first, then one that holds it. */
export function search(all: Place[], text: string): Place[] {
  const needle = text.trim().toLowerCase()
  if (!needle) return all.filter((p) => !p.deep)
  const words = needle.split(/\s+/)
  const rank = (p: Place) => (p.title.toLowerCase().startsWith(needle) ? 0 : p.title.toLowerCase().includes(needle) ? 1 : 2)
  return all
    .filter((p) => {
      const known = `${p.title}\n${p.note}\n${p.words ?? ''}`.toLowerCase()
      return words.every((w) => known.includes(w))
    })
    .toSorted((a, b) => rank(a) - rank(b))
}
