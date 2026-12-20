// The way a new user goes, in a real browser against a real hub and the playground server:
// first admin, a server with agent and deployer, a project with Postgres, an api and a web app joined by
// references, a deploy served over https, a new version and a rollback after which nothing waits.
//
//   scripts/playground.sh up     once, then:   cd web && bun run e2e
//
// It starts its own hub (temuku-journey-hub on 127.0.0.1:18090, image TEMUKU_IMAGE or temuku:local) and removes it
// at the end. The playground runs one agent and one deployer: this takes them over, so connect your own hub again
// afterwards. TEMUKU_BROWSER is a Chromium browser, Brave by default.
import { chromium, type Page } from 'playwright-core'
import { tmpdir } from 'node:os'

const IMAGE = process.env.TEMUKU_IMAGE || 'temuku:local'
const BROWSER = process.env.TEMUKU_BROWSER || '/Applications/Brave Browser.app/Contents/MacOS/Brave Browser'
const HUB = 'http://localhost:18090'
const NAME = 'temuku-journey-hub'
const DOMAIN = 'journey.localhost'
const SAMPLE = 'localhost:5000/acme/shop'
const root = new URL('../..', import.meta.url).pathname

const sh = (cmd: string) => {
  const r = Bun.spawnSync(['sh', '-c', cmd], { cwd: root, env: { ...process.env, TEMUKU_IMAGE: IMAGE } })
  if (r.exitCode !== 0) throw new Error(`${cmd.split(' ').slice(0, 3).join(' ')} failed: ${r.stderr.toString().slice(-300)}`)
  return r.stdout.toString().trim()
}
const until = async <T>(what: string, secs: number, get: () => Promise<T | undefined | false>) => {
  for (const end = Date.now() + secs * 1000; Date.now() < end; await Bun.sleep(1000)) {
    const v = await get().catch(() => undefined)
    if (v) return v
  }
  throw new Error(`waited ${secs} s: ${what}`)
}
const ok = (step: string) => console.log(`ok  ${step}`)
const expect = (step: string, good: unknown, seen?: unknown) => {
  if (!good) throw new Error(`${step}${seen === undefined ? '' : `: ${JSON.stringify(seen)}`}`)
  ok(step)
}
/** The page as an outside visitor gets it: over https, with the certificate checked against the root of Pebble.
 * Traefik asks for the certificate after the route arrives, so the first tries can fail. */
const visit = (want: string) => until(`https serves ${want}`, 30, async () => sh(`curl -s --max-time 10 --cacert ${ca} https://${DOMAIN}/`).includes(want))
const ca = `${tmpdir()}/temuku-journey-ca.pem`

sh('docker exec temuku-playground true') // scripts/playground.sh up must have run
// Pebble makes a new root at every start, while Traefik keeps the certificates of the one before.
sh('docker exec temuku-playground sh -c "docker exec traefik rm -f /tmp/acme.json && docker restart traefik >/dev/null"')
sh(`docker rm -fv ${NAME} >/dev/null 2>&1; docker volume rm temuku-journey-data >/dev/null 2>&1; true`)
sh(`docker run -d --name ${NAME} -p 127.0.0.1:18090:8090 -v temuku-journey-data:/data -e TEMUKU_PUBLIC_URL=${HUB} -e TEMUKU_AGENT_DIR=/agents ${IMAGE}`)
const browser = await chromium.launch({ executablePath: BROWSER, headless: true })
const p: Page = await browser.newPage({ baseURL: HUB, viewport: { width: 1424, height: 860 } })
const errors: string[] = []
p.on('pageerror', (e) => errors.push(e.message))
const api = (path: string, method = 'GET', body?: unknown) =>
  p.evaluate(
    async ([path, method, body]) => {
      const r = await fetch(path as string, { method: method as string, headers: { 'content-type': 'application/json' }, body: body ? JSON.stringify(body) : undefined })
      return r.status === 204 ? null : r.json()
    },
    [path, method, body] as const,
  )
const dialog = () => p.getByRole('dialog').locator('visible=true').last()
const panel = () => p.locator('aside').filter({ hasText: 'Service Variable' }).last()
/** A command that the page shows once, with its token. Never printed. */
const shown = (pattern: RegExp) =>
  until('a command with a token', 10, () =>
    p.evaluate((src) => [...document.querySelectorAll('textarea, input, code, pre')].map((e) => (e as HTMLTextAreaElement).value || e.textContent || '').join('\n').match(new RegExp(src))?.[1], pattern.source),
  )
let project = 0
const app = async (name: string) => (await api(`/api/projects/${project}`)).apps.find((a: { name: string }) => a.name === name)
const deployed = (name: string, kind = 'deploy', tag?: string) =>
  until(`${name} is deployed`, 120, async () => {
    const a = await app(name)
    if (a?.latest?.status === 'failed') throw new Error(`${name}: ${a.latest.message}`)
    return a?.latest?.status === 'succeeded' && a.current?.kind === kind && (!tag || a.current.tag === tag) && a
  })

try {
  await until('the hub answers', 30, () => fetch(`${HUB}/api/me`).then((r) => r.ok))
  expect('a new hub asks for the first admin', (await (await fetch(`${HUB}/api/me`)).json()).setup_required === true)
  const setupCode = sh(`docker logs ${NAME} 2>&1`).match(/Setup code for the first account: (\w+)/)?.[1]
  expect('the hub prints a setup code', setupCode)
  await p.goto('/')
  await p.getByLabel('Setup code').fill(setupCode as string)
  await p.getByLabel('Username').fill('admin')
  await p.getByLabel('Password, at least 10 characters').fill(crypto.randomUUID())
  await p.getByRole('button', { name: 'Create admin account' }).click()
  await p.getByRole('main').getByRole('button', { name: 'Add server' }).waitFor()
  ok('the admin is made and logged in')

  await p.getByRole('main').getByRole('button', { name: 'Add server' }).click()
  await dialog().getByRole('textbox').first().fill('playground')
  await dialog().getByRole('button', { name: /Add|Create|Next/ }).last().click()
  const agent = await shown(/temuku_token=(tmk_[\w-]+)/)
  await p.keyboard.press('Escape')
  const server = (await api('/api/servers')).find((s: { name: string }) => s.name === 'playground').id
  await p.goto(`/servers/${server}/deploy`)
  await p.getByRole('button', { name: 'Create install command' }).click()
  await dialog().getByRole('textbox').first().fill('localhost:5000/acme/*')
  await dialog().getByRole('button', { name: 'Create install command' }).click()
  const deployer = await shown(/(tm[a-z]_[\w-]{20,})/)
  await p.keyboard.press('Escape')
  sh(`sh scripts/playground.sh connect http://host.docker.internal:18090 ${agent} ${deployer} >/dev/null`)
  await until('the server is online', 60, async () => (await api('/api/servers')).find((s: { id: string }) => s.id === server)?.status === 'online')
  ok('the server is online with agent and deployer')

  await p.goto('/projects')
  await p.getByRole('button', { name: /New project|New/ }).first().click()
  await dialog().getByLabel(/Name/).fill('journey')
  await dialog().getByRole('button', { name: /Create|Add/ }).last().click()
  project = await until('the project', 10, async () => (await api('/api/projects')).find((x: { name: string }) => x.name === 'journey')?.id)
  await p.goto(`/projects/${project}`)
  await p.getByRole('button', { name: 'Add service' }).click()
  await dialog().getByRole('button', { name: /PostgreSQL/ }).click()
  await dialog().getByLabel('Address').fill('postgres://postgres:playground@demo-postgres:5432/postgres')
  await dialog().getByLabel(/Container/).fill('demo-postgres')
  await dialog().getByRole('button', { name: 'Connect' }).click()
  await until('postgres is watched', 60, async () => (await api(`/api/projects/${project}`)).externals?.[0]?.status === 'running')
  ok('the Postgres that runs is connected and online')

  for (const [name, domain] of [['api', ''], ['web', DOMAIN]]) {
    await p.goto(`/projects/${project}`)
    await p.getByRole('main').getByRole('button', { name: 'Add', exact: true }).click()
    await dialog().getByRole('button', { name: /Container image/ }).click()
    // The playground allows localhost:5000/acme/*: picking it opens the field for the rest of the name.
    await dialog().getByRole('radio', { name: /acme\/\*/ }).check()
    await dialog().getByLabel('Image', { exact: true }).fill(`${SAMPLE}:v1`)
    await dialog().getByLabel(/^Name/).fill(name!)
    if (domain) {
      await dialog().getByRole('button', { name: 'Domain', exact: true }).click()
      await dialog().getByLabel('New domain').fill(domain)
      await dialog().getByLabel('New domain').press('Enter')
    }
    await dialog().getByRole('button', { name: 'Port', exact: true }).click()
    await dialog().getByLabel(/^Port inside/).fill('8080')
    await dialog().getByRole('button', { name: 'Add app' }).click()
    await until(`app ${name}`, 10, () => app(name!))
  }
  const [apiApp, webApp] = [await app('api'), await app('web')]
  ok('api and web are added from an image')

  await p.goto(`/projects/${project}/services/${apiApp.id}?tab=variables`)
  await p.getByRole('button', { name: 'Add DATABASE_URL' }).click()
  expect('the tip fills in the reference', (await panel().getByRole('combobox', { name: 'value' }).inputValue()) === '${postgres.DATABASE_URL}')
  await panel().getByRole('button', { name: /^(Add|Save)$/ }).first().click()
  await p.goto(`/projects/${project}/services/${webApp.id}?tab=variables`)
  await panel().getByRole('button', { name: 'New variable' }).click()
  await panel().getByRole('textbox', { name: 'Name' }).fill('API_URL')
  await panel().getByRole('combobox', { name: 'value' }).fill('http://${api.HOST}:${api.PORT}')
  await p.keyboard.press('Escape')
  await panel().getByRole('button', { name: /^(Add|Save)$/ }).first().click()
  await until('both variables', 10, async () => (await app('api')).config.env_keys.includes('DATABASE_URL') && (await app('web')).config.env_keys.includes('API_URL'))
  ok('DATABASE_URL and API_URL are references')

  await p.goto(`/projects/${project}`)
  await p.getByRole('button', { name: /^Deploy/ }).first().click()
  await deployed('api')
  await deployed('web')
  ok('the canvas deploys both')
  sh(`docker exec temuku-playground docker run --rm --network coolify curlimages/curl -sk https://pebble:15000/roots/0 > ${ca}`)
  expect('http leads to https', sh(`curl -s -o /dev/null -w '%{http_code} %{redirect_url}' http://${DOMAIN}/`) === `301 https://${DOMAIN}/`)
  expect('https serves v1 with a certificate from the resolver', await visit('<h1>shop v1</h1>'))
  const throughApi = sh(`docker exec temuku-playground sh -c 'docker exec $(docker ps -q --filter name=temuku-journey-web | head -1) sh -c "wget -qO- \\$API_URL/"'`)
  expect('web reaches api through API_URL, and api reaches Postgres', throughApi.includes('<h1>shop v1</h1>') && throughApi.includes('Connected to Postgres'), throughApi.slice(0, 200))

  await p.goto(`/projects/${project}/services/${webApp.id}?tab=settings`)
  await p.getByLabel(/^Image/).first().fill(`${SAMPLE}:v2`)
  await p.getByRole('button', { name: /^Save/ }).first().click()
  await until('v2 waits', 10, async () => (await app('web')).config.pending)
  await p.goto(`/projects/${project}`)
  await p.getByRole('button', { name: /^Deploy/ }).first().click()
  await deployed('web', 'deploy', 'v2')
  expect('v2 serves', await visit('<h1>shop v2</h1>'))

  await p.goto(`/projects/${project}/services/${webApp.id}?tab=deployments`)
  const v1 = p.getByRole('listitem').filter({ hasText: `${SAMPLE.split('/').pop()}:v1` }).first()
  await v1.getByRole('button', { name: /menu|More|Actions/i }).first().click()
  await p.getByRole('menuitem', { name: /Roll ?back/i }).click()
  await dialog().getByRole('button', { name: /Roll ?back/i }).click()
  const back = await deployed('web', 'rollback', 'v1')
  expect('the rollback serves v1', await visit('<h1>shop v1</h1>'))
  expect('the saved settings are those of v1, nothing waits', back.config.tag === 'v1' && back.config.pending === false, back.config)
  await p.goto(`/projects/${project}`)
  await p.getByText('web', { exact: true }).first().waitFor()
  expect('the canvas offers no change', (await p.getByRole('button', { name: 'Details' }).count()) === 0)
  expect('no error in the page', errors.length === 0, errors)

  // The playground keeps nothing of this run.
  for (const a of [webApp, apiApp]) await p.evaluate(([id, name]) => fetch(`/api/deploy/apps/${id}`, { method: 'DELETE', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ name }) }), [a.id, a.name])
  await until('the apps are removed', 60, async () => !sh('docker exec temuku-playground docker ps -aq --filter name=temuku-journey-'))
  ok('the apps are removed from the playground')
  console.log('All passed.')
} catch (e) {
  const shot = `${tmpdir()}/temuku-journey-failed.png`
  await p.screenshot({ path: shot }).catch(() => {})
  console.error(`FAIL ${(e as Error).message}\nscreenshot: ${shot}`)
  process.exitCode = 1
} finally {
  await browser.close()
  sh(`docker rm -fv ${NAME} >/dev/null; docker volume rm temuku-journey-data >/dev/null; true`)
  console.log('The playground now waits for the hub of this test: connect your own with scripts/playground.sh connect.')
}
