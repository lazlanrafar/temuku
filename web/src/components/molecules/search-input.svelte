<script lang="ts">
  import type { ComponentProps } from 'svelte'
  import Icon from '../atoms/icon.svelte'
  import Input from '../atoms/input.svelte'

  type Props = Omit<ComponentProps<typeof Input>, 'variant' | 'type'> & {
    /** The key that leads to the field, shown while it is empty. */
    hint?: string
    /** Closes what holds the field: an "esc" key inside it, which a touch or a click works too. */
    onescape?: () => void
  }
  let { hint, onescape, ref = $bindable(), value = $bindable(), class: place = '', ...rest }: Props = $props()
</script>

<div class="relative min-w-0 {place}">
  <Input autocomplete="off" spellcheck="false" {...rest} type="search" variant="search" class={onescape ? 'pr-14' : ''} bind:ref bind:value />
  <span class="text-muted-ink pointer-events-none absolute inset-y-0 left-3 grid place-items-center"><Icon name="search" /></span>
  {#if onescape}
    <button type="button" class="text-muted-ink hover:text-ink absolute top-1/2 right-2 -translate-y-1/2 rounded border px-1.5 text-xs" aria-label="Close" onclick={onescape}>esc</button>
  {:else if hint && !value}<kbd class="text-muted-ink pointer-events-none absolute top-1/2 right-3 -translate-y-1/2 rounded border px-1.5 text-xs" aria-hidden="true">{hint}</kbd>{/if}
</div>
