<script lang="ts">
  import { route, setQuery } from '../../../router.svelte'
  import Segmented from '../../atoms/segmented.svelte'
  import Lazy from '../../molecules/lazy.svelte'
  import ServiceLogLive from './service-log-live.svelte'

  /** What an app writes: now, or searched in what its server kept. The choice is in the address. */
  let { id }: { id: string } = $props()
  const mode = $derived(route.current.query.get('log') === 'history' ? 'history' : 'live')
</script>

<div class="grid min-w-0 grid-cols-[minmax(0,1fr)] gap-4">
  <Segmented label="Log" options={{ live: 'Live', history: 'History' }} value={mode} onpick={(m) => setQuery('log', m === 'live' ? null : m)} />
  {#if mode === 'live'}<ServiceLogLive {id} />
  {:else}<Lazy load={() => import('./service-log-history.svelte')}>{#snippet children(History)}<History {id} />{/snippet}</Lazy>{/if}
</div>
