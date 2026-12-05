import { Terminal } from '@xterm/xterm';
import { WebLinksAddon } from '@xterm/addon-web-links';
import '@xterm/xterm/css/xterm.css';
import { registerTerminalFileLinks } from '@/shared/lib/terminalFileLinks';
import { installTerminalTouchLayers } from '@/shared/lib/terminalTouchLayers';
import { requestWorkspaceFilePreview } from '@/shared/lib/workspaceFilePreviewRequest';

const params = new URLSearchParams(location.search);
const terminal = new Terminal({
  cols: 32,
  rows: 4,
  // Use integral cells for the exact mouse coordinate in the edge case.
  ...(params.has('edge') ? { fontSize: 10, fontFamily: 'monospace' } : {}),
});
terminal.loadAddon(new WebLinksAddon());
terminal.open(document.querySelector('#terminal'));

const viewer = document.querySelector('dialog');
const scope = {
  root: '/workspace',
  workspaceId: 'fixture',
  hostId: null,
  runtime: 'local',
  async openFile(path) {
    const response = await requestWorkspaceFilePreview(scope, path, {});
    if (!response.ok)
      throw new Error(`Preview GET returned ${response.status}`);
    viewer.querySelector('p').textContent = await response.text();
    viewer.showModal();
  },
};
const fileLinks = registerTerminalFileLinks(terminal, () => scope);
installTerminalTouchLayers(terminal, () => {}, fileLinks);
const path = params.has('missing')
  ? '/workspace/repo/.scratch/wrapped-terminal-miss.md'
  : '/workspace/repo/.scratch/wrapped-terminal-plan.md';
const mouseReports = [];
const mouseReportViewports = [];
terminal.onData((data) => {
  mouseReports.push(data);
  mouseReportViewports.push(terminal.buffer.active.viewportY);
});
window.terminalFixture = {
  mouseReports,
  mouseReportViewports,
  redraw: (afterWrite) =>
    new Promise((done) => {
      terminal.write('\x1b[2;1H\x1b[2Kplain', () => {
        afterWrite(terminal.buffer.active.getLine(2).translateToString(true));
        done();
      });
    }),
  cellRight: (col) => {
    const width = terminal._core._renderService.dimensions.css.cell.width;
    terminal.element.querySelector('.xterm-screen').style.width =
      `${width * terminal.cols}px`;
    return width * col;
  },
  viewportY: () => terminal.buffer.active.viewportY,
  scrollOnUserInput: () => terminal.options.scrollOnUserInput,
};
terminal.write(
  (params.has('sgr-all')
    ? '\x1b[?1003h\x1b[?1006h'
    : params.has('sgr')
      ? '\x1b[?1002h\x1b[?1006h'
      : '') +
    (params.has('redraw')
      ? `earlier\r\n${path} plain\r\noutput\r\nprompt`
      : params.has('scrollback')
        ? `${path} plain${'\r\noutput'.repeat(7)}\r\nprompt`
        : path)
);
