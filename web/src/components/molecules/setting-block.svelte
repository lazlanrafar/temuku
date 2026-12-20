<script lang="ts">
  import type { Snippet } from 'svelte'

  /** One setting: a title and a short note, then a value, a switch or a button that opens a field. */
  let { title, note, children }: { title: string; note?: string; children: Snippet } = $props()
</script>

<div class="grid gap-2">
  <div>
    <h4 class="font-medium">{title}</h4>
    {#if note}<p class="text-muted-ink text-xs">{note}</p>{/if}
  </div>
  {@render children()}
</div>
