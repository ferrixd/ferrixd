// The configuration of one version of the published site: that version's own
// configuration (navigation, sidebar) plus its place, the version selector
// and the banner data. Put in place by `scripts/build-site.mjs`.
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

import original from './config.original.mts';
import { markdown, search, transformHead, vite, withoutRemoteFonts } from './theme/build.mts';

const SITE = 'https://ferrixd.github.io';
const site = JSON.parse(readFileSync(fileURLToPath(new URL('./site.json', import.meta.url)), 'utf8'));
const { current, versions } = site;
const rebase = (value: string) => value.replace(/^\/ferrixd\//, current.base);
const head = withoutRemoteFonts(original.head ?? []).map(([tag, attrs, ...rest]: any) =>
  [tag, Object.fromEntries(Object.entries(attrs).map(([k, v]) => [k, k === 'href' ? rebase(String(v)) : v])), ...rest]);
// Search engines should find the current documentation only.
if (current.kind !== 'latest') head.push(['meta', { name: 'robots', content: 'noindex' }]);

export default {
  ...original,
  base: current.base,
  head,
  vite,
  markdown,
  transformHead,
  // No git history in the exported trees.
  lastUpdated: false,
  sitemap: current.kind === 'latest' ? original.sitemap : undefined,
  themeConfig: {
    ...original.themeConfig,
    search,
    nav: [
      ...(original.themeConfig?.nav ?? []),
      {
        text: current.kind === 'dev' ? 'dev' : current.version,
        items: versions.map((v: any) => ({ text: v.label, link: `${SITE}${v.base}`, target: '_self', noIcon: true })),
      },
    ],
    // Old releases are not edited.
    editLink: current.kind === 'old' ? undefined : original.themeConfig?.editLink,
    ferrix: { current, latestPages: current.kind === 'latest' ? [] : site.latestPages, latest: versions[0] },
  },
};
