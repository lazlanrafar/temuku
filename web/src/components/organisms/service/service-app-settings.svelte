<script lang="ts">
  import { untrack } from 'svelte'
  import { api } from '../../../api'
  import { changes, fromDraft, rebase, settingsOf, toDraft } from '../../../deploy'
  import { projectHref } from '../../../nav'
  import { splitImage } from '../../../projects'
  import Button from '../../atoms/button.svelte'
  import Input from '../../atoms/input.svelte'
  import { go } from '../../../router.svelte'
  import type { AppConfig, AppSettings, Deploy, DeployApp } from '../../../types'
  import ServiceAppFields from './service-app-fields.svelte'
  import Icon from '../../atoms/icon.svelte'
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
    network: ['domains', 'port', 'blocked_paths'],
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
  <label class="grid gap-1">
    <span>Name</span>
    <Input bind:value={draft.name} required pattern="[a-z0-9]([a-z0-9\-]*[a-z0-9])?" title="a-z, 0-9 and dashes inside" maxlength={40} autocomplete="off" autocapitalize="off" spellcheck="false" />
    <span class="text-muted-ink text-xs">References to it are changed too. On the server it stays <code>{app.slug}</code>.</span>
  </label>
{/snippet}
{#snippet source()}
  {#snippet fields()}
    {@render name()}
    <div class="grid gap-4 sm:grid-cols-[2fr_1fr]">
      <label class="grid content-start gap-1">
        <span>Image</span>
        <Input
         
          bind:value={draft.image}
          required
          maxlength={200}
          autocomplete="off"
          autocapitalize="off"
          spellcheck="false"
          onchange={() => {
            const { image, tag } = splitImage(draft.image)
            if (tag) [draft.image, draft.tag] = [image, tag]
          }}
        />
      </label>
      <label class="grid content-start gap-1">
        <span>Tag</span>
        <Input bind:value={draft.tag} required pattern="[A-Za-z0-9_][A-Za-z0-9._\-]*" title="Letters, numbers, dots, dashes and _" maxlength={128} placeholder="v1.0.0" autocomplete="off" autocapitalize="off" spellcheck="false" />
      </label>
    </div>
  {/snippet}
  {@render part(SECTIONS.source, 'Saved.', fields)}
{/snippet}
{#snippet network()}
  {#snippet fields()}
    <ServiceAppFields bind:draft part="network" />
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
