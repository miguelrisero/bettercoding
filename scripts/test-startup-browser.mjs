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
      const workspace = phone
        ? page.getByRole('navigation', { name: 'App bar' })
        : page.getByRole('button', { name: 'BetterCoding — home' });
      for (const step of ['load', 'reload']) {
        if (step === 'load') await page.goto(origin + workspacePath);
        else await page.reload();
        await workspace.waitFor();
        // The dark theme confirms that the app applied the fixture config.
        await page.locator('html.dark').waitFor({ state: 'attached' });
        await page.evaluate(
          () =>
            new Promise((resolve) => {
              requestAnimationFrame(() => requestAnimationFrame(resolve));
            })
        );
        assert.equal(
          await page.evaluate(() => window.releaseNoticeSeen),
          false,
          `${mode} ${step}: release dialog opened`
        );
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
