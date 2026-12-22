import { createHash } from 'node:crypto';
import { readFileSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import type { Plugin } from 'vite';
import { defineConfig } from 'vitest/config';

/**
 * Give the build an ID: a hash of the HTML pages (which name every hashed
 * asset) and of the service worker. It goes into `index.html`, where an open
 * page finds out that the server has a newer build, and into `sw.js`, whose
 * changed bytes make browsers install the new service worker.
 */
function stampBuild(): Plugin {
  let out = '';
  return {
    name: 'ferrix-stamp-build',
    apply: 'build',
    configResolved: (config) => {
      out = resolve(config.root, config.build.outDir);
    },
    closeBundle: () => {
      const read = (name: string) => readFileSync(resolve(out, name), 'utf8');
      const hash = createHash('sha256');
      for (const name of ['index.html', 'admin.html', 'view.html', 'sw.js']) hash.update(read(name));
      const id = hash.digest('hex').slice(0, 12);
      for (const name of ['index.html', 'sw.js']) {
        const text = read(name);
        if (!text.includes('__FERRIX_BUILD__')) throw new Error(`${name} has no build placeholder`);
        writeFileSync(resolve(out, name), text.replace('__FERRIX_BUILD__', id));
      }
    },
  };
}

// Static output only: `dist/` is what `[web] root` points at (also attached
// to releases as ferrixd-web-<version>.tar.gz).
export default defineConfig({
  base: '/',
  plugins: [stampBuild()],
  build: {
    outDir: 'dist',
    target: 'es2022',
    sourcemap: true,
    rollupOptions: {
      input: {
        main: resolve(import.meta.dirname, 'index.html'),
        admin: resolve(import.meta.dirname, 'admin.html'),
        // The decrypting viewer for end-to-end encrypted upload links.
        view: resolve(import.meta.dirname, 'view.html'),
      },
    },
  },
  server: {
    // `npm run dev` against a local ferrixd: proxy the IRC WebSocket and the
    // HTTP endpoints to its [web] listener.
    proxy: {
      '/irc': { target: 'https://localhost:8443', ws: true, secure: false },
      '/config.json': { target: 'https://localhost:8443', secure: false },
      '/upload': { target: 'https://localhost:8443', secure: false },
      '/files': { target: 'https://localhost:8443', secure: false },
      '/api': { target: 'http://127.0.0.1:8080' },
    },
  },
  test: {
    environment: 'happy-dom',
    include: ['test/**/*.test.ts'],
  },
});
