import { defineConfig } from 'vitepress';

import { nav, redirects, sidebar } from './navigation.mts';
import { markdown, search, transformHead, vite, writeRedirects } from './theme/build.mts';

export default defineConfig({
  title: 'ferrixd',
  description:
    'Ferrous IRC Daemon — an IRC server in memory-safe Rust: TLS-first, extensive IRCv3 support, federation over mutual TLS.',
  lang: 'en-US',
  base: '/ferrixd/',
  lastUpdated: true,
  cleanUrls: true,
  titleTemplate: ':title · ferrixd',

  sitemap: {
    hostname: 'https://ferrixd.github.io/ferrixd/',
  },

  head: [
    ['link', { rel: 'icon', type: 'image/svg+xml', href: '/ferrixd/logo.svg' }],
    ['meta', { name: 'theme-color', content: '#b8430f' }],
    ['meta', { property: 'og:type', content: 'website' }],
    ['meta', { property: 'og:title', content: 'ferrixd — Ferrous IRC Daemon' }],
    [
      'meta',
      {
        property: 'og:description',
        content:
          'An IRC server in memory-safe Rust: TLS-first, extensive IRCv3 support, federation over mutual TLS.',
      },
    ],
  ],

  vite,
  markdown,
  transformHead,
  buildEnd: writeRedirects(redirects),

  themeConfig: {
    logo: '/logo.svg',

    nav,
    sidebar,

    socialLinks: [
      { icon: 'github', link: 'https://github.com/ferrixd/ferrixd' },
    ],

    search,

    docFooter: {
      prev: 'Previous',
      next: 'Next',
    },

    lastUpdated: {
      text: 'Last updated',
      formatOptions: { dateStyle: 'medium' },
    },

    editLink: {
      pattern: 'https://github.com/ferrixd/ferrixd/edit/main/docs/:path',
      text: 'Edit this page on GitHub',
    },

    footer: {
      message: 'Dual-licensed under MIT or Apache-2.0.',
      copyright: 'ferrixd — the Ferrous IRC Daemon',
    },

    outline: { level: [2, 3], label: 'On this page' },
  },
});
