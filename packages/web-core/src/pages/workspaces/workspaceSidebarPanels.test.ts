import { afterEach, expect, it, vi } from 'vitest';
import {
  readSidebarPanels,
  saveSidebarPanels,
  moveSidebarPanel,
  setSidebarPanelVisibility,
  subscribeSidebarPanels,
} from './workspaceSidebarPanels';

const profile = 'fixture-profile';
const defaults = [
  { id: 'notes', visible: true },
  { id: 'inputs', visible: true },
  { id: 'files', visible: true },
  { id: 'reports', visible: false },
  { id: 'git', visible: false },
  { id: 'terminal', visible: false },
];

function installStorage() {
  const entries = new Map<string, string>();
  const storage = {
    getItem: (key: string) => entries.get(key) ?? null,
    setItem: (key: string, value: string) => entries.set(key, value),
    removeItem: (key: string) => entries.delete(key),
  };
  vi.stubGlobal('localStorage', storage);
  return storage;
}

afterEach(() => vi.unstubAllGlobals());

it('saves a visibility toggle without changing panel order', () => {
  installStorage();
  const next = setSidebarPanelVisibility(
    readSidebarPanels(profile),
    'git',
    true
  );
  expect(saveSidebarPanels(profile, next)).toBe(true);
  expect(
    readSidebarPanels(profile)
      .filter((panel) => panel.visible)
      .map((panel) => panel.id)
  ).toEqual(['notes', 'inputs', 'files', 'git']);
  expect(setSidebarPanelVisibility(next, 'git', false)).toEqual(defaults);
});

it('moves one position in either direction and ignores both boundaries', () => {
  const panels = readSidebarPanels(null);
  expect(moveSidebarPanel(panels, 0, -1)).toBe(panels);
  expect(moveSidebarPanel(panels, 5, 1)).toBe(panels);
  const moved = moveSidebarPanel(panels, 0, 1);
  expect(moved.map((panel) => panel.id)).toEqual([
    'inputs',
    'notes',
    'files',
    'reports',
    'git',
    'terminal',
  ]);
  expect(moveSidebarPanel(moved, 1, -1)).toEqual(defaults);
});

it('removes the saved override when restoring defaults', () => {
  const storage = installStorage();
  saveSidebarPanels(profile, [{ id: 'notes', visible: false }]);
  expect(storage.getItem(profile)).not.toBeNull();
  expect(saveSidebarPanels(profile, null)).toBe(true);
  expect(storage.getItem(profile)).toBeNull();
  expect(readSidebarPanels(profile)).toEqual(defaults);
});

it('ignores malformed JSON and salvages valid entries in a partial preference', () => {
  const storage = installStorage();
  storage.setItem(profile, 'broken');
  expect(readSidebarPanels(profile)).toEqual(defaults);
  storage.setItem(
    profile,
    JSON.stringify([
      null,
      { id: 'missing', visible: true },
      { id: 'notes', visible: 'false' },
      { id: 'git', visible: true },
      { id: 'git', visible: false },
    ])
  );
  expect(readSidebarPanels(profile)).toEqual([
    { id: 'git', visible: true },
    ...defaults.filter((panel) => panel.id !== 'git'),
  ]);
});

it('keeps defaults readable and reports when storage refuses a write or reset', () => {
  const unavailable = () => {
    throw new Error('Storage unavailable');
  };
  vi.stubGlobal('localStorage', {
    getItem: unavailable,
    setItem: unavailable,
    removeItem: unavailable,
  });
  expect(readSidebarPanels(profile)).toEqual(defaults);
  expect(saveSidebarPanels(profile, [{ id: 'notes', visible: false }])).toBe(
    false
  );
  expect(saveSidebarPanels(profile, null)).toBe(false);
});

it('reads same-profile storage changes and ignores unrelated storage events', () => {
  const storage = installStorage();
  const window = new EventTarget();
  vi.stubGlobal('window', window);
  const seen: ReturnType<typeof readSidebarPanels>[] = [];
  const unsubscribe = subscribeSidebarPanels(profile, (panels) =>
    seen.push(panels)
  );
  const emit = (key: string | null, storageArea = storage) =>
    window.dispatchEvent(
      Object.assign(new Event('storage'), { key, storageArea })
    );
  saveSidebarPanels(profile, [{ id: 'notes', visible: false }]);
  emit('other-profile');
  emit(profile, { ...storage });
  expect(seen).toEqual([]);
  emit(profile);
  expect(seen[0]?.[0]).toEqual({ id: 'notes', visible: false });
  storage.removeItem(profile);
  emit(null);
  expect(seen[1]).toEqual(defaults);
  unsubscribe();
  emit(profile);
  expect(seen).toHaveLength(2);
});
