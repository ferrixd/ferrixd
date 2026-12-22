/**
 * What the documentation site consists of: which versions there are, how each
 * is marked, and the release manifest that servers with `[updates]` read.
 * Pure functions; `build-site.mjs` feeds them from git. Tests: site.test.mjs.
 */

export const SITE = 'https://ferrixd.github.io';
export const ROOT = '/ferrixd/';
/** The oldest minor line with documentation of its own and a support window
 * (docs/internals/release-policy.md). */
export const OLDEST_LINE = 9;
const SUPPORT_DAYS = 90;

/** `v1.12.0`, `v1.13.0-rc.1` → its parts; null for any other tag. */
export function parseTag(tag) {
  const m = /^v(\d+)\.(\d+)\.(\d+)(-[0-9A-Za-z.-]+)?$/.exec(tag);
  return m && { tag, version: tag.slice(1), major: +m[1], minor: +m[2], patch: +m[3], pre: Boolean(m[4]), line: `${m[1]}.${m[2]}` };
}

/** The release tags among `tags` that `list` (one per line) names; all of
 * them without a list. */
export function readyTags(tags, list) {
  const ready = list === undefined ? null : new Set(list.split('\n').map((line) => line.trim()));
  return tags.filter((tag) => parseTag(tag) && (!ready || ready.has(tag)));
}

const order = (a, b) => a.major - b.major || a.minor - b.minor || a.patch - b.patch;

/** The date and the security flag of `version`'s changelog section. */
export function changelogEntry(changelog, version) {
  const start = changelog.indexOf(`\n## [${version}]`);
  if (start === -1) return null;
  const end = changelog.indexOf('\n## [', start + 1);
  const section = changelog.slice(start, end === -1 ? undefined : end);
  const date = /^\n## \[[^\]]+\] — (\d{4}-\d{2}-\d{2})/.exec(section)?.[1];
  return date ? { date, security: /^### Security\b/m.test(section) } : null;
}

export function addDays(date, days) {
  const d = new Date(`${date}T00:00:00Z`);
  d.setUTCDate(d.getUTCDate() + days);
  return d.toISOString().slice(0, 10);
}

/**
 * Minor line → last day of its security fixes (null: the current line), for
 * lines from OLDEST_LINE on whose window has not ended on `today`.
 * `releases`: `[{ version, date, … }]` of all releases.
 */
export function supportWindows(releases, today) {
  const firsts = releases
    .map((r) => ({ ...parseTag(`v${r.version}`), date: r.date }))
    .filter((r) => !r.pre && r.patch === 0 && (r.major > 1 || r.minor >= OLDEST_LINE))
    .sort(order);
  const out = {};
  firsts.forEach((r, i) => {
    const successor = firsts[i + 1];
    const until = successor ? addDays(successor.date, SUPPORT_DAYS) : null;
    if (until === null || until >= today) out[r.line] = until;
  });
  return out;
}

/** The release manifest (`releases.json`, schema 1), newest release first. */
export function manifest(releases, today) {
  const sorted = releases
    .map((release) => ({ release, tag: parseTag(`v${release.version}`) }))
    .sort((a, b) => order(b.tag, a.tag) || Number(a.tag.pre) - Number(b.tag.pre) || b.release.date.localeCompare(a.release.date))
    .map(({ release }) => release);
  return { schema: 1, releases: sorted, support: supportWindows(releases, today) };
}

/** The newest stable tag of every minor line from OLDEST_LINE on, newest first. */
export function documentedTags(tags) {
  const lines = new Map();
  for (const t of tags.map(parseTag)) {
    if (!t || t.pre || (t.major === 1 && t.minor < OLDEST_LINE)) continue;
    const have = lines.get(t.line);
    if (!have || order(t, have) > 0) lines.set(t.line, t);
  }
  return [...lines.values()].sort((a, b) => order(b, a));
}

/**
 * The versions of the site, in the order of the selector: the latest release
 * at the root, the development version, older lines.
 */
export function siteVersions(tags, support, { devVersion } = {}) {
  const [latest, ...older] = documentedTags(tags);
  if (!latest) throw new Error('no release tag found (fetch the tags)');
  const versions = [{ kind: 'latest', label: `${latest.version} (latest)`, base: ROOT, ref: latest.tag, version: latest.version }];
  if (devVersion) versions.push({ kind: 'dev', label: 'development version', base: `${ROOT}dev/`, version: devVersion });
  for (const t of older) {
    const supported = t.line in support;
    versions.push({
      kind: 'old',
      label: supported ? `${t.line}` : `${t.line} (unsupported)`,
      base: `${ROOT}v${t.line}/`,
      ref: t.tag,
      version: t.version,
      support: support[t.line] ?? null,
      supported,
    });
  }
  return versions;
}
