import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { loopAutomationApi } from '@/shared/lib/api';
import type {
  CreateWakeupRequest,
  LoopAutomationStatus,
  UpsertLoopAutomationRequest,
} from 'shared/types';

export const loopAutomationKeys = {
  all: ['loop-automation'] as const,
  byWorkspace: (workspaceId: string) =>
    ['loop-automation', workspaceId] as const,
};

/**
 * Inputs for the "Keep going" policy expressed with plain numbers — the
 * generated request type stores the count fields as `bigint`, but JSON only
 * serialises numbers, so we coerce here (matching the repo's existing
 * `as unknown as bigint` convention).
 */
export interface UpdateLoopPolicyInput {
  /**
   * The switch as shown, or the new value from the toggle. Hosts that predate
   * `toggled` require it on every save.
   */
  enabled: boolean;
  /** `true` only from the toggle. A settings save keeps the stored switch. */
  toggled: boolean;
  retryIntervalSecs?: number | null;
  continuationPrompt?: string | null;
  maxAttempts?: number | null;
}

const toBigint = (value: number | null | undefined): bigint | null =>
  value == null ? null : (value as unknown as bigint);

/** The PUT body for a policy save. */
export function upsertBody(
  input: UpdateLoopPolicyInput
): UpsertLoopAutomationRequest {
  return {
    enabled: input.enabled,
    toggled: input.toggled,
    retry_interval_secs: toBigint(input.retryIntervalSecs),
    continuation_prompt: input.continuationPrompt ?? null,
    max_attempts: toBigint(input.maxAttempts),
  };
}

/**
 * Status query + mutations for a workspace's loop-automation ("Keep going")
 * policy. The PUT and held-prompt endpoints return the full, freshly-resolved
 * status, so we seed the cache from their responses; the wakeup mutations
 * invalidate to refetch.
 */
export function useLoopAutomation(workspaceId: string | undefined) {
  const queryClient = useQueryClient();

  const statusQuery = useQuery<LoopAutomationStatus>({
    queryKey: loopAutomationKeys.byWorkspace(workspaceId ?? ''),
    queryFn: () => loopAutomationApi.getStatus(workspaceId!),
    enabled: !!workspaceId,
  });

  const invalidate = () => {
    if (!workspaceId) return;
    queryClient.invalidateQueries({
      queryKey: loopAutomationKeys.byWorkspace(workspaceId),
    });
  };

  const setStatus = (status: LoopAutomationStatus) => {
    if (!workspaceId) return;
    queryClient.setQueryData(
      loopAutomationKeys.byWorkspace(workspaceId),
      status
    );
  };

  const updatePolicy = useMutation({
    mutationFn: (input: UpdateLoopPolicyInput) =>
      loopAutomationApi.updatePolicy(workspaceId!, upsertBody(input)),
    onSuccess: setStatus,
    onError: (err) => {
      console.error('Failed to update loop automation:', err);
    },
  });

  const addWakeup = useMutation({
    mutationFn: (body: CreateWakeupRequest) =>
      loopAutomationApi.createWakeup(workspaceId!, body),
    onSuccess: invalidate,
    onError: (err) => {
      console.error('Failed to schedule wakeup:', err);
    },
  });

  const deleteWakeup = useMutation({
    mutationFn: (wakeupId: string) => loopAutomationApi.deleteWakeup(wakeupId),
    onSuccess: invalidate,
    onError: (err) => {
      console.error('Failed to cancel wakeup:', err);
    },
  });

  // A failure means the held prompt changed elsewhere, so refetch it.
  const sendHeldPrompt = useMutation({
    mutationFn: (prompt: string) =>
      loopAutomationApi.heldPrompt(workspaceId!, 'send', prompt),
    onSuccess: setStatus,
    onError: (err) => {
      console.error('Failed to send held prompt:', err);
      invalidate();
    },
  });

  const discardHeldPrompt = useMutation({
    mutationFn: (prompt: string) =>
      loopAutomationApi.heldPrompt(workspaceId!, 'discard', prompt),
    onSuccess: setStatus,
    onError: (err) => {
      console.error('Failed to discard held prompt:', err);
      invalidate();
    },
  });

  return {
    status: statusQuery.data,
    isLoading: statusQuery.isLoading,
    updatePolicy,
    addWakeup,
    deleteWakeup,
    sendHeldPrompt,
    discardHeldPrompt,
  };
}
