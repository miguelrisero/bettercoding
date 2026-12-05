import { Terminal } from '@xterm/xterm';
import { WebLinksAddon } from '@xterm/addon-web-links';
import '@xterm/xterm/css/xterm.css';
import { registerTerminalFileLinks } from '@/shared/lib/terminalFileLinks';
import { installTerminalTouchLayers } from '@/shared/lib/terminalTouchLayers';
import { requestWorkspaceFilePreview } from '@/shared/lib/workspaceFilePreviewRequest';

const terminal = new Terminal({ cols: 32, rows: 4 });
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
const isFileLinkPress = registerTerminalFileLinks(terminal, () => scope);
installTerminalTouchLayers(terminal, () => {}, isFileLinkPress);
const path = '/workspace/repo/.scratch/wrapped-terminal-plan.md';
terminal.write(
  new URLSearchParams(location.search).has('scrollback')
    ? `${path} plain${'\r\noutput'.repeat(7)}\r\nprompt`
    : path
);
