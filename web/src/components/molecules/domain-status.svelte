<script lang="ts">
  import { DOMAIN_STATE, EXPIRES_SOON_DAYS } from '../../deploy'
  import { date } from '../../format'
  import { store } from '../../store.svelte'
  import type { DomainState } from '../../types'
  import Button from '../atoms/button.svelte'
  import Dot from '../atoms/dot.svelte'

  /** One domain as the deployer last saw it. `records` opens the DNS records it needs, shown until it works. */
  let { state, records }: { state?: DomainState; records?: () => void } = $props()
  const [text, tone] = $derived(DOMAIN_STATE[state?.state ?? 'unchecked'])
  const soon = $derived(!!state?.expires && state.expires - store.now < EXPIRES_SOON_DAYS * 86400)
</script>

<span class="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1">
  <Dot {tone}>{text}</Dot>
  <!-- Traefik renews 30 days before the end, so a certificate this close to it was not renewed. -->
  {#if state?.expires && soon}<span class="text-warn text-xs tabular-nums">Not renewed, ends {date(state.expires)}</span>
  {:else if state?.expires}<span class="text-muted-ink text-xs tabular-nums">Certificate until {date(state.expires)}</span>{/if}
  {#if records && state?.state !== 'ready'}<Button size="sm" variant="ghost" type="button" onclick={records}>Show DNS records</Button>{/if}
</span>
