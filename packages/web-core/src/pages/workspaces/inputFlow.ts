import type { InputAnswer, InputDetail } from 'shared/types';
import type { InputSort } from '@/shared/stores/useUiPreferencesStore';
import { TAP_SLOP_PX } from '@/shared/lib/terminalTouchGestures';

const RECOMMENDED = /\s*\(recommended\)\s*$/i;

export function splitRecommended(label: string): {
  label: string;
  recommended: boolean;
} {
  return RECOMMENDED.test(label)
    ? { label: label.replace(RECOMMENDED, ''), recommended: true }
    : { label, recommended: false };
}

export function compareInputs(
  a: InputDetail,
  b: InputDetail,
  sort: InputSort
): number {
  const age = Date.parse(a.input.created_at) - Date.parse(b.input.created_at);
  return (
    (sort === 'priority'
      ? a.input.priority.localeCompare(b.input.priority) || age
      : -age) || a.input.id.localeCompare(b.input.id)
  );
}

// Place the current detail in the selected order even after it leaves Pending.
export function nextOpenInput(
  inputs: InputDetail[],
  current: InputDetail,
  sort: InputSort
): string | null {
  current = inputs.find((d) => d.input.id === current.input.id) ?? current;
  const open = inputs
    .filter((d) => d.input.status === 'open' && d.input.id !== current.input.id)
    .sort((a, b) => compareInputs(a, b, sort));
  return (
    open.find((d) => compareInputs(d, current, sort) > 0)?.input.id ??
    open[0]?.input.id ??
    null
  );
}

export const inputStatusLabel: Record<string, string> = {
  open: 'Needs answer',
  answered: 'Answered',
  closed: 'Closed',
  cancelled: 'Cancelled',
  expired: 'Expired',
};

// The selection epoch also detects closing and reopening the same Input.
export function inputNavigationIsCurrent(
  started: number,
  current: number,
  fromId: string,
  selectedId: string | null
): boolean {
  return started === current && selectedId === fromId;
}

// Use the app's touch slop so taps and small movements cannot change cards.
export function inputSwipeStep(dx: number, dy: number): -1 | 1 | null {
  if (Math.abs(dx) <= TAP_SLOP_PX || Math.abs(dx) <= Math.abs(dy)) return null;
  return dx < 0 ? 1 : -1;
}

export function readInputDraft(
  storage: Pick<Storage, 'getItem'>,
  key: string,
  followUpKey: string,
  useSavedMessage: boolean
): InputAnswer {
  const saved: InputAnswer | null = JSON.parse(storage.getItem(key) ?? 'null');
  return {
    choice_id: saved?.choice_id ?? null,
    text:
      saved?.text || (useSavedMessage ? storage.getItem(followUpKey) : null),
  };
}

export type PriorInputDraft = { key: string; answer: InputAnswer };

export function consumeInputDraft(
  drafts: Map<string, InputAnswer>,
  key: string,
  submitted: InputAnswer
): InputAnswer | null {
  if (drafts.get(key) !== submitted) return null;
  // A newer version may still hold a copy of the submitted draft.
  const empty = { choice_id: null, text: null };
  drafts.set(key, empty);
  return empty;
}

export function availablePriorInputDraft(
  prior: PriorInputDraft | null,
  drafts: ReadonlyMap<string, InputAnswer>,
  busy: boolean
): InputAnswer | null {
  if (busy || !prior) return null;
  const answer = drafts.get(prior.key) ?? prior.answer;
  return answer.choice_id || answer.text ? answer : null;
}
