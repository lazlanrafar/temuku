<script lang="ts">
  import { agentsRoute, projectHref, projectRoute, PROJECT_ICONS, PROJECT_PAGES, PROJECT_TITLES, serverHref, SERVER_PAGES } from '../../nav'
  import { route } from '../../router.svelte'
  import { isAdmin, store } from '../../store.svelte'
  import type { ServerSummary } from '../../types'
  import Icon, { type IconName } from '../atoms/icon.svelte'

  /** folded: icons only. */
  let { current, folded = false }: { current: ServerSummary | undefined; folded?: boolean } = $props()

  const path = $derived(route.current.path)
  const project = $derived(projectRoute(path))
  const projectName = $derived(store.projects?.find((p) => p.id === project?.id)?.name)
</script>

{#snippet link(href: string, label: string, icon: IconName, on = path === href, count = 0)}
  <a {href} class="side-link relative {folded ? 'justify-center px-0' : ''}" title={folded ? label : undefined} aria-current={on ? 'page' : undefined}>
    <Icon name={icon} /><span class={folded ? 'sr-only' : 'truncate'}>{label}</span>
    {#if count}<span class={folded ? 'bg-warn absolute top-1 right-1 size-2 rounded-full' : 'bg-warn/10 text-warn ml-auto rounded-md px-1.5 text-xs font-medium'}><span class={folded ? 'sr-only' : ''}>{count}</span><span class="sr-only"> open {count === 1 ? 'proposal' : 'proposals'}</span></span>{/if}
  </a>
{/snippet}

{#snippet group(label: string)}
  {#if folded}<div class="my-2"></div>{:else}<p class="text-muted-ink mt-4 flex h-8 items-center truncate px-2 text-xs font-medium" title={label}>{label}</p>{/if}
{/snippet}

<nav class="grid min-h-0 flex-1 grid-cols-[minmax(0,1fr)] content-start gap-px overflow-y-auto p-2" aria-label="Main">
  {@render link('/', 'Servers', 'server', path === '/' || path === '/servers')}
  {#if store.deploys}{@render link('/projects', 'Projects', 'canvas')}{/if}
  {#if store.agents}{@render link('/agents', 'AI agents', 'agent', !!agentsRoute(path), store.proposals.length)}{/if}
  {#if project}
    {@render group(projectName ?? 'Project')}
    {#each PROJECT_PAGES.filter((page) => isAdmin() || page === 'canvas' || page === 'metrics') as page (page)}{@render link(projectHref(project.id, page), PROJECT_TITLES[page], PROJECT_ICONS[page], project.page === page)}{/each}
  {:else if current}
    {@render group(current.name)}
    {#each SERVER_PAGES.filter(([page]) => page !== 'settings' || isAdmin()) as [page, label, icon] (page)}{@render link(serverHref(current.id, page), label, icon)}{/each}
  {:else}
    {@render link('/alerts', 'Alerts', 'bell')}
    {#if isAdmin()}
      {@render group('Manage')}
      {@render link('/users', 'Users', 'users')}
      {@render link('/groups', 'Groups', 'project')}
      {@render link('/settings', 'Hub settings', 'settings')}
    {/if}
  {/if}
</nav>
{#if !folded && store.me?.version}<p class="text-muted-ink px-4 pt-2 pb-[max(0.75rem,env(safe-area-inset-bottom))] text-xs">Temuku {store.me.version}</p>{/if}
