import type { InputBridge } from './inputBridge';

export function inputImageQueue(): (
  request: () => Promise<void>
) => Promise<void> {
  let pending = Promise.resolve();
  return (request) => {
    pending = pending.then(request).catch(() => {});
    return pending;
  };
}

export function readInputImageRequest(
  data: unknown,
  bridge: InputBridge
): { index: number; src: string } | null {
  if (!bridge.valid || !data || typeof data !== 'object') return null;
  const value = data as Record<string, unknown>;
  if (
    value.type !== 'bc.input.image.request' ||
    value.protocol !== 1 ||
    value.bridge_id !== bridge.id ||
    value.input_id !== bridge.inputId ||
    value.version !== bridge.version ||
    typeof value.index !== 'number' ||
    !Number.isInteger(value.index) ||
    value.index < 0 ||
    value.index >= 2000 ||
    typeof value.src !== 'string' ||
    value.src.length > 8192
  )
    return null;
  return { index: value.index, src: value.src };
}

// Match the existing Input byte cap; images larger than this stay as alt text.
const MAX_IMAGE_BYTES = 256 * 1024;
const RASTER_TYPE = /^image\/(?:png|jpeg|gif|webp|avif|bmp|x-icon)$/;

export function inputImagePath(
  source: string,
  workspaceId: string,
  hostId: string | null,
  origin: string
): string | null {
  const root = `/api/workspaces/${workspaceId}/files/preview/`;
  let path = source;
  if (/^https?:\/\//.test(path)) {
    let url: URL;
    try {
      url = new URL(path);
    } catch {
      return null;
    }
    if (
      url.origin !== origin ||
      url.search ||
      url.hash ||
      url.username ||
      url.password
    )
      return null;
    path = url.pathname;
  }
  if (hostId && path.startsWith(`/api/host/${hostId}/`))
    path = '/api' + path.slice(`/api/host/${hostId}`.length);
  if (path.startsWith('.bettercoding-uploads/')) path = root + path;
  if (!path.startsWith(root)) return null;
  const parts = safeFileSegments(path.slice(root.length));
  if (!parts || !/\.(?:png|jpe?g|gif|webp|avif|bmp|ico)$/i.test(parts.at(-1)!))
    return null;
  return (
    `/api/workspaces/${workspaceId}/files/input-image/` +
    parts.map(encodeURIComponent).join('/')
  );
}

function safeFileSegments(path: string, preview = false): string[] | null {
  try {
    const parts = path.split('/').map(decodeURIComponent);
    return parts.some(
      (part) =>
        !part ||
        part === '.' ||
        part === '..' ||
        (preview ? /[\\/]/ : /[%\\/?#]/).test(part) ||
        Array.from(part).some((character) => character.charCodeAt(0) < 32)
    )
      ? null
      : parts;
  } catch {
    return null;
  }
}

export function inputPreviewPrefixes(
  workspaceId: string,
  hostId: string | null = null
): [string, string?] {
  const root = `/api/workspaces/${workspaceId}/files/preview/`;
  return hostId ? [root, `/api/host/${hostId}${root.slice(4)}`] : [root];
}

export function inputFileLinkUrl(
  source: unknown,
  workspaceId: string,
  hostId: string | null,
  origin: string
): string | null {
  if (typeof source !== 'string' || source.length > 8192) return null;
  // Read the unnormalized path: URL parsing removes dot segments.
  const match = /^https?:\/\/[^/@\\\s?#]+(\/[^\\?#]*)$/i.exec(source);
  if (
    !match ||
    Array.from(source).some((character) => character.charCodeAt(0) < 32)
  )
    return null;
  const [root, relayRoot] = inputPreviewPrefixes(workspaceId, hostId);
  const path = match[1];
  const prefix = relayRoot && path.startsWith(relayRoot) ? relayRoot : root;
  if (!path.startsWith(prefix)) return null;
  if (!prefix) return null;
  const parts = safeFileSegments(path.slice(prefix.length), true);
  if (!parts) return null;
  try {
    new URL(source);
    return (
      origin + (relayRoot ?? root) + parts.map(encodeURIComponent).join('/')
    );
  } catch {
    return null;
  }
}

export async function readInputImage(
  response: Response
): Promise<string | null> {
  const type = response.headers.get('content-type')?.split(';')[0].trim() ?? '';
  if (
    !response.ok ||
    response.redirected ||
    !RASTER_TYPE.test(type) ||
    !response.body
  )
    return null;
  const reader = response.body.getReader();
  let binary = '';
  try {
    let chunk = await reader.read();
    while (!chunk.done) {
      const value = chunk.value;
      if (binary.length + value.length > MAX_IMAGE_BYTES) return null;
      for (const byte of value) binary += String.fromCharCode(byte);
      chunk = await reader.read();
    }
    return `data:${type};base64,${btoa(binary)}`;
  } finally {
    await reader.cancel();
  }
}
