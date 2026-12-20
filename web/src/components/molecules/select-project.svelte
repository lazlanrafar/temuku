<script lang="ts">
  import { projectHref } from '../../nav'
  import { store } from '../../store.svelte'
  import type { ProjectSummary } from '../../types'
  import Icon from '../atoms/icon.svelte'
  import Menu from './menu.svelte'
  import SearchInput from './search-input.svelte'

  /** The name of a project in the breadcrumb, opening the other projects of its server. */
  let { current }: { current: ProjectSummary } = $props()

  const FILTER_FROM = 8
  let filter = $state('')
  const projects = $derived((store.projects ?? []).filter((p) => p.server_id === current.server_id).sort((a, b) => a.name.localeCompare(b.name)))
  const needle = $derived(filter.trim().toLowerCase())
  const shown = $derived(projects.filter((p) => p.name.toLowerCase().includes(needle)))
</script>

<Menu label="Switch project, now {current.name}" onopen={() => (filter = '')} variant="crumb" panelClass="left-0 w-[16.5rem]">
  {#snippet button()}
    <span class="truncate" title={current.name}>{current.name}</span>
  {/snippet}

  {#snippet top()}
    {#if projects.length >= FILTER_FROM}
      <div class="border-b p-2">
        <SearchInput bind:value={filter} placeholder="Find a project" aria-label="Find a project" />
      </div>
    {/if}
  {/snippet}

  {#each shown as p (p.id)}
    <a href={projectHref(p.id)} role="menuitemradio" aria-checked={p.id === current.id} tabindex="-1" class="menu-item" data-name={p.name}>
      <Icon name="canvas" /><span class="min-w-0 flex-1 truncate" title={p.name}>{p.name}</span>
      <span class="w-4">{#if p.id === current.id}<Icon name="check" />{/if}</span>
    </a>
  {:else}
    <p role="none" class="text-muted-ink px-2 py-2 text-xs">No project has this name.</p>
  {/each}
</Menu>
