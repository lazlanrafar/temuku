<script lang="ts">
  import { api } from '../../../api'
  import Form from '../../molecules/form.svelte'
  import SecretField from '../../molecules/secret-field.svelte'

  /** The Cloudflare API token that adds the DNS records of a domain with one click. */
  let { set, onsaved }: { set: boolean; onsaved: () => void } = $props()
  let token = $state('')
  let clear = $state(false)

  async function save() {
    await api('PUT', '/settings/cloudflare', { token: clear ? '' : token.trim() })
    token = ''
    clear = false
    onsaved()
  }
</script>

<Form run={save} action="Save" done="Saved." disabled={!token.trim() && !clear}>
  <SecretField
    label="Cloudflare API token"
    {set}
    placeholder="With Zone Read and DNS Edit"
    note="Optional. The DNS records dialog then adds the records of a domain in one click, DNS only. Records that already exist are never changed."
    bind:value={token}
    bind:clear
  />
</Form>
