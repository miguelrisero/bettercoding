import assert from 'node:assert/strict';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { build } from 'vite';

const playwrightPath = process.env.INPUT_FILE_LINK_PLAYWRIGHT;
assert.ok(
  playwrightPath,
  'Set INPUT_FILE_LINK_PLAYWRIGHT to the Playwright entry'
);
const { chromium } = await import(pathToFileURL(playwrightPath).href);
const root = new URL('../packages/web-core/', import.meta.url);
const fixture = '/test-fixtures/terminal-file-links/index.html';
const origin = 'http://terminal-file-links.test';
const previewPath =
  '/api/workspaces/fixture/files/preview/repo/.scratch/wrapped-terminal-plan.md';
const preview = 'Synthetic wrapped plan';
const { output } = await build({
  logLevel: 'error',
  root: fileURLToPath(root),
  configFile: false,
  envDir: false,
  publicDir: false,
  resolve: {
    alias: [
      { find: /^@\//, replacement: fileURLToPath(new URL('src/', root)) },
      {
        find: 'shared',
        replacement: fileURLToPath(new URL('../../shared', root)),
      },
    ],
  },
  build: {
    write: false,
    rollupOptions: { input: fileURLToPath(new URL(fixture.slice(1), root)) },
  },
});
const assets = new Map(output.map((file) => [`/${file.fileName}`, file]));
const contentTypes = {
  html: 'text/html',
  js: 'text/javascript',
  css: 'text/css',
};
const browser = await chromium.launch({
  executablePath: process.env.TERMINAL_FILE_LINK_CHROMIUM,
});
try {
  for (const hasTouch of [false, true]) {
    const mode = hasTouch ? 'phone' : 'desktop';
    const context = await browser.newContext({
      viewport: { width: hasTouch ? 390 : 1200, height: 665 },
      hasTouch,
      isMobile: hasTouch,
    });
    context.setDefaultTimeout(5000);
    try {
      const requests = [];
      await context.route('**/*', (route) => {
        const { origin: requestOrigin, pathname } = new URL(
          route.request().url()
        );
        if (requestOrigin !== origin) return route.abort();
        if (pathname.startsWith('/api/')) {
          const method = route.request().method();
          requests.push([method, pathname]);
          if (
            pathname === previewPath &&
            (method === 'HEAD' || method === 'GET')
          ) {
            return route.fulfill({
              contentType: 'text/plain',
              body: method === 'GET' ? preview : '',
            });
          }
        }
        const file = assets.get(pathname);
        if (!file) return route.fulfill({ status: 404 });
        return route.fulfill({
          contentType: contentTypes[pathname.split('.').at(-1)],
          body: file.type === 'asset' ? file.source : file.code,
        });
      });
      const page = await context.newPage();
      const errors = [];
      page.on('pageerror', (error) => errors.push(error.message));
      await page.goto(origin + fixture);
      const screen = page.locator('.xterm-screen');
      const mountedScreen = await screen.elementHandle();
      const rows = screen.locator('.xterm-rows > div');
      await rows
        .nth(1)
        .getByText('terminal-plan.md', { exact: false })
        .waitFor();
      assert.equal(
        await rows.nth(0).textContent(),
        '/workspace/repo/.scratch/wrapped'
      );
      const [x, y] = await rows.nth(1).evaluate((row) => {
        const firstGlyph = row.querySelector('span').firstChild;
        const range = document.createRange();
        range.setStart(firstGlyph, 0);
        range.setEnd(firstGlyph, 1);
        const rect = range.getBoundingClientRect();
        return [rect.x + rect.width / 2, rect.y + rect.height / 2];
      });
      const dialog = page.getByRole('dialog', { name: 'File preview' });
      assert.deepEqual(requests, []);
      for (let attempt = 1; attempt <= 2; attempt++) {
        assert.ok(
          await screen.evaluate(
            (element, [first, x, y]) =>
              element === first &&
              element.contains(document.elementFromPoint(x, y)),
            [mountedScreen, x, y]
          )
        );
        // Return directly to the same glyph after closing the dialog.
        if (hasTouch) await page.touchscreen.tap(x, y);
        else await page.mouse.click(x, y);
        await dialog
          .getByText(preview, { exact: true })
          .waitFor()
          .catch((error) => {
            throw new Error(
              `${mode}: wrapped file open ${attempt}; requests: ${JSON.stringify(requests)}; page errors: ${errors.join('; ')}`,
              { cause: error }
            );
          });
        assert.deepEqual(
          requests,
          Array.from({ length: attempt }, () => [
            ['HEAD', previewPath],
            ['GET', previewPath],
          ]).flat()
        );
        const close = dialog.getByRole('button', { name: 'Close preview' });
        if (hasTouch) await close.tap();
        else await close.click();
        await dialog.waitFor({ state: 'hidden' });
      }
      assert.deepEqual(errors, []);
      console.log(
        `Chromium ${mode}: the same wrapped glyph opened the file twice`
      );
    } finally {
      await context.close();
    }
  }
} finally {
  await browser.close();
}
