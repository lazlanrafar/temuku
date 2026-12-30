<script lang="ts">
  import { api } from '../../../api'
  import { download } from '../../../copy'
  import { projectHref } from '../../../nav'
  import type { Imported, Project, ProjectFile as Content } from '../../../types'
  import Button from '../../atoms/button.svelte'
  import Form from '../../molecules/form.svelte'
  import SettingBlock from '../../molecules/setting-block.svelte'
  import ProjectFile from './project-file.svelte'
  import ProjectMissing from './project-missing.svelte'

  /** Saves a project as a file, and takes one in. */
  let { project, replace }: { project: Project; replace: (p: Project) => void } = $props()

  const path = $derived(`/projects/${encodeURIComponent(project.id)}/file`)
  let file = $state.raw<Content | null>(null)
  let missing = $state.raw<string[] | null>(null)

  async function save() {
    download(`${project.name}.temuku.json`, JSON.stringify(await api<Content>('GET', path), null, 2), 'application/json')
  }
  async function load() {
    const { missing: left, ...next } = await api<Imported>('POST', path, file)
    replace(next)
    ;[missing, file] = [left, null]
  }
</script>

<SettingBlock title="Save as file" note="Its services, settings and the names of its variables. Secrets and data stay out.">
  <Form run={save} action="Save file" />
</SettingBlock>
<SettingBlock title="Import a file" note="Adds new services and changes those with the same name. Nothing is deleted, and nothing runs until you deploy.">
  {#if missing}
    <div class="grid gap-4" role="status">
      <p>Imported. The changes wait for a deploy.</p>
      <ProjectMissing {missing} />
      <div class="flex flex-wrap gap-3"><Button variant="primary" href={projectHref(project.id)}>Open project</Button><Button onclick={() => (missing = null)}>Import another</Button></div>
    </div>
  {:else if file}
    <Form run={load} action="Import">
      <ProjectFile bind:file has={[...project.apps, ...project.externals].map((s) => s.name)} />
      {#if file.isolated !== undefined && file.isolated !== project.isolated}<p class="text-warn text-xs">{file.isolated ? 'The project gets a network of its own.' : 'The project becomes open to the whole server.'}</p>{/if}
      {#snippet extra()}<Button type="button" onclick={() => (file = null)}>Cancel</Button>{/snippet}
    </Form>
  {:else}<ProjectFile bind:file />{/if}
</SettingBlock>
