<script lang="ts">
  import { api, message } from '../../../api'
  import { store } from '../../../store.svelte'
  import type { DeployApp, DeployOverview } from '../../../types'
  import DomainTable from '../domain/domain-table.svelte'

  /** The domains of every server with a deployer. */
  let apps = $state.raw<DeployApp[] | null>(null)
  let error = $state('')
  // Live reports replace the servers every few seconds; only another set of servers loads again.
  const ids = $derived((store.servers ?? []).map((s) => s.id).join(' '))
  $effect(() => {
    Promise.all(ids.split(' ').filter(Boolean).map((id) => api<DeployOverview>('GET', `/servers/${encodeURIComponent(id)}/deploy`).then((o) => o.apps)))
      .then((all) => (apps = all.flat()), (e) => (error = message(e)))
  })
  const names = $derived(
    Object.fromEntries((apps ?? []).map((a) => {
      const project = store.projects?.find((p) => p.id === a.project_id)
      return [a.id, project ? `${project.name} / ${a.name}` : a.slug]
    })),
  )
</script>

{#if error}
  <p role="alert" class="alert">{error}</p>
{:else if apps}
  <DomainTable {apps} {names} />
{:else}
  <p class="text-muted-ink" role="status">Loading domains.</p>
{/if}
