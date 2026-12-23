/**
 * The build side of the theme, for the local configuration (config.mts) and
 * for every version of the published site (config.site.mts): components that
 * replace VitePress's, Markdown additions, fonts, search, redirects.
 */
import { existsSync, mkdirSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import type { DefaultTheme, HeadConfig, MarkdownOptions, SiteConfig, UserConfig } from 'vitepress';

const component = (name: string) => fileURLToPath(new URL(`./components/${name}.vue`, import.meta.url));

/** Corrections to files of VitePress. A `from` that a new version no longer
 * has stops the build: then look at whether the correction is still needed. */
const corrections: Record<string, [from: string | RegExp, to: string][]> = {
  // The search box says it is a button (with a form in it), and its field has
  // no name of its own.
  'VPLocalSearchBox.vue': [
    [/role="button"\s+:aria-owns="[^"]*"\s+aria-expanded="true"\s+aria-haspopup="listbox"/, 'role="dialog" aria-modal="true"'],
    [/(<span aria-hidden="true" class="vpi-search [^>]*>)/, '$1<span class="fx-visually-hidden">Search the documentation</span>'],
    ['id="localsearch-input"', 'id="localsearch-input" role="combobox" aria-haspopup="listbox" :aria-expanded="results.length > 0"'],
    ['aria-autocomplete="both"', 'aria-autocomplete="list"'],
    // A name on <kbd> is not allowed: the words beside it say it all.
    [/<kbd :aria-label="[^"]*">/g, '<kbd aria-hidden="true">'],
    // Up, Down and Enter choose a result; Tab goes on to the buttons.
    [/:href="p\.id"/, ':href="p.id" tabindex="-1"'],
  ],
  // The bar learns only in the browser that there is a sidebar, and its
  // content jumped aside on every page.
  'VPNavBar.vue': [
    ['const classes = ref<Record<string, boolean>>({})', "const classes = ref<Record<string, boolean>>({ 'has-sidebar': hasSidebar.value, 'home': frontmatter.value.layout === 'home', 'top': true })"],
  ],
};

const correctVitePress = {
  name: 'fx-correct-vitepress',
  enforce: 'pre' as const,
  transform(code: string, id: string) {
    const file = /\/theme-default\/components\/([^/]+)$/.exec(id)?.[1];
    return corrections[file ?? '']?.reduce((text, [from, to]) => {
      const changed = text.replace(from, to);
      if (changed === text) throw new Error(`${file}: ${from} not found`);
      return changed;
    }, code);
  },
};

export const vite: UserConfig['vite'] = {
  plugins: [correctVitePress],
  resolve: {
    alias: [
      // VitePress nests buttons here, names the search button unlike its
      // label, and has no <main> on the start page (WCAG 4.1.2, 2.5.3, 1.3.1).
      { find: /^.*\/VPSidebarItem\.vue$/, replacement: component('FxSidebarItem') },
      { find: /^.*\/VPNavBarSearchButton\.vue$/, replacement: component('FxSearchButton') },
      { find: /^.*\/VPHome\.vue$/, replacement: component('FxHome') },
    ],
  },
};

const escape = (text: string) => text.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/"/g, '&quot;');

export const markdown: MarkdownOptions = {
  config(md) {
    // ```toml [ferrixd.toml] outside of tabs: the name above the block.
    // Inside `::: code-group`, VitePress makes it the name of the tab.
    md.core.ruler.push('fx-file-names', (state) => {
      let group = 0;
      for (const token of state.tokens) {
        if (token.type === 'container_code-group_open') group += 1;
        else if (token.type === 'container_code-group_close') group -= 1;
        else if (token.type === 'fence' && !group) token.meta = { ...token.meta, file: /\[([^\]]+)\]/.exec(token.info)?.[1] };
      }
    });
    const fence = md.renderer.rules.fence!;
    md.renderer.rules.fence = (tokens, index, ...rest) => {
      const code = fence(tokens, index, ...rest);
      const file = tokens[index].meta?.file;
      return file ? `<div class="fx-file"><div class="fx-file-name">${escape(file)}</div>${code}</div>` : code;
    };

    // ::: diagram What it shows → a figure with a caption around a drawing.
    md.block.ruler.before('fence', 'fx-diagram', (state, startLine, endLine, silent) => {
      const line = (n: number) => state.src.slice(state.bMarks[n] + state.tShift[n], state.eMarks[n]);
      const caption = /^:::\s*diagram\s+(\S.*)$/.exec(line(startLine))?.[1];
      if (!caption) return false;
      if (silent) return true;
      let end = startLine + 1;
      while (end < endLine && line(end).trim() !== ':::') end += 1;
      const open = state.push('html_block', '', 0);
      open.content = '<figure class="fx-diagram">\n';
      state.md.block.tokenize(state, startLine + 1, end);
      const close = state.push('html_block', '', 0);
      close.content = `<figcaption>${state.md.renderInline(caption)}</figcaption></figure>\n`;
      state.line = end + 1;
      return true;
    });
  },
};

/** The two fonts every page starts with, before the style sheet asks for them. */
export const transformHead: UserConfig['transformHead'] = ({ assets }) =>
  assets
    .filter((file) => /(space-grotesk-latin-wght|ibm-plex-mono-latin-400)-normal\.[\w-]+\.woff2$/.test(file))
    .map((href): HeadConfig => ['link', { rel: 'preload', href, as: 'font', type: 'font/woff2', crossorigin: '' }]);

/** An old configuration loads its fonts from Google; the theme has its own. */
export const withoutRemoteFonts = (head: HeadConfig[]): HeadConfig[] =>
  head.filter(([, attributes]) => !/fonts\.(googleapis|gstatic)\.com/.test(attributes?.href ?? ''));

/**
 * Search in the browser. VitePress ranks every section alike, which puts a
 * list that repeats a word above the page about it. Here the beginning of a
 * page outranks its sections, the reference is first for identifiers such as
 * `max_clients_per_ip`, and pages about the project itself come last.
 * (VitePress copies these functions into the page: they cannot use anything
 * from outside themselves.)
 */
export const search: DefaultTheme.Config['search'] = {
  provider: 'local',
  options: {
    detailedView: true,
    miniSearch: {
      options: {
        // Words, and identifiers also as a whole.
        tokenize: (text: string) => [...text.split(/[\n\r\p{Z}\p{P}]+/u), ...(text.match(/[\p{L}\p{N}]+(?:[_/][\p{L}\p{N}-]+)+/gu) ?? [])],
        // Singular and plural are the same word.
        processTerm: (term: string) => term.toLowerCase().replace(/([^s\W\d_]{3})s$/, '$1'),
      },
      searchOptions: {
        fuzzy: 0.15,
        prefix: true,
        combineWith: 'AND',
        boost: { title: 4, titles: 2, text: 1 },
        boostDocument: (id: string, term: string, stored?: Record<string, unknown>) => {
          const page = (stored?.titles as string[] | undefined)?.length === 0 ? 2 : 1;
          if (/\/(internals|adr)\//.test(id)) return page * 0.3;
          if (/[_/]/.test(term)) return /\/reference\//.test(id) ? 3 : 1;
          return page * (/\/guide\//.test(id) ? 1.5 : 1);
        },
      },
    },
    // `keywords:` in the front matter: words readers use and the page does not.
    _render(source, env, md) {
      const html = md.render(source, env);
      if (env.frontmatter?.search === false) return '';
      const words = env.frontmatter?.keywords as string[] | undefined;
      return words ? html.replace('</h1>', `</h1><p>${escape(words.join(' '))}</p>`) : html;
    },
  },
};

/** Pages at the old addresses that lead to the new ones. */
export function writeRedirects(redirects: Record<string, string>) {
  return (site: SiteConfig): void => {
    const origin = 'https://ferrixd.github.io';
    for (const [from, to] of Object.entries(redirects)) {
      const file = join(site.outDir, `${from}.html`);
      const target = site.site.base + to.slice(1);
      if (existsSync(file)) throw new Error(`redirect from ${from}: there is a page`);
      if (!existsSync(join(site.outDir, `${to.split('#')[0]}.html`))) throw new Error(`redirect from ${from}: no page ${to}`);
      mkdirSync(dirname(file), { recursive: true });
      writeFileSync(
        file,
        `<!doctype html><html lang="en"><head><meta charset="utf-8"><title>Moved</title><link rel="canonical" href="${origin}${target}">` +
          `<meta http-equiv="refresh" content="0; url=${target}"><meta name="robots" content="noindex"></head>` +
          `<body><p>This page is now at <a href="${target}">${target}</a>.</p></body></html>\n`,
      );
    }
  };
}
