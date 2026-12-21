<script lang="ts">
  import { dnsRecords } from '../../../deploy'
  import { serverHref } from '../../../nav'
  import { isAdmin, store } from '../../../store.svelte'
  import Button from '../../atoms/button.svelte'
  import CopyLine from '../../molecules/copy-line.svelte'
  import Modal from '../../molecules/modal.svelte'

  /** The records that point `domain` at its server, as a DNS provider asks for them. */
  let { domain, server_id, onclose }: { domain: string; server_id: string; onclose: () => void } = $props()
  const server = $derived(store.servers?.find((s) => s.id === server_id))
  const records = $derived(dnsRecords(domain, server?.addresses ?? []))
</script>

<Modal title="Configure DNS records" {onclose}>
  <div class="grid gap-4">
    {#if records.length}
      <p>Add these records at the DNS provider of {domain}. Most changes arrive within minutes, some take up to 72 hours. The certificate follows by itself.</p>
      <div class="overflow-x-auto">
        <table class="w-full min-w-md text-left">
          <thead class="text-muted-ink text-xs"><tr><th class="py-2 pr-3 font-medium">Type</th><th class="py-2 pr-3 font-medium">Name</th><th class="py-2 font-medium">Value</th></tr></thead>
          <tbody class="divide-y border-t">
            {#each records as record (record.value)}
              <tr>
                <td class="py-2 pr-3 font-mono">{record.type}</td>
                <td class="py-2 pr-3 font-mono">{record.name}</td>
                <td class="py-2"><CopyLine text={record.value} label="Value of the {record.type} record" /></td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
      <p class="text-muted-ink text-xs">Some providers want the full name: {domain}. With Cloudflare, keep the record DNS only until the status is Ready.</p>
    {:else}
      <p>The deployer of {server?.name ?? 'this server'} found no public address, as happens behind NAT or on an older deployer. Set the address of the server in its settings, then the records show here.</p>
      {#if isAdmin()}<div><Button href={serverHref(server_id, 'settings')}>Server settings</Button></div>{/if}
    {/if}
  </div>
</Modal>
