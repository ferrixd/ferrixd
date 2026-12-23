/** Check every page against the style guide: `node scripts/check-style.mjs`. */
import { readFileSync, readdirSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

import { check } from './style.mjs';

const docs = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const files = readdirSync(docs, { recursive: true })
  .map(String)
  .filter((file) => file.endsWith('.md') && !/(^|\/)(node_modules|\.vitepress)\//.test(file))
  .sort();
let count = 0;
for (const file of files) {
  for (const { line, message } of check(readFileSync(join(docs, file), 'utf8'))) {
    count += 1;
    console.error(`✗ docs/${file}:${line}: ${message}`);
  }
}
console.log(`${files.length} pages, ${count} problems`);
if (count) process.exit(1);
