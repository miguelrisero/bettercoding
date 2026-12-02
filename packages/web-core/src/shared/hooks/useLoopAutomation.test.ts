import { describe, expect, it, vi } from 'vitest';
import { upsertBody } from './useLoopAutomation';

vi.mock('@/shared/lib/api', () => ({ loopAutomationApi: {} }));

describe('upsertBody', () => {
  it('always sends a boolean switch, which older hosts require', () => {
    const save = upsertBody({
      enabled: false,
      toggled: false,
      retryIntervalSecs: 600,
    });
    expect(save).toMatchObject({ enabled: false, toggled: false });
  });

  it('marks a toggle so newer hosts apply it', () => {
    expect(upsertBody({ enabled: true, toggled: true })).toMatchObject({
      enabled: true,
      toggled: true,
    });
  });
});
