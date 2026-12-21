import type { ApiError } from './types'

export class ApiFailure extends Error {
  constructor(public code: string, message: string) {
    super(message)
  }
}

let onUnauthorized = () => {}
export const setUnauthorizedHandler = (fn: () => void) => (onUnauthorized = fn)

export async function api<T = void>(method: string, path: string, body?: unknown): Promise<T> {
  const res = await fetch(`/api${path}`, {
    method,
    // The hub refuses a change without this header, which other sites cannot send.
    headers: { 'X-Temuku': '1', ...(body === undefined ? {} : { 'Content-Type': 'application/json' }) },
    body: body === undefined ? undefined : JSON.stringify(body),
  }).catch(() => {
    throw new ApiFailure('network', 'The hub does not answer. Check that it runs, then try again.')
  })
  // 202 and 204 come without a body.
  if (res.ok) return res.text().then((text) => (text ? JSON.parse(text) : undefined) as T)
  if (res.status === 401 && path !== '/login' && path !== '/setup') onUnauthorized()
  const failure: ApiError | null = await res.json().catch(() => null)
  throw new ApiFailure(failure?.error?.code ?? 'http', failure?.error?.message ?? `The hub answered with status ${res.status}.`)
}

/** The hub does not know this address, because it is older than this page. */
export const absent = (e: unknown) => e instanceof ApiFailure && e.code === 'not_found'

export const message = (e: unknown) => (e instanceof Error ? e.message : String(e))
