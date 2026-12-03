import { createContext, useContext } from 'react';
import type { TerminalFileLinkScope } from '@/shared/lib/terminalFileLinks';

export const WorkspaceFileViewerContext = createContext<
  TerminalFileLinkScope | undefined
>(undefined);

export function useWorkspaceFileViewer() {
  return useContext(WorkspaceFileViewerContext);
}
