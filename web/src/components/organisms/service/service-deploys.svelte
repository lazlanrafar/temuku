<script lang="ts">
  import { untrack } from 'svelte'
  import { api, message } from '../../../api'
  import { APP_STATUS, DEPLOY_STATUS, isBusy, isVersion, KINDS, merge, steps } from '../../../deploy'
  import { dateTime, duration, when } from '../../../format'
  import Button from '../../atoms/button.svelte'
  import { setQuery } from '../../../router.svelte'
  import { isAdmin, store } from '../../../store.svelte'
  import type { Deploy, DeployApp } from '../../../types'
  import Form from '../../molecules/form.svelte'
  import Icon from '../../atoms/icon.svelte'
  import Menu from '../../molecules/menu.svelte'
  import Modal from '../../molecules/modal.svelte'

  let { app, put }: { app: DeployApp; put: (app: DeployApp) => void } = $props()

  const path = $derived(`/deploy/apps/${encodeURIComponent(app.id)}/deploys`)
  let loaded = $state.raw<Deploy[] | null>(null)
  let error = $state('')
  let again = $state.raw<Deploy | null>(null)
  let back = $state.raw<Deploy | null>(null)
  let more = $state(true)
  let busy = $state(false)
  const list = $derived(merge(loaded ?? [], app))
  // What serves and what came after it on top, the rest below.
  const now = $derived(list.filter((d) => !app.current || d.created_at >= app.current.created_at))
  const history = $derived(list.filter((d) => !now.includes(d)))
  // A finished deploy also changes the older ones: which was replaced, and where one can go back to.
  const signature = $derived([app.latest?.id, isBusy(app.latest), app.current?.id].join())

  $effect(() => {
    void [signature, store.opened]
    let active = true
    api<Deploy[]>('GET', path)
      .then((first) => {
        if (!active) return
        const last = first.at(-1)?.created_at ?? 0
        loaded = [...first, ...untrack(() => loaded ?? []).filter((d) => d.created_at < last)]
        error = ''
      })
      .catch((e) => {
        if (active) error = message(e)
      })
    return () => (active = false)
  })

  async function older() {
    busy = true
    try {
      const next = await api<Deploy[]>('GET', `${path}?before=${encodeURIComponent(loaded!.at(-1)!.id)}`)
      const known = new Set(loaded!.map((d) => d.id))
      more = next.length > 0
      loaded = [...loaded!, ...next.filter((d) => !known.has(d.id))]
      error = ''
    } catch (e) {
      error = message(e)
    } finally {
      busy = false
    }
  }

  async function start(body: { tag: string } | { rollback_to: string }) {
    const latest = await api<Deploy>('POST', path, body)
    // The events may have been faster than this answer.
    if (app.latest?.id !== latest.id) put({ ...app, latest })
    again = back = null
  }
</script>

{#snippet card(d: Deploy)}
  {@const serves = d.id === app.current?.id}
  {@const live = serves && app.status !== 'stopped' && app.status !== 'failing'}
  {@const [text, tone] = serves ? (live ? (['Active', 'ok'] as const) : APP_STATUS[app.status]) : DEPLOY_STATUS[d.status]}
  {@const running = d.status === 'running' || d.status === 'queued'}
  {@const progress = steps(d)}
  <!-- Older ones that went well have nothing to read. -->
  {@const told = d.warnings.length > 0 || d.status === 'failed' || (serves && !!d.message)}
  <li class="min-w-0 rounded-xl! border p-1 text-sm {live ? 'border-ok/30 bg-ok/5' : running ? 'border-s2/40 bg-s2/5' : d.status === 'failed' ? 'border-bad/30' : 'bg-card'}">
    <div class="flex items-center gap-4 rounded-md px-4 py-3 {live ? 'bg-ok/5' : 'bg-tile'}">
      <span class="w-24 shrink-0"><span class="whitespace-nowrap rounded-md px-2 py-1 text-xs/4 font-semibold tracking-wide uppercase {running ? 'bg-s2/15 text-s2' : { '': 'bg-muted text-muted-ink', ok: 'bg-ok/15 text-ok', warn: 'bg-warn/15 text-warn', bad: 'bg-bad/15 text-bad' }[tone]}">{d.status === 'running' && isVersion(d) ? 'Deploying' : d.status === 'superseded' && !serves ? 'Replaced' : text}</span></span>
      <div class="min-w-0 flex-1">
        <h3 class="truncate font-medium" title={isVersion(d) ? `${app.image}:${d.tag}` : undefined}>{#if isVersion(d)}<span class="max-sm:hidden">{app.image}:</span>{d.tag}{:else}{KINDS[d.kind]}{/if}</h3>
        <p class="text-muted-ink truncate">
          {d.kind === 'rollback' ? 'Rollback, ' : ''}<time datetime={new Date(d.created_at * 1000).toISOString()} title={dateTime(d.created_at)}>{when(d.created_at, store.now)}</time> via {d.by}{#if d.started_at}, {d.finished_at ? 'took' : 'for'} {duration((d.finished_at ?? store.now) - d.started_at)}{/if}
        </p>
      </div>
      {#if isAdmin() && serves}<Button size="sm" class="max-sm:hidden" onclick={() => setQuery('tab', 'logs', false)}>View logs</Button>{/if}
      {#if isAdmin() && (serves || (isVersion(d) && d.status !== 'queued' && d.status !== 'running'))}
        <Menu label="Actions for {isVersion(d) ? d.tag : KINDS[d.kind]}" variant="more" panelClass="right-0 w-44">
          {#snippet button()}<Icon name="more" />{/snippet}
          {#if serves}<button type="button" role="menuitem" tabindex="-1" class="menu-item" onclick={() => setQuery('tab', 'logs', false)}>View logs</button>{/if}
          {#if isVersion(d)}<button type="button" role="menuitem" tabindex="-1" class="menu-item" onclick={() => (again = d)}>Redeploy</button>{/if}
          {#if d.can_roll_back && !serves}<button type="button" role="menuitem" tabindex="-1" class="menu-item" onclick={() => (back = d)}>Rollback</button>{/if}
        </Menu>
      {/if}
    </div>
    {#if running || told}
      <details class="group/strip" open={running}>
        <summary class="flex min-h-10 cursor-pointer list-none items-center gap-3 rounded-md px-4 py-2 [&::-webkit-details-marker]:hidden {live ? 'text-ok' : d.status === 'failed' ? 'text-bad' : running ? 'text-s2' : 'text-muted-ink'}">
          <span class="w-24 shrink-0 text-right max-sm:hidden"><Icon name={d.status === 'failed' ? 'alert' : running ? 'deploy' : 'check'} /></span>
          <span class="min-w-0 flex-1 truncate">{running ? (d.status === 'queued' ? 'Waiting for the one before' : `${progress.find((s) => s.state === 'now')?.label ?? 'Starting'}`) : d.status === 'failed' ? 'Deployment failed' : d.status === 'superseded' ? 'Replaced by a newer one' : 'Deployment successful'}{#if d.warnings.length}<span class="text-warn">, {d.warnings.length} {d.warnings.length === 1 ? 'warning' : 'warnings'}</span>{/if}</span>
          <span class="text-muted-ink transition-transform group-open/strip:rotate-180"><Icon name="down" /></span>
        </summary>
        <div class="grid gap-1.5 px-4 pt-1 pb-3 sm:pl-32">
          {#if progress.length}
            <ol class="grid gap-x-4 gap-y-1.5 py-1 sm:grid-cols-4">
              {#each progress as step (step.label)}
                <li class="flex items-center gap-2 sm:grid sm:content-start {step.state === 'next' ? 'text-muted-ink' : ''}" aria-current={step.state === 'now' ? 'step' : undefined}>
                  <span class="hidden h-0.5 sm:block {step.state === 'done' ? 'bg-ok' : step.state === 'now' ? 'bg-ink' : 'bg-line'}" aria-hidden="true"></span>
                  <span class="flex items-start gap-1.5 {step.state === 'now' ? 'font-medium' : ''}">
                    {#if step.state === 'done'}<span class="text-ok"><Icon name="check" /></span>{:else}<span class="grid size-4 shrink-0 place-items-center"><span class="size-2 {step.state === 'now' ? 'bg-ink' : 'border-field border'}"></span></span>{/if}
                    {step.label}<span class="sr-only">, {step.state === 'done' ? 'done' : step.state === 'now' ? 'now' : 'to do'}</span>
                  </span>
                </li>
              {/each}
            </ol>
          {/if}
          {#if d.message}<p class="max-w-3xl break-words {d.status === 'failed' ? 'text-bad' : ''}">{d.message}</p>{/if}
          {#each d.warnings as warning, i (i)}<p class="text-warn flex max-w-3xl gap-2"><Icon name="alert" /><span class="min-w-0 break-words">{warning}</span></p>{/each}
        </div>
      </details>
    {/if}
  </li>
{/snippet}

<p class="text-muted-ink mb-4 flex min-w-0 flex-wrap items-center gap-x-4 gap-y-1 text-sm">
  {#if app.domains.length}
    <span class="flex min-w-0 items-center gap-2"><Icon name="network" /><span class="flex min-w-0 flex-wrap gap-x-3">
      {#each app.domains as domain (domain)}{#if domain.startsWith('*')}<span class="break-all">{domain}</span>{:else}<a class="hover:text-ink break-all" href="https://{domain}" target="_blank" rel="noreferrer">{domain}</a>{/if}{/each}
    </span></span>
  {:else}
    <span class="flex items-center gap-2"><Icon name="unwatch" />Unexposed service</span>
  {/if}
</p>

{#if error}<p role="alert" class="alert mb-3">{error}</p>{/if}
<ul class="grid gap-3" aria-label="Now">
  {#each now as d (d.id)}{@render card(d)}{:else}
    <li class="text-muted-ink py-4 text-[13px]">{loaded ? (app.managed ? 'Nothing was deployed yet. Apply the changes to start it.' : 'Nothing was deployed yet. Set the tag in the settings, then deploy the changes.') : 'Loading deploys.'}</li>
  {/each}
</ul>

{#if history.length}
  <details class="group/history mt-6" open>
    <summary class="small-caps mb-2 flex min-h-10 cursor-pointer list-none items-center gap-2 [&::-webkit-details-marker]:hidden">
      <span class="-rotate-90 transition-transform group-open/history:rotate-0"><Icon name="down" /></span>History
    </summary>
    <ul class="grid gap-3">{#each history as d (d.id)}{@render card(d)}{/each}</ul>
    {#if more && loaded && loaded.length >= 10}<Button class="mt-6" disabled={busy} onclick={older}>Show older</Button>{/if}
  </details>
{/if}

{#if again}
  <Modal title="Redeploy {again.tag}" onclose={() => (again = null)}>
    <Form run={() => start({ tag: again!.tag })} action="Redeploy">
      <p>{app.image}:{again.tag} goes through a new deploy with the settings of now. When the tag moved in the registry, the new image comes with it.</p>
    </Form>
  </Modal>
{/if}

{#if back}
  <Modal title="Roll back to {back.tag}" onclose={() => (back = null)}>
    <Form run={() => start({ rollback_to: back!.id })} action="Roll back">
      <p>The version of {dateTime(back.created_at)} comes back with everything it had then: <strong>env, files, domains and settings too</strong>. When it serves, those become the saved settings again, so the next deploy keeps it. Changes since then are gone.</p>
      <p>Volumes and databases stay as they are now. It goes through the same checks as any deploy.</p>
    </Form>
  </Modal>
{/if}
