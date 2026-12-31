import type { DefaultTheme } from 'vitepress';

/**
 * One sidebar for the whole site, by what a reader wants to do. A page's place
 * here is independent of its URL: moving it here breaks no link. The groups
 * also name the breadcrumbs, and their order is that of "previous"/"next".
 */
export const sidebar: DefaultTheme.SidebarItem[] = [
  {
    text: 'Get started',
    collapsed: false,
    items: [
      { text: 'What is ferrixd?', link: '/guide/what-is-ferrixd' },
      { text: 'Quick Start', link: '/guide/quick-start' },
      { text: 'Installation', link: '/guide/installation' },
      { text: 'Feature Maturity', link: '/reference/maturity' },
      { text: 'Known Limitations', link: '/guide/known-limitations' },
    ],
  },
  {
    text: 'Run a server',
    collapsed: false,
    items: [
      { text: 'Configuration', link: '/guide/configuration' },
      { text: 'TLS Certificates', link: '/guide/tls' },
      { text: 'Persistence & Durability', link: '/guide/persistence' },
      { text: 'Production Deployment', link: '/guide/deployment' },
      { text: 'Updates', link: '/guide/updates' },
      { text: 'Observability', link: '/guide/observability' },
      { text: 'Monitoring (Prometheus & Grafana)', link: '/guide/monitoring' },
      { text: 'Capacity Planning', link: '/guide/capacity-planning' },
      { text: 'Federation (S2S)', link: '/guide/federation' },
      { text: 'Directory & Heartbeat Reports', link: '/guide/reporting' },
    ],
  },
  {
    text: 'Users and channels',
    collapsed: true,
    items: [
      { text: 'Accounts & SASL', link: '/guide/accounts' },
      { text: 'Channels', link: '/guide/channels' },
      { text: 'Operators & Moderation', link: '/guide/operators' },
      { text: 'Message History', link: '/guide/history' },
      { text: 'Bots in Channels', link: '/guide/channel-bots' },
      { text: 'Bot Commands', link: '/guide/bot-commands' },
      { text: 'Bot Steps', link: '/guide/bot-steps' },
      { text: 'Client Compatibility', link: '/reference/client-compatibility' },
    ],
  },
  {
    text: 'Web client and calls',
    collapsed: true,
    items: [
      { text: 'Web Client & Admin', link: '/guide/web-client' },
      { text: 'File Uploads', link: '/guide/uploads' },
      { text: 'Link Previews', link: '/guide/link-previews' },
      { text: 'Web Push', link: '/guide/web-push' },
      { text: 'Calls & E2EE', link: '/guide/calls-e2ee' },
      { text: 'Encryption & Trust Model', link: '/guide/encryption' },
      { text: 'Accessibility', link: '/guide/accessibility' },
      { text: 'Browser Compatibility', link: '/reference/browser-compatibility' },
      { text: 'Call Quality', link: '/reference/media-quality' },
    ],
  },
  {
    text: 'Plugins',
    collapsed: true,
    items: [
      { text: 'WASM Plugins', link: '/guide/plugins' },
      { text: 'Developing Plugins', link: '/guide/plugin-development' },
      { text: 'Plugin Catalog', link: '/reference/plugin-catalog' },
      { text: 'Plugin ABI', link: '/reference/plugin-abi' },
      { text: 'Plugin Compatibility', link: '/reference/plugin-compatibility' },
    ],
  },
  {
    text: 'Reference',
    collapsed: true,
    items: [
      { text: 'CLI', link: '/reference/cli' },
      { text: 'Configuration File', link: '/reference/config' },
      { text: 'Limits & Defaults', link: '/reference/limits' },
      { text: 'Metrics', link: '/reference/metrics' },
      { text: 'IRC Commands', link: '/reference/commands' },
      { text: 'Modes & ISUPPORT', link: '/reference/modes' },
      { text: 'IRCv3 Capabilities', link: '/reference/capabilities' },
      { text: 'CHATHISTORY', link: '/reference/chathistory' },
      { text: 'IRC Conformance', link: '/reference/conformance' },
      { text: 'S2S Protocol', link: '/reference/s2s-protocol' },
      { text: 'Server Compatibility', link: '/reference/server-compatibility' },
      { text: 'Reporting Protocol', link: '/reference/reporting-protocol' },
    ],
  },
  {
    text: 'Contribute',
    collapsed: true,
    items: [
      { text: 'Building & Testing', link: '/internals/development' },
      { text: 'Architecture', link: '/internals/architecture' },
      { text: 'Web Client Architecture', link: '/internals/web-client' },
      { text: 'Test Matrix', link: '/internals/test-matrix' },
      { text: 'Benchmarks', link: '/internals/benchmarks' },
      { text: 'Writing Documentation', link: '/internals/docs-style' },
      { text: 'Documentation Review (1.15)', link: '/internals/docs-audit' },
      { text: 'Web Client Review (1.14)', link: '/internals/web-client-audit' },
    ],
  },
  {
    text: 'Project and security',
    collapsed: true,
    items: [
      { text: 'Roadmap', link: '/internals/roadmap' },
      { text: 'Release & Support Policy', link: '/internals/release-policy' },
      { text: 'Releasing', link: '/internals/releasing' },
      { text: 'Security Model', link: '/internals/security' },
      { text: 'Message Encryption', link: '/internals/message-encryption' },
      { text: 'Security Reviews', link: '/internals/security-reviews' },
      { text: 'Security Assessment', link: '/internals/security-assessment' },
    ],
  },
  {
    text: 'Decision records',
    collapsed: true,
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
      { text: '0010 Message encryption', link: '/adr/0010-message-encryption' },
      { text: '0011 External identities', link: '/adr/0011-external-identities' },
      { text: 'Template', link: '/adr/template' },
    ],
  },
];

/** A regular expression that matches the pages of the named groups. */
const pagesOf = (...groups: string[]): string =>
  `^/(${sidebar
    .filter((group) => groups.includes(group.text!))
    .flatMap((group) => group.items!.map((item) => item.link!.slice(1)))
    .join('|')})$`;

/** The entry points at the top, for each kind of reader. */
export const nav: DefaultTheme.NavItem[] = [
  { text: 'Get started', link: '/guide/quick-start', activeMatch: pagesOf('Get started') },
  { text: 'Run a server', link: '/guide/configuration', activeMatch: pagesOf('Run a server') },
  {
    text: 'Features',
    activeMatch: pagesOf('Users and channels', 'Web client and calls', 'Plugins'),
    items: [
      { text: 'Accounts and channels', link: '/guide/accounts' },
      { text: 'Web client, uploads, calls', link: '/guide/web-client' },
      { text: 'Plugins', link: '/guide/plugins' },
    ],
  },
  { text: 'Reference', link: '/reference/config', activeMatch: pagesOf('Reference') },
  { text: 'Contribute', link: '/internals/development', activeMatch: '^/(internals|adr)/' },
];

/**
 * Old address → page. A page that moves gets its old address here, for good.
 * The first ones are addresses a reader gets by shortening another.
 */
export const redirects: Record<string, string> = {
  'guide/index': '/guide/what-is-ferrixd',
  'reference/index': '/reference/config',
  'internals/index': '/internals/architecture',
};
