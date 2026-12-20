<script lang="ts">
  import { tick } from 'svelte'
  import { places, search } from '../../../search'
  import { isAdmin, store } from '../../../store.svelte'
  import Icon from '../../atoms/icon.svelte'
  import SearchInput from '../../molecules/search-input.svelte'

  let { onclose }: { onclose: () => void } = $props()
  const MOST = 20
  const id = $props.id()
  let dialog: HTMLDialogElement
  let list = $state<HTMLElement>()
  let text = $state('')
  let active = $state(0)
  const found = $derived(search(places({ servers: store.servers ?? [], projects: store.deploys ? store.projects : null, agents: !!store.agents, admin: isAdmin() }), text))
  const shown = $derived(text.trim() ? found.slice(0, MOST) : found)
  // Live news can make the list shorter.
  const at = $derived(Math.min(active, shown.length - 1))

  async function move(to: number) {
    active = (to + shown.length) % shown.length
    await tick()
    list?.children[active]?.scrollIntoView({ block: 'nearest' })
  }
  function onkeydown(e: KeyboardEvent) {
    if (e.isComposing || !shown.length) return
    if (e.key === 'ArrowDown') move(at + 1)
    else if (e.key === 'ArrowUp') move(at - 1)
    else if (e.key === 'Enter') (list?.children[at] as HTMLElement | undefined)?.click()
    else return
    e.preventDefault()
  }
</script>

<dialog bind:this={dialog} class="card bg-card text-ink mx-auto mt-3 mb-auto w-[min(36rem,calc(100vw-1.5rem))] max-w-none overflow-hidden border sm:mt-[12vh]" aria-label="Search" {onclose} onclick={(e) => e.target === dialog && dialog.close()} {@attach (el) => el.showModal()}>
  <div class="border-b p-3">
    <SearchInput
      class="flex-1"
      bind:value={text}
      oninput={() => ((active = 0), list?.scrollTo(0, 0))}
      {onkeydown}
      placeholder="Server, project or page"
      role="combobox"
      aria-label="Search servers, projects and pages"
      aria-autocomplete="list"
      aria-expanded={shown.length > 0}
      aria-controls="{id}-list"
      aria-activedescendant={shown.length ? `${id}-${at}` : undefined}
      onescape={() => dialog.close()}
    />
  </div>
  <div bind:this={list} id="{id}-list" class="max-h-[min(26rem,60dvh)] overflow-y-auto overscroll-contain p-2 empty:hidden" role="listbox" aria-label="Places">
    {#each shown as p, i (p.href)}
      <!-- Closes before the router moves the focus to the new page. -->
      <a href={p.href} id="{id}-{i}" role="option" tabindex="-1" aria-selected={i === at} class="aria-selected:bg-muted flex min-h-10 scroll-my-2 items-center gap-2.5 rounded-md px-2 text-sm" onpointermove={() => (active = i)} onclick={() => dialog.close()}>
        <span class="text-muted-ink"><Icon name={p.icon} /></span>
        <span class="min-w-0 flex-1 truncate">{p.title}</span>
        {#if p.note}<span class="text-muted-ink max-w-1/2 truncate text-xs">{p.note}</span>{/if}
      </a>
    {/each}
  </div>
  <p role="status" class="text-muted-ink text-xs {!shown.length ? 'p-4' : found.length > shown.length ? 'border-t px-4 py-2' : 'sr-only'}">
    {!found.length ? 'Nothing has this name.' : found.length > shown.length ? `${shown.length} of ${found.length} places. Type more to see the others.` : `${found.length} ${found.length === 1 ? 'place' : 'places'}`}
  </p>
</dialog>
