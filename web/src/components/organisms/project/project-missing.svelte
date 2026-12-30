<script lang="ts">
  import Icon from '../../atoms/icon.svelte'

  /** What an import could not bring along, because a project file holds no secret. */
  let { missing }: { missing: string[] } = $props()
</script>

{#if missing.length}
  <div class="grid gap-2">
    <p class="text-warn flex items-center gap-2"><Icon name="alert" />{missing.length} {missing.length === 1 ? 'value is' : 'values are'} missing</p>
    <ul class="max-h-60 divide-y overflow-y-auto rounded-lg border">
      {#each missing as one, i (i)}<li class="px-3 py-2"><code class="text-[13px] break-all">{one}</code></li>{/each}
    </ul>
    <p class="text-muted-ink text-xs">A project file holds no secrets. Set these in the variables and files of each service, then deploy.</p>
  </div>
{/if}
