<script lang="ts">
  import type { Snippet } from 'svelte'
  import Button from '../atoms/button.svelte'
  import Icon from '../atoms/icon.svelte'

  /** A field that stays a button until it is asked for, or until it holds a value. Then it stays, also while somebody empties it to type another value. */
  let { add, filled, children }: { add: string; filled: boolean; children: Snippet } = $props()
  let asked = $state(false)
  let held = $state(false)
  $effect(() => {
    if (filled) held = true
  })
</script>

{#if filled || asked || held}
  <!-- Opened by the button: the keyboard goes on in its field. -->
  <div class="contents" {@attach (el) => void (asked && el.querySelector<HTMLElement>('input, textarea')?.focus())}>{@render children()}</div>
{:else}
  <div><Button type="button" onclick={() => (asked = true)}><Icon name="plus" />{add}</Button></div>
{/if}
