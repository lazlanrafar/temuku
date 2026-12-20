<script lang="ts" generics="T extends { t: number }">
  import { dateTime } from '../../format'
  import { withGaps } from '../../usage'
  import Plot from './plot.svelte'

  type Props = {
    title: string
    points: T[]
    from: number
    to: number
    series: { key: keyof T; label?: string; quiet?: boolean }[]
    format: (n: number) => string
    /** Fixed top of the scale. Without it the scale follows the data. */
    max?: number
    limit?: number
    binary?: boolean
    sync: string
    /** The main chart: taller, with a headline number and a row of totals. */
    big?: boolean
  }
  let { title, points, from, to, series, format, max, limit, binary, sync, big = false }: Props = $props()

  const rows = $derived(withGaps(points) as T[])
  const columns = $derived(series.map((s) => rows.map((p) => (p[s.key] as number | undefined) ?? null)))
  let hover = $state<number | null>(null)
  const at = $derived(hover !== null && hover < rows.length ? hover : rows.length - 1)
  const lines = $derived(series.map((s) => ({ name: s.label ?? title, ...(s.quiet ? { color: '--c-muted-ink', dash: [4, 3] } : { color: '--c-primary', fill: true }) })))
  const stats = $derived(
    !big
      ? []
      : series.flatMap((s, i) => {
          const known = columns[i]!.filter((v) => v !== null)
          if (!known.length) return []
          const total = known.reduce((a, b) => a + b, 0)
          const tail = s.label ? `, ${s.label}` : ''
          const all = [
            { label: `Average${tail}`, value: total / known.length },
            { label: `Highest${tail}`, value: known.reduce((a, b) => Math.max(a, b)) },
          ]
          return series.length > 1 ? all : [...all, { label: 'Lowest', value: known.reduce((a, b) => Math.min(a, b)) }]
        }),
  )
  const summary = $derived(
    series
      .map((s, i) => {
        const known = columns[i]!.filter((v) => v !== null)
        if (!known.length) return 'no data'
        const high = known.reduce((a, b) => Math.max(a, b), 0)
        return `${s.label ?? ''} latest ${format(known.at(-1)!)}, highest ${format(high)}`.trim()
      })
      .join('; '),
  )
</script>

{#snippet legend()}
  {#if limit !== undefined}<span class="text-muted-ink text-xs"><span class="border-ink mr-1.5 inline-block w-4 border-t border-dotted align-middle"></span>{limit}% limit</span>{/if}
  {#each series as s (s.key)}
    {#if s.label}
      <span class="text-muted-ink text-xs"><span class="mr-1.5 inline-block w-4 border-t-2 align-middle {s.quiet ? 'border-muted-ink' : 'border-primary'}"></span>{s.label}</span>
    {/if}
  {/each}
{/snippet}

{#snippet values(separator: string)}
  {#each series as s, i (s.key)}
    {@const value = columns[i]?.[at]}
    <span>{i ? separator : ''}{value == null ? 'no data' : format(value)}</span>
  {/each}
{/snippet}

<figure class="min-w-0">
  {#if big}
    <figcaption>
      <span class="text-lg font-medium">{title}</span>
      <div class="mt-2 flex flex-wrap items-end justify-between gap-x-6 gap-y-2" aria-hidden="true">
        <div class="flex flex-wrap items-baseline gap-x-4">
          <span class="flex flex-wrap gap-x-3 {series.length > 1 ? 'text-xl sm:text-3xl' : 'text-3xl'}">{@render values('/ ')}</span>
          {#if rows[at]}<span class="text-muted-ink text-xs">{dateTime(rows[at].t)}</span>{/if}
        </div>
        <div class="flex gap-x-4">{@render legend()}</div>
      </div>
    </figcaption>
    <dl class="my-5 grid grid-cols-2 gap-4 border-t pt-4 sm:grid-cols-4">
      {#each stats as { label, value } (label)}
        <div>
          <dt class="text-muted-ink text-xs">{label}</dt>
          <dd class="mt-1 text-base font-medium">{format(value)}</dd>
        </div>
      {/each}
    </dl>
  {:else}
    <figcaption class="mb-2 grid gap-1">
      <span class="flex flex-wrap items-baseline justify-between gap-x-3">
        <span class="font-medium">{title}</span>
        <span class="flex gap-x-3">{@render legend()}</span>
      </span>
      <span class="flex flex-wrap items-baseline justify-between gap-x-3" aria-hidden="true">
        <span class="flex flex-wrap gap-x-2 font-medium">{@render values('/ ')}</span>
        {#if rows[at]}<span class="text-muted-ink text-xs">{dateTime(rows[at].t)}</span>{/if}
      </span>
    </figcaption>
  {/if}
  <Plot label="{title}: {summary}" times={rows.map((p) => p.t)} {columns} {lines} {from} {to} {format} {max} {limit} {binary} {sync} {big} mark={big ? 'value' : undefined} bind:hover />
</figure>
