<script lang="ts">
  import { api, message } from '../../../api'
  import { githubReturn, installUrl, postManifest } from '../../../backups'
  import { bytes, dateTime, when } from '../../../format'
  import { go } from '../../../router.svelte'
  import { store } from '../../../store.svelte'
  import type { BackupSettings, GithubRepository } from '../../../types'
  import Button from '../../atoms/button.svelte'
  import Icon from '../../atoms/icon.svelte'
  import Input from '../../atoms/input.svelte'
  import CopyLine from '../../molecules/copy-line.svelte'
  import Form from '../../molecules/form.svelte'
  import Modal from '../../molecules/modal.svelte'

  let saved = $state.raw<BackupSettings | null>(null)
  let error = $state('')
  let repository = $state('')
  let token = $state('')
  let asking = $state(false)
  let organization = $state('')
  let inOrganization = $state(false)
  let withToken = $state(false)
  let disconnecting = $state(false)
  /** The repositories of the installation, while the owner picks one. */
  let choices = $state.raw<GithubRepository[]>([])
  let filter = $state('')
  const privates = $derived(choices.filter((c) => c.private))
  const shown = $derived(privates.filter((c) => c.full_name.toLowerCase().includes(filter.trim().toLowerCase())))
  /** Where the owner deletes the App on GitHub, after a disconnect. */
  let appUrl = $state('')
  // GitHub sends the owner back only to an https address of the hub.
  const https = location.protocol === 'https:'

  function show(b: BackupSettings) {
    saved = b
    repository = b.repository ?? ''
    token = ''
  }
  api<BackupSettings>('GET', '/settings/backups').then(show, (e) => (error = message(e)))

  // Back from GitHub: the address is cleaned at once, so a reload never sends a used code again.
  const back = githubReturn(location.search)
  if (back) {
    go(`${location.pathname}?section=backups`, true)
    finish().catch((e) => (error = message(e)))
  }

  async function finish() {
    if (back?.step === 'created') {
      const { install_url } = await api<{ install_url: string }>('POST', '/settings/backups/github/created', { code: back.code, state: back.state })
      location.assign(install_url)
    } else if (back?.step === 'installed') {
      await install(back.installation_id)
    }
  }

  /** Without an id the hub uses the installation it kept: the list again, or the pick of another repository. */
  async function install(id?: number, repository?: string) {
    const answer = await api<{ repositories: GithubRepository[]; settings: BackupSettings }>('POST', '/settings/backups/github/installed', { installation_id: id, repository })
    show(answer.settings)
    choices = repository || (id && answer.settings.via_app) ? [] : answer.repositories
    filter = ''
  }

  async function pick(name: string) {
    error = ''
    await install(undefined, name).catch((e) => (error = message(e)))
  }

  async function connect() {
    const { url, manifest } = await api<{ url: string; manifest: string }>('POST', '/settings/backups/github/start', { organization: organization.trim() })
    postManifest(url, manifest)
  }

  async function disconnect() {
    const answer = await api<{ app_url: string; settings: BackupSettings }>('DELETE', '/settings/backups/github')
    show(answer.settings)
    ;[choices, appUrl, disconnecting] = [[], answer.app_url, false]
  }

  async function save() {
    show(await api<BackupSettings>('PUT', '/settings/backups', { repository: repository.trim(), token: token.trim() }))
  }

  async function download() {
    const { identity } = await api<{ identity: string }>('POST', '/settings/backups/key')
    const url = URL.createObjectURL(new Blob([identity], { type: 'text/plain' }))
    Object.assign(document.createElement('a'), { href: url, download: 'temuku-backup-key.txt' }).click()
    // Some browsers read the address only after click() returns.
    setTimeout(() => URL.revokeObjectURL(url), 1000)
    asking = false
    saved = await api<BackupSettings>('GET', '/settings/backups')
  }
</script>

{#if error}<p role="alert" class="alert">{error}</p>{/if}
{#if saved}
  <div class="grid gap-3">
    {#if saved.app}
      {#if choices.length}
        <!-- Like picking a repository in a deploy service: GitHub says which ones the App reaches, the owner picks here. -->
        <p>Pick the private repository for the backups.</p>
        {#if privates.length > 6}<Input bind:value={filter} autocomplete="off" spellcheck="false" placeholder="Search repositories" aria-label="Search repositories" />{/if}
        <ul class="max-h-72 overflow-y-auto rounded-lg border p-1">
          {#each shown as choice (choice.full_name)}
            <li><button type="button" class="menu-item hover:bg-muted" onclick={() => pick(choice.full_name)}>
              <Icon name="lock" /><span class="truncate">{choice.full_name}</span>
              {#if choice.full_name === saved.repository}<span class="text-muted-ink ml-auto text-xs">now</span>{/if}
            </button></li>
          {:else}
            <li class="text-muted-ink p-2 text-xs">{privates.length ? 'No repository matches.' : 'The App reaches no private repository.'}</li>
          {/each}
        </ul>
        <p class="text-muted-ink text-xs">
          {#if choices.length > privates.length}{choices.length - privates.length} public, not shown: backups go only to a private one.{/if}
          Missing one? <a class="link" href={installUrl(saved.app)}>Give the App access to it on GitHub</a>.
        </p>
      {:else if saved.via_app}
        <p>Backups go to {saved.repository} through the GitHub App {saved.app}.</p>
      {:else}
        <p>The GitHub App {saved.app} is made. Install it on the private repository for the backups.</p>
      {/if}
      <div class="flex flex-wrap gap-2">
        {#if !saved.via_app && !choices.length}<Button variant="primary" href={installUrl(saved.app)}>Install on GitHub</Button>{/if}
        {#if saved.via_app && !choices.length}<Form run={() => install()} action="Change repository" />{/if}
        {#if saved.via_app && choices.length}<Button type="button" onclick={() => (choices = [])}>Cancel</Button>{/if}
        <Button type="button" onclick={() => (disconnecting = true)}>Disconnect GitHub</Button>
      </div>
    {:else}
      <p class="text-muted-ink text-xs">
        {#if https}
          GitHub makes an App for this hub only and asks which repositories it may see. Back here, you pick the one for the backups. No token to copy, and no service of Temuku in between.
        {:else}
          Needs the hub on an https address, which GitHub sends you back to. Use a token instead.
        {/if}
      </p>
      <Form run={connect} action="Connect repository" disabled={!https}>
        <!-- Only for a repository of an organization: a private App can be installed only where it belongs. -->
        {#if https && inOrganization}
          <label class="grid gap-1">
            <span>Organization</span>
            <Input bind:value={organization} autocomplete="off" autocapitalize="off" spellcheck="false" placeholder="name-of-the-organization" />
            <span class="text-muted-ink text-xs">The App then belongs to this organization, so it can reach the organization's repositories.</span>
          </label>
        {/if}
      </Form>
      {#if https && !inOrganization}
        <div><button type="button" class="link text-xs" onclick={() => (inOrganization = true)}>The repository is in an organization?</button></div>
      {/if}
    {/if}
    {#if appUrl}
      <p class="text-muted-ink text-xs">Disconnected. Delete the App on GitHub too: <a class="link" href={appUrl} target="_blank" rel="noreferrer">its settings on GitHub</a>.</p>
    {/if}
  </div>

  {#if !saved.via_app && !choices.length}
    {#if withToken || saved.set}
      <div class="border-t pt-4">
        <Form run={save} action={saved.set ? 'Save and check' : 'Connect'} done="Checked and saved." disabled={!repository.trim() || !token.trim()}>
          <label class="grid gap-1">
            <span>Repository</span>
            <Input bind:value={repository} autocomplete="off" autocapitalize="off" spellcheck="false" placeholder="owner/name" />
          </label>
          <label class="grid gap-1">
            <span>Fine-grained token</span>
            <!-- Browsers ignore "off" here and fill in a saved login; "new-password" stops that. -->
            <Input type="password" bind:value={token} autocomplete="new-password" placeholder={saved.set ? 'Saved. Paste a new one to change it.' : 'github_pat_...'} />
            <span class="text-muted-ink text-xs">
              Make it on GitHub for this repository only, with the permission Contents: read and write. The hub checks it before it saves, and refuses a public repository.
            </span>
          </label>
        </Form>
      </div>
    {:else}
      <div><Button type="button" onclick={() => (withToken = true)}>Use a token instead</Button></div>
    {/if}
  {/if}

  {#if saved.set}
    {#if saved.hub && !saved.hub.ok}
      <p role="alert" class="alert break-words">
        The backup of the hub itself failed. {saved.hub.message}
        {saved.hub.worked_at ? `The last good one: ${when(saved.hub.worked_at, store.now)}.` : 'None worked yet.'} The hub tries again every hour.
      </p>
    {:else}
      <p class="text-muted-ink text-xs">
        The hub backs up its own data every day too.
        {saved.hub ? `Last backup: ${when(saved.hub.at, store.now)} (${bytes(saved.hub.bytes)}).` : 'The first backup comes within a few minutes.'}
      </p>
    {/if}
  {/if}

  {#if saved.public_key}
    <div class="grid gap-2 border-t pt-4">
      <span>Public key</span>
      <CopyLine text={saved.public_key} label="Public key" />
      <p class="text-muted-ink text-xs">
        The hub keeps the private key that opens every backup. Download a copy and keep it offline: without it a lost hub means lost backups.
        {#if saved.key_downloaded_at}Last downloaded by {saved.key_downloaded_by} on {dateTime(saved.key_downloaded_at)}.{/if}
      </p>
      <div><Button type="button" onclick={() => (asking = true)}>Download private key</Button></div>
    </div>
  {/if}
{:else if !error}
  <p class="text-muted-ink" role="status">Loading.</p>
{/if}

{#if asking}
  <Modal title="Download the private key" onclose={() => (asking = false)}>
    <Form run={download} action="Download" danger>
      <p>Whoever has this file can read every backup. Keep it offline, for example on a USB stick in a safe place. The download is recorded and told on Telegram and the webhook.</p>
    </Form>
  </Modal>
{/if}

{#if disconnecting}
  <Modal title="Disconnect GitHub" onclose={() => (disconnecting = false)}>
    <Form run={disconnect} action="Disconnect" danger>
      <p>The hub uninstalls the App and forgets its key.{saved?.via_app ? ' Backups stop until you connect GitHub again or save a token.' : ''} Only you can delete the App itself, on GitHub: the hub shows you where.</p>
    </Form>
  </Modal>
{/if}
