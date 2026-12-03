import { createElement, type ComponentProps } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { expect, it, vi } from 'vitest';
import {
  AuthContext,
  type AuthContextValue,
} from '@/shared/hooks/auth/useAuth';
import { AppRuntimeProvider } from '@/shared/hooks/useAppRuntime';
import {
  UserSystemContext,
  type UserSystemContextType,
} from '@/shared/hooks/useUserSystem';
import { RIGHT_MAIN_PANEL_MODES } from '@/shared/stores/useUiPreferencesStore';
import { RightSidebar } from './RightSidebar';
import {
  saveSidebarPanels,
  sidebarPanelPreferenceKey,
} from './workspaceSidebarPanels';

// Keep the sidebar and its headers real. The panel bodies have independent
// providers and backend calls that do not determine their placement.
vi.mock('./FileTreeContainer', () => ({ FileTreeContainer: () => null }));
vi.mock('./ProcessListContainer', () => ({ ProcessListContainer: () => null }));
vi.mock('./PreviewControlsContainer', () => ({
  PreviewControlsContainer: () => null,
}));
vi.mock('./GitPanelContainer', () => ({ GitPanelContainer: () => null }));
vi.mock('@/shared/components/TerminalPanelContainer', () => ({
  TerminalPanelContainer: () => null,
}));
vi.mock('./WorkspaceNotesContainer', () => ({
  WorkspaceNotesContainer: () => null,
}));
vi.mock('./WorkspaceFilesContainer', () => ({
  WorkspaceFilesContainer: () => null,
}));
vi.mock('./WorkspaceInputsContainer', () => ({
  WorkspaceInputsContainer: () => null,
}));
vi.mock('./WorkspaceReportsContainer', () => ({
  WorkspaceReportsContainer: () => null,
}));
vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: () => 'Notes' }),
}));

const local = { isLoaded: true, isSignedIn: false, userId: null };
const account = (userId: string): AuthContextValue => ({
  isLoaded: true,
  isSignedIn: true,
  userId,
});
const machineId = 'synthetic-profile';
const system = { machineId } as UserSystemContextType;

type SidebarProps = ComponentProps<typeof RightSidebar>;

function renderSidebar(
  auth = local as AuthContextValue,
  props: Partial<SidebarProps> = {}
) {
  return renderToStaticMarkup(
    createElement(AppRuntimeProvider, {
      runtime: 'local',
      children: createElement(
        AuthContext.Provider,
        { value: auth },
        createElement(
          UserSystemContext.Provider,
          { value: system },
          createElement(RightSidebar, {
            rightMainPanelMode: null,
            selectedWorkspace: {
              id: 'fixture',
            } as SidebarProps['selectedWorkspace'],
            repos: [],
            ...props,
          })
        )
      ),
    })
  );
}

function headings(html: string) {
  return [
    ...html.matchAll(
      /<button[^>]+aria-expanded[^>]*><span[^>]*>([^<]+)<\/span>/g
    ),
  ].map(([, label]) => label);
}

it('shows Notes, Inputs, and Files in order on a fresh local profile', () => {
  expect(headings(renderSidebar())).toEqual(['Notes', 'Inputs', 'Files']);
});

it('restores a saved panel order and visibility only for its profile', () => {
  const entries = new Map<string, string>();
  vi.stubGlobal('localStorage', {
    getItem: (key: string) => entries.get(key) ?? null,
    setItem: (key: string, value: string) => entries.set(key, value),
  });
  try {
    const userA = account('a');
    const userB = account('b');
    saveSidebarPanels(sidebarPanelPreferenceKey('local', userA, machineId)!, [
      { id: 'git', visible: true },
      { id: 'files', visible: true },
      { id: 'inputs', visible: false },
      { id: 'notes', visible: true },
    ]);
    saveSidebarPanels(sidebarPanelPreferenceKey('local', local, machineId)!, [
      { id: 'reports', visible: true },
    ]);

    expect(headings(renderSidebar(userA))).toEqual(['Git', 'Files', 'Notes']);
    expect(headings(renderSidebar(userB))).toEqual([
      'Notes',
      'Inputs',
      'Files',
    ]);
    expect(headings(renderSidebar())).toEqual([
      'Reports',
      'Notes',
      'Inputs',
      'Files',
    ]);
    expect(headings(renderSidebar({ ...userA, isLoaded: false }))).toEqual([
      'Notes',
      'Inputs',
      'Files',
    ]);
    expect(headings(renderSidebar(userA))).toEqual(['Git', 'Files', 'Notes']);
  } finally {
    vi.unstubAllGlobals();
  }
});

it('keeps task sections above the available configurable panels', () => {
  expect(
    headings(
      renderSidebar(local, {
        rightMainPanelMode: RIGHT_MAIN_PANEL_MODES.CHANGES,
      })
    )
  ).toEqual(['Changes', 'Notes', 'Inputs', 'Files']);
  expect(
    headings(
      renderSidebar(local, {
        rightMainPanelMode: RIGHT_MAIN_PANEL_MODES.PREVIEW,
      })
    )
  ).toEqual(['Preview', 'Notes', 'Inputs', 'Files']);
  expect(
    headings(
      renderSidebar(local, {
        rightMainPanelMode: RIGHT_MAIN_PANEL_MODES.LOGS,
        selectedWorkspace: undefined,
      })
    )
  ).toEqual(['Logs', 'Notes']);
});
