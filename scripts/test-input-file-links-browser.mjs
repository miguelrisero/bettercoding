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
const detailPath = `${api}/${id}`;
const answerPath = `${detailPath}/answer`;
const contentPath = `${detailPath}/versions/1/content`;
const previewPath = `/api/workspaces/${workspace}/files/preview/a%20report.html`;
const title = 'Synthetic Input card';
const timestamp = '2026-11-01T00:00:00Z';
const detail = {
  input: {
    id,
    workspace_id: workspace,
    external_key: 'fixture',
    creator: 'fixture',
    show_at: null,
    expires_at: null,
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

const server = createServer((request, response) => {
  const send = (type, body) => {
    response.setHeader('Content-Type', type);
    response.end(body);
  };
  const html = (body) => send('text/html; charset=utf-8', body);
  const json = (data) =>
    send('application/json', JSON.stringify({ success: true, data }));
  const { pathname } = new URL(request.url, 'http://127.0.0.1');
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
        inputs: [detail],
        pending_count: 1,
        awaiting_agent_count: 0,
        next_cursor: null,
      });
    if (pathname === detailPath) return json(detail);
    if (pathname === contentPath) {
      response.setHeader('Content-Security-Policy', csp);
      return html(`<!doctype html><main>
        <p><a id="report" href="https://unused.invalid${previewPath}"><span>Open report</span></a></p>
        <p><a id="other-tab" href="/other-page" target="_blank">Open other tab</a></p>
        <p><a id="leave" href="${contentPath}?again=1">Leave Input</a></p>
        ${'<p>Report paragraph</p>'.repeat(80)}
        <p id="report-end">End of report</p>
        </main><script>${runtime}</script><script>
        addEventListener('message', event => {
          if (event.source !== parent || event.data?.type !== 'bc.input.init') return;
          const { protocol, bridge_id, input_id, version } = event.data;
          document.querySelector('main').dataset.ready = 'true';
          addEventListener('fixture-open', () => parent.postMessage({
            type: 'bc.input.open', protocol, bridge_id, input_id, version,
            url: ${JSON.stringify('https://unused.invalid' + previewPath + '.forged')},
          }, '*'), { once: true });
          addEventListener('fixture-propose', event => parent.postMessage({
            type: 'bc.input.propose', protocol, bridge_id, input_id, version,
            answer: event.detail,
          }, '*'));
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

async function verifyAnswerDock(browser, choiceCount) {
  const context = await browser.newContext({
    viewport: { width: 1440, height: 900 },
    hasTouch: true,
  });
  context.setDefaultTimeout(10000);
  try {
    const recommended =
      'Choice 1: a long label that can extend past the picker at narrow widths';
    const choices = Array.from({ length: choiceCount }, (_, index) => ({
      id: `choice-${index + 1}`,
      label:
        index === 0 ? `${recommended} (recommended)` : `Choice ${index + 1}`,
    }));
    const answers = Array.from({ length: 30 }, (_, index) => ({
      id: `answer-${index + 1}`,
      version: 1,
      created_at: timestamp,
      payload: { answer: { text: `Recorded answer ${index + 1}` } },
    }));
    await context.route(`${origin}${detailPath}`, (route) =>
      route.fulfill({
        json: {
          success: true,
          data: {
            ...detail,
            answers,
            version: {
              ...detail.version,
              contract: {
                ...detail.version.contract,
                choices,
                allow_text: true,
              },
            },
          },
        },
      })
    );
    let submission;
    await context.route(`${origin}${answerPath}`, (route) => {
      submission = route.request().postDataJSON();
      return route.fulfill({
        json: { success: true, data: { status: 'answered', sequence: 2 } },
      });
    });
    const page = await context.newPage();
    await page.goto(`${origin}/#input=${id}`);
    const dialog = page.getByRole('dialog');
    const dock = page.getByRole('region', { name: 'Your answer' });
    const viewer = page.frameLocator(`iframe[title="${title} sandbox viewer"]`);
    const report = viewer.frameLocator('iframe[title="Input page"]');
    const end = report.locator('#report-end');
    const picker = page.getByLabel('Your choice', { exact: true });
    const reply = page.getByRole('textbox', { name: 'Reply' });
    const submit = page.getByRole('button', { name: 'Submit and keep' });
    const snooze = dock.getByRole('button', { name: 'Snooze' });
    const history = dock.getByRole('button', { name: 'Answer history' });
    const controls = [
      picker,
      reply,
      dock.getByRole('button', { name: 'Submit and close' }),
      submit,
      snooze,
      history,
      dock.getByRole('button', { name: 'Input actions' }),
    ];
    await report.locator('main[data-ready="true"]').waitFor();
    await picker.waitFor();
    assert.equal(await picker.evaluate((element) => element.tagName), 'SELECT');
    assert.equal(await picker.locator('option').count(), choiceCount + 1);

    const assertFits = async (visibleControls = controls) => {
      const bounds = await dialog.boundingBox();
      const boxes = await Promise.all(
        visibleControls.map((control) => control.boundingBox())
      );
      for (const [index, box] of boxes.entries()) {
        assert.ok(box && box.width > 0 && box.height > 0);
        assert.ok(
          box.x >= bounds.x && box.x + box.width <= bounds.x + bounds.width
        );
        assert.ok(
          box.y >= bounds.y && box.y + box.height <= bounds.y + bounds.height
        );
        assert.ok(
          await visibleControls[index].evaluate((element) => {
            for (
              let parent = element.parentElement;
              parent;
              parent = parent.parentElement
            ) {
              if (
                parent.scrollHeight > parent.clientHeight &&
                getComputedStyle(parent).overflowY !== 'visible'
              )
                return false;
            }
            return true;
          }),
          'The answer controls fit without a scrolling parent'
        );
      }
      return boxes;
    };
    for (const [width, height] of [
      [1440, 900],
      [1280, 720],
      [390, 665],
    ]) {
      await page.setViewportSize({ width, height });
      const frameBox = await viewer.owner().boundingBox();
      assert.ok(
        frameBox.y + frameBox.height <= (await dock.boundingBox()).y,
        'Report is above the dock'
      );
      const before = await assertFits();
      await end.evaluate((element) => {
        const scroller = document.scrollingElement;
        scroller.scrollTop = 0;
        if (element.getBoundingClientRect().bottom <= innerHeight)
          throw new Error('The long report must begin below the fold');
        scroller.scrollTop = scroller.scrollHeight;
        if (
          scroller.scrollTop === 0 ||
          element.getBoundingClientRect().bottom > innerHeight
        )
          throw new Error('The report must scroll to its end inside its frame');
      });
      assert.deepEqual(await assertFits(), before);
    }

    const proposed = {
      choice_id: choices.at(-1).id,
      text: 'First line of the proposal.\nSecond line.\nThird line.\nLast line.',
    };
    const propose = () =>
      end.evaluate((_, answer) => {
        window.dispatchEvent(
          new CustomEvent('fixture-propose', { detail: answer })
        );
      }, proposed);
    const review = dock.getByRole('button', {
      name: /proposed.*page|review proposed answer/i,
    });
    await propose();
    await review.waitFor();
    assert.equal(
      await reply.inputValue(),
      '',
      'A proposal leaves an empty draft unchanged'
    );
    assert.equal(await picker.inputValue(), '');

    await reply.fill('My own draft');
    await assertFits([...controls, review]);
    await review.click();
    const proposalPanel = page.getByRole('dialog', {
      name: /proposed.*page|review proposed answer/i,
    });
    await proposalPanel.waitFor();
    assert.ok((await proposalPanel.textContent()).includes(proposed.text));
    assert.equal(await reply.inputValue(), 'My own draft');
    await proposalPanel
      .getByRole('button', { name: 'Use proposed answer' })
      .click();
    await proposalPanel.waitFor({ state: 'hidden' });
    await review.and(page.locator(':focus')).waitFor();
    assert.equal(await reply.inputValue(), proposed.text);
    await submit.click();
    await page.getByText('Answer saved', { exact: true }).waitFor();
    assert.deepEqual(submission.answer, proposed);

    assert.equal(
      await picker.locator('option').nth(1).textContent(),
      `Recommended: ${recommended}`
    );

    assert.ok((await picker.boundingBox()).height >= 44);
    await history.click();
    const historyPanel = page.getByRole('dialog', { name: 'Answer history' });
    const lastAnswer = historyPanel.getByText(
      answers.at(-1).payload.answer.text
    );
    await lastAnswer.scrollIntoViewIfNeeded();
    const historyBox = await historyPanel.boundingBox();
    const lastAnswerBox = await lastAnswer.boundingBox();
    assert.ok(lastAnswerBox.y >= historyBox.y);
    assert.ok(
      lastAnswerBox.y + lastAnswerBox.height <= historyBox.y + historyBox.height
    );
    assert.ok(await historyPanel.evaluate((element) => element.scrollTop > 0));
    await page.keyboard.press('Escape');
    await historyPanel.waitFor({ state: 'hidden' });
    await history.and(page.locator(':focus')).waitFor();

    await snooze.click();
    const schedule = page.getByLabel('Show at (UTC)');
    for (const field of [
      picker,
      reply,
      page.getByLabel('Priority'),
      schedule,
    ]) {
      assert.ok(
        await field.evaluate(
          (element) => parseFloat(getComputedStyle(element).fontSize) >= 16
        )
      );
    }
    await snooze.click();
    await schedule.waitFor({ state: 'hidden' });
    await page.setViewportSize({ width: 390, height: 250 });
    await page.waitForFunction(() => {
      const viewer = document.querySelector('[role="dialog"]');
      return viewer?.getBoundingClientRect().height === 250;
    });
    await propose();
    await review.waitFor();
    for (const control of [
      page.getByRole('button', { name: 'Close', exact: true }),
      page.getByLabel('Priority'),
      page.getByRole('button', { name: 'Refresh Input' }),
      review,
      ...controls,
    ]) {
      const reach = await control.evaluate((element) => {
        element.scrollIntoView({ block: 'center', behavior: 'instant' });
        const { left, top, right, bottom } = element.getBoundingClientRect();
        const target = document.elementFromPoint(
          (left + right) / 2,
          (top + bottom) / 2
        );
        return {
          top,
          bottom,
          height: innerHeight,
          hit: element.contains(target),
          target: target?.tagName,
        };
      });
      assert.ok(
        reach.top >= 0 && reach.bottom <= reach.height && reach.hit,
        `${control} is reachable by scrolling at 250 px: ${JSON.stringify(reach)}`
      );
    }
    await picker.selectOption(choices.at(-1).id);
    await picker.selectOption('');
    assert.equal(await picker.inputValue(), '');
    await picker.selectOption(choices.at(-1).id);
    await reply.fill('Synthetic reply');
    await submit.click();
    await page.getByText('Answer saved', { exact: true }).waitFor();
    assert.deepEqual(submission.answer, {
      choice_id: choices.at(-1).id,
      text: 'Synthetic reply',
    });
    assert.equal(submission.disposition, 'keep_open');
    console.log(
      `${browser.browserType().name()} answer dock: ${choiceCount} choices`
    );
  } finally {
    await context.close();
  }
}

try {
  for (const engine of [chromium, webkit]) {
    const browser = await engine.launch({
      // Keep each engine's native popup blocker active.
      ignoreDefaultArgs:
        engine === chromium ? ['--disable-popup-blocking'] : undefined,
    });
    try {
      for (const [name, viewport] of cases) {
        const observed = await verify(browser, viewport, false);
        assert.equal(observed, 'direct');
        await verify(browser, viewport, true);
        console.log(
          `${engine.name()} ${name}: ${observed}; forced block: fallback`
        );
      }
      for (const choiceCount of [2, 12]) {
        await verifyAnswerDock(browser, choiceCount);
      }
    } finally {
      await browser.close();
    }
  }
} finally {
  await new Promise((resolve) => server.close(resolve));
}
