<script lang="ts">
  import { api, message } from '../../../api'
  import { dateTime, dayLabel, when } from '../../../format'
  import { store } from '../../../store.svelte'
  import type { AuditEntry } from '../../../types'
  import Button from '../../atoms/button.svelte'

  /** Who logged in and who changed what on the hub, newest first. */
  const PAGE = 100
  let items = $state.raw<AuditEntry[] | null>(null)
  let more = $state(false)
  let error = $state('')
  const days = $derived([...Map.groupBy(items ?? [], (e) => dayLabel(e.at, store.now))])

  async function load() {
    try {
      const last = items?.at(-1)
      const next = await api<AuditEntry[]>('GET', `/audit${last ? `?before=${encodeURIComponent(last.id)}` : ''}`)
      ;[items, more, error] = [[...(items ?? []), ...next], next.length >= PAGE, '']
    } catch (e) {
      error = message(e)
    }
  }
  load()
</script>

{#if error}<p role="alert" class="alert">{error}</p>{/if}
{#if items?.length}
  {#each days as [day, entries] (day)}
    <section class="min-w-0">
      <h3 class="small-caps border-b pb-1.5">{day}</h3>
      <ul class="divide-y">
        {#each entries as e (e.id)}
          <li class="flex items-start gap-4 py-2.5">
            <div class="min-w-0 flex-1"><p class="break-words">{e.what}</p><p class="text-muted-ink text-xs break-words">{[e.by || 'Not logged in', e.address].filter(Boolean).join(', ')}</p></div>
            <time class="text-muted-ink shrink-0 text-xs/5" datetime={new Date(e.at * 1000).toISOString()} title={dateTime(e.at)}>{when(e.at, e.at)}</time>
          </li>
        {/each}
      </ul>
    </section>
  {/each}
  {#if more}<div><Button onclick={load}>Load more</Button></div>{/if}
{:else if items}<p class="text-muted-ink">No activity yet.</p>
{:else if !error}<p class="text-muted-ink" role="status">Loading activity.</p>{/if}
