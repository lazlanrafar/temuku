<script lang="ts">
  import { untrack } from 'svelte'
  import { api } from '../../../api'
  import Button from '../../atoms/button.svelte'
  import Input from '../../atoms/input.svelte'
  import { go } from '../../../router.svelte'
  import { dropServer, muteServer, putServer } from '../../../store.svelte'
  import type { Enrolled, ServerSummary } from '../../../types'
  import Command from '../../molecules/command.svelte'
  import Form from '../../molecules/form.svelte'
  import Modal from '../../molecules/modal.svelte'
  import AlertMute from '../alert/alert-mute.svelte'
  import SettingsTabs from '../../molecules/settings-tabs.svelte'
  import { SERVER_SETTINGS } from '../../../nav'

  let { server }: { server: ServerSummary } = $props()

  const path = $derived(`/servers/${encodeURIComponent(server.id)}`)
  // Copies, so a live update does not overwrite what is being typed.
  let name = $state(untrack(() => server.name))
  let address = $state(untrack(() => server.public_address ?? ''))
  // What the deployer found, shown while nothing is set.
  const found = $derived(server.public_address ? [] : (server.addresses ?? []))
  let limits = $state(untrack(() => ({ ...server.thresholds })))
  let dialog = $state<'rotate' | 'delete' | null>(null)
  let command = $state('')
  let typed = $state('')

  const save = async (body: object) => putServer(await api<ServerSummary>('PATCH', path, body))

  async function rotate() {
    const result = await api<Enrolled>('POST', `${path}/rotate`)
    putServer(result.server)
    command = result.install_command
  }

  async function remove() {
    await api('DELETE', path)
    dropServer(server.id)
    go('/')
  }

  function close() {
    dialog = null
    command = ''
    typed = ''
  }
  const NOTES: Record<string, string> = {
    alerts: 'Alert when a value stays at or over its limit.',
    mute: 'Holds the messages of this server back, for example during an update. The alert log goes on.',
    token: 'The agent on this server reports with it. A new one comes with a new install command.',
    danger: 'Removes the server and its history from Temuku. The VPS itself is not touched.',
  }
</script>

{#snippet limit(label: string, key: keyof typeof limits, min: number, max: number)}
  <label class="grid gap-1">
    <span>{label}</span>
    <Input type="number" {min} {max} step="1" required bind:value={limits[key]} />
  </label>
{/snippet}

{#snippet general()}
  <Form run={() => save({ name: name.trim() })} action="Rename" done="Saved." disabled={!name.trim() || name.trim() === server.name}>
    <label class="grid gap-1">
      <span>Name</span>
      <Input bind:value={name} required maxlength={64} autocomplete="off" />
    </label>
  </Form>
  {#if server.addresses}
    <Form run={() => save({ public_address: address.trim() })} action="Save address" done="Saved." disabled={address.trim() === (server.public_address ?? '')}>
      <label class="grid gap-1">
        <span>Public address</span>
        <Input bind:value={address} maxlength={45} placeholder={found[0] ?? '203.0.113.7'} autocomplete="off" autocapitalize="off" spellcheck="false" />
        <span class="text-muted-ink text-xs">
          {found.length ? `Found by the deployer: ${found.join(', ')}. ` : ''}DNS records of domains point here. Set it only when the server is behind NAT; leave it empty to use what the deployer finds.
        </span>
      </label>
    </Form>
  {/if}
{/snippet}
{#snippet alerts()}
  <Form run={() => save({ thresholds: limits })} action="Save limits" done="Saved.">
    <fieldset class="grid grid-cols-2 items-end gap-3">
      <legend class="sr-only">Limits</legend>
      {@render limit('CPU %', 'cpu', 1, 100)}
      {@render limit('RAM %', 'mem', 1, 100)}
      {@render limit('SSD %', 'disk', 1, 100)}
      {@render limit('Offline after (seconds)', 'offline_secs', 30, 86400)}
    </fieldset>
  </Form>
{/snippet}
{#snippet mute()}
  <div>
    <AlertMute until={server.muted_until} who={server.name} run={(minutes) => muteServer(server.id, minutes)} />
    {#if server.muted_until}<p class="text-muted-ink mt-3 text-xs">A mute for every server ends only in the <a class="link" href="/settings">hub settings</a>.</p>{/if}
  </div>
{/snippet}
{#snippet token()}<div><Button onclick={() => (dialog = 'rotate')}>Rotate token</Button></div>{/snippet}
{#snippet danger()}<div><Button variant="danger" onclick={() => (dialog = 'delete')}>Delete server</Button></div>{/snippet}

<SettingsTabs sections={SERVER_SETTINGS.map(([id, title, icon]) => ({ id, title, icon, note: NOTES[id], body: { general, alerts, mute, token, danger }[id]! }))} />

{#if dialog === 'rotate'}
  <Modal title="Rotate the token of {server.name}" onclose={close}>
    {#if command}
      <Command {command} />
    {:else}
      <Form run={rotate} action="Rotate token">
        <p>The old token stops working at once. The server goes offline until you run the new install command on it.</p>
      </Form>
    {/if}
  </Modal>
{:else if dialog === 'delete'}
  <Modal title="Delete {server.name}" onclose={close}>
    <Form run={remove} action="Delete server" danger disabled={typed !== server.name}>
      <p>This removes the server and its history from Temuku. The VPS itself is not touched. Uninstall the agent there by hand.</p>
      <label class="grid gap-1">
        <span>Type <strong class="break-all">{server.name}</strong> to confirm</span>
        <Input bind:value={typed} autocomplete="off" autocapitalize="off" spellcheck="false" />
      </label>
    </Form>
  </Modal>
{/if}
