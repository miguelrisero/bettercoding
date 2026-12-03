import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const dist = process.env.INPUT_FILE_LINK_FIXTURE_DIST;
const playwrightPath = process.env.INPUT_FILE_LINK_PLAYWRIGHT;
assert.ok(
  dist && playwrightPath,
  'Set fixture dist and Playwright entry paths'
);
const { chromium, webkit } = await import(pathToFileURL(playwrightPath).href);
const expiryOnly = process.argv.includes('--expiry-only');
const runtime = readFileSync(
  new URL(
    '../crates/server/src/routes/workspaces/input-rich-content.js',
    import.meta.url
  ),
  'utf8'
);
const inputsRs = readFileSync(
  new URL('../crates/server/src/routes/workspaces/inputs.rs', import.meta.url),
  'utf8'
);
const [, csp] = inputsRs.match(/const INPUT_CONTENT_CSP: &str = "([^"]+)";/);
const fixture = 'test-fixtures/input-file-links/index.html';
const workspace = '00000000-0000-4000-8000-000000000099';
const id = '00000000-0000-4000-8000-000000000001';
const api = `/api/workspaces/${workspace}/inputs`;
const contentPath = `${api}/${id}/versions/1/content`;
const previewPath = `/api/workspaces/${workspace}/files/preview/a%20report.html`;
const title = 'Synthetic Input card';
const timestamp = '2026-11-01T00:00:00Z';
const expiresAt = '2026-11-01T02:05:00Z';
const expiredId = '00000000-0000-4000-8000-000000000002';
const expiredTitle = 'Synthetic expired Input';
const closedId = '00000000-0000-4000-8000-000000000003';
const closedTitle = 'Synthetic closed Input';
const detail = {
  input: {
    id,
    workspace_id: workspace,
    external_key: 'fixture',
    creator: 'fixture',
    show_at: null,
    expires_at: expiresAt,
    priority: 'P2',
    current_version: 1,
    status: 'open',
    sequence: 1,
    created_at: timestamp,
    updated_at: timestamp,
  },
  version: {
    version: 1,
    title,
    html: null,
    content_hash: 'fixture',
    contract: { choices: [], allow_text: false, allow_no_answer_yet: true },
  },
  answers: [],
  thread: [],
  awaiting_agent: false,
};

const expired = {
  ...detail,
  input: {
    ...detail.input,
    id: expiredId,
    status: 'expired',
    expires_at: timestamp,
  },
  version: { ...detail.version, title: expiredTitle },
};

const closed = {
  ...detail,
  input: { ...detail.input, id: closedId, status: 'closed' },
  version: { ...detail.version, title: closedTitle },
};

const server = createServer((request, response) => {
  const send = (type, body) => {
    response.setHeader('Content-Type', type);
    response.end(body);
  };
  const html = (body) => send('text/html; charset=utf-8', body);
  const json = (data) =>
    send('application/json', JSON.stringify({ success: true, data }));
  const { pathname, searchParams } = new URL(request.url, 'http://127.0.0.1');
  if (request.method === 'GET') {
    if (pathname === '/') {
      response.setHeader(
        'Content-Security-Policy',
        "connect-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self' data:"
      );
      return html(readFileSync(join(dist, fixture)));
    }
    if (/^\/assets\/[\w.-]+\.(css|js)$/.test(pathname)) {
      return send(
        pathname.endsWith('.css') ? 'text/css' : 'text/javascript',
        readFileSync(join(dist, pathname))
      );
    }
    if (pathname === api)
      return json({
        inputs: searchParams.get('status')?.split(',').includes('expired')
          ? [expired, closed]
          : [detail],
        pending_count: 1,
        awaiting_agent_count: 0,
        next_cursor: null,
      });
    if (pathname === `${api}/${id}`) return json(detail);
    if (pathname === contentPath) {
      response.setHeader('Content-Security-Policy', csp);
      return html(`<!doctype html><main>
        <p><a id="report" href="https://unused.invalid${previewPath}"><span>Open report</span></a></p>
        <p><a id="other-tab" href="/other-page" target="_blank">Open other tab</a></p>
        <p><a id="leave" href="${contentPath}?again=1">Leave Input</a></p>
        </main><script>${runtime}</script><script>
        addEventListener('message', event => {
          if (event.source !== parent || event.data?.type !== 'bc.input.init') return;
          const { protocol, bridge_id, input_id, version } = event.data;
          document.querySelector('main').dataset.ready = 'true';
          addEventListener('fixture-open', () => parent.postMessage({
            type: 'bc.input.open', protocol, bridge_id, input_id, version,
            url: ${JSON.stringify('https://unused.invalid' + previewPath + '.forged')},
          }, '*'), { once: true });
        });
        </script>`);
    }
    if (pathname === previewPath) {
      return html('<!doctype html><h1>Synthetic report</h1>');
    }
  }
  response.writeHead(404).end();
});

await new Promise((resolve, reject) => {
  server.once('error', reject);
  server.listen(0, '127.0.0.1', resolve);
});
const origin = `http://127.0.0.1:${server.address().port}`;
const destination = origin + previewPath;
const cases = [
  ['desktop', { viewport: { width: 1200, height: 800 } }],
  [
    'phone',
    { viewport: { width: 390, height: 665 }, isMobile: true, hasTouch: true },
  ],
];

async function verifyExpiry(browser, viewport) {
  const context = await browser.newContext(viewport);
  context.setDefaultTimeout(10000);
  try {
    await context.route('**/*', (route) =>
      route.request().url().startsWith(`${origin}/`)
        ? route.continue()
        : route.abort()
    );
    const page = await context.newPage();
    await page.clock.install({ time: new Date(timestamp) });
    await page.goto(origin);
    const list = page.getByRole('region', { name: 'Inputs' });
    const pending = list.getByRole('button', { name: new RegExp(title) });
    await pending.waitFor();
    const label = pending.getByText('expires in 2h', { exact: true });
    await label.waitFor();
    assert.equal(await label.getAttribute('datetime'), expiresAt);
    assert.equal(await list.getByText('1 pending', { exact: true }).count(), 1);
    assert.equal(await list.getByText(expiredTitle).count(), 0);
    if (expiryOnly) {
      await page.screenshot({
        path: join(dist, '..', `expiry-${viewport.viewport.width}.png`),
      });
    }

    await page.clock.fastForward(6 * 60_000);
    await pending.getByText('expires in 1h', { exact: true }).waitFor();

    await list.getByRole('button', { name: 'Done' }).click();
    await list
      .getByRole('button', { name: /Synthetic expired Input.*Expired/ })
      .waitFor();
    await list
      .getByRole('button', { name: /Synthetic closed Input.*Closed/ })
      .waitFor();
    assert.equal(await list.getByText('1 pending', { exact: true }).count(), 1);
    assert.equal(await list.getByText(/expires in/).count(), 0);
  } finally {
    await context.close();
  }
}

async function verify(browser, viewport, forceBlock) {
  const context = await browser.newContext(viewport);
  context.setDefaultTimeout(10000);
  try {
    await context.route('**/*', (route) =>
      route.request().url().startsWith(`${origin}/`)
        ? route.continue()
        : route.abort()
    );
    const page = await context.newPage();
    if (forceBlock)
      await page.addInitScript(() => {
        window.open = () => null;
      });
    const errors = [];
    page.on('pageerror', (error) => errors.push(error.message));
    page.on('console', (message) => {
      if (message.type() === 'error') errors.push(message.text());
    });
    await page.goto(`${origin}/#input=${id}`);
    const viewer = page.frameLocator(`iframe[title="${title} sandbox viewer"]`);
    const content = viewer.frameLocator('iframe[title="Input page"]');
    const report = content.locator('#report');
    const fallback = page.getByRole('link', { name: 'Open linked page' });
    const use = (link) => (viewport.hasTouch ? link.tap() : link.click());
    try {
      await report.waitFor();
      await content.locator('main[data-ready="true"]').waitFor();
    } catch (error) {
      console.error({
        frames: page.frames().map((frame) => frame.url()),
        dialog: await page.getByRole('dialog').allTextContents(),
        errors,
      });
      throw error;
    }
    assert.equal(
      await content.owner().getAttribute('sandbox'),
      'allow-scripts'
    );
    const firstOutcome = Promise.race([
      context.waitForEvent('page').then((popup) => ({ popup })),
      fallback.waitFor().then(() => ({ popup: null })),
    ]);
    await use(report);
    let { popup } = await firstOutcome;
    const result = popup ? 'direct' : 'fallback';
    if (forceBlock) assert.equal(result, 'fallback');
    if (!popup) {
      assert.equal(context.pages().length, 1);
      assert.equal(await fallback.getAttribute('href'), destination);
      assert.equal(await fallback.getAttribute('target'), '_blank');
      assert.equal(await fallback.getAttribute('rel'), 'noopener noreferrer');
      [popup] = await Promise.all([
        context.waitForEvent('page'),
        use(fallback),
      ]);
    }
    await popup.waitForURL(destination);
    await popup.getByRole('heading', { name: 'Synthetic report' }).waitFor();
    assert.equal(context.pages().length, 2);
    if (result === 'direct') assert.equal(await fallback.count(), 0);
    assert.deepEqual(
      await popup.evaluate(() => [window.opener === null, document.referrer]),
      [true, '']
    );
    await popup.close();
    await page.bringToFront();
    assert.ok(await report.isVisible());
    assert.equal(await page.getByText(/Page navigated away/).count(), 0);

    if (!forceBlock) {
      const reply = page.getByRole('textbox', { name: 'Reply' });
      await use(reply);
      assert.ok(
        await reply.evaluate((element) => document.activeElement === element)
      );
      await page.evaluate(() => {
        const open = window.open;
        window.fixtureOpenAttempts = 0;
        window.open = (...args) => {
          window.fixtureOpenAttempts++;
          return open.apply(window, args);
        };
      });
      await report.evaluate(() =>
        window.dispatchEvent(new Event('fixture-open'))
      );
      await page.locator(`a[href="${destination}.forged"]`).waitFor();
      assert.equal(await page.evaluate(() => window.fixtureOpenAttempts), 0);
      assert.equal(context.pages().length, 1);

      // A recent interaction in the parent requires the trusted fallback even with frame focus.
      await use(reply);
      await use(report);
      await page.locator(`a[href="${destination}"]`).waitFor();
      assert.ok(
        await viewer
          .owner()
          .evaluate((frame) => frame === document.activeElement)
      );
      assert.equal(await page.evaluate(() => window.fixtureOpenAttempts), 0);
      assert.equal(context.pages().length, 1);
    }

    // Observe a sandboxed new-tab attempt and an in-frame navigation separately.
    await use(content.locator('#other-tab'));
    await use(content.locator('#leave'));
    await page.getByText(/Page navigated away/).waitFor();
    assert.equal(context.pages().length, 1);
    return result;
  } finally {
    await context.close();
  }
}

try {
  for (const engine of expiryOnly ? [chromium] : [chromium, webkit]) {
    const browser = await engine.launch({
      // Keep each engine's native popup blocker active.
      ignoreDefaultArgs:
        engine === chromium ? ['--disable-popup-blocking'] : undefined,
    });
    try {
      for (const [name, viewport] of cases) {
        await verifyExpiry(browser, viewport);
        console.log(
          `${engine.name()} ${name}: expiry label, Done and pending count`
        );
        if (expiryOnly) continue;
        const observed = await verify(browser, viewport, false);
        assert.equal(observed, 'direct');
        await verify(browser, viewport, true);
        console.log(
          `${engine.name()} ${name}: ${observed}; forced block: fallback`
        );
      }
    } finally {
      await browser.close();
    }
  }
} finally {
  await new Promise((resolve) => server.close(resolve));
}
