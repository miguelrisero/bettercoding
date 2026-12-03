import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { pathToFileURL } from 'node:url';

const playwrightPath = process.env.INPUT_FILE_LINK_PLAYWRIGHT;
assert.ok(
  playwrightPath,
  'Set INPUT_FILE_LINK_PLAYWRIGHT to the Playwright entry'
);
const { chromium } = await import(pathToFileURL(playwrightPath).href);
const dist = new URL('../packages/local-web/dist/', import.meta.url);
const origin = 'http://startup.test';
const workspacePath = '/workspaces/create';
const info = {
  version: '0.0.2',
  config: {
    theme: 'DARK',
    disclaimer_acknowledged: true,
    onboarding_acknowledged: true,
    remote_onboarding_acknowledged: true,
    analytics_enabled: false,
    showcases: { seen_features: ['workspaces-guide'] },
    show_release_notes: true, // An older server may still send this field.
  },
  machine_id: '00000000-0000-4000-8000-000000000001',
  login_status: { status: 'loggedout' },
  executors: {},
  capabilities: {},
};
const contentTypes = {
  html: 'text/html',
  js: 'text/javascript',
  css: 'text/css',
  json: 'application/json',
  svg: 'image/svg+xml',
  woff2: 'font/woff2',
};
const index = await readFile(new URL('index.html', dist));
const browser = await chromium.launch({
  executablePath: process.env.STARTUP_CHROMIUM,
});
try {
  for (const phone of [false, true]) {
    const mode = phone ? 'phone' : 'desktop';
    const context = await browser.newContext({
      viewport: { width: phone ? 390 : 1200, height: 844 },
      isMobile: phone,
      hasTouch: phone,
      colorScheme: 'light',
      locale: 'en-US',
      serviceWorkers: 'block',
    });
    context.setDefaultTimeout(5000);
    try {
      const releaseRequests = [];
      await context.routeWebSocket('**/*', (socket) => {
        const { origin: socketOrigin, pathname } = new URL(socket.url());
        if (
          socketOrigin === 'ws://startup.test' &&
          pathname.startsWith('/api/scratch/')
        ) {
          socket.send(
            JSON.stringify({
              JsonPatch: [{ op: 'add', path: '/scratch', value: null }],
            })
          );
          socket.send(JSON.stringify({ Ready: true }));
        } else {
          socket.close();
        }
      });
      await context.route('**/*', async (route) => {
        const url = new URL(route.request().url());
        if (url.origin !== origin || route.request().method() !== 'GET') {
          return route.abort();
        }
        if (url.pathname === '/api/info') {
          return route.fulfill({ json: { success: true, data: info } });
        }
        if (
          ['/api/workspaces', '/api/repos', '/api/repos/recent'].includes(
            url.pathname
          )
        ) {
          return route.fulfill({ json: { success: true, data: [] } });
        }
        if (url.pathname === '/api/releases') {
          releaseRequests.push(url.pathname);
          return route.fulfill({ json: { success: true, data: [] } });
        }
        if (url.pathname === workspacePath) {
          return route.fulfill({ body: index, contentType: contentTypes.html });
        }
        if (
          url.pathname.startsWith('/assets/') &&
          !url.pathname.includes('%')
        ) {
          const file = new URL(url.pathname.slice(1), dist);
          if (file.href.startsWith(dist.href)) {
            const body = await readFile(file).catch(() => undefined);
            if (body) {
              return route.fulfill({
                body,
                contentType: contentTypes[url.pathname.split('.').at(-1)],
              });
            }
          }
        }
        return route.fulfill({ status: 404 });
      });
      await context.addInitScript(() => {
        // Catch a notice even if it closes before the workspace is ready.
        window.releaseNoticeSeen = false;
        new MutationObserver(() => {
          window.releaseNoticeSeen ||= Array.from(
            document.querySelectorAll('h1,h2,h3,h4,[role="heading"]')
          ).some((heading) => heading.textContent.trim() === "What's New");
        }).observe(document, { childList: true, subtree: true });
      });
      const page = await context.newPage();
      const errors = [];
      page.on('pageerror', (error) => errors.push(error.message));
      const recent = page.getByRole('button', { name: 'Recent', exact: true });
      for (const step of ['load', 'reload']) {
        if (step === 'load') await page.goto(origin + workspacePath);
        else await page.reload();
        // The theme and picker confirm that config and the draft stream are ready.
        await page.locator('html.dark').waitFor({ state: 'attached' });
        await recent.waitFor();
        assert.equal(
          await page.evaluate(() => window.releaseNoticeSeen),
          false,
          `${mode} ${step}: release dialog opened`
        );
        if (phone) await recent.tap();
        else await recent.click();
        await page
          .getByText('No recently used repositories found', { exact: false })
          .waitFor();
        assert.equal(
          await page.evaluate(() => window.releaseNoticeSeen),
          false
        );
        assert.deepEqual(releaseRequests, []);
        assert.deepEqual(errors, []);
        console.log(
          `Chromium ${mode} ${step}: workspace ready without a startup notice`
        );
      }
    } finally {
      await context.close();
    }
  }
} finally {
  await browser.close();
}
