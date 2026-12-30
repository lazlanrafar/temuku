const UNITS = ['B', 'KB', 'MB', 'GB', 'TB']

/** 1 KB is 1024 bytes, like `free -h` and `docker stats`. */
export function bytes(n: number): string {
  let i = 0
  while (Math.round(n) >= 1024 && i < UNITS.length - 1) {
    n /= 1024
    i++
  }
  return `${i < 3 || n >= 100 ? Math.round(n) : n.toFixed(1)} ${UNITS[i]}`
}

export const rate = (n: number) => `${bytes(n)}/s`

/** A count on an axis: nothing between whole numbers. */
export const whole = (n: number) => (Number.isInteger(n) ? n.toLocaleString('en-US') : '')
/** Milliseconds, as seconds from one on. */
export const millis = (n: number) => (n < 1000 ? `${Math.round(n)} ms` : `${(n / 1000).toFixed(1)} s`)

/** Small shares keep one decimal, so a quiet app does not read as 0%. */
export function pct(n: number): string {
  if (n > 0 && n < 0.05) return '<0.1%'
  return `${n > 0 && n < 9.95 ? n.toFixed(1) : Math.round(n)}%`
}

/** Whole percents that always add up to 100. */
export function usedLeft(used: number, total = 100): { used: number; left: number } {
  const p = total > 0 ? Math.min(100, Math.max(0, Math.round((used / total) * 100))) : 0
  return { used: p, left: 100 - p }
}

export function duration(secs: number): string {
  const s = Math.max(0, Math.floor(secs))
  if (s < 60) return `${s} s`
  if (s < 3600) return `${Math.floor(s / 60)} min`
  if (s < 86400) return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`
  return `${Math.floor(s / 86400)} d ${Math.floor((s % 86400) / 3600)} h`
}

export function ago(t: number, now: number): string {
  return now - t < 60 ? 'just now' : `${duration(now - t)} ago`
}

/** A log line without the colour codes of a terminal. */
export const uncoloured = (line: string) => line.replace(/\x1b\[[0-9;?]*[A-Za-z]/g, '')

const full = new Intl.DateTimeFormat('en-GB', { day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit' })
const day = new Intl.DateTimeFormat('en-GB', { day: 'numeric', month: 'short' })
const clock = new Intl.DateTimeFormat('en-GB', { hour: '2-digit', minute: '2-digit' })
const exact = new Intl.DateTimeFormat('en-GB', { day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit', second: '2-digit' })
const dated = new Intl.DateTimeFormat('en-GB', { day: 'numeric', month: 'short', year: 'numeric' })
export const dateTime = (t: number) => full.format(t * 1000)
/** With seconds, for a log line. In milliseconds. */
export const logTime = (at: number) => exact.format(at)
/** Milliseconds as the value of a datetime-local field, which has no time zone. */
export const localInput = (at: number) => new Date(at - new Date(at).getTimezoneOffset() * 60_000).toISOString().slice(0, 16)
export const date = (t: number) => dated.format(t * 1000)
export const axisTime = (t: number, span: number) => (span > 86400 ? day : clock).format(t * 1000)

const sameDay = (a: number, b: number) => new Date(a * 1000).toDateString() === new Date(b * 1000).toDateString()

/** Only the clock for today, the date too for any other day. */
export const when = (t: number, now: number) => (sameDay(t, now) ? clock : full).format(t * 1000)

export function dayLabel(t: number, now: number): string {
  if (sameDay(t, now)) return 'Today'
  const d = new Date(now * 1000)
  d.setDate(d.getDate() - 1)
  return sameDay(t, d.getTime() / 1000) ? 'Yesterday' : day.format(t * 1000)
}
