<script lang="ts">
  import { tick, type Snippet } from 'svelte'
  import { route } from '../../router.svelte'

  type Props = {
    /** Name of the button and of the menu. */
    label: string
    button: Snippet
    /** row: as wide as its place, and the button snippet lays itself out. crumb: plain text in a breadcrumb, a background on hover. */
    variant?: 'icon' | 'more' | 'row' | 'crumb'
    /** Place and width of the panel. */
    panelClass: string
    onopen?: () => void
    /** A filter field above the items. */
    top?: Snippet
    /** Items carry role="menuitem" or "menuitemradio" and tabindex="-1". */
    children: Snippet
    /** The last items, always in view. */
    bottom?: Snippet
    /** Also opens while a mouse is over it. */
    hover?: boolean
  }
  let { label, button, variant = 'icon', panelClass, onopen, top, children, bottom, hover = false }: Props = $props()

  const LOOK = {
    icon: 'icon-btn',
    more: 'text-muted-ink hover:text-ink hover:bg-muted grid size-10 place-items-center rounded-md',
    row: 'hover:bg-muted aria-expanded:bg-muted block w-full min-w-0 rounded-lg text-left text-sm',
    // The negative margin keeps the text where it stood without the button.
    crumb: 'hover:bg-muted aria-expanded:bg-muted -mx-1 flex max-w-[calc(100%+0.5rem)] min-w-0 rounded-md px-1 text-left',
  }
  const id = $props.id()
  let open = $state(false)
  let root: HTMLElement
  let trigger: HTMLElement
  let list = $state<HTMLElement>()
  let typed = ''
  let typedAt = 0
  /** Open only because of the mouse: the focus stays where it was, and a click keeps the menu open. */
  let hovering = false
  let leaving: ReturnType<typeof setTimeout> | undefined

  const items = () => [...(list?.querySelectorAll<HTMLElement>('[role^=menuitem]') ?? [])]

  async function show() {
    onopen?.()
    hovering = false
    open = true
    await tick()
    const all = items()
    const target = root.querySelector('input') ?? all.find((i) => i.ariaChecked === 'true') ?? all[0] ?? list
    target?.focus()
  }

  function enter(e: PointerEvent) {
    clearTimeout(leaving)
    if (!hover || open || e.pointerType !== 'mouse') return
    onopen?.()
    open = hovering = true
  }

  /** Waits a moment, so that the mouse can cross the gap to the menu. */
  function leave() {
    leaving = setTimeout(() => hovering && hide(false), 200)
  }

  function hide(refocus = true) {
    open = false
    if (refocus) trigger.focus()
  }

  // Navigation closes the menu, also with the back button.
  $effect(() => {
    void route.current
    open = false
  })

  function onkeydown(e: KeyboardEvent) {
    const all = items()
    const at = all.indexOf(document.activeElement as HTMLElement)
    const filtering = e.target instanceof HTMLInputElement
    const move = (to: number) => {
      e.preventDefault()
      all[(to + all.length) % all.length]?.focus()
    }
    if (e.key === 'Escape') {
      // The drawer is a dialog: without this, Escape closes it too.
      e.preventDefault()
      e.stopPropagation()
      hide()
    } else if (e.key === 'Tab' && !filtering) hide()
    else if (e.key === 'ArrowDown') move(at + 1)
    else if (e.key === 'ArrowUp') move(at < 0 ? -1 : at - 1)
    else if (filtering) {
      if (e.key === 'Enter') all[0]?.click()
    } else if (e.key === 'Home') move(0)
    else if (e.key === 'End') move(-1)
    else if (e.key === ' ' && all[at]) {
      e.preventDefault()
      all[at].click()
    } else if (e.key.length === 1 && !e.metaKey && !e.ctrlKey && !e.altKey) {
      typed = e.timeStamp - typedAt > 700 ? e.key.toLowerCase() : typed + e.key.toLowerCase()
      typedAt = e.timeStamp
      all.find((i) => (i.dataset.name ?? i.textContent ?? '').trim().toLowerCase().startsWith(typed))?.focus()
    }
  }
</script>

<svelte:window
  onpointerdown={(e) => {
    if (open && !root.contains(e.target as Node)) hide(false)
  }}
  onkeydown={(e) => {
    if (e.key === 'Escape' && open && hovering) hide(false)
  }}
/>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div
  bind:this={root}
  onpointerenter={enter}
  onpointerleave={leave}
  class="relative min-w-0"
  onfocusout={(e) => {
    if (open && e.relatedTarget && !root.contains(e.relatedTarget as Node)) hide(false)
  }}
>
  <button
    bind:this={trigger}
    type="button"
    class={LOOK[variant]}
    aria-label={label}
    aria-haspopup="menu"
    aria-expanded={open}
    aria-controls={open ? id : undefined}
    onclick={() => (open && !hovering ? hide() : show())}
    onkeydown={(e) => {
      if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return
      e.preventDefault()
      show()
    }}>{@render button()}</button
  >
  {#if open}
    <!-- svelte-ignore a11y_no_static_element_interactions, a11y_click_events_have_key_events -->
    <div
      class="bg-card absolute z-30 mt-1.5 flex max-h-[min(30rem,calc(100dvh-5rem))] flex-col rounded-lg border font-sans shadow-lg {panelClass}"
      {onkeydown}
      onclick={(e) => {
        if ((e.target as Element).closest('[role^=menuitem]')) hide()
      }}
    >
      {@render top?.()}
      <div bind:this={list} {id} role="menu" aria-label={label} tabindex="-1" class="flex min-h-0 flex-col outline-none">
        <div role="none" class="min-h-0 overflow-y-auto overscroll-contain p-1">{@render children()}</div>
        {#if bottom}<div role="none" class="border-t p-1">{@render bottom()}</div>{/if}
      </div>
    </div>
  {/if}
</div>
