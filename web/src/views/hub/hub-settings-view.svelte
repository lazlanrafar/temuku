<script lang="ts">
  import { api, message } from '../../api'
  import Input from '../../components/atoms/input.svelte'
  import Form from '../../components/molecules/form.svelte'
  import AlertMute from '../../components/organisms/alert/alert-mute.svelte'
  import HubActivity from '../../components/organisms/hub/hub-activity.svelte'
  import HubBackups from '../../components/organisms/hub/hub-backups.svelte'
  import HubDomains from '../../components/organisms/hub/hub-domains.svelte'
  import DomainCloudflare from '../../components/organisms/domain/domain-cloudflare.svelte'
  import SecretField from '../../components/molecules/secret-field.svelte'
  import SettingsTabs from '../../components/molecules/settings-tabs.svelte'
  import { HUB_SETTINGS } from '../../nav'
  import { loadServers } from '../../store.svelte'
  import type { Settings } from '../../types'

  let saved = $state.raw<Settings | null>(null)
  let error = $state('')
  let token = $state('')
  let clearToken = $state(false)
  let webhook = $state('')
  let clearWebhook = $state(false)
  let chatId = $state('')
  let pingUrl = $state('')
  const changed = $derived(
    !!token || clearToken || !!webhook || clearWebhook || chatId.trim() !== saved?.telegram_chat_id || pingUrl.trim() !== saved?.ping_url,
  )

  function show(s: Settings) {
    saved = s
    chatId = s.telegram_chat_id
    pingUrl = s.ping_url
    token = webhook = ''
    clearToken = clearWebhook = false
  }

  api<Settings>('GET', '/settings').then(show, (e) => (error = message(e)))

  // JSON leaves out undefined, and the hub keeps a secret that is left out.
  const secret = (value: string, clear: boolean) => (clear ? '' : value.trim() || undefined)

  async function save() {
    show(
      await api<Settings>('PUT', '/settings', {
        telegram_chat_id: chatId.trim(),
        ping_url: pingUrl.trim(),
        telegram_token: secret(token, clearToken),
        webhook_url: secret(webhook, clearWebhook),
      }),
    )
  }

  async function mute(minutes: number) {
    saved = await api<Settings>('POST', '/mute', { minutes })
    await loadServers()
  }
  const NOTES: Record<string, string> = {
    alerts: 'One message when an alert opens, one when it ends. Save, then send a test.',
    mute: 'Holds all messages back, for example during maintenance. The alert log goes on.',
    backups: 'Backups go encrypted with age to releases of a private GitHub repository.',
    activity: 'Who logged in and who changed users, servers, tokens and settings. Kept for 90 days.',
    domains: 'Each domain of every service, whether it leads to its server and has its certificate.',
  }
</script>

{#if error}<p role="alert" class="alert mb-4">{error}</p>{/if}

{#snippet messages()}
  <Form run={save} action="Save" done="Saved." disabled={!changed}>
    <SecretField label="Telegram bot token" set={saved!.telegram_token_set} placeholder="From @BotFather" bind:value={token} bind:clear={clearToken} />
    <label class="grid gap-1">
      <span>Telegram chat id</span>
      <Input bind:value={chatId} autocomplete="off" placeholder="-1001234567890" />
    </label>
    <SecretField
      label="Webhook address"
      set={saved!.webhook_set}
      placeholder="https://"
      note="Discord and Slack addresses work as they are. Any other address gets JSON."
      bind:value={webhook}
      bind:clear={clearWebhook}
    />
    <label class="grid gap-1">
      <span>Ping URL</span>
      <Input type="url" bind:value={pingUrl} autocomplete="off" placeholder="https://hc-ping.com/your-id" />
      <span class="text-muted-ink text-xs">The hub calls this URL while it runs. An outside service such as Healthchecks.io then tells you when the hub itself is down.</span>
    </label>
  </Form>
  <!-- Next to the fields, so a new setup is tried at once. -->
  <p class="text-muted-ink mt-6 text-xs">{changed ? 'Save first. A test uses the saved settings.' : 'A test sends one message with the saved settings.'}</p>
  <div class="mt-2 flex flex-wrap items-start gap-3">
    <Form run={() => api('POST', '/settings/test-telegram')} action="Test Telegram" done="Sent. Check Telegram." disabled={changed || !saved!.telegram_token_set || !saved!.telegram_chat_id} />
    <Form run={() => api('POST', '/settings/test-webhook')} action="Test webhook" done="Sent. Check the other side." disabled={changed || !saved!.webhook_set} />
  </div>
{/snippet}
{#snippet quiet()}<AlertMute until={saved!.muted_until} who="every server" run={mute} />{/snippet}
{#snippet backups()}<HubBackups />{/snippet}
{#snippet activity()}<HubActivity />{/snippet}
{#snippet domains()}
  <DomainCloudflare set={!!saved!.cloudflare_set} onsaved={() => api<Settings>('GET', '/settings').then((s) => (saved = s))} />
  <div class="mt-8"><HubDomains /></div>
{/snippet}

{#if saved}
  <SettingsTabs
    sections={HUB_SETTINGS.map(([id, title, icon]) => ({ id, title, icon, note: NOTES[id], body: { alerts: messages, mute: quiet, backups, domains, activity }[id]! }))}
  />
{:else if !error}
  <p class="text-muted-ink" role="status">Loading settings.</p>
{/if}
