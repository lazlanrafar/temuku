<script lang="ts">
  import { untrack } from 'svelte'
  import { api } from '../../../api'
  import { EXTERNALS, fromAddress, offers as offersOf, type Service } from '../../../projects'
  import { route, setQuery } from '../../../router.svelte'
  import { isAdmin } from '../../../store.svelte'
  import type { Deploy, DeployApp, External, Project } from '../../../types'
  import Button from '../../atoms/button.svelte'
  import ServiceAddressFields from './service-address-fields.svelte'
  import ServiceConnection from './service-connection.svelte'
  import ServiceDeploys from './service-deploys.svelte'
  import ServiceFiles from './service-files.svelte'
  import ServiceLogs from './service-logs.svelte'
  import ServiceAppSettings from './service-app-settings.svelte'
  import ServiceExternalSettings from './service-external-settings.svelte'
  import Form from '../../molecules/form.svelte'
  import Icon from '../../atoms/icon.svelte'
  import ServiceLogo from '../../molecules/service-logo.svelte'
  import Lazy from '../../molecules/lazy.svelte'
  import Menu from '../../molecules/menu.svelte'
  import Modal from '../../molecules/modal.svelte'
  import RangePicker from '../../molecules/range-picker.svelte'
  import Segmented from '../../atoms/segmented.svelte'
  import ServiceMetrics from './service-metrics.svelte'
  import ServiceState from './service-state.svelte'
  import ServiceVariables from './service-variables.svelte'

  type Props = {
    service: Service
    project: Project
    load: () => Promise<void>
    put: (app: DeployApp) => void
    putExternal: (e: External) => void
    close: () => void
  }
  let { service, project, load, put, putExternal, close }: Props = $props()

  const ACTIONS = {
    restart: ['Restart', 'It stops and starts again with the same version, variables and settings. Visitors see errors for some seconds.'],
    stop: ['Stop', 'Visitors see an error until somebody starts it again. Volumes stay.'],
    start: ['Start', 'It starts again with the version, variables and settings that ran last.'],
  } satisfies Record<string, [string, string]>
  const TABS = { deploys: 'Deployments', connection: 'Connection', backups: 'Backups', variables: 'Variables', metrics: 'Metrics', logs: 'Logs', settings: 'Settings' }
  type Tab = keyof typeof TABS

  const app = $derived(service.app)
  const external = $derived(service.external)
  const config = $derived(app?.config)
  // A managed database has no variables or files of its own: the hub makes them.
  const kept = $derived(
    external ? ['variables', 'metrics', 'settings'] : app?.managed ? ['deploys', 'connection', 'backups', 'metrics', 'logs', 'settings'] : Object.keys(TABS).filter((k) => k !== 'connection' && (k !== 'backups' || app?.volumes.length)),
  )
  const tabs = $derived(Object.fromEntries(Object.entries(TABS).filter(([key]) => kept.includes(key) && (isAdmin() || key === 'deploys' || key === 'metrics'))) as Record<Tab, string>)
  const wanted = $derived(route.current.query.get('tab') as Tab)
  const tab = $derived(wanted in tabs ? wanted : (Object.keys(tabs)[0] as Tab))
  // What was opened stays in the page, so that a look at another tab does not lose what was typed.
  let visited = $state<Partial<Record<Tab, boolean>>>({})
  $effect(() => {
    const now = tab
    untrack(() => (visited[now] = true))
  })
  const offers = $derived(offersOf(project, service.name))

  let action = $state<keyof typeof ACTIONS | null>(null)
  async function act() {
    const latest = await api<Deploy>('POST', `/deploy/apps/${encodeURIComponent(app!.id)}/action`, { action })
    // The events may have been faster than this answer.
    if (app!.latest?.id !== latest.id) put({ ...app!, latest })
    action = null
  }

  const envPath = $derived(app ? `/deploy/apps/${encodeURIComponent(app.id)}/env` : `/projects/externals/${encodeURIComponent(service.id)}/env`)
  async function saveEnv(set: Record<string, string>, remove: string[]) {
    if (app) put(await api<DeployApp>('PUT', envPath, { set, remove }))
    else putExternal(await api<External>('PUT', envPath, { set, remove }))
  }
  let address = $state('')
</script>

{#snippet choice(key: keyof typeof ACTIONS)}
  <button type="button" role="menuitem" tabindex="-1" class="menu-item" onclick={() => (action = key)}>{ACTIONS[key][0]}</button>
{/snippet}

<header class="grid gap-3 px-4 pt-4 sm:px-8 lg:pt-7">
  <div class="flex items-start gap-3">
    <span class="text-muted-ink mt-1.5 [&>svg]:size-6"><ServiceLogo image={service.app?.image} runtime={service.app?.runtime} kind={service.external?.icon} icon={service.icon} /></span>
    <!-- The focus starts here, so that Tab goes on inside the panel. -->
    <h2 class="min-w-0 flex-1 truncate text-2xl font-semibold outline-none" tabindex="-1" title={service.name} {@attach (el) => el.focus({ preventScroll: true })}>{service.name}</h2>
    {#if isAdmin() && app?.current}
      <Menu label="Actions for {app.name}" variant="more" panelClass="right-0 w-44">
        {#snippet button()}<Icon name="more" />{/snippet}
        {#if app.status === 'stopped'}{@render choice('start')}{:else}{@render choice('restart')}{@render choice('stop')}{/if}
      </Menu>
    {/if}
    <button class="hover:bg-muted text-muted-ink grid size-10 shrink-0 place-items-center rounded-md [&>svg]:size-5" aria-label="Close" onclick={close}><Icon name="close" /></button>
  </div>
  {#if app?.status === 'failing'}
    <div role="status" class="border-bad/30 bg-bad/5 mb-2 flex flex-wrap items-center gap-x-4 gap-y-2 border px-3 py-2.5">
      <div class="min-w-0 flex-1 basis-60"><ServiceState {service} /></div>
      {#if isAdmin() && tab !== 'logs'}<Button size="sm" onclick={() => setQuery('tab', 'logs', false)}>View logs</Button>{/if}
    </div>
  {/if}
</header>
<div class="px-4 sm:px-8"><Segmented line label="Part of this service" options={tabs} value={tab} onpick={(t) => setQuery('tab', t === Object.keys(tabs)[0] ? null : t, false)} /></div>

<div class="relative min-h-0 flex-1">
  {#snippet pane(key: Tab, body: import('svelte').Snippet)}
    {#if visited[key]}<div hidden={tab !== key} class="absolute inset-0 overflow-y-auto overscroll-contain px-4 py-6 sm:px-8"><div class="grid grid-cols-[minmax(0,1fr)] content-start gap-6">{@render body()}</div></div>{/if}
  {/snippet}
  {#snippet deploys()}
    {#if app}
      {#if app.status === 'unknown'}<p class="text-warn text-xs">The deployer does not answer, so nobody knows how this app is. A new deploy waits for it for 15 minutes.</p>{/if}
      <div><ServiceDeploys {app} {put} /></div>
    {/if}
  {/snippet}
  {#snippet variables()}
    {#snippet fill(external: External)}
      <div class="bg-tile border p-4">
        <Form
          run={async () => {
            await saveEnv(fromAddress(external.icon, address)!, [])
            address = ''
          }}
          action={external.env_keys.length ? 'Replace from this address' : 'Fill variables'}
          done="Saved."
          disabled={!fromAddress(external.icon, address)}
        ><ServiceAddressFields icon={external.icon} bind:value={address} /></Form>
      </div>
    {/snippet}
    {@const known = external && EXTERNALS[external.icon].address ? external : undefined}
    {#if known && !known.env_keys.length}{@render fill(known)}{/if}
    <ServiceVariables of="service" name={service.name} keys={config?.env_keys ?? external?.env_keys ?? []} refs={config?.refs ?? external?.refs ?? []} changes={app?.current ? config?.changes : []} {offers} given={app ? Object.fromEntries(Object.entries({ HOST: app.slug, PORT: String(config?.port ?? ''), DOMAIN: app.domains.find((d) => !d.startsWith('*')) ?? '' }).filter(([k, v]) => v && !config?.env_keys.includes(k))) : {}} connect={!!app} save={saveEnv} load={() => api<{ env: Record<string, string> }>('GET', envPath).then((r) => r.env)} />
    {#if known?.env_keys.length}{@render fill(known)}{/if}
    {#if app && config}<div class="border-t pt-6"><ServiceFiles {app} {config} {put} /></div>{/if}
  {/snippet}
  {#snippet connection()}{#if app?.managed && config}<ServiceConnection {app} {config} {project} {put} />{/if}{/snippet}
  {#snippet backups()}{#if app}<Lazy load={() => import('./service-backups.svelte')}>{#snippet children(Backups)}<Backups {app} />{/snippet}</Lazy>{/if}{/snippet}
  {#snippet metrics()}
    <div class="justify-self-start"><RangePicker /></div>
    <ServiceMetrics {service} server={project.server_id} />
  {/snippet}
  {#snippet logs()}{#if app}<ServiceLogs id={app.id} />{/if}{/snippet}
  {#snippet settings()}
    {#if app && config}<ServiceAppSettings {app} {config} {put} {load} />
    {:else if external}<ServiceExternalSettings {external} server={project.server_id} {putExternal} {load} />{/if}
  {/snippet}
  {@render pane('deploys', deploys)}
  {@render pane('connection', connection)}
  {@render pane('backups', backups)}
  {@render pane('variables', variables)}
  {@render pane('settings', settings)}
  <!-- These two keep asking the hub, so they end with their tab. -->
  {#if tab === 'metrics'}{@render pane('metrics', metrics)}{/if}
  {#if tab === 'logs'}{@render pane('logs', logs)}{/if}
</div>

{#if action && app}
  {@const [title, text] = ACTIONS[action]}
  <Modal title="{title} {app.name}" onclose={() => (action = null)}>
    <Form run={act} action={title} danger={action === 'stop'}><p>{text}</p></Form>
  </Modal>
{/if}
