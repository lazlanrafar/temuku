<script lang="ts">
  import { tick } from 'svelte'
  import { api, message } from '../../../api'
  import { arrange } from '../../../canvas'
  import { allowed, changes, DEFAULTS, fromDraft, toDraft } from '../../../deploy'
  import { serviceHref } from '../../../nav'
  import { DATABASES, EXTERNALS, fromAddress, splitImage, type Database, type Service } from '../../../projects'
  import Button from '../../atoms/button.svelte'
  import Input from '../../atoms/input.svelte'
  import Segmented from '../../atoms/segmented.svelte'
  import { go } from '../../../router.svelte'
  import type { DeployApp, DeployOverview, External, ExternalIcon, NewApp, Project } from '../../../types'
  import ServiceAddressFields from './service-address-fields.svelte'
  import ServiceAppFields from './service-app-fields.svelte'
  import ServiceContainerField from './service-container-field.svelte'
  import Form from '../../molecules/form.svelte'
  import RevealField from '../../molecules/reveal-field.svelte'
  import SettingBlock from '../../molecules/setting-block.svelte'
  import ServiceLogo from '../../molecules/service-logo.svelte'
  import Icon, { type IconName } from '../../atoms/icon.svelte'
  import Modal from '../../molecules/modal.svelte'
  import SearchInput from '../../molecules/search-input.svelte'

  type Props = { project: Project; services: Service[]; put: (app: DeployApp) => void; putExternal: (e: External) => void; onclose: () => void }
  let { project, services, put, putExternal, onclose }: Props = $props()

  const id = $props.id()
  const server = $derived(project.server_id)
  const base = $derived(`/projects/${encodeURIComponent(project.id)}`)
  type Kind = 'app' | 'database' | ExternalIcon
  // logo: the kind whose logo stands for the choice, as for a linked database.
  const choices: { key: Kind; label: string; note: string; icon: IconName; logo?: string }[] = [
    { key: 'app', label: 'Container image', note: 'An app that Temuku deploys', icon: 'image', logo: 'docker' },
    { key: 'database', label: 'Database', note: 'PostgreSQL or Redis, run by Temuku', icon: 'volume' },
    ...(Object.entries(EXTERNALS) as [ExternalIcon, (typeof EXTERNALS)[ExternalIcon]][]).map(([key, e]) => ({ key, label: e.label, note: 'Runs already, connect it', icon: e.icon, logo: key })),
  ]
  let kind = $state<Kind | null>(null)
  let find = $state('')
  const shown = $derived(choices.filter((c) => `${c.label} ${c.note} database docker`.toLowerCase().includes(find.trim().toLowerCase())))

  let images = $state.raw<string[] | null>(null)
  let error = $state('')
  $effect(() => {
    api<DeployOverview>('GET', `/servers/${encodeURIComponent(server)}/deploy`).then(
      (o) => (images = o.deployer?.images ?? []),
      (e) => (error = message(e)),
    )
  })

  let name = $state('')
  let image = $state('')
  let tag = $state('')
  let container = $state('')
  let address = $state('')
  let draft = $state(toDraft(DEFAULTS))
  const source = $derived(splitImage(image))
  const refused = $derived(!!images && source.image.includes('/') && !allowed(source.image, images))
  // Picking is the default: an entry with * picks the start of the name, the rest is typed.
  const offered = $derived((images ?? []).map((i) => ({ entry: i, value: i.endsWith('*') ? i.slice(0, -1) : i })))
  let followed = ''
  /** The name follows the image until somebody types another, like the database choice. */
  function follow() {
    const { image: picked, tag: typed } = splitImage(image)
    if (typed) [image, tag] = [picked, typed]
    const next = picked.split('/').pop()!.replace(/[^a-z0-9-]/g, '').replace(/^-+|-+$/g, '').slice(0, 40)
    if (!name || name === followed) name = services.some((s) => s.name === next) ? '' : next
    followed = name
  }
  const taken = $derived(name === 'shared' || services.some((s) => s.name === name))
  let database = $state<Database>('postgres')
  const db = $derived(DATABASES[database])
  const DB_LABELS = Object.fromEntries(Object.entries(DATABASES).map(([k, d]) => [k, d.label])) as Record<Database, string>
  /** The name follows the choice until somebody types another. */
  function pickDatabase(next: Database) {
    if (!name || name === db.kind) name = services.some((s) => s.name === DATABASES[next].kind) ? '' : DATABASES[next].kind
    database = next
  }

  async function choose(key: Kind, e: Event) {
    const root = (e.currentTarget as HTMLElement).closest('dialog')
    kind = key
    if (key === 'database') pickDatabase(database)
    else if (key !== 'app' && key !== 'other' && !services.some((s) => s.name === key)) name = key
    await tick()
    root?.querySelector<HTMLElement>('form:not([method]) input')?.focus()
  }

  /** Under the cards that are there. */
  const place = () => arrange([...services.map((s) => ({ id: s.id, x: s.x, y: s.y, strips: s.volumes.length, uses: s.uses })), { id: '', x: 0, y: 0, strips: 0, uses: [] }]).get('')!

  async function create() {
    if (kind === 'app') {
      const body: NewApp = { name, image: source.image, ...((tag.trim() || source.tag) && { tag: tag.trim() || source.tag }), ...place(), ...changes(DEFAULTS, fromDraft(draft)) }
      const app = await api<DeployApp>('POST', `${base}/apps`, body)
      put(app)
      go(`${serviceHref(project.id, app.id)}?tab=variables`)
    } else if (kind === 'database') {
      const app = await api<DeployApp>('POST', `${base}/apps`, { name, managed: database, ...place() })
      put(app)
      go(serviceHref(project.id, app.id))
    } else {
      const made = await api<External>('POST', `${base}/externals`, { name, icon: kind, container: container.trim() || null, ...place() })
      putExternal(made)
      const set = address.trim() ? fromAddress(kind!, address) : null
      // The card exists by now. When only this fails, the panel has the same field again.
      if (set) putExternal(await api<External>('PUT', `/projects/externals/${encodeURIComponent(made.id)}/env`, { set, remove: [] }))
      go(`${serviceHref(project.id, made.id)}`)
    }
    onclose()
  }
</script>

<Modal title={kind === null ? 'Add a service' : kind === 'app' ? 'Container image' : kind === 'database' ? 'Database' : `Connect ${EXTERNALS[kind].label}`} {onclose}>
  {#if kind === null}
    <SearchInput class="mb-3" bind:value={find} placeholder="What would you like to add?" aria-label="Find a kind of service" />
    <ul class="grid gap-0.5">
      {#each shown as c (c.key)}
        <li>
          <button class="hover:bg-muted flex min-h-12 w-full items-center gap-3 rounded-md px-3 text-left" onclick={(e) => choose(c.key, e)}>
            <span class="text-muted-ink"><ServiceLogo kind={c.logo} icon={c.icon} /></span>
            <span class="min-w-0 flex-1">{c.label}<span class="text-muted-ink block text-xs">{c.note}</span></span>
            <span class="text-muted-ink"><Icon name="right" /></span>
          </button>
        </li>
      {:else}
        <li class="text-muted-ink px-3 py-4">Nothing has this name.</li>
      {/each}
    </ul>
  {:else}
    <Form run={create} action={kind === 'app' ? 'Add app' : kind === 'database' ? 'Add database' : 'Connect'} disabled={!name || taken || (kind === 'app' ? !source.image : kind !== 'database' && !!address.trim() && !fromAddress(kind, address))}>
      {#if kind === 'database'}
        <div class="grid gap-1">
          <Segmented label="Database" options={DB_LABELS} value={database} onpick={pickDatabase} />
          <span class="text-muted-ink text-xs">{db.note} This choice cannot be changed later.</span>
          {#if images && !allowed(db.image, images)}<span class="text-warn text-xs break-words">This server does not allow {db.image} yet. Add it to TEMUKU_IMAGES on the Deploy page of the server, or its deploys fail.</span>{/if}
        </div>
      {/if}
      {#if kind === 'app'}
        {#snippet typed()}
          <Input bind:value={image} list={id} required pattern=".*[^/:]" title="The whole name of the image" maxlength={330} placeholder="ghcr.io/acme/shop" aria-label="Image" autocomplete="off" autocapitalize="off" spellcheck="false" onchange={follow} />
          <datalist {id}>{#each offered.filter((o) => o.value === o.entry) as o (o.entry)}<option value={o.value}></option>{/each}</datalist>
        {/snippet}
        <SettingBlock title="Image" note="Where the app comes from. Pick one this server allows.">
          {#if images === null && !error}
            <p class="text-muted-ink text-xs">Loading the images this server allows.</p>
          {:else if offered.length}
            <ul class="divide-y rounded-lg border" role="radiogroup" aria-label="Images this server allows">
              {#each offered as o (o.entry)}
                <li>
                  <label class="hover:bg-muted flex min-h-10 items-center gap-2.5 px-3 py-1">
                    <input type="radio" class="accent-primary size-4 shrink-0" name="{id}-image" value={o.value} bind:group={image} onchange={follow} />
                    <span class="text-muted-ink"><ServiceLogo image={o.entry.endsWith('*') ? null : o.entry} icon="image" /></span>
                    <code class="min-w-0 flex-1 break-all">{o.entry}</code>
                    {#if o.value !== o.entry}<span class="text-muted-ink text-xs">type the rest</span>{/if}
                  </label>
                </li>
              {/each}
            </ul>
            <RevealField add="Another image" filled={!!image && !offered.some((o) => o.value === o.entry && o.value === image)}>{@render typed()}</RevealField>
          {:else}
            {@render typed()}
          {/if}
          {#if refused}<p class="text-warn text-xs break-words">This server does not allow {source.image} yet, so a deploy would be refused. Add it to TEMUKU_IMAGES on the Deploy page of the server.</p>
          {:else if error}<p class="text-bad text-xs">{error}</p>
          {:else if images?.length === 0}<p class="text-warn text-xs">This server allows no image yet. Add one to TEMUKU_IMAGES on the Deploy page of the server.</p>{/if}
        </SettingBlock>
        <SettingBlock title="Version" note="The tag to deploy, for example v1.0.0. Settings can change it later.">
          <Input bind:value={tag} class="w-48" pattern="[A-Za-z0-9_][A-Za-z0-9._\-]*" title="Letters, numbers, dots, dashes and _" maxlength={128} placeholder="v1.0.0" aria-label="Tag" autocomplete="off" autocapitalize="off" spellcheck="false" />
        </SettingBlock>
      {/if}
      <label class="grid gap-1">
        <span>Name</span>
        <Input bind:value={name} required pattern="[a-z0-9]([a-z0-9\-]*[a-z0-9])?" title="a-z, 0-9 and dashes inside" maxlength={40} placeholder={kind === 'app' ? 'shop' : kind === 'database' ? db.kind : kind} autocomplete="off" autocapitalize="off" spellcheck="false" />
        {#if taken}<span class="text-bad text-xs">This project has a service with this name already.</span>
        {:else}<span class="text-muted-ink text-xs">Others use its variables as <code>{'${'}{name || 'name'}.KEY}</code>.</span>{/if}
      </label>
      {#if kind === 'app'}
        <ServiceAppFields bind:draft part="basic" />
        <p class="text-muted-ink text-xs">It gets 512 MB of memory, which its settings can change. Nothing runs yet: add its variables next, then deploy.</p>
      {:else if kind === 'database'}
        <p class="text-muted-ink text-xs">Temuku makes its password and settings. Nothing runs yet: apply the changes to start it.</p>
      {:else}
        {#if EXTERNALS[kind].address}<ServiceAddressFields icon={kind} bind:value={address} />{/if}
        <ServiceContainerField server={project.server_id} bind:value={container} />
      {/if}
      {#snippet extra()}<Button type="button" onclick={() => (kind = null)}>Back</Button>{/snippet}
    </Form>
  {/if}
</Modal>
