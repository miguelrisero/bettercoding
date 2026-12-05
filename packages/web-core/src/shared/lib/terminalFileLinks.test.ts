import { Terminal, type ILink } from '@xterm/xterm';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { setLocalApiTransport } from './localApiTransport';
import {
  createTerminalFileLinkProvider,
  type TerminalFileLinkScope,
} from './terminalFileLinks';

const terminals: Terminal[] = [];
afterEach(() => {
  terminals.splice(0).forEach((terminal) => terminal.dispose());
  setLocalApiTransport(null);
});

const root = '/workspaces/selected';
const relativePlan = 'repo/.scratch/plan.md';
const absolutePlan = '/workspaces/selected/repo/.scratch/nested/long-plan.md';

async function display(
  text: string,
  cols = 80,
  element?: EventTarget,
  getCoords?: (event: MouseEvent) => [number, number]
) {
  const terminal = new Terminal({ cols, rows: 8 });
  if (element) {
    vi.spyOn(terminal, 'element', 'get').mockReturnValue(
      element as HTMLElement
    );
  }
  terminals.push(terminal);
  await new Promise<void>((done) => terminal.write(text, done));
  const openFile = vi.fn<(path: string) => void>();
  const initialScope: TerminalFileLinkScope = {
    root,
    workspaceId: 'ws',
    hostId: 'host-a',
    runtime: 'remote',
    openFile,
  };
  let scope = initialScope;
  const provider = createTerminalFileLinkProvider(
    terminal,
    () => scope,
    getCoords
  );
  const links = (row = 1): ILink[] => {
    let result: ILink[] | undefined;
    provider.provideLinks(row, (found) => (result = found));
    return result ?? [];
  };
  return {
    terminal,
    links,
    isFileLinkPress: provider.isFileLinkPress,
    openFile,
    setScope: (patch: Partial<TerminalFileLinkScope>) =>
      (scope = { ...initialScope, ...patch }),
  };
}

function click(button = 0): MouseEvent {
  return { button } as MouseEvent;
}

function mockPreview(request: (path: string) => Promise<Response>) {
  const transportRequest = vi.fn(request);
  setLocalApiTransport({
    request: transportRequest,
    openWebSocket: () => {
      throw new Error('Unexpected WebSocket');
    },
  });
  return transportRequest;
}

describe('terminal workspace file links', () => {
  it('uses cell positions after a wide character and a combining character', async () => {
    const { links } = await display(`中é ${relativePlan}`);
    expect(links()).toMatchObject([
      {
        text: relativePlan,
        range: { start: { x: 5, y: 1 }, end: { x: 25, y: 1 } },
      },
    ]);
  });

  it('offers the same absolute path on both sides of a soft wrap', async () => {
    const { terminal, links } = await display(absolutePlan, 32);
    expect(terminal.buffer.active.getLine(1)?.isWrapped).toBe(true);
    const expected = [
      {
        text: absolutePlan,
        range: { start: { x: 1, y: 1 }, end: { x: 22, y: 2 } },
      },
    ];
    expect(links(1)).toMatchObject(expected);
    expect(links(2)).toMatchObject(expected);
  });

  it('keeps the same output on distinct lines when it has a hard break', async () => {
    const { terminal, links } = await display(
      `${absolutePlan.slice(0, 32)}\r\n${absolutePlan.slice(32)}`,
      32
    );
    expect(terminal.buffer.active.getLine(1)?.isWrapped).toBe(false);
    expect([...links(1), ...links(2)]).not.toContainEqual(
      expect.objectContaining({ text: absolutePlan })
    );
  });

  it('leaves paths outside the workspace and web URLs alone', async () => {
    const { links } = await display(
      '/workspaces/selected-other/plan.md\r\nhttps://example.test/repo/plan.md\r\n../other/plan.md'
    );
    expect([links(1), links(2), links(3)]).toEqual([[], [], []]);
  });

  it('checks the scoped preview only on primary activation and honors refusals', async () => {
    const { terminal, links, openFile } = await display(relativePlan);
    const head = mockPreview(async () => new Response(null, { status: 403 }));
    const [link] = links();
    expect(link?.text).toBe(relativePlan);
    link.hover?.(click(), link.text);
    await link.activate(click(1), link.text);
    const hasSelection = vi
      .spyOn(terminal, 'hasSelection')
      .mockReturnValue(true);
    await link.activate(click(), link.text);
    expect(head).not.toHaveBeenCalled();
    hasSelection.mockRestore();
    await link.activate(click(), link.text);
    expect(head).toHaveBeenCalledExactlyOnceWith(
      '/api/workspaces/ws/files/preview/repo/.scratch/plan.md',
      expect.objectContaining({
        method: 'HEAD',
        hostScope: 'none',
        relayHostId: 'host-a',
      })
    );
    expect(openFile).not.toHaveBeenCalled();
  });

  it.each([0, 1])(
    'ignores a drag but opens a file after a click with %i pixel of movement',
    async (movement) => {
      const element = new EventTarget();
      const { terminal, links, openFile } = await display(
        './repo/README.md',
        80,
        element
      );
      await new Promise<void>((done) => terminal.write('\x1b[?1002h', done));
      expect(terminal.modes.mouseTrackingMode).toBe('drag');
      const head = mockPreview(async () => new Response(null, { status: 200 }));
      const [link] = links();
      const mouse = (
        type: 'mousedown' | 'mousemove' | 'mouseup',
        clientX: number
      ) => {
        const event = Object.assign(new Event(type, { cancelable: true }), {
          button: 0,
          buttons: type === 'mouseup' ? 0 : 1,
          clientX,
          clientY: 10,
        });
        expect(element.dispatchEvent(event)).toBe(true);
        return event as MouseEvent;
      };

      mouse('mousedown', 20);
      mouse('mousemove', 40);
      await link.activate(mouse('mouseup', 20), link.text);
      expect(head).not.toHaveBeenCalled();
      expect(openFile).not.toHaveBeenCalled();

      mouse('mousedown', 20);
      if (movement) mouse('mousemove', 20 + movement);
      await link.activate(mouse('mouseup', 20 + movement), link.text);
      expect(head).toHaveBeenCalledTimes(1);
      expect(openFile).toHaveBeenCalledExactlyOnceWith('repo/README.md');
    }
  );

  it('limits the focus exception to the current press inside the scoped link', async () => {
    const element = new EventTarget();
    const { terminal, links, setScope, isFileLinkPress } = await display(
      `${absolutePlan} plain${'\r\noutput'.repeat(10)}`,
      32,
      element,
      (event) => [Math.ceil(event.clientX / 10), 2]
    );
    expect(terminal.buffer.active.baseY).toBeGreaterThan(0);
    // The unopened xterm has a buffer but no DOM viewport to scroll.
    vi.spyOn(terminal.buffer.active, 'viewportY', 'get').mockReturnValue(0);

    const [link] = links(2);
    link.hover?.(click(), link.text);
    let hit = false;
    element.addEventListener('mousedown', (event) => {
      // Node clears currentTarget between listeners on the same EventTarget.
      const target = vi
        .spyOn(event, 'currentTarget', 'get')
        .mockReturnValue(element);
      hit = isFileLinkPress();
      target.mockRestore();
    });
    const pressAt = (clientX: number) => {
      element.dispatchEvent(
        Object.assign(new Event('mousedown'), {
          button: 0,
          clientX,
          clientY: 15,
        })
      );
      expect(isFileLinkPress()).toBe(false);
      return hit;
    };

    expect(pressAt(215)).toBe(true); // Last cell of the wrapped link.
    expect(pressAt(225)).toBe(false); // Same row, outside the link range.
    setScope({ workspaceId: 'other' });
    expect(pressAt(215)).toBe(false);
  });

  it('opens the workspace-relative path after an empty 200 response', async () => {
    const { links, openFile } = await display(absolutePlan, 32);
    mockPreview(async () => new Response(null, { status: 200 }));
    const [link] = links(2);
    expect(link?.text).toBe(absolutePlan);
    await link.activate(click(), link.text);
    expect(openFile).toHaveBeenCalledExactlyOnceWith(
      'repo/.scratch/nested/long-plan.md'
    );
  });

  it('opens the released path after scrollback shifts while HEAD is pending', async () => {
    const { terminal, links, openFile } = await display(absolutePlan, 32);
    terminal.options.scrollback = 4;
    await new Promise<void>((done) =>
      terminal.write('\r\noutput'.repeat(10), done)
    );
    const [link] = links(2);
    expect(link?.text).toBe(absolutePlan);
    let reply!: (response: Response) => void;
    const head = mockPreview(
      () => new Promise<Response>((resolve) => (reply = resolve))
    );
    const activation = link.activate(click(), link.text);
    expect(head).toHaveBeenCalledTimes(1);
    await new Promise<void>((done) => terminal.write('\r\nmore', done));
    expect(terminal.buffer.active.getLine(0)?.translateToString(true)).toBe(
      absolutePlan.slice(32)
    );
    reply(new Response(null, { status: 200 }));
    await activation;
    expect(openFile).toHaveBeenCalledExactlyOnceWith(
      'repo/.scratch/nested/long-plan.md'
    );
  });

  it.each([{ workspaceId: 'other' }, { hostId: 'host-b' }])(
    'ignores a preview reply after the scope changes to %j',
    async (scope) => {
      const { links, openFile, setScope } = await display(relativePlan);
      let reply!: (response: Response) => void;
      const head = mockPreview(
        () => new Promise<Response>((resolve) => (reply = resolve))
      );
      const [link] = links();
      expect(link?.text).toBe(relativePlan);
      const activation = link.activate(click(), link.text);
      setScope(scope);
      reply(new Response(null, { status: 200 }));
      await activation;
      await link.activate(click(), link.text);
      expect(head).toHaveBeenCalledTimes(1);
      expect(openFile).not.toHaveBeenCalled();
    }
  );
});
