<script lang="ts">
  import { onDestroy, untrack } from 'svelte'
  import { arrange, box, CARD, center, fit, linePath, reveal, within, zoomAt, type Camera, type Node } from '../../../canvas'
  import { projectHref, serviceHref } from '../../../nav'
  import { activity, broken, countChanges, linkedIcon, type Service } from '../../../projects'
  import type { Linked } from '../../../types'
  import { isAdmin } from '../../../store.svelte'
  import Icon from '../../atoms/icon.svelte'
  import ServiceLogo from '../../molecules/service-logo.svelte'
  import AgentProposalMark from '../agent/agent-proposal-mark.svelte'
  import ServiceState from '../service/service-state.svelte'

  type Place = { id: string; x: number; y: number }
  type Props = {
    project: string
    services: Service[]
    /** Used services of shared projects. Their places belong to their own project, so the canvas finds one each time. */
    linked: Linked[]
    selected: string | undefined
    /** The part of the width the panel leaves free. */
    free: number
    onmove: (places: Place[]) => void
  }
  let { project, services, linked, selected, free, onmove }: Props = $props()

  const STEP = 24
  const id = $props.id()
  let view: HTMLElement
  let width = $state(0)
  let height = $state(0)
  let camera = $state.raw<Camera>({ x: 0, y: 0, k: 1 })
  let smooth = $state(false)
  /** The card in the hand. It is saved when it is put down. */
  let held = $state.raw<Place | null>(null)
  let saving: ReturnType<typeof setTimeout> | undefined

  const own = $derived(services.map((s): Node => ({ id: s.id, x: s.x, y: s.y, strips: s.volumes.length, uses: s.uses })))
  const nodes = $derived([...own, ...linked.map((l): Node => ({ id: l.id, x: 0, y: 0, strips: 0, uses: [] }))])
  const places = $derived(arrange(nodes))
  const boxes = $derived(
    new Map(nodes.map((n) => [n.id, box({ ...n, ...(held?.id === n.id ? { x: held.x, y: held.y } : places.get(n.id)!) })])),
  )
  const lines = $derived(
    services.flatMap((s) =>
      s.uses.flatMap((used) => {
        const [a, b] = [boxes.get(s.id), boxes.get(used)]
        return a && b && used !== s.id ? [{ key: `${s.id} ${used}`, path: linePath(a, b), on: s.id === selected || used === selected }] : []
      }),
    ),
  )

  function look(next: Camera, animated = true) {
    smooth = animated
    camera = next
  }
  /** The bar of waiting changes is at the top. */
  const BAR = 48
  function whole(): Camera {
    const c = fit([...boxes.values()], width * free, height - BAR)
    // One step of Zoom out more than a tight fit: the cards get room around them.
    return zoomAt({ ...c, y: c.y + BAR }, (width * free) / 2, BAR + (height - BAR) / 2, c.k * 0.8)
  }
  const showAll = (animated = true) => look(whole(), animated)

  // Once the size is known. Later only the person moves the view, or the panel that opens.
  let shown = false
  /** The view before the panel opened, or null when the page opened with the panel: closing it goes back there. */
  let before: Camera | null | undefined
  $effect(() => {
    if (!width || !height) return
    if (shown && !selected) {
      if (before !== undefined) untrack(() => look(before ?? whole()))
      before = undefined
      return
    }
    const [first, card] = [!shown, selected ? untrack(() => boxes.get(selected)) : undefined]
    shown = true
    if (card && before === undefined) before = first ? null : untrack(() => camera)
    untrack(() => {
      if (first) showAll(false)
      // Opened with the panel: readable is worth more than complete.
      if (first && card) camera = zoomAt(camera, 0, 0, Math.max(camera.k, 0.75))
      // A card that is in sight stays where it is.
      const c = card && reveal(camera, card, width * free, height)
      if (c && (first || c.x !== camera.x || c.y !== camera.y)) look(center(camera, card, width * free, height), !first)
    })
  })

  function put(place: Place) {
    // 0,0 stands for a card without a place.
    const at = { id: place.id, x: within(place.x) || 1, y: within(place.y) }
    // The places the canvas chose are saved too, or they would change with this one.
    const others = own.flatMap((n) => {
      const p = places.get(n.id)!
      return n.id !== at.id && (p.x !== n.x || p.y !== n.y) ? [{ id: n.id, ...p }] : []
    })
    onmove([...others, at])
    held = null
  }

  // Mouse, pen and touch. One pointer moves a card or the ground, two zoom.
  const pointers = new Map<number, { x: number; y: number }>()
  let grab: { card: string | null; x: number; y: number; from: { x: number; y: number } } | null = null
  let dragged = false
  let moving = $state(false)
  const at = (e: PointerEvent | WheelEvent) => {
    const r = view.getBoundingClientRect()
    return { x: e.clientX - r.left, y: e.clientY - r.top }
  }

  function ondown(e: PointerEvent) {
    if (e.button || pointers.size > 1) return
    dragged = pointers.size > 0
    smooth = false
    const p = at(e)
    pointers.set(e.pointerId, p)
    if (pointers.size > 1) {
      grab = held = null
      return
    }
    const card = isAdmin() ? ((e.target as Element).closest<HTMLElement>('[data-card]')?.dataset.card ?? null) : null
    const from = card ? boxes.get(card)! : camera
    grab = { card, ...p, from: { x: from.x, y: from.y } }
  }

  function onmoved(e: PointerEvent) {
    const before = pointers.get(e.pointerId)
    if (!before) return
    const p = at(e)
    if (pointers.size > 1) {
      const other = [...pointers].find(([key]) => key !== e.pointerId)![1]
      const span = (a: { x: number; y: number }) => Math.hypot(a.x - other.x, a.y - other.y) || 1
      const mid = { x: (p.x + other.x) / 2, y: (p.y + other.y) / 2 }
      const next = zoomAt(camera, mid.x, mid.y, (camera.k * span(p)) / span(before))
      camera = { ...next, x: next.x + (p.x - before.x) / 2, y: next.y + (p.y - before.y) / 2 }
    } else if (grab) {
      const [dx, dy] = [p.x - grab.x, p.y - grab.y]
      // A click with a shaking hand is still a click.
      if (!dragged && Math.hypot(dx, dy) < 4) return
      if (!dragged) view.setPointerCapture(e.pointerId)
      dragged = moving = true
      if (grab.card) held = { id: grab.card, x: grab.from.x + dx / camera.k, y: grab.from.y + dy / camera.k }
      else camera = { ...camera, x: grab.from.x + dx, y: grab.from.y + dy }
    }
    pointers.set(e.pointerId, p)
  }

  function onup(e: PointerEvent) {
    if (!pointers.delete(e.pointerId)) return
    moving = false
    if (held && grab?.card) {
      if (e.type === 'pointerup') put(held)
      else held = null
    }
    grab = null
    // The finger that stays goes on moving the ground.
    const [rest] = pointers.values()
    if (rest) grab = { card: null, ...rest, from: { x: camera.x, y: camera.y } }
  }

  function onwheel(e: WheelEvent) {
    e.preventDefault()
    smooth = false
    const p = at(e)
    const unit = e.deltaMode === 1 ? 16 : 1
    if (e.ctrlKey || e.metaKey) camera = zoomAt(camera, p.x, p.y, camera.k * Math.exp(-Math.max(-60, Math.min(60, e.deltaY * unit)) / 180))
    else camera = { ...camera, x: camera.x - (e.shiftKey && !e.deltaX ? e.deltaY : e.deltaX) * unit, y: camera.y - (e.shiftKey && !e.deltaX ? 0 : e.deltaY) * unit }
  }

  function onkeydown(e: KeyboardEvent, card: string) {
    const way = { ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1] }[e.key]
    if (!way || !e.altKey || !isAdmin()) return
    e.preventDefault()
    if (held && held.id !== card) settle()
    const b = boxes.get(card)!
    held = { id: card, x: b.x + way[0]! * STEP, y: b.y + way[1]! * STEP }
    look(reveal(camera, boxes.get(card)!, width * free, height), false)
    clearTimeout(saving)
    saving = setTimeout(settle, 600)
  }
  function settle() {
    clearTimeout(saving)
    if (held && !grab) put(held)
  }
  onDestroy(settle)

  const zoom = (by: number) => look(zoomAt(camera, (width * free) / 2, height / 2, camera.k * by))
</script>

<!-- The cards are links and the buttons zoom, so nothing here needs a pointer. -->
<!-- svelte-ignore a11y_no_static_element_interactions -->
<div
  bind:this={view}
  bind:clientWidth={width}
  bind:clientHeight={height}
  class="dots absolute inset-0 touch-none overflow-clip select-none {moving ? 'cursor-grabbing' : 'cursor-grab'}"
  style:background-size="{24 * camera.k}px {24 * camera.k}px"
  style:background-position="{camera.x}px {camera.y}px"
  onpointerdown={ondown}
  onpointermove={onmoved}
  onpointerup={onup}
  onpointercancel={onup}
  onclickcapture={(e) => {
    if (!dragged || !e.detail) return
    e.preventDefault()
    e.stopPropagation()
    dragged = false
  }}
  ondragstart={(e) => e.preventDefault()}
  {onwheel}
>
  <div class="absolute top-0 left-0 origin-top-left {smooth ? 'transition-transform duration-200' : ''}" style:transform="translate({camera.x}px, {camera.y}px) scale({camera.k})">
    <svg class="absolute overflow-visible" width="1" height="1" aria-hidden="true">
      <defs>
        {#each [['', 'fill-field'], ['-on', 'fill-primary']] as [end, fill] (end)}
          <marker id="{id}{end}" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="8" markerHeight="8" orient="auto"><path d="M0 0L8 4L0 8z" class={fill} /></marker>
        {/each}
      </defs>
      {#each lines as l (l.key)}
        <path d={l.path} fill="none" class={l.on ? 'stroke-primary' : 'stroke-field flow'} stroke-width={l.on ? 1.5 : 1} stroke-dasharray={l.on ? undefined : '5 5'} marker-end="url(#{id}{l.on ? '-on' : ''})" />
        {#if l.on}<path d={l.path} fill="none" class="stroke-primary flow" stroke-width="3" stroke-linecap="round" stroke-dasharray="2 18" />{/if}
      {/each}
    </svg>
    {#each services as s (s.id)}
      {@const b = boxes.get(s.id)!}
      {@const config = s.app?.config}
      {@const changes = config?.pending ? countChanges([config]) : 0}
      {@const fresh = s.app?.status === 'new'}
      {@const failing = s.app?.status === 'failing' ? s.app.failing : null}
      {@const bad = broken(config?.refs ?? s.external?.refs ?? []).length > 0}
      <div class="absolute" style:transform="translate({b.x}px, {b.y}px)" style:width="{CARD.w}px">
        <a
          href={serviceHref(project, s.id)}
          data-card={s.id}
          draggable="false"
          aria-describedby={isAdmin() ? `${id}-hint` : undefined}
          aria-current={s.id === selected ? 'true' : undefined}
          onkeydown={(e) => onkeydown(e, s.id)}
          onfocus={(e) => e.currentTarget.matches(':focus-visible') && look(reveal(camera, b, width * free, height))}
          class="relative z-10 flex flex-col rounded-xl! border p-5 shadow-sm
            {s.id === selected ? 'border-primary' : 'hover:border-field'}
            {changes ? (fresh ? 'tint-ok' : 'tint-s2') : 'bg-card'}"
          style:height="{CARD.h}px"
        >
          <span class="flex items-start gap-3">
            <span class="text-muted-ink mt-0.5 [&>svg]:size-5"><ServiceLogo image={s.app?.image} runtime={s.app?.runtime} kind={s.external?.icon} icon={s.icon} /></span>
            <span class="min-w-0 flex-1">
              <span class="block truncate text-base font-semibold" title={s.name}>{s.name}</span>
              {#if s.app?.domains.length}<span class="text-primary block truncate text-sm" title={s.app.domains.join(', ')}>{s.app.domains[0]}</span>{/if}
            </span>
            {#if changes}<span class="rounded-md px-1.5 py-0.5 text-xs font-medium {fresh ? 'bg-ok/15 text-ok' : 'bg-s2/15 text-s2'}">{fresh ? 'New' : 'Edited'}</span>{/if}
          </span>
          <span class="mt-auto flex min-w-0 items-end justify-between gap-2">
            {#if fresh && changes && !s.app?.latest}<span class="text-muted-ink text-sm">Ready to deploy</span>{:else}<ServiceState service={s} why={false} />{/if}
            {#if changes && !fresh && !failing}<span class="text-muted-ink text-xs whitespace-nowrap">{changes} {changes === 1 ? 'change' : 'changes'}</span>{/if}
          </span>
          {#if bad}<span class="text-warn flex items-center gap-1.5 text-xs"><Icon name="alert" />Broken reference</span>{/if}
          <!-- The card has room for four lines below the name: a deploy that runs takes the one of the reason. -->
          {#if failing && !activity(s.app!)}<span class="text-muted-ink truncate text-xs" title={failing.why}>{failing.why}</span>{/if}
        </a>
        {#if s.app}<span class="absolute -top-3.5 right-4 z-20"><AgentProposalMark {project} app={s.id} /></span>{/if}
        {#each s.volumes as volume (volume)}
          <div class="bg-tile text-muted-ink -mt-3 flex items-end gap-2.5 rounded-xl! border px-5 pb-3 text-sm" style:height="{CARD.strip + 12}px"><Icon name="volume" /><span class="truncate" title={volume}>{volume}</span><span class="sr-only">Volume of {s.name}</span></div>
        {/each}
      </div>
    {/each}
    {#each linked as l (l.id)}
      {@const b = boxes.get(l.id)!}
      <div class="absolute" style:transform="translate({b.x}px, {b.y}px)" style:width="{CARD.w}px">
        <a
          href={projectHref(l.project_id)}
          draggable="false"
          onfocus={(e) => e.currentTarget.matches(':focus-visible') && look(reveal(camera, b, width * free, height))}
          class="bg-card hover:border-field relative z-10 flex flex-col rounded-xl! border border-dashed p-5"
          style:height="{CARD.h}px"
        >
          <span class="flex items-start gap-3">
            <span class="text-muted-ink mt-0.5 [&>svg]:size-5"><Icon name={linkedIcon(l)} /></span>
            <span class="min-w-0 flex-1">
              <span class="block truncate text-base font-semibold" title={l.name}>{l.name}</span>
              <span class="text-muted-ink block truncate text-sm" title={l.project}>from {l.project}</span>
            </span>
          </span>
          <span class="text-muted-ink mt-auto text-xs">Shared project. Open it to change this service.</span>
        </a>
      </div>
    {/each}
  </div>
</div>
<p id="{id}-hint" hidden>Alt and the arrow keys move this card.</p>

<div class="absolute bottom-4 left-4 grid" role="group" aria-label="View">
  <button class="tool" aria-label="Zoom in" onclick={() => zoom(1.25)}><Icon name="plus" /></button>
  <button class="tool -mt-px" aria-label="Zoom out" onclick={() => zoom(0.8)}><Icon name="minus" /></button>
  <button class="tool -mt-px" aria-label="Show everything" onclick={() => showAll()}><Icon name="fit" /></button>
</div>
