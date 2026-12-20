<script lang="ts">
  import { api } from '../../api'
  import Input from '../../components/atoms/input.svelte'
  import Form from '../../components/molecules/form.svelte'
  import AuthLayout from '../../components/layouts/auth-layout.svelte'
  import UserIdentityFields from '../../components/organisms/user/user-identity-fields.svelte'
  import NewPassword from '../../components/molecules/new-password.svelte'
  import { loadMe } from '../../store.svelte'

  let code = $state('')
  let username = $state('')
  let email = $state('')
  let password = $state('')

  async function setup() {
    await api('POST', '/setup', { code: code.trim(), username: username.trim(), email: email.trim(), password })
    await loadMe()
  }
</script>

<AuthLayout title="Set up Temuku" note="This hub has no user yet. The first account is the admin.">
  <Form run={setup} action="Create admin account">
    <div class="grid gap-1">
      <label class="grid gap-1">
        <span>Setup code</span>
        <Input variant="code" bind:value={code} required autocomplete="off" autocapitalize="characters" spellcheck="false" aria-describedby="setup-code-note" />
      </label>
      <span id="setup-code-note" class="text-muted-ink text-xs">The hub prints it in its log at the start (journalctl -u temuku-hub, or docker logs). It is also in the file setup-code in the data folder.</span>
    </div>
    <UserIdentityFields bind:username bind:email />
    <NewPassword bind:value={password} />
  </Form>
</AuthLayout>
