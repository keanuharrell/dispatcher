// @ts-check
import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';

export const GITHUB = 'https://github.com/keanuharrell/dispatcher';

export default defineConfig({
  site: 'https://dispatche.rs',
  // Generated pages quote JSON from doc comments; keep straight quotes.
  markdown: { smartypants: false },
  integrations: [
    starlight({
      title: 'Dispatcher',
      description:
        'Requests, models and containers, dispatched from one native app. Plain TOML files in git, secrets in the OS keychain, every action callable by an AI agent.',
      favicon: '/favicon.svg',
      head: [
        { tag: 'link', attrs: { rel: 'icon', href: '/favicon.ico', sizes: '32x32' } },
        { tag: 'link', attrs: { rel: 'apple-touch-icon', href: '/apple-touch-icon.png' } },
        { tag: 'link', attrs: { rel: 'manifest', href: '/site.webmanifest' } },
        { tag: 'meta', attrs: { name: 'theme-color', content: '#1F3A93' } },
      ],
      social: [{ icon: 'github', label: 'GitHub', href: GITHUB }],
      editLink: { baseUrl: `${GITHUB}/edit/main/site/` },
      components: {
        SiteTitle: './src/components/SiteTitle.astro',
      },
      customCss: [
        '@fontsource/overpass/400.css',
        '@fontsource/overpass/700.css',
        '@fontsource/overpass/800.css',
        '@fontsource/overpass-mono/400.css',
        '@fontsource/overpass-mono/600.css',
        './src/styles/starlight.css',
      ],
      expressiveCode: {
        themes: ['github-dark-default', 'github-light'],
        styleOverrides: {
          borderRadius: '4px',
          // Board slate in dark mode, a step off enamel white in light mode.
          codeBackground: ({ theme }) => (theme.type === 'dark' ? '#1a1d23' : '#eef0e8'),
          frames: {
            terminalBackground: ({ theme }) => (theme.type === 'dark' ? '#1a1d23' : '#eef0e8'),
            terminalTitlebarBackground: ({ theme }) => (theme.type === 'dark' ? '#2c313b' : '#e4e6de'),
            editorTabBarBackground: ({ theme }) => (theme.type === 'dark' ? '#2c313b' : '#e4e6de'),
            editorActiveTabBackground: ({ theme }) => (theme.type === 'dark' ? '#1a1d23' : '#eef0e8'),
            editorActiveTabIndicatorTopColor: '#F2B705',
          },
          codeFontFamily: 'var(--dr-font-mono)',
          uiFontFamily: 'var(--dr-font)',
        },
      },
      sidebar: [
        {
          label: 'Start here',
          items: ['introduction', 'quickstart'],
        },
        {
          label: 'Guides',
          items: [
            'guides/workspaces',
            'guides/environments-and-secrets',
            'guides/cli-and-daemon',
            'guides/contributing',
          ],
        },
        {
          label: 'Reference',
          items: [
            { label: 'Actions', items: [{ autogenerate: { directory: 'reference/actions' } }] },
            { label: 'CLI', items: [{ autogenerate: { directory: 'reference/cli' } }] },
            {
              label: 'Workspace files',
              items: [{ autogenerate: { directory: 'reference/files' } }],
            },
          ],
        },
      ],
    }),
  ],
});
