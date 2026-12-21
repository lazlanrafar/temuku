<script lang="ts">
  import Button from '../atoms/button.svelte'
  import Icon, { type IconName } from '../atoms/icon.svelte'
  import Input from '../atoms/input.svelte'
  import type { Snippet } from 'svelte'

  /** Items kept one per line in `value`, shown as rows; a field opens only to add one. `detail` shows more of an item under it. */
  type Props = { value: string; icon: IconName; add: string; label: string; placeholder: string; pattern?: string; title?: string; detail?: Snippet<[string]> }
  let { value = $bindable(), icon, add, label, placeholder, pattern, title, detail }: Props = $props()
  const items = $derived(value.split('\n').map((s) => s.trim()).filter(Boolean))
  let adding = $state(false)
  let text = $state('')
  let field = $state<HTMLInputElement>()
  // The field appears in place of the button, so the keyboard goes on in it.
  $effect(() => field?.focus())

  function commit() {
    if (!field?.reportValidity()) return
    const item = text.trim()
    if (item && !items.includes(item)) value = [...items, item].join('\n')
    ;[text, adding] = ['', false]
  }
  const remove = (item: string) => (value = items.filter((i) => i !== item).join('\n'))
</script>

<div class="grid gap-2">
  {#if items.length}
    <ul class="divide-y rounded-lg border">
      {#each items as item (item)}
        <li class="flex min-h-10 items-center gap-2.5 py-1 pr-1 pl-3">
          <span class="text-muted-ink"><Icon name={icon} /></span>
          {#if detail}
            <div class="grid min-w-0 flex-1 gap-1"><span class="truncate" title={item}>{item}</span>{@render detail(item)}</div>
          {:else}
            <span class="min-w-0 flex-1 truncate" title={item}>{item}</span>
          {/if}
          <Button size="sm" variant="ghost" type="button" aria-label="Remove {item}" onclick={() => remove(item)}>Remove</Button>
        </li>
      {/each}
    </ul>
  {/if}
  {#if adding}
    <div class="flex flex-wrap gap-2">
      <Input
        bind:ref={field}
        bind:value={text}
        class="min-w-0 flex-1 basis-48"
        aria-label={label}
        {placeholder}
        {pattern}
        {title}
        autocomplete="off"
        autocapitalize="off"
        spellcheck="false"
        onkeydown={(e: KeyboardEvent) => {
          // Enter adds the item here, instead of saving the whole section.
          if (e.key === 'Enter') (e.preventDefault(), commit())
          if (e.key === 'Escape') (e.preventDefault(), (adding = false))
        }}
      />
      <Button type="button" variant="primary" onclick={commit}>Add</Button>
      <Button type="button" onclick={() => ([text, adding] = ['', false])}>Cancel</Button>
    </div>
  {:else}
    <div><Button type="button" onclick={() => (adding = true)}><Icon name="plus" />{add}</Button></div>
  {/if}
</div>
