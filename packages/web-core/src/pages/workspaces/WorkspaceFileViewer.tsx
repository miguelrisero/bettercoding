import { useQuery } from '@tanstack/react-query';
import * as Dialog from '@radix-ui/react-dialog';
import {
  ArrowLeftIcon,
  ArrowSquareOutIcon,
  DownloadSimpleIcon,
  SpinnerIcon,
} from '@phosphor-icons/react';
import { MarkdownPreview } from '@/shared/components/MarkdownPreview';
import { useTheme } from '@/shared/hooks/useTheme';
import { workspaceFilesApi } from '@/shared/lib/api';
import {
  requestWorkspaceFilePreview,
  type WorkspaceFileScope,
} from '@/shared/lib/workspaceFilePreviewRequest';
import { getActualTheme } from '@/shared/lib/theme';
import { PREVIEW_SANDBOX, readPreview } from './filePreview';

interface WorkspaceFileViewerProps {
  scope: WorkspaceFileScope;
  path: string;
  onClose: () => void;
}

const focusRing =
  'focus:outline-none focus-visible:ring-2 focus-visible:ring-brand';
const action = `inline-flex items-center justify-center gap-half min-h-11 min-w-11 shrink-0 rounded-md px-half text-low hover:text-high hover:bg-secondary ${focusRing}`;

export function WorkspaceFileViewer({
  scope,
  path,
  onClose,
}: WorkspaceFileViewerProps) {
  const { workspaceId, hostId, runtime } = scope;
  const theme = getActualTheme(useTheme().theme);
  const localDocument = runtime === 'local' && !hostId;
  const previewUrl = localDocument
    ? workspaceFilesApi.previewUrl(workspaceId, path)
    : undefined;
  const downloadUrl = localDocument
    ? workspaceFilesApi.downloadUrl(workspaceId, path)
    : undefined;
  const name = path.split('/').pop() || path;
  const preview = useQuery({
    queryKey: ['workspace-file-preview', runtime, hostId, workspaceId, path],
    queryFn: async ({ signal }) =>
      readPreview(
        path,
        await requestWorkspaceFilePreview(scope, path, {
          headers: { Range: 'bytes=0-1048575' },
          signal,
        })
      ),
    // Files change under the agent; reopening a file reads it again.
    staleTime: 0,
    retry: false,
  });
  const download = downloadUrl && (
    <a
      href={downloadUrl}
      download
      className={`inline-flex items-center gap-half min-h-11 px-double rounded-md border text-high hover:bg-secondary ${focusRing}`}
    >
      <DownloadSimpleIcon className="size-5" weight="bold" />
      Download
    </a>
  );
  const data = preview.data;

  let body;
  if (preview.isError) {
    body = (
      <p role="alert" className="p-double text-error">
        {preview.error.message}
      </p>
    );
  } else if (!data) {
    body = (
      <div
        role="status"
        aria-label="Loading"
        className="grid h-full place-items-center"
      >
        <SpinnerIcon className="size-icon-sm animate-spin text-low" />
      </div>
    );
  } else if (data.kind === 'markdown' || data.kind === 'text') {
    body = (
      <>
        {data.truncated && (
          <div className="flex flex-wrap items-center gap-base px-base md:px-double py-half border-b bg-panel text-normal">
            <span>Showing the first 1 MB.</span>
            {download}
          </div>
        )}
        {data.kind === 'markdown' ? (
          <div className="mx-auto max-w-3xl px-base md:px-double py-double">
            <MarkdownPreview
              content={data.text ?? ''}
              theme={theme}
              className="text-base [overflow-wrap:anywhere] [&_p]:text-base [&_ul]:text-base [&_ol]:text-base [&_table]:text-base [&_pre]:whitespace-pre-wrap [&_pre]:break-words"
            />
          </div>
        ) : (
          <pre className="p-base md:p-double whitespace-pre-wrap break-words [overflow-wrap:anywhere] font-ibm-plex-mono text-sm text-normal">
            {data.text}
          </pre>
        )}
      </>
    );
  } else if (!previewUrl) {
    body = (
      <p className="p-double">
        This preview type is unavailable on remote hosts.
      </p>
    );
  } else if (data.kind === 'image') {
    body = (
      <img
        src={previewUrl}
        alt={name}
        className="mx-auto block max-w-full h-auto"
      />
    );
  } else if (data.kind === 'download') {
    body = (
      <div className="flex flex-col items-center gap-base p-double text-center">
        <p>No preview for this file type.</p>
        {download}
      </div>
    );
  } else {
    body = (
      <iframe
        src={previewUrl}
        title={name}
        sandbox={data.kind === 'sandbox' ? PREVIEW_SANDBOX : undefined}
        className="block size-full border-0 bg-white"
      />
    );
  }

  return (
    <Dialog.Root
      open
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
    >
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 bg-black/60 z-50" />
        <Dialog.Content
          aria-describedby={undefined}
          className="new-design fixed inset-0 md:inset-6 z-50 bg-primary text-normal flex flex-col min-h-0 md:rounded-lg md:border shadow-xl overflow-hidden focus:outline-none"
        >
          <header className="flex items-center gap-half px-half md:px-base py-half border-b shrink-0">
            <Dialog.Close aria-label="Close file preview" className={action}>
              <ArrowLeftIcon className="size-5" weight="bold" />
            </Dialog.Close>
            <Dialog.Title
              className="min-w-0 flex-1 truncate text-lg font-semibold text-high"
              title={path}
            >
              {name}
            </Dialog.Title>
            {previewUrl && (
              <a
                href={previewUrl}
                target="_blank"
                rel="noopener noreferrer"
                className={action}
              >
                <ArrowSquareOutIcon className="size-5" weight="bold" />
                <span className="sr-only md:not-sr-only">Open in new tab</span>
              </a>
            )}
            {downloadUrl && (
              <a href={downloadUrl} download className={action}>
                <DownloadSimpleIcon className="size-5" weight="bold" />
                <span className="sr-only md:not-sr-only">Download</span>
              </a>
            )}
          </header>
          <div className="flex-1 min-h-0 overflow-auto pb-[env(safe-area-inset-bottom)]">
            {body}
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
