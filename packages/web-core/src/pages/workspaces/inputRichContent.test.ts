import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { describe, expect, it } from 'vitest';
import {
  inputFileLinkUrl,
  inputImagePath,
  inputPreviewPrefixes,
  readInputImage,
  readInputImageRequest,
  readInputOpenUrl,
  inputImageQueue,
} from './inputRichContent';

const origin = 'https://app.test';
const route = '/api/workspaces/w/files/preview/';
const safeRoute = '/api/workspaces/w/files/input-image/';

describe('Input image boundary', () => {
  it('serializes image transport requests and continues after rejection', async () => {
    const enqueue = inputImageQueue();
    let release!: () => void;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    const order: number[] = [];
    const first = enqueue(async () => {
      order.push(1);
      await gate;
      throw new Error('unavailable');
    });
    const second = enqueue(async () => {
      order.push(2);
    });
    await Promise.resolve();
    expect(order).toEqual([1]);
    release();
    await Promise.all([first, second]);
    expect(order).toEqual([1, 2]);
  });
  it('requires the current bridge and bounded image index before requesting bytes', () => {
    const bridge = { id: 'b', inputId: 'i', version: 1, valid: true, loads: 1 };
    const data = {
      type: 'bc.input.image.request',
      protocol: 1,
      bridge_id: 'b',
      input_id: 'i',
      version: 1,
      index: 0,
      src: '.bettercoding-uploads/a.png',
    };
    expect(readInputImageRequest(data, bridge)).toEqual({
      index: 0,
      src: '.bettercoding-uploads/a.png',
    });
    for (const invalid of [
      { ...data, bridge_id: 'old' },
      { ...data, version: 2 },
      { ...data, index: -1 },
      { ...data, index: 2000 },
      { ...data, src: {} },
    ])
      expect(readInputImageRequest(invalid, bridge)).toBeNull();
    expect(readInputImageRequest(data, { ...bridge, valid: false })).toBeNull();
  });
  it('accepts current workspace file links and upload paths', () => {
    expect(
      inputImagePath(`${origin}${route}diagram.png`, 'w', null, origin)
    ).toBe(`${safeRoute}diagram.png`);
    expect(
      inputImagePath('.bettercoding-uploads/a b.png', 'w', null, origin)
    ).toBe(`${safeRoute}.bettercoding-uploads/a%20b.png`);
    expect(
      inputImagePath(
        '/api/host/h/workspaces/w/files/preview/a.png',
        'w',
        'h',
        origin
      )
    ).toBe(`${safeRoute}a.png`);
  });
  it.each([
    'https://evil.test/api/workspaces/w/files/preview/a.png',
    '/api/workspaces/other/files/preview/a.png',
    '/api/host/other/workspaces/w/files/preview/a.png',
    '/api/workspaces/w/files/preview/%2e%2e/secret.png',
    '/api/workspaces/w/files/preview/%252e%252e/secret.png',
    '/api/workspaces/w/files/preview/a%2fb.png',
    '/api/workspaces/w/files/preview/a.svg',
    '/api/workspaces/w/files/preview/a.png?redirect=1',
    'https://[invalid',
    'javascript:alert(1)',
    'data:image/svg+xml,<svg onload="alert(1)"/>',
    '//evil.test/a.png',
  ])('rejects unsafe image source %s', (source) => {
    expect(inputImagePath(source, 'w', 'h', origin)).toBeNull();
  });
  it('returns only bounded raster data and rejects redirects or active MIME', async () => {
    expect(
      await readInputImage(
        new Response(new Uint8Array([137, 80, 78, 71]), {
          headers: { 'content-type': 'image/png' },
        })
      )
    ).toBe('data:image/png;base64,iVBORw==');
    expect(
      await readInputImage(
        new Response('<svg/>', {
          headers: { 'content-type': 'image/svg+xml' },
        })
      )
    ).toBeNull();
    expect(
      await readInputImage(
        new Response('x'.repeat(256 * 1024 + 1), {
          headers: { 'content-type': 'image/png' },
        })
      )
    ).toBeNull();
    expect(
      await readInputImage(new Response(null, { status: 302 }))
    ).toBeNull();
  });
});

describe('Input file link boundary', () => {
  it('rejects a lone surrogate in both file selectors', () => {
    expect(
      inputImagePath('.bettercoding-uploads/\uD800.png', 'w', null, origin)
    ).toBeNull();
    expect(
      inputFileLinkUrl(`${origin}${route}\uD800.png`, 'w', null, origin)
    ).toBeNull();
  });

  it('reads an open URL only from the current bridge', () => {
    const bridge = { id: 'b', inputId: 'i', version: 1, valid: true, loads: 1 };
    const data = {
      type: 'bc.input.open',
      protocol: 1,
      bridge_id: 'b',
      input_id: 'i',
      version: 1,
      url: `${origin}${route}report.html`,
    };
    expect(readInputOpenUrl(data, bridge)).toBe(data.url);
    for (const invalid of [
      { ...data, type: 'bc.input.image.request' },
      { ...data, protocol: 2 },
      { ...data, bridge_id: 'old' },
      { ...data, input_id: 'other' },
      { ...data, version: 2 },
      { ...data, url: 1 },
    ])
      expect(readInputOpenUrl(invalid, bridge)).toBeNull();
    expect(readInputOpenUrl(data, { ...bridge, valid: false })).toBeNull();
  });
  it('rebuilds a local preview link on the current origin', () => {
    expect(
      inputFileLinkUrl(
        `https://another.test${route}report.html`,
        'w',
        null,
        origin
      )
    ).toBe(`${origin}${route}report.html`);
  });

  it('rejects a wire URL with an unescaped tab', () => {
    expect(
      inputFileLinkUrl(`${origin}${route}report\t.html`, 'w', 'h', origin)
    ).toBeNull();
  });
});

// Execute the exact trusted script appended by the backend. DOM stand-ins keep
// this suite allocation-free; the browser suite verifies Mermaid SVG layout.
function runtime(blocks: string[], source = '') {
  const listeners: Record<string, (event: unknown) => void> = {};
  const images: {
    src: string;
    getAttribute: (name: string) => string;
    removeAttribute: (name: string) => void;
  }[] = [];
  const nodes = blocks.map((textContent) => ({
    textContent,
    dataset: {},
    innerHTML: '',
    setAttribute() {},
    matches() {
      return !textContent.startsWith('```');
    },
    replaceChildren(value: unknown) {
      this.innerHTML = String(value);
    },
  }));
  const messages: unknown[] = [];
  const parent = {
    postMessage(data: unknown) {
      messages.push(data);
    },
  };
  const doc = {
    baseURI: 'https://app.test/api/workspaces/w/inputs/i/versions/1/content',
    querySelectorAll(selector: string) {
      return selector === 'img' ? images : nodes;
    },
    createElement() {
      return { textContent: '' };
    },
    head: { append() {} },
  };
  const mermaid = {
    initialize() {},
    async render(_id: string, chart: string) {
      if (chart === 'broken') throw new Error('parse error');
      return { svg: '<svg>diagram</svg>' };
    },
  };
  const code = readFileSync(
    new URL(
      '../../../../../crates/server/src/routes/workspaces/input-rich-content.js',
      import.meta.url
    ),
    'utf8'
  );
  runInNewContext(code, {
    window: {
      addEventListener(type: string, fn: (event: unknown) => void) {
        listeners[type] = fn;
      },
    },
    document: doc,
    parent,
    mermaid,
    URL,
  });
  const init = {
    type: 'bc.input.init',
    protocol: 1,
    bridge_id: 'b',
    input_id: 'i',
    version: 1,
    mermaid_source: source,
  };
  return { nodes, listeners, parent, init, images, messages };
}

describe('trusted Input rich content runtime', () => {
  it.each([
    ['click', 0, route],
    ['auxclick', 1, '/api/host/h/workspaces/w/files/preview/'],
  ])('opens a preview on %s with button %i at %s', (type, button, prefix) => {
    const page = runtime([]);
    page.listeners.message({
      source: page.parent,
      data: { ...page.init, preview_prefixes: [prefix] },
    });
    const url = `${origin}${prefix}Q1%23draft%3F100%25.html`;
    let prevented = false;
    page.listeners[type]({
      type,
      isTrusted: true,
      button,
      target: { closest: () => ({ getAttribute: () => url }) },
      preventDefault: () => {
        prevented = true;
      },
    });
    expect(prevented).toBe(true);
    expect(page.messages).toEqual([
      {
        type: 'bc.input.open',
        protocol: 1,
        bridge_id: 'b',
        input_id: 'i',
        version: 1,
        url,
      },
    ]);
  });

  const relayRoute = '/api/host/h/workspaces/w/files/preview/';
  const report = `${origin}${route}report.html`;
  const maxUrl =
    origin + route + 'a'.repeat(8192 - origin.length - route.length);
  const links: [href: string, file: string | null, wireUrl?: string][] = [
    [`${origin}${route}folder/a%20b.html`, 'folder/a%20b.html'],
    [`https://another.test${route}report.html`, 'report.html'],
    [`http://relay.test${relayRoute}report.html`, 'report.html'],
    [`https://files.test${route}Q1%23draft.html`, 'Q1%23draft.html'],
    [`https://files.test${route}a%3Fb.html`, 'a%3Fb.html'],
    [`https://files.test${route}100%25.html`, '100%25.html'],
    [` ${report}`, 'report.html', report],
    [`\u0000\r\n${origin}${route}re\tport.html `, 'report.html', report],
    [`${route}report.html`, 'report.html', report],
    [maxUrl, maxUrl.slice(origin.length + route.length)],
    [`${maxUrl}a`, null],
    [
      'https://another.test/api/workspaces/other/files/preview/report.html',
      null,
    ],
    [
      'https://relay.test/api/host/other/workspaces/w/files/preview/report.html',
      null,
    ],
    [`${origin}${route}folder/../report.html`, null],
    [`${origin}${route}folder/%2e%2e/report.html`, null],
    [`${origin}${route}folder//report.html`, null],
    [`${origin}${route}a%00b.html`, null],
    [`${origin}${route}a%2Fb.html`, null],
    [`${origin}${route}a%5Cb.html`, null],
    [`${origin}${route}\uD800.png`, null],
    [`https://user:secret@app.test${route}report.html`, null],
    [`https://@app.test${route}report.html`, null],
    [`${report}?x=1`, null],
    [`${report}?`, null],
    [`${report}#section`, null],
    [`${report}#`, null],
    [`${origin}${route}`, null],
    ['javascript:void(0)', null],
    ['data:text/plain,report', null],
    [`${origin}/plain.html`, null],
    [`${origin}/api/workspaces/w/files/input-image/a.png`, null],
  ];

  it.each(links)(
    'agrees with the parent for URL case %#',
    (href, file, wireUrl) => {
      const page = runtime([]);
      page.listeners.message({
        source: page.parent,
        data: {
          ...page.init,
          preview_prefixes: inputPreviewPrefixes('w', 'h'),
        },
      });
      let prevented = false;
      page.listeners.click({
        type: 'click',
        isTrusted: true,
        button: 0,
        target: { closest: () => ({ getAttribute: () => href }) },
        preventDefault: () => {
          prevented = true;
        },
      });
      const url = wireUrl ?? href;
      const destination = inputFileLinkUrl(url, 'w', 'h', origin);
      expect(destination).toBe(
        file === null ? null : origin + relayRoute + file
      );
      expect(prevented).toBe(destination !== null);
      expect(page.messages).toEqual(
        prevented
          ? [
              {
                type: 'bc.input.open',
                protocol: 1,
                bridge_id: 'b',
                input_id: 'i',
                version: 1,
                url,
              },
            ]
          : []
      );
    }
  );

  it('keeps default navigation without preview prefixes', () => {
    const page = runtime([]);
    page.listeners.message({
      source: page.parent,
      data: { ...page.init, preview_prefixes: [] },
    });
    page.listeners.click({
      type: 'click',
      isTrusted: true,
      button: 0,
      target: { closest: () => ({ getAttribute: () => report }) },
      preventDefault: () => {
        throw new Error('Default click must remain intact');
      },
    });
    expect(page.messages).toHaveLength(0);
  });
  it('renders HTML and fenced Mermaid blocks while preserving malformed source', async () => {
    const page = runtime([
      'flowchart TD\nA-->B',
      '```mermaid\nsequenceDiagram\nA->>B: Hi\n```',
      'broken',
    ]);
    page.listeners.message({ source: page.parent, data: page.init });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(page.nodes[0].innerHTML).toBe('<svg>diagram</svg>');
    expect(page.nodes[1].innerHTML).toBe('<svg>diagram</svg>');
    expect(page.nodes[2].textContent).toBe('broken');
    expect(page.nodes[2].innerHTML).toBe('');
  });
  it('keeps raster data images and removes active image sources', async () => {
    const page = runtime([]);
    for (const src of [
      'data:image/png;base64,iVBORw==',
      'data:image/svg+xml,<svg onload="alert(1)"/>',
      'javascript:alert(1)',
    ]) {
      page.images.push({
        src,
        getAttribute() {
          return src;
        },
        removeAttribute(name) {
          if (name === 'src') this.src = '';
        },
      });
    }
    page.listeners.message({ source: page.parent, data: page.init });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(page.images.map((image) => image.src)).toEqual([
      'data:image/png;base64,iVBORw==',
      '',
      '',
    ]);
    page.listeners.message({
      source: page.parent,
      data: {
        ...page.init,
        type: 'bc.input.image',
        index: 1,
        src: 'javascript:alert(1)',
      },
    });
    expect(page.images[1].src).toBe('');
  });
  it('ignores initialization from any source other than the embedding parent', async () => {
    const page = runtime(['flowchart TD\nA-->B']);
    page.listeners.message({ source: {}, data: page.init });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(page.nodes[0].innerHTML).toBe('');
  });
});
