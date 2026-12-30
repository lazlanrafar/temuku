<script lang="ts">
  import { api, message } from '../../../api'
  import { projectHref } from '../../../nav'
  import Input from '../../atoms/input.svelte'
  import NativeSelect from '../../atoms/native-select.svelte'
  import { go } from '../../../router.svelte'
  import { deployerServers, loadProjects } from '../../../store.svelte'
  import type { Imported, Project, ProjectFile as Content, ServerSummary } from '../../../types'
  import Button from '../../atoms/button.svelte'
  import Segmented from '../../atoms/segmented.svelte'
  import Form from '../../molecules/form.svelte'
  import Modal from '../../molecules/modal.svelte'
  import ProjectFile from './project-file.svelte'
  import ProjectMissing from './project-missing.svelte'

  /** Without `server` the dialog asks for one. */
  let { server, onclose }: { server?: string; onclose: () => void } = $props()

  let name = $state('')
  let servers = $state.raw<ServerSummary[] | null>(null)
  let chosen = $state('')
  let error = $state('')
  let start = $state<'empty' | 'file'>('empty')
  let file = $state.raw<Content | null>(null)
  /** Made from a file that left values open. */
  let made = $state.raw<Imported | null>(null)
  // The name of the file, until somebody types another.
  $effect(() => {
    if (file) name = file.name
  })

  $effect(() => {
    if (server) return
    deployerServers().then(
      (found) => {
        servers = found
        chosen ||= found[0]?.id ?? ''
      },
      (e) => (error = message(e)),
    )
  })

  async function create() {
    const server_id = server ?? chosen
    const project: Project & Partial<Imported> = start === 'file' ? await api<Imported>('POST', '/projects/file', { server_id, file: { ...file, name } }) : await api<Project>('POST', '/projects', { server_id, name })
    loadProjects()
    if (project.missing?.length) made = project as Imported
    else go(projectHref(project.id))
  }
</script>

<Modal title="New project" {onclose}>
  {#if made}
    <div class="grid gap-4" role="status">
      <p>{made.name} is ready. Nothing runs yet.</p>
      <ProjectMissing missing={made.missing} />
      <div><Button variant="primary" href={projectHref(made.id)}>Open project</Button></div>
    </div>
  {:else}
    <Form run={create} action="Create project" disabled={!name || !(server ?? chosen) || (start === 'file' && !file)}>
      <Segmented label="Start with" options={{ empty: 'Empty', file: 'From a file' }} value={start} onpick={(s) => (start = s)} />
      {#if start === 'file'}<ProjectFile bind:file />{/if}
      <label class="grid gap-1">
        <span>Name</span>
        <Input bind:value={name} required pattern="[a-z0-9]([a-z0-9\-]*[a-z0-9])?" title="a-z, 0-9 and dashes inside" maxlength={20} placeholder="shop" autocomplete="off" autocapitalize="off" spellcheck="false" />
        <span class="text-muted-ink text-xs">Small letters, numbers and dashes. The host names of its apps start with it.</span>
      </label>
      {#if !server}
        <label class="grid gap-1">
          <span>Server</span>
          <NativeSelect bind:value={chosen} required disabled={!servers?.length}>
            {#each servers ?? [] as s (s.id)}<option value={s.id}>{s.name}</option>{/each}
          </NativeSelect>
          <span class="text-muted-ink text-xs">{servers && !servers.length ? 'No server has a deployer yet. Install one on the Deploy page of a server.' : 'Only servers with a deployer. A project stays on its server.'}</span>
        </label>
      {/if}
      {#if error}<p role="alert" class="alert">{error}</p>{/if}
    </Form>
  {/if}
</Modal>
