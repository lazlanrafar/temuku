<script lang="ts">
  import { message } from '../../../api'
  import { DATABASES, readProjectFile } from '../../../projects'
  import type { ProjectFile } from '../../../types'
  import Button from '../../atoms/button.svelte'
  import Badge from '../../atoms/badge.svelte'
  import Icon from '../../atoms/icon.svelte'

  /** Picks a project file and lists what is in it. `has`: the services that the project has already, which the file changes. */
  let { file = $bindable(), has = [] }: { file: ProjectFile | null; has?: string[] } = $props()
  const kind = (of: ProjectFile['services'][number]['kind']) => (of === 'app' ? 'App' : of === 'external' ? 'Outside of Temuku' : DATABASES[of]?.label)
  let field = $state<HTMLInputElement>()
  let error = $state('')

  async function read(picked: File | undefined) {
    if (!picked) return
    ;[file, error] = [null, '']
    try {
      file = readProjectFile(await picked.text())
    } catch (e) {
      error = message(e)
    }
    // The same file again after a change is news too.
    field!.value = ''
  }
</script>

<div class="grid gap-3">
  <input bind:this={field} type="file" accept=".json,application/json" class="hidden" tabindex="-1" aria-hidden="true" onchange={(e) => read(e.currentTarget.files?.[0])} />
  {#if file}
    <div class="rounded-lg border">
      <div class="flex min-h-10 items-center gap-2.5 py-1 pr-1 pl-3">
        <span class="text-muted-ink"><Icon name="log" /></span>
        <span class="min-w-0 flex-1 truncate font-medium">{file.name}</span>
        <Button size="sm" variant="ghost" type="button" onclick={() => field!.click()}>Change</Button>
      </div>
      {#if file.services.length}
        <ul class="divide-y border-t" aria-label="Services in this file">
          {#each file.services as s, i (i)}
            <li class="flex min-h-9 items-center gap-3 px-3 py-1.5 text-[13px]">
              <span class="min-w-0 flex-1 truncate">{s.name}</span>
              <span class="text-muted-ink text-xs">{kind(s.kind)}</span>
              {#if has.length}<Badge tone={has.includes(s.name) ? 'warn' : 'ok'}>{has.includes(s.name) ? 'Changed' : 'New'}</Badge>{/if}
            </li>
          {/each}
        </ul>
      {:else}<p class="text-muted-ink border-t px-3 py-2 text-xs">No services in this file.</p>{/if}
    </div>
  {:else}
    <div><Button type="button" onclick={() => field!.click()}><Icon name="log" />Choose file</Button></div>
  {/if}
  {#if error}<p role="alert" class="alert">{error}</p>{/if}
</div>
