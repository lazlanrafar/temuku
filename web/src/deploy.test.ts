import { expect, test } from 'bun:test'
import { allowed, backupKind, burstOf, changes, DEFAULTS, dnsRecords, fromDraft, loginCommand, merge, setting, steps, toDraft, tooBig, widened, withEvent, workflow, rebase } from './deploy'
import { formatEnv, parseEnv, parseJson } from './dotenv'
import type { Deploy, DeployApp } from './types'

const env = (text: string) => Object.fromEntries(parseEnv(text).values)

test('.env: what formatEnv writes reads back the same', () => {
  const values = { A: '1', B: 'two words', C: '', D: '#fff', E: 'a=b&c#d', F: 'say "hi"\\n', G: 'line\nnext\tend', H: '${postgres.URL}', I: " lead", J: "it's", K: 'x #y', L: '`', M: 'a\\b' }
  expect(env(formatEnv(values))).toEqual(values)
  expect(formatEnv({ A: '1', H: '${postgres.URL}' })).toBe('A=1\nH=${postgres.URL}')
})

test('.env: the JSON form', () => {
  expect(Object.fromEntries(parseJson('{"A": "1", "B": "${x.Y}"}').values)).toEqual({ A: '1', B: '${x.Y}' })
  expect(parseJson('{"A": 1}').problems.length).toBe(1)
  expect(parseJson('[1]').problems.length).toBe(1)
  expect(parseJson('{').problems.length).toBe(1)
  expect(parseJson('  ').problems.length).toBe(0)
})

test('.env: plain values, comments and quotes', () => {
  expect(env('\uFEFF# note\r\nA=1\r\n\r\nexport B = two words  # why\nC=\nD=#fff\nE=a=b&c#d\n')).toEqual({ A: '1', B: 'two words', C: '', D: '#fff', E: 'a=b&c#d' })
  expect(env(`A='keep \\n $X # all'\nB="line\\nnext \\"q\\" \\$5 \\d" # note\nC=\`it's "fine"\`\nD=""`)).toEqual({ A: 'keep \\n $X # all', B: 'line\nnext "q" $5 \\d', C: `it's "fine"`, D: '' })
  expect(env("KEY='-----BEGIN-----\nab=cd\n# not a comment\n-----END-----'\nNEXT=1")).toEqual({ KEY: '-----BEGIN-----\nab=cd\n# not a comment\n-----END-----', NEXT: '1' })
  expect(env("IT=it's fine\n__proto__=x")).toEqual(Object.fromEntries([['IT', "it's fine"], ['__proto__', 'x']]))
})

test('.env: problems name the line and never its text', () => {
  const p = parseEnv('A=1\ns3cret\n1A=s3cret\nB="s3cret\nC=2\nD="x" s3cret')
  expect(p.problems.map((x) => x.line)).toEqual([2, 3, 4])
  const q = parseEnv('A="s3cret\nB=2')
  expect([q.problems.map((x) => x.line), [...q.values]]).toEqual([[1], [['B', '2']]])
  expect(JSON.stringify([p.problems, q.problems])).not.toContain('s3cret')
})

test('.env: repeated names and references', () => {
  const p = parseEnv('A=1\nA=2\nA=3\nURL=http://${HOST}/x\nPASS=a$b')
  expect([p.values.get('A'), p.repeated, p.references]).toEqual(['3', ['A'], ['URL']])
})

const deploy = (id: string, created_at: number, over: Partial<Deploy> = {}): Deploy => ({
  id, kind: 'deploy', tag: id, digest: null, status: 'succeeded', step: null, message: '', warnings: [], by: 'x', created_at, started_at: created_at, finished_at: created_at + 9, can_roll_back: true, ...over,
})
const app = (current: Deploy | null, latest: Deploy | null): DeployApp => ({ id: 'a', server_id: 's', name: 'shop', image: 'i', domains: [], status: 'running', exit_code: null, current, latest, config: null, project_id: 'p', slug: 'p-shop', managed: null, x: 0, y: 0, volumes: [], uses: [] })

test('steps only while a version is going out', () => {
  expect(steps(deploy('1', 1, { status: 'running', step: 'checking' })).map((s) => s.state)).toEqual(['done', 'done', 'now', 'next'])
  expect(steps(deploy('1', 1, { status: 'running', step: null })).every((s) => s.state === 'next')).toBe(true)
  expect(steps(deploy('1', 1, { status: 'running', kind: 'restart' }))).toEqual([])
  expect(steps(deploy('1', 1, { step: 'switching' }))).toEqual([])
})

test('an event updates the list and adds what is new', () => {
  const list = [deploy('3', 30, { status: 'running' }), deploy('2', 20)]
  expect(merge(list, app(deploy('1', 10), deploy('3', 30, { status: 'failed' }))).map((d) => d.id + d.status)).toEqual(['3failed', '2succeeded'])
  expect(merge(list, app(null, deploy('4', 40))).map((d) => d.id)).toEqual(['4', '3', '2'])
  expect(merge([], app(null, deploy('4', 40))).map((d) => d.id)).toEqual(['4'])
  const config = { ...DEFAULTS, env_keys: [], file_paths: [], pending: true, token: null, tag: null, refs: [], changes: [], address: null }
  expect(withEvent({ ...app(null, null), config }, app(null, null)).config).toBe(config)
})

test('settings survive the form, and only changes are sent', () => {
  const before = { ...DEFAULTS, port: 3000, domains: ['a.example.com'], milli_cpus: 1500, volumes: [{ name: 'data', path: '/data' }] }
  const draft = toDraft(before)
  expect(changes(before, fromDraft(draft))).toEqual({})
  expect(changes(before, fromDraft({ ...draft, domains: 'https://A.example.com/x, b.example.com\n', cpus: null, health_path: ' /health ', volumes: [...draft.volumes, { name: '', path: '' }] }))).toEqual({
    domains: ['a.example.com', 'b.example.com'], milli_cpus: null, health_path: '/health',
  })
  draft.volumes[0]!.path = '/else'
  expect(before.volumes[0]!.path).toBe('/data')
})

test('commands are one argument per line, and retries only go with on failure', () => {
  const before = { ...DEFAULTS, command: ['sh', '-c', 'exec web --port "$PORT"'], restart: { policy: 'on_failure' as const, retries: 5 } }
  const draft = toDraft(before)
  expect([draft.command, draft.restart, draft.retries]).toEqual(['sh\n-c\nexec web --port "$PORT"', 'on_failure', 5])
  expect(changes(before, fromDraft(draft))).toEqual({})
  expect(changes(before, fromDraft({ ...draft, pre_deploy: 'rake\r\n\n db:migrate \n', command: '', restart: 'never' }))).toEqual({
    pre_deploy: ['rake', ' db:migrate '], command: [], restart: { policy: 'never' },
  })
  expect(fromDraft({ ...toDraft(DEFAULTS), restart: 'on_failure' }).restart).toEqual({ policy: 'on_failure', retries: 3 })
})

test('a rate limit needs only its average', () => {
  const before = { ...DEFAULTS, rate_limit: { average: 50, burst: 80 } }
  const draft = toDraft(before)
  expect([draft.rate, draft.burst]).toEqual([50, 80])
  expect(changes(before, fromDraft(draft))).toEqual({})
  expect(changes(before, fromDraft({ ...draft, rate: null }))).toEqual({ rate_limit: null })
  expect(fromDraft({ ...toDraft(DEFAULTS), rate: 30 }).rate_limit).toEqual({ average: 30, burst: 60 })
  expect(burstOf(10_000)).toBe(20_000)
})

test('a backup names what each file is', () => {
  const of = (managed: 'postgres' | 'redis' | null, asset?: string, database = 'x') => backupKind({ database, bytes: 1, asset }, { managed })
  expect(of('postgres', 'shop.dump.age')).toBe('database')
  expect(of('postgres', 'globals.dump.age', 'globals')).toBe('database')
  expect([of('postgres', 'globals.sql.age'), of('postgres', 'globals.031500.sql.age')]).toEqual(['roles', 'roles'])
  expect([of('redis', 'dump.rdb.age'), of('redis')]).toEqual(['redis', 'redis'])
  expect([of(null, 'data.031500.tar.gz.age'), of(null)]).toEqual(['volume', 'volume'])
})

test('scheduled jobs keep their arguments, and empty rows go', () => {
  const before = { ...DEFAULTS, cron: [{ name: 'nightly', schedule: '0 3 * * *', command: ['sh', '-c', 'rake cleanup'], limit_secs: 600 }] }
  const draft = toDraft(before)
  expect(draft.cron).toEqual([{ name: 'nightly', schedule: '0 3 * * *', command: 'sh\n-c\nrake cleanup', limit_secs: 600 }])
  expect(changes(before, fromDraft(draft))).toEqual({})
  draft.cron[0]!.command = 'x'
  expect(before.cron[0]!.command).toEqual(['sh', '-c', 'rake cleanup'])
  draft.cron.push({ name: ' weekly ', schedule: ' 0  4 * *\t0 ', command: 'backup\n', limit_secs: null }, { name: '', schedule: '', command: '', limit_secs: 3600 })
  expect(fromDraft(draft).cron).toEqual([
    { name: 'nightly', schedule: '0 3 * * *', command: ['x'], limit_secs: 600 },
    { name: 'weekly', schedule: '0 4 * * 0', command: ['backup'], limit_secs: 3600 },
  ])
})

test('the image list compares whole parts', () => {
  expect(allowed('ghcr.io/acme/shop', ['ghcr.io/acme/*']) && allowed('ghcr.io/acme/shop', ['x', 'ghcr.io/acme/shop'])).toBe(true)
  for (const entry of ['ghcr.io/acme-evil/*', 'ghcr.io/acme', 'ghcr.io/*', '*', '']) expect(allowed('ghcr.io/acme/shop', [entry])).toBe(false)
  expect(allowed('ghcr.io/acme/shop', [])).toBe(false)
})

test('the workflow keeps the GitHub and shell variables', () => {
  const text = workflow('https://hub.example.com')
  for (const part of ['${{ secrets.TEMUKU_TOKEN }}', 'TEMUKU_HUB: https://hub.example.com\n', '{\\"tag\\":\\"$TAG\\"}', `'"\\(.status): \\(.message)"'`]) expect(text).toContain(part)
})

test('the size limit counts bytes', () => {
  expect([tooBig({ a: 'x'.repeat(60_000) }), tooBig({ a: 'é'.repeat(40_000) })]).toEqual([false, true])
})

test('news from outside never overwrites what is typed', () => {
  expect(rebase({ a: 'typed', b: [1], c: 1 }, { a: 'x', b: [1], c: 1 }, { a: 'y', b: [2], c: 1 })).toEqual({ a: 'typed', b: [2], c: 1 })
})

test('server commands: only plain values end up in a shell', () => {
  expect(setting('TEMUKU_IMAGES', 'ghcr.io/acme/*,r.test/a')).toBe(
    `sudo sh -c "sed -i '/^TEMUKU_IMAGES=/d' /etc/temuku/deployer.env && echo 'TEMUKU_IMAGES=ghcr.io/acme/*,r.test/a' >> /etc/temuku/deployer.env" && sudo systemctl restart temuku-deployer`,
  )
  for (const bad of ["a'; rm -rf /", 'a"b', 'a$(id)', 'a b', 'a\nb', 'a`id`']) expect(setting('TEMUKU_IMAGES', bad)).toBeNull()
  expect(loginCommand('ghcr.io')).toBe('sudo docker login ghcr.io')
  expect(loginCommand('localhost:5000')).toBe('sudo docker login localhost:5000')
  expect(loginCommand('ghcr.io; id')).toBeNull()
  // What the apps need is added, once; an entry a hostile deployer sent is dropped.
  const apps = [{ image: 'ghcr.io/acme/shop' }, { image: 'ghcr.io/other/blog' }, { image: 'ghcr.io/other/blog' }]
  expect(widened(['ghcr.io/acme/*', "x'; id"], apps)).toBe('ghcr.io/acme/*,ghcr.io/other/blog')
  expect(widened(['ghcr.io/acme/*'], apps.slice(0, 1))).toBe('ghcr.io/acme/*')
})

test('DNS records: the name is relative to the zone, an IPv6 address gets AAAA', () => {
  const both = ['203.0.113.7', '2001:db8::1']
  expect(dnsRecords('shop.example.com', both)).toEqual([{ type: 'A', name: 'shop', value: '203.0.113.7' }, { type: 'AAAA', name: 'shop', value: '2001:db8::1' }])
  expect(dnsRecords('example.com', both.slice(0, 1))).toEqual([{ type: 'A', name: '@', value: '203.0.113.7' }])
  expect(dnsRecords('*.kado.example.com', both.slice(0, 1))[0]?.name).toBe('*.kado')
  expect(dnsRecords('shop.example.com', [])).toEqual([])
})
