<script lang="ts">
  import { api, message } from '../../../api'
  import { bytes, pct } from '../../../format'
  import type { Service } from '../../../projects'
  import { store } from '../../../store.svelte'
  import type { ServerDetail } from '../../../types'
  import ServerContainerHistory from '../server/server-container-history.svelte'
  import ServiceTraffic from './service-traffic.svelte'

  let { service, server }: { service: Service; server: string } = $props()

  let detail = $state.raw<ServerDetail | null>(null)
  let error = $state('')
  const seen = $derived(store.servers?.find((s) => s.id === server)?.last_seen)
  // The agent reports containers of the deployer as apps of "Temuku", with the slug.
  const found = $derived(
    (detail?.report?.groups ?? []).filter((g) => (service.app ? g.project === 'Temuku' && g.app === service.app.slug : g.kind !== 'service' && !!service.external!.container && [g.name, g.app].includes(service.external!.container))),
  )
  const names = $derived(found.map((g) => g.name).join('\n'))

  $effect(() => {
    void seen
    let active = true
    api<ServerDetail>('GET', `/servers/${encodeURIComponent(server)}`)
      .then((d) => active && ([detail, error] = [d, '']))
      .catch((e) => active && (error = message(e)))
    return () => (active = false)
  })
</script>

{#if service.app?.domains.length}<ServiceTraffic id={service.app.id} />{/if}
{#if error}<p role="alert" class="alert">{error}</p>{/if}
{#if names}
  <dl class="grid grid-cols-2 gap-3">
    {#each [['CPU now', pct(found.reduce((n, g) => n + g.cpu_pct, 0))], ['RAM now', bytes(found.reduce((n, g) => n + g.mem_bytes, 0))]] as [label, value] (label)}
      <div class="bg-tile border px-4 py-3"><dt class="text-muted-ink text-xs">{label}</dt><dd class="text-lg font-medium">{value}</dd></div>
    {/each}
  </dl>
  <!-- Right after a deploy there are two containers, and one sentence is enough for both. -->
  <div class="grid grid-cols-[minmax(0,1fr)] gap-6 [&:has(figure)>[data-none]]:hidden [&>[data-none]~[data-none]]:hidden">{#each names.split('\n') as name (name)}<ServerContainerHistory id={server} {name} />{/each}</div>
  {#if service.app}<p class="text-muted-ink text-xs">Every deploy starts a new container, so the history begins with the version that runs now.</p>{/if}
{:else if detail}
  <div class="text-muted-ink grid justify-items-center gap-1 border border-dashed px-6 py-10 text-center">
    <p>No metrics for this service.</p>
    <p class="max-w-md text-xs">
      {service.external && !service.external.container ? 'Name its container in the settings, then its CPU and RAM show up here.' : service.app?.status === 'new' ? 'They start with the first deploy.' : 'The agent of this server does not report its container now. A stopped container has none.'}
    </p>
  </div>
{:else if !error}
  <p class="text-muted-ink" role="status">Loading metrics.</p>
{/if}
