<script lang="ts">
  import { untrack } from 'svelte'
  import { api } from '../../../api'
  import { allowed, changes, fromDraft, isVersion, rebase, settingsOf, toDraft } from '../../../deploy'
  import { projectHref } from '../../../nav'
  import { splitImage } from '../../../projects'
  import Button from '../../atoms/button.svelte'
  import Input from '../../atoms/input.svelte'
  import Segmented from '../../atoms/segmented.svelte'
  import { go } from '../../../router.svelte'
  import type { AppConfig, AppSettings, Deploy, DeployApp, DeployOverview, ProjectSummary } from '../../../types'
  import ServiceAppFields from './service-app-fields.svelte'
  import Icon from '../../atoms/icon.svelte'
  import SelectImage from '../../molecules/select-image.svelte'
  import SettingBlock from '../../molecules/setting-block.svelte'
  import ServiceCronRuns from './service-cron-runs.svelte'
  import ServiceToken from './service-token.svelte'
  import Form from '../../molecules/form.svelte'
  import Modal from '../../molecules/modal.svelte'
  import SettingsSections from '../../molecules/settings-sections.svelte'

  let { app, config, put, load }: { app: DeployApp; config: AppConfig; put: (app: DeployApp) => void; load: () => Promise<void> } = $props()

  type Saved = { name: string; image: string; tag: string; settings: AppSettings }
  const saved = $derived<Saved>({ name: app.name, image: app.image, tag: config.tag ?? '', settings: settingsOf(config) })
  const form = (s: Saved) => ({ name: s.name, image: s.image, tag: s.tag, ...toDraft(s.settings) })
  let base = untrack(() => form(saved))
  let draft = $state(untrack(() => form(saved)))
  const typed = $derived.by(() => {
    const { name, image, tag, ...rest } = draft
    const before = { name: saved.name, image: saved.image, tag: saved.tag, ...saved.settings }
    return changes(before as unknown as AppSettings, { name: name.trim(), image: image.trim(), tag: tag.trim(), ...fromDraft(rest) } as unknown as AppSettings) as Record<string, unknown>
  })

  // Somebody else saved, or this form did: what is typed here stays.
  $effect(() => {
    const next = form(saved)
    untrack(() => {
      // Most events change nothing here, and new objects would take the focus out of a field.
      if (JSON.stringify(next) === JSON.stringify(base)) return
      draft = rebase($state.snapshot(draft) as typeof next, base, next)
      base = next
    })
  })

  const SECTIONS = {
    source: ['name', 'image', 'tag'],
    network: ['domains', 'port', 'blocked_paths', 'noindex'],
    scale: ['memory_mb', 'milli_cpus'],
    deploy: ['health_path', 'health_secs', 'drain_secs', 'stop_secs', 'single', 'pre_deploy', 'command', 'restart'],
    volumes: ['volumes'],
    schedule: ['cron'],
  }
  const of = (keys: string[]) => Object.fromEntries(Object.entries(typed).filter(([key]) => keys.includes(key)))
  const save = async (keys: string[]) => {
    const next = await api<DeployApp>('PATCH', `/deploy/apps/${encodeURIComponent(app.id)}`, of(keys))
    put(next)
    if (keys.includes('name')) await load()
  }

  // Nothing to type unless asked: the image of the allowed list, a tag that ran before.
  let editing = $state({ tag: false, name: false })
  // A field opened by its button takes the keyboard at once.
  const focus = (el: HTMLElement) => el.focus()
  let images = $state.raw<string[]>([])
  let ran = $state.raw<string[]>([])
  let used = $state.raw<ProjectSummary[]>([])
  $effect(() => {
    api<DeployOverview>('GET', `/servers/${encodeURIComponent(app.server_id)}/deploy`).then((o) => (images = o.deployer?.images ?? []), () => {})
    api<ProjectSummary[]>('GET', '/projects').then((list) => (used = list.filter((p) => p.server_id === app.server_id)), () => {})
    api<Deploy[]>('GET', `/deploy/apps/${encodeURIComponent(app.id)}/deploys`).then((list) => (ran = list.filter((d) => d.status === 'succeeded' && isVersion(d)).map((d) => d.tag)), () => {})
  })
  // What the hub knows by name: the image now, the exact ones the server allows, those other services of the server run.
  const choices = $derived.by(() => {
    const notes = new Map<string, string[]>([[saved.image, ['now']]])
    const add = (image: string, note: string) => notes.set(image, [...(notes.get(image) ?? []), note])
    for (const i of images) if (!i.endsWith('*')) add(i, 'allowed on this server')
    for (const p of used) for (const s of p.services) if (s.image && s.id !== app.id) add(s.image, `used by ${p.name}/${s.name}`)
    const say = (n: string[]) => [...new Set(n)].slice(0, 2).join(', ') + (n.length > 2 ? ` and ${n.length - 2} more` : '')
    return [...notes].map(([image, n]) => ({ image, note: say(n).replace(/^./, (c) => c.toUpperCase()) }))
  })
  const versions = $derived([...new Set([draft.tag, saved.tag, ...ran].filter(Boolean))].slice(0, 8))

  let deleting = $state(false)
  let confirm = $state('')
  let data = $state(false)
  async function remove() {
    // 204 when it is gone, or the deploy that still removes it.
    await api<Deploy | undefined>('DELETE', `/deploy/apps/${encodeURIComponent(app.id)}`, { name: confirm, ...(data && { data: true }) })
    await load()
    go(projectHref(app.project_id))
  }
</script>

{#snippet part(keys: string[], done: string, fields: import('svelte').Snippet)}
  {@const dirty = Object.keys(of(keys)).length > 0}
  <Form run={() => save(keys)} action="Save" done={dirty ? '' : done} disabled={!dirty}>
    <div class="grid gap-6">{@render fields()}</div>
  </Form>
{/snippet}

{#snippet name()}
  <SettingBlock title="Name" note="References to it are changed too. On the server it stays {app.slug}.">
    {#if editing.name}
      <Input bind:value={draft.name} required pattern="[a-z0-9]([a-z0-9\-]*[a-z0-9])?" title="a-z, 0-9 and dashes inside" maxlength={40} aria-label="Name" {@attach focus} autocomplete="off" autocapitalize="off" spellcheck="false" />
    {:else}
      <div class="flex min-h-10 items-center gap-2.5 rounded-lg border py-1 pr-1 pl-3">
        <span class="min-w-0 flex-1 truncate">{draft.name}</span>
        <Button size="sm" variant="ghost" type="button" onclick={() => (editing.name = true)}>Rename</Button>
      </div>
    {/if}
  </SettingBlock>
{/snippet}
{#snippet source()}
  {#snippet fields()}
    <SettingBlock title="Image" note="Where the app comes from.">
      <SelectImage
        bind:value={draft.image}
        {choices}
        ontyped={() => {
          const { image, tag } = splitImage(draft.image)
          if (tag) [draft.image, draft.tag] = [image, tag]
        }}
      />
      {#if images.length && draft.image.includes('/') && !allowed(draft.image.trim(), images)}
        <p class="text-warn text-xs">This server does not allow {draft.image} yet, so a deploy would be refused. Add it to TEMUKU_IMAGES on the Deploy page of the server.</p>
      {/if}
    </SettingBlock>
    <SettingBlock title="Version" note="The tag the next deploy runs. A tag the registry does not have fails the deploy, and the running version keeps serving.">
      <div class="flex flex-wrap items-center gap-3">
        {#if versions.length > 1}<Segmented label="Version" options={Object.fromEntries(versions.map((v) => [v, v]))} value={draft.tag} onpick={(v) => (draft.tag = v)} />{/if}
        {#if editing.tag}
          <Input bind:value={draft.tag} class="w-48" required pattern="[A-Za-z0-9_][A-Za-z0-9._\-]*" title="Letters, numbers, dots, dashes and _" maxlength={128} placeholder="v1.0.0" aria-label="Tag" {@attach focus} autocomplete="off" autocapitalize="off" spellcheck="false" />
        {:else}
          {#if versions.length <= 1}<code class="rounded-lg border px-3 py-2">{draft.tag}</code>{/if}
          <Button type="button" onclick={() => (editing.tag = true)}><Icon name="plus" />Another tag</Button>
        {/if}
      </div>
    </SettingBlock>
    {@render name()}
  {/snippet}
  {@render part(SECTIONS.source, 'Saved.', fields)}
{/snippet}
{#snippet network()}
  {#snippet fields()}
    <ServiceAppFields bind:draft part="network" {app} />
    <SettingBlock title="Private address" note="Other containers on this server reach it here, without leaving the server.">
      <div class="flex min-h-10 items-center gap-2.5 rounded-lg border px-3 py-2">
        <span class="text-ok"><Icon name="check" /></span>
        <code class="min-w-0 break-all">{app.slug}{config.port ? `:${config.port}` : ''}</code>
      </div>
    </SettingBlock>
    <ServiceAppFields bind:draft part="paths" />
  {/snippet}
  {@render part(SECTIONS.network, 'Saved. Used from the next deploy.', fields)}
{/snippet}
{#snippet scale()}
  {#snippet fields()}<ServiceAppFields bind:draft part="scale" />{/snippet}
  {@render part(SECTIONS.scale, 'Saved. Used from the next deploy.', fields)}
{/snippet}
{#snippet deploys()}
  {#snippet fields()}<ServiceAppFields bind:draft part="deploy" />{/snippet}
  {@render part(SECTIONS.deploy, 'Saved. Used from the next deploy.', fields)}
{/snippet}
{#snippet volumes()}
  {#snippet fields()}<ServiceAppFields bind:draft part="volumes" />{/snippet}
  {@render part(SECTIONS.volumes, 'Saved. Used from the next deploy.', fields)}
{/snippet}
{#snippet schedule()}
  {#snippet fields()}<ServiceAppFields bind:draft part="schedule" />{/snippet}
  {@render part(SECTIONS.schedule, 'Saved. Used from the next deploy.', fields)}
  {#if config.cron.length}<ServiceCronRuns {app} />{/if}
{/snippet}
{#snippet token()}<ServiceToken {app} token={config.token} {load} />{/snippet}
<!-- The hub makes everything else of a managed database. -->
{#snippet managedName()}
  {#snippet fields()}{@render name()}{/snippet}
  {@render part(['name'], 'Saved.', fields)}
{/snippet}
{#snippet memory()}
  {#snippet fields()}
    <label class="grid gap-1 sm:max-w-xs">
      <span>Memory limit (MB)</span>
      <Input type="number" min="1" step="1" placeholder="No limit" bind:value={draft.memory_mb} />
    </label>
  {/snippet}
  {@render part(['memory_mb'], 'Saved. Used from the next deploy.', fields)}
{/snippet}
{#snippet danger()}<div><Button variant="danger" onclick={() => (deleting = true)}>Delete service</Button></div>{/snippet}

{#if app.managed}
  <SettingsSections
    filterable={false}
    sections={[
      { id: 'source', title: 'Name', icon: 'image', body: managedName },
      { id: 'scale', title: 'Scale', icon: 'cpu', note: 'The most it may use.', body: memory },
      { id: 'danger', title: 'Danger', icon: 'alert', note: 'The service stops, and its settings and history are gone. Its data stays on the server unless you delete it too.', body: danger },
    ]}
  />
{:else}
  <SettingsSections
    sections={[
      { id: 'source', title: 'Source', icon: 'image', note: 'What the next deploy runs.', find: 'name image tag version', body: source },
      { id: 'network', title: 'Networking', icon: 'network', note: 'How visitors and other services reach it.', find: 'domain port path certificate host', body: network },
      { id: 'scale', title: 'Scale', icon: 'cpu', note: 'The most it may use.', find: 'memory ram cpu limit', body: scale },
      { id: 'deploy', title: 'Deploy', icon: 'deploy', note: 'How a new version takes over.', find: 'health check seconds drain stop single version pre-deploy migration start command restart', body: deploys },
      { id: 'schedule', title: 'Schedule', icon: 'process', note: 'Commands that run on a schedule, like cron. Times are in UTC.', find: 'cron job scheduled task timer backup', body: schedule },
      { id: 'volumes', title: 'Volumes', icon: 'volume', note: 'Folders that survive a deploy. Temuku never deletes one.', find: 'folder data storage', body: volumes },
      { id: 'actions', title: 'GitHub Actions', icon: 'lock', note: 'A token that can deploy this one service and read how its deploys went. Nothing else.', find: 'token ci', body: token },
      { id: 'danger', title: 'Danger', icon: 'alert', note: 'The service stops, and its domains, variables, files and history are gone. Volumes stay on the server.', find: 'delete remove', body: danger },
    ]}
  />
{/if}

{#if deleting}
  <Modal title="Delete {app.name}" onclose={() => ((deleting = false), (confirm = ''), (data = false))}>
    <Form run={remove} action="Delete service" danger disabled={confirm !== app.name}>
      {#if app.managed}
        <p>The service stops, and its settings and history are gone. Apps that use it lose their connection.</p>
        <label class="flex min-h-10 items-center gap-2"><input type="checkbox" class="accent-primary size-4" bind:checked={data} /> Also delete the data</label>
        <p class="text-xs {data ? 'text-bad' : 'text-muted-ink'}">{data ? 'Its volume and all the data in it are deleted for good. Nobody can bring them back.' : 'The data stays in its volume on the server.'}</p>
      {:else}
        <p>The service stops, and its domains, variables, files and history are gone. Volumes stay, only somebody on the server can delete them.</p>
      {/if}
      <label class="grid gap-1">
        <span>Type <strong class="break-all">{app.name}</strong> to confirm</span>
        <Input bind:value={confirm} autocomplete="off" autocapitalize="off" spellcheck="false" />
      </label>
    </Form>
  </Modal>
{/if}
