<script lang="ts">
  import Button from '../atoms/button.svelte'
  import type { Snippet } from 'svelte'

  let { title, onclose, children }: { title: string; onclose: () => void; children: Snippet } = $props()
  const id = $props.id()

  function show(el: HTMLDialogElement) {
    el.showModal()
    // Without this the Close button, first in the dialog, gets the focus.
    el.querySelector<HTMLElement>('input, textarea')?.focus()
  }
</script>

<!-- pointer-events-auto: a dialog opened from a floating bar must not inherit its pointer-events-none. -->
<dialog class="card bg-card text-ink pointer-events-auto m-auto max-h-[calc(100dvh-1.5rem)] w-[min(42rem,calc(100vw-1.5rem))] max-w-none overflow-y-auto overscroll-contain border max-sm:mt-3 p-4 sm:p-6" aria-labelledby={id} {onclose} {@attach show}>
  <div class="mb-5 flex items-start justify-between gap-3 border-b pb-4">
    <h2 {id} class="min-w-0 pt-2 break-words">{title}</h2>
    <form method="dialog"><Button>Close</Button></form>
  </div>
  {@render children()}
</dialog>
