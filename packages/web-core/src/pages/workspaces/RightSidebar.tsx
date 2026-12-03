import { memo, useState, type ReactNode } from 'react';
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
import { useLogsPanel } from '@/shared/hooks/useLogsPanel';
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
  readSidebarPanels,
  saveSidebarPanels,
  sidebarPanelPreferenceKey,
  type SidebarPanel,
  type SidebarPanelId,
} from './workspaceSidebarPanels';

type Section = {
  title: string;
  persistKey: PersistKey;
  expanded: boolean;
  content: ReactNode;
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
  const { machineId } = useUserSystem();
  const preferenceKey = sidebarPanelPreferenceKey(runtime, auth, machineId);
  return (
    <Sidebar key={preferenceKey} preferenceKey={preferenceKey} {...props} />
  );
});

function Sidebar({
  rightMainPanelMode,
  selectedWorkspace,
  repos,
  preferenceKey,
}: RightSidebarProps & { preferenceKey: string | null }) {
  const { t } = useTranslation('common');
  const diffs = useDiffs();
  const hostId = useHostId();
  const { expandTerminal, isTerminalExpanded } = useLogsPanel();
  const [panels, setPanels] = useState(() => readSidebarPanels(preferenceKey));
  const expanded = useUiPreferencesStore((s) => s.expanded);

  function updatePanels(next: SidebarPanel[]) {
    if (!preferenceKey) return;
    setPanels(next);
    saveSidebarPanels(preferenceKey, next);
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
      content:
        selectedWorkspace && !hostId ? (
          <WorkspaceFilesContainer workspaceId={selectedWorkspace.id} />
        ) : null,
    },
    reports: {
      title: 'Reports',
      persistKey: PERSIST_KEYS.reportsSection,
      expanded: true,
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

  const visibleSections = panels.flatMap(({ id, visible }) =>
    visible && sections[id].content ? [sections[id]] : []
  );
  if (
    rightMainPanelMode === RIGHT_MAIN_PANEL_MODES.CHANGES &&
    selectedWorkspace
  ) {
    visibleSections.unshift({
      title: 'Changes',
      persistKey: PERSIST_KEYS.changesSection,
      expanded: expanded[PERSIST_KEYS.changesSection] ?? true,
      content: (
        <FileTreeContainer
          key={selectedWorkspace.id}
          workspaceId={selectedWorkspace.id}
          diffs={diffs}
          className=""
        />
      ),
    });
  } else if (rightMainPanelMode === RIGHT_MAIN_PANEL_MODES.LOGS) {
    visibleSections.unshift({
      title: 'Logs',
      persistKey: PERSIST_KEYS.rightPanelprocesses,
      expanded: expanded[PERSIST_KEYS.processesSection] ?? true,
      content: <ProcessListContainer />,
    });
  } else if (
    rightMainPanelMode === RIGHT_MAIN_PANEL_MODES.PREVIEW &&
    selectedWorkspace
  ) {
    visibleSections.unshift({
      title: 'Preview',
      persistKey: PERSIST_KEYS.rightPanelPreview,
      expanded: expanded[PERSIST_KEYS.devServerSection] ?? true,
      content: (
        <PreviewControlsContainer
          workspaceId={selectedWorkspace.id}
          className=""
        />
      ),
    });
  }

  return (
    <div className="h-full border-l bg-secondary overflow-y-auto">
      <details className="border-b">
        <summary className="cursor-pointer px-base py-2 text-low hover:text-normal focus-visible:outline focus-visible:outline-1 focus-visible:-outline-offset-2 focus-visible:outline-brand">
          Customize panels
        </summary>
        <fieldset className="px-base pb-base" disabled={!preferenceKey}>
          <legend className="sr-only">
            Sidebar panel visibility and order
          </legend>
          <ol className="divide-y">
            {panels.map(({ id, visible }, index) => {
              const { title } = sections[id];
              return (
                <li
                  key={id}
                  className="flex items-center justify-between gap-half"
                >
                  <label className="flex min-h-9 flex-1 items-center gap-half">
                    <input
                      className="accent-brand"
                      type="checkbox"
                      checked={visible}
                      onChange={(event) =>
                        updatePanels(
                          panels.map((panel) =>
                            panel.id === id
                              ? { id, visible: event.target.checked }
                              : panel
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
                          if (atBoundary) return;
                          const button = event.currentTarget;
                          const next = panels.slice();
                          [next[index], next[destination]] = [
                            next[destination],
                            next[index],
                          ];
                          updatePanels(next);
                          requestAnimationFrame(() => button.focus());
                        }}
                      >
                        <Icon className="size-icon-sm" aria-hidden="true" />
                      </button>
                    );
                  })}
                </li>
              );
            })}
          </ol>
          <button
            type="button"
            className="min-h-9 text-low underline hover:text-normal focus-visible:outline focus-visible:outline-1 focus-visible:outline-brand"
            onClick={() => updatePanels(DEFAULT_SIDEBAR_PANELS)}
          >
            Restore defaults
          </button>
          <p role="status" className="sr-only">
            Panel order: {panels.map(({ id }) => sections[id].title).join(', ')}
          </p>
        </fieldset>
      </details>
      <div className="divide-y border-b">
        {visibleSections.map((section) => (
          <div
            key={section.persistKey}
            className="max-h-[max(50vh,400px)] flex flex-col overflow-hidden"
          >
            <CollapsibleSectionHeader
              title={section.title}
              persistKey={section.persistKey}
              defaultExpanded={expanded[section.persistKey] ?? section.expanded}
              actions={section.actions}
            >
              <div className="flex flex-1 border-t min-h-[200px] w-full overflow-auto">
                {section.content}
              </div>
            </CollapsibleSectionHeader>
          </div>
        ))}
      </div>
    </div>
  );
}
