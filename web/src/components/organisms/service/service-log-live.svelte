<script lang="ts">
  import Button from '../../atoms/button.svelte'
  import { tick } from 'svelte'
  import { uncoloured } from '../../../format'

  let { id }: { id: string } = $props()

  const MAX = 2000
  // By value: without this every event about the app would start the log again.
  const own = $derived(id)
  let lines: string[] = []
  let source: EventSource | undefined
  let timer: ReturnType<typeof setTimeout> | undefined
  let box = $state<HTMLElement>()
  let text = $state('')
  let count = $state(0)
  let waiting = $state(0)
  let paused = $state(false)
  let live = $state(false)
  let note = $state('Connecting.')

  async function draw() {
    timer = undefined
    if (paused) return
    // Stays at the end only when the reader is there.
    const follow = !box || box.scrollHeight - box.scrollTop - box.clientHeight < 40
    text = lines.join('\n')
    count = lines.length
    waiting = 0
    await tick()
    if (follow && box) box.scrollTop = box.scrollHeight
  }

  function stop(why: string) {
    source?.close()
    source = undefined
    live = false
    note = why
  }

  function start() {
    stop('Connecting.')
    lines = []
    paused = false
    const es = (source = new EventSource(`/api/deploy/apps/${encodeURIComponent(own)}/logs`))
    es.onopen = () => ([live, note] = [true, ''])
    es.addEventListener('log', (e) => {
      const more = (JSON.parse(e.data) as string[]).map(uncoloured)
      lines = [...lines, ...more].slice(-MAX)
      if (paused) waiting += more.length
      // A busy app sends many events. The page is drawn at most five times a second.
      else timer ??= setTimeout(draw, 200)
    })
    es.addEventListener('end', (e) => stop(reason(e.data)))
    // A new stream starts with the last lines again, so it never goes on by itself.
    es.onerror = () => stop('The log stopped. The deployer or the hub does not answer.')
  }

  function reason(data: string): string {
    try {
      const value: unknown = JSON.parse(data)
      return typeof value === 'string' ? value : data
    } catch {
      return data
    }
  }

  function toggle() {
    paused = !paused
    if (!paused) draw()
  }

  $effect(() => {
    start()
    // Like the event stream: a hidden tab keeps no connection. A paused one does, because the reader works with it.
    let left = false
    const onVisibility = () => {
      if (document.visibilityState === 'hidden' && live && !paused) {
        left = true
        stop('')
      } else if (document.visibilityState === 'visible' && left) {
        left = false
        start()
      }
    }
    document.addEventListener('visibilitychange', onVisibility)
    return () => {
      document.removeEventListener('visibilitychange', onVisibility)
      clearTimeout(timer)
      source?.close()
    }
  })
</script>

<section class="grid min-w-0 gap-3">
  <header class="flex flex-wrap items-center justify-between gap-2">
    <p class="text-muted-ink min-w-0 text-xs">The last {MAX.toLocaleString('en-US')} lines at most.</p>
    {#if live}
      <Button aria-pressed={paused} onclick={toggle}>{paused ? 'Go on' : 'Pause'}</Button>
    {:else}
      <Button onclick={start}>Connect again</Button>
    {/if}
  </header>
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
  <pre bind:this={box} tabindex="0" role="log" aria-live="off" aria-label="Log lines" class="bg-tile h-[min(60vh,40rem)] overflow-y-auto overscroll-contain border p-3 text-xs break-all whitespace-pre-wrap">{text}</pre>
  <p role="status" class="text-muted-ink text-xs">{note || (paused ? `Paused. ${waiting} new ${waiting === 1 ? 'line' : 'lines'} since then.` : count ? `Live, ${count} lines.` : 'Live. No lines yet.')}</p>
</section>
