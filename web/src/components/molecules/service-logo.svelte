<script lang="ts">
  import { LOGOS, logoOf } from '../../logos'
  import Icon, { type IconName } from '../atoms/icon.svelte'

  /** The logo of what a service runs: from its image, or from the kind of a database it only links to. Else the icon. */
  let { image = null, kind = null, icon }: { image?: string | null; kind?: string | null; icon: IconName } = $props()
  const KINDS: Record<string, string> = { postgres: 'postgresql', redis: 'redis', mysql: 'mysql', mongodb: 'mongodb' }
  const logo = $derived(logoOf(image) ?? (kind && KINDS[kind] ? LOGOS[KINDS[kind]] : null))
</script>

{#if logo}
  <svg viewBox="0 0 24 24" class="size-4 shrink-0" fill={logo.color ?? 'currentColor'} role="img" aria-label={logo.title}><path d={logo.d} /></svg>
{:else}
  <Icon name={icon} />
{/if}
