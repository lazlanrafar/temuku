<script lang="ts">
  import { api } from '../../api'
  import Input from '../../components/atoms/input.svelte'
  import SettingsTabs from '../../components/molecules/settings-tabs.svelte'
  import { ACCOUNT_SETTINGS } from '../../nav'
  import Form from '../../components/molecules/form.svelte'
  import UserIdentityFields from '../../components/organisms/user/user-identity-fields.svelte'
  import NewPassword from '../../components/molecules/new-password.svelte'
  import UserTotp from '../../components/organisms/user/user-totp.svelte'
  import UserPasskeys from '../../components/organisms/user/user-passkeys.svelte'
  import { loadMe, store } from '../../store.svelte'

  const user = $derived(store.me?.user)
  let username = $state(store.me?.user?.username ?? '')
  let email = $state(store.me?.user?.email ?? '')
  let current = $state('')
  let password = $state('')

  async function save() {
    await api('PATCH', '/me', { username: username.trim(), email: email.trim() })
    await loadMe()
    ;[username, email] = [user?.username ?? '', user?.email ?? '']
  }

  async function change() {
    await api('POST', '/me/password', { current, password })
    current = password = ''
  }
  const NOTES: Record<string, string> = {
    profile: 'You log in with either of them.',
    password: 'A new password logs you out on every other device.',
    totp: 'A code from your phone on top of the password.',
    passkeys: 'Log in with a fingerprint, face or PIN instead of the password and the code.',
  }
</script>

{#snippet profile()}
  <Form run={save} action="Save" done="Saved." disabled={username.trim() === user?.username && email.trim() === (user?.email ?? '')}>
    <UserIdentityFields bind:username bind:email />
  </Form>
{/snippet}
{#snippet secret()}
  <Form run={change} action="Change password" done="Changed.">
    <!-- For password managers. -->
    <input hidden autocomplete="username" readonly value={user?.username} />
    <label class="grid gap-1">
      <span>Current password</span>
      <Input type="password" bind:value={current} required autocomplete="current-password" />
    </label>
    <NewPassword bind:value={password} label="New password" />
  </Form>
{/snippet}
{#snippet totp()}<UserTotp />{/snippet}
{#snippet passkeys()}<UserPasskeys />{/snippet}

<SettingsTabs sections={ACCOUNT_SETTINGS.map(([id, title, icon]) => ({ id, title, icon, note: NOTES[id], body: { profile, password: secret, totp, passkeys }[id]! }))} />
