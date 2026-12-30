<script lang="ts">
  import { when } from '../../../format'
  import { activity, look, type Service } from '../../../projects'
  import { store } from '../../../store.svelte'
  import Dot from '../../atoms/dot.svelte'
  import Elapsed from '../../atoms/elapsed.svelte'

  /** why: whether it also says why it fails. */
  let { service, why = true }: { service: Service; why?: boolean } = $props()
  const state = $derived(look(service))
  const busy = $derived(service.app ? activity(service.app) : '')
  const failing = $derived(service.app?.status === 'failing' ? service.app.failing : null)
  const failed = $derived(service.app?.latest?.status === 'failed')
</script>

<span class="flex min-w-0 flex-wrap items-center gap-x-2">
  {#if state[0]}<Dot tone={state[1]}>{state[0]}{failing ? ` since ${when(failing.since, store.now)}` : ''}</Dot>{/if}
  {#if busy}
    <span class="text-s2 inline-flex items-center gap-2 text-sm whitespace-nowrap">
      <span class="size-3 animate-spin rounded-full border-2 border-current border-r-transparent" aria-hidden="true"></span>
      <span>{busy} {#if service.app?.latest?.started_at}<Elapsed since={service.app.latest.started_at} />{/if}</span>
    </span>
  {:else if failed && !failing}
    <span class="text-bad truncate text-sm">Last deploy failed</span>
  {/if}
  {#if failing && why}<span class="text-muted-ink basis-full text-xs break-words">{failing.why}</span>{/if}
</span>
