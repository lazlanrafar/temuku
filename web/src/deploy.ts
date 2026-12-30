import type { AppConfig, AppSettings, BackupRun, CronRun, Deploy, DeployApp, DeployerDocker, DomainState, Restart } from './types'

type Look = [text: string, tone: '' | 'ok' | 'warn' | 'bad']

export const APP_STATUS: Record<DeployApp['status'], Look> = {
  new: ['Not deployed yet', ''],
  running: ['Online', 'ok'],
  failing: ['Failing', 'bad'],
  stopped: ['Stopped', 'warn'],
  unknown: ['Unknown', 'warn'],
}
/** `unchecked`: the deployer has not looked yet, or is older than 1.3.0. */
export const DOMAIN_STATE: Record<DomainState['state'] | 'unchecked', Look> = {
  waiting: ['Waiting for DNS update', 'warn'],
  issuing: ['Issuing certificate', 'warn'],
  ready: ['Ready', 'ok'],
  unchecked: ['Not checked yet', ''],
}
/** A certificate that ends within this many days is shown as a warning: renewal starts 30 days before the end. */
export const EXPIRES_SOON_DAYS = 14

export type DnsRecord = { type: 'A' | 'AAAA'; name: string; value: string }
/**
 * The records that point `domain` at the server. The name is relative to the zone, as most DNS providers ask for it.
 * shortcut: the zone is taken as the last two labels, wrong for zones like example.co.uk; the dialog shows the full name too.
 */
export function dnsRecords(domain: string, addresses: string[]): DnsRecord[] {
  const labels = domain.split('.')
  const name = labels.length > 2 ? labels.slice(0, -2).join('.') : '@'
  return addresses.map((value) => ({ type: value.includes(':') ? 'AAAA' : 'A', name, value }))
}

export const DEPLOY_STATUS: Record<Deploy['status'], Look> = {
  queued: ['Waiting', ''],
  running: ['Running', ''],
  succeeded: ['Done', 'ok'],
  failed: ['Failed', 'bad'],
  superseded: ['Replaced by a newer one', ''],
}
export const CRON_OUTCOME: Record<CronRun['outcome'], Look> = {
  running: ['Running', ''],
  ok: ['Done', 'ok'],
  failed: ['Failed', 'bad'],
  time_limit: ['Ended at time limit', 'bad'],
  skipped: ['Skipped', 'warn'],
}
export const BACKUP_OUTCOME: Record<BackupRun['outcome'], Look> = { running: ['Running', ''], ok: ['Done', 'ok'], failed: ['Failed', 'bad'] }
/** What an entry of a backup is, by the name of its file, and by the app for one that failed before it had a file. */
export function backupKind(d: BackupRun['databases'][number], app: Pick<DeployApp, 'managed'>): 'database' | 'volume' | 'redis' | 'roles' {
  const asset = d.asset ?? ''
  if (asset.endsWith('.tar.gz.age') || !app.managed) return 'volume'
  if (asset.endsWith('.rdb.age') || app.managed === 'redis') return 'redis'
  return /^globals\..*sql\.age$/.test(asset) ? 'roles' : 'database'
}
export const KINDS: Record<Deploy['kind'], string> = { deploy: 'Deploy', rollback: 'Roll back to', restart: 'Restart', stop: 'Stop', start: 'Start', remove: 'Remove' }
const STEPS: [Deploy['step'], string][] = [
  ['pulling', 'Get the image'],
  ['starting', 'Start the new version'],
  ['checking', 'Check its health'],
  ['switching', 'Move visitors over'],
]

export const isVersion = (d: Deploy) => d.kind === 'deploy' || d.kind === 'rollback'
export const isBusy = (d: Deploy | null) => d?.status === 'queued' || d?.status === 'running'

/** The steps of a running deploy. Empty for everything else: a restart has none. */
export function steps(d: Deploy): { label: string; state: 'done' | 'now' | 'next' }[] {
  if (d.status !== 'running' || !isVersion(d)) return []
  const at = STEPS.findIndex(([key]) => key === d.step)
  return STEPS.map(([, label], i) => ({ label, state: i < at ? 'done' : i === at ? 'now' : 'next' }))
}

/** The list with the newest news about this app, newest first. */
export function merge(list: Deploy[], app: DeployApp): Deploy[] {
  const all = new Map(list.map((d) => [d.id, d]))
  for (const d of [app.current, app.latest]) {
    // An old deploy that serves but is not in the list yet comes with "Show older".
    if (d && (all.has(d.id) || !list.length || d.created_at >= list[0]!.created_at)) all.set(d.id, d)
  }
  return [...all.values()].sort((a, b) => b.created_at - a.created_at)
}

/** An event names everything but the config, which only admins may see. So the known one stays. */
export const withEvent = (known: DeployApp | null | undefined, app: DeployApp): DeployApp => ({ ...app, config: app.config ?? known?.config ?? null })

/** The settings as form fields. Lists are one entry per line. An empty number field holds null. */
export type Draft = Pick<AppSettings, 'port' | 'single' | 'noindex' | 'maintenance' | 'memory_mb' | 'volumes'> & {
  rate: number | null; burst: number | null // rate_limit
  domains: string; blocked_paths: string; health_path: string; cpus: number | null
  health_secs: number | null; drain_secs: number | null; stop_secs: number | null
  pre_deploy: string; command: string; restart: Restart['policy']; retries: number | null
  cron: { name: string; schedule: string; command: string; limit_secs: number | null }[]
}

export const DEFAULTS: AppSettings = {
  port: null, domains: [], blocked_paths: [], health_path: null, health_secs: 60, single: false, drain_secs: 10, stop_secs: 30, memory_mb: null, milli_cpus: null, volumes: [],
  pre_deploy: [], command: [], restart: { policy: 'always' }, cron: [], noindex: false, maintenance: false, rate_limit: null,
}

export function settingsOf(c: AppConfig): AppSettings {
  const { env_keys: _, file_paths: __, pending: ___, token: ____, tag: _____, refs: ______, changes: _______, address: ________, ...settings } = c
  return settings
}

export const toDraft = ({ milli_cpus, restart, rate_limit, ...c }: AppSettings): Draft => ({
  ...c,
  rate: rate_limit?.average ?? null,
  burst: rate_limit?.burst ?? null,
  pre_deploy: c.pre_deploy.join('\n'),
  command: c.command.join('\n'),
  restart: restart.policy,
  retries: restart.policy === 'on_failure' ? restart.retries : 3,
  domains: c.domains.join('\n'),
  blocked_paths: c.blocked_paths.join('\n'),
  health_path: c.health_path ?? '',
  cpus: milli_cpus === null ? null : milli_cpus / 1000,
  volumes: c.volumes.map((v) => ({ ...v })),
  cron: c.cron.map((j) => ({ ...j, command: j.command.join('\n') })),
})

const words = (text: string) => [...new Set(text.split(/[\s,]+/).filter(Boolean))]
/** One argument per line, kept as typed: no shell splits them. */
const args = (text: string) => text.split(/\r?\n/).filter((line) => line.trim())

/** How many requests may come at once when nobody says: those of two seconds. */
export const burstOf = (rate: number) => Math.min(20_000, rate * 2)

export const fromDraft = ({ cpus, retries, restart, rate, burst, ...d }: Draft): AppSettings => ({
  ...d,
  rate_limit: rate ? { average: rate, burst: burst ?? burstOf(rate) } : null,
  pre_deploy: args(d.pre_deploy),
  command: args(d.command),
  restart: restart === 'on_failure' ? { policy: restart, retries: retries ?? 3 } : { policy: restart },
  // People copy addresses from the browser.
  domains: [...new Set(words(d.domains.toLowerCase()).map((x) => x.replace(/^https?:\/\//, '').replace(/\/.*$/, '')))],
  blocked_paths: words(d.blocked_paths),
  health_path: d.health_path.trim() || null,
  health_secs: d.health_secs ?? DEFAULTS.health_secs,
  drain_secs: d.drain_secs ?? DEFAULTS.drain_secs,
  stop_secs: d.stop_secs ?? DEFAULTS.stop_secs,
  milli_cpus: cpus === null ? null : Math.round(cpus * 1000),
  volumes: d.volumes.map((v) => ({ name: v.name.trim(), path: v.path.trim() })).filter((v) => v.name || v.path),
  cron: d.cron
    .map((j) => ({ name: j.name.trim(), schedule: j.schedule.trim().replace(/\s+/g, ' '), command: args(j.command), limit_secs: j.limit_secs ?? 3600 }))
    .filter((j) => j.name || j.schedule || j.command.length),
})

/** New values from outside, without losing what is typed: a field that differs from `before` stays. */
export const rebase = <T extends object>(typed: T, before: T, after: T): T =>
  Object.fromEntries(Object.entries(typed).map(([key, value]) => [key, JSON.stringify(value) === JSON.stringify(before[key as keyof T]) ? after[key as keyof T] : value])) as T

/** Only what differs, so that saving one field never undoes what another admin changed. */
export const changes = (before: AppSettings, after: AppSettings): Partial<AppSettings> =>
  Object.fromEntries(Object.entries(after).filter(([key, value]) => JSON.stringify(value) !== JSON.stringify(before[key as keyof AppSettings])))

/** Says early what the deployer would refuse. Same rule as `check::allowed` in crates/proto. */
export const allowed = (image: string, list: string[]) =>
  list.some((entry) => (entry.endsWith('/*') ? entry.slice(0, -2).includes('/') && image.startsWith(entry.slice(0, -1)) : image === entry))

export const registryOf = (image: string) => image.split('/')[0]

export const LOGIN: Record<DeployerDocker['logins'][number]['login'], string> = {
  present: 'Logged in.',
  missing: 'No login on the server; fine for public images.',
  helper: 'Kept by a credential helper, which the deployer does not support. Log in without one.',
  invalid: 'The login file of the server, or this login in it, cannot be read.',
}

const ENV_FILE = '/etc/temuku/deployer.env'
export const RESTART = 'sudo systemctl restart temuku-deployer'

/** Sets one setting of the deployer on the server and restarts it. Null for a value that could carry shell code. */
export const setting = (key: string, value: string) =>
  /^[A-Za-z0-9.:/_*,-]*$/.test(value) ? `sudo sh -c "sed -i '/^${key}=/d' ${ENV_FILE} && echo '${key}=${value}' >> ${ENV_FILE}" && ${RESTART}` : null

/** For root, which the deployer runs as. */
export const loginCommand = (registry: string) => (/^[a-z0-9.-]+(:[0-9]+)?$/.test(registry) ? `sudo docker login ${registry}` : null)

/** The list of images that also takes those of these apps. An entry with unexpected characters is left out. */
export const widened = (list: string[], apps: { image: string }[]) =>
  [...new Set([...list, ...apps.map((a) => a.image).filter((i) => !allowed(i, list))])].filter((i) => /^[a-z0-9.:/_*-]+$/.test(i)).join(',')

/** One step for a GitHub Actions job. It ends with an error when the deploy does not succeed. */
export const workflow = (hub: string) => `- name: Deploy with Temuku
  env:
    TEMUKU_TOKEN: \${{ secrets.TEMUKU_TOKEN }}
    TEMUKU_HUB: ${hub}
    TAG: \${{ github.sha }}
  run: |
    ask() {
      curl -sS --fail-with-body --retry 5 --retry-connrefused --max-time 70 -H "Authorization: Bearer $TEMUKU_TOKEN" "$@" ||
        { echo "Temuku did not take the request." >&2; return 1; }
    }
    reply=$(ask -H 'Content-Type: application/json' -d "{\\"tag\\":\\"$TAG\\"}" "$TEMUKU_HUB/api/ci/deploy") || { echo "$reply"; exit 1; }
    id=$(jq -r .id <<< "$reply")
    for _ in $(seq 60); do
      reply=$(ask "$TEMUKU_HUB/api/ci/deploy/$id?wait=50") || { echo "$reply"; exit 1; }
      if [ "$(jq -r .finished <<< "$reply")" = true ]; then break; fi
    done
    jq -r '"\\(.status): \\(.message)"' <<< "$reply"
    [ "$(jq -r .status <<< "$reply")" = succeeded ]
`

/** The hub takes at most 64 KB at once. */
export const tooBig = (body: unknown) => new Blob([JSON.stringify(body)]).size > 64 * 1024
