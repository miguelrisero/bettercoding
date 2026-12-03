import { useEffect, useMemo, useState } from 'react';
import { useParams } from '@tanstack/react-router';
import { useAppRuntime } from '@/shared/hooks/useAppRuntime';
import { useWorkspaceContext } from '@/shared/hooks/useWorkspaceContext';
import { WorkspaceFileViewerContext } from '@/shared/hooks/useWorkspaceFileViewer';
import type { WorkspaceFileScope } from '@/shared/lib/workspaceFilePreviewRequest';
import { WorkspacesLayout } from './WorkspacesLayout';
import { WorkspaceFileViewer } from './WorkspaceFileViewer';
import { clearStaleFileHash, closeFileViewer } from './filePreview';

export function Workspaces() {
  const { hostId = null } = useParams({ strict: false });
  const runtime = useAppRuntime();
  const { workspaceId, workspace, isCreateMode } = useWorkspaceContext();
  const selectedId =
    !isCreateMode && workspace?.id === workspaceId ? workspaceId : null;
  const root = workspace?.container_ref ?? null;
  const scope = useMemo<WorkspaceFileScope | undefined>(
    () =>
      selectedId ? { workspaceId: selectedId, hostId, runtime } : undefined,
    [selectedId, hostId, runtime]
  );
  const [viewing, setViewing] = useState<{
    scope: WorkspaceFileScope;
    path: string;
  } | null>(null);

  useEffect(() => {
    const onHashChange = () => {
      if (window.location.hash !== '#file') setViewing(null);
    };
    window.addEventListener('hashchange', onHashChange);
    return () => window.removeEventListener('hashchange', onHashChange);
  }, []);

  const fileViewer = useMemo(
    () =>
      scope && {
        ...scope,
        root,
        openFile: (path: string) => {
          clearStaleFileHash();
          window.location.hash = 'file';
          setViewing({ scope, path });
        },
      },
    [scope, root]
  );

  return (
    <WorkspaceFileViewerContext.Provider value={fileViewer}>
      <WorkspacesLayout />
      {viewing && viewing.scope === scope && (
        <WorkspaceFileViewer
          scope={viewing.scope}
          path={viewing.path}
          onClose={() => closeFileViewer(() => setViewing(null))}
        />
      )}
    </WorkspaceFileViewerContext.Provider>
  );
}
