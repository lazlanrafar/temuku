<script lang="ts">
  import { untrack, type Snippet } from 'svelte'
  import { api, message } from '../../api'
  import Button from '../../components/atoms/button.svelte'
  import Input from '../../components/atoms/input.svelte'
  import Form from '../../components/molecules/form.svelte'
  import Modal from '../../components/molecules/modal.svelte'
  import SettingBlock from '../../components/molecules/setting-block.svelte'
  import CopyLine from '../../components/molecules/copy-line.svelte'
  import SettingsTabs from '../../components/molecules/settings-tabs.svelte'
  import Icon from '../../components/atoms/icon.svelte'
  import ServiceVariables from '../../components/organisms/service/service-variables.svelte'
  import ProjectTransfer from '../../components/organisms/project/project-transfer.svelte'
  import DomainTable from '../../components/organisms/domain/domain-table.svelte'
  import { PROJECT_SETTINGS, projectHref, serverHref, serviceHref } from '../../nav'
  import { appIcon, changeOf, EXTERNALS, offers } from '../../projects'
  import { go } from '../../router.svelte'
  import { loadProjects, store } from '../../store.svelte'
  import type { Project } from '../../types'

  let { project, replace }: { project: Project; replace: (p: Project) => void } = $props()

  const path = $derived(`/projects/${encodeURIComponent(project.id)}`)
  const server = $derived(store.servers?.find((s) => s.id === project.server_id))
  let name = $state(untrack(() => project.name))
  let renaming = $state(false)
  let saving = $state(false)
  let failed = $state<{ what: 'is_shared' | 'isolated'; why: string } | null>(null)
  let deleting = $state(false)
  let typed = $state('')

  // A field opened by its button takes the keyboard at once.
  const focus = (el: HTMLElement) => el.focus()
  async function rename() {
    replace(await api<Project>('PATCH', path, { name: name.trim() }))
    renaming = false
    await loadProjects()
  }
  /** Saved as soon as it is switched; a refusal puts the switch back. */
  async function toggle(what: 'is_shared' | 'isolated', box: HTMLInputElement) {
    ;[saving, failed] = [true, null]
    try {
      replace(await api<Project>('PATCH', path, { [what]: box.checked }))
      await loadProjects()
    } catch (e) {
      failed = { what, why: message(e) }
      box.checked = !!project[what]
    } finally {
      saving = false
    }
  }
  /** Apps that take the new network with their next deploy. */
  const moving = $derived(project.apps.filter((a) => changeOf(a.config, 'network')).length)
  async function remove() {
    await api('DELETE', path, { name: typed })
    await loadProjects()
    go('/projects')
  }
  const NOTES: Record<string, string> = {
    domains: 'Each domain of its services, whether it leads here and has its certificate.',
    shared: 'Every service of this project can use them, as ${shared.KEY}.',
    server: 'Where the project runs, and who reaches its services.',
    file: 'Copy a project to another server, or keep its setup next to your code.',
  }
  const BODIES: Record<string, Snippet> = { general, domains, shared, server: place, file, danger }
</script>

{#snippet general()}
  <SettingBlock title="Name" note="Apps that exist keep their host names.">
    {#if renaming}
      <Form run={rename} action="Rename" disabled={!name.trim() || name.trim() === project.name}>
        <Input bind:value={name} required pattern="[a-z0-9]([a-z0-9\-]*[a-z0-9])?" title="a-z, 0-9 and dashes inside" maxlength={20} aria-label="Name" {@attach focus} autocomplete="off" autocapitalize="off" spellcheck="false" />
        {#snippet extra()}<Button type="button" onclick={() => ((renaming = false), (name = project.name))}>Cancel</Button>{/snippet}
      </Form>
    {:else}
      <div class="flex min-h-10 items-center gap-2.5 rounded-lg border py-1 pr-1 pl-3">
        <span class="min-w-0 flex-1 truncate">{project.name}</span>
        <Button size="sm" variant="ghost" type="button" onclick={() => ((name = project.name), (renaming = true))}>Rename</Button>
      </div>
    {/if}
  </SettingBlock>
  <SettingBlock title="Project ID">
    <CopyLine text={project.id} label="Project ID" />
  </SettingBlock>
{/snippet}
{#snippet domains()}<DomainTable apps={project.apps} />{/snippet}
{#snippet shared()}
  <ServiceVariables of="shared" name="shared" keys={project.shared?.keys ?? []} refs={project.shared?.refs ?? []} offers={offers(project, 'shared')} save={async (set, remove) => replace(await api<Project>('PUT', `${path}/shared`, { set, remove }))} load={() => api<{ env: Record<string, string> }>('GET', `${path}/shared/env`).then((r) => r.env)} />
{/snippet}
{#snippet place()}
  <SettingBlock title="Server" note="A project stays on its server.">
    <div class="flex min-h-10 items-center gap-2.5 rounded-lg border py-1 pr-1 pl-3">
      <span class="text-muted-ink"><Icon name="server" /></span>
      <span class="min-w-0 flex-1 truncate">{server?.name ?? 'Unknown server'}</span>
      <Button size="sm" variant="ghost" href={serverHref(project.server_id, 'deploy')}>Deployer</Button>
    </div>
  </SettingBlock>
  <SettingBlock title="Share services" note="Other projects on {server?.name ?? 'this server'} can use them, as {'${'}{project.name}.SERVICE.KEY{'}'}. It stays shared while one of them does.">
    <label class="flex min-h-10 items-center gap-2.5 rounded-lg border px-3 py-1">
      <span class="min-w-0 flex-1">{project.is_shared ? 'Shared' : 'Not shared'}</span>
      <input type="checkbox" class="accent-primary size-4 shrink-0" checked={project.is_shared} disabled={saving} onchange={(e) => toggle('is_shared', e.currentTarget)} aria-label="Share the services of this project" />
    </label>
    {@render refusal('is_shared')}
  </SettingBlock>
  {#if project.isolated !== undefined}
    <SettingBlock title="Isolated network" note="Its services reach each other and those of shared projects. Other containers on the server cannot reach them. A change needs a new deploy of its apps.">
      <label class="flex min-h-10 items-center gap-2.5 rounded-lg border px-3 py-1">
        <span class="min-w-0 flex-1">{project.isolated ? 'Isolated' : 'Open to the whole server'}</span>
        <input type="checkbox" role="switch" class="accent-primary size-4 shrink-0" checked={project.isolated} disabled={saving} onchange={(e) => toggle('isolated', e.currentTarget)} aria-label="Isolate the network of this project" />
      </label>
      {#if moving}<p role="status" class="text-warn text-xs">{moving} {moving === 1 ? 'app keeps its old network until it is' : 'apps keep their old network until they are'} deployed. <a class="link" href={projectHref(project.id)}>Open the canvas</a></p>{/if}
      {@render refusal('isolated')}
    </SettingBlock>
  {/if}
{/snippet}
{#snippet refusal(what: 'is_shared' | 'isolated')}{#if failed?.what === what}<p role="alert" class="alert">{failed.why}</p>{/if}{/snippet}
{#snippet file()}<ProjectTransfer {project} {replace} />{/snippet}
{#snippet danger()}
  {@const services = [...project.apps.map((a) => ({ id: a.id, name: a.name, icon: appIcon(a), note: a.managed ? `${EXTERNALS[a.managed].label}, run by Temuku` : 'App' })), ...project.externals.map((e) => ({ id: e.id, name: e.name, icon: EXTERNALS[e.icon].icon, note: `${EXTERNALS[e.icon].label}, outside of Temuku` }))]}
  <div class="grid gap-3">
    <h3 class="font-medium">Manage services</h3>
    <p class="caution"><Icon name="alert" /><span>A removed app stops, and its domains, variables, files and history are gone. Volumes stay on the server.</span></p>
    {#if services.length}
      <ul class="divide-y rounded-md border">
        {#each services as s (s.id)}
          <li class="flex min-h-11 items-center gap-3 px-3">
            <span class="text-muted-ink"><Icon name={s.icon} /></span>
            <span class="min-w-0 flex-1"><span class="block truncate font-medium">{s.name}</span><span class="text-muted-ink block truncate text-xs">{s.note}</span></span>
            <Button size="sm" variant="danger" href="{serviceHref(project.id, s.id)}?tab=settings">Remove</Button>
          </li>
        {/each}
      </ul>
    {:else}<p class="text-muted-ink text-[13px]">No services.</p>{/if}
  </div>
  <div class="grid gap-3">
    <h3 class="font-medium">Delete project</h3>
    <p class="caution"><Icon name="alert" /><span>The canvas, its shared variables and the cards of external services are gone. Those services run on.</span></p>
    <div><Button variant="danger" disabled={project.apps.length > 0} onclick={() => (deleting = true)}>Delete project</Button></div>
    {#if project.apps.length}<p class="text-muted-ink text-xs">Remove its apps first.</p>{/if}
  </div>
{/snippet}

<SettingsTabs sections={PROJECT_SETTINGS.map(([id, title, icon]) => ({ id, title, icon, note: NOTES[id], body: BODIES[id]! }))} />

{#if deleting}
  <Modal title="Delete {project.name}" onclose={() => ((deleting = false), (typed = ''))}>
    <Form run={remove} action="Delete project" danger disabled={typed !== project.name}>
      <p>The canvas, its shared variables and the cards of external services are gone. Those services run on.</p>
      <label class="grid gap-1">
        <span>Type <strong class="break-all">{project.name}</strong> to confirm</span>
        <Input bind:value={typed} autocomplete="off" autocapitalize="off" spellcheck="false" />
      </label>
    </Form>
  </Modal>
{/if}
