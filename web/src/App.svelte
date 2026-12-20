<script lang="ts">
  import type { Component } from 'svelte'
  import { api, message } from './api'
  import Button from './components/atoms/button.svelte'
  import AlertBell from './components/organisms/alert/alert-bell.svelte'
  import AppShell from './components/layouts/app-shell.svelte'
  import SearchLauncher from './components/organisms/search/search-launcher.svelte'
  import Lazy from './components/molecules/lazy.svelte'
  import ThemeMenu from './components/molecules/theme-menu.svelte'
  import SettingsNav from './components/molecules/settings-nav.svelte'
  import SelectProject from './components/molecules/select-project.svelte'
  import SelectServer from './components/molecules/select-server.svelte'
  import { ACCOUNT_SETTINGS, agentsRoute, HUB_SETTINGS, inTrouble, projectRoute, PROJECT_SETTINGS, PROJECT_TITLES, serverRoute, SERVER_PAGES, SERVER_SETTINGS } from './nav'
  import { route } from './router.svelte'
  import { follow, isAdmin, loadMe, store, watchServer } from './store.svelte'
  import AlertListView from './views/alert/alert-list-view.svelte'
  import NotFound from './components/molecules/not-found.svelte'

  const authenticated = $derived(store.me?.authenticated ?? false)
  const path = $derived(route.current.path)
  const at = $derived(serverRoute(path))
  const project = $derived(projectRoute(path))
  const agents = $derived(agentsRoute(path))
  const known = $derived(store.projects?.find((p) => p.id === project?.id))
  const projectName = $derived(known?.name)
  const projectServer = $derived(store.servers?.find((s) => s.id === known?.server_id))
  // The canvas names its server before it, a page of the project its project.
  const projectParent = $derived(project?.page === 'canvas' ? projectServer?.name : projectName)
  const current = $derived(store.servers?.find((s) => s.id === at?.id))
  // Loaded when first opened. The last ones are for admins only.
  const pages: Record<string, [title: string, load: () => Promise<{ default: Component }>, admin?: boolean]> = {
    '/': ['Servers', () => import('./views/server/server-list-view.svelte')],
    '/account': ['Your account', () => import('./views/user/user-account-view.svelte')],
    '/users': ['Users', () => import('./views/user/user-list-view.svelte'), true],
    '/groups': ['Groups', () => import('./views/user/user-groups-view.svelte'), true],
    '/settings': ['Hub settings', () => import('./views/hub/hub-settings-view.svelte'), true],
  }
  // /servers is the older address of the first page.
  const page = $derived(pages[path === '/servers' ? '/' : path])
  // Without a deployer there is nothing to show about projects.
  const projects = $derived(path === '/projects' && store.deploys !== false)
  // The pages whose sections are picked in the second side bar.
  const sections = $derived(
    project?.page === 'settings' ? PROJECT_SETTINGS : at?.page === 'settings' ? SERVER_SETTINGS : path === '/settings' ? HUB_SETTINGS : path === '/account' ? ACCOUNT_SETTINGS : undefined,
  )
  const denied = $derived(!isAdmin() && (page?.[2] || at?.page === 'settings' || agents?.proposal))
  const title = $derived(
    denied ? 'Page not found'
    : path === '/welcome' ? 'Welcome'
    : path === '/oauth/authorize' ? 'Connect an AI agent'
    : page ? page[0]
    : projects ? 'Projects'
    : project ? (project.page === 'canvas' ? (projectName ?? 'Project') : PROJECT_TITLES[project.page])
    : path === '/alerts' ? 'Alerts'
    : agents && store.agents !== false ? (agents.proposal ? 'Proposal' : 'AI agents')
    : at && store.servers && !current ? 'Server not found'
    : at ? SERVER_PAGES.find(([p]) => p === at.page)![1]
    : 'Page not found',
  )
  const trouble = $derived(store.servers?.filter(inTrouble).length)

  $effect(() => {
    void path
    store.adding = false
  })

  loadMe()
  // First, so that follow() connects once and for the right server.
  $effect(() => watchServer(at?.id ?? ''))
  // Per user: after a link logs somebody else in here, nothing of the first user may stay.
  const user = $derived(authenticated ? store.me?.user?.id : undefined)
  $effect(() => {
    if (user) return follow()
  })

  let leaving = false
  async function logout() {
    if (leaving) return
    leaving = true
    try {
      await api('POST', '/logout')
      await loadMe()
    } catch (e) {
      store.error = message(e)
    } finally {
      leaving = false
    }
  }
</script>

<svelte:head><title>{authenticated ? `${trouble ? `(${trouble}) ` : ''}${title}${current ? `, ${current.name}` : ''}, Temuku` : 'Temuku'}</title></svelte:head>

{#snippet search()}<SearchLauncher />{/snippet}

{#snippet settingsBar()}
  <div class="p-2">
    <p class="text-muted-ink flex h-8 items-center px-2 text-xs font-medium">Settings</p>
    <SettingsNav items={sections!} />
  </div>
{/snippet}

<!-- On the canvas both names switch: to another server's projects, or another project of this server. -->
{#snippet crumbs()}
  <div class="flex min-w-0 gap-1.5 max-sm:hidden"><SelectServer current={projectServer} look="crumb" /><span class="text-muted-ink" aria-hidden="true">/</span></div>
  <SelectProject current={known!} />
{/snippet}

{#snippet tools()}
  <span class="mx-1 flex shrink-0 items-center gap-1.5 rounded-lg text-xs sm:border sm:px-2 sm:py-0.5" title={store.live ? 'Live' : 'Reconnecting'}>
    <span class="size-2 rounded-full {store.live ? 'bg-ok' : 'border-warn border'}" aria-hidden="true"></span>
    <span class="max-sm:sr-only">{store.live ? 'Live' : 'Reconnecting'}</span>
  </span>
  <AlertBell {current} />
  <ThemeMenu />
{/snippet}

{#if path === '/welcome'}
  <Lazy load={() => import('./views/auth/auth-welcome-view.svelte')} />
{:else if !store.me}
  <main class="mx-auto grid max-w-sm justify-items-start gap-3 px-4 py-16">
    {#if store.error}
      <p role="alert" class="text-bad">{store.error}</p>
      <Button onclick={loadMe}>Try again</Button>
    {:else}
      <p class="text-muted-ink" role="status">Loading.</p>
    {/if}
  </main>
{:else if store.me.setup_required}
  <Lazy load={() => import('./views/auth/auth-setup-view.svelte')} />
{:else if !authenticated}
  <Lazy load={() => import('./views/auth/auth-login-view.svelte')} />
{:else if path === '/oauth/authorize'}
  <Lazy load={() => import('./views/agent/agent-consent-view.svelte')} />
{:else}
  <AppShell {current} {title} parent={project ? projectParent : undefined} crumbs={project?.page === 'canvas' && known && projectServer && !denied ? crumbs : undefined} full={project?.page === 'canvas' && !denied} second={sections && !denied ? settingsBar : undefined} {search} {tools} {logout}>
    <!-- The projects have their number and a button beside the title. A project names itself. -->
    {#if project}
      <!-- Nothing here: the canvas fills the shell. -->
    {:else if page === pages['/']}
      <!-- The top bar and the menu name the first page already. -->
      <h1 class="sr-only">{title}</h1>
    {:else if !projects || !store.projects}
      <div class="mb-8">
        <h1 class="page-title">{title}</h1>
        {#if current}<p class="text-muted-ink text-sm break-words sm:hidden">{current.name}</p>{/if}
      </div>
    {/if}
    {#if !store.live || store.error}
      <p role="status" class="text-warn border-warn border px-3 py-2 text-xs {project?.page === 'canvas' ? 'absolute top-4 left-1/2 z-30 -translate-x-1/2 bg-bg' : 'mb-4'}">
        {store.error || 'Live updates stopped. Trying to reconnect.'}
      </p>
    {/if}
    {#if denied}
      <NotFound title="Page not found" note="Nothing lives at this address." />
    {:else if project}
      <Lazy load={() => import('./views/project/project-view.svelte')}>{#snippet children(Project)}{#key project.id}<Project at={project} />{/key}{/snippet}</Lazy>
    {:else if path === '/alerts'}
      <AlertListView />
    {:else if page}
      {#key page[0]}<Lazy load={page[1]} />{/key}
    {:else if projects}
      {#if store.projects}<Lazy load={() => import('./views/project/project-list-view.svelte')} />{:else if !store.error}<p class="text-muted-ink" role="status">Loading projects.</p>{/if}
    {:else if agents && store.agents !== false}
      {#if agents.proposal}
        {#key agents.proposal}<Lazy load={() => import('./views/agent/agent-proposal-view.svelte')}>{#snippet children(Proposal)}{#if agents?.proposal}<Proposal id={agents.proposal} />{/if}{/snippet}</Lazy>{/key}
      {:else if store.agents}<Lazy load={() => import('./views/agent/agent-list-view.svelte')} />
      {:else if !store.error}<p class="text-muted-ink" role="status">Loading connections.</p>{/if}
    {:else if at}
      {#key at.id}<Lazy load={() => import('./views/server/server-view.svelte')}>{#snippet children(Server)}<Server id={at.id} page={at.page} />{/snippet}</Lazy>{/key}
    {:else}
      <NotFound title="Page not found" note="Nothing lives at this address." />
    {/if}
  </AppShell>
  {#if store.adding && isAdmin()}
    <Lazy load={() => import('./components/organisms/server/server-add.svelte')}>{#snippet children(AddServer)}<AddServer onclose={() => (store.adding = false)} />{/snippet}</Lazy>
  {/if}
{/if}
