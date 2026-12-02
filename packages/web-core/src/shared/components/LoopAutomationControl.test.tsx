import { createElement, type ReactNode } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { LoopAutomationStatus } from 'shared/types';
import { LoopAutomationControl } from './LoopAutomationControl';

const { mutate, handlers, passThrough } = vi.hoisted(() => ({
  mutate: vi.fn(),
  handlers: {} as {
    save?: () => void;
    toggle?: (next: boolean) => void;
  },
  passThrough: ({ children }: { children?: ReactNode }) => children,
}));

const unsetStatus: LoopAutomationStatus = { policy: null, pending_wakeups: [] };

vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}));
vi.mock('@/shared/hooks/useLoopAutomation', () => ({
  useLoopAutomation: () => ({
    status: unsetStatus,
    updatePolicy: { mutate, isPending: false },
    deleteWakeup: { mutate: vi.fn(), isPending: false },
  }),
}));
vi.mock('@bettercoding/ui/components/Switch', () => ({
  Switch: ({
    onCheckedChange,
  }: {
    onCheckedChange: (next: boolean) => void;
  }) => {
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
vi.mock('@bettercoding/ui/components/Tooltip', () => ({
  Tooltip: passThrough,
}));
vi.mock('@bettercoding/ui/components/Popover', () => ({
  Popover: passThrough,
  PopoverTrigger: passThrough,
  PopoverContent: passThrough,
}));

describe('LoopAutomationControl', () => {
  beforeEach(() => {
    mutate.mockClear();
    renderToStaticMarkup(
      createElement(LoopAutomationControl, { workspaceId: 'workspace' })
    );
  });

  it('saves settings without sending the switch value', () => {
    handlers.save?.();
    expect(mutate).toHaveBeenCalledTimes(1);
    expect(mutate.mock.calls[0][0]).not.toHaveProperty('enabled');
  });

  it('sends the switch value from the toggle', () => {
    handlers.toggle?.(false);
    expect(mutate).toHaveBeenCalledWith(
      expect.objectContaining({ enabled: false })
    );
  });
});
