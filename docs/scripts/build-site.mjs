/**
 * Build the published documentation site from git:
 *
 *   /ferrixd/            the latest release
 *   /ferrixd/dev/        the development branch
 *   /ferrixd/vX.Y/       older minor lines, each at its last patch release
 *   /ferrixd/releases.json   the release manifest for `[updates]`
 *
 *   node scripts/build-site.mjs [--out DIR] [--dev REF] [--main REF] [--ready FILE]
 *
 * FILE lists the tags whose release has its downloads, one per line. Others
 * are left out: a release still being built must not be announced. Without
 * it, every tag counts.
 *
 * Every version is built from its own content and sidebar with this
 * checkout's VitePress and theme, so the selector and the banners also reach
 * documentation that was written before they existed.
 */
import { execFileSync } from 'node:child_process';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, renameSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

import { changelogEntry, manifest, parseTag, readyTags, siteVersions } from './site.mjs';

const docs = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const repo = resolve(docs, '..');
const { values: args } = parseArgs({
  options: {
    out: { type: 'string', default: join(docs, '.vitepress/dist') },
    dev: { type: 'string', default: 'HEAD' },
    main: { type: 'string', default: 'HEAD' },
    ready: { type: 'string' },
  },
});

const git = (...argv) => execFileSync('git', argv, { cwd: repo, encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 });
const show = (ref, path) => git('show', `${ref}:${path}`);
const cargoVersion = (ref) => /^version = "([^"]+)"/m.exec(show(ref, 'Cargo.toml'))[1];

const tags = readyTags(git('tag', '--list', 'v*').split('\n'), args.ready && readFileSync(args.ready, 'utf8'));
const releases = tags.map((tag) => {
  const { version } = parseTag(tag);
  // The changelog at the tag itself: a maintenance release of an older line
  // is not in the changelog of the main branch.
  const entry = changelogEntry(show(tag, 'CHANGELOG.md'), version);
  if (!entry) throw new Error(`${tag}: no dated changelog section for ${version}`);
  const abi = /ABI_VERSION: u32 = (\d+)/.exec(show(tag, 'crates/ferrixd/src/plugin.rs'));
  return { version, ...entry, ...(abi ? { plugin_abi: Number(abi[1]) } : {}) };
});
const today = new Date().toISOString().slice(0, 10);
const releaseManifest = manifest(releases, today);
const versions = siteVersions(tags, releaseManifest.support, { devVersion: cargoVersion(args.dev) });
versions.find((v) => v.kind === 'dev').ref = args.dev;
// Corrections to the current documentation are published from the main
// branch without a new release, but not before the release it describes.
const latest = versions[0];
if (cargoVersion(args.main) === latest.version) latest.ref = args.main;

const pagesOf = (dir) =>
  readdirSync(dir, { recursive: true })
    .map(String)
    .filter((p) => p.endsWith('.md') && !p.startsWith('node_modules') && !p.startsWith('.'))
    .map((p) => p.slice(0, -3));

const work = mkdtempSync(join(tmpdir(), 'ferrixd-docs-'));
try {
  for (const [i, version] of versions.entries()) {
    const dir = join(work, String(i));
    mkdirSync(dir);
    execFileSync('sh', ['-c', 'git archive "$1" docs ferrixd.example.toml CHANGELOG.md | tar -x -C "$2"', 'sh', version.ref, dir], { cwd: repo, stdio: 'inherit' });
    version.dir = join(dir, 'docs');
  }
  const latestPages = pagesOf(latest.dir);
  const publicVersions = versions.map(({ kind, label, base, version }) => ({ kind, label, base, version }));
  const out = resolve(args.out);
  rmSync(out, { recursive: true, force: true });
  // The root first: it creates the directory the others go into.
  for (const version of versions) {
    const vp = join(version.dir, '.vitepress');
    renameSync(join(vp, 'config.mts'), join(vp, 'config.original.mts'));
    cpSync(join(docs, '.vitepress/config.site.mts'), join(vp, 'config.mts'));
    rmSync(join(vp, 'theme'), { recursive: true, force: true });
    cpSync(join(docs, '.vitepress/theme'), join(vp, 'theme'), { recursive: true });
    const { kind, base, label, version: number, support = null, supported = true } = version;
    writeFileSync(join(vp, 'site.json'), JSON.stringify({ current: { kind, base, label, version: number, support, supported }, versions: publicVersions, latestPages }));
    symlinkSync(join(docs, 'node_modules'), join(version.dir, 'node_modules'));
    const target = join(out, relative('/ferrixd', base));
    console.log(`\n=== ${label} (${version.ref}) → ${relative(repo, target) || '.'}`);
    execFileSync(join(docs, 'node_modules/.bin/vitepress'), ['build', '--outDir', target], { cwd: version.dir, stdio: 'inherit' });
    if (!existsSync(join(target, 'index.html'))) throw new Error(`${label}: nothing was built`);
  }
  writeFileSync(join(out, 'releases.json'), `${JSON.stringify(releaseManifest, null, 2)}\n`);
} finally {
  rmSync(work, { recursive: true, force: true });
}
console.log(`\n${versions.length} versions, ${readFileSync(join(resolve(args.out), 'releases.json')).length} bytes of release manifest`);
