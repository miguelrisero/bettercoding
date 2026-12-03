import { Terminal } from '@xterm/xterm';
import { WebLinksAddon } from '@xterm/addon-web-links';
import '@xterm/xterm/css/xterm.css';
import { registerTerminalFileLinks } from '@/shared/lib/terminalFileLinks';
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
registerTerminalFileLinks(terminal, () => scope);
terminal.write('/workspace/repo/.scratch/wrapped-terminal-plan.md');
