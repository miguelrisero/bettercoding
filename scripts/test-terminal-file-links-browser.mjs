import assert from 'node:assert/strict';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { build } from 'vite';

const playwrightPath = process.env.INPUT_FILE_LINK_PLAYWRIGHT;
assert.ok(
  playwrightPath,
  'Set INPUT_FILE_LINK_PLAYWRIGHT to the Playwright entry'
);
const { chromium, devices, webkit } = await import(
  pathToFileURL(playwrightPath).href
);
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
const glyphPoint = (row, text) =>
  row.evaluate((element, text) => {
    const walker = document.createTreeWalker(element, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      const index = node.textContent.indexOf(text);
      if (index < 0) continue;
      const range = document.createRange();
      range.setStart(node, index);
      range.setEnd(node, index + 1);
      const rect = range.getBoundingClientRect();
      return [rect.x + rect.width / 2, rect.y + rect.height / 2];
    }
    throw new Error(`Missing glyph for ${text}`);
  }, text);

const profiles = [
  ['Chromium desktop', { viewport: { width: 1200, height: 665 } }],
  [
    'Chromium phone',
    { viewport: { width: 390, height: 665 }, hasTouch: true, isMobile: true },
  ],
  ['iPhone 13 WebKit scrollback', devices['iPhone 13'], true],
];
for (const [mode, options, scrollback = false] of profiles) {
  const browser = scrollback
    ? await webkit.launch()
    : await chromium.launch({
        executablePath: process.env.TERMINAL_FILE_LINK_CHROMIUM,
      });
  try {
    const context = await browser.newContext(options);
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
              status: method === 'HEAD' ? 200 : 206,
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
      await page.goto(origin + fixture + (scrollback ? '?scrollback' : ''));
      const screen = page.locator('.xterm-screen');
      const mountedScreen = await screen.elementHandle();
      const rows = screen.locator('.xterm-rows > div');
      const textarea = page.locator('.xterm-helper-textarea');
      const showScrollback = async () => {
        await textarea.evaluate((element) => element.blur());
        await page.locator('.xterm-viewport').evaluate((viewport) => {
          viewport.scrollTop = 0;
          viewport.dispatchEvent(new Event('scroll'));
        });
        await rows
          .nth(1)
          .getByText('terminal-plan.md', { exact: false })
          .waitFor();
        assert.equal(
          await textarea.evaluate((el) => document.activeElement === el),
          false
        );
      };
      if (scrollback) {
        await rows.getByText('prompt', { exact: true }).waitFor();
        await showScrollback();
      }
      if (!scrollback) {
        await rows
          .nth(1)
          .getByText('terminal-plan.md', { exact: false })
          .waitFor();
      }
      assert.equal(
        await rows.nth(0).textContent(),
        '/workspace/repo/.scratch/wrapped'
      );
      const [x, y] = await glyphPoint(rows.nth(1), 'terminal-plan.md');
      const dialog = page.getByRole('dialog', { name: 'File preview' });
      assert.deepEqual(requests, []);
      for (let attempt = 1; attempt <= 2; attempt++) {
        if (scrollback) await showScrollback();
        assert.ok(
          await screen.evaluate(
            (element, [first, x, y]) =>
              element === first &&
              element.contains(document.elementFromPoint(x, y)),
            [mountedScreen, x, y]
          )
        );
        // Return directly to the same glyph after closing the dialog.
        if (options.hasTouch) await page.touchscreen.tap(x, y);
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
        if (options.hasTouch) await close.tap();
        else await close.click();
        await dialog.waitFor({ state: 'hidden' });
      }
      if (scrollback) {
        await showScrollback();
        const plainPoint = await glyphPoint(rows.nth(1), 'plain');
        await page.touchscreen.tap(...plainPoint);
        assert.equal(
          await textarea.evaluate((el) => document.activeElement === el),
          true
        );
        await rows.getByText('prompt', { exact: true }).waitFor();
        assert.equal(requests.length, 4);
        console.log(
          `${mode}: a tap outside the file range focused the prompt`
        );
      }
      assert.deepEqual(errors, []);
      console.log(`${mode}: two file opens, one preview pair per tap`);
    } finally {
      await context.close();
    }
  } finally {
    await browser.close();
  }
}
