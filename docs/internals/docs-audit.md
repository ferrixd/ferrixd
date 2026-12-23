# Documentation Review (1.15)

A review of this website for version 1.15.0
([#154](https://github.com/ferrixd/ferrixd/issues/154)): its structure,
search, look, speed and accessibility, not whether each page is right. The
findings are sorted by priority: **high** kept readers from finding or reading
something, **medium** made it harder, **low** is polish.

## How it was measured

`docs/scripts/check-site.mjs` opened every page of the built site in Chromium
149, in the light and the dark theme, served as GitHub Pages does. It ran
[axe](https://github.com/dequelabs/axe-core) with the rules for WCAG 2.2 A and
AA and best practices, measured size and layout shift, and tried 20 searches
that have an obvious answer. The first run was on the site before the changes.

| Measured | Before | After |
| --- | --- | --- |
| Pages with a WCAG or best-practice finding | 69 of 69 | 0 of 71 |
| Pages with text too weak to read easily | 58 | 0 |
| Largest layout shift; pages over 0.02 | 0.177; 31 | 0.002; none |
| Requests to other sites, per page | 5 (fonts from Google) | 0 |
| Largest page, compressed | 182 KB, and the fonts from Google | 239 KB, all of it |
| Searches whose page is not among the first three results | 6 of 20 | 0 of 21 |

## Findings

| Priority | Finding | What changed |
| --- | --- | --- |
| high | Search put the page about a word behind lists that repeat it: *federation* found the federation guide as the 4th result, *plugin* the plugin guide as the 9th, *upgrade* the update guide as the 15th | the beginning of a page counts more than its sections, the reference comes first for identifiers, the internals last; pages have search words |
| high | Text too weak against its background, above all code in tables (4.38 instead of 4.5 to 1) and comments in code | new colours for both themes, as tokens |
| high | On every page, fonts came from Google: each reader's address went there, and text jumped when they arrived | the fonts are part of the site, with fallbacks of the same width |
| high | Sidebar groups were buttons inside buttons and did not answer to Space; the search box called itself a button | replaced or corrected these parts of VitePress |
| medium | The menu followed the folders: configuration in one, its reference in another; the 23 entries of the guide in two long groups | one sidebar for the whole site by task, five entry points at the top, breadcrumbs. **No address changed** |
| medium | The start page listed features, but did not say where to begin | entry points for four kinds of readers |
| medium | How mature a feature is stood on four pages only | a label at the top of the pages about one feature |
| medium | The commands for each platform stood below one another | tabs |
| medium | The bar at the top jumped aside on every page once its scripts had arrived | corrected in VitePress's component |
| medium | Drawings were ragged: the font has no line characters | drawings have their own font, a frame and a caption |
| medium | Tables with headers left empty | headers |
| medium | The animated session on the start page could not be stopped, and ignored the setting for reduced motion | a button, and no animation with that setting |
| low | `/guide/`, `/reference/` and `/internals/` led to the 404 page, which was a joke more than a help | redirects, and a 404 page with ways on |
| low | Printing included the menus, in dark mode on black | styles for paper |
| low | A mistake could be corrected only by editing | *Report an issue*, with the page filled in |

VitePress stays. What was missing could be added to it, and another generator
would have put every address at risk.

## What it does not cover

- **Real devices.** The checks run in Chromium, Firefox and WebKit, and with
  the screen size and touch input of an Android phone and an iPhone. That is
  emulation: nobody has tried the site on a phone or in Safari itself.
- **Screen readers.** axe finds only a part of what WCAG asks for. The rest was
  tried with the keyboard only; no one has gone through the site with a screen
  reader.
- **Older versions.** Pages of earlier releases get the new look and search,
  but keep their own menu and content. The checks run on the current pages.
- **Fonts that arrive late.** The substitute font has the same average width,
  but a line can still break elsewhere, which moves the text below by one line
  (a layout shift of 0.1 at most; up to 0.1 counts as good). The check lets the
  fonts arrive first.
- **Load time on real networks.** The budget is a size and a layout shift, both
  of which a slow connection makes worse. Times from a CI machine would say
  little about a reader's.
