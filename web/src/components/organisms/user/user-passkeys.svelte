<script lang="ts">
  import { api, message } from '../../../api'
  import Button from '../../atoms/button.svelte'
  import Icon from '../../atoms/icon.svelte'
  import Input from '../../atoms/input.svelte'
  import Form from '../../molecules/form.svelte'
  import { ago } from '../../../format'
  import { addPasskey, passkeysWork } from '../../../passkey'
  import { store } from '../../../store.svelte'

  type Passkey = { id: string; name: string; credential: string; created_at: number; used_at: number | null }
  let keys = $state.raw<Passkey[] | null>(null)
  let name = $state('')
  let error = $state('')
  const load = () => api<Passkey[]>('GET', '/passkeys').then((k) => (keys = k), (e) => (error = message(e)))
  $effect(() => void load())

  async function add() {
    const user = store.me?.user
    if (!user) return
    await addPasskey(name.trim(), user, keys?.map((k) => k.credential) ?? [])
    name = ''
    await load()
  }

  async function remove(k: Passkey) {
    error = ''
    await api('DELETE', `/passkeys/${k.id}`).then(load, (e) => (error = message(e)))
  }
</script>

<div class="grid gap-4">
  {#if error}<p role="alert" class="alert">{error}</p>{/if}
  {#if keys?.length}
    <ul class="grid gap-1">
      {#each keys as k (k.id)}
        <li class="hover:bg-tile flex flex-wrap items-center gap-x-3 gap-y-2 rounded-md py-1.5 pl-3">
          <span class="text-muted-ink"><Icon name="lock" /></span>
          <span class="min-w-0 flex-1 basis-40">
            <span class="block font-medium break-all">{k.name}</span>
            <span class="text-muted-ink block text-xs">Added {ago(k.created_at, store.now)}, {k.used_at ? `last used ${ago(k.used_at, store.now)}` : 'never used'}</span>
          </span>
          <div class="pr-1.5"><Button variant="danger" aria-label="Remove {k.name}" onclick={() => remove(k)}>Remove</Button></div>
        </li>
      {/each}
    </ul>
  {:else if keys}
    <p class="text-muted-ink">No passkeys yet. Login needs the password.</p>
  {/if}
  {#if passkeysWork}
    <Form run={add} action="Add a passkey" done="Added.">
      <label class="grid gap-1">
        <span>Name</span>
        <Input bind:value={name} required maxlength={64} placeholder="MacBook, iPhone, YubiKey" autocomplete="off" />
      </label>
    </Form>
  {:else}
    <p class="text-muted-ink">This browser cannot make passkeys.</p>
  {/if}
</div>
