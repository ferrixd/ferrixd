import { defineConfig } from 'vitepress';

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
    ['link', { rel: 'preconnect', href: 'https://fonts.googleapis.com' }],
    [
      'link',
      { rel: 'preconnect', href: 'https://fonts.gstatic.com', crossorigin: '' },
    ],
    ['meta', { name: 'theme-color', content: '#d4581e' }],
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

  themeConfig: {
    logo: '/logo.svg',

    nav: [
      { text: 'Guide', link: '/guide/what-is-ferrixd', activeMatch: '/guide/' },
      { text: 'Reference', link: '/reference/cli', activeMatch: '/reference/' },
      {
        text: 'Internals',
        link: '/internals/architecture',
        activeMatch: '/internals/',
      },
      {
        text: 'Install',
        link: '/guide/installation',
      },
    ],

    sidebar: {
      '/guide/': [
        {
          text: 'Getting Started',
          collapsed: false,
          items: [
            { text: 'What is ferrixd?', link: '/guide/what-is-ferrixd' },
            { text: 'Quick Start', link: '/guide/quick-start' },
            { text: 'Installation', link: '/guide/installation' },
          ],
        },
        {
          text: 'Running a Server',
          collapsed: false,
          items: [
            { text: 'Configuration', link: '/guide/configuration' },
            { text: 'TLS Certificates', link: '/guide/tls' },
            { text: 'Accounts & SASL', link: '/guide/accounts' },
            { text: 'Operators & Moderation', link: '/guide/operators' },
            { text: 'Channels', link: '/guide/channels' },
            { text: 'Message History', link: '/guide/history' },
            { text: 'Persistence & Durability', link: '/guide/persistence' },
            { text: 'Web Client & Admin', link: '/guide/web-client' },
            { text: 'File Uploads', link: '/guide/uploads' },
            { text: 'Accessibility', link: '/guide/accessibility' },
            { text: 'Web Push', link: '/guide/web-push' },
            { text: 'Calls & E2EE', link: '/guide/calls-e2ee' },
            { text: 'Encryption & Trust Model', link: '/guide/encryption' },
          ],
        },
        {
          text: 'Growing the Network',
          collapsed: false,
          items: [
            { text: 'Federation (S2S)', link: '/guide/federation' },
            { text: 'WASM Plugins', link: '/guide/plugins' },
            { text: 'Developing Plugins', link: '/guide/plugin-development' },
            { text: 'Observability', link: '/guide/observability' },
            { text: 'Monitoring (Prometheus & Grafana)', link: '/guide/monitoring' },
            { text: 'Updates', link: '/guide/updates' },
            { text: 'Directory & Heartbeat Reports', link: '/guide/reporting' },
            { text: 'Capacity Planning', link: '/guide/capacity-planning' },
            { text: 'Production Deployment', link: '/guide/deployment' },
            { text: 'Known Limitations', link: '/guide/known-limitations' },
          ],
        },
      ],

      '/reference/': [
        {
          text: 'Reference',
          items: [
            { text: 'CLI', link: '/reference/cli' },
            { text: 'Configuration File', link: '/reference/config' },
            { text: 'IRC Commands', link: '/reference/commands' },
            { text: 'IRCv3 Capabilities', link: '/reference/capabilities' },
            { text: 'Feature Maturity', link: '/reference/maturity' },
            { text: 'Modes & ISUPPORT', link: '/reference/modes' },
            { text: 'CHATHISTORY', link: '/reference/chathistory' },
            { text: 'Plugin ABI', link: '/reference/plugin-abi' },
            { text: 'Plugin Compatibility', link: '/reference/plugin-compatibility' },
            { text: 'Plugin Catalog', link: '/reference/plugin-catalog' },
            { text: 'S2S Protocol', link: '/reference/s2s-protocol' },
            { text: 'Reporting Protocol', link: '/reference/reporting-protocol' },
            { text: 'Server Compatibility', link: '/reference/server-compatibility' },
            { text: 'Client Compatibility', link: '/reference/client-compatibility' },
            { text: 'Browser Compatibility', link: '/reference/browser-compatibility' },
            { text: 'Call Quality', link: '/reference/media-quality' },
            { text: 'IRC Conformance', link: '/reference/conformance' },
            { text: 'Metrics', link: '/reference/metrics' },
            { text: 'Limits & Defaults', link: '/reference/limits' },
          ],
        },
      ],

      '/internals/': [
        {
          text: 'Internals',
          items: [
            { text: 'Architecture', link: '/internals/architecture' },
            { text: 'Security Model', link: '/internals/security' },
            { text: 'Security Reviews', link: '/internals/security-reviews' },
            { text: 'Security Assessment', link: '/internals/security-assessment' },
            { text: 'Building & Testing', link: '/internals/development' },
            { text: 'Web Client Architecture', link: '/internals/web-client' },
            { text: 'Web Client Review (1.14)', link: '/internals/web-client-audit' },
            { text: 'Test Matrix', link: '/internals/test-matrix' },
            { text: 'Benchmarks', link: '/internals/benchmarks' },
            { text: 'Releasing', link: '/internals/releasing' },
            { text: 'Release & Support Policy', link: '/internals/release-policy' },
            { text: 'Roadmap', link: '/internals/roadmap' },
            { text: 'Decision Records (ADRs)', link: '/adr/' },
          ],
        },
      ],

      '/adr/': [
        {
          text: 'Architecture Decisions',
          items: [
            { text: 'About ADRs', link: '/adr/' },
            { text: '0001 Record decisions', link: '/adr/0001-record-architecture-decisions' },
            { text: '0002 SQLite persistence', link: '/adr/0002-sqlite-persistence' },
            { text: '0003 Partitioned state', link: '/adr/0003-partitioned-state' },
            { text: '0004 wasmi plugin runtime', link: '/adr/0004-wasmi-plugin-runtime' },
            { text: '0005 Federation model', link: '/adr/0005-federation-model' },
            { text: '0006 No LTS line yet', link: '/adr/0006-no-lts-line-yet' },
            { text: '0007 Update check', link: '/adr/0007-update-check' },
            { text: '0008 Reporting protocol', link: '/adr/0008-reporting-protocol' },
            { text: '0009 Plugin ABI policy', link: '/adr/0009-plugin-abi-policy' },
            { text: 'Template', link: '/adr/template' },
          ],
        },
      ],
    },

    socialLinks: [
      { icon: 'github', link: 'https://github.com/ferrixd/ferrixd' },
    ],

    search: {
      provider: 'local',
      options: {
        detailedView: true,
      },
    },

    docFooter: {
      prev: '« previous',
      next: 'next »',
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

    outline: { level: [2, 3] },
  },
});
