import { expect, test } from 'bun:test'
import { places, search } from './search'

const known = {
  servers: [{ id: 'a', name: 'web-1' }, { id: 'b', name: 'api box' }],
  projects: [{ id: 'p', server_id: 'a', name: 'shop', is_shared: false, services: [{ id: 's', name: 'api', icon: 'app', status: 'running' }], pending: 0, last_deploy: null }],
  agents: true,
  admin: true,
}
const hrefs = (text: string, more = {}) => search(places({ ...known, ...more }), text).map((p) => p.href)

test('finds places by every word, the best title first', () => {
  expect(hrefs('web')[0]).toBe('/servers/a')
  expect(hrefs('web storage')).toEqual(['/servers/a/storage'])
  expect(hrefs('shop logs')).toEqual(['/projects/p/logs'])
  expect(hrefs('API').slice(0, 2)).toEqual(['/servers/b', '/projects/p/services/s'])
  expect(hrefs('telegram')).toEqual(['/settings'])
  expect(hrefs('mute every')).toEqual(['/settings?section=mute'])
  expect(hrefs('shop shared')).toEqual(['/projects/p/settings?section=shared'])
  expect(hrefs('audit')).toEqual(['/settings?section=activity'])
  expect(hrefs('bucket')).toEqual(['/settings?section=backups'])
  expect(hrefs('shop isolated')).toEqual(['/projects/p/settings?section=server'])
  expect(hrefs('shop import')).toEqual(['/projects/p/settings?section=file'])
  expect(hrefs('nothing here')).toEqual([])
})

test('without text only the main places show', () => {
  expect(hrefs(' ')).toEqual(['/', '/projects', '/agents', '/alerts', '/users', '/groups', '/settings', '/account', '/servers/a', '/servers/b', '/projects/p'])
})

test('a viewer is not led to pages of admins', () => {
  expect(hrefs('settings', { admin: false })).toEqual([])
  expect(hrefs('shop', { admin: false })).toEqual(['/projects/p', '/projects/p/services/s', '/projects/p/metrics'])
  expect(hrefs('', { admin: false, agents: false, projects: null })).toEqual(['/', '/alerts', '/account', '/servers/a', '/servers/b'])
})
