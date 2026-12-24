import { readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { brotliCompressSync, constants, gzipSync } from 'node:zlib';

/** Text formats. Pictures are compressed already. */
const TEXT = /\.(?:js|css|html|json|map|svg|webmanifest)$/;
/** Below this, the headers weigh more than what is saved. */
const MIN_BYTES = 1024;

/**
 * Put a Brotli and a gzip variant beside every text file of a finished build
 * (`app.js.br`, `app.js.gz`). ferrixd sends them to browsers that take them.
 */
export function compressBuild(dir: string): void {
  for (const entry of readdirSync(dir, { recursive: true, withFileTypes: true })) {
    if (!entry.isFile() || !TEXT.test(entry.name)) continue;
    const file = join(entry.parentPath, entry.name);
    const content = readFileSync(file);
    if (content.length < MIN_BYTES) continue;
    writeFileSync(`${file}.gz`, gzipSync(content, { level: 9 }));
    // The highest quality takes ten times as long for source maps, which
    // only developer tools load.
    const quality = entry.name.endsWith('.map') ? 5 : constants.BROTLI_MAX_QUALITY;
    writeFileSync(
      `${file}.br`,
      brotliCompressSync(content, { params: { [constants.BROTLI_PARAM_QUALITY]: quality } }),
    );
  }
}
