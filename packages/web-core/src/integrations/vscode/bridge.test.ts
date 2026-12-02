import {
  afterAll,
  beforeAll,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from 'vitest';

// Node has no DOM: a bare EventTarget stands in for the app window.
const host = {};
const frame = {};
const win = Object.assign(new EventTarget(), {
  self: undefined as unknown,
  top: host as unknown,
  parent: host as unknown,
});
win.self = win;
const input = {
  tagName: 'INPUT',
  value: '',
  selectionStart: 0,
  selectionEnd: 0,
  setRangeText: vi.fn(),
  focus: vi.fn(),
  dispatchEvent: vi.fn(),
};

function post(source: unknown) {
  win.dispatchEvent(
    Object.assign(new Event('message'), {
      data: { type: 'VIBE_ADD_TO_INPUT', text: 'typed' },
      source,
    })
  );
}

describe('VS Code bridge messages', () => {
  beforeAll(async () => {
    vi.stubGlobal('window', win);
    // The import installs the keyboard bridge, which listens on document.
    vi.stubGlobal('document', {
      activeElement: input,
      querySelector: () => input,
      addEventListener: () => {},
    });
    await import('./bridge');
  });

  afterAll(() => {
    vi.unstubAllGlobals();
  });

  beforeEach(() => {
    input.setRangeText.mockClear();
    win.top = host;
    win.parent = host;
  });

  it('types text sent by the hosting VS Code webview', () => {
    post(host);
    expect(input.setRangeText).toHaveBeenCalledWith('typed', 0, 0, 'end');
  });

  it('ignores a message from a frame inside the app', () => {
    post(frame);
    expect(input.setRangeText).not.toHaveBeenCalled();
  });

  it('ignores every message when the app is not in an iframe', () => {
    win.top = win;
    win.parent = win;
    post(win);
    expect(input.setRangeText).not.toHaveBeenCalled();
  });
});
