import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  PREVIEW_SANDBOX,
  PREVIEW_TEXT_BYTES,
  clearStaleFileHash,
  closeFileViewer,
  readPreview,
} from './filePreview';

function preview(
  body: string | null,
  headers: Record<string, string>,
  status = 206
) {
  return new Response(body, { status, headers });
}

describe('readPreview', () => {
  it('shows an empty file when the range is not satisfiable', async () => {
    await expect(
      readPreview('notes/empty.md', preview('', {}, 416))
    ).resolves.toEqual({ kind: 'markdown', text: '', truncated: false });
    await expect(
      readPreview('empty.log', preview('', {}, 416))
    ).resolves.toEqual({ kind: 'text', text: '', truncated: false });
  });

  it('shows an empty file without reading a body that never ends', async () => {
    const body = new ReadableStream({
      cancel: () => Promise.reject(new TypeError('network error')),
    });
    const response = new Response(body, {
      status: 206,
      headers: { 'Content-Range': 'bytes 0-0/0' },
    });
    await expect(readPreview('empty.md', response)).resolves.toEqual({
      kind: 'markdown',
      text: '',
      truncated: false,
    });
    expect(response.bodyUsed).toBe(true);
  });

  it('throws the server message or the HTTP status', async () => {
    await expect(
      readPreview(
        'gone.txt',
        preview(
          JSON.stringify({ success: false, message: 'File not found' }),
          { 'Content-Type': 'application/json' },
          404
        )
      )
    ).rejects.toThrow('File not found');
    await expect(
      readPreview('broken.txt', preview('upstream down', {}, 502))
    ).rejects.toThrow('HTTP 502');
  });

  it('offers a download for attachments and fonts', async () => {
    const attachment = preview('binary', {
      'Content-Type': 'application/octet-stream',
      'Content-Disposition': "attachment; filename*=UTF-8''data.bin",
    });
    await expect(readPreview('data.bin', attachment)).resolves.toEqual({
      kind: 'download',
      truncated: false,
    });
    expect(attachment.bodyUsed).toBe(true);
    const font = preview('font', {
      'Content-Type': 'font/woff2',
      'Content-Disposition': "inline; filename*=UTF-8''face.woff2",
    });
    await expect(readPreview('face.woff2', font)).resolves.toEqual({
      kind: 'download',
      truncated: false,
    });
    expect(font.bodyUsed).toBe(true);
  });

  it('reads Markdown as text and flags a file over the limit', async () => {
    await expect(
      readPreview(
        'docs/README.MARKDOWN',
        preview('# Title', {
          'Content-Type': 'text/plain; charset=utf-8',
          'Content-Range': `bytes 0-${PREVIEW_TEXT_BYTES - 1}/${PREVIEW_TEXT_BYTES + 1}`,
        })
      )
    ).resolves.toEqual({ kind: 'markdown', text: '# Title', truncated: true });
  });

  it('sandboxes HTML and SVG', async () => {
    for (const [path, type] of [
      ['site/index.html', 'text/html; charset=utf-8'],
      ['logo.svg', 'image/svg+xml'],
    ]) {
      const response = preview('<svg/>', { 'Content-Type': type });
      await expect(readPreview(path, response)).resolves.toEqual({
        kind: 'sandbox',
        truncated: false,
      });
      expect(response.bodyUsed).toBe(true);
    }
  });

  it('reads other text and JSON in full up to the limit', async () => {
    await expect(
      readPreview(
        'src/main.rs',
        preview('fn main() {}', {
          'Content-Type': 'text/plain; charset=utf-8',
          'Content-Range': `bytes 0-11/12`,
        })
      )
    ).resolves.toEqual({
      kind: 'text',
      text: 'fn main() {}',
      truncated: false,
    });
    await expect(
      readPreview(
        'package.json',
        preview('{}', {
          'Content-Type': 'application/json',
          'Content-Range': `bytes 0-${PREVIEW_TEXT_BYTES - 1}/${PREVIEW_TEXT_BYTES}`,
        })
      )
    ).resolves.toEqual({ kind: 'text', text: '{}', truncated: false });
  });

  it('shows raster images as images', async () => {
    const response = preview('png', { 'Content-Type': 'image/png' });
    await expect(readPreview('shot.png', response)).resolves.toEqual({
      kind: 'image',
      truncated: false,
    });
    expect(response.bodyUsed).toBe(true);
  });

  it('frames every other inline type', async () => {
    const response = preview('%PDF', { 'Content-Type': 'application/pdf' });
    await expect(readPreview('report.pdf', response)).resolves.toEqual({
      kind: 'frame',
      truncated: false,
    });
    expect(response.bodyUsed).toBe(true);
  });
});

describe('PREVIEW_SANDBOX', () => {
  it('lets HTML and SVG run scripts only, in an opaque origin', () => {
    expect(PREVIEW_SANDBOX).toBe('allow-scripts');
  });
});

function stubWindow(href: string) {
  const replaceState = vi.fn();
  const back = vi.fn();
  const state = { router: 1 };
  vi.stubGlobal('window', {
    location: { href, hash: new URL(href).hash },
    history: { state, replaceState, back },
  });
  return { replaceState, back, state };
}

describe('closeFileViewer', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('closes by state, then drops the #file history entry', () => {
    const { back } = stubWindow('http://localhost/workspaces/w#file');
    const close = vi.fn();
    closeFileViewer(close);
    expect(close).toHaveBeenCalledOnce();
    expect(back).toHaveBeenCalledOnce();
    expect(close.mock.invocationCallOrder[0]).toBeLessThan(
      back.mock.invocationCallOrder[0]
    );
  });

  it('closes without going back when the #file entry is gone', () => {
    const { back } = stubWindow('http://localhost/workspaces/w');
    const close = vi.fn();
    closeFileViewer(close);
    expect(close).toHaveBeenCalledOnce();
    expect(back).not.toHaveBeenCalled();
  });
});

describe('clearStaleFileHash', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('drops a stale #file hash and keeps the history state', () => {
    const { replaceState, state } = stubWindow(
      'http://localhost/workspaces/w?tab=files#file'
    );
    clearStaleFileHash();
    expect(replaceState).toHaveBeenCalledOnce();
    const [savedState, , url] = replaceState.mock.calls[0];
    expect(savedState).toBe(state);
    expect(String(url)).toBe('http://localhost/workspaces/w?tab=files');
  });

  it('leaves any other hash alone', () => {
    const { replaceState } = stubWindow(
      'http://localhost/workspaces/w#input=1'
    );
    clearStaleFileHash();
    expect(replaceState).not.toHaveBeenCalled();
  });
});
