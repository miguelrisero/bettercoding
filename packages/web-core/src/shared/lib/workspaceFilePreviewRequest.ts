import type { AppRuntime } from '@/shared/hooks/useAppRuntime';
import { workspaceFilesApi } from './api';
import { makeLocalApiRequest } from './localApiTransport';

export interface WorkspaceFileScope {
  workspaceId: string;
  hostId: string | null;
  runtime: AppRuntime;
}

export function requestWorkspaceFilePreview(
  { workspaceId, hostId, runtime }: WorkspaceFileScope,
  path: string,
  options: RequestInit
): Promise<Response> {
  if (runtime === 'remote' && !hostId) {
    return Promise.reject(new Error('Workspace host context is required'));
  }
  return makeLocalApiRequest(workspaceFilesApi.previewUrl(workspaceId, path), {
    ...options,
    cache: 'no-store',
    redirect: 'error',
    ...(runtime === 'remote'
      ? { hostScope: 'none', relayHostId: hostId }
      : { hostScope: 'explicit', hostId }),
  });
}
