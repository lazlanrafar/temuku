<script lang="ts">
  import { LOGOS, logoOf } from '../../logos'
  import Icon, { type IconName } from '../atoms/icon.svelte'

  /** The logo of what a service runs: from its image name, else what the deployer read in the image, else Docker. A database it only links to shows its kind. */
  let { image = null, runtime = null, kind = null, icon }: { image?: string | null; runtime?: string | null; kind?: string | null; icon: IconName } = $props()
  const KINDS: Record<string, string> = { postgres: 'postgresql', redis: 'redis', mysql: 'mysql', mongodb: 'mongodb', docker: 'docker' }
  const named = $derived(logoOf(image))
  const logo = $derived((named === LOGOS.docker && runtime && LOGOS[runtime]) || named || (kind && KINDS[kind] ? LOGOS[KINDS[kind]] : null))
</script>

{#if logo}
  <svg viewBox="0 0 24 24" class="size-4 shrink-0" fill={logo.color ?? 'currentColor'} role="img" aria-label={logo.title}><path d={logo.d} /></svg>
{:else}
  <Icon name={icon} />
{/if}
