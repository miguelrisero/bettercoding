import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { createRoot } from 'react-dom/client';
import {
  WorkspaceInputViewer,
  WorkspaceInputsContainer,
} from '@/pages/workspaces/WorkspaceInputsContainer';
import '@/app/styles/new/index.css';

const queryClient = new QueryClient({
  defaultOptions: { queries: { retry: false } },
});
createRoot(document.getElementById('root')!).render(
  <QueryClientProvider client={queryClient}>
    <WorkspaceInputsContainer workspaceId="00000000-0000-4000-8000-000000000099" />
    <WorkspaceInputViewer workspaceId="00000000-0000-4000-8000-000000000099" />
  </QueryClientProvider>
);
