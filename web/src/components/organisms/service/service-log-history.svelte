<script lang="ts">
  import { tick, untrack } from 'svelte'
  import { api, message } from '../../../api'
  import { localInput, logTime, uncoloured } from '../../../format'
  import { route, setQuery } from '../../../router.svelte'
  import type { LogPage } from '../../../types'
  import Button from '../../atoms/button.svelte'
  import Input from '../../atoms/input.svelte'
  import NativeSelect from '../../atoms/native-select.svelte'
  import SearchInput from '../../molecules/search-input.svelte'

  /** Lines that the server of an app kept, found by a text and a time. Both are in the address. The newest are at the end, as in the live log. */
  let { id }: { id: string } = $props()

  const HOUR = 3600_000
  const SPANS: Record<string, [label: string, ms: number]> = { '1h': ['Last hour', HOUR], '24h': ['Last 24 hours', 24 * HOUR], '7d': ['Last 7 days', 168 * HOUR], custom: ['Custom', 0] }
  const own = $derived(id)
  const query = $derived(route.current.query)
  const text = $derived(query.get('text') ?? '')
  const span = $derived(query.get('time') ?? '')
  const known = $derived(span in SPANS ? span : '24h')
  const from = $derived(Number(query.get('from')) || 0)
  const to = $derived(Number(query.get('to')) || 0)

  let lines = $state.raw<LogPage['lines'] | null>(null)
  let more = $state(false)
  let error = $state('')
  let box = $state<HTMLElement>()
  /** The start of the search, so that older pages end where the first one began. */
  let since = 0
  let asked = 0

  async function page(before?: number) {
    const mine = ++asked
    const params = new URLSearchParams({ from: String(since), limit: '200', ...(text && { text }), ...(before && { before: String(before) }) })
    try {
      const answer = await api<LogPage>('GET', `/deploy/apps/${encodeURIComponent(own)}/logs/history?${params}`)
      if (mine !== asked) return
      // What is on the screen stays there while older lines come in above it.
      const below = before && lines ? box!.scrollHeight - box!.scrollTop : 0
      lines = [...answer.lines.toReversed(), ...(below ? lines! : [])]
      ;[more, error] = [answer.more, '']
      await tick()
      if (box) box.scrollTop = box.scrollHeight - below
    } catch (e) {
      if (mine === asked) error = message(e)
    }
  }
  $effect(() => {
    void [own, text]
    const until = known === 'custom' ? to : 0
    since = known === 'custom' ? from : Date.now() - SPANS[known]![1]
    untrack(() => {
      lines = null
      page(until || undefined)
    })
  })

  let typing: ReturnType<typeof setTimeout> | undefined
  function find(value: string) {
    clearTimeout(typing)
    typing = setTimeout(() => setQuery('text', value.trim() || null), 300)
  }
  $effect(() => () => clearTimeout(typing))
  function pick(next: string) {
    // The times start as the ones that were shown.
    const now = Date.now()
    setQuery('from', next === 'custom' ? String(now - (SPANS[known]![1] || HOUR)) : null)
    setQuery('to', next === 'custom' ? String(now) : null)
    setQuery('time', next === '24h' ? null : next)
  }
  const at = (key: 'from' | 'to', value: string) => Date.parse(value) && setQuery(key, String(Date.parse(value)))
</script>

<section class="grid min-w-0 gap-3">
  <div class="flex flex-wrap items-end gap-3">
    <SearchInput class="flex-1 basis-56" value={text} oninput={(e) => find(e.currentTarget.value)} placeholder="Search logs" aria-label="Search logs" maxlength={200} />
    <NativeSelect class="w-auto! max-sm:flex-1" aria-label="Time" value={known} onchange={(e) => pick(e.currentTarget.value)}>
      {#each Object.entries(SPANS) as [key, [label]] (key)}<option value={key}>{label}</option>{/each}
    </NativeSelect>
  </div>
  {#if known === 'custom'}
    <div class="grid gap-3 sm:grid-cols-2">
      <label class="grid gap-1"><span>From</span><Input type="datetime-local" value={from ? localInput(from) : ''} onchange={(e: Event) => at('from', (e.currentTarget as HTMLInputElement).value)} /></label>
      <label class="grid gap-1"><span>To</span><Input type="datetime-local" value={to ? localInput(to) : ''} onchange={(e: Event) => at('to', (e.currentTarget as HTMLInputElement).value)} /></label>
    </div>
  {/if}
  {#if error}<p role="alert" class="alert">{error}</p>{/if}
  {#if lines?.length}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <div bind:this={box} tabindex="0" role="group" aria-label="Log lines" class="bg-tile h-[min(60vh,40rem)] overflow-y-auto overscroll-contain border p-3">
      {#if more}<div class="mb-3 grid justify-items-center"><Button size="sm" onclick={() => page(lines![0]!.at)}>Show older</Button></div>{/if}
      <ol class="grid gap-y-0.5 font-mono text-xs">
        {#each lines as line, i (i)}
          <li class="grid gap-x-4 sm:grid-cols-[8.5rem_minmax(0,1fr)]"><time class="text-muted-ink whitespace-nowrap" datetime={new Date(line.at).toISOString()}>{logTime(line.at)}</time><span class="break-all whitespace-pre-wrap">{uncoloured(line.text)}</span></li>
        {/each}
      </ol>
    </div>
  {:else if lines && !error}
    <div class="text-muted-ink grid place-items-center border border-dashed px-6 py-14 text-center"><p>{text ? 'No lines match.' : 'No logs in this time.'}</p></div>
  {/if}
  <p role="status" class="text-muted-ink text-xs">{!lines && !error ? 'Searching.' : lines?.length ? `${lines.length.toLocaleString('en-US')} ${lines.length === 1 ? 'line' : 'lines'}. ` : ''}Kept for 7 days on the server of the app, at most 200 MB. Known secrets are hidden.</p>
</section>
