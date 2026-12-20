import { expect, test } from 'bun:test'
import { logoOf } from './logos'

test('an image name picks its logo, Docker for the rest', () => {
  const title = (image: string | null) => logoOf(image)?.title ?? null
  expect(title('docker.io/library/postgres')).toBe('PostgreSQL')
  expect(title('pgvector/pgvector')).toBe('PostgreSQL')
  expect(title('docker.io/library/redis:8-alpine')).toBe('Redis')
  expect(title('ghcr.io/acme/api-rust')).toBe('Rust')
  expect(title('oven/bun@sha256:abc')).toBe('Bun')
  expect(title('louislam/uptime-kuma')).toBe('Uptime Kuma')
  expect(title('localhost:5000/acme/todo')).toBe('Docker')
  expect(title('ghcr.io/acme/gopher')).toBe('Docker')
  expect(title(null)).toBe(null)
})
