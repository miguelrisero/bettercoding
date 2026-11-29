import { realpathSync } from 'node:fs';
import { isAbsolute, resolve } from 'node:path';
import { build } from 'vite';

const outDir = process.env.INPUT_FILE_LINK_FIXTURE_DIST;
if (!outDir || !isAbsolute(outDir)) {
  throw new Error('Set INPUT_FILE_LINK_FIXTURE_DIST to a scratch directory');
}
const mermaidBundle = realpathSync(
  '../web-core/node_modules/mermaid/dist/mermaid.min.js'
);

await build({
  configFile: false,
  envDir: false,
  publicDir: false,
  cacheDir: resolve(outDir, '../vite-cache'),
  esbuild: { jsx: 'automatic' },
  resolve: {
    alias: [
      {
        find: /^mermaid\/dist\/mermaid\.min\.js\?raw$/,
        replacement: `${mermaidBundle}?raw`,
      },
      { find: /^@\//, replacement: `${resolve('../web-core/src')}/` },
      { find: 'shared', replacement: resolve('../../shared') },
    ],
    dedupe: ['react', 'react-dom', '@tanstack/react-query'],
  },
  build: {
    outDir,
    rollupOptions: {
      input: resolve('test-fixtures/input-file-links/index.html'),
    },
  },
});
