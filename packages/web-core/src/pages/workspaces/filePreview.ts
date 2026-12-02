/** Text and Markdown previews read at most this many bytes. */
export const PREVIEW_TEXT_BYTES = 1048576;

/** Sandbox tokens for HTML and SVG previews: scripts run in an opaque origin. */
export const PREVIEW_SANDBOX = 'allow-scripts';

const MARKDOWN = /\.(md|markdown)$/i;

export type FilePreviewKind =
  | 'markdown'
  | 'text'
  | 'sandbox'
  | 'image'
  | 'frame'
  | 'download';

export interface FilePreview {
  kind: FilePreviewKind;
  text?: string;
  truncated: boolean;
}

function previewKind(path: string, headers: Headers): FilePreviewKind {
  const type = (headers.get('content-type') ?? '').toLowerCase();
  if (
    /^\s*attachment/i.test(headers.get('content-disposition') ?? '') ||
    type.startsWith('font/')
  )
    return 'download';
  if (MARKDOWN.test(path)) return 'markdown';
  if (type.startsWith('text/html') || type.startsWith('image/svg+xml'))
    return 'sandbox';
  if (type.startsWith('text/') || type.startsWith('application/json'))
    return 'text';
  if (type.startsWith('image/')) return 'image';
  return 'frame';
}

/**
 * Drop a `#file` hash left by a reload or an earlier viewer, without adding
 * history. Setting an unchanged hash adds no entry, so Back would leave the page.
 */
export function clearStaleFileHash() {
  if (window.location.hash !== '#file') return;
  const url = new URL(window.location.href);
  url.hash = '';
  window.history.replaceState(window.history.state, '', url);
}

/**
 * Close the viewer by state first, then drop its `#file` history entry. A link
 * followed in a preview frame adds history entries, so Back alone may not
 * reach the `#file` entry.
 */
export function closeFileViewer(close: () => void) {
  close();
  if (window.location.hash === '#file') window.history.back();
}

/** Classify a ranged preview response and read its text when it shows inline. */
export async function readPreview(
  path: string,
  response: Response
): Promise<FilePreview> {
  const total = Number(
    /\/(\d+)\s*$/.exec(response.headers.get('content-range') ?? '')?.[1]
  );
  // The server answers a range request for an empty file with 416, or with
  // 206 and `bytes 0-0/0` plus a body that never arrives, so skip the body.
  if (response.status === 416 || total === 0) {
    // Chromium can reject this cancel with a network error; never wait on it.
    void response.body?.cancel().catch(() => {});
    return {
      kind: MARKDOWN.test(path) ? 'markdown' : 'text',
      text: '',
      truncated: false,
    };
  }
  if (!response.ok) {
    const body = (await response.json().catch(() => null)) as {
      message?: unknown;
    } | null;
    throw new Error(
      typeof body?.message === 'string' && body.message
        ? body.message
        : `HTTP ${response.status}`
    );
  }
  const kind = previewKind(path, response.headers);
  if (kind !== 'markdown' && kind !== 'text') {
    await response.body?.cancel();
    return { kind, truncated: false };
  }
  return {
    kind,
    text: await response.text(),
    truncated: total > PREVIEW_TEXT_BYTES,
  };
}
