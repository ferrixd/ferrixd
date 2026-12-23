import assert from 'node:assert/strict';
import { test } from 'node:test';

import { changelogEntry, documentedTags, manifest, readyTags, siteVersions } from './site.mjs';

const CHANGELOG = `# Changelog

## [Unreleased]

## [1.10.1] — 2026-12-30

### Security

- a fix

## [1.10.0] — 2026-12-21

### Added

- see the section "### Security" elsewhere

[1.10.0]: https://example.org
`;

test('changelog sections give the date and the security flag', () => {
  assert.deepEqual(changelogEntry(CHANGELOG, '1.10.1'), { date: '2026-12-30', security: true });
  assert.deepEqual(changelogEntry(CHANGELOG, '1.10.0'), { date: '2026-12-21', security: false });
  assert.equal(changelogEntry(CHANGELOG, '1.1'), null);
  assert.equal(changelogEntry(CHANGELOG, '1.11.0'), null);
});

const RELEASES = [
  { version: '1.8.0', date: '2026-12-12' },
  { version: '1.9.0', date: '2026-12-15' },
  { version: '1.10.0', date: '2026-12-21' },
  { version: '1.11.0', date: '2026-12-22' },
  { version: '1.11.1', date: '2027-01-05' },
  { version: '1.12.0-rc.1', date: '2027-01-06' },
];

test('support ends 90 days after the successor, as the policy says', () => {
  const { support, releases } = manifest(RELEASES, '2026-12-23');
  assert.deepEqual(support, { '1.9': '2027-03-21', '1.10': '2027-03-22', '1.11': null });
  assert.deepEqual(releases.map((r) => r.version), ['1.12.0-rc.1', '1.11.1', '1.11.0', '1.10.0', '1.9.0', '1.8.0']);
  assert.deepEqual(Object.keys(manifest(RELEASES, '2027-03-22').support), ['1.10', '1.11']);
});

const TAGS = ['v1.0.0', 'v1.8.2', 'v1.9.0', 'v1.9.1', 'v1.10.0', 'v1.11.0', 'v1.12.0-rc.1', 'nightly'];

test('a release without its downloads is left out', () => {
  assert.deepEqual(readyTags(['v1.0.0', 'v1.1.0', 'nightly', ''], 'v1.0.0\nnightly\n'), ['v1.0.0']);
  assert.deepEqual(readyTags(['v1.0.0', 'v1.1.0', 'nightly', ''], undefined), ['v1.0.0', 'v1.1.0']);
  assert.deepEqual(readyTags(['v1.0.0'], ''), []);
});

test('one documentation per minor line, without pre-releases', () => {
  assert.deepEqual(documentedTags(TAGS).map((t) => t.tag), ['v1.11.0', 'v1.10.0', 'v1.9.1']);
});

test('the latest release is the root; unsupported lines are marked', () => {
  const versions = siteVersions(TAGS, { '1.10': '2027-03-22', '1.11': null }, { devVersion: '1.12.0' });
  assert.deepEqual(versions.map((v) => [v.kind, v.base, v.label]), [
    ['latest', '/ferrixd/', '1.11.0 (latest)'],
    ['dev', '/ferrixd/dev/', 'development version'],
    ['old', '/ferrixd/v1.10/', '1.10'],
    ['old', '/ferrixd/v1.9/', '1.9 (unsupported)'],
  ]);
  assert.throws(() => siteVersions([], {}), /no release tag/);
});
