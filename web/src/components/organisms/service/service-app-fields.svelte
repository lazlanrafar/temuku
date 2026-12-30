<script lang="ts">
  import { burstOf, type Draft } from '../../../deploy'
  import Button from '../../atoms/button.svelte'
  import Input from '../../atoms/input.svelte'
  import Textarea from '../../atoms/textarea.svelte'
  import Icon from '../../atoms/icon.svelte'
  import NativeSelect from '../../atoms/native-select.svelte'
  import Segmented from '../../atoms/segmented.svelte'
  import ListField from '../../molecules/list-field.svelte'
  import RevealField from '../../molecules/reveal-field.svelte'
  import SettingBlock from '../../molecules/setting-block.svelte'
  import DomainStatus from '../../molecules/domain-status.svelte'
  import DomainRecords from '../domain/domain-records.svelte'
  import type { DeployApp } from '../../../types'

  /** basic: what a new app needs. The rest belongs to one section of the settings each, where a field opens only when asked for. */
  /** `app`: the saved app, whose domains show what the deployer saw. */
  let { draft = $bindable(), part, app }: { draft: Draft; part: 'basic' | 'network' | 'paths' | 'deploy' | 'memory' | 'cpu' | 'volumes' | 'schedule'; app?: DeployApp } = $props()
  let records = $state('')
  let timing = $state(false)
  const RESTART = { always: 'Always', on_failure: 'On failure', never: 'Never' }
</script>

{#snippet domain(name: string)}
  <!-- Only a saved domain has been looked at. -->
  {#if app?.domains.includes(name)}<DomainStatus state={app.domain_states?.find((d) => d.domain === name)} records={() => (records = name)} />{/if}
{/snippet}
{#snippet note(text: string)}<span class="text-muted-ink text-xs">{text}</span>{/snippet}

{#if part === 'basic'}
  <SettingBlock title="Domains" note="Point each one at this server first, then the certificate comes by itself.">
    <ListField bind:value={draft.domains} icon="network" add="Domain" label="New domain" placeholder="shop.example.com" pattern="(\*\.)?([a-z0-9]([a-z0-9\-]*[a-z0-9])?\.)+[a-z0-9]([a-z0-9\-]*[a-z0-9])?" title="Lower case, like shop.example.com" />
  </SettingBlock>
  <SettingBlock title="Port" note="The port the app listens on inside the container. None for a worker that serves nothing.">
    <RevealField add="Port" filled={!!draft.port}>
      <Input type="number" class="w-32" min="1" max="65535" step="1" placeholder="3000" aria-label="Port inside the container" bind:value={draft.port} />
    </RevealField>
  </SettingBlock>
  <SettingBlock title="Health check" note="A page that answers well when the app is ready. Without one, it only has to accept connections.">
    <RevealField add="Health check path" filled={!!draft.health_path.trim()}>
      <Input bind:value={draft.health_path} pattern="/.*" title="Starts with /" maxlength={200} placeholder="/health" aria-label="Health check path" autocomplete="off" autocapitalize="off" spellcheck="false" />
    </RevealField>
  </SettingBlock>
{:else if part === 'network'}
  <SettingBlock title="Public domains" note="Point each one at this server first, then the certificate comes by itself.">
    <ListField bind:value={draft.domains} icon="network" add="Custom domain" label="New domain" placeholder="shop.example.com" detail={app && domain} />
  </SettingBlock>
  {#if app && records}<DomainRecords domain={records} server_id={app.server_id} app={app.id} onclose={() => (records = '')} />{/if}
  <SettingBlock title="Port" note="The port the app listens on inside the container. None for a worker that serves nothing.">
    <RevealField add="Port" filled={!!draft.port}>
      <Input type="number" class="w-32" min="1" max="65535" step="1" placeholder="3000" aria-label="Port inside the container" bind:value={draft.port} />
    </RevealField>
  </SettingBlock>
  <SettingBlock title="Search engines" note="Asks search engines not to list, follow or keep any page of the app, for a staging copy or an internal tool.">
    <label class="flex min-h-10 items-center gap-2.5 rounded-lg border px-3">
      <input type="checkbox" class="accent-primary size-4 shrink-0" bind:checked={draft.noindex} />
      <span>Hide from search engines</span>
    </label>
  </SettingBlock>
  <SettingBlock title="Maintenance" note="Visitors get an error page while the app keeps running. Other services still reach it.">
    <label class="flex min-h-10 items-center gap-2.5 rounded-lg border px-3">
      <input type="checkbox" role="switch" class="accent-primary size-4 shrink-0" bind:checked={draft.maintenance} />
      <span>Maintenance mode</span>
    </label>
  </SettingBlock>
  <SettingBlock title="Rate limit" note="For each visitor address. Requests above it get error 429.">
    <RevealField add="Rate limit" filled={!!draft.rate}>
      <div class="grid gap-4 sm:grid-cols-2">
        <label class="grid content-start gap-1">
          <span>Requests per second</span>
          <Input type="number" min="1" max="10000" step="1" placeholder="No limit" bind:value={draft.rate} />
        </label>
        <label class="grid content-start gap-1">
          <span>Burst</span>
          <Input type="number" min="1" max="20000" step="1" placeholder={draft.rate ? String(burstOf(draft.rate)) : ''} disabled={!draft.rate} bind:value={draft.burst} />
          {@render note('Requests that may come at once.')}
        </label>
      </div>
    </RevealField>
  </SettingBlock>
{:else if part === 'paths'}
  <SettingBlock title="Closed paths" note="With everything below it. Other services still reach them.">
    <ListField bind:value={draft.blocked_paths} icon="lock" add="Close a path" label="New closed path" placeholder="/internal" pattern="/.*" title="Starts with /" />
  </SettingBlock>
{:else if part === 'deploy'}
  <SettingBlock title="Health check" note="Visitors move to a new version only after this page answered well twice in a row. Without one, it only has to accept connections.">
    <RevealField add="Health check path" filled={!!draft.health_path.trim()}>
      <Input bind:value={draft.health_path} pattern="/.*" title="Starts with /" maxlength={200} placeholder="/health" aria-label="Health check path" autocomplete="off" autocapitalize="off" spellcheck="false" />
    </RevealField>
  </SettingBlock>
  <SettingBlock title="Timing" note="How long a new version may take to pass its health check, how long the old one finishes requests after the switch, and how long it gets to stop by itself.">
    {#if timing}
      <div class="grid gap-4 sm:grid-cols-3">
        <label class="grid content-start gap-1">
          <span>Give up after (seconds)</span>
          <Input type="number" min="1" step="1" required bind:value={draft.health_secs} />
        </label>
        <label class="grid content-start gap-1">
          <span>Finish requests (seconds)</span>
          <Input type="number" min="0" step="1" required bind:value={draft.drain_secs} />
        </label>
        <label class="grid content-start gap-1">
          <span>Time to stop (seconds)</span>
          <Input type="number" min="1" step="1" required bind:value={draft.stop_secs} />
        </label>
      </div>
    {:else}
      <div class="flex min-h-10 items-center gap-3 rounded-lg border py-1 pr-1 pl-3">
        <span class="min-w-0 flex-1">Gives up after {draft.health_secs} s, finishes requests for {draft.drain_secs} s, stops within {draft.stop_secs} s</span>
        <Button size="sm" variant="ghost" type="button" onclick={() => (timing = true)}>Change</Button>
      </div>
    {/if}
  </SettingBlock>
  <SettingBlock title="One version at a time" note="The old version stops before the new one starts, so visitors see errors for some seconds. For apps that write to their own files or must run only once. Always so with a volume.">
    <label class="flex min-h-10 items-center gap-2.5 rounded-lg border px-3">
      <input type="checkbox" class="accent-primary size-4 shrink-0" bind:checked={draft.single} disabled={draft.volumes.length > 0} />
      <span>Never run two versions at once</span>
    </label>
  </SettingBlock>
  <SettingBlock title="Pre-deploy command" note="Runs once in the new version before it starts, for example migrations. If it fails, the deploy fails and the old version keeps serving.">
    <RevealField add="Pre-deploy command" filled={!!draft.pre_deploy.trim()}>
      <Textarea rows={3} bind:value={draft.pre_deploy} placeholder={'npm\nrun\nmigrate'} aria-label="Pre-deploy command" autocapitalize="off" spellcheck="false"></Textarea>
      {@render note('One argument per line, without a shell. It has its variables, files and volumes, and as long as the health check.')}
    </RevealField>
  </SettingBlock>
  <SettingBlock title="Start command" note="In place of the command of the image.">
    <RevealField add="Start command" filled={!!draft.command.trim()}>
      <Textarea rows={2} bind:value={draft.command} placeholder={'node\nserver.js'} aria-label="Start command" autocapitalize="off" spellcheck="false"></Textarea>
      {@render note('One argument per line, without a shell, so $NAME stays as written: for a shell, write sh, -c and the command on three lines.')}
    </RevealField>
  </SettingBlock>
  <SettingBlock title="Restart" note="When the app ends by itself. After its last retry it stays stopped and shows its exit code.">
    <div class="flex flex-wrap items-center gap-3">
      <Segmented label="Restart" options={RESTART} value={draft.restart} onpick={(r) => (draft.restart = r)} />
      {#if draft.restart === 'on_failure'}
        <label class="flex items-center gap-2">
          <Input type="number" class="w-20" min="1" max="100" step="1" required bind:value={draft.retries} />
          <span>retries at most</span>
        </label>
      {/if}
    </div>
  </SettingBlock>
{:else if part === 'memory'}
  <SettingBlock title="Memory" note="An app that needs more is stopped and starts again. New apps get 512 MB.">
    <RevealField add="Memory limit" filled={!!draft.memory_mb}>
      <label class="flex items-center gap-2"><Input type="number" class="w-32" min="1" step="1" placeholder="512" aria-label="Memory limit in MB" bind:value={draft.memory_mb} /><span>MB</span></label>
    </RevealField>
    {#if !draft.memory_mb}<p class="text-warn text-xs">No limit: this app can take all the memory of the server.</p>{/if}
  </SettingBlock>
{:else if part === 'cpu'}
  <SettingBlock title="CPU" note="Cores it may use at most, for example 0.5 for half of one.">
    <RevealField add="CPU limit" filled={!!draft.cpus}>
      <label class="flex items-center gap-2"><Input type="number" class="w-32" min="0.05" step="0.05" placeholder="1" aria-label="CPU limit in cores" bind:value={draft.cpus} /><span>cores</span></label>
    </RevealField>
  </SettingBlock>
{:else if part === 'schedule'}
  <fieldset class="grid min-w-0 gap-3">
    <legend class="sr-only">Scheduled jobs</legend>
    {#each draft.cron as job, i (job)}
      <div class="grid gap-3 rounded-lg border p-3">
        <div class="grid gap-3 sm:grid-cols-[1fr_1fr_8rem_auto] sm:items-end">
          <label class="grid content-start gap-1">
            <span>Name</span>
            <Input bind:value={job.name} required pattern="[a-z0-9]([a-z0-9\-]*[a-z0-9])?" title="a-z, 0-9 and dashes inside" maxlength={40} placeholder="nightly" autocomplete="off" autocapitalize="off" spellcheck="false" />
          </label>
          <label class="grid content-start gap-1">
            <span>Schedule (UTC)</span>
            <Input bind:value={job.schedule} required maxlength={100} placeholder="0 3 * * *" autocomplete="off" autocapitalize="off" spellcheck="false" />
          </label>
          <label class="grid content-start gap-1">
            <span>Time limit (s)</span>
            <Input type="number" min="10" max="86400" step="1" required bind:value={job.limit_secs} />
          </label>
          <Button type="button" aria-label="Remove job {i + 1}" onclick={() => draft.cron.splice(i, 1)}>Remove</Button>
        </div>
        <label class="grid gap-1">
          <span>Command</span>
          <Textarea rows={2} bind:value={job.command} required placeholder={'npm\nrun\ncleanup'} autocapitalize="off" spellcheck="false"></Textarea>
        </label>
      </div>
    {/each}
    {#if draft.cron.length < 10}
      <Button type="button" class="justify-self-start" onclick={() => draft.cron.push({ name: '', schedule: '', command: '', limit_secs: 3600 })}><Icon name="plus" />Add job</Button>
    {/if}
    {@render note('Each job runs in a short-lived container of the version that serves, with its variables, files and volumes. The schedule is five cron fields in UTC: minute, hour, day of the month, month, day of the week. A run that is due while the last one still runs is skipped, and one over its time limit is ended. A failed run opens an alert. One argument per line, no shell.')}
  </fieldset>
{:else}
  <fieldset class="grid min-w-0 gap-2">
    <legend class="sr-only">Volumes</legend>
        {#each draft.volumes as volume, i (volume)}
      <div class="flex flex-wrap gap-2">
        <Input class="min-w-0 flex-1 basis-32" bind:value={volume.name} required pattern="[a-z0-9]([a-z0-9\-]*[a-z0-9])?" title="a-z, 0-9 and dashes inside" maxlength={40} aria-label="Name of volume {i + 1}" placeholder="data" autocomplete="off" autocapitalize="off" spellcheck="false" />
        <Input class="min-w-0 flex-2 basis-44" bind:value={volume.path} required pattern="/.+" title="Starts with /" maxlength={200} aria-label="Folder of volume {i + 1} in the container" placeholder="/app/data" autocomplete="off" autocapitalize="off" spellcheck="false" />
        <Button type="button" aria-label="Remove volume {i + 1}" onclick={() => draft.volumes.splice(i, 1)}>Remove</Button>
      </div>
    {/each}
    <Button type="button" class="justify-self-start" onclick={() => draft.volumes.push({ name: '', path: '' })}><Icon name="plus" />Add volume</Button>
  </fieldset>
{/if}
