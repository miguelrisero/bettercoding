import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  useSyncExternalStore,
} from 'react';
import { useTranslation } from 'react-i18next';
import { Group, Layout, Panel, Separator } from 'react-resizable-panels';
import type { CreateModeInitialState } from '@/shared/types/createMode';
import { useWorkspaceContext } from '@/shared/hooks/useWorkspaceContext';
import { usePageTitle } from '@/shared/hooks/usePageTitle';
import { useIsMobile } from '@/shared/hooks/useIsMobile';
import { useHostId } from '@/shared/providers/HostIdProvider';
import { useMobileActiveTab } from '@/shared/stores/useUiPreferencesStore';
import { cn } from '@/shared/lib/utils';
import { CreateModeProvider } from '@/features/create-mode/model/CreateModeProvider';
import {
  consumeCreateModeSeedState,
  getCreateModeSeedVersion,
  subscribeCreateModeSeedState,
} from '@/features/create-mode/model/createModeSeedStore';
import { ReviewProvider } from '@/shared/hooks/ReviewProvider';
import { ChangesViewProvider } from '@/shared/hooks/ChangesViewProvider';
import { WorkspacesSidebarContainer } from './WorkspacesSidebarContainer';
import { CliMainPane } from './CliMainPane';
import { LogsContentContainer } from './LogsContentContainer';
import {
  WorkspacesMainContainer,
  type WorkspacesMainContainerHandle,
} from './WorkspacesMainContainer';
import { RightSidebar } from './RightSidebar';
import {
  WorkspaceInputsContainer,
  WorkspaceInputViewer,
} from './WorkspaceInputsContainer';
import { WorkspaceFilesContainer } from './WorkspaceFilesContainer';
import { ChangesPanelContainer } from './ChangesPanelContainer';
import { CreateChatBoxContainer } from '@/shared/components/CreateChatBoxContainer';
import { PreviewBrowserContainer } from './PreviewBrowserContainer';
import {
  WORKSPACES_GUIDE_ID,
  WorkspacesGuideDialog,
} from '@/shared/dialogs/shared/WorkspacesGuideDialog';
import { useUserSystem } from '@/shared/hooks/useUserSystem';

import {
  PERSIST_KEYS,
  usePaneSize,
  useWorkspacePanelState,
  RIGHT_MAIN_PANEL_MODES,
} from '@/shared/stores/useUiPreferencesStore';
import { useAppNavigation } from '@/shared/hooks/useAppNavigation';
import { cliTabId, useTerminal } from '@/shared/hooks/useTerminal';
import { blurActiveTerminalTextarea } from '@/shared/lib/blurActiveTerminalTextarea';
import { retainedPaneWorkspace } from '@/shared/lib/paneRetention';
import {
  WorkspaceSidebarGroup,
  SIDEBAR_SEPARATOR_WIDTH,
} from './WorkspaceSidebarGroup';
import {
  PANEL_GUTTER,
  readSidebarWidth,
  writeSidebarWidth,
  WORKSPACE_CENTER_MIN_WIDTH,
} from './workspaceSidebarWidths';

export function WorkspacesLayout() {
  const appNavigation = useAppNavigation();
  const {
    workspaceId,
    workspace: selectedWorkspace,
    activeWorkspaces,
    isLoading,
    isCreateMode,
    selectedSession,
    selectedSessionId,
    sessions,
    isSessionsLoading,
    selectSession,
    repos,
    isNewSessionMode,
    startNewSession,
  } = useWorkspaceContext();
  const selectedWorkspaceStatus = activeWorkspaces.find(
    (workspace) => workspace.id === selectedWorkspace?.id
  );
  const cliSessionActive = Boolean(
    selectedWorkspaceStatus?.isRunning &&
      !selectedWorkspaceStatus.isExecutorRunning
  );

  const { t } = useTranslation('common');
  usePageTitle(
    isCreateMode ? t('workspaces.newWorkspace') : selectedWorkspace?.name
  );

  const seedVersion = useSyncExternalStore(
    subscribeCreateModeSeedState,
    getCreateModeSeedVersion,
    getCreateModeSeedVersion
  );
  const consumedSeedVersionRef = useRef(0);
  const [createModeSeed, setCreateModeSeed] = useState<{
    version: number;
    state: CreateModeInitialState | null;
  }>({
    version: 0,
    state: null,
  });

  useEffect(() => {
    if (!isCreateMode) {
      consumedSeedVersionRef.current = 0;
      setCreateModeSeed((current) =>
        current.version === 0 && current.state === null
          ? current
          : { version: 0, state: null }
      );
      return;
    }

    if (seedVersion === 0 || seedVersion === consumedSeedVersionRef.current) {
      return;
    }

    consumedSeedVersionRef.current = seedVersion;
    setCreateModeSeed({
      version: seedVersion,
      state: consumeCreateModeSeedState(),
    });
  }, [isCreateMode, seedVersion]);

  const createModeProviderKey =
    createModeSeed.version > 0
      ? `create-mode-seed-${createModeSeed.version}`
      : 'create-mode-seed-default';

  const isMobile = useIsMobile();
  const [leftSidebarWidth, setLeftSidebarWidth] = useState(() =>
    readSidebarWidth('left')
  );
  const [rightSidebarWidth, setRightSidebarWidth] = useState(() =>
    readSidebarWidth('right')
  );
  const saveLeftSidebarWidth = useCallback((width: number) => {
    setLeftSidebarWidth(writeSidebarWidth('left', width));
  }, []);
  const saveRightSidebarWidth = useCallback((width: number) => {
    setRightSidebarWidth(writeSidebarWidth('right', width));
  }, []);
  const [mobileTab] = useMobileActiveTab();
  const hostId = useHostId();
  const mainContainerRef = useRef<WorkspacesMainContainerHandle>(null);

  useLayoutEffect(() => {
    // Mobile panes stay mounted under `hidden`; release xterm focus when its
    // pane is hidden so the iOS keyboard and visual-viewport pan can settle.
    // This must stay layout-phase: `display:none` style recalculation can reset
    // activeElement to <body> before a passive effect gets a chance to blur the
    // textarea, leaving the iOS keyboard open.
    if (isMobile && mobileTab !== 'chat') {
      blurActiveTerminalTextarea();
    }
  }, [isMobile, mobileTab]);

  const handleScrollToBottom = useCallback(
    (behavior: 'auto' | 'smooth' = 'smooth') => {
      mainContainerRef.current?.scrollToBottom(behavior);
    },
    []
  );

  const handleWorkspaceCreated = useCallback(
    (workspaceId: string) => {
      appNavigation.goToWorkspace(workspaceId);
    },
    [appNavigation]
  );

  // Use workspace-specific panel state (pass undefined when in create mode)
  const {
    isLeftSidebarVisible,
    isLeftMainPanelVisible,
    isRightSidebarVisible,
    rightMainPanelMode,
    mainPaneMode,
    setLeftSidebarVisible,
    setLeftMainPanelVisible,
    setMainPaneMode,
  } = useWorkspacePanelState(isCreateMode ? undefined : workspaceId);

  const { config, loading: configLoading } = useUserSystem();
  const hasAutoShownWorkspacesGuide = useRef(false);

  // Auto-show Workspaces Guide on first visit; the dialog marks it seen.
  // Phones skip it (it would cover the whole screen) and keep it unseen for
  // a later desktop visit; the command bar's Workspaces Guide action opens
  // it on demand.
  useEffect(() => {
    if (hasAutoShownWorkspacesGuide.current) return;
    if (isMobile || configLoading || !config) return;

    const seenFeatures = config.showcases?.seen_features ?? [];
    if (seenFeatures.includes(WORKSPACES_GUIDE_ID)) return;

    hasAutoShownWorkspacesGuide.current = true;

    WorkspacesGuideDialog.show().finally(() => WorkspacesGuideDialog.hide());
  }, [isMobile, configLoading, config]);

  // Ensure left panels visible when right main panel hidden
  useEffect(() => {
    if (rightMainPanelMode === null) {
      setLeftSidebarVisible(true);
      if (!isLeftMainPanelVisible) setLeftMainPanelVisible(true);
    }
  }, [
    isLeftMainPanelVisible,
    rightMainPanelMode,
    setLeftSidebarVisible,
    setLeftMainPanelVisible,
  ]);

  // ── CLI pane retention ─────────────────────────────────────────────
  // Once shown, the selected workspace's CLI pane stays mounted under
  // `hidden` while chat is shown, so the chat/CLI toggle reuses the live
  // socket and xterm buffer instead of reattaching tmux. The socket belongs
  // to the selected workspace: it closes when the selection changes or the
  // layout unmounts, never on a mode toggle.
  const { closeTab } = useTerminal();
  const cliWorkspaceId = isCreateMode ? null : (selectedWorkspace?.id ?? null);
  const cliShown = mainPaneMode === 'cli' && cliWorkspaceId !== null;
  const [cliRetainedFor, setCliRetainedFor] = useState<string | null>(null);
  // Derived during render (React's "adjust state on prop change" pattern)
  // so the pane mounts in the same commit as the toggle; the effect below
  // owns the closeTab side effect.
  const nextCliRetainedFor = retainedPaneWorkspace(
    cliRetainedFor,
    cliWorkspaceId,
    cliShown
  );
  if (nextCliRetainedFor !== cliRetainedFor) {
    setCliRetainedFor(nextCliRetainedFor);
  }

  useEffect(() => {
    if (!nextCliRetainedFor) return;
    return () => closeTab(nextCliRetainedFor, cliTabId(nextCliRetainedFor));
  }, [nextCliRetainedFor, closeTab]);

  const cliPaneRef = useRef<HTMLDivElement>(null);
  const chatPaneRef = useRef<HTMLDivElement>(null);
  const pausedChatAnimationsRef = useRef<Animation[]>([]);
  useLayoutEffect(() => {
    // `inert` keeps the hidden chat out of focus, pointer and accessibility
    // trees, so its composer or approval buttons never take input meant for
    // the CLI. Running animations (e.g. running dots) would keep scheduling
    // frames; pause them while CLI is shown and resume on return.
    if (chatPaneRef.current) chatPaneRef.current.inert = cliShown;
    if (cliShown) {
      pausedChatAnimationsRef.current = (
        chatPaneRef.current?.getAnimations({ subtree: true }) ?? []
      ).filter((animation) => animation.playState === 'running');
      pausedChatAnimationsRef.current.forEach((animation) => animation.pause());
    } else {
      pausedChatAnimationsRef.current.forEach((animation) => {
        if (animation.playState === 'paused') animation.play();
      });
      pausedChatAnimationsRef.current = [];
    }
  }, [cliShown]);
  useLayoutEffect(() => {
    // A hidden xterm textarea or chat editor can keep focus (iOS does not
    // blur a hidden element), which leaves the on-screen keyboard open over
    // the shown pane. Layout-phase for the same reason as the mobile-tab blur
    // above.
    const hiddenPane = cliShown ? chatPaneRef.current : cliPaneRef.current;
    const active = document.activeElement;
    if (active instanceof HTMLElement && hiddenPane?.contains(active)) {
      active.blur();
    }
  }, [cliShown]);

  // The chat pane is retained the same way, so returning from CLI reuses its
  // loaded history and scroll position instead of re-streaming every
  // execution process log. It mounts only once chat has been shown for the
  // workspace, so opening a workspace in CLI mode loads no chat history.
  const [chatRetainedFor, setChatRetainedFor] = useState<string | null>(null);
  const nextChatRetainedFor = retainedPaneWorkspace(
    chatRetainedFor,
    cliWorkspaceId,
    !cliShown
  );
  if (nextChatRetainedFor !== chatRetainedFor) {
    setChatRetainedFor(nextChatRetainedFor);
  }

  const cliPane = nextCliRetainedFor ? (
    <div ref={cliPaneRef} className={cn('h-full', !cliShown && 'hidden')}>
      <CliMainPane
        workspaceId={nextCliRetainedFor}
        visible={cliShown}
        onBackToChat={() => setMainPaneMode('chat')}
        // Mid-switch, selectedSession can briefly still be the previous
        // workspace's; never hand a foreign session to the terminal resume.
        sessionId={
          selectedSession?.workspace_id === nextCliRetainedFor
            ? selectedSessionId
            : undefined
        }
        sessionsReady={!isSessionsLoading}
        // Hold the terminal back while the chat executor runs (e.g. a
        // just-created workspace's initial prompt) — it would otherwise bake
        // a conversation-less tmux session and split work between chat and
        // CLI. Streams live via the workspaces WebSocket.
        executorRunning={selectedWorkspaceStatus?.isExecutorRunning ?? false}
        codingAgentRunning={
          selectedWorkspaceStatus?.isCodingAgentRunning ?? false
        }
        cliRunning={cliSessionActive}
      />
    </div>
  ) : null;

  // Chat/CLI slot shared by the mobile chat tab and the desktop left-main
  // panel. The CLI pane keeps one tree position, so a mode toggle never
  // remounts it; phones switch with the navbar's terminal button.
  const mainPaneContent = isCreateMode ? (
    <CreateChatBoxContainer onWorkspaceCreated={handleWorkspaceCreated} />
  ) : (
    <>
      {cliPane}
      {(!cliShown || nextChatRetainedFor !== null) && (
        // Hidden chat keeps its box below the CLI pane (clipped by the
        // panel). `content-visibility: hidden` skips its style, layout and
        // paint but keeps its layout state, so the list returns with the same
        // rows and scroll offset instead of re-measuring from zero.
        // `invisible` hides it where content-visibility is unsupported.
        <div
          ref={chatPaneRef}
          className={cn(
            'h-full',
            cliShown && 'invisible [content-visibility:hidden]'
          )}
        >
          <WorkspacesMainContainer
            ref={mainContainerRef}
            selectedWorkspace={selectedWorkspace ?? null}
            selectedSession={selectedSession}
            selectedSessionId={selectedSessionId}
            sessions={sessions}
            repos={repos}
            onSelectSession={selectSession}
            isLoading={isLoading}
            isSessionsLoading={isSessionsLoading}
            isNewSessionMode={isNewSessionMode}
            onStartNewSession={startNewSession}
            cliSessionActive={cliSessionActive}
            visible={!cliShown}
          />
        </div>
      )}
    </>
  );

  const [rightMainPanelSize, setRightMainPanelSize] = usePaneSize(
    PERSIST_KEYS.rightMainPanel,
    50
  );

  const defaultLayout: Layout =
    typeof rightMainPanelSize === 'number'
      ? {
          'left-main': 100 - rightMainPanelSize,
          'right-main': rightMainPanelSize,
        }
      : { 'left-main': 50, 'right-main': 50 };

  const layoutTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    return () => {
      if (layoutTimerRef.current) clearTimeout(layoutTimerRef.current);
    };
  }, []);

  const onLayoutChange = useCallback(
    (layout: Layout) => {
      if (isLeftMainPanelVisible && rightMainPanelMode !== null) {
        if (layoutTimerRef.current) clearTimeout(layoutTimerRef.current);
        layoutTimerRef.current = setTimeout(() => {
          setRightMainPanelSize(layout['right-main']);
        }, 150);
      }
    },
    [isLeftMainPanelVisible, rightMainPanelMode, setRightMainPanelSize]
  );

  // ── Mobile layout ──────────────────────────────────────────────────
  // These seven panes must stay in lockstep with MobileTabId
  // (packages/ui/src/components/Navbar.tsx) and MobileTab
  // (packages/web-core/src/shared/stores/useUiPreferencesStore.ts). Adding a
  // tab to those unions without a matching pane here compiles cleanly but
  // silently renders a dead tab button.
  // Uses `hidden` CSS class (NOT conditional rendering) to preserve
  // WebSocket connections and scroll positions across tab switches.
  if (isMobile) {
    const mobileContent = (
      <ReviewProvider workspaceId={selectedWorkspace?.id}>
        <ChangesViewProvider>
          <div className="flex flex-col h-full min-h-0">
            {/* Workspaces tab */}
            <div
              className={cn(
                'flex-1 min-h-0 overflow-hidden',
                mobileTab !== 'workspaces' && 'hidden'
              )}
            >
              <WorkspacesSidebarContainer
                onScrollToBottom={handleScrollToBottom}
              />
            </div>

            {/* Chat tab */}
            <div
              className={cn(
                'flex-1 min-h-0 overflow-hidden',
                mobileTab !== 'chat' && 'hidden'
              )}
            >
              {mainPaneContent}
            </div>

            {/* Changes tab */}
            <div
              className={cn(
                'flex-1 min-h-0 overflow-hidden',
                mobileTab !== 'changes' && 'hidden'
              )}
            >
              {selectedWorkspace?.id && (
                <ChangesPanelContainer
                  className=""
                  workspaceId={selectedWorkspace.id}
                />
              )}
            </div>

            {/* Logs tab */}
            <div
              className={cn(
                'flex-1 min-h-0 overflow-hidden',
                mobileTab !== 'logs' && 'hidden'
              )}
            >
              <LogsContentContainer className="" />
            </div>

            {/* Preview tab */}
            <div
              className={cn(
                'flex-1 min-h-0 overflow-hidden',
                mobileTab !== 'preview' && 'hidden'
              )}
            >
              {selectedWorkspace?.id && (
                <PreviewBrowserContainer
                  workspaceId={selectedWorkspace.id}
                  className=""
                />
              )}
            </div>

            {/* Git tab */}
            <div
              className={cn(
                'flex-1 min-h-0 overflow-hidden',
                mobileTab !== 'git' && 'hidden'
              )}
            >
              {selectedWorkspace && !isCreateMode && (
                <RightSidebar
                  rightMainPanelMode={rightMainPanelMode}
                  selectedWorkspace={selectedWorkspace}
                  repos={repos}
                />
              )}
            </div>

            {/* Files tab */}
            <div
              className={cn(
                'flex-1 min-h-0 overflow-hidden',
                mobileTab !== 'files' ? 'hidden' : 'flex flex-col'
              )}
            >
              {selectedWorkspace?.id && !hostId && (
                <WorkspaceFilesContainer workspaceId={selectedWorkspace.id} />
              )}
            </div>
            <div
              className={cn(
                'flex-1 min-h-0 overflow-auto',
                mobileTab !== 'inputs' && 'hidden'
              )}
            >
              {selectedWorkspace && (
                <WorkspaceInputsContainer
                  key={selectedWorkspace.id}
                  workspaceId={selectedWorkspace.id}
                />
              )}
            </div>
          </div>
        </ChangesViewProvider>
      </ReviewProvider>
    );

    return (
      <div className="flex flex-1 min-h-0 h-full">
        {selectedWorkspace && (
          <WorkspaceInputViewer
            key={selectedWorkspace.id}
            workspaceId={selectedWorkspace.id}
          />
        )}
        <div className="flex-1 min-w-0 h-full">
          {isCreateMode ? (
            <CreateModeProvider
              key={createModeProviderKey}
              initialState={createModeSeed.state}
            >
              {mobileContent}
            </CreateModeProvider>
          ) : (
            mobileContent
          )}
        </div>
      </div>
    );
  }

  // Beside a visible sidebar the resize handle is the left gutter.
  const panelGutterLeft = isLeftSidebarVisible ? 0 : PANEL_GUTTER;

  const mainContent = (
    <ReviewProvider workspaceId={selectedWorkspace?.id}>
      <ChangesViewProvider>
        <WorkspaceSidebarGroup
          side="right"
          width={rightSidebarWidth}
          onWidthChange={saveRightSidebarWidth}
          contentMinWidth={WORKSPACE_CENTER_MIN_WIDTH}
          sidebar={
            isRightSidebarVisible && !isCreateMode ? (
              <RightSidebar
                rightMainPanelMode={rightMainPanelMode}
                selectedWorkspace={selectedWorkspace}
                repos={repos}
              />
            ) : null
          }
        >
          <Group
            orientation="horizontal"
            className="flex-1 min-w-0 h-full"
            defaultLayout={defaultLayout}
            onLayoutChange={onLayoutChange}
          >
            {isLeftMainPanelVisible && (
              <Panel
                id="left-main"
                minSize="20%"
                className="min-w-0 h-full overflow-hidden"
              >
                {mainPaneContent}
              </Panel>
            )}

            {isLeftMainPanelVisible && rightMainPanelMode !== null && (
              <Separator
                id="main-separator"
                className="w-1 bg-transparent hover:bg-brand/50 transition-colors cursor-col-resize"
              />
            )}

            {rightMainPanelMode !== null && (
              <Panel
                id="right-main"
                minSize="20%"
                className="min-w-0 h-full overflow-hidden"
              >
                {rightMainPanelMode === RIGHT_MAIN_PANEL_MODES.CHANGES &&
                  selectedWorkspace?.id && (
                    <ChangesPanelContainer
                      className=""
                      workspaceId={selectedWorkspace.id}
                    />
                  )}
                {rightMainPanelMode === RIGHT_MAIN_PANEL_MODES.LOGS && (
                  <LogsContentContainer className="" />
                )}
                {rightMainPanelMode === RIGHT_MAIN_PANEL_MODES.PREVIEW &&
                  selectedWorkspace?.id && (
                    <PreviewBrowserContainer
                      workspaceId={selectedWorkspace.id}
                      className=""
                    />
                  )}
              </Panel>
            )}
          </Group>
        </WorkspaceSidebarGroup>
      </ChangesViewProvider>
    </ReviewProvider>
  );

  return (
    <div className="flex flex-1 min-h-0 h-full">
      {selectedWorkspace && (
        <WorkspaceInputViewer
          key={selectedWorkspace.id}
          workspaceId={selectedWorkspace.id}
        />
      )}
      <div className="flex-1 min-w-0 h-full overflow-x-auto">
        <WorkspaceSidebarGroup
          side="left"
          width={leftSidebarWidth}
          onWidthChange={saveLeftSidebarWidth}
          contentMinWidth={
            WORKSPACE_CENTER_MIN_WIDTH +
            (isRightSidebarVisible && !isCreateMode
              ? rightSidebarWidth + SIDEBAR_SEPARATOR_WIDTH
              : 0) +
            panelGutterLeft +
            PANEL_GUTTER
          }
          sidebar={
            isLeftSidebarVisible ? (
              <WorkspacesSidebarContainer
                onScrollToBottom={handleScrollToBottom}
              />
            ) : null
          }
        >
          {/* The page panel floats on the window ink with an 8px gutter; the
              left resize handle is the gutter beside the sidebar. */}
          <div
            className="h-full"
            style={{
              paddingTop: PANEL_GUTTER,
              paddingLeft: panelGutterLeft,
              paddingRight: PANEL_GUTTER,
              paddingBottom: PANEL_GUTTER,
            }}
          >
            <div className="surface-panel h-full">
              {isCreateMode ? (
                <CreateModeProvider
                  key={createModeProviderKey}
                  initialState={createModeSeed.state}
                >
                  {mainContent}
                </CreateModeProvider>
              ) : (
                mainContent
              )}
            </div>
          </div>
        </WorkspaceSidebarGroup>
      </div>
    </div>
  );
}
