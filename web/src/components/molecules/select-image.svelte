<script lang="ts">
  import Icon from '../atoms/icon.svelte'
  import Input from '../atoms/input.svelte'
  import Menu from './menu.svelte'
  import SearchInput from './search-input.svelte'
  import ServiceLogo from './service-logo.svelte'

  /**
   * Picks an image from those the hub knows, with typing as the way out: an image behind a wildcard of the server is not known
   * by name. choices: image and why it is offered. ontyped: after a typed name changed, for example to split off a tag.
   */
  type Choice = { image: string; note: string }
  let { value = $bindable(), choices, ontyped }: { value: string; choices: Choice[]; ontyped?: () => void } = $props()

  const FILTER_FROM = 8
  let filter = $state('')
  let typing = $state(false)
  const needle = $derived(filter.trim().toLowerCase())
  const shown = $derived(choices.filter((c) => c.image.toLowerCase().includes(needle)))
  // The field appears in place of the menu, so the keyboard goes on in it.
  const focus = (el: HTMLElement) => el.focus()
</script>

{#if typing}
  <div class="grid gap-1.5">
    <Input
      bind:value
      required
      maxlength={200}
      aria-label="Image"
      placeholder="ghcr.io/acme/shop"
      autocomplete="off"
      autocapitalize="off"
      spellcheck="false"
      onchange={ontyped}
      {@attach focus}
    />
    {#if choices.length}<button type="button" class="link justify-self-start text-xs" onclick={() => (typing = false)}>Pick from the list</button>{/if}
  </div>
{:else}
  <Menu label="Image, now {value || 'none'}" variant="row" panelClass="inset-x-0" onopen={() => (filter = '')}>
    {#snippet button()}
      <span class="flex min-h-10 min-w-0 items-center gap-2.5 rounded-lg border px-3 py-1">
        <span class="text-muted-ink"><ServiceLogo image={value} icon="image" /></span>
        <code class="min-w-0 flex-1 truncate text-left" title={value}>{value || 'Pick an image'}</code>
        <span class="text-muted-ink"><Icon name="updown" /></span>
      </span>
    {/snippet}
    {#snippet top()}
      {#if choices.length >= FILTER_FROM}
        <div class="border-b p-2"><SearchInput bind:value={filter} placeholder="Find an image" aria-label="Find an image" /></div>
      {/if}
    {/snippet}
    {#each shown as c (c.image)}
      <button type="button" role="menuitemradio" aria-checked={c.image === value} tabindex="-1" class="menu-item py-1" onclick={() => (value = c.image)}>
        <span class="text-muted-ink"><ServiceLogo image={c.image} icon="image" /></span>
        <span class="grid min-w-0 flex-1 text-left">
          <code class="truncate" title={c.image}>{c.image}</code>
          <span class="text-muted-ink truncate text-xs">{c.note}</span>
        </span>
        <span class="w-4">{#if c.image === value}<Icon name="check" />{/if}</span>
      </button>
    {:else}
      <p role="none" class="text-muted-ink px-2 py-2 text-xs">{needle ? 'No image has this name.' : 'The hub knows no image of this server yet.'}</p>
    {/each}
    {#snippet bottom()}
      <button type="button" role="menuitem" tabindex="-1" class="menu-item" onclick={() => (typing = true)}><Icon name="plus" />Type another image</button>
    {/snippet}
  </Menu>
{/if}
