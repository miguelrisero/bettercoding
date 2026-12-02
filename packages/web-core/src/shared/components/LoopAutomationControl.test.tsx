import { createElement, type ReactNode } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { LoopAutomationStatus } from 'shared/types';
import { LoopAutomationControl } from './LoopAutomationControl';

const { mutate, held, handlers, passThrough } = vi.hoisted(() => ({
  mutate: vi.fn(),
  held: { send: vi.fn(), discard: vi.fn() },
  handlers: {} as {
    checked?: boolean;
    save?: () => void;
    toggle?: (next: boolean) => void;
    icons: Record<string, (() => void) | undefined>;
  },
  passThrough: ({ children }: { children?: ReactNode }) => children,
}));

// An older host returns no policy for a workspace it has never stored.
const unsetStatus: LoopAutomationStatus = {
  policy: null,
  pending_wakeups: [],
  held_prompt: null,
};
const storedOnStatus: LoopAutomationStatus = {
  policy: {
    workspace_id: 'workspace',
    enabled: true,
    retry_interval_secs: BigInt(600),
    continuation_prompt: 'Continue.',
    max_attempts: BigInt(50),
    attempts_used: BigInt(0),
    updated_at: '2026-01-01T00:00:00Z',
  },
  pending_wakeups: [],
  held_prompt: null,
};
let status = unsetStatus;

vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}));
vi.mock('@/shared/hooks/useLoopAutomation', () => ({
  useLoopAutomation: () => ({
    status,
    updatePolicy: { mutate, isPending: false },
    deleteWakeup: { mutate: vi.fn(), isPending: false },
    sendHeldPrompt: { mutate: held.send, isPending: false },
    discardHeldPrompt: { mutate: held.discard, isPending: false },
  }),
}));
vi.mock('@bettercoding/ui/components/Switch', () => ({
  Switch: ({
    checked,
    onCheckedChange,
  }: {
    checked: boolean;
    onCheckedChange: (next: boolean) => void;
  }) => {
    handlers.checked = checked;
    handlers.toggle = onCheckedChange;
    return null;
  },
}));
vi.mock('@bettercoding/ui/components/Button', () => ({
  Button: ({ onClick }: { onClick: () => void }) => {
    handlers.save = onClick;
    return null;
  },
}));
vi.mock('@bettercoding/ui/components/IconButton', () => ({
  IconButton: ({
    onClick,
    'aria-label': label,
  }: {
    onClick?: () => void;
    'aria-label': string;
  }) => {
    handlers.icons[label] = onClick;
    return null;
  },
}));
vi.mock('@bettercoding/ui/components/Tooltip', () => ({
  Tooltip: passThrough,
}));
vi.mock('@bettercoding/ui/components/Popover', () => ({
  Popover: passThrough,
  PopoverTrigger: passThrough,
  PopoverContent: passThrough,
}));

const render = (next: LoopAutomationStatus) => {
  status = next;
  handlers.icons = {};
  return renderToStaticMarkup(
    createElement(LoopAutomationControl, { workspaceId: 'workspace' })
  );
};

describe('LoopAutomationControl', () => {
  beforeEach(() => {
    mutate.mockClear();
    held.send.mockClear();
    held.discard.mockClear();
  });

  it('shows OFF when the host returns no policy', () => {
    render(unsetStatus);
    expect(handlers.checked).toBe(false);
  });

  it('saves settings with the shown switch and toggled false', () => {
    render(storedOnStatus);
    handlers.save?.();
    expect(mutate).toHaveBeenCalledTimes(1);
    expect(mutate.mock.calls[0][0]).toMatchObject({
      enabled: true,
      toggled: false,
    });
  });

  it('sends the switch value from the toggle with toggled true', () => {
    render(storedOnStatus);
    handlers.toggle?.(false);
    expect(mutate).toHaveBeenCalledWith(
      expect.objectContaining({ enabled: false, toggled: true })
    );
  });

  it('shows a held prompt with only a discard for its row, even when OFF', () => {
    const row = { session_id: 'session', prompt: 'Continue.' };
    const html = render({ ...unsetStatus, held_prompt: row });
    expect(html).toContain('Continue.');
    expect(handlers.icons['loopAutomation.sendHeldPrompt']).toBeUndefined();

    handlers.icons['loopAutomation.discardHeldPrompt']?.();
    expect(held.discard).toHaveBeenCalledWith(row);
  });

  it('shows no held prompt when the host reports none', () => {
    render(storedOnStatus);
    expect(handlers.icons['loopAutomation.discardHeldPrompt']).toBeUndefined();
  });
});
