<script lang="ts">
  import { untrack } from 'svelte'
  import { api, message } from '../../../api'
  import { BACKUP_OUTCOME, backupKind } from '../../../deploy'
  import { bytes, dateTime, when } from '../../../format'
  import { store } from '../../../store.svelte'
  import type { BackupRun, Backups, DeployApp, RestoredDatabase } from '../../../types'
  import Badge from '../../atoms/badge.svelte'
  import Button from '../../atoms/button.svelte'
  import Icon from '../../atoms/icon.svelte'
  import Input from '../../atoms/input.svelte'
  import NativeSelect from '../../atoms/native-select.svelte'
  import Form from '../../molecules/form.svelte'
  import Modal from '../../molecules/modal.svelte'

  /**
   * The backups of a database that Temuku runs, or of the volumes of an app: the switch, how often, the days kept,
   * "Back up now" and the recent ones. A volume is restored in place. Of a Postgres also the weekly test, a restore of each
   * file into a new database, and the restored databases that a project can use.
   */
  let { app }: { app: DeployApp } = $props()

  const path = $derived(`/deploy/apps/${encodeURIComponent(app.id)}/backups`)
  let view = $state.raw<Backups | null>(null)
  let keep = $state(14)
  let error = $state('')

  async function attempt(f: () => Promise<unknown>) {
    try {
      await f()
      error = ''
    } catch (e) {
      error = message(e)
    }
  }
  const show = (v: Backups) => ((view = v), (keep = v.keep))
  const load = () => attempt(async () => show(await api<Backups>('GET', path)))
  // A backup that starts or ends comes as news about the app.
  $effect(() => {
    void app
    untrack(load)
  })
  const HOURS = { 1: 'Every hour', 6: 'Every 6 hours', 12: 'Every 12 hours', 24: 'Daily' }
  const WHAT = { postgres: 'Every database of this Postgres, with its roles,', redis: 'The data of this Redis', volumes: 'Every volume of this app' }
  const what = $derived(WHAT[app.managed ?? 'volumes'])
  const change = (body: { on?: boolean; keep?: number; hours?: number }) => attempt(async () => show(await api<Backups>('PATCH', path, body)))
  const now = () => attempt(() => api('POST', path))

  const at = (t: number) => new Date(t * 1000).toISOString()
  const total = (r: BackupRun) => r.databases.reduce((sum, d) => sum + d.bytes, 0)
  const busy = $derived(view?.runs[0]?.outcome === 'running')
  const KIND: Record<BackupRun['kind'], string> = { backup: '', test: 'Weekly test', restore: 'Restore' }
  const tables = (n = 0) => `${n} ${n === 1 ? 'table' : 'tables'}`
  type Entry = BackupRun['databases'][number]
  const label = (d: Entry) => ({ database: d.database, volume: d.database, redis: 'data', roles: 'roles' })[backupKind(d, app)]
  const said = (r: BackupRun, d: Entry) =>
    d.error
      ? `${label(d)} failed`
      : d.note
        ? `${d.database}: ${d.note}`
        : r.kind === 'backup'
          ? `${label(d)} ${bytes(d.bytes)}`
          : backupKind(d, app) === 'volume'
            ? `${d.database}, ${d.tables ?? 0} ${d.tables === 1 ? 'file' : 'files'}`
            : `${d.database}${d.restored ? ` into ${d.restored}` : ''}, ${tables(d.tables)}`
  const restorable = (r: BackupRun) => r.databases.filter((d) => !d.error && !d.note && ['database', 'volume'].includes(backupKind(d, app)))

  // One dialog at a time: a file to restore, or a restored database to use.
  let restoring = $state<{ run: BackupRun; database: string } | null>(null)
  let using = $state<RestoredDatabase | null>(null)
  let confirm = $state('')
  let waiting = $state.raw<string[] | null>(null)
  const close = () => ((restoring = null), (using = null), (confirm = ''))
  async function restore(run: BackupRun, database: string) {
    if (app.managed) await api('POST', `${path}/restore`, { run: run.id, database })
    else await api('POST', `${path}/restore-volume`, { run: run.id, volume: database, name: confirm })
    close()
    await load()
  }
  async function use(r: RestoredDatabase) {
    const tenant = `/deploy/apps/${encodeURIComponent(app.id)}/tenants/${encodeURIComponent(r.id)}/use`
    waiting = (await api<{ users: string[] }>('POST', tenant, { name: confirm })).users
    close()
    await load()
  }
</script>

<div class="grid gap-4 text-sm">
  {#if error}<p class="text-bad" role="alert">{error}</p>{/if}
  {#if view && !view.available}
    <p class="text-muted-ink">Connect a GitHub repository in the <a class="link" href="/settings?section=backups">hub settings</a> to back up this service.</p>
  {:else if view}
    <p class="text-muted-ink">
      {what} goes to {view.repository}, encrypted with the backup key.
      {#if view.next}Next: <time datetime={at(view.next)} title={dateTime(view.next)}>{when(view.next, store.now)}</time>.{/if}
    </p>
    <div class="flex flex-wrap items-end gap-4">
      <label class="flex min-h-10 items-center gap-2 max-sm:w-full">
        <input type="checkbox" class="accent-primary size-4" checked={view.on} onchange={(e) => change({ on: e.currentTarget.checked })} /> Automatic backups
      </label>
      <label class="grid gap-1">
        <span>How often</span>
        <NativeSelect class="w-40" value={String(view.hours ?? 24)} disabled={!view.on} onchange={(e) => change({ hours: Number(e.currentTarget.value) })}>
          {#each Object.entries(HOURS) as [hours, text] (hours)}<option value={hours}>{text}</option>{/each}
        </NativeSelect>
      </label>
      <label class="grid gap-1">
        <span>Days kept</span>
        <Input type="number" min="1" max="90" step="1" class="w-24" bind:value={keep} onchange={() => keep >= 1 && keep <= 90 && keep !== view?.keep && change({ keep })} />
      </label>
      <Button disabled={busy} onclick={now}>Back up now</Button>
    </div>
    {#if app.managed === 'postgres'}
      <p class="text-muted-ink">
        Each Sunday the newest backup is restored into a temporary database to prove that it works.
        {#if view.test}
          The last test <span class={view.test.outcome === 'failed' ? 'text-bad' : ''}>{view.test.outcome === 'ok' ? 'passed' : view.test.outcome === 'failed' ? 'failed' : 'runs'}</span>
          <time datetime={at(view.test.started)} title={dateTime(view.test.started)}>{when(view.test.started, store.now)}</time>.
        {:else}
          No test ran yet.
        {/if}
      </p>
    {/if}
    {#if view.restored.length}
      <section class="grid gap-2" aria-label="Restored databases">
        <h3 class="font-medium">Restored databases</h3>
        <ul class="grid gap-2">
          {#each view.restored as r (r.id)}
            <li class="flex flex-wrap items-center gap-x-3 gap-y-1">
              <code class="break-all">{r.database}</code>
              {#if r.project}<Button size="sm" variant="ghost" onclick={() => (using = r)}>Use for {r.project}</Button>{/if}
            </li>
          {/each}
        </ul>
        <p class="text-muted-ink text-xs">A copy that is not needed any more is dropped under Other projects, where it is left over.</p>
      </section>
    {/if}
    {#if waiting}<p role="status">{waiting.length ? `These wait for Apply: ${waiting.join(', ')}.` : 'The project uses it now.'}</p>{/if}
    {#if view.runs.length}
      <ol class="grid gap-3" aria-label="Recent backups">
        {#each view.runs as r (r.id)}
          {@const [text, tone] = BACKUP_OUTCOME[r.outcome]}
          {@const uncopied = r.databases.filter((d) => d.copy_error)}
          <li class="grid gap-1">
            <div class="flex flex-wrap items-center gap-2">
              {#if KIND[r.kind]}<span class="font-medium">{KIND[r.kind]}</span>{/if}
              <Badge {tone}>{text}</Badge>
              {#if uncopied.length}<Badge tone="warn">Second copy failed</Badge>{/if}
              <time class="text-muted-ink" datetime={at(r.started)} title={dateTime(r.started)}>{when(r.started, store.now)}</time>
              {#if r.outcome === 'ok' && r.kind === 'backup' && r.databases.length > 1}<span class="text-muted-ink">{bytes(total(r))}</span>{/if}
              {#if r.by}<span class="text-muted-ink">by {r.by}</span>{/if}
            </div>
            {#if r.databases.length}<p class="text-muted-ink">{r.databases.map((d) => said(r, d)).join(', ')}</p>{/if}
            {#each uncopied as d (d.database)}<p class="text-warn break-words">No second copy of {label(d)}. {d.copy_error}</p>{/each}
            {#if r.kind === 'backup' && restorable(r).length}
              <div class="-ml-2 flex flex-wrap gap-2">
                {#each restorable(r) as d (d.database)}
                  <Button size="sm" variant="ghost" disabled={busy} onclick={() => (restoring = { run: r, database: d.database })}>Restore {d.database}</Button>
                {/each}
              </div>
            {/if}
            {#if r.message}<p class="text-muted-ink break-words">{r.message}</p>{/if}
          </li>
        {/each}
      </ol>
    {:else}
      <p class="text-muted-ink">No backups yet.</p>
    {/if}
  {/if}
</div>

{#if restoring && !app.managed}
  {@const { run, database } = restoring}
  <Modal title="Restore {database}" onclose={close}>
    <Form run={() => restore(run, database)} action="Restore volume" danger disabled={confirm !== app.name}>
      <p>The volume {database} goes back to {dateTime(run.started)}.</p>
      <p class="caution"><Icon name="alert" /><span>{app.name} stops while this runs, and visitors see errors. What it wrote to {database} since then is no longer in the app. The volume as it is now stays on the server under another name.</span></p>
      <label class="grid gap-1">
        <span>Type <strong class="break-all">{app.name}</strong> to confirm</span>
        <Input bind:value={confirm} autocomplete="off" autocapitalize="off" spellcheck="false" />
      </label>
    </Form>
  </Modal>
{:else if restoring}
  {@const { run, database } = restoring}
  <Modal title="Restore {database}" onclose={close}>
    <Form run={() => restore(run, database)} action="Restore">
      <p>
        The backup of {database} from {dateTime(run.started)} goes into a new database,
        <code class="break-all">{view?.targets[database] ?? `${database}_restored`}</code>, of the same owner. Nothing that exists is changed.
      </p>
    </Form>
  </Modal>
{:else if using}
  {@const r = using}
  <Modal title="Use {r.database}" onclose={close}>
    <Form run={() => use(r)} action="Use this database" danger disabled={confirm !== r.database}>
      <p>{r.project} uses {r.database} from now on, with the same user and passwords. Its apps wait until their changes are applied.</p>
      <p class="caution"><Icon name="alert" /><span>The database it uses now is left over with its data until you drop it.</span></p>
      <label class="grid gap-1">
        <span>Type <strong class="break-all">{r.database}</strong> to confirm</span>
        <Input bind:value={confirm} autocomplete="off" autocapitalize="off" spellcheck="false" />
      </label>
    </Form>
  </Modal>
{/if}
