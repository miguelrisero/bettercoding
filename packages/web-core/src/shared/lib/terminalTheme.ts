import type { ITheme, Terminal } from '@xterm/xterm';

/** Terminal surface color; follows the console tokens in light and dark. */
export const TERMINAL_BACKGROUND = 'hsl(var(--console-background))';

/**
 * TUI programs (claude, tmux) often pick colors that assume a dark terminal.
 * xterm lifts any foreground below this contrast against its cell background,
 * so ANSI and truecolor text stays readable on the light console too.
 */
export const TERMINAL_MINIMUM_CONTRAST_RATIO = 4.5;

const LIGHT_ANSI: ITheme = {
  black: '#093344',
  red: '#b4452f',
  green: '#1c7d43',
  yellow: '#9a5b0b',
  blue: '#1763a6',
  magenta: '#8250df',
  cyan: '#1b7c83',
  white: '#5a6d77',
  brightBlack: '#686e6e',
  brightRed: '#a40e26',
  brightGreen: '#1a7f37',
  brightYellow: '#633c01',
  brightBlue: '#0969da',
  brightMagenta: '#a475f9',
  brightCyan: '#3192aa',
  brightWhite: '#aec0c8',
};

const DARK_ANSI: ITheme = {
  black: '#1a1a1a',
  red: '#f7768e',
  green: '#9ece6a',
  yellow: '#e0af68',
  blue: '#7aa2f7',
  magenta: '#bb9af7',
  cyan: '#7dcfff',
  white: '#c0caf5',
  brightBlack: '#545c7e',
  brightRed: '#ff899d',
  brightGreen: '#b9f27c',
  brightYellow: '#f0c674',
  brightBlue: '#8db0ff',
  brightMagenta: '#c9a8fa',
  brightCyan: '#a4daff',
  brightWhite: '#ffffff',
};

/**
 * xterm paints on a canvas, so it needs resolved colors: read the console
 * tokens for the theme currently on <html>.
 */
export function getTerminalTheme(): ITheme {
  const root = document.documentElement;
  const style = getComputedStyle(root);
  const token = (name: string) => `hsl(${style.getPropertyValue(name).trim()})`;
  const background = token('--console-background');
  const foreground = token('--console-foreground');
  return {
    ...(root.classList.contains('dark') ? DARK_ANSI : LIGHT_ANSI),
    background,
    foreground,
    cursor: foreground,
    cursorAccent: background,
    selectionBackground: token('--attention'),
    selectionForeground: token('--text-on-attention'),
  };
}

/** Repaints the terminal whenever the light/dark class on <html> changes. */
export function followAppTheme(terminal: Terminal): () => void {
  const observer = new MutationObserver(() => {
    terminal.options.theme = getTerminalTheme();
  });
  observer.observe(document.documentElement, {
    attributes: true,
    attributeFilter: ['class'],
  });
  return () => observer.disconnect();
}
