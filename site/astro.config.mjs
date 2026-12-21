import starlight from '@astrojs/starlight'
import { defineConfig } from 'astro/config'
import { readdirSync, readFileSync } from 'node:fs'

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

export default defineConfig({
  integrations: [
    starlight({
      title: 'Temuku',
      favicon: '/favicon.svg',
      defaultLocale: 'root',
      locales,
      social: [{ icon: 'github', label: 'GitHub', href: 'https://github.com/lazlanrafar/temuku' }],
      customCss: ['./src/styles/theme.css'],
      components: { Header: './src/components/Header.astro', Sidebar: './src/components/Sidebar.astro' },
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
          frames: { frameBoxShadowCssValue: 'none', editorTabBarBackground: 'var(--c-card)', terminalTitlebarBackground: 'var(--c-card)', terminalBackground: 'var(--c-card)' },
        },
      },
      sidebar: [
        { ...label('sidebar.guide'), items: [{ autogenerate: { directory: 'guide' } }] },
        { ...label('sidebar.reference'), items: [{ autogenerate: { directory: 'reference' } }] },
      ],
    }),
  ],
})
