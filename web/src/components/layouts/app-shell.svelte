<script module lang="ts">
  // Outside of the component, so that the choice stays after a visit to a project.
  let folded = $state(read())

  function read() {
    try {
      return localStorage.getItem('sidebar') === 'folded'
    } catch {
      return false
    }
  }
</script>

<script lang="ts">
  import type { Snippet } from 'svelte'
  import { route } from '../../router.svelte'
  import { store } from '../../store.svelte'
  import type { ServerSummary } from '../../types'
  import Button from '../atoms/button.svelte'
  import Icon from '../atoms/icon.svelte'
  import SelectServer from '../molecules/select-server.svelte'
  import UserMenu from '../molecules/user-menu.svelte'
  import AppSidebar from './app-sidebar.svelte'

  type Props = {
    current: ServerSummary | undefined
    title: string
    /** Muted before the title. The server by default. */
    parent?: string
    /** In place of the parent and the title: switchers that name them. */
    crumbs?: Snippet
    /** The content fills what is below the top bar, without padding, for a canvas. */
    full?: boolean
    /** The right end of the top bar. */
    /** In the middle of the top bar on wide screens, beside the tools on small ones. */
    search: Snippet
    tools: Snippet
    logout: () => void
    /** A second side bar on wide screens, for the sections of a page. */
    second?: Snippet
    children: Snippet
  }
  let { current, title, parent = current?.name, crumbs, full = false, search, tools, logout, second, children }: Props = $props()
  let drawer = $state<HTMLDialogElement>()
  function fold() {
    folded = !folded
    try {
      if (folded) localStorage.setItem('sidebar', 'folded')
      else localStorage.removeItem('sidebar')
    } catch {
      // Storage is blocked, so the choice lasts until the page is closed.
    }
  }

  $effect(() => {
    void route.current.path
    drawer?.close()
  })
  $effect(() => {
    if (store.adding) drawer?.close()
  })
  // Turning a tablet can bring the sidebar back while the drawer is open.
  $effect(() => {
    const large = matchMedia('(width >= 64rem)')
    const close = () => drawer?.close()
    large.addEventListener('change', close)
    return () => large.removeEventListener('change', close)
  })
</script>

<aside class="bg-sidebar safe-top fixed inset-y-0 left-0 z-20 hidden flex-col border-r transition-[width] duration-200 lg:flex {folded ? 'w-12' : 'w-64'}">
  <div class="grid h-14 shrink-0 items-center px-1.5 {folded ? 'justify-center' : ''}"><SelectServer {current} look={folded ? 'icon' : 'row'} /></div>
  <AppSidebar {current} {folded} />
</aside>
<!-- Small screens get the same navigation in a drawer. A modal dialog traps the focus and closes on Escape. -->
<dialog bind:this={drawer} class="drawer bg-sidebar text-ink safe-top m-0 h-dvh max-h-none w-72 max-w-[85vw] border-r" aria-label="Menu" onclick={(e) => e.target === drawer && drawer.close()}>
  <div class="flex h-full flex-col">
    <div class="flex h-14 shrink-0 items-center gap-1 px-1.5">
      <div class="min-w-0 flex-1"><SelectServer {current} /></div>
      <Button variant="icon" aria-label="Close menu" onclick={() => drawer?.close()}><Icon name="close" /></Button>
    </div>
    <AppSidebar {current} />
  </div>
</dialog>
{#if second}
  <!-- Below the top bar, which runs on over it. -->
  <aside class="bg-sidebar fixed top-[calc(3.5rem+env(safe-area-inset-top))] bottom-0 z-10 hidden w-60 flex-col overflow-y-auto border-r transition-[left] duration-200 lg:flex {folded ? 'left-12' : 'left-64'}">{@render second()}</aside>
{/if}
<div class="transition-[padding] duration-200 {folded ? 'lg:pl-12' : 'lg:pl-64'}">
  <header class="bg-bg safe-x safe-top sticky top-0 z-30 border-b lg:pr-3 lg:pl-2">
    <!-- One pixel less, for the line below. -->
    <div class="flex h-[47px] items-center gap-1 lg:grid lg:h-[55px] lg:grid-cols-[minmax(0,1fr)_auto_minmax(0,1fr)] lg:gap-3">
      <div class="mr-auto flex min-w-0 items-center gap-1">
        <Button variant="icon" class="-ml-2 lg:hidden" aria-label="Open menu" onclick={() => drawer?.showModal()}><Icon name="sidebar" /></Button>
        <Button variant="icon" class="max-lg:hidden" aria-label={folded ? 'Open the side bar' : 'Fold the side bar'} onclick={fold}><Icon name="sidebar" /></Button>
        <span class="bg-line mr-2 ml-1 h-4 w-px shrink-0" aria-hidden="true"></span>
        <div class="flex min-w-0 gap-1.5 pr-2 font-medium">
          {#if crumbs}{@render crumbs()}{:else}
          {#if parent}<span class="text-muted-ink truncate max-sm:hidden" title={parent}>{parent}</span><span class="text-muted-ink max-sm:hidden" aria-hidden="true">/</span>{/if}
          <span class="truncate">{title}</span>
          {/if}
        </div>
      </div>
      <div class="flex justify-center">{@render search()}</div>
      <div class="flex items-center justify-end gap-1">{@render tools()}<UserMenu {logout} /></div>
    </div>
  </header>
  <!-- below-bar: where content that sticks or is jumped to stays clear of the top bar, with the space of pt-7. -->
  <main
    tabindex="-1"
    class={full
      ? 'relative h-[calc(100dvh-3rem-env(safe-area-inset-top))] overflow-clip lg:h-[calc(100dvh-3.5rem-env(safe-area-inset-top))]'
      : `safe-x safe-bottom pt-7 ${second ? 'lg:ml-60' : ''} [--below-bar:calc(4.75rem+env(safe-area-inset-top))] lg:px-8 lg:[--below-bar:calc(5.25rem+env(safe-area-inset-top))]`}
  >
    {@render children()}
  </main>
</div>
