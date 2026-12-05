import { afterEach, describe, expect, it, vi } from 'vitest';

import { getTerminalTheme } from './terminalTheme';

const tokens: Record<string, string> = {
  '--console-background': ' 0 0% 100%',
  '--console-foreground': '197.3 76.6% 15.1%',
  '--attention': '74.9 100% 75.5%',
  '--text-on-attention': '197.3 76.6% 15.1%',
};

function stubRoot(dark: boolean) {
  vi.stubGlobal('document', {
    documentElement: { classList: { contains: () => dark } },
  });
  vi.stubGlobal('getComputedStyle', () => ({
    getPropertyValue: (name: string) => tokens[name] ?? '',
  }));
}

describe('getTerminalTheme', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('paints the console tokens', () => {
    stubRoot(false);
    const theme = getTerminalTheme();
    expect(theme.background).toBe('hsl(0 0% 100%)');
    expect(theme.foreground).toBe('hsl(197.3 76.6% 15.1%)');
    expect(theme.cursorAccent).toBe(theme.background);
    expect(theme.selectionBackground).toBe('hsl(74.9 100% 75.5%)');
  });

  it('switches the ANSI palette with the dark class', () => {
    stubRoot(false);
    const light = getTerminalTheme();
    stubRoot(true);
    const dark = getTerminalTheme();
    expect(light.white).not.toBe(dark.white);
    expect(dark.brightWhite).toBe('#ffffff');
  });
});
