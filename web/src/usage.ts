import type { Disk, DiskItem, Group, Range } from './types'

export const RANGES: Record<Range, number> = { '1h': 3600, '24h': 86400, '7d': 7 * 86400, '30d': 30 * 86400 }

export type Sort = 'mem' | 'cpu' | 'name'
export type Row = { kind: Group['kind'] | 'project'; label: string; depth: 0 | 1 | 2; cpu: number; mem: number; group?: Group; app?: string } // app: its name in the hub's watch list
export type Section = { title: string; rows: Row[] }

const order = (sort: Sort) => (a: Row, b: Row) =>
  sort === 'name' ? a.label.localeCompare(b.label) : b[sort] - a[sort] || a.label.localeCompare(b.label)

const row = (g: Group, depth: Row['depth'], label = g.name): Row => ({ kind: g.kind, label, depth, cpu: g.cpu_pct, mem: g.mem_bytes, group: g, app: appLabel(g) })

const appLabel = (g: Group) => (g.kind === 'coolify' && g.project && g.app ? `${g.project} / ${g.app}` : g.name)

const total = (label: string, depth: Row['depth'], groups: Group[]): Row => ({
  kind: depth === 0 ? 'project' : 'coolify',
  label,
  depth,
  cpu: groups.reduce((n, g) => n + g.cpu_pct, 0),
  mem: groups.reduce((n, g) => n + g.mem_bytes, 0),
})

/** Coolify project, then app, then container. Other containers and services follow as flat lists. */
export function usageSections(groups: Group[], sort: Sort): Section[] {
  const by = order(sort)
  const coolify = groups.filter((g) => g.kind === 'coolify')
  const projects = [...Map.groupBy(coolify, (g) => g.project || 'No project')]
    .map(([name, all]) => ({ head: total(name, 0, all), all }))
    .sort((a, b) => by(a.head, b.head))
    .flatMap(({ head, all }) => {
      const apps = [...Map.groupBy(all, (g) => g.app || g.name)]
        .map(([app, parts]) =>
          parts.length === 1
            ? [row(parts[0]!, 1, app)]
            : [{ ...total(app, 1, parts), app: appLabel(parts[0]!) }, ...parts.map((g) => row(g, 2)).sort(by)],
        )
        .sort((a, b) => by(a[0]!, b[0]!))
      return [head, ...apps.flat()]
    })
  const flat = (kind: Group['kind']) => groups.filter((g) => g.kind === kind).map((g) => row(g, 0)).sort(by)
  return [
    { title: 'Coolify projects', rows: projects },
    { title: 'Other containers', rows: flat('container') },
    { title: 'Services', rows: flat('service') },
  ].filter((s) => s.rows.length)
}

/** Adds an empty point inside every hole, so a chart shows downtime as a gap and not as a line. */
export function withGaps<T extends { t: number }>(points: T[]): (T | { t: number })[] {
  const steps = points.slice(1).map((p, i) => p.t - points[i]!.t).sort((a, b) => a - b)
  const limit = (steps[steps.length >> 1] ?? 0) * 3
  return points.flatMap((p, i) => {
    const prev = points[i - 1]
    return prev && p.t - prev.t > limit ? [{ t: prev.t + limit / 3 }, p] : [p]
  })
}

/** The places of values with nothing on either side, which no line reaches. */
export const alone = (values: ArrayLike<number | null | undefined>): number[] =>
  Array.from(values).flatMap((v, i) => (v != null && values[i - 1] == null && values[i + 1] == null ? [i] : []))

/** What one point of a chart counts over: "minute", "5 minutes", "hour". The hub keeps minutes for a day and hours for longer. */
export function stepText(points: { t: number }[]): string {
  const minutes = points.length < 2 ? 1 : Math.max(1, Math.round(Math.min(...points.slice(1).map((p, i) => p.t - points[i]!.t)) / 60))
  const [n, unit] = minutes < 60 ? [minutes, 'minute'] : [Math.round(minutes / 60), 'hour']
  return n === 1 ? unit : `${n} ${unit}s`
}

/** The largest apps, containers and services, by RAM. Parts of one Coolify app count together. */
export const topApps = (groups: Group[], n: number): Row[] =>
  usageSections(groups, 'mem')
    .flatMap((s) => s.rows)
    .filter((r) => r.depth === 1 || (r.depth === 0 && r.group))
    .sort(order('mem'))
    .slice(0, n)

export const KINDS: Record<DiskItem['kind'], string> = {
  volume: 'Docker volumes',
  image: 'Docker images',
  build_cache: 'Docker build cache',
  container: 'Container layers',
  log: 'Logs',
  folder: 'Folders',
}

export type StoragePart = { kind: DiskItem['kind']; label: string; bytes: number; unused: number; items: DiskItem[] }

/** Splits the used space of the system disk by kind. `rest` is what the scan did not find. */
export function storage(disks: Disk[], items: DiskItem[]) {
  const sum = (list: DiskItem[]) => list.reduce((n, i) => n + i.bytes, 0)
  const parts = (Object.keys(KINDS) as DiskItem['kind'][]).flatMap((kind): StoragePart[] => {
    const own = items.filter((i) => i.kind === kind).sort((a, b) => b.bytes - a.bytes)
    return own.length ? [{ kind, label: KINDS[kind], bytes: sum(own), unused: sum(own.filter((i) => i.unused)), items: own }] : []
  })
  const used = (disks.find((d) => d.mount === '/') ?? disks[0])?.used ?? 0
  const found = sum(items)
  return { parts, used, found, rest: Math.max(0, used - found), whole: Math.max(used, found) }
}

/** Where a chart starts. A young server gets its own short span instead of a line squeezed into the right edge. */
export const chartStart = (from: number, to: number, first: number | undefined) =>
  first !== undefined && first - from > (to - from) / 10 ? Math.min(first, to - 600) : from

/** Averages points into `n` equal steps from `from`. A step without points is null, which a chart shows as a gap. */
export function bucket<T extends { t: number }>(points: T[], key: keyof T, from: number, step: number, n: number): (number | null)[] {
  const sums = Array.from({ length: n }, () => [0, 0] as [number, number])
  for (const p of points) {
    const cell = sums[Math.floor((p.t - from) / step)]
    if (!cell) continue
    cell[0] += p[key] as number
    cell[1]++
  }
  return sums.map(([total, count]) => (count ? total / count : null))
}

/** Moves labels apart so they keep `gap` between them and stay inside `min` to `max` when there is room. */
export function spread(ys: number[], gap: number, min: number, max: number): number[] {
  const order = ys.map((y, i) => ({ y, i })).sort((a, b) => a.y - b.y)
  order.forEach((o, k) => (o.y = Math.max(o.y, k ? order[k - 1]!.y + gap : min)))
  order.reverse().forEach((o, k) => (o.y = Math.min(o.y, k ? order[k - 1]!.y - gap : max)))
  const out = [...ys]
  for (const o of order) out[o.i] = o.y
  return out
}

/** Where a tooltip of `w` by `h` goes in a plot of `width` by `height`, `gap` beside the point (x, y): right of it, left near the right edge, above or below when neither side has room. Never on the point. */
export function tipAt(x: number, y: number, w: number, h: number, width: number, height: number, gap = 12): { left: number; top: number } {
  const clamp = (v: number, hi: number) => Math.max(0, Math.min(v, hi))
  const top = clamp(y - h / 2, height - h)
  if (x + gap + w <= width) return { left: x + gap, top }
  if (x - gap - w >= 0) return { left: x - gap - w, top }
  return { left: clamp(x - w / 2, width - w), top: y - gap - h >= 0 ? y - gap - h : y + gap }
}
