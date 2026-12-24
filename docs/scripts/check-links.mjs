/**
 * Check the links of the built site: `node scripts/check-links.mjs [DIST]`.
 *
 * VitePress itself refuses a link to a page that does not exist. This finds
 * the rest: headings (#…) that do not exist, files of this repository that a
 * page links to on GitHub, and links to the site by its full address. Links
 * to other sites are not followed: their failures are not this change's.
 */
import { existsSync, readFileSync, readdirSync, statSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const docs = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const repo = resolve(docs, '..');
const dist = resolve(process.argv[2] ?? join(docs, '.vitepress/dist'));
const SITE = 'https://ferrixd.github.io';
const BASE = '/ferrixd/';
const ENTITIES = { amp: '&', quot: '"', '#39': "'", lt: '<', gt: '>' };
const unescape = (text) => text.replace(/&(amp|quot|#39|lt|gt);/g, (_, name) => ENTITIES[name]);

const pages = new Map(
  readdirSync(dist, { recursive: true })
    .map(String)
    .filter((file) => file.endsWith('.html'))
    .map((file) => {
      const html = readFileSync(join(dist, file), 'utf8');
      return [`/${file.slice(0, -5)}`.replace(/\/index$/, '/'), { html, ids: new Set([...html.matchAll(/\sid="([^"]+)"/g)].map((m) => unescape(m[1]))) }];
    }),
);

const broken = new Set();
let checked = 0;
for (const [page, { html }] of pages) {
  for (const [, raw] of html.matchAll(/\s(?:href|src)="([^"]+)"/g)) {
    const link = unescape(raw);
    const file = /^https:\/\/github\.com\/ferrixd\/ferrixd\/(?:blob|tree|edit)\/main\/([^#?]+)/.exec(link)?.[1];
    if (file) {
      checked += 1;
      if (!existsSync(join(repo, decodeURIComponent(file)))) broken.add(`${page}: ${link} (no such file)`);
      continue;
    }
    if (/^(?:[a-z][a-z+.-]*:|\/\/)/i.test(link) && !link.startsWith(SITE + BASE)) continue;
    const url = new URL(link, `${SITE}${BASE.slice(0, -1)}${page}`);
    // Only this version's pages; the release manifest is added by build-site.mjs.
    if (!url.pathname.startsWith(BASE) || /^\/ferrixd\/(?:releases\.json|dev\/|v\d)/.test(url.pathname)) continue;
    checked += 1;
    const path = decodeURIComponent(url.pathname.slice(BASE.length - 1));
    const target = pages.get(path) ?? pages.get(path.replace(/\.html$/, ''));
    if (!target) {
      const asset = join(dist, path);
      if (!existsSync(asset) || !statSync(asset).isFile()) broken.add(`${page}: ${link} (no such page)`);
    } else if (url.hash.length > 1 && !target.ids.has(decodeURIComponent(url.hash.slice(1)))) broken.add(`${page}: ${link} (no such heading)`);
  }
}

for (const link of broken) console.error(`✗ ${link}`);
console.log(`${pages.size} pages, ${checked} links, ${broken.size} broken`);
if (broken.size) process.exit(1);
