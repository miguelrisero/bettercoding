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
const missingPath = previewPath.replace('plan.md', 'miss.md');
const preview = 'Synthetic wrapped plan';
const regressions = [];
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
  ...['scrollback', 'sgr', 'sgr-all', 'missing', 'redraw', 'edge'].map(
    (scenario) => [
      `iPhone 13 WebKit ${scenario}`,
      scenario === 'edge'
        ? { ...devices['iPhone 13'], deviceScaleFactor: 1 }
        : devices['iPhone 13'],
      scenario,
    ]
  ),
];
for (const [mode, options, scenario] of profiles) {
  const scrollback = Boolean(scenario);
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
      await page.goto(
        origin + fixture + (scrollback ? `?scrollback&${scenario}` : '')
      );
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
          .nth(scenario === 'redraw' ? 2 : 1)
          .getByText(/terminal-(plan|miss)\.md/)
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
      const dialog = page.getByRole('dialog', { name: 'File preview' });
      if (
        scenario === 'missing' ||
        scenario === 'redraw' ||
        scenario === 'edge'
      ) {
        const row = rows.nth(scenario === 'redraw' ? 2 : 1);
        const [x, y] = await glyphPoint(
          row,
          scenario === 'missing' ? 'terminal-miss.md' : 'terminal-plan.md'
        );
        if (scenario === 'missing') {
          const response = page.waitForResponse(
            (response) => new URL(response.url()).pathname === missingPath
          );
          await page.touchscreen.tap(x, y);
          assert.equal((await response).status(), 404);
          await page.touchscreen.tap(...(await glyphPoint(row, 'plain')));
          assert.equal(
            await textarea.evaluate((el) => document.activeElement === el),
            true
          );
          await rows.getByText('prompt', { exact: true }).waitFor();
          assert.deepEqual(requests, [['HEAD', missingPath]]);
        } else if (scenario === 'redraw') {
          await page.mouse.move(x, y);
          assert.ok(
            await screen.evaluate((el) =>
              el.classList.contains('xterm-cursor-pointer')
            )
          );
          const redrawn = await screen.evaluate(
            async (element, [clientX, clientY]) => {
              let line;
              await window.terminalFixture.redraw((text) => {
                line = text;
                // Press while xterm still holds the cached wrapped link.
                for (const type of ['mousedown', 'mouseup']) {
                  element.dispatchEvent(
                    new MouseEvent(type, {
                      bubbles: true,
                      cancelable: true,
                      clientX,
                      clientY,
                    })
                  );
                }
              });
              return line;
            },
            [x, y]
          );
          assert.equal(redrawn, 'plain');
          await rows
            .getByText('prompt', { exact: true })
            .waitFor()
            .catch((error) => {
              throw new Error(
                `Stale wrapped link suppressed normal scroll; requests: ${JSON.stringify(requests)}`,
                { cause: error }
              );
            });
          assert.deepEqual(requests, []);
        } else {
          const edge = await screen.evaluate((element) => {
            const offset = window.terminalFixture.cellRight(17);
            return element.getBoundingClientRect().left + offset;
          });
          const viewport = await screen.evaluate(
            async (element, [x, y]) => {
              for (const type of ['mousemove', 'mousedown', 'mouseup']) {
                const event = new MouseEvent(type, {
                  bubbles: true,
                  cancelable: true,
                  clientY: y,
                });
                // WebKit's MouseEvent constructor rounds clientX; keep the exact grid edge.
                Object.defineProperty(event, 'clientX', { value: x });
                element.dispatchEvent(event);
              }
              await new Promise((done) =>
                requestAnimationFrame(() => requestAnimationFrame(done))
              );
              return window.terminalFixture.viewportY();
            },
            [edge, y]
          );
          assert.equal(
            viewport,
            0,
            'Exact right edge must keep the file visible'
          );
          await dialog.getByText(preview, { exact: true }).waitFor();
          assert.deepEqual(requests, [
            ['HEAD', previewPath],
            ['GET', previewPath],
          ]);
        }
        assert.deepEqual(errors, []);
        console.log(`${mode}: passed`);
        continue;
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
      assert.deepEqual(requests, []);
      const attempts = scenario === 'sgr' || scenario === 'sgr-all' ? 1 : 2;
      for (let attempt = 1; attempt <= attempts; attempt++) {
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
        if (scenario === 'sgr') {
          assert.equal(
            await page.evaluate(() => window.terminalFixture.viewportY()),
            0
          );
        }
        const close = dialog.getByRole('button', { name: 'Close preview' });
        if (options.hasTouch) await close.tap();
        else await close.click();
        await dialog.waitFor({ state: 'hidden' });
      }
      if (scenario === 'sgr-all') {
        const [reports, viewports] = await page.evaluate(() => [
          window.terminalFixture.mouseReports,
          window.terminalFixture.mouseReportViewports,
        ]);
        const [move, down, up, ...later] = reports;
        assert.match(down, /^\x1b\[<0;\d+;2M$/);
        assert.equal(move, down.replace('<0;', '<35;'));
        assert.equal(up, down.slice(0, -1) + 'm');
        assert.deepEqual(viewports.slice(0, 3), [0, 0, 0]);
        for (const report of later) assert.match(report, /^\x1b\[<35;/);

        await showScrollback();
        const start = await page.evaluate(
          () => window.terminalFixture.mouseReports.length
        );
        await page.mouse.move(x + 10, y);
        await rows.getByText('prompt', { exact: true }).waitFor();
        const ordinary = await page.evaluate(
          (start) => window.terminalFixture.mouseReports.slice(start),
          start
        );
        assert.equal(ordinary.length, 1);
        assert.match(ordinary[0], /^\x1b\[<35;\d+;2M$/);
        assert.equal(
          await page.evaluate(() =>
            window.terminalFixture.scrollOnUserInput()
          ),
          true
        );
      }
      if (scenario === 'sgr') {
        const [down, up, ...extra] = await page.evaluate(
          () => window.terminalFixture.mouseReports
        );
        assert.match(down, /^\x1b\[<0;\d+;2M$/);
        assert.equal(up, down.slice(0, -1) + 'm');
        assert.deepEqual(extra, []);
        assert.equal(
          await page.evaluate(() =>
            window.terminalFixture.scrollOnUserInput()
          ),
          true
        );
        await showScrollback();
        await page.mouse.move(x, y);
        await page.mouse.down();
        await page.mouse.move(x + 40, y);
        await page.mouse.move(x, y + 100);
        await page.mouse.up();
        assert.equal(requests.length, 2);
        const reports = await page.evaluate(() =>
          window.terminalFixture.mouseReports.slice(2)
        );
        assert.match(reports[0], /^\x1b\[<0;\d+;2M$/);
        assert.ok(reports.some((report) => /^\x1b\[<32;/.test(report)));
        assert.match(reports.at(-1), /^\x1b\[<0;\d+;4m$/);
        assert.equal(
          await page.evaluate(() =>
            window.terminalFixture.scrollOnUserInput()
          ),
          true
        );
        await showScrollback();
        const ordinaryStart = await page.evaluate(
          () => window.terminalFixture.mouseReports.length
        );
        await page.mouse.click(...(await glyphPoint(rows.nth(1), 'plain')));
        await rows.getByText('prompt', { exact: true }).waitFor();
        const ordinary = await page.evaluate(
          (start) => window.terminalFixture.mouseReports.slice(start),
          ordinaryStart
        );
        assert.equal(ordinary.length, 2);
        assert.match(ordinary[0], /^\x1b\[<0;\d+;2M$/);
        assert.equal(ordinary[1], ordinary[0].slice(0, -1) + 'm');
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
        assert.equal(requests.length, attempts * 2);
        console.log(
          `${mode}: a tap outside the file range focused the prompt`
        );
      }
      assert.deepEqual(errors, []);
      console.log(
        `${mode}: ${attempts} file opens, one preview pair per tap`
      );
    } catch (error) {
      regressions.push(new Error(mode, { cause: error }));
    } finally {
      await context.close();
    }
  } finally {
    await browser.close();
  }
}
assert.equal(
  regressions.length,
  0,
  regressions
    .map((error) => `${error.message}: ${error.cause.stack}`)
    .join('\n')
);
