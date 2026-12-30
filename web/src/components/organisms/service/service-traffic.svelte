<script lang="ts">
  import { absent, api, message } from '../../../api'
  import { millis, whole } from '../../../format'
  import { currentRange } from '../../../history.svelte'
  import type { Traffic } from '../../../types'
  import { chartStart, RANGES, stepText } from '../../../usage'
  import Chart from '../../molecules/chart.svelte'

  /** Requests, errors and response times of one app in the range of the address, again every minute. */
  let { id }: { id: string } = $props()
  const GUIDE = 'https://github.com/lazlanrafar/temuku/blob/main/docs/guides/update-traefik.md'

  let view = $state.raw<(Traffic & { from: number; to: number }) | null>(null)
  let error = $state('')
  let old = $state(false)
  // By value: every event about the app makes a new object.
  const own = $derived(id)
  $effect(() => {
    const [app, range] = [own, currentRange()]
    let active = true
    const load = async () => {
      try {
        // The hub has no range of an hour, but its day comes in minutes.
        const answer = await api<Traffic>('GET', `/deploy/apps/${encodeURIComponent(app)}/traffic?range=${range === '1h' ? '24h' : range}`)
        if (!active) return
        const to = Math.max(Date.now() / 1000, answer.points.at(-1)?.t ?? 0)
        const points = answer.points.filter((p) => p.t >= to - RANGES[range])
        view = { ...answer, points, from: chartStart(to - RANGES[range], to, points[0]?.t), to }
        error = ''
      } catch (e) {
        if (!active) return
        if (absent(e)) old = true
        else error = message(e)
      }
    }
    load()
    const timer = setInterval(load, 60_000)
    return () => {
      active = false
      clearInterval(timer)
    }
  })
  const shared = $derived({ points: view?.points ?? [], from: view?.from ?? 0, to: view?.to ?? 0, sync: `traffic-${own}` })
  const step = $derived(stepText(shared.points))
</script>

{#snippet empty(title: string, body: import('svelte').Snippet)}
  <div class="text-muted-ink grid justify-items-center gap-1 border border-dashed px-6 py-8 text-center">
    <p>{title}</p>
    <p class="max-w-md text-xs">{@render body()}</p>
  </div>
{/snippet}

{#if error}<p role="alert" class="alert">{error}</p>{/if}
{#if old}
  <!-- Nothing: this hub does not count requests yet. -->
{:else if view && !view.metrics}
  {#snippet how()}The proxy of this server does not report them yet. <a class="link" href={GUIDE} target="_blank" rel="noreferrer">Turn on request metrics</a>{/snippet}
  {@render empty('No request metrics.', how)}
{:else if view && !view.points.some((p) => p.requests)}
  {#snippet soon()}They show up here within a minute.{/snippet}
  {@render empty(currentRange() === '30d' ? 'No requests yet.' : 'No requests in this range.', soon)}
{:else if view}
  <section class="@container" aria-label="Requests">
    <div class="grid grid-cols-[minmax(0,1fr)] gap-6">
      <Chart title="Requests per {step}" {...shared} series={[{ key: 'requests' }]} format={whole} />
      <div class="grid gap-6 *:min-w-0 @2xl:grid-cols-2">
        <Chart title="Errors per {step}" {...shared} series={[{ key: 'server_errors', label: '5xx' }, { key: 'client_errors', label: '4xx', quiet: true }]} format={whole} />
        <Chart title="Response time" {...shared} series={[{ key: 'p95', label: 'p95' }, { key: 'p50', label: 'p50', quiet: true }]} format={millis} />
      </div>
    </div>
  </section>
{:else if !error}
  <p class="text-muted-ink" role="status">Loading requests.</p>
{/if}
