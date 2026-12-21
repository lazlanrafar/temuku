// README.md and docs/ stay the only source of the docs: this turns them into pages before every dev and build.
// The README is split at its `##` headings into the Guide, each file of docs/ is one Reference page.
import { cpSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'

const repo = new URL('../../', import.meta.url)
const out = new URL('../src/content/docs/', import.meta.url)
const GITHUB = 'https://github.com/lazlanrafar/temuku/blob/main/'

/** GitHub's anchor for a heading. */
export const slug = (heading: string) =>
  heading
    .toLowerCase()
    .replace(/[^\p{L}\p{N} _-]/gu, '')
    .trim()
    .replace(/ /g, '-')

/** The `##` headings of a markdown text, outside code blocks. */
export function sections(text: string): string[] {
  let code = false
  const found: string[] = []
  for (const line of text.split('\n')) {
    if (line.startsWith('```')) code = !code
    else if (!code && line.startsWith('## ')) found.push(line.slice(3).trim())
  }
  return found
}

/** Pages of the guide, by the anchor of their README heading. */
const guide = new Map<string, string>()

/** A link of the file at `from` (a path in the repo) as a link of the site. */
export function link(target: string, from: string, pages: Map<string, string>): string {
  if (/^[a-z]+:|^\/\//.test(target)) return target
  const [path, anchor] = target.split('#') as [string, string | undefined]
  const hash = anchor ? `#${anchor}` : ''
  if (!path) return from === 'README.md' && anchor && pages.has(anchor) ? `/guide/${pages.get(anchor)}/` : hash
  const full = new URL(path, new URL(from, 'file:///')).pathname.slice(1)
  if (full.startsWith('docs/images/')) return `/images/${full.slice('docs/images/'.length)}`
  if (/^docs\/[^/]+\.md$/.test(full)) return `/reference/${full.slice(5, -3)}/${hash}`
  if (full === 'README.md') return anchor && pages.has(anchor) ? `/guide/${pages.get(anchor)}/` : '/'
  return GITHUB + full + hash
}

const links = (text: string, from: string) => text.replace(/\]\(([^)\s]+)\)/g, (_, target) => `](${link(target, from, guide)})`)
const page = (title: string, order: number, body: string) => `---\ntitle: ${JSON.stringify(title)}\nsidebar:\n  order: ${order}\n---\n\n${body.trim()}\n`

if (import.meta.main) {
  for (const part of ['guide', 'reference']) rmSync(new URL(part, out), { recursive: true, force: true }), mkdirSync(new URL(part, out), { recursive: true })
  const readme = readFileSync(new URL('README.md', repo), 'utf8')
  // The intro before the first `##` is the landing page.
  const sections = readme.split(/^## /m).slice(1).map((s) => [s.slice(0, s.indexOf('\n')).trim(), s.slice(s.indexOf('\n') + 1)] as const)
  for (const [title] of sections) guide.set(slug(title), slug(title))
  sections.forEach(([title, body], i) => writeFileSync(new URL(`guide/${slug(title)}.md`, out), page(title, i + 1, links(body, 'README.md'))))
  const docs = readdirSync(new URL('docs/', repo)).filter((f) => f.endsWith('.md')).sort()
  docs.forEach((file, i) => {
    const text = readFileSync(new URL(`docs/${file}`, repo), 'utf8')
    const [first, ...rest] = text.split('\n')
    const title = first!.replace(/^#\s+/, '').replace(/ contract$/, '')
    writeFileSync(new URL(`reference/${file}`, out), page(title, i + 1, links(rest.join('\n'), `docs/${file}`)))
  })
  cpSync(new URL('docs/images/', repo), new URL('../public/images/', import.meta.url), { recursive: true })
  console.log(`sync: ${sections.length} guide pages, ${docs.length} reference pages`)
}
