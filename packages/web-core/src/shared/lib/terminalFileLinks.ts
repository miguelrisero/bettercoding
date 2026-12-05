import type { ILink, ILinkProvider, Terminal } from '@xterm/xterm';
import { getTerminalMobileState } from './terminalMobileState';
import { touchToCell } from './terminalTouchSelection';
import {
  requestWorkspaceFilePreview,
  type WorkspaceFileScope,
} from './workspaceFilePreviewRequest';

export interface TerminalFileLinkScope extends WorkspaceFileScope {
  root: string | null;
  openFile: (path: string) => void;
}

export function registerTerminalFileLinks(
  terminal: Terminal,
  getScope: () => TerminalFileLinkScope | undefined
) {
  // shortcut: xterm 5.5 retains the hover cell on leave; remove this when xterm resets it.
  const { linkifier } =
    (
      terminal as unknown as {
        _core?: {
          linkifier?: { _lastBufferCell?: unknown; _activeLine: number };
        };
      }
    )._core ?? {};
  terminal.element
    ?.querySelector('.xterm-screen')
    ?.addEventListener('mouseleave', () => {
      if (!linkifier || !('_lastBufferCell' in linkifier)) return;
      linkifier._lastBufferCell = undefined;
      linkifier._activeLine = -1;
    });
  const provider = createTerminalFileLinkProvider(terminal, getScope);
  terminal.registerLinkProvider(provider);
  return provider.isFileLinkPress;
}

function relativeFilePath(text: string, root: string): string | undefined {
  // shortcut: recognize unescaped path tokens; add quoting rules if paths with spaces are needed.
  if (!/^[\p{L}\p{M}\p{N}_.@%+~/-]+$/u.test(text)) return;
  if (!/[/.]/.test(text)) return;
  if (text.startsWith('~/') || text.endsWith('/')) return;

  const prefix = `${root.replace(/\/+$/, '')}/`;
  if (text.startsWith('/') && !text.startsWith(prefix)) return;
  const parts = (text.startsWith('/') ? text.slice(prefix.length) : text).split(
    '/'
  );
  if (parts.includes('..') || parts.at(-1) === '.') return;
  return parts.filter((part) => part && part !== '.').join('/') || undefined;
}

function readWrappedLine(terminal: Terminal, y: number) {
  const buffer = terminal.buffer.active;
  if (!buffer.getLine(y - 1)) return;
  let first = y - 1;
  let last = first;
  // shortcut: skip oversized logical lines, use token-local scanning if needed.
  const maxRows = Math.max(1, Math.ceil(8192 / terminal.cols));
  while (buffer.getLine(first)?.isWrapped) {
    if (first === 0 || last - --first >= maxRows) return;
  }
  while (buffer.getLine(last + 1)?.isWrapped) {
    if (++last - first >= maxRows) return;
  }

  let text = '';
  type Position = ILink['range']['start'];
  const starts: Position[] = [];
  const ends: Position[] = [];
  const cell = buffer.getNullCell();
  for (let row = first; row <= last; row++) {
    const line = buffer.getLine(row)!;
    // xterm leaves a null cell when a wide glyph wraps before the last column.
    const nextIsWide =
      row < last &&
      buffer
        .getLine(row + 1)
        ?.getCell(0)
        ?.getWidth() === 2;
    for (let x = 0; x < terminal.cols; x++) {
      if (!line.getCell(x, cell)) break;
      const width = cell.getWidth();
      if (width === 0) continue;
      const chars = cell.getChars();
      if (!chars && x === terminal.cols - 1 && nextIsWide) break;
      starts[text.length] = { x: x + 1, y: row + 1 };
      text += chars || ' ';
      ends[text.length] = { x: x + width, y: row + 1 };
    }
  }
  return { text, starts, ends };
}

export function createTerminalFileLinkProvider(
  terminal: Terminal,
  getScope: () => TerminalFileLinkScope | undefined
): ILinkProvider & { isFileLinkPress: () => boolean } {
  let hovered:
    | { scope: TerminalFileLinkScope; range: ILink['range'] }
    | undefined;
  let press: MouseEvent | undefined;
  let dragged = false;
  let dragRelease: MouseEvent | undefined;
  // Allow three CSS pixels of click jitter, even at a cell boundary.
  const moved = (event: MouseEvent) =>
    press &&
    Math.hypot(event.clientX - press.clientX, event.clientY - press.clientY) >
      3;
  const capture = { capture: true, passive: true };
  const element = terminal.element;
  element?.addEventListener(
    'mousedown',
    (event) => {
      if (event.button !== 0) return;
      press = event;
      dragged = false;
    },
    capture
  );
  element?.addEventListener(
    'mousemove',
    (event) => {
      if (event.buttons & 1 && moved(event)) dragged = true;
    },
    capture
  );
  // xterm activates links on mouseup, even during terminal mouse reporting.
  element?.addEventListener(
    'mouseup',
    (event) => {
      if (event.button !== 0) return;
      dragRelease = dragged || moved(event) ? event : undefined;
      press = undefined;
      dragged = false;
    },
    capture
  );

  const canUseLink = (scope: TerminalFileLinkScope, event: MouseEvent) =>
    event.button === 0 &&
    !event.altKey &&
    !event.ctrlKey &&
    !event.metaKey &&
    !event.shiftKey &&
    !terminal.hasSelection() &&
    !getTerminalMobileState(terminal).selectMode &&
    scope === getScope();
  let latestRequest = 0;
  return {
    isFileLinkPress() {
      // xterm focuses inside mousedown; currentTarget clears when dispatch ends.
      if (
        !press ||
        press.currentTarget !== element ||
        !hovered ||
        !canUseLink(hovered.scope, press)
      ) {
        return false;
      }
      const buffer = terminal.buffer.active;
      if (buffer.viewportY === buffer.baseY) return false;

      const rect = element
        ?.querySelector('.xterm-screen')
        ?.getBoundingClientRect();
      const { clientX, clientY } = press;
      if (
        !rect ||
        clientX < rect.left ||
        clientX >= rect.right ||
        clientY < rect.top ||
        clientY >= rect.bottom
      ) {
        return false;
      }
      const cell = touchToCell(
        clientX,
        clientY,
        rect,
        terminal.cols,
        terminal.rows
      );
      if (!cell) return false;
      const { start, end } = hovered.range;
      const y = cell.row + buffer.viewportY + 1;
      const x = cell.col + 1;
      return (
        (y > start.y || (y === start.y && x >= start.x)) &&
        (y < end.y || (y === end.y && x <= end.x))
      );
    },
    provideLinks(y, callback) {
      const scope = getScope();
      const root = scope?.root;
      const line = root && readWrappedLine(terminal, y);
      if (!scope || !root || !line) {
        callback(undefined);
        return;
      }

      const links: ILink[] = [];
      for (const match of line.text.matchAll(/[^\s"'`<>()\[\]{},;]+/g)) {
        const [text] = match;
        const path = relativeFilePath(text, root);
        const start = line.starts[match.index];
        const end = line.ends[match.index + text.length];
        if (!path || !start || !end || start.y > y || end.y < y) continue;

        const range = { start, end };
        links.push({
          text,
          range,
          hover: () => (hovered = { scope, range }),
          leave: () => {
            if (hovered?.range === range) hovered = undefined;
          },
          activate: async (event) => {
            if (
              event === dragRelease ||
              event.defaultPrevented ||
              !canUseLink(scope, event)
            )
              return;

            const request = ++latestRequest;
            try {
              const response = await requestWorkspaceFilePreview(scope, path, {
                method: 'HEAD',
              });
              if (
                response.status === 200 &&
                !response.redirected &&
                request === latestRequest &&
                scope === getScope()
              ) {
                scope.openFile(path);
              }
            } catch {
              // A file that cannot be read stays closed.
            }
          },
        });
      }
      callback(links.length ? links : undefined);
    },
  };
}
