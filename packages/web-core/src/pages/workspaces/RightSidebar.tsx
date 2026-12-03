import { memo, useEffect, useId, useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import {
  ArrowDownIcon,
  ArrowUpIcon,
  ArrowsOutSimpleIcon,
} from '@phosphor-icons/react';
import { FileTreeContainer } from './FileTreeContainer';
import { ProcessListContainer } from './ProcessListContainer';
import { PreviewControlsContainer } from './PreviewControlsContainer';
import { GitPanelContainer } from './GitPanelContainer';
import { TerminalPanelContainer } from '@/shared/components/TerminalPanelContainer';
import { WorkspaceNotesContainer } from './WorkspaceNotesContainer';
import { WorkspaceFilesContainer } from './WorkspaceFilesContainer';
import { WorkspaceInputsContainer } from './WorkspaceInputsContainer';
import { WorkspaceReportsContainer } from './WorkspaceReportsContainer';
import { useHostId } from '@/shared/providers/HostIdProvider';
import { useDiffs } from '@/shared/stores/useWorkspaceDiffStore';
import {
  useLogsPanelActions,
  useTerminalExpanded,
} from '@/shared/hooks/useLogsPanel';
import { useAuth } from '@/shared/hooks/auth/useAuth';
import { useAppRuntime } from '@/shared/hooks/useAppRuntime';
import { useUserSystem } from '@/shared/hooks/useUserSystem';
import type { RepoWithTargetBranch, Workspace } from 'shared/types';
import {
  PERSIST_KEYS,
  type PersistKey,
  RIGHT_MAIN_PANEL_MODES,
  type RightMainPanelMode,
  useUiPreferencesStore,
} from '@/shared/stores/useUiPreferencesStore';
import {
  CollapsibleSectionHeader,
  type SectionAction,
} from '@bettercoding/ui/components/CollapsibleSectionHeader';
import {
  DEFAULT_SIDEBAR_PANELS,
  moveSidebarPanel,
  readSidebarPanels,
  saveSidebarPanels,
  setSidebarPanelVisibility,
  sidebarPanelPreferenceKey,
  subscribeSidebarPanels,
  type SidebarPanel,
  type SidebarPanelId,
} from './workspaceSidebarPanels';

type Section = {
  title: string;
  persistKey: PersistKey;
  expanded: boolean;
  expansionFallbackKey?: PersistKey;
  content: ReactNode;
  unavailableReason?: string;
  actions?: SectionAction[];
};

export interface RightSidebarProps {
  rightMainPanelMode: RightMainPanelMode | null;
  selectedWorkspace: Workspace | undefined;
  repos: RepoWithTargetBranch[];
}

export const RightSidebar = memo(function RightSidebar(
  props: RightSidebarProps
) {
  const runtime = useAppRuntime();
  const auth = useAuth();
  const { machineId, loading: userSystemLoading } = useUserSystem();
  const preferenceKey = sidebarPanelPreferenceKey(runtime, auth, machineId);
  // Local auth has no login status when the user-system request fails.
  const identityLoading =
    !auth.isLoaded && (runtime === 'remote' || userSystemLoading);
  return (
    <div className="h-full border-l bg-secondary overflow-y-auto">
      <TaskSection
        mode={props.rightMainPanelMode}
        workspaceId={props.selectedWorkspace?.id}
      />
      <Sidebar
        key={preferenceKey}
        preferenceKey={preferenceKey}
        identityLoading={identityLoading}
        {...props}
      />
    </div>
  );
});

function Sidebar({
  selectedWorkspace,
  repos,
  preferenceKey,
  identityLoading,
}: RightSidebarProps & {
  preferenceKey: string | null;
  identityLoading: boolean;
}) {
  const { t } = useTranslation('common');
  const hostId = useHostId();
  const { expandTerminal } = useLogsPanelActions();
  const isTerminalExpanded = useTerminalExpanded();
  const [panels, setPanels] = useState(() => readSidebarPanels(preferenceKey));
  const [saveFailed, setSaveFailed] = useState(false);
  const editorReasonId = useId();
  const editorReason = identityLoading
    ? 'Loading your panel preferences.'
    : !preferenceKey
      ? 'Panel preferences need an active profile.'
      : null;

  useEffect(() => {
    if (!preferenceKey) return;
    return subscribeSidebarPanels(preferenceKey, (next) => {
      setPanels(next);
      setSaveFailed(false);
    });
  }, [preferenceKey]);

  function updatePanels(next: SidebarPanel[] | null) {
    if (!preferenceKey) return;
    setPanels(next ?? DEFAULT_SIDEBAR_PANELS);
    setSaveFailed(!saveSidebarPanels(preferenceKey, next));
  }

  const sections: Record<SidebarPanelId, Section> = {
    notes: {
      title: t('sections.notes'),
      persistKey: PERSIST_KEYS.notesSection,
      expanded: false,
      content: <WorkspaceNotesContainer />,
    },
    inputs: {
      title: 'Inputs',
      persistKey: PERSIST_KEYS.inputsSection,
      expanded: true,
      unavailableReason: selectedWorkspace
        ? undefined
        : 'Select a workspace to show Inputs.',
      content: selectedWorkspace ? (
        <WorkspaceInputsContainer
          key={selectedWorkspace.id}
          workspaceId={selectedWorkspace.id}
        />
      ) : null,
    },
    files: {
      title: 'Files',
      persistKey: PERSIST_KEYS.filesSection,
      expanded: false,
      unavailableReason: hostId
        ? 'Files are available on the local host only.'
        : selectedWorkspace
          ? undefined
          : 'Select a workspace to show Files.',
      content:
        selectedWorkspace && !hostId ? (
          <WorkspaceFilesContainer workspaceId={selectedWorkspace.id} />
        ) : null,
    },
    reports: {
      title: 'Reports',
      persistKey: PERSIST_KEYS.reportsSection,
      expanded: true,
      unavailableReason: selectedWorkspace
        ? undefined
        : 'Select a workspace to show Reports.',
      content: selectedWorkspace ? (
        <WorkspaceReportsContainer
          key={`${hostId ?? 'local'}:${selectedWorkspace.id}`}
          workspaceId={selectedWorkspace.id}
        />
      ) : null,
    },
    git: {
      title: 'Git',
      persistKey: PERSIST_KEYS.gitPanelRepositories,
      expanded: true,
      content: (
        <GitPanelContainer
          selectedWorkspace={selectedWorkspace}
          repos={repos}
        />
      ),
    },
    terminal: {
      title: 'Terminal',
      persistKey: PERSIST_KEYS.terminalSection,
      expanded: false,
      unavailableReason: isTerminalExpanded
        ? 'Terminal is open in Logs.'
        : undefined,
      content: isTerminalExpanded ? null : <TerminalPanelContainer />,
      actions: [
        {
          icon: ArrowsOutSimpleIcon,
          onClick: expandTerminal,
          ariaLabel: 'Expand terminal',
        },
      ],
    },
  };

  const visibleSections = identityLoading
    ? []
    : panels.flatMap(({ id, visible }) =>
        visible && !sections[id].unavailableReason ? [sections[id]] : []
      );

  return (
    <>
      <details className="border-b">
        <summary className="cursor-pointer px-base py-2 text-low hover:text-normal focus-visible:outline focus-visible:outline-1 focus-visible:-outline-offset-2 focus-visible:outline-brand">
          Customize panels
        </summary>
        {editorReason && (
          <p id={editorReasonId} className="px-base pb-half text-low">
            {editorReason}
          </p>
        )}
        <fieldset
          className="px-base pb-base"
          disabled={!preferenceKey}
          aria-describedby={editorReason ? editorReasonId : undefined}
        >
          <legend className="sr-only">
            Sidebar panel visibility and order
          </legend>
          <ol className="divide-y">
            {panels.map(({ id, visible }, index) => {
              const { title, unavailableReason } = sections[id];
              const reasonId = `${editorReasonId}-${id}`;
              return (
                <li
                  key={id}
                  className="flex flex-wrap items-center justify-between gap-x-half"
                >
                  <label className="flex min-h-9 flex-1 items-center gap-half">
                    <input
                      className="accent-brand"
                      type="checkbox"
                      checked={visible}
                      aria-describedby={
                        unavailableReason ? reasonId : undefined
                      }
                      onChange={(event) =>
                        updatePanels(
                          setSidebarPanelVisibility(
                            panels,
                            id,
                            event.target.checked
                          )
                        )
                      }
                    />
                    {title}
                  </label>
                  {(
                    [
                      [-1, 'up', ArrowUpIcon],
                      [1, 'down', ArrowDownIcon],
                    ] as const
                  ).map(([offset, direction, Icon]) => {
                    const destination = index + offset;
                    const atBoundary =
                      destination < 0 || destination >= panels.length;
                    return (
                      <button
                        key={direction}
                        type="button"
                        aria-label={`Move ${title} ${direction}`}
                        aria-disabled={atBoundary}
                        className="flex size-9 items-center justify-center rounded text-low hover:text-normal aria-disabled:opacity-40 focus-visible:outline focus-visible:outline-1 focus-visible:outline-brand"
                        onClick={(event) => {
                          const next = moveSidebarPanel(panels, index, offset);
                          if (next === panels) return;
                          const button = event.currentTarget;
                          updatePanels(next);
                          requestAnimationFrame(() => button.focus());
                        }}
                      >
                        <Icon className="size-icon-sm" aria-hidden="true" />
                      </button>
                    );
                  })}
                  {unavailableReason && (
                    <p id={reasonId} className="w-full pb-half text-low">
                      {unavailableReason}
                    </p>
                  )}
                </li>
              );
            })}
          </ol>
          <button
            type="button"
            className="min-h-9 text-low underline hover:text-normal focus-visible:outline focus-visible:outline-1 focus-visible:outline-brand"
            onClick={() => updatePanels(null)}
          >
            Restore defaults
          </button>
          <p role="status" className={saveFailed ? 'text-low' : 'sr-only'}>
            {saveFailed
              ? 'Browser storage is unavailable. These panel preferences apply to this tab only.'
              : `Panel order: ${panels.map(({ id }) => sections[id].title).join(', ')}`}
          </p>
        </fieldset>
      </details>
      <div className="divide-y border-b">
        {visibleSections.map((section) => (
          <SidebarSection key={section.persistKey} {...section} />
        ))}
      </div>
    </>
  );
}

const TaskSection = memo(function TaskSection({
  mode,
  workspaceId,
}: {
  mode: RightMainPanelMode | null;
  workspaceId?: string;
}) {
  let section: Section;
  if (mode === RIGHT_MAIN_PANEL_MODES.LOGS) {
    section = {
      title: 'Logs',
      persistKey: PERSIST_KEYS.rightPanelprocesses,
      expansionFallbackKey: PERSIST_KEYS.processesSection,
      expanded: true,
      content: <ProcessListContainer />,
    };
  } else if (mode === RIGHT_MAIN_PANEL_MODES.CHANGES && workspaceId) {
    section = {
      title: 'Changes',
      persistKey: PERSIST_KEYS.changesSection,
      expanded: true,
      content: <SidebarChanges key={workspaceId} workspaceId={workspaceId} />,
    };
  } else if (mode === RIGHT_MAIN_PANEL_MODES.PREVIEW && workspaceId) {
    section = {
      title: 'Preview',
      persistKey: PERSIST_KEYS.rightPanelPreview,
      expansionFallbackKey: PERSIST_KEYS.devServerSection,
      expanded: true,
      content: (
        <PreviewControlsContainer workspaceId={workspaceId} className="" />
      ),
    };
  } else {
    return null;
  }
  return (
    <div className="border-b">
      <SidebarSection {...section} />
    </div>
  );
});

function SidebarChanges({ workspaceId }: { workspaceId: string }) {
  const diffs = useDiffs();
  return (
    <FileTreeContainer workspaceId={workspaceId} diffs={diffs} className="" />
  );
}

function SidebarSection({
  title,
  persistKey,
  expansionFallbackKey = persistKey,
  expanded,
  content,
  actions,
}: Section) {
  const defaultExpanded = useUiPreferencesStore(
    (state) =>
      state.expanded[persistKey] ??
      state.expanded[expansionFallbackKey] ??
      expanded
  );
  return (
    <div className="max-h-[max(50vh,400px)] flex flex-col overflow-hidden">
      <CollapsibleSectionHeader
        title={title}
        persistKey={persistKey}
        defaultExpanded={defaultExpanded}
        actions={actions}
      >
        <div className="flex flex-1 border-t min-h-[200px] w-full overflow-auto">
          {content}
        </div>
      </CollapsibleSectionHeader>
    </div>
  );
}
