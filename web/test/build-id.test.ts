import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, beforeEach, expect, it } from 'vitest';
import { buildId } from '../build-id';

let dir = '';
beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), 'ferrix-build-'));
  mkdirSync(join(dir, 'assets'));
  writeFileSync(join(dir, 'index.html'), '<script src="/assets/main-1.js">');
  writeFileSync(join(dir, 'icon.svg'), '<svg/>');
  writeFileSync(join(dir, 'assets/main-1.js'), 'x');
});
afterEach(() => rmSync(dir, { recursive: true }));

it('is the same for the same build', () => {
  expect(buildId(dir)).toMatch(/^[0-9a-f]{12}$/);
  expect(buildId(dir)).toBe(buildId(dir));
});

it.each(['icon.svg', 'assets/main-1.js', 'new.txt'])('changes with %s alone', (name) => {
  const before = buildId(dir);
  writeFileSync(join(dir, name), 'changed');
  expect(buildId(dir)).not.toBe(before);
});
