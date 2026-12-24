<script lang="ts">
  import { mutedText } from '../../alerts'
  import { byTrouble, highest, serverHref, statusText, switchHref } from '../../nav'
  import { route } from '../../router.svelte'
  import { isAdmin, store } from '../../store.svelte'
  import type { ServerSummary } from '../../types'
  import Icon from '../atoms/icon.svelte'
  import Logo from '../atoms/logo.svelte'
  import Menu from './menu.svelte'
  import SearchInput from './search-input.svelte'
  import StatusMark from '../atoms/status-mark.svelte'

  /** icon: only the icon, for the folded side bar. crumb: the muted name in the breadcrumb of a project, leading to the projects of a server. */
  let { current, look = 'row' }: { current: ServerSummary | undefined; look?: 'row' | 'icon' | 'crumb' } = $props()

  const FILTER_FROM = 8
  let filter = $state('')
  const servers = $derived(byTrouble(store.servers ?? []))
  const online = $derived(servers.filter((s) => s.status === 'online').length)
  const needle = $derived(filter.trim().toLowerCase())
  const shown = $derived(servers.filter((s) => s.name.toLowerCase().includes(needle)))
  const mute = (s: ServerSummary) => mutedText(s.muted_until, store.now)
  const total = $derived(servers.length ? `${online} of ${servers.length} online` : 'none yet')
  const status = $derived(current ? statusText(current) + (current.status === 'online' && current.alerts.length ? ', alert' : '') + (mute(current) && `, ${mute(current).toLowerCase()}`) : total)
</script>

{#snippet add()}
  <button type="button" role="menuitem" tabindex="-1" class="menu-item" onclick={() => (store.adding = true)}><Icon name="plus" />Add server</button>
{/snippet}

<Menu
  bottom={isAdmin() ? add : undefined}
  label="Switch server, now {current?.name ?? 'All servers'}, {status}"
  onopen={() => (filter = '')}
  variant={look === 'crumb' ? 'crumb' : 'row'}
  panelClass="left-0 w-[16.5rem]"
>
  {#snippet button()}
    {#if look === 'crumb'}
      <span class="text-muted-ink truncate" title={current?.name}>{current?.name ?? 'All servers'}</span>
    {:else}
      <span class="flex min-w-0 items-center gap-2 {look === 'icon' ? '' : 'p-1.5'}">
        <span class="bg-bg grid size-8 shrink-0 place-items-center rounded-lg border">{#if current}<Icon name="server" />{:else}<Logo />{/if}</span>
        {#if look !== 'icon'}
          <span class="grid min-w-0 flex-1 text-xs">
            <span class="truncate text-sm font-medium" title={current?.name}>{current?.name ?? 'All servers'}</span>
            <span class="text-muted-ink flex min-w-0 items-center gap-1.5">
              <StatusMark status={current?.status ?? (!servers.length ? 'pending' : online === servers.length ? 'online' : online ? 'pending' : 'offline')} />
              <span class="truncate" title={status}>{status}</span>
            </span>
          </span>
          <span class="text-muted-ink"><Icon name="updown" /></span>
        {/if}
      </span>
    {/if}
  {/snippet}

  {#snippet top()}
    {#if servers.length >= FILTER_FROM}
      <div class="border-b p-2">
        <SearchInput bind:value={filter} placeholder="Find a server" aria-label="Find a server" />
      </div>
    {/if}
  {/snippet}

  {#if !needle}
    <a href="/" role="menuitemradio" aria-checked={!current} tabindex="-1" class="menu-item" data-name="All servers">
      <Icon name="list" /><span class="flex-1">All servers</span>
      <span class="text-muted-ink text-xs">{total}</span>
      <span class="w-4">{#if !current}<Icon name="check" />{/if}</span>
    </a>
    <div role="separator" class="my-1.5 border-t"></div>
  {/if}
  {#each shown as s (s.id)}
    {@const top = highest(s)}
    <a
      href={look === 'crumb' ? serverHref(s.id, 'deploy') : switchHref(s.id, route.current.path, route.current.query)}
      role="menuitemradio"
      aria-checked={s.id === current?.id}
      tabindex="-1"
      class="menu-item py-1"
      data-name={s.name}
    >
      <span class="grid size-4 shrink-0 place-items-center"><StatusMark status={s.status} /></span>
      <span class="grid min-w-0 flex-1">
        <span class="truncate" title={s.name}>{s.name}</span>
        {#if s.status !== 'online' || s.alerts.length}
          <span class="text-xs {s.status === 'pending' ? 'text-muted-ink' : 'text-bad'}">{s.status === 'online' ? 'Alert' : statusText(s)}</span>
        {:else}
          <span class="sr-only">Online</span>
        {/if}
        {#if mute(s)}<span class="text-warn text-xs">{mute(s)}</span>{/if}
      </span>
      {#if top && s.status !== 'offline'}<span class="text-muted-ink text-xs tabular-nums">{top.label} {top.used}%</span>{/if}
      <span class="w-4">{#if s.id === current?.id}<Icon name="check" />{/if}</span>
    </a>
  {:else}
    <p role="none" class="text-muted-ink px-2 py-2 text-xs">{needle ? 'No server has this name.' : 'No servers yet.'}</p>
  {/each}
</Menu>
