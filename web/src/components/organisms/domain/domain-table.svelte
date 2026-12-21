<script lang="ts">
  import { api, message } from '../../../api'
  import { serviceHref } from '../../../nav'
  import { watchDeploys } from '../../../store.svelte'
  import type { DeployApp, DomainState } from '../../../types'
  import Button from '../../atoms/button.svelte'
  import Icon from '../../atoms/icon.svelte'
  import DomainStatus from '../../molecules/domain-status.svelte'
  import DomainRecords from './domain-records.svelte'

  /** Every domain of `apps`, with what the deployer last saw. `names` labels an app, for a list across projects. */
  let { apps, names = {} }: { apps: DeployApp[]; names?: Record<string, string> } = $props()
  // Events bring newer states than `apps` may hold; the one checked last wins.
  let heard = $state<Record<string, DomainState[]>>({})
  $effect(() => watchDeploys((e) => (heard[e.app.id] = e.app.domain_states ?? [])))
  const stateOf = (app: DeployApp, domain: string) =>
    [...(app.domain_states ?? []), ...(heard[app.id] ?? [])].filter((d) => d.domain === domain).sort((a, b) => b.checked - a.checked)[0]
  const rows = $derived(
    apps.flatMap((app) => app.domains.map((domain) => ({ app, domain, state: stateOf(app, domain) }))).sort((a, b) => a.domain.localeCompare(b.domain)),
  )
  let open = $state<{ domain: string; server_id: string; app: string } | null>(null)
  let failed = $state('')
  async function check(app: DeployApp) {
    failed = ''
    try {
      await api('POST', `/deploy/apps/${encodeURIComponent(app.id)}/domains/check`)
    } catch (e) {
      failed = message(e)
    }
  }
</script>

{#if rows.length}
  <ul class="divide-y rounded-lg border">
    {#each rows as row (row.domain + row.app.id)}
      <li class="flex flex-wrap items-center gap-x-4 gap-y-2 py-2 pr-2 pl-3">
        <span class="text-muted-ink"><Icon name="network" /></span>
        <div class="grid min-w-0 flex-1 basis-48 gap-1">
          <a class="truncate font-medium hover:underline" href="https://{row.domain.replace(/^\*\./, '')}" target="_blank" rel="noopener noreferrer" title={row.domain}>{row.domain}</a>
          <a class="text-muted-ink truncate text-xs hover:underline" href={serviceHref(row.app.project_id, row.app.id)}>{names[row.app.id] ?? row.app.name}</a>
        </div>
        <div class="min-w-0 basis-72"><DomainStatus state={row.state} records={() => (open = { domain: row.domain, server_id: row.app.server_id, app: row.app.id })} /></div>
        <Button size="sm" type="button" onclick={() => check(row.app)}>Check again</Button>
      </li>
    {/each}
  </ul>
  {#if failed}<p role="alert" class="alert mt-2">{failed}</p>{/if}
{:else}
  <p class="text-muted-ink">No service has a domain yet. Add one in the settings of a service, under Network.</p>
{/if}

{#if open}<DomainRecords {...open} onclose={() => (open = null)} />{/if}
