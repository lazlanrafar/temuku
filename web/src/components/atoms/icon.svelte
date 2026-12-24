<script module lang="ts">
  const PATHS = {
    server: 'M4 5h16v5H4zM4 14h16v5H4zM8 7.5h.01M8 16.5h.01',
    settings: 'M4 7h9M17 7h3M4 17h3M11 17h9M13 5v4M11 15v4',
    cpu: 'M7 7h10v10H7zM10 3v4M14 3v4M10 17v4M14 17v4M3 10h4M3 14h4M17 10h4M17 14h4',
    ram: 'M3 8h18v8H3zM7 11v2M12 11v2M17 11v2M6 16v3M12 16v3M18 16v3',
    disk: 'M4 4h16v16H4zM12 8a4 4 0 1 0 0 8a4 4 0 1 0 0-8M12 12h.01',
    network: 'M8 20V5M4 9l4-4l4 4M16 4v15M12 15l4 4l4-4',
    alert: 'M12 4l9 16H3zM12 10v4M12 17h.01',
    chart: 'M4 4v16h16M8 14l3-4l3 2l5-6',
    list: 'M4 6h16M4 12h16M4 18h10',
    search: 'M4 10.500a6.500 6.500 0 1 0 13 0a6.500 6.500 0 1 0-13 0M15.500 15.500L20 20',
    grid: 'M4 4h6v6H4zM14 4h6v6h-6zM4 14h6v6H4zM14 14h6v6h-6z',
    process: 'M4 5h16v14H4zM8 10l3 2l-3 2M13 15h3',
    bell: 'M6 16V11a6 6 0 0 1 12 0v5l2 2H4zM10 21h4',
    lock: 'M5 11h14v9H5zM8 11V8a4 4 0 0 1 8 0v3',
    menu: 'M4 7h16M4 12h16M4 17h16',
    sidebar: 'M5 4h14a1 1 0 0 1 1 1v14a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1zM9.5 4v16',
    updown: 'M8 9.5l4-4l4 4M8 14.5l4 4l4-4',
    down: 'M7 10l5 5l5-5',
    right: 'M10 7l5 5l-5 5',
    check: 'M5 12.5l4.5 4.5L19 7.5',
    close: 'M6 6l12 12M18 6L6 18',
    sun: 'M12 8a4 4 0 1 0 0 8a4 4 0 1 0 0-8M12 3v1.5M12 19.5V21M3 12h1.5M19.5 12H21M5.6 5.6l1.1 1.1M17.3 17.3l1.1 1.1M5.6 18.4l1.1-1.1M17.3 6.7l1.1-1.1',
    moon: 'M19.5 14.5A8 8 0 0 1 9.5 4.5a8 8 0 1 0 10 10z',
    screen: 'M3 5h18v11H3zM9 20h6M12 16v4',
    project: 'M3 6h6l2 2.5h10V19H3z',
    coolify: 'M12 3l8 4.5v9L12 21l-8-4.5v-9zM4 7.5l8 4.5l8-4.5M12 12v9',
    container: 'M3 7h18v10H3zM7.5 10v4M12 10v4M16.5 10v4',
    service: 'M12 9a3 3 0 1 0 0 6a3 3 0 1 0 0-6M12 3v3M12 18v3M3 12h3M18 12h3M5.6 5.6l2.2 2.2M16.2 16.2l2.2 2.2M5.6 18.4l2.2-2.2M16.2 7.8l2.2-2.2',
    volume: 'M5 6c0-1.7 3.1-3 7-3s7 1.3 7 3v12c0 1.7-3.1 3-7 3s-7-1.3-7-3zM5 6c0 1.7 3.1 3 7 3s7-1.3 7-3M5 12c0 1.7 3.1 3 7 3s7-1.3 7-3',
    image: 'M4 9l8-5l8 5l-8 5zM4 14l8 5l8-5',
    build_cache: 'M13 3L5 13.5h6L10 21l9-11h-6.5z',
    log: 'M6 3h9l4 4v14H6zM10 11h5M10 15h5',
    logout: 'M14 4H5v16h9M10 12h10M16 8l4 4l-4 4',
    watch: 'M2.5 12S6 5.5 12 5.5S21.5 12 21.5 12S18 18.5 12 18.5S2.5 12 2.5 12zM12 9a3 3 0 1 0 0 6a3 3 0 1 0 0-6',
    copy: 'M9 9h10v10H9zM5 15V5h10',
    unwatch: 'M2.5 12S6 5.5 12 5.5S21.5 12 21.5 12S18 18.5 12 18.5S2.5 12 2.5 12zM4 20L20 4',
    mute: 'M6 16V11a6 6 0 0 1 12 0v5l2 2H4zM10 21h4M4 4l16 16',
    user: 'M12 4a4 4 0 1 0 0 8a4 4 0 1 0 0-8M4.5 20c.8-3.4 3.8-5 7.5-5s6.7 1.6 7.5 5',
    users: 'M9 5a3.5 3.5 0 1 0 0 7a3.5 3.5 0 1 0 0-7M2.5 19.5c.6-3 3.2-4.5 6.5-4.5s5.900 1.5 6.5 4.5M15.5 5.300a3.5 3.5 0 0 1 0 6.400M18 15.400c1.900.7 3.100 2.100 3.5 4.100',
    plus: 'M12 5v14M5 12h14',
    canvas: 'M4 4h6v5H4zM14 15h6v5h-6zM4 15h6v5H4zM7 9v6M10 17.5h4',
    braces: 'M9 4c-2.500 0-2.500 1.500-2.500 3.500S6.500 12 4 12c2.500 0 2.500 2.500 2.500 4.500S6.500 20 9 20M15 4c2.500 0 2.500 1.500 2.500 3.500S17.500 12 20 12c-2.500 0-2.500 2.500-2.500 4.500S17.500 20 15 20',
    more: 'M12 5.2a.8.8 0 1 0 0 1.6a.8.8 0 1 0 0-1.6M12 11.2a.8.8 0 1 0 0 1.6a.8.8 0 1 0 0-1.6M12 17.2a.8.8 0 1 0 0 1.6a.8.8 0 1 0 0-1.6',
    minus: 'M5 12h14',
    fit: 'M4 9V4h5M15 4h5v5M20 15v5h-5M9 20H4v-5',
    agent: 'M5 9h14v10H5zM12 9V5M12 4.500h.01M9 13v2M15 13v2M2.500 13v2M21.500 13v2',
    deploy: 'M12 15V4M8 8l4-4l4 4M4 14v6h16v-6',
  }
  export type IconName = keyof typeof PATHS
</script>

<script lang="ts">
  let { name }: { name: IconName } = $props()
</script>

<svg class="size-4 shrink-0" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
  <path d={PATHS[name]} />
</svg>
