import starlight from '@astrojs/starlight'
import { defineConfig } from 'astro/config'
import { readdirSync, readFileSync } from 'node:fs'
import { sections, slug } from './scripts/sync.ts'

// One JSON file per language in src/content/i18n: adding a language is adding its file. English is the default.
const dir = new URL('./src/content/i18n/', import.meta.url)
const texts = Object.fromEntries(
  readdirSync(dir)
    .filter((file) => file.endsWith('.json'))
    .map((file) => [file.slice(0, -5), JSON.parse(readFileSync(new URL(file, dir), 'utf8'))]),
)
const locales = Object.fromEntries(Object.entries(texts).map(([lang, t]) => [lang === 'en' ? 'root' : lang, { label: t['site.language'], lang }]))
const label = (key) => ({
  label: texts.en[key],
  translations: Object.fromEntries(Object.entries(texts).filter(([lang, t]) => lang !== 'en' && t[key]).map(([lang, t]) => [lang, t[key]])),
})

// Each Reference page opens, with a chevron, into its sections, as on vercel.com/docs. sync.ts wrote the pages before this runs.
const pages = new URL('./src/content/docs/reference/', import.meta.url)
const referenceOrder = ['contract.md', 'deployer.md', 'projects.md', 'mcp.md', 'oauth.md']
const refFiles = readdirSync(pages).sort((a, b) => {
  const ia = referenceOrder.indexOf(a)
  const ib = referenceOrder.indexOf(b)
  return (ia === -1 ? 99 : ia) - (ib === -1 ? 99 : ib)
})
const reference = refFiles.map((file) => {
  const text = readFileSync(new URL(file, pages), 'utf8')
  const link = `/reference/${file.slice(0, -3)}/`
  return {
    label: JSON.parse(text.match(/^title: (.*)$/m)[1]),
    collapsed: true,
    items: [{ ...label('sidebar.overview'), link }, ...sections(text).map((heading) => ({ label: heading, link: `${link}#${slug(heading)}` }))],
  }
})

const site = process.env.SITE_URL || 'https://temuku.dev'

export default defineConfig({
  site,
  integrations: [
    starlight({
      title: 'Temuku',
      description: 'Lightweight self-hosted Linux server monitor and Docker container deployer (2 MB agent, 13 MB hub, MIT licensed).',
      favicon: '/favicon.svg',
      defaultLocale: 'root',
      locales,
      social: [{ icon: 'github', label: 'GitHub', href: 'https://github.com/lazlanrafar/temuku' }],
      head: [
        { tag: 'meta', attrs: { property: 'og:image', content: `${site}/images/servers.jpg` } },
        { tag: 'meta', attrs: { name: 'twitter:card', content: 'summary_large_image' } },
        { tag: 'meta', attrs: { name: 'twitter:image', content: `${site}/images/servers.jpg` } },
        { tag: 'meta', attrs: { name: 'theme-color', content: '#000000' } },
      ],
      customCss: ['./src/styles/theme.css'],
      components: {
        Header: './src/components/Header.astro',
        Sidebar: './src/components/Sidebar.astro',
        PageTitle: './src/components/PageTitle.astro',
        Footer: './src/components/Footer.astro',
      },
      expressiveCode: {
        themes: ['github-dark', 'github-light'],
        // The look of a framed box in the hub: 8 px, line border, card fill, Geist Mono at 13 px.
        styleOverrides: {
          borderRadius: '8px',
          borderColor: 'var(--c-line)',
          codeBackground: 'var(--c-card)',
          codeFontFamily: "'Geist Mono', ui-monospace, monospace",
          codeFontSize: '0.8125rem',
          uiFontFamily: "'Geist', system-ui, sans-serif",
          uiFontSize: '0.8125rem',
          frames: {
            frameBoxShadowCssValue: 'none',
            editorTabBarBackground: 'var(--c-tile)',
            editorTabBarBorderBottomColor: 'var(--c-line)',
            terminalTitlebarBackground: 'var(--c-tile)',
            terminalTitlebarBorderBottomColor: 'var(--c-line)',
            terminalBackground: 'var(--c-card)',
          },
        },
      },
      sidebar: [
        {
          label: 'Getting Started',
          items: [
            { label: 'Introduction', link: '/guide/getting-started/' },
            { label: 'Install the hub', link: '/guide/install-the-hub/' },
            { label: 'Add a server', link: '/guide/add-a-server/' },
            { label: 'Deploy your first app', link: '/guide/deploy-apps/' },
            { label: 'Compare', link: '/guide/compare/' },
          ],
        },
        {
          label: 'Monitoring & Operations',
          items: [
            { label: 'Alerts & notifications', link: '/guide/alerts/' },
            { label: 'Updates & backups', link: '/guide/update-and-remove/' },
            { label: 'Password recovery', link: '/guide/forgot-the-password/' },
          ],
        },
        {
          label: 'Access & Automation',
          items: [
            { label: 'Users & permissions', link: '/guide/users/' },
            { label: 'AI agents (MCP)', link: '/guide/ai-agents/' },
            { label: 'Security model', link: '/guide/security/' },
          ],
        },
        {
          ...label('sidebar.reference'),
          items: [...reference, { label: 'Contributing', link: '/guide/develop/' }],
        },
      ],
    }),
  ],
})
