import type { ILink, ILinkProvider, Terminal } from '@xterm/xterm';
import { isTouchDevice } from '@/shared/hooks/useIsMobile';
import { getTerminalMobileState } from './terminalMobileState';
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
  // shortcut: xterm 5.5 internals, replace with public link hit and mouse-scroll hooks when available.
  const { linkifier, _mouseService, coreMouseService } =
    (
      terminal as unknown as {
        _core?: {
          linkifier?: { _lastBufferCell?: unknown; _activeLine: number };
          _mouseService?: {
            getCoords(
              event: MouseEvent,
              element: Element,
              cols: number,
              rows: number
            ): [number, number] | undefined;
          };
          coreMouseService?: {
            triggerMouseEvent(event: {
              button: number;
              action: number;
            }): boolean;
          };
        };
      }
    )._core ?? {};
  const screen = terminal.element?.querySelector('.xterm-screen');
  screen?.addEventListener('mouseleave', () => {
    if (!linkifier || !('_lastBufferCell' in linkifier)) return;
    linkifier._lastBufferCell = undefined;
    linkifier._activeLine = -1;
  });
  const provider = createTerminalFileLinkProvider(
    terminal,
    getScope,
    isTouchDevice()
      ? (event) => {
          if (!screen || !event.composedPath().includes(screen)) return;
          const { left, right, top, bottom } = screen.getBoundingClientRect();
          const { clientX, clientY } = event;
          if (
            clientX < left ||
            clientX > right ||
            clientY < top ||
            clientY > bottom
          )
            return;
          return _mouseService?.getCoords(
            event,
            screen,
            terminal.cols,
            terminal.rows
          );
        }
      : undefined
  );
  terminal.registerLinkProvider(provider);

  if (isTouchDevice() && coreMouseService) {
    const trigger = coreMouseService.triggerMouseEvent;
    coreMouseService.triggerMouseEvent = function (event) {
      // Keep the report and skip its scroll during a file tap in scrollback.
      if (!provider.isFileLinkMouseReport(event.button, event.action)) {
        return trigger.call(this, event);
      }
      const scroll = terminal.options.scrollOnUserInput;
      terminal.options.scrollOnUserInput = false;
      try {
        return trigger.call(this, event);
      } finally {
        terminal.options.scrollOnUserInput = scroll;
      }
    };
  }
  return provider;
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

type FileLink = Pick<ILink, 'text' | 'range'> & { path: string };

function* readFileLinks(
  terminal: Terminal,
  y: number,
  root: string
): Generator<FileLink> {
  const line = readWrappedLine(terminal, y);
  if (!line) return;
  for (const match of line.text.matchAll(/[^\s"'`<>()\[\]{},;]+/g)) {
    const [text] = match;
    const path = relativeFilePath(text, root);
    const start = line.starts[match.index];
    const end = line.ends[match.index + text.length];
    if (path && start && end && start.y <= y && y <= end.y) {
      yield { text, path, range: { start, end } };
    }
  }
}

export function createTerminalFileLinkProvider(
  terminal: Terminal,
  getScope: () => TerminalFileLinkScope | undefined,
  getCoords?: (event: MouseEvent) => [number, number] | undefined
): ILinkProvider & {
  isFileLinkPress: () => boolean;
  isFileLinkMouseReport: (button: number, action: number) => boolean;
  isPlainRelease: (event: MouseEvent) => boolean;
} {
  let hovered: { scope: TerminalFileLinkScope; link: FileLink } | undefined;
  let press: MouseEvent | undefined;
  let touchEnd: TouchEvent | undefined;
  let tapMotion: MouseEvent | undefined;
  let filePress: typeof hovered;
  let dragged = false;
  let release:
    | {
        event: MouseEvent;
        dragged: boolean;
        filePress: typeof hovered;
        fileHit: boolean;
        plainHit: boolean;
      }
    | undefined;
  const canUseLink = (scope: TerminalFileLinkScope, event: MouseEvent) =>
    event.button === 0 &&
    !event.altKey &&
    !event.ctrlKey &&
    !event.metaKey &&
    !event.shiftKey &&
    !terminal.hasSelection() &&
    !getTerminalMobileState(terminal).selectMode &&
    scope === getScope();
  const matchesBuffer = (link: FileLink, scope: TerminalFileLinkScope) => {
    if (!scope.root) return false;
    const { start, end } = link.range;
    for (const candidate of readFileLinks(terminal, start.y, scope.root)) {
      if (
        candidate.text === link.text &&
        candidate.path === link.path &&
        candidate.range.start.x === start.x &&
        candidate.range.start.y === start.y &&
        candidate.range.end.x === end.x &&
        candidate.range.end.y === end.y
      )
        return true;
    }
    return false;
  };
  const isLinkHit = (
    { scope, link }: NonNullable<typeof hovered>,
    event: MouseEvent
  ) => {
    if (!canUseLink(scope, event)) return false;
    const coords = getCoords?.(event);
    if (!coords) return false;
    const [x, row] = coords;
    const y = row + terminal.buffer.active.viewportY;
    const { start, end } = link.range;
    return (
      (y > start.y || (y === start.y && x >= start.x)) &&
      (y < end.y || (y === end.y && x <= end.x)) &&
      matchesBuffer(link, scope)
    );
  };
  const scrollbackLinkHit = (event: MouseEvent) => {
    const buffer = terminal.buffer.active;
    return hovered &&
      buffer.viewportY !== buffer.baseY &&
      isLinkHit(hovered, event)
      ? hovered
      : undefined;
  };
  const isFileLinkPress = () =>
    filePress !== undefined && press?.currentTarget === element;
  // Allow three CSS pixels of click jitter, even at a cell boundary.
  type Point = Pick<MouseEvent, 'clientX' | 'clientY'>;
  const moved = (from: Point, to: Point) =>
    Math.hypot(to.clientX - from.clientX, to.clientY - from.clientY) > 3;
  const capture = { capture: true, passive: true };
  const element = terminal.element;
  if (getCoords && element) {
    const clearTouchEnd = () => (touchEnd = undefined);
    element.addEventListener('touchstart', clearTouchEnd, capture);
    element.addEventListener('touchcancel', clearTouchEnd, capture);
    element.addEventListener(
      'touchend',
      (event) => {
        touchEnd =
          terminal.modes.mouseTrackingMode === 'any' &&
          event.touches.length === 0 &&
          event.changedTouches.length === 1
            ? event
            : undefined;
      },
      capture
    );
    element.addEventListener(
      'pointermove',
      (event) => {
        // WebKit's compatibility mousemove has no preceding mouse pointermove.
        if (event.pointerType !== 'touch') clearTouchEnd();
      },
      capture
    );
  }
  element?.addEventListener(
    'mousedown',
    (event) => {
      touchEnd = undefined;
      if (event.button !== 0) return;
      press = event;
      dragged = false;
      filePress = scrollbackLinkHit(event);
    },
    capture
  );
  element?.addEventListener(
    'mousemove',
    (event) => {
      if (event.buttons & 1 && press && moved(press, event)) dragged = true;
      tapMotion =
        touchEnd &&
        !touchEnd.defaultPrevented &&
        event.isTrusted &&
        !event.buttons &&
        !moved(touchEnd.changedTouches[0], event)
          ? event
          : undefined;
      touchEnd = undefined;
    },
    capture
  );
  // xterm activates links on mouseup, even during terminal mouse reporting.
  element?.addEventListener(
    'mouseup',
    (event) => {
      if (event.button !== 0) return;
      const isDrag = dragged || Boolean(press && moved(press, event));
      release = {
        event,
        dragged: isDrag,
        filePress,
        fileHit: Boolean(!isDrag && filePress && isLinkHit(filePress, event)),
        plainHit: Boolean(press && !isDrag && !filePress && getCoords?.(event)),
      };
      press = undefined;
      filePress = undefined;
      dragged = false;
    },
    capture
  );

  let latestRequest = 0;
  return {
    isFileLinkPress,
    isFileLinkMouseReport: (button, action) => {
      // xterm 5.5: NONE = 3, MOVE = 32, DOWN = 1, UP = 0.
      if (button === 3 && action === 32) {
        return Boolean(
          tapMotion?.currentTarget && scrollbackLinkHit(tapMotion)
        );
      }
      if (button !== 0) return false;
      if (action === 1) return isFileLinkPress();
      return (
        action === 0 && Boolean(release?.fileHit && release.event.currentTarget)
      );
    },
    isPlainRelease: (event) => release?.event === event && release.plainHit,
    provideLinks(y, callback) {
      const scope = getScope();
      if (!scope?.root) {
        callback(undefined);
        return;
      }

      const links: ILink[] = [];
      for (const link of readFileLinks(terminal, y, scope.root)) {
        const { text, path, range } = link;
        links.push({
          text,
          range,
          hover: () => (hovered = { scope, link }),
          leave: () => {
            if (hovered?.link === link) hovered = undefined;
          },
          activate: async (event) => {
            if (
              (release?.event === event &&
                (release.dragged ||
                  (release.filePress &&
                    (!release.fileHit || release.filePress.link !== link)))) ||
              event.defaultPrevented ||
              !canUseLink(scope, event) ||
              !matchesBuffer(link, scope)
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
