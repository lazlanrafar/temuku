<script lang="ts">
  import { ALERTS, byDay, shortMessage } from '../../alerts'
  import { api, message } from '../../api'
  import Button from '../../components/atoms/button.svelte'
  import NativeSelect from '../../components/atoms/native-select.svelte'
  import Badge from '../../components/atoms/badge.svelte'
  import Card from '../../components/molecules/card.svelte'
  import Icon from '../../components/atoms/icon.svelte'
  import { dateTime, duration, when } from '../../format'
  import { openAlerts, serverHref } from '../../nav'
  import { route, setQuery } from '../../router.svelte'
  import { store } from '../../store.svelte'
  import type { AlertEvent, AlertPage } from '../../types'

  /** With a server, only its alerts. Without one, a filter for all of them. */
  let { server = null }: { server?: string | null } = $props()

  const PAGE = 50
  const only = $derived(server ?? route.current.query.get('server'))
  let items = $state.raw<AlertEvent[] | null>(null)
  let next = $state<string | null>(null)
  let error = $state('')
  let busy = $state(false)
  let shown = 0

  const servers = $derived(store.servers?.toSorted((a, b) => a.name.localeCompare(b.name)) ?? [])
  const known = $derived(new Set(servers.map((s) => s.id)))
  const open = $derived(items?.filter((e) => e.resolved_at === null) ?? [])
  const past = $derived(byDay(items?.filter((e) => e.resolved_at !== null) ?? [], store.now))
  const live = $derived(openAlerts(servers.filter((s) => !only || s.id === only)).map((a) => a.id + a.text.replace(/\d+/g, '')))
  const signature = $derived(live.join())

  function page(limit: number, before: string | null) {
    const query = new URLSearchParams({ limit: String(limit) })
    if (only) query.set('server', only)
    if (before !== null) query.set('before', String(before))
    return api<AlertPage>('GET', `/alerts?${query}`)
  }

  // Loads again when an alert opens or ends, as far down as the page already was.
  $effect(() => {
    void signature
    const expected = live.length
    let active = true
    const load = async () => {
      let all: AlertEvent[] = []
      let cursor: string | null = null
      // An alert that opened long ago can sit below the first page, and it belongs on top.
      for (let round = 0; round < 5; round++) {
        const result: AlertPage = await page(Math.min(200, Math.max(PAGE, shown)), cursor)
        all = [...all, ...result.items]
        cursor = result.next
        if (cursor === null || all.filter((e) => e.resolved_at === null).length >= expected) break
      }
      if (active) [items, next, error, shown] = [all, cursor, '', all.length]
    }
    load().catch((e) => {
      if (active) error = message(e)
    })
    return () => (active = false)
  })

  async function more() {
    busy = true
    const from = items
    try {
      const result = await page(PAGE, next)
      // A reload in the meantime already replaced the list.
      if (items === from) [items, next, error, shown] = [[...(from ?? []), ...result.items], result.next, '', shown + result.items.length]
    } catch (e) {
      error = message(e)
    } finally {
      busy = false
    }
  }
</script>

{#snippet row(e: AlertEvent)}
  {@const [label, icon] = ALERTS[e.kind] ?? [e.kind, 'alert']}
  <li class="flex items-start gap-3 border-b py-3 text-xs last:border-0">
    <span class="mt-0.5 {e.resolved_at === null ? 'text-bad' : 'text-muted-ink'}"><Icon name={icon} /></span>
    <div class="grid min-w-0 flex-1 gap-1">
      <p class="flex flex-wrap items-center gap-x-2.5 gap-y-1">
        <span class="text-[13px] font-medium">{label}</span>
        {#if !server}
          {#if known.has(e.server_id)}<a class="link min-w-0 truncate" title={e.server_name} href={serverHref(e.server_id)}>{e.server_name}</a>{:else}<span class="truncate">{e.server_name}</span>{/if}
        {/if}
        {#if e.muted}<Badge><Icon name="mute" />muted</Badge>{/if}
      </p>
      <p class="text-muted-ink break-words">{shortMessage(e)}</p>
    </div>
    <p class="shrink-0 text-right">
      <time class="block font-medium" datetime={new Date(e.opened_at * 1000).toISOString()} title={dateTime(e.opened_at)}>{e.resolved_at === null ? when(e.opened_at, store.now) : when(e.opened_at, e.opened_at)}</time>
      <span class={e.resolved_at === null ? 'text-bad' : 'text-muted-ink'}>{e.resolved_at === null ? 'open ' : ''}{duration((e.resolved_at ?? store.now) - e.opened_at)}</span>
    </p>
  </li>
{/snippet}

<div class="grid grid-cols-[minmax(0,1fr)] gap-4">
  {#if !server}
    <label class="flex flex-wrap items-center gap-3">
      <span>Server</span>
      <NativeSelect class="w-auto! max-w-full min-w-52" value={only ?? ''} onchange={(e) => setQuery('server', e.currentTarget.value || null)}>
        <option value="">All servers</option>
        {#each servers as s (s.id)}<option value={s.id}>{s.name}</option>{/each}
      </NativeSelect>
    </label>
  {/if}
  {#if error}<p role="alert" class="alert">{error}</p>{/if}
  {#if items}
    <Card icon="alert" title={open.length ? `Open, ${open.length}` : 'Open'} note="Not solved yet. They close by themselves.">
      {#if open.length}<ul>{#each open as e (e.id)}{@render row(e)}{/each}</ul>{:else}<p class="text-muted-ink">{!server && only ? 'No open alerts on this server.' : 'No open alerts.'}</p>{/if}
    </Card>
    <Card icon="log" title="History" note="By start time. Kept for 90 days. Muted means nobody was told when it opened.">
      <div class="grid gap-6">
        {#each past as [day, events] (day)}
          <section class="min-w-0">
            <h3 class="small-caps border-b pb-1.5">{day}</h3>
            <ul>{#each events as e (e.id)}{@render row(e)}{/each}</ul>
          </section>
        {:else}
          {#if !server && only}
            <div class="flex flex-wrap items-center gap-3"><p class="text-muted-ink">No alerts of this server have ended yet.</p><Button onclick={() => setQuery('server', null)}>Show all servers</Button></div>
          {:else}<p class="text-muted-ink">No alerts have ended yet.</p>{/if}
        {/each}
      </div>
      {#if next !== null}<Button class="mt-4" disabled={busy} onclick={more}>Load more</Button>{/if}
    </Card>
  {:else if !error}
    <p class="text-muted-ink" role="status">Loading alerts.</p>
  {/if}
</div>
