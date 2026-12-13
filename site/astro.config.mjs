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
        'One native workbench for requests, models and containers. Plain TOML files in git, secrets in the OS keychain, every action open to your agents.',
      favicon: '/favicon.svg',
      head: [
        { tag: 'link', attrs: { rel: 'icon', href: '/favicon.ico', sizes: '32x32' } },
        { tag: 'link', attrs: { rel: 'apple-touch-icon', href: '/apple-touch-icon.png' } },
        { tag: 'link', attrs: { rel: 'manifest', href: '/site.webmanifest' } },
        { tag: 'meta', attrs: { name: 'theme-color', content: '#0A0B0D' } },
      ],
      social: [{ icon: 'github', label: 'GitHub', href: GITHUB }],
      editLink: { baseUrl: `${GITHUB}/edit/main/site/` },
      components: {
        SiteTitle: './src/components/SiteTitle.astro',
        SocialIcons: './src/components/SocialIcons.astro',
        ThemeProvider: './src/components/ThemeProvider.astro',
      },
      customCss: [
        '@fontsource-variable/geist',
        '@fontsource-variable/geist-mono',
        './src/styles/starlight.css',
      ],
      expressiveCode: {
        themes: ['min-dark', 'min-light'],
        styleOverrides: {
          borderRadius: '6px',
          borderColor: ({ theme }) => (theme.type === 'dark' ? '#23252b' : '#e4e5e8'),
          codeFontFamily: 'var(--dr-font-mono)',
          codeFontSize: '0.8125rem',
          uiFontFamily: 'var(--dr-font)',
          codeBackground: ({ theme }) => (theme.type === 'dark' ? '#121317' : '#f6f7f8'),
          textMarkers: {
            insBackground: 'rgb(242 183 5 / 0.08)',
            insBorderColor: 'rgb(242 183 5 / 0.6)',
            insDiffIndicatorColor: '#F2B705',
            markBackground: 'rgb(139 144 154 / 0.12)',
            markBorderColor: 'rgb(139 144 154 / 0.5)',
          },
          frames: {
            shadowColor: 'transparent',
            terminalBackground: ({ theme }) => (theme.type === 'dark' ? '#121317' : '#f6f7f8'),
            terminalTitlebarBackground: ({ theme }) => (theme.type === 'dark' ? '#121317' : '#f6f7f8'),
            terminalTitlebarBorderBottomColor: ({ theme }) => (theme.type === 'dark' ? '#23252b' : '#e4e5e8'),
            terminalTitlebarDotsOpacity: '0.25',
            editorTabBarBackground: ({ theme }) => (theme.type === 'dark' ? '#0a0b0d' : '#ffffff'),
            editorActiveTabBackground: ({ theme }) => (theme.type === 'dark' ? '#121317' : '#f6f7f8'),
            editorActiveTabIndicatorTopColor: '#F2B705',
            editorTabBarBorderBottomColor: ({ theme }) => (theme.type === 'dark' ? '#23252b' : '#e4e5e8'),
          },
        },
      },
      sidebar: [
        {
          label: 'Start here',
          items: ['introduction', 'quickstart', 'demo-api'],
        },
        {
          label: 'Guides',
          items: [
            'guides/workspaces',
            'guides/environments-and-secrets',
            'guides/work',
            'guides/cli-and-daemon',
            'guides/use-with-your-agent',
            'guides/browser-sessions',
            'guides/security',
            'guides/advanced',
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
