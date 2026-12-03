import {
  PushPinIcon,
  HandIcon,
  TriangleIcon,
  PlayIcon,
  CircleIcon,
  GitPullRequestIcon,
  DotsThreeIcon,
} from '@phosphor-icons/react';
import { useTranslation } from 'react-i18next';
import { cn } from '../lib/cn';
import { RunningDots } from './RunningDots';

const formatRelativeElapsed = (dateString: string): string => {
  const date = new Date(dateString);
  const now = new Date();
  const diffMs = now.getTime() - date.getTime();
  const diffSecs = Math.floor(diffMs / 1000);
  const diffMins = Math.floor(diffSecs / 60);
  const diffHours = Math.floor(diffMins / 60);
  const diffDays = Math.floor(diffHours / 24);

  if (diffSecs < 60) return 'just now';
  if (diffMins < 60) return `${diffMins}m ago`;
  if (diffHours < 24) return `${diffHours}h ago`;
  return `${diffDays}d ago`;
};

/** Sidebar section a status belongs to, in display order. */
export type WorkspaceStatusGroup = 'needs_you' | 'running' | 'idle' | 'older';

/** A workspace's status, as the agent reports it or the user set it. */
export interface WorkspaceStatusTag {
  key: string;
  label: string;
  tone: 'attention' | 'working' | 'done' | 'error' | 'muted';
  /** Sort rank, most urgent first. */
  rank: number;
  group: WorkspaceStatusGroup;
}

const STATUS_TAG_TONE: Record<WorkspaceStatusTag['tone'], string> = {
  attention: 'rounded-sm bg-attention px-1 text-on-attention',
  working: 'text-normal',
  done: 'text-success',
  error: 'text-error',
  muted: 'text-low',
};

export interface WorkspaceSummaryProps {
  name: string;
  workspaceId?: string;
  isActive?: boolean;
  isRunning?: boolean;
  isPinned?: boolean;
  hasPendingApproval?: boolean;
  hasRunningDevServer?: boolean;
  hasUnseenActivity?: boolean;
  latestProcessCompletedAt?: string;
  latestProcessStatus?: 'running' | 'completed' | 'failed' | 'killed';
  prStatus?: 'open' | 'merged' | 'closed' | 'unknown';
  statusTag?: WorkspaceStatusTag | null;
  onClick?: () => void;
  className?: string;
  summary?: boolean;
  summaryTimestamp?: string;
  mutedSummary?: boolean;
  actionLabel?: string;
  /** Whether this is a draft workspace (shows "Draft" instead of elapsed time) */
  isDraft?: boolean;
  onOpenWorkspaceActions?: (workspaceId: string) => void;
}

export function WorkspaceSummary({
  name,
  workspaceId,
  isActive = false,
  isRunning = false,
  isPinned = false,
  hasPendingApproval = false,
  hasRunningDevServer = false,
  hasUnseenActivity = false,
  latestProcessCompletedAt,
  latestProcessStatus,
  prStatus,
  statusTag,
  onClick,
  className,
  summary = false,
  summaryTimestamp,
  mutedSummary = false,
  actionLabel,
  isDraft = false,
  onOpenWorkspaceActions,
}: WorkspaceSummaryProps) {
  const { t } = useTranslation('common');
  const needsAttention = statusTag?.tone === 'attention';
  const isFailed =
    latestProcessStatus === 'failed' || latestProcessStatus === 'killed';

  const handleOpenCommandBar = (e: React.MouseEvent) => {
    e.stopPropagation();
    if (!workspaceId || !onOpenWorkspaceActions) return;
    onOpenWorkspaceActions(workspaceId);
  };

  return (
    <div
      className={cn(
        'group relative rounded-sm transition-colors duration-100 overflow-hidden',
        isActive && 'is-active bg-brand/10 dark:bg-panel',
        needsAttention &&
          'dark:ring-1 dark:ring-inset dark:ring-on-attention/35',
        needsAttention && !isActive && 'dark:bg-secondary',
        className
      )}
    >
      {/* Selection indicator - colored rail on the left */}
      <div
        className={cn(
          'absolute left-0 top-0 bottom-0 w-1 rounded-r-sm transition-colors duration-100',
          isActive ? 'bg-brand dark:bg-normal' : 'bg-transparent'
        )}
      />
      <button
        type="button"
        onClick={onClick}
        aria-label={actionLabel}
        aria-current={isActive ? 'location' : undefined}
        title={actionLabel}
        className={cn(
          'flex w-full cursor-pointer flex-col text-left px-base py-half transition-colors duration-150 focus-visible:outline focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-brand',
          isActive
            ? 'text-high font-medium'
            : needsAttention
              ? 'text-normal'
              : mutedSummary
                ? 'text-low'
                : 'text-low sm:hover:text-normal'
        )}
      >
        {summary ? (
          <div className="flex w-full items-baseline gap-base whitespace-nowrap">
            <span className="min-w-0 flex-1 truncate">{name}</span>
            {summaryTimestamp && (
              <span className="shrink-0 text-xs tabular-nums text-low">
                {formatRelativeElapsed(summaryTimestamp)}
              </span>
            )}
          </div>
        ) : (
          <div
            className="overflow-hidden whitespace-nowrap pr-double text-normal"
            style={{
              maskImage:
                'linear-gradient(to right, black calc(100% - 24px), transparent 100%)',
              WebkitMaskImage:
                'linear-gradient(to right, black calc(100% - 24px), transparent 100%)',
            }}
          >
            {name}
          </div>
        )}
        {(!summary || isActive) && (
          <div className="flex w-full items-center gap-base text-sm h-5">
            {/* Dev server running - leftmost */}
            {hasRunningDevServer && (
              <PlayIcon
                className="size-icon-xs text-brand shrink-0"
                weight="fill"
              />
            )}

            {/* Failed/killed status (only when not running) */}
            {!isRunning && isFailed && (
              <TriangleIcon
                className="size-icon-xs text-error shrink-0"
                weight="fill"
              />
            )}

            {/* Status tag replaces the running/approval/unseen glyphs */}
            {statusTag && (
              <span
                className={cn(
                  'min-w-0 shrink truncate text-xs',
                  STATUS_TAG_TONE[statusTag.tone]
                )}
                title={statusTag.label}
              >
                {statusTag.label}
              </span>
            )}

            {/* Running dots OR hand icon for pending approval */}
            {!statusTag &&
              isRunning &&
              (hasPendingApproval ? (
                <HandIcon
                  className="size-icon-xs text-brand shrink-0"
                  weight="fill"
                />
              ) : (
                <RunningDots />
              ))}

            {/* Unseen activity indicator (only when not running and not failed) */}
            {!statusTag && hasUnseenActivity && !isRunning && !isFailed && (
              <CircleIcon
                className="size-icon-xs text-brand shrink-0"
                weight="fill"
              />
            )}

            {/* PR status icon */}
            {prStatus === 'open' && (
              <GitPullRequestIcon
                className="size-icon-xs text-success shrink-0"
                weight="fill"
              />
            )}
            {prStatus === 'merged' && (
              <GitPullRequestIcon
                className="size-icon-xs text-merged shrink-0"
                weight="fill"
              />
            )}

            {/* Pin icon */}
            {isPinned && (
              <PushPinIcon
                className="size-icon-xs text-brand shrink-0"
                weight="fill"
              />
            )}

            {/* Time elapsed OR "Draft" label (when not running) */}
            {!isRunning &&
              (isDraft ? (
                <span className="min-w-0 flex-1 truncate">
                  {t('workspaces.draft')}
                </span>
              ) : latestProcessCompletedAt ? (
                <span className="min-w-0 flex-1 truncate">
                  {formatRelativeElapsed(latestProcessCompletedAt)}
                </span>
              ) : (
                <span className="flex-1" />
              ))}

            {/* Spacer when running (no elapsed time shown) */}
            {isRunning && <span className="flex-1" />}
          </div>
        )}
      </button>

      {/* Right-side hover action - more options only */}
      {workspaceId && onOpenWorkspaceActions && (
        <div className="absolute right-0 top-0 bottom-0 flex items-center sm:opacity-0 sm:group-hover:opacity-100 sm:focus-within:opacity-100">
          {/* Gradient fade from transparent to the row surface (dropped on active rows, which are brand-tinted) */}
          <div className="h-full w-6 pointer-events-none bg-gradient-to-r from-transparent to-secondary group-[.is-active]:bg-none" />
          {/* Single action button */}
          <div
            className={cn(
              'flex items-center pr-base h-full',
              isActive ? 'bg-brand/10 dark:bg-panel' : 'bg-secondary'
            )}
          >
            <button
              onClick={handleOpenCommandBar}
              onPointerDown={(e) => e.stopPropagation()}
              className="p-1.5 rounded-sm text-low hover:text-normal hover:bg-panel"
              title={t('workspaces.more')}
            >
              <DotsThreeIcon className="size-5" weight="bold" />
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
