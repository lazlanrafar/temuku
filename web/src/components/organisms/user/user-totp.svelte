<script lang="ts">
  import { api } from '../../../api'
  import Input from '../../atoms/input.svelte'
  import { loadMe, store } from '../../../store.svelte'
  import Form from '../../molecules/form.svelte'

  let start = $state.raw<{ secret: string; otpauth_url: string } | null>(null)
  let code = $state('')
  let password = $state('')

  async function finish(path: string, body: object) {
    await api('POST', path, body)
    start = null
    code = password = ''
    await loadMe()
  }
</script>

{#snippet codeField()}
  <label class="grid gap-1">
    <span>Code from your authenticator app</span>
    <Input bind:value={code} required inputmode="numeric" autocomplete="one-time-code" />
  </label>
{/snippet}

{#snippet passwordField()}
  <label class="grid gap-1">
    <span>Password</span>
    <Input type="password" bind:value={password} required autocomplete="current-password" />
  </label>
{/snippet}

  <div class="grid gap-4">
  {#if store.me?.totp_enabled}
    <p>On. Login asks for a code from your authenticator app.</p>
    <Form run={() => finish('/totp/disable', { password, code: code.trim() })} action="Turn off" danger>
      {@render passwordField()}
      {@render codeField()}
    </Form>
  {:else if start}
    <p>Add this secret to your authenticator app, then type the code it shows.</p>
    <p class="bg-tile border p-3 break-all select-all">{start.secret}</p>
    <p><a class="link" href={start.otpauth_url}>Open in an authenticator app on this device</a></p>
    <Form run={() => finish('/totp/enable', { password, code: code.trim() })} action="Turn on">
      {@render passwordField()}
      {@render codeField()}
    </Form>
  {:else}
    <Form run={async () => (start = await api('POST', '/totp/start'))} action="Set up two-step login">
      <p>Off. Login only needs the password.</p>
    </Form>
  {/if}
  </div>
