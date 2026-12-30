// Mirrors docs/architecture/contract.md and crates/proto. Times are unix seconds, sizes are bytes.
export type Disk = { mount: string; fs: string; total: number; used: number }
export type Group = {
  kind: 'coolify' | 'container' | 'service'
  name: string
  project?: string
  app?: string
  cpu_pct: number
  mem_bytes: number
}
export type Proc = { pid: number; name: string; cpu_pct: number; mem_bytes: number }
export type DiskItem = {
  kind: 'image' | 'volume' | 'build_cache' | 'container' | 'log' | 'folder'
  name: string
  bytes: number
  unused: boolean
}
export type DiskUsage = { scanned_at: number; items: DiskItem[] }
export type Report = {
  v: number; agent_version: string; hostname: string; os: string; arch: string; kernel: string
  uptime_secs: number; cores: number; interval_secs: number
  cpu_pct: number; load: [number, number, number]
  mem_total: number; mem_used: number; swap_total: number; swap_used: number
  disks: Disk[]; net_rx_bps: number; net_tx_bps: number
  groups: Group[]; procs: Proc[]
}
export type Thresholds = { cpu: number; mem: number; disk: number; offline_secs: number }
export type Status = 'pending' | 'online' | 'offline'
export type AlertKind = 'cpu' | 'mem' | 'disk' | 'disk_soon' | 'offline' | 'app' | 'cron' | 'backup' | 'domain' | 'health'
export type ServerSummary = {
  id: string; name: string; status: Status; last_seen: number | null; created_at: number
  agent_version: string | null; outdated: boolean
  cpu_pct: number | null
  mem_used: number | null; mem_total: number | null
  disk_used: number | null; disk_total: number | null // the fullest disk
  top: { name: string; cpu_pct: number; mem_bytes: number } | null // largest memory user
  alerts: AlertKind[] // open now, muted or not
  apps_down: string[] // labels of watched apps that are down
  disk_full_days: number | null // at the recent pace; null when not growing or too little history
  muted_until: number | null // this server's own mute, or the hub's when that ends later
  thresholds: Thresholds
  addresses?: string[] // where DNS records of its domains point: public_address, else what its deployer found; older hubs do not say
  public_address?: string // set by an admin, '' when the found ones count
}
export type ServerDetail = { server: ServerSummary; report: Report | null; disk_usage: DiskUsage | null }
/** Every second while the agent's live channel is open. The report comes only for the server named in /events?server=. */
export type Live = Pick<ServerSummary, 'id' | 'cpu_pct' | 'mem_used' | 'mem_total' | 'disk_used' | 'disk_total' | 'top'> & { report?: Report }
export type Enrolled = { server: ServerSummary; install_command: string }
export type Range = '1h' | '24h' | '7d' | '30d'
export type Point = { t: number; cpu: number; mem: number; disk: number; rx: number; tx: number }
export type GroupPoint = { t: number; cpu: number; mem_bytes: number }
export type Role = 'admin' | 'viewer'
export type Me = {
  setup_required: boolean; authenticated: boolean; totp_enabled: boolean; version: string
  user: { id: string; username: string; email: string | null; role: Role } | null // null before login
}
export type LinkInfo = { kind: 'invite' | 'reset'; username: string; email: string | null }
export type User = {
  id: string; username: string; email: string | null; role: Role; status: 'invited' | 'active'; totp_enabled: boolean
  group_ids: string[]; server_ids: string[] // given directly, without those of the groups
  link_expires_at: number | null // of an unused link
}
export type Invited = { user: User; link: string } // the link is shown once
export type ServerGroup = { id: string; name: string; server_ids: string[]; user_ids: string[] }
export type Settings = {
  telegram_token_set: boolean; telegram_chat_id: string; ping_url: string
  cloudflare_set?: boolean
  webhook_set: boolean // the address holds a secret, so it is never sent back
  muted_until: number | null // every server
}
export type BackupSettings = {
  set: boolean; repository: string | null
  public_key: string | null // age1..., kept when the repository changes; the token and the private key are never sent
  key_downloaded_at: number | null; key_downloaded_by: string | null
  app: string | null // the slug of the GitHub App these settings made
  via_app: boolean // the repository is reached through that App, not a token
  // The newest finished backup of the hub itself; null when none finished yet. message says why it failed, worked_at when one last worked.
  hub: { at: number; ok: boolean; message: string; bytes: number; tag: string; worked_at: number | null } | null
}
/** The S3 bucket for the second copy. Its keys are never sent. error: why the last copy failed, '' when it worked. */
export type BucketSettings = { set: boolean; endpoint: string; region: string; name: string; error: string; worked_at: number | null }
/** GET /audit, newest first, 100 a page: pass the last id as before=. by: '' for a login that failed. */
export type AuditEntry = { id: string; at: number; by: string; address: string; what: string }
export type GithubRepository = { full_name: string; private: boolean }
export type AlertEvent = {
  id: string; server_id: string; server_name: string; kind: AlertKind
  subject: string | null // the app, for kind 'app'
  message: string // as sent, for example "web-1: disk 87% used (limit 85%). Largest: ..."
  opened_at: number; resolved_at: number | null
  muted: boolean // nobody was told when it opened
}
export type AlertPage = { items: AlertEvent[]; next: string | null } // pass next as before=
export type WatchedApp = {
  key: string; kind: Group['kind']; label: string // "project / app", or the container or unit name
  running: boolean; watched: boolean; last_seen: number; down_since: number | null
}
export type Growth = {
  since: number | null // the scan compared with; null when there is no older one yet
  items: { kind: DiskItem['kind']; name: string; bytes: number; change: number; added: boolean }[] // largest change first, shrinking ones last
}
export type ApiError = { error: { code: string; message: string } }

// The deployer and its projects. Mirrors docs/architecture/deployer.md and docs/features/projects.md.
export type DeployOverview = {
  deployer: { connected: boolean; version: string | null; outdated: boolean; last_seen: number | null; images: string[] } | null // images: only for admins
  apps: DeployApp[]
}
/** What the deployer keeps and the settings and logins of its server. Of a login only whether it is there. */
export type DeployerDocker = {
  logins: { registry: string; login: 'present' | 'missing' | 'helper' | 'invalid' }[]
  // null: Docker could not be asked. untagged and build_cache_bytes: what a cleanup from the page also removes; 0 from older deployers
  unused: { images: number; containers: number; bytes: number; untagged: number; untagged_bytes: number; build_cache_bytes: number } | null
  entrypoints: string[]; cert_resolver: string; wildcard_resolver: string; weekly_cleanup: boolean
}
/** waiting: no DNS record leads here yet. issuing: it does, the certificate is not there yet. ready: served with a valid certificate until `expires`. */
export type DomainState = { domain: string; state: 'waiting' | 'issuing' | 'ready'; expires?: number; checked: number }
export type DeployApp = {
  id: string; server_id: string; name: string; image: string; domains: string[]
  status: 'new' | 'running' | 'failing' | 'stopped' | 'unknown'
  exit_code: number | null // how its container ended, while it is stopped
  failing?: { why: string; since: number } | null // while the status is failing; older hubs and deployers do not say
  domain_states?: DomainState[] // what the deployer last saw of each domain; older hubs do not say
  runtime?: string | null // what the serving image runs (bun, node, python...), as the deployer read it; older deployers do not say
  current: Deploy | null // the good deploy that serves now
  latest: Deploy | null // may be waiting, running or failed
  config: AppConfig | null // null for a viewer and in events
  project_id: string
  slug: string // its name on the server, PROJECT-NAME, which never changes
  x: number; y: number
  volumes: string[]
  uses: string[] // ids of the services it references
  managed: Managed | null // a database that Temuku runs: the hub makes its image, settings, env and files
}
export type Managed = 'postgres' | 'redis'
export type AppConfig = {
  tag: string | null // the version the next deploy brings
  refs: Ref[]; changes: Change[]
  port: number | null; domains: string[]; blocked_paths: string[]; health_path: string | null; health_secs: number
  noindex: boolean // every answer says X-Robots-Tag: noindex, nofollow, noarchive
  maintenance: boolean // visitors get 503 while the app keeps running
  rate_limit: { average: number; burst: number } | null // requests per second of one visitor address, and how many at once
  single: boolean; drain_secs: number; stop_secs: number; memory_mb: number | null; milli_cpus: number | null
  volumes: { name: string; path: string }[]; env_keys: string[]; file_paths: string[]
  pre_deploy: string[]; command: string[]; restart: Restart // commands are arguments, no shell
  cron: CronJob[]
  pending: boolean // changed since the current deploy
  token: { expires_at: number; last_used: number | null } | null
  address: string | null // on the Docker network of the server while it runs; a new container gets a new one
}
export type Restart = { policy: 'always' } | { policy: 'never' } | { policy: 'on_failure'; retries: number }
/** schedule: five cron fields in UTC. The container is ended after limit_secs. */
export type CronJob = { name: string; schedule: string; command: string[]; limit_secs: number }
/** GET /deploy/apps/:id/cron, for each saved job. next: unix seconds. runs: newest first. */
export type CronRuns = { name: string; next: number[]; runs: CronRun[] }
export type CronRun = { started: number; secs: number; outcome: 'running' | 'ok' | 'failed' | 'time_limit' | 'skipped'; exit_code: number | null; log: string }
/** GET /deploy/apps/:id/backups, for a database that Temuku runs and for apps with volumes. Every `hours` hours; next: unix seconds while on. runs: newest first. */
export type Backups = {
  available: boolean; repository: string | null; on: boolean; keep: number; next: number | null; runs: BackupRun[]
  hours?: 1 | 6 | 12 | 24 // older hubs do not say: once a day
  test: BackupRun | null // the newest weekly test
  restored: RestoredDatabase[]
  targets: Record<string, string> // the database a restore of each one gets now
}
/** kind test: the weekly restore of the newest backup into a temporary database. bytes: encrypted, of a backup. tables: of a test or restore that worked. */
export type BackupRun = {
  id: string; kind: 'backup' | 'test' | 'restore'; started: number; ended: number | null; outcome: 'running' | 'ok' | 'failed'; message: string; tag: string; by: string | null
  // A volume, the data of a Redis and the roles of a Postgres (globals) are entries too: see backupKind.
  // copy_error: why the second copy, in the bucket, failed. The backup itself is good.
  // note: why a database was left out without failing (one Temuku did not make, or a test whose role is gone)
  databases: { database: string; asset?: string; bytes: number; error?: string; copy_error?: string; owner?: string; tables?: number; restored?: string; asset_id?: number; sha256?: string; mark?: string; note?: string }[]
}
/** A database restored from a backup that no project uses. project: the one whose user owns it, which can use it. */
export type RestoredDatabase = { id: string; database: string; project: string | null }
/** GET /deploy/apps/:id/traffic. metrics: whether the proxy of its server reports requests. t: the start of the minute or hour. p50, p95: milliseconds. */
export type Traffic = { metrics: boolean; points: TrafficPoint[] }
export type TrafficPoint = { t: number; requests: number; client_errors: number; server_errors: number; p50: number | null; p95: number | null }
/** GET /deploy/apps/:id/logs/history, newest first. at: unix milliseconds. */
export type LogPage = { lines: { at: number; text: string }[]; more: boolean }
/** What the settings form changes. Env, files and the token have their own routes. */
export type AppSettings = Omit<AppConfig, 'env_keys' | 'file_paths' | 'pending' | 'token' | 'tag' | 'refs' | 'changes' | 'address'>
export type NewApp = { name: string; image: string; tag?: string; x?: number; y?: number } & Partial<AppSettings>
export type Deploy = {
  id: string; kind: 'deploy' | 'rollback' | 'restart' | 'stop' | 'start' | 'remove'; tag: string; digest: string | null
  status: 'queued' | 'running' | 'succeeded' | 'failed' | 'superseded'; step: 'pulling' | 'starting' | 'checking' | 'switching' | null
  message: string; warnings: string[]; by: string; created_at: number; started_at: number | null; finished_at: number | null
  can_roll_back: boolean
}
/** `key` uses `${service.target}`; `service` is `project.name` for one of a shared project. service_id is null for `shared` and for a broken one. alone: the value is only this. */
export type Ref = { key: string; service: string; service_id: string | null; target: string; broken: boolean; alone: boolean }
/** what: `env:KEY`, `file:PATH`, a key of AppSettings, `image`, `tag` or `new`. Texts only where nothing is secret. */
export type Change = { what: string; how: 'added' | 'changed' | 'removed'; before: string | null; after: string | null }
export type ProjectSummary = {
  id: string; server_id: string; name: string; is_shared: boolean
  services: { id: string; name: string; icon: string; image?: string | null; runtime?: string | null; status: string }[]
  pending: number; last_deploy: number | null
  isolated?: boolean
}
export type Project = {
  id: string; server_id: string; name: string
  /** The other projects of its server may use its services. `shared` holds its shared variables. */
  is_shared: boolean
  /** Its apps have a network of their own. Older hubs do not say. */
  isolated?: boolean
  shared: { keys: string[]; refs: Ref[] } | null // null for a viewer
  apps: DeployApp[]; externals: External[]
  /** The services of shared projects that it uses. */
  linked: Linked[]
}
/** A project without any secret. `value` only stands where it holds nothing but references. */
export type ProjectFile = { temuku: 1; name: string; isolated?: boolean; shared: FileVar[]; services: FileService[] }
export type FileVar = { key: string; value?: string }
export type FileService = { name: string; kind: 'app' | 'postgres' | 'pgvector' | 'redis' | 'external' } & Record<string, unknown>
/** The answer to an import. missing: what still needs a value, as SERVICE.KEY or SERVICE./path. */
export type Imported = Project & { missing: string[] }
export type Linked = { id: string; name: string; icon: ExternalIcon | 'app'; project_id: string; project: string }
/** A database (Postgres) or a number (Redis) that a database of a shared project keeps for another project. project null: left over. */
export type Tenant = { id: string; name: string | null; redis: number | null; project_id: string | null; project: string | null; ready: boolean }
export type ExternalIcon = 'postgres' | 'redis' | 'mysql' | 'mongodb' | 'other'
/** Runs already, for example in Coolify. Temuku only knows its variables. */
export type External = {
  id: string; project_id: string; name: string; icon: ExternalIcon
  container: string | null; status: 'running' | 'down' | 'unknown'; x: number; y: number
  uses: string[]
  env_keys: string[]; refs: Ref[] // both empty for a viewer
}

/** What an AI agent may do through MCP. See docs/features/mcp.md. */
export type Right = 'read' | 'logs' | 'deploy' | 'propose'
export type Connection = {
  id: string; user: string; name: string; rights: Right[]; servers: string[] | null // null: all that the user sees
  created_at: number; expires_at: number; last_used: number | null; mine: boolean
  kind: 'token' | 'oauth'; client?: string | null // client: who connected through the browser, with its address. Foreign text
}
/** What the hub read from the request of an OAuth client. client is foreign text. See docs/architecture/oauth.md. */
export type Consent = { client: string; address: string; asks: Right[]; loopback: boolean }
/** open: the admin fills it in. before is null for env and files. */
export type ProposalChange = Change & { open: boolean }
/** reason, after and note are foreign text: show them with Foreign.svelte only. */
export type Proposal = {
  id: string; status: 'open' | 'approved' | 'rejected' | 'expired' | 'outdated'; by: string
  server_id: string; project_id: string; app_id: string | null; title: string // PROJECT/NAME
  reason: string; new_app: boolean; changes: ProposalChange[]
  note: string | null; created_at: number; expires_at: number; decided_at: number | null; decided_by: string | null
}
