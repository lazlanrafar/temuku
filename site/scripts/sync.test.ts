import { expect, test } from 'bun:test'
import { link, slug } from './sync'

test('links of the README and docs/ become links of the site', () => {
  const pages = new Map([['alerts', 'alerts']])
  expect(slug('Update and remove')).toBe('update-and-remove')
  expect(link('docs/images/servers.jpg', 'README.md', pages)).toBe('/images/servers.jpg')
  expect(link('docs/mcp.md#values-in-logs', 'README.md', pages)).toBe('/reference/mcp/#values-in-logs')
  expect(link('deployer.md#backups', 'docs/projects.md', pages)).toBe('/reference/deployer/#backups')
  expect(link('#backups', 'docs/deployer.md', pages)).toBe('#backups')
  expect(link('#alerts', 'README.md', pages)).toBe('/guide/alerts/')
  expect(link('../README.md#alerts', 'docs/mcp.md', pages)).toBe('/guide/alerts/')
  expect(link('docker-compose.yml', 'README.md', pages)).toBe('https://github.com/lazlanrafar/temuku/blob/main/docker-compose.yml')
  expect(link('https://example.com/x', 'README.md', pages)).toBe('https://example.com/x')
})
