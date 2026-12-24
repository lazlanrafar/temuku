<script lang="ts">
  import type { Snippet } from 'svelte'
  import Logo from '../atoms/logo.svelte'
  import Card from '../molecules/card.svelte'

  let { title, note, children }: { title: string; note: string; children: Snippet } = $props()
</script>

<main class="grid min-h-dvh place-items-center px-4 py-10">
  <div class="grid w-full max-w-sm gap-4">
    <p class="flex items-center justify-center gap-2 font-medium"><Logo />Temuku</p>
    <Card icon="lock" {title} {note}>{@render children()}</Card>
  </div>
</main>
