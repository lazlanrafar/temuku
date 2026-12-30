<script lang="ts">
  import { api, message } from '../../../api'
  import { dateTime, when } from '../../../format'
  import { store } from '../../../store.svelte'
  import type { BucketSettings } from '../../../types'
  import Button from '../../atoms/button.svelte'
  import Dot from '../../atoms/dot.svelte'
  import Input from '../../atoms/input.svelte'
  import Form from '../../molecules/form.svelte'
  import Modal from '../../molecules/modal.svelte'

  /** A second copy of every backup in an S3 bucket, which the hub can write to but never deletes from. */
  let saved = $state.raw<BucketSettings | null>(null)
  let error = $state('')
  let editing = $state(false)
  let removing = $state(false)
  let endpoint = $state('')
  let region = $state('')
  let name = $state('')
  let access = $state('')
  let secret = $state('')

  function show(b: BucketSettings) {
    saved = b
    ;[endpoint, region, name, access, secret, editing] = [b.endpoint, b.region, b.name, '', '', false]
  }
  const load = async () => show(await api<BucketSettings>('GET', '/settings/bucket'))
  load().catch((e) => (error = message(e)))

  async function save() {
    // Keys that are left out stay as they are.
    await api('PUT', '/settings/bucket', { endpoint: endpoint.trim().replace(/\/+$/, ''), region: region.trim() || 'auto', name: name.trim(), ...(access.trim() && { access_key: access.trim() }), ...(secret.trim() && { secret_key: secret.trim() }) })
    await load()
  }
  async function remove() {
    await api('DELETE', '/settings/bucket')
    removing = false
    await load()
  }
  const keyed = $derived(saved?.set ? !access.trim() === !secret.trim() : !!access.trim() && !!secret.trim())
</script>

<section class="grid gap-3 border-t pt-6" aria-label="Second copy">
  <div>
    <h3 class="font-medium">Second copy</h3>
    <p class="text-muted-ink text-xs">Every backup also goes to a bucket, such as Cloudflare R2 or Amazon S3. The hub never deletes there: lock the bucket, and let a lifecycle rule remove old copies.</p>
  </div>
  {#if error}<p role="alert" class="alert">{error}</p>{/if}
  {#if saved?.set && !editing}
    <div class="grid gap-3 rounded-lg border p-3">
      <div class="flex flex-wrap items-center gap-x-4 gap-y-1">
        <span class="min-w-0 flex-1 basis-48"><span class="block font-medium break-all">{saved.name}</span><span class="text-muted-ink block text-xs break-all">{saved.endpoint}</span></span>
        {#if saved.error}<Dot tone="warn">Last copy failed</Dot>
        {:else if saved.worked_at}<Dot tone="ok"><span>Last copy <time datetime={new Date(saved.worked_at * 1000).toISOString()} title={dateTime(saved.worked_at)}>{when(saved.worked_at, store.now)}</time></span></Dot>
        {:else}<Dot>No copy yet</Dot>{/if}
      </div>
      {#if saved.error}<p class="text-warn text-xs break-words">{saved.error} {saved.worked_at ? `The last good copy: ${when(saved.worked_at, store.now)}.` : 'No copy worked yet.'} The backups on GitHub are not affected.</p>{/if}
      <div class="flex flex-wrap gap-2"><Button type="button" onclick={() => (editing = true)}>Change</Button><Button type="button" onclick={() => (removing = true)}>Remove</Button></div>
    </div>
  {:else if saved && !editing}
    <div><Button type="button" onclick={() => (editing = true)}>Add bucket</Button></div>
  {:else if saved}
    <Form run={save} action="Save" disabled={!endpoint.trim() || !name.trim() || !keyed}>
      <label class="grid gap-1">
        <span>Endpoint</span>
        <Input type="url" bind:value={endpoint} required pattern="https://[^\/]+/*" title="https:// and a host, without a path" placeholder="https://ACCOUNT.r2.cloudflarestorage.com" autocomplete="off" spellcheck="false" />
      </label>
      <div class="grid gap-3 sm:grid-cols-[minmax(0,1fr)_10rem]">
        <label class="grid gap-1"><span>Bucket</span><Input bind:value={name} required maxlength={63} placeholder="temuku-backups" autocomplete="off" autocapitalize="off" spellcheck="false" /></label>
        <label class="grid gap-1"><span>Region</span><Input bind:value={region} maxlength={40} placeholder="auto" autocomplete="off" autocapitalize="off" spellcheck="false" /></label>
      </div>
      <label class="grid gap-1"><span>Access key ID</span><Input type="password" bind:value={access} autocomplete="new-password" placeholder={saved.set ? 'Saved. Paste a new one to change it.' : ''} /></label>
      <label class="grid gap-1">
        <span>Secret access key</span>
        <Input type="password" bind:value={secret} autocomplete="new-password" placeholder={saved.set ? 'Saved. Paste a new one to change it.' : ''} />
        <span class="text-muted-ink text-xs">Needs to read and write objects in this bucket only. A small test upload checks it.</span>
      </label>
      {#snippet extra()}<Button type="button" onclick={() => show(saved!)}>Cancel</Button>{/snippet}
    </Form>
  {:else if !error}<p class="text-muted-ink" role="status">Loading.</p>{/if}
</section>

{#if removing}
  <Modal title="Remove the second copy" onclose={() => (removing = false)}>
    <Form run={remove} action="Remove" danger>
      <p>New backups go only to GitHub, and the hub forgets the keys. The copies in {saved?.name} stay until its lifecycle rule removes them.</p>
    </Form>
  </Modal>
{/if}
