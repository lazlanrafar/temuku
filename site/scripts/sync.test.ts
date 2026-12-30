import { expect, test } from 'bun:test'
import { link, sections, slug } from './sync'

test('links of the README and docs/ become links of the site', () => {
  const pages = new Map([['alerts', 'alerts']])
  expect(slug('Update and remove')).toBe('update-and-remove')
  expect(link('docs/images/servers.jpg', 'README.md', pages)).toBe('/images/servers.jpg')
  expect(link('docs/features/mcp.md#values-in-logs', 'README.md', pages)).toBe('/reference/mcp/#values-in-logs')
  expect(link('../architecture/deployer.md#backups', 'docs/features/projects.md', pages)).toBe('/reference/deployer/#backups')
  expect(link('#backups', 'docs/architecture/deployer.md', pages)).toBe('#backups')
  expect(link('#alerts', 'README.md', pages)).toBe('/guide/alerts/')
  expect(link('../../README.md#alerts', 'docs/features/mcp.md', pages)).toBe('/guide/alerts/')
  expect(link('docker-compose.yml', 'README.md', pages)).toBe('https://github.com/lazlanrafar/temuku/blob/main/docker-compose.yml')
  expect(link('https://example.com/x', 'README.md', pages)).toBe('https://example.com/x')
})

test('sections skips headings inside code blocks', () => {
  expect(sections('# T\n## One\n```md\n## Not\n```\n## Two_b\n')).toEqual(['One', 'Two_b'])
  expect(slug('Two_b')).toBe('two_b')
})
