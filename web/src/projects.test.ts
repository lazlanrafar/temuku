import { expect, test } from 'bun:test'
import { appIcon, countChanges, findProjects, fromAddress, insert, isLocal, look, offers, readProjectFile, refsIn, splitImage, tunnel, typing, waiting, type Service } from './projects'
import type { Project, ProjectSummary } from './types'

test('finds references, but not plain or other shell ones', () => {
  expect(refsIn('postgres://${pg.PGUSER}:x@${pg-2.HOST}')).toEqual([{ service: 'pg', target: 'PGUSER' }, { service: 'pg-2', target: 'HOST' }])
  expect(refsIn('$${pg.PGUSER} ${HOME} $5 ${}')).toEqual([])
  expect(refsIn('${infra.pg.URL}${infra.shared.K} ${a.b.c.D} $${infra.pg.URL}')).toEqual([{ service: 'infra.pg', target: 'URL' }, { service: 'infra.shared', target: 'K' }])
})

test('knows which reference is being typed, and completes it', () => {
  expect(typing('a ${', 4)).toEqual({ from: 2, filter: '' })
  expect(typing('${postgres.DATA', 15)).toEqual({ from: 0, filter: 'postgres.data' })
  expect(typing('${pg.URL} b', 11)).toBeNull()
  expect(typing('$${', 3)).toBeNull()
  expect(typing('no', 2)).toBeNull()
  expect(insert('x ${po y', 6, '${pg.URL}')).toEqual({ text: 'x ${pg.URL} y', caret: 11 })
  expect(insert('${pg.U}', 6, '${pg.URL}')).toEqual({ text: '${pg.URL}', caret: 9 })
  expect(insert('http://', 7, '${api.HOST}').text).toBe('http://${api.HOST}')
})

test('one Postgres address fills six variables', () => {
  expect(fromAddress('postgres', ' postgresql://shop:p%40ss@db.example.com:6543/main?sslmode=require ')).toEqual({
    DATABASE_URL: 'postgresql://shop:p%40ss@db.example.com:6543/main?sslmode=require', PGHOST: 'db.example.com', PGPORT: '6543', PGUSER: 'shop', PGPASSWORD: 'p@ss', PGDATABASE: 'main',
  })
  expect(fromAddress('postgres', 'postgres://u:a@b/c:d@host')).toMatchObject({ PGHOST: 'host', PGPORT: '5432', PGUSER: 'u', PGPASSWORD: 'a@b/c:d', PGDATABASE: 'u' })
  expect(fromAddress('postgres', 'postgres://u:50%@[::1]:5432/x')).toMatchObject({ PGHOST: '::1', PGPASSWORD: '50%' })
  expect(fromAddress('postgres', 'postgres://host')).toMatchObject({ PGHOST: 'host', PGUSER: 'postgres', PGPASSWORD: '' })
  for (const bad of ['', 'host:5432', 'mysql://a@b', 'postgres://', 'postgres://a b@c']) expect(fromAddress('postgres', bad)).toBeNull()
  expect(fromAddress('redis', 'redis://:x@redis:6379')).toEqual({ REDIS_URL: 'redis://:x@redis:6379' })
  expect(fromAddress('other', 'redis://x')).toBeNull()
  expect([isLocal('postgres://a:b@localhost:5432/x'), isLocal('redis://127.0.0.1'), isLocal('postgres://a@localhost-db/x')]).toEqual([true, true, false])
})

test('splits the tag from an image', () => {
  expect(splitImage('ghcr.io/acme/shop:v1')).toEqual({ image: 'ghcr.io/acme/shop', tag: 'v1' })
  expect(splitImage('localhost:5000/shop')).toEqual({ image: 'localhost:5000/shop', tag: '' })
  expect(splitImage(' nginx ')).toEqual({ image: 'nginx', tag: '' })
})

test('offers every variable of the project, the own ones last', () => {
  const p = {
    shared: { keys: ['LOG_LEVEL'], refs: [] },
    apps: [{ name: 'api', config: { env_keys: ['PORT', 'KEY'] } }, { name: 'web', config: null }],
    externals: [{ name: 'pg', icon: 'postgres', env_keys: ['DATABASE_URL'] }],
  } as unknown as Project
  expect(offers(p, 'api').map((o) => o.text)).toEqual(['${pg.DATABASE_URL}', '${shared.LOG_LEVEL}', '${web.HOST}', '${web.PORT}', '${web.DOMAIN}', '${api.PORT}', '${api.KEY}', '${api.HOST}', '${api.DOMAIN}'])
})

test('a managed database offers its fixed variables, not its env', () => {
  const p = {
    shared: null,
    apps: [{ name: 'db', managed: 'postgres', config: { env_keys: ['POSTGRES_PASSWORD'] } }, { name: 'cache', managed: 'redis', config: null }],
    externals: [],
  } as unknown as Project
  expect(offers(p, 'web').map((o) => o.text)).toEqual([
    '${db.HOST}', '${db.PORT}', '${db.USER}', '${db.PASSWORD}', '${db.DATABASE}', '${db.DATABASE_URL}',
    '${cache.HOST}', '${cache.PORT}', '${cache.PASSWORD}', '${cache.REDIS_URL}',
  ])
  expect(appIcon({ managed: 'redis' })).not.toBe(appIcon({ managed: null }))
})

test('the SSH tunnel takes only an address and a plain server name', () => {
  expect(tunnel('postgres', '172.18.0.7', 'web-1')).toBe('ssh -N -L 15432:172.18.0.7:5432 you@web-1')
  expect(tunnel('redis', '172.18.0.7', 'my server')).toBe('ssh -N -L 16379:172.18.0.7:6379 you@SERVER')
  expect(tunnel('redis', 'fd00::7', 'a.example.com')).toBe('ssh -N -L 16379:[fd00::7]:6379 you@a.example.com')
  expect(tunnel('postgres', '1.2.3.4; rm -rf /', 'x')).toBeNull()
  expect(tunnel('postgres', '', 'x')).toBeNull()
})

test('what is being deployed no longer waits', () => {
  const app = (name: string, status: string, tag: string, pending = true) => ({ name, latest: { kind: 'deploy', status, tag }, config: { tag: 'v2', pending, changes: [] } })
  const p = { apps: [app('a', 'running', 'v2'), app('b', 'failed', 'v2'), app('c', 'queued', 'v1'), app('d', 'succeeded', 'v2', false)] } as unknown as Project
  expect(waiting(p).map((w) => w.app.name)).toEqual(['b', 'c'])
  expect(countChanges(waiting(p))).toBe(2)
})

test('a stopped app says how it ended', () => {
  const of = (status: string, exit_code: number | null) => ({ app: { status, exit_code, latest: null } }) as unknown as Service
  expect(look(of('stopped', 1))).toEqual(['Stopped, exit code 1', 'warn'])
  expect(look(of('stopped', null))).toEqual(['Stopped', 'warn'])
  expect(look(of('running', null))).toEqual(['Online', 'ok'])
})

test('maintenance shows once it is deployed, and never hides a failure', () => {
  const of = (status: string, changes: { what: string }[] = []) => ({ app: { status, exit_code: null, latest: null, config: { maintenance: true, changes } } }) as unknown as Service
  expect(look(of('running'))).toEqual(['Maintenance', 'warn'])
  expect(look(of('running', [{ what: 'maintenance' }]))).toEqual(['Online', 'ok'])
  expect(look(of('failing'))).toEqual(['Failing', 'bad'])
})

test('takes a project file and nothing else', () => {
  const file = { temuku: 1, name: 'shop', services: [{ name: 'db', kind: 'postgres' }] }
  expect(readProjectFile(JSON.stringify(file))).toEqual({ ...file, shared: [] } as never)
  expect(readProjectFile('{"temuku":1,"name":"shop"}').services).toEqual([])
  for (const bad of ['', 'null', '[]', '{"name":"shop","services":[]}', '{"temuku":1,"name":"x","services":{}}']) expect(() => readProjectFile(bad)).toThrow('not a project file')
  expect(() => readProjectFile('{"temuku":2,"name":"shop","services":[]}')).toThrow('newer Temuku')
})

test('finds projects by their name, server and services', () => {
  const project = (name: string, server_id: string, ...services: string[]): ProjectSummary => ({ id: name, server_id, name, is_shared: false, services: services.map((s) => ({ id: s, name: s, icon: 'app', status: 'running' })), pending: 0, last_deploy: null })
  const projects = [project('Shop', 'a', 'api', 'postgres'), project('Blog', 'b', 'web')]
  const found = (search: string) => findProjects(projects, [{ id: 'a', name: 'main' }, { id: 'b', name: 'backup' }], search).map((p) => p.name)
  expect(found('')).toEqual(['Shop', 'Blog'])
  expect(found(' shOP ')).toEqual(['Shop'])
  expect(found('web')).toEqual(['Blog'])
  expect(found('main postgres')).toEqual(['Shop'])
  expect(found('backup postgres')).toEqual([])
})
