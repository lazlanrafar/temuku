<script module lang="ts">
  export type Line = { color: string; dash?: number[]; fill?: boolean; name?: string }
</script>

<script lang="ts">
  import { untrack } from 'svelte'
  import uPlot from 'uplot'
  import 'uplot/dist/uPlot.min.css'
  import { axisTime, dateTime } from '../../format'
  import { alone, spread, tipAt } from '../../usage'

  type Props = {
    label: string
    times: number[]
    columns: (number | null)[][]
    lines: Line[]
    from: number
    to: number
    format: (n: number) => string
    /** Fixed top of the scale. Without it the scale follows the data. */
    max?: number
    limit?: number
    binary?: boolean
    sync: string
    big?: boolean
    /** What stands next to the newest point of each line. */
    mark?: 'value' | 'name'
    /** Dims every other line. */
    focus?: number | null
    hover?: number | null
  }
  let {
    label, times, columns, lines, from, to, format, max, limit, binary = false, sync, big = false, mark, focus = null, hover = $bindable(null),
  }: Props = $props()

  let plot: uPlot | undefined
  /** The arrow keys moved the point, not the pointer. */
  let keyed = false
  /** The hovered point and the plot area, in px of the wrapper, while the pointer or the keyboard is on this chart. Synced charts get none. */
  let tip = $state<{ x: number; y: number; left: number; top: number; width: number; height: number } | null>(null)
  let tipWidth = $state(0)
  let tipHeight = $state(0)
  const at = $derived(hover ?? times.length - 1)
  const rows = $derived([
    ...lines.map((l, i) => ({ name: l.name ?? '', color: l.color, dash: l.dash ?? [], value: columns[i]?.[at] ?? null })),
    ...(limit === undefined ? [] : [{ name: 'Limit', color: '--c-ink', dash: [2, 4], value: limit }]),
  ])
  const text = $derived(times[at] === undefined ? 'No data' : `${dateTime(times[at])}: ${rows.map((r) => `${r.name} ${r.value === null ? 'no data' : format(r.value)}`).join(', ')}`)
  const place = $derived(tip && tipAt(tip.x, tip.y, tipWidth, tipHeight, tip.width, tip.height))

  function track(u: uPlot) {
    hover = u.cursor.left! < 0 ? null : (u.cursor.idx ?? null)
    if (u.cursor.event) keyed = false
    const i = hover
    if (i === null || (!u.cursor.event && !keyed)) return void (tip = null)
    const ys = columns.flatMap((c) => (c[i] == null ? [] : [u.valToPos(c[i], 'y')]))
    const { offsetLeft: left, offsetTop: top, clientWidth: width, clientHeight: height } = u.over
    tip = { x: u.valToPos(times[i]!, 'x'), y: ys.length ? Math.min(...ys) : 0, left, top, width, height }
  }

  function key(e: KeyboardEvent) {
    const last = times.length - 1
    const to = hover === null && e.key.startsWith('Arrow') ? last : { ArrowLeft: at - 1, ArrowRight: at + 1, Home: 0, End: last, Escape: -1 }[e.key]
    if (!plot || to === undefined || last < 0) return
    e.preventDefault()
    keyed = to >= 0
    point(keyed ? Math.min(Math.max(to, 0), last) : -1)
  }

  /** Puts the point on index `i`, or takes it away for -1. */
  function point(i: number) {
    plot?.setCursor(i < 0 ? { left: -10, top: -10 } : { left: plot.valToPos(times[i]!, 'x'), top: 0 })
  }

  function draw(el: HTMLElement) {
    const css = (name: string) => getComputedStyle(el).getPropertyValue(name)
    const narrow = () => el.clientWidth < 480
    const named = () => mark === 'name' && el.clientWidth >= 640
    const size = () => ({ width: el.clientWidth || 300, height: !big ? 130 : narrow() ? 220 : 300 })
    const font = (px: number, weight = 400) => `${weight} ${px}px Geist, sans-serif`
    const axis = { stroke: () => css('--c-muted-ink'), ticks: { show: false }, font: font(10) }

    function drawLimit(u: uPlot) {
      if (limit === undefined) return
      const { ctx, bbox } = u
      const y = Math.round(u.valToPos(limit, 'y', true))
      ctx.save()
      ctx.strokeStyle = css('--c-ink')
      ctx.setLineDash([2, 4])
      ctx.beginPath()
      ctx.moveTo(bbox.left, y)
      ctx.lineTo(bbox.left + bbox.width, y)
      ctx.stroke()
      ctx.restore()
    }

    function drawMarks(u: uPlot) {
      if (!mark) return
      const { ctx, bbox } = u
      const r = devicePixelRatio
      const ends = lines.flatMap((line, i) => {
        const k = columns[i]!.findLastIndex((v) => v !== null)
        if (k < 0) return []
        const v = columns[i]![k]!
        return [{ i, color: css(line.color), text: mark === 'name' ? (line.name ?? '') : format(v), x: u.valToPos(times[k]!, 'x', true), y: u.valToPos(v, 'y', true) }]
      })
      const above = mark === 'value' ? 14 * r : 0
      const ys = spread(ends.map((e) => Math.max(e.y - above, bbox.top)), 14 * r, bbox.top, bbox.top + bbox.height - 7 * r)
      ctx.save()
      ctx.font = font(11 * r, 600)
      ctx.textBaseline = 'middle'
      ctx.textAlign = 'left'
      ends.forEach((e, n) => {
        ctx.globalAlpha = focus === null || focus === e.i ? 1 : 0.25
        ctx.beginPath()
        ctx.arc(e.x, e.y, 3.5 * r, 0, 7)
        ctx.fillStyle = e.color
        ctx.fill()
        ctx.lineWidth = 1.5 * r
        ctx.strokeStyle = css('--c-card')
        ctx.stroke()
        if (mark === 'name' && !named()) return
        const text = e.text.length > 15 ? `${e.text.slice(0, 14)}…` : e.text
        const width = ctx.measureText(text).width
        const x = mark === 'name' ? e.x + 9 * r : Math.max(bbox.left, Math.min(e.x - width / 2, bbox.left + bbox.width + 8 * r - width))
        ctx.fillStyle = css('--c-card')
        ctx.fillRect(x - 2 * r, ys[n]! - 7 * r, width + 4 * r, 14 * r)
        ctx.fillStyle = e.color
        ctx.fillText(text, x, ys[n]!)
      })
      ctx.restore()
    }

    const build = () => new uPlot(
      {
        ...size(),
        padding: [mark === 'value' ? 20 : 10, () => (named() ? 124 : 18), 0, 0],
        legend: { show: false },
        focus: { alpha: 0.25 },
        cursor: { y: false, drag: { x: false, y: false }, sync: { key: sync } },
        scales: {
          x: { range: () => [from, to] },
          y: { range: (_u, _min, top) => [0, max ?? Math.max((top ?? 0) * 1.1, binary ? 1024 : 1)] },
        },
        axes: [
          {
            ...axis,
            grid: { show: false },
            space: () => (narrow() ? 88 : 64),
            size: 24,
            values: (_u, splits) => {
              const labels = splits.map((t) => axisTime(t, to - from))
              return labels.map((l, i) => (l === labels[i - 1] ? '' : l))
            },
          },
          {
            ...axis,
            grid: { stroke: () => css('--c-line'), width: 1, dash: [3, 3] },
            space: () => (narrow() ? 44 : 34),
            size: binary ? 70 : 44,
            values: (_u, splits) => splits.map((v) => format(v)),
            ...(binary && { incrs: Array.from({ length: 50 }, (_, i) => 2 ** i) }),
          },
        ],
        series: [
          {},
          ...lines.map(
            (line): uPlot.Series => ({
              stroke: () => css(line.color),
              fill: line.fill
                ? (u) => {
                    const { top, height } = u.bbox
                    const fade = u.ctx.createLinearGradient(0, top || 0, 0, (top || 0) + (height || 1))
                    fade.addColorStop(0, css('--c-glow'))
                    fade.addColorStop(1, 'transparent')
                    return fade
                  }
                : undefined,
              width: 1.5,
              dash: line.dash,
              // No points, but a value between two gaps has no line and would be invisible.
              points: { show: false, size: 4, fill: () => css(line.color), filter: (u, i) => alone(u.data[i]!) },
            }),
          ),
        ],
        hooks: {
          setCursor: [track],
          draw: [drawLimit, drawMarks],
        },
      },
      [[], ...lines.map(() => [])],
      el,
    )
    // New data must not rebuild the plot. A caller whose lines change wraps it in {#key}.
    plot = untrack(build)
    const u = plot
    $effect(() => u.setData([times, ...columns] as uPlot.AlignedData))
    $effect(() => u.setSeries(focus === null ? null : focus + 1, { focus: true }))

    const resize = new ResizeObserver(() => u.setSize(size()))
    resize.observe(el)
    const repaint = () => u.redraw()
    document.fonts.load(font(10)).then(repaint, () => {})
    const theme = new MutationObserver(repaint)
    theme.observe(document.documentElement, { attributeFilter: ['data-theme'] })
    return () => {
      theme.disconnect()
      resize.disconnect()
      u.destroy()
      plot = undefined
    }
  }
</script>

<!-- A slider: the arrow keys move the point, and a screen reader reads its time and values. -->
<div
  role="slider"
  tabindex="0"
  aria-label={label}
  aria-valuemin={0}
  aria-valuemax={Math.max(times.length - 1, 0)}
  aria-valuenow={Math.max(at, 0)}
  aria-valuetext={text}
  class="relative min-w-0"
  onkeydown={key}
  onblur={() => keyed && ((keyed = false), point(-1))}
>
  <div class="overflow-hidden" {@attach draw}></div>
  <div
    class="bg-card pointer-events-none absolute top-0 left-0 z-10 grid gap-1 rounded-lg border px-2.5 py-2 text-xs whitespace-nowrap shadow-lg {place ? '' : 'invisible'}"
    style:translate={place && tip ? `${tip.left + place.left}px ${tip.top + place.top}px` : undefined}
    bind:offsetWidth={tipWidth}
    bind:offsetHeight={tipHeight}
    aria-hidden="true"
  >
    {#if times[at] !== undefined}<span class="text-muted-ink">{dateTime(times[at])}</span>{/if}
    {#each rows as r, i (i)}
      <span class="flex items-center gap-2">
        <svg class="h-2 w-4 shrink-0" viewBox="0 0 16 8"><path d="M0 4h16" stroke="var({r.color})" stroke-width="2" stroke-dasharray={r.dash.join(' ')} /></svg>
        <span class="max-w-40 min-w-0 flex-1 truncate">{r.name}</span>
        <span class="ml-3 font-medium">{r.value === null ? 'no data' : format(r.value)}</span>
      </span>
    {/each}
  </div>
</div>
