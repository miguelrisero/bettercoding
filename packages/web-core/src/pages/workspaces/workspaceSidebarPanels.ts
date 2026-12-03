import type { AuthContextValue } from '@/shared/hooks/auth/useAuth';
import type { AppRuntime } from '@/shared/hooks/useAppRuntime';

const PANEL_DEFAULTS = {
  notes: true,
  inputs: true,
  files: true,
  reports: false,
  git: false,
  terminal: false,
};
export type SidebarPanelId = keyof typeof PANEL_DEFAULTS;
export type SidebarPanel = { id: SidebarPanelId; visible: boolean };

export const DEFAULT_SIDEBAR_PANELS: SidebarPanel[] = (
  Object.keys(PANEL_DEFAULTS) as SidebarPanelId[]
).map((id) => ({ id, visible: PANEL_DEFAULTS[id] }));

export function sidebarPanelPreferenceKey(
  runtime: AppRuntime,
  auth: AuthContextValue,
  machineId: string | null
): string | null {
  if (!auth.isLoaded) return null;
  const profile = auth.isSignedIn
    ? auth.userId && `user:${auth.userId}`
    : runtime === 'local' && machineId && `local:${machineId}`;
  return profile ? `bettercoding.workspace-sidebar.panels:${profile}` : null;
}

export function readSidebarPanels(key: string | null): SidebarPanel[] {
  if (!key) return DEFAULT_SIDEBAR_PANELS;
  try {
    const stored: unknown = JSON.parse(localStorage.getItem(key) ?? 'null');
    if (!Array.isArray(stored)) return DEFAULT_SIDEBAR_PANELS;
    const missing = new Map(
      DEFAULT_SIDEBAR_PANELS.map((panel) => [panel.id, panel])
    );
    const result: SidebarPanel[] = [];
    for (const entry of stored) {
      if (
        !entry ||
        !missing.has(entry.id) ||
        typeof entry.visible !== 'boolean'
      )
        continue;
      result.push({ id: entry.id, visible: entry.visible });
      missing.delete(entry.id);
    }
    return [...result, ...missing.values()];
  } catch {
    return DEFAULT_SIDEBAR_PANELS;
  }
}

export function saveSidebarPanels(
  key: string,
  panels: SidebarPanel[] | null
): boolean {
  try {
    if (panels === null) localStorage.removeItem(key);
    else localStorage.setItem(key, JSON.stringify(panels));
    return true;
  } catch {
    return false;
  }
}

export function subscribeSidebarPanels(
  key: string,
  onChange: (panels: SidebarPanel[]) => void
) {
  function handleStorage(event: StorageEvent) {
    if (event.key !== key && event.key !== null) return;
    try {
      if (event.storageArea !== localStorage) return;
    } catch {
      return;
    }
    onChange(readSidebarPanels(key));
  }
  window.addEventListener('storage', handleStorage);
  return () => window.removeEventListener('storage', handleStorage);
}

export function setSidebarPanelVisibility(
  panels: SidebarPanel[],
  id: SidebarPanelId,
  visible: boolean
): SidebarPanel[] {
  return panels.map((panel) => (panel.id === id ? { id, visible } : panel));
}

export function moveSidebarPanel(
  panels: SidebarPanel[],
  index: number,
  offset: -1 | 1
): SidebarPanel[] {
  const destination = index + offset;
  if (
    index < 0 ||
    index >= panels.length ||
    destination < 0 ||
    destination >= panels.length
  )
    return panels;
  const next = panels.slice();
  [next[index], next[destination]] = [next[destination], next[index]];
  return next;
}
