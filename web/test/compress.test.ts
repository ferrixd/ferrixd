// @vitest-environment node
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { brotliDecompressSync, gunzipSync } from 'node:zlib';
import { afterEach, beforeEach, expect, it } from 'vitest';
import { compressBuild } from '../compress';

let dir: string;
beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), 'ferrixd-compress-'));
});
afterEach(() => rmSync(dir, { recursive: true }));

it('puts compressed variants beside large text files only', () => {
  const script = 'const a = 1;\n'.repeat(500);
  mkdirSync(join(dir, 'assets'));
  writeFileSync(join(dir, 'assets/app.js'), script);
  writeFileSync(join(dir, 'small.css'), 'a{}');
  writeFileSync(join(dir, 'icon.png'), Buffer.alloc(5000));
  compressBuild(dir);
  expect(readdirSync(dir, { recursive: true }).sort()).toEqual(
    ['assets', 'assets/app.js', 'assets/app.js.br', 'assets/app.js.gz', 'icon.png', 'small.css'].sort(),
  );
  expect(brotliDecompressSync(readFileSync(join(dir, 'assets/app.js.br'))).toString()).toBe(script);
  expect(gunzipSync(readFileSync(join(dir, 'assets/app.js.gz'))).toString()).toBe(script);
});
