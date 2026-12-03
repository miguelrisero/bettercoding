import { useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import * as Dialog from '@radix-ui/react-dialog';
import {
  ArrowClockwiseIcon,
  CaretLeftIcon,
  CaretRightIcon,
  CheckIcon,
  DotsThreeIcon,
  XIcon,
} from '@phosphor-icons/react';
import type {
  AnswerDisposition,
  AnswerInput,
  InputAnswer,
  InputDetail,
  SnoozeInput,
} from 'shared/types';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@bettercoding/ui/components/Dropdown';
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from '@bettercoding/ui/components/Popover';
import { useUiPreferencesStore } from '@/shared/stores/useUiPreferencesStore';
import { useHostId } from '@/shared/providers/HostIdProvider';
import { useVisualViewportGeometry } from '@/shared/hooks/useVisualViewportGeometry';
import { useIsMobile } from '@/shared/hooks/useIsMobile';
import { cn } from '@/shared/lib/utils';
import { formatDateShortWithTime, formatRelativeTime } from '@/shared/lib/date';
import { makeLocalApiRequest } from '@/shared/lib/localApiTransport';
import {
  inputFileLinkUrl,
  inputImagePath,
  inputImageQueue,
  readInputImage,
  readInputImageRequest,
  readInputOpenUrl,
} from './inputRichContent';
import {
  inputEmbeddingDocument,
  inputFrameLoaded,
  createInputBridge,
  readInputProposal,
  validateInputAnswer,
  type InputBridge,
} from './inputBridge';
import {
  inputDetailQueryOptions,
  inputsApi,
  loadPendingInputs,
  refreshInputAfterConflict,
  setInputPriority,
  setInputSchedule,
} from './inputsApi';
import {
  availablePriorInputDraft,
  compareInputs,
  consumeInputDraft,
  inputStatusLabel,
  inputNavigationIsCurrent,
  inputSwipeStep,
  nextOpenInput,
  readInputDraft,
  splitRecommended,
  type PriorInputDraft,
} from './inputFlow';

import { fromUtcControl, toUtcControl } from './inputSchedule';

const focusRing =
  'focus:outline-none focus-visible:ring-2 focus-visible:ring-brand';
const iconButton = `inline-flex items-center justify-center size-9 shrink-0 rounded-md text-low hover:text-high hover:bg-secondary disabled:opacity-40 disabled:pointer-events-none touch-target ${focusRing}`;
const selectControl = `min-h-9 rounded border bg-primary px-half text-high ${focusRing}`;
const quietButton = `text-sm text-low hover:text-high underline-offset-2 hover:underline disabled:opacity-50 touch-target ${focusRing}`;
// Transient browser activation can last about five seconds.
const PARENT_ACTIVATION_WINDOW_MS = 5000;

function selectedInput(): string | null {
  const value = new URLSearchParams(window.location.hash.slice(1)).get('input');
  return value && /^[0-9a-f-]{36}$/i.test(value) ? value : null;
}

function clearInputHash() {
  const url = new URL(window.location.href);
  url.hash = '';
  window.history.replaceState(null, '', url);
}

function StatusDot({ status }: { status: string }) {
  return (
    <span
      aria-hidden
      className={cn(
        'size-1.5 rounded-full shrink-0',
        status === 'open'
          ? 'bg-brand'
          : status === 'answered'
            ? 'bg-success'
            : 'bg-low'
      )}
    />
  );
}

function PriorityBadge({ priority }: { priority: string }) {
  return (
    <span
      className={cn(
        'rounded border px-1.5 py-0.5 text-xs font-semibold',
        priority === 'P0'
          ? 'text-error bg-error/10'
          : priority === 'P1'
            ? 'text-brand bg-brand/10'
            : 'text-low'
      )}
    >
      {priority}
    </span>
  );
}

function InputSortControl() {
  const sort = useUiPreferencesStore((s) => s.inputSort);
  const setSort = useUiPreferencesStore((s) => s.setInputSort);
  return (
    <label className="flex items-center gap-half text-sm text-low">
      Sort
      <select
        className={selectControl}
        value={sort}
        onChange={(e) =>
          setSort(e.target.value === 'newest' ? 'newest' : 'priority')
        }
      >
        <option value="priority">Priority</option>
        <option value="newest">Newest</option>
      </select>
    </label>
  );
}

function Age({ date }: { date: string }) {
  return (
    <time dateTime={date} title={formatDateShortWithTime(date)}>
      {formatRelativeTime(date)}
    </time>
  );
}

function InputExpiry({ date, fetchedAt }: { date: string; fetchedAt: number }) {
  const minutes = (Date.parse(date) - fetchedAt) / 60_000;
  if (!(minutes > 0)) return null;

  const remaining =
    minutes >= 1440
      ? `${Math.floor(minutes / 1440)}d`
      : minutes >= 60
        ? `${Math.floor(minutes / 60)}h`
        : minutes >= 1
          ? `${Math.floor(minutes)}m`
          : '<1m';
  return (
    <time
      className="whitespace-nowrap"
      dateTime={date}
      title={formatDateShortWithTime(date)}
    >
      expires in {remaining}
    </time>
  );
}

export function WorkspaceInputsContainer({
  workspaceId,
}: {
  workspaceId: string;
}) {
  const host = useHostId();
  const sort = useUiPreferencesStore((s) => s.inputSort);
  const [showDone, setShowDone] = useState(false);
  const [cursor, setCursor] = useState('');
  const list = useQuery({
    queryKey: ['inputs', host, workspaceId, showDone, cursor],
    queryFn: () =>
      showDone
        ? inputsApi.list(workspaceId, host, true, cursor)
        : loadPendingInputs(workspaceId, host),
    refetchInterval: 10000,
  });
  return (
    <section className="w-full p-base space-y-base" aria-label="Inputs">
      <div className="flex items-center justify-between gap-base">
        <span className="text-sm text-low">
          <strong className="font-medium text-high tabular-nums">
            {list.data?.pending_count ?? 0}
          </strong>{' '}
          pending
          {!showDone &&
            !!list.data?.awaiting_agent_count &&
            ` · ${list.data.awaiting_agent_count} waiting for agent`}
        </span>
        <div className="flex gap-base" role="group" aria-label="Input view">
          {[false, true].map((isDone) => (
            <button
              key={String(isDone)}
              className={cn(
                quietButton,
                showDone === isDone && 'text-high underline'
              )}
              aria-pressed={showDone === isDone}
              onClick={() => {
                setShowDone(isDone);
                setCursor('');
              }}
            >
              {isDone ? 'Done' : 'Pending'}
            </button>
          ))}
        </div>
      </div>
      {!showDone && <InputSortControl />}
      {list.isLoading && (
        <p role="status" className="text-sm text-low">
          Loading Inputs…
        </p>
      )}
      {list.error && (
        <p role="alert" className="text-sm text-error">
          {list.error.message}
        </p>
      )}
      {list.data?.inputs.length === 0 && (
        <p className="text-sm text-low">
          Your decision pages will appear here.
        </p>
      )}
      <ul className="-mx-half">
        {(list.data
          ? showDone
            ? list.data.inputs
            : [...list.data.inputs].sort((a, b) => compareInputs(a, b, sort))
          : []
        ).map((detail) => (
          <li key={detail.input.id}>
            <button
              className={`w-full text-left rounded-md px-half py-base hover:bg-secondary ${focusRing}`}
              onClick={() => {
                window.location.hash = `input=${detail.input.id}`;
              }}
            >
              <span className="block text-sm text-high leading-snug line-clamp-2">
                {detail.version.title}
              </span>
              <span className="mt-1 flex flex-wrap items-center gap-half text-xs text-low [&>time]:ml-half">
                <PriorityBadge priority={detail.input.priority} />
                <StatusDot status={detail.input.status} />
                {inputStatusLabel[detail.input.status] ?? detail.input.status}
                {detail.awaiting_agent && (
                  <span className="text-brand">Waiting for agent</span>
                )}
                <Age date={detail.input.created_at} />
                {detail.input.status === 'open' && detail.input.expires_at && (
                  <InputExpiry
                    date={detail.input.expires_at}
                    fetchedAt={list.dataUpdatedAt}
                  />
                )}
              </span>
            </button>
          </li>
        ))}
      </ul>
      {(list.data?.next_cursor || cursor) && (
        <div className="flex gap-base">
          {cursor && (
            <button className={quietButton} onClick={() => setCursor('')}>
              First page
            </button>
          )}
          {list.data?.next_cursor && (
            <button
              className={quietButton}
              onClick={() => setCursor(list.data!.next_cursor!)}
            >
              Next page
            </button>
          )}
        </div>
      )}
    </section>
  );
}

export function WorkspaceInputViewer({ workspaceId }: { workspaceId: string }) {
  const host = useHostId();
  const queryClient = useQueryClient();
  const sort = useUiPreferencesStore((s) => s.inputSort);
  const isMobile = useIsMobile();
  const viewport = useVisualViewportGeometry();
  const [selected, setSelected] = useState(selectedInput);
  const [done, setDone] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const content = useRef<HTMLDivElement>(null);
  const drafts = useRef(new Map<string, InputAnswer>()).current;
  const lastParentInteraction = useRef(-Infinity);
  useEffect(() => {
    const recordParentInteraction = (event: Event) => {
      if (event.isTrusted) lastParentInteraction.current = performance.now();
    };
    const interactionEvents = [
      'pointerdown',
      'pointerup',
      'mousedown',
      'mouseup',
      'touchend',
      'keydown',
      'keyup',
    ];
    for (const type of interactionEvents)
      window.addEventListener(type, recordParentInteraction, true);
    return () => {
      for (const type of interactionEvents)
        window.removeEventListener(type, recordParentInteraction, true);
    };
  }, []);
  // Bumped whenever the owner closes or moves, so a late answer cannot advance.
  const session = useRef(0);
  useEffect(() => {
    const listener = () => {
      session.current += 1;
      const next = selectedInput();
      setSelected(next);
      if (next) setDone(false);
    };
    window.addEventListener('hashchange', listener);
    return () => window.removeEventListener('hashchange', listener);
  }, []);
  useEffect(() => {
    if (!notice) return;
    const timer = setTimeout(() => setNotice(null), 3000);
    return () => clearTimeout(timer);
  }, [notice]);
  // Shares the cache entry of the pending list in the Inputs panel.
  const listQuery = {
    queryKey: ['inputs', host, workspaceId, false, ''],
    queryFn: () => loadPendingInputs(workspaceId, host),
  };
  const list = useQuery({ ...listQuery, enabled: selected !== null });
  if (!selected && !done) return null;
  const open = (id: string) => {
    window.location.hash = `input=${id}`;
  };
  const close = () => {
    session.current += 1;
    clearInputHash();
    setSelected(null);
    setDone(false);
  };
  const advance = async (fromId: string, saved = 'Answer saved') => {
    const started = session.current;
    let inputs: InputDetail[];
    try {
      const page = await queryClient.fetchQuery({ ...listQuery, staleTime: 0 });
      inputs = page.inputs;
    } catch {
      return; // Stay on the answered Input; its receipt is already shown.
    }
    if (
      !inputNavigationIsCurrent(
        started,
        session.current,
        fromId,
        selectedInput()
      )
    )
      return;
    const current = queryClient.getQueryData<InputDetail>([
      'input',
      host,
      workspaceId,
      fromId,
    ]);
    if (!current) return;
    const next = nextOpenInput(
      inputs,
      current,
      useUiPreferencesStore.getState().inputSort
    );
    const stillOpen = inputs.some((d) => d.input.id === fromId);
    if (!next && stillOpen) {
      setNotice('Saved');
      return; // "No answer yet" keeps the only open Input in view.
    }
    setNotice(saved);
    if (next) {
      open(next);
    } else {
      clearInputHash();
      setSelected(null);
      setDone(true);
    }
  };
  const openInputs = [...(list.data?.inputs ?? [])].sort((a, b) =>
    compareInputs(a, b, sort)
  );
  const position = openInputs.findIndex((d) => d.input.id === selected);
  return createPortal(
    <Dialog.Root
      open
      onOpenChange={(isOpen) => {
        if (!isOpen) close();
      }}
    >
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 bg-black/60 z-50" />
        <Dialog.Content
          ref={content}
          // Focus the dialog itself so the close button shows no ring on open.
          onOpenAutoFocus={(event) => {
            event.preventDefault();
            content.current?.focus();
          }}
          style={
            isMobile && viewport.height !== null
              ? {
                  height: viewport.height,
                  top: viewport.offsetTop,
                  bottom: 'auto',
                }
              : undefined
          }
          className="new-design fixed inset-0 md:inset-6 z-50 bg-primary text-normal flex flex-col min-h-0 md:rounded-lg md:border shadow-xl overflow-hidden focus:outline-none"
        >
          <p role="status" className="sr-only">
            {notice}
          </p>
          {selected ? (
            <InputViewer
              key={`${host}:${workspaceId}:${selected}`}
              workspaceId={workspaceId}
              inputId={selected}
              lastParentInteraction={lastParentInteraction}
              drafts={drafts}
              notice={notice}
              position={
                position < 0
                  ? null
                  : {
                      index: position,
                      total: openInputs.length,
                      step: (delta: number) =>
                        open(
                          openInputs[
                            (position + delta + openInputs.length) %
                              openInputs.length
                          ].input.id
                        ),
                    }
              }
              onClosed={() => advance(selected)}
              onScheduled={() => advance(selected, 'Input scheduled')}
            />
          ) : (
            <InputsDone />
          )}
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>,
    document.body
  );
}

const BURST = Array.from({ length: 12 }, (_, i) => i * 30);

function InputsDone() {
  return (
    <div className="flex-1 grid place-items-center p-double">
      <div className="text-center max-w-sm">
        <div className="relative mx-auto mb-double size-20">
          {BURST.map((angle, i) => (
            <span
              key={angle}
              aria-hidden
              style={{ ['--angle' as string]: `${angle}deg` }}
              className={cn(
                'input-done-spark absolute left-1/2 top-1/2 size-2 -ml-1 -mt-1 rounded-full',
                i % 2 ? 'bg-success' : 'bg-brand'
              )}
            />
          ))}
          <div className="input-done-check absolute inset-0 grid place-items-center rounded-full bg-success text-white">
            <CheckIcon className="size-9" weight="bold" />
          </div>
        </div>
        <Dialog.Title className="text-xl font-semibold text-high">
          All caught up
        </Dialog.Title>
        <Dialog.Description className="mt-half text-low">
          Every available Input is complete. Due Inputs appear in the Inputs
          panel.
        </Dialog.Description>
        <Dialog.Close
          className={`mt-double min-h-11 px-double rounded-md border text-high hover:bg-secondary ${focusRing}`}
        >
          Done
        </Dialog.Close>
      </div>
    </div>
  );
}

function InputViewer({
  workspaceId,
  inputId,
  lastParentInteraction,
  drafts,
  notice,
  position,
  onClosed,
  onScheduled,
}: {
  workspaceId: string;
  inputId: string;
  lastParentInteraction: { readonly current: number };
  drafts: Map<string, InputAnswer>;
  notice: string | null;
  position: {
    index: number;
    total: number;
    step: (delta: number) => void;
  } | null;
  onClosed: () => Promise<void>;
  onScheduled: () => Promise<void>;
}) {
  const host = useHostId();
  const queryClient = useQueryClient();
  const isMobile = useIsMobile();
  const [priorityBusy, setPriorityBusy] = useState(false);
  const [priorityError, setPriorityError] = useState<string | null>(null);
  const [reviewMessage, setReviewMessage] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const actionPending = useRef(false);
  const touchStart = useRef<{ id: number; x: number; y: number } | null>(null);
  const detail = useQuery(inputDetailQueryOptions(workspaceId, host, inputId));
  const input = detail.data?.input;
  const step = (delta: number) => {
    if (!actionPending.current && position && position.total > 1)
      position.step(delta);
  };
  return (
    <div
      // Phones scroll the header, page and answer form as one column. The
      // bottom scroll padding (about the pinned submit bar's height) keeps a
      // focused field above that bar.
      className={cn(
        'flex min-h-0 flex-1 flex-col',
        isMobile && 'overflow-y-auto overscroll-contain scroll-pb-52'
      )}
      onTouchStart={(event) => {
        touchStart.current = null;
        if (
          !position ||
          position.total < 2 ||
          actionPending.current ||
          event.touches.length !== 1 ||
          !(event.target instanceof Element) ||
          !event.currentTarget.contains(event.target) ||
          event.target.closest(
            'a, button, input, label, select, textarea, [contenteditable], [role="menu"]'
          )
        )
          return;
        const touch = event.touches[0];
        touchStart.current = {
          id: touch.identifier,
          x: touch.clientX,
          y: touch.clientY,
        };
      }}
      onTouchMove={(event) => {
        const start = touchStart.current;
        const touch = event.touches[0];
        if (
          start &&
          touch &&
          inputSwipeStep(touch.clientY - start.y, touch.clientX - start.x)
        )
          touchStart.current = null;
      }}
      onTouchEnd={(event) => {
        const start = touchStart.current;
        touchStart.current = null;
        const touch = event.changedTouches[0];
        if (!start || touch?.identifier !== start.id) return;
        if (window.getSelection()?.isCollapsed === false) return;
        const delta = inputSwipeStep(
          touch.clientX - start.x,
          touch.clientY - start.y
        );
        if (delta !== null) step(delta);
      }}
      onTouchCancel={() => {
        touchStart.current = null;
      }}
    >
      <header className="grid grid-cols-[auto_minmax(0,1fr)_auto] items-start gap-base px-base md:flex md:px-double pt-base md:pt-double pb-base border-b shrink-0">
        <Dialog.Close aria-label="Close" className={cn(iconButton, '-ml-1')}>
          <XIcon className="size-5" />
        </Dialog.Close>
        <div className="min-w-0 flex-1 pt-1">
          <Dialog.Title
            className="text-xl font-semibold text-high leading-snug line-clamp-2 [text-wrap:balance]"
            title={detail.data?.version.title}
          >
            {detail.data?.version.title ?? 'Input'}
          </Dialog.Title>
          {input && (
            <div className="mt-1 flex flex-wrap items-center gap-x-base gap-y-half text-sm text-low">
              <span className="inline-flex items-center gap-half text-normal">
                <StatusDot status={input.status} />
                {inputStatusLabel[input.status] ?? input.status}
              </span>
              {detail.data?.awaiting_agent && (
                <span className="text-brand">Waiting for agent</span>
              )}
              {['open', 'answered'].includes(input.status) ? (
                <label className="inline-flex items-center gap-half">
                  Priority
                  <select
                    className={cn(
                      selectControl,
                      input.priority === 'P0'
                        ? 'text-error bg-error/10 font-semibold'
                        : input.priority === 'P1' &&
                            'text-brand bg-brand/10 font-semibold'
                    )}
                    value={input.priority}
                    disabled={priorityBusy}
                    onChange={async (e) => {
                      const priority = e.target.value;
                      setPriorityBusy(true);
                      setPriorityError(null);
                      try {
                        await setInputPriority(
                          queryClient,
                          workspaceId,
                          host,
                          inputId,
                          priority
                        );
                      } catch (error) {
                        setPriorityError(
                          error instanceof Error
                            ? error.message
                            : 'Could not save priority'
                        );
                      } finally {
                        setPriorityBusy(false);
                      }
                    }}
                  >
                    {['P0', 'P1', 'P2', 'P3', 'P4'].map((priority) => (
                      <option key={priority} value={priority}>
                        {priority}
                      </option>
                    ))}
                  </select>
                </label>
              ) : (
                <PriorityBadge priority={input.priority} />
              )}
              {input.show_at && (
                <span>
                  Scheduled:{' '}
                  <time dateTime={input.show_at}>
                    {toUtcControl(input.show_at).replace('T', ' ')} UTC
                  </time>
                </span>
              )}
              <Age date={input.created_at} />
              {input.current_version > 1 && (
                <span>Version {detail.data?.version.version}</span>
              )}
              {notice && (
                <span className="inline-flex items-center gap-1 text-success">
                  <CheckIcon className="size-3.5" weight="bold" />
                  {notice}
                </span>
              )}
            </div>
          )}
        </div>
        <div className="contents md:flex md:items-center md:shrink-0">
          {position && (
            <nav
              aria-label="Open Inputs"
              className="col-span-full row-start-2 flex items-center rounded-md bg-secondary md:bg-transparent"
            >
              {position.total > 1 && (
                <button
                  aria-label="Previous open Input"
                  className={iconButton}
                  disabled={busy}
                  onClick={() => step(-1)}
                >
                  <CaretLeftIcon className="size-4" />
                </button>
              )}
              <span className="flex-1 select-none px-half py-half text-center text-sm text-low tabular-nums whitespace-nowrap">
                {position.index + 1} of {position.total}
                {position.total > 1 && (
                  <span className="md:hidden"> · Swipe to switch Inputs</span>
                )}
              </span>
              {position.total > 1 && (
                <button
                  aria-label="Next open Input"
                  className={iconButton}
                  disabled={busy}
                  onClick={() => step(1)}
                >
                  <CaretRightIcon className="size-4" />
                </button>
              )}
            </nav>
          )}
          <button
            aria-label="Refresh Input"
            title="Refresh Input"
            className={cn(iconButton, 'col-start-3 row-start-1')}
            disabled={detail.isFetching}
            onClick={async () => {
              const result = await detail.refetch();
              if (!result.error)
                setReviewMessage(
                  'Review the current version and your saved draft before you submit again.'
                );
            }}
          >
            <ArrowClockwiseIcon
              className={cn('size-4', detail.isFetching && 'animate-spin')}
            />
          </button>
        </div>
      </header>
      <Dialog.Description className="sr-only">
        The page can propose an answer. Review it before you submit. Keep
        secrets outside Inputs.
      </Dialog.Description>
      {priorityError && (
        <p role="alert" className="px-base py-half text-error">
          {priorityError}
        </p>
      )}
      {reviewMessage && (
        <p
          role="status"
          className="px-base md:px-double py-half text-sm bg-secondary border-b shrink-0"
        >
          {reviewMessage}
        </p>
      )}
      {detail.error && (
        <p role="alert" className="p-double text-error">
          {detail.error.message}
        </p>
      )}
      {detail.isLoading && (
        <p role="status" className="p-double text-low">
          Loading Input…
        </p>
      )}
      {detail.data && (
        <InputBody
          key={detail.data.version.version}
          workspaceId={workspaceId}
          detail={detail.data}
          lastParentInteraction={lastParentInteraction}
          drafts={drafts}
          busy={busy}
          actionPending={actionPending}
          setBusy={setBusy}
          onClosed={onClosed}
          onScheduled={onScheduled}
          refreshAfterConflict={async () => {
            const result = await detail.refetch();
            if (result.error) throw result.error;
            setReviewMessage(
              'The Input changed. Review the current version and your saved draft before you submit again.'
            );
          }}
          refresh={async () => {
            await queryClient.invalidateQueries({
              queryKey: ['input', host, workspaceId, inputId],
            });
            await queryClient.invalidateQueries({
              queryKey: ['inputs', host, workspaceId],
            });
          }}
        />
      )}
    </div>
  );
}

function InputBody({
  workspaceId,
  detail,
  lastParentInteraction,
  drafts,
  busy,
  actionPending,
  setBusy,
  refresh,
  refreshAfterConflict,
  onClosed,
  onScheduled,
}: {
  workspaceId: string;
  detail: InputDetail;
  lastParentInteraction: { readonly current: number };
  drafts: Map<string, InputAnswer>;
  busy: boolean;
  actionPending: { current: boolean };
  setBusy: (busy: boolean) => void;
  refresh: () => Promise<void>;
  refreshAfterConflict: () => Promise<void>;
  onClosed: () => Promise<void>;
  onScheduled: () => Promise<void>;
}) {
  const host = useHostId();
  const queryClient = useQueryClient();
  const isMobile = useIsMobile();
  const frame = useRef<HTMLIFrameElement>(null);
  const bridge = useRef<InputBridge>(
    createInputBridge(detail.input.id, detail.version.version)
  );
  const key = `bc.input.draft:${host ?? 'local'}:${detail.input.id}:${detail.version.version}`;
  const followUpKey = `bc.input.follow-up:${host ?? 'local'}:${detail.input.id}`;
  const isOpen = detail.input.status === 'open';
  const [draft, setDraft] = useState<InputAnswer>(() => {
    const cached = drafts.get(key);
    if (cached) return cached;
    try {
      return readInputDraft(localStorage, key, followUpKey, isOpen);
    } catch {
      return { choice_id: null, text: null };
    }
  });
  const [proposal, setProposal] = useState<InputAnswer | null>(null);
  const [priorDraft, setPriorDraft] = useState<PriorInputDraft | null>(null);
  const [document, setDocument] = useState('');
  const [pageAttempt, setPageAttempt] = useState(0);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState(false);
  const [navigated, setNavigated] = useState(false);
  const [fileLinkFallback, setFileLinkFallback] = useState<string | null>(null);
  const [undoSequence, setUndoSequence] = useState<number | null>(null);
  const answerRequest = useRef<AnswerInput | null>(null);
  const scheduleRequest = useRef<SnoozeInput | null>(null);
  const scheduleControl = useRef<HTMLInputElement>(null);
  const [scheduleOpen, setScheduleOpen] = useState(false);
  const [scheduleTime, setScheduleTime] = useState(() =>
    toUtcControl(detail.input.show_at)
  );
  useEffect(() => {
    if (!scheduleRequest.current)
      setScheduleTime(toUtcControl(detail.input.show_at));
  }, [detail.input.show_at]);
  // A closed or moved dialog unmounts this body; its late answer must not advance.
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const statusRequest = useRef<{
    undo: boolean;
    sequence: number;
    id: string;
  } | null>(null);
  useEffect(() => {
    drafts.set(key, draft);
    try {
      localStorage.setItem(key, JSON.stringify(draft));
      if (draft.text && draft.text === localStorage.getItem(followUpKey))
        localStorage.removeItem(followUpKey);
    } catch {
      setError(
        'This browser cannot save the draft. Keep this page open until you submit.'
      );
    }
  }, [key, drafts, draft, followUpKey]);
  useEffect(() => {
    let active = true;
    const snapshot = {
      input: { id: detail.input.id },
      version: { version: detail.version.version },
    };
    inputsApi
      .contentUrl(workspaceId, host, snapshot)
      .then((url) => {
        if (active)
          setDocument(
            inputEmbeddingDocument(
              url,
              bridge.current,
              detail.version.content_hash
            )
          );
      })
      .catch((e) => {
        if (active) setError(String(e));
      });
    return () => {
      active = false;
    };
  }, [
    workspaceId,
    host,
    detail.input.id,
    detail.version.version,
    detail.version.content_hash,
    pageAttempt,
  ]);
  useEffect(() => {
    const prefix = `bc.input.draft:${host ?? 'local'}:${detail.input.id}:`;
    const keys = [...drafts.keys()];
    try {
      keys.push(...Object.keys(localStorage));
    } catch {
      /* The in-memory draft remains available. */
    }
    const version = (item: string) => Number(item.slice(prefix.length));
    const priorKey = keys
      .filter(
        (item) =>
          item.startsWith(prefix) && version(item) < detail.version.version
      )
      .sort((a, b) => version(b) - version(a))[0];
    if (!priorKey) return;
    try {
      const answer: InputAnswer | null =
        drafts.get(priorKey) ??
        JSON.parse(localStorage.getItem(priorKey) ?? 'null');
      if (answer) setPriorDraft({ key: priorKey, answer });
    } catch {
      /* The current draft remains available when storage is unavailable. */
    }
  }, [host, detail.input.id, detail.version.version, drafts]);
  useEffect(() => {
    const controller = new AbortController();
    const requested = new Set<number>();
    const enqueue = inputImageQueue();
    const listener = (event: MessageEvent) => {
      if (
        event.source !== frame.current?.contentWindow ||
        event.data?.bridge_id !== bridge.current.id
      )
        return;
      if (event.data?.type === 'bc.input.navigated') {
        bridge.current.valid = false;
        setNavigated(true);
        return;
      }
      if (event.data?.type === 'bc.input.open') {
        const destination = inputFileLinkUrl(
          readInputOpenUrl(event.data, bridge.current),
          workspaceId,
          host,
          window.location.origin
        );
        if (!destination) {
          console.debug('Ignored invalid Input file link');
          return;
        }
        // With the noopener feature, even a successful open returns null.
        const popup =
          window.document.activeElement === frame.current &&
          performance.now() - lastParentInteraction.current >=
            PARENT_ACTIVATION_WINDOW_MS
            ? window.open('about:blank', '_blank')
            : null;
        if (popup) {
          popup.opener = null;
          const link = popup.document.createElement('a');
          link.href = destination;
          link.rel = 'noreferrer';
          popup.document.body.append(link);
          link.click();
        }
        setFileLinkFallback(popup ? null : destination);
        return;
      }
      const image = readInputImageRequest(event.data, bridge.current);
      if (image && !requested.has(image.index)) {
        requested.add(image.index);
        const path = inputImagePath(
          image.src,
          workspaceId,
          host,
          window.location.origin
        );
        const current = bridge.current;
        if (path)
          void enqueue(async () => {
            if (
              controller.signal.aborted ||
              current !== bridge.current ||
              !current.valid
            )
              return;
            try {
              const response = await makeLocalApiRequest(path, {
                hostScope: 'explicit',
                hostId: host,
                redirect: 'error',
                signal: controller.signal,
              });
              const src = await readInputImage(response);
              if (
                src &&
                !controller.signal.aborted &&
                current === bridge.current &&
                current.valid
              )
                frame.current?.contentWindow?.postMessage(
                  {
                    type: 'bc.input.image',
                    protocol: 1,
                    bridge_id: current.id,
                    input_id: current.inputId,
                    version: current.version,
                    index: image.index,
                    src,
                  },
                  '*'
                );
            } catch {
              // Unavailable or rejected images keep their alt text.
            }
          });
        return;
      }
      const answer = readInputProposal(
        event,
        frame.current?.contentWindow ?? null,
        bridge.current,
        detail.version.contract
      );
      if (answer && !actionPending.current) {
        const current = drafts.get(key);
        if (!current?.choice_id && !current?.text) {
          setDraft(answer);
          answerRequest.current = null;
        }
        setProposal(answer);
      }
    };
    window.addEventListener('message', listener);
    return () => {
      controller.abort();
      window.removeEventListener('message', listener);
    };
  }, [
    actionPending,
    detail.version.contract,
    drafts,
    key,
    lastParentInteraction,
    workspaceId,
    host,
    pageAttempt,
  ]);
  const submit = async (disposition: AnswerDisposition) => {
    if (actionPending.current) return;
    actionPending.current = true;
    setBusy(true);
    setError(null);
    setSaved(false);
    const request =
      answerRequest.current?.disposition === disposition
        ? answerRequest.current
        : {
            request_id: crypto.randomUUID(),
            expected_sequence: detail.input.sequence,
            version: detail.version.version,
            answer: draft,
            disposition,
          };
    answerRequest.current = request;
    let closed = false;
    try {
      const receipt = await inputsApi.answer(
        workspaceId,
        host,
        detail.input.id,
        request
      );
      const empty = consumeInputDraft(drafts, key, request.answer);
      if (empty) {
        try {
          localStorage.removeItem(key);
        } catch {
          /* The receipt remains authoritative. */
        }
        if (mounted.current) setDraft(empty);
        setProposal(null);
      }
      answerRequest.current = null;
      closed = receipt.status === 'closed';
      if (closed) setUndoSequence(receipt.sequence);
      setSaved(true);
      await refresh();
    } catch (e) {
      try {
        if (await refreshInputAfterConflict(e, refreshAfterConflict))
          answerRequest.current = null;
      } catch (refreshError) {
        setError(String(refreshError));
      }
      setError(
        `${String(e)}. Your draft stays saved. Review the current version before you submit again.`
      );
    } finally {
      actionPending.current = false;
      setBusy(false);
    }
    if (closed && mounted.current) await onClosed();
  };
  const status = async (undo: boolean) => {
    if (actionPending.current) return;
    actionPending.current = true;
    setBusy(true);
    setError(null);
    const sequence = undo ? undoSequence! : detail.input.sequence;
    if (
      statusRequest.current?.undo !== undo ||
      statusRequest.current.sequence !== sequence
    )
      statusRequest.current = { undo, sequence, id: crypto.randomUUID() };
    try {
      const receipt = await inputsApi.status(
        workspaceId,
        host,
        detail.input.id,
        sequence,
        undo,
        statusRequest.current.id
      );
      setUndoSequence(undo ? null : receipt.sequence);
      statusRequest.current = null;
      await refresh();
    } catch (e) {
      try {
        if (await refreshInputAfterConflict(e, refreshAfterConflict))
          statusRequest.current = null;
      } catch (refreshError) {
        setError(String(refreshError));
      }
      setError(String(e));
    } finally {
      actionPending.current = false;
      setBusy(false);
    }
  };
  const schedule = async (showNow: boolean) => {
    if (actionPending.current) return;
    setError(null);
    let showAt: string | null;
    try {
      showAt = showNow ? null : fromUtcControl(scheduleTime);
    } catch (error) {
      setError(String(error));
      return;
    }
    actionPending.current = true;
    setBusy(true);
    // A transport retry retains the exact request, even if polling changes sequence.
    if (
      !scheduleRequest.current ||
      scheduleRequest.current.show_at !== showAt
    ) {
      scheduleRequest.current = {
        request_id: crypto.randomUUID(),
        expected_sequence: detail.input.sequence,
        show_at: showAt,
      };
    }
    const request = scheduleRequest.current;
    let saved = false;
    try {
      await setInputSchedule(
        queryClient,
        workspaceId,
        host,
        detail.input.id,
        request
      );
      scheduleRequest.current = null;
      answerRequest.current = null;
      statusRequest.current = null;
      setScheduleOpen(false);
      saved = true;
    } catch (error) {
      try {
        if (await refreshInputAfterConflict(error, refreshAfterConflict))
          scheduleRequest.current = null;
      } catch (refreshError) {
        setError(String(refreshError));
      }
      setError(`${String(error)}. Your answer draft stays saved.`);
    } finally {
      actionPending.current = false;
      setBusy(false);
    }
    if (
      saved &&
      mounted.current &&
      request.show_at &&
      Date.parse(request.show_at) > Date.now()
    )
      await onScheduled();
  };
  const retryPage = () => {
    bridge.current = createInputBridge(detail.input.id, detail.version.version);
    setDocument('');
    setNavigated(false);
    setFileLinkFallback(null);
    setPageAttempt((attempt) => attempt + 1);
  };
  const canSubmit =
    !busy && validateInputAnswer(draft, detail.version.contract);
  const choices = detail.version.contract.choices;
  const availablePriorDraft = availablePriorInputDraft(
    priorDraft,
    drafts,
    busy
  );
  // Phones: the page and the answer form flow in the viewer's scroll column,
  // and `contents` makes the whole body the sticky submit bar's containing
  // block, so the bar stays pinned from the top of the page. The sandboxed
  // page cannot report its height, so its frame keeps a fixed tall height.
  return (
    <div
      className={isMobile ? 'flex shrink-0 flex-col' : 'flex-1 min-h-0 flex'}
    >
      <div
        className={
          isMobile
            ? 'relative h-[70dvh] shrink-0 bg-white'
            : 'relative flex-1 min-h-24 bg-white'
        }
      >
        {navigated ? (
          <p role="alert" className="p-double text-black">
            Page navigated away. Use Reload page in Input actions to load it
            again.
          </p>
        ) : (
          document && (
            <iframe
              ref={frame}
              title={`${detail.version.title} sandbox viewer`}
              srcDoc={document}
              className="absolute inset-0 w-full h-full border-0"
              onLoad={() => {
                if (!inputFrameLoaded(bridge.current)) setNavigated(true);
              }}
            />
          )
        )}
      </div>
      <aside
        aria-label="Your answer"
        className={
          isMobile
            ? 'contents'
            : 'w-96 shrink-0 flex flex-col overflow-y-auto border-l bg-primary'
        }
      >
        <div
          className={cn(
            'flex-1 p-base md:p-double space-y-double',
            isMobile && 'border-t bg-primary'
          )}
        >
          {!navigated && fileLinkFallback && (
            <a
              className={cn(
                quietButton,
                'inline-flex min-h-11 items-center underline'
              )}
              href={fileLinkFallback}
              target="_blank"
              rel="noopener noreferrer"
            >
              Open linked page
            </a>
          )}
          {isOpen && availablePriorDraft && (
            <div className="rounded-md border p-base space-y-half text-sm">
              <p className="text-high">
                A saved draft from an earlier version is available. Read this
                version before you use it.
              </p>
              {availablePriorDraft.text && (
                <p className="whitespace-pre-wrap break-words text-low">
                  {availablePriorDraft.text}
                </p>
              )}
              <button
                className={quietButton}
                disabled={busy}
                onClick={() => {
                  const answer = availablePriorInputDraft(
                    priorDraft,
                    drafts,
                    actionPending.current
                  );
                  if (!answer) return;
                  setDraft({
                    choice_id: detail.version.contract.choices.some(
                      (c) => c.id === answer.choice_id
                    )
                      ? answer.choice_id
                      : null,
                    text: answer.text,
                  });
                  setProposal(null);
                  setPriorDraft(null);
                  answerRequest.current = null;
                }}
              >
                Use saved draft
              </button>
            </div>
          )}
          {isOpen && (
            <>
              {proposal && (
                <div className="rounded-md border border-brand p-base space-y-half text-sm">
                  <p className="font-medium text-high">
                    Proposed by the page. Review before you submit.
                  </p>
                  <p className="whitespace-pre-wrap break-words">
                    {detail.version.contract.choices.find(
                      (c) => c.id === proposal.choice_id
                    )?.label ?? ''}
                    {proposal.text ? `\n${proposal.text}` : ''}
                  </p>
                  {proposal !== draft && (
                    <button
                      className={quietButton}
                      disabled={busy}
                      onClick={() => {
                        setDraft(proposal);
                        answerRequest.current = null;
                      }}
                    >
                      Use proposed answer
                    </button>
                  )}
                </div>
              )}
              {choices.length > 0 && (
                <fieldset className="space-y-half" disabled={busy}>
                  <legend className="mb-base text-sm font-medium text-high">
                    Your choice
                  </legend>
                  {choices.map((choice) => {
                    const { label, recommended } = splitRecommended(
                      choice.label
                    );
                    const checked = draft.choice_id === choice.id;
                    return (
                      <label
                        key={choice.id}
                        className={cn(
                          'flex items-start gap-base rounded-md border p-base cursor-pointer transition-colors has-[:focus-visible]:ring-2 has-[:focus-visible]:ring-brand',
                          checked
                            ? 'border-brand bg-secondary'
                            : 'hover:bg-secondary'
                        )}
                      >
                        <input
                          type="radio"
                          name={`input-choice-${detail.input.id}`}
                          value={choice.id}
                          checked={checked}
                          className="mt-1 size-4 shrink-0 accent-brand focus:outline-none"
                          onChange={() => {
                            setDraft({ ...draft, choice_id: choice.id });
                            setProposal(null);
                            answerRequest.current = null;
                          }}
                        />
                        <span className="min-w-0 flex-1 text-high leading-snug">
                          {label}
                          {recommended && (
                            <span className="mt-1 flex w-fit items-center gap-1 rounded-full bg-brand px-2 py-px text-xs font-medium text-on-brand">
                              Recommended
                            </span>
                          )}
                        </span>
                      </label>
                    );
                  })}
                  {draft.choice_id && (
                    <button
                      className={quietButton}
                      onClick={() => {
                        setDraft({ ...draft, choice_id: null });
                        setProposal(null);
                        answerRequest.current = null;
                      }}
                    >
                      Clear choice
                    </button>
                  )}
                </fieldset>
              )}
              <label className="block space-y-half">
                <span className="block text-sm font-medium text-high">
                  Reply
                </span>
                <textarea
                  className={`block w-full min-h-28 rounded-md border bg-secondary p-base text-base text-high resize-y ${focusRing}`}
                  disabled={busy}
                  value={draft.text ?? ''}
                  onChange={(e) => {
                    setDraft({ ...draft, text: e.target.value });
                    setProposal(null);
                    answerRequest.current = null;
                  }}
                  onKeyDown={(e) => {
                    if (
                      e.key === 'Enter' &&
                      (e.metaKey || e.ctrlKey) &&
                      !e.nativeEvent.isComposing &&
                      canSubmit
                    ) {
                      e.preventDefault();
                      void submit('close');
                    }
                  }}
                />
              </label>
            </>
          )}
          {detail.input.status === 'answered' && (
            <p className="text-high">
              Answer recorded. Close this Input when the work is complete.
            </p>
          )}
          {detail.input.status === 'expired' && (
            <p className="text-high">
              This Input expired. Its deadline has passed. The page remains
              available to read.
            </p>
          )}
          {['closed', 'cancelled'].includes(detail.input.status) && (
            <p className="text-high">
              This Input is {detail.input.status}. Your answer stays in the
              ledger.
            </p>
          )}
          {detail.answers.length > 0 && (
            <section aria-label="Answer history" className="space-y-half">
              <h3 className="text-sm font-medium text-high">Answer history</h3>
              <ol className="space-y-half">
                {detail.answers.map((event) => {
                  const payload = event.payload as {
                    answer?: Partial<InputAnswer>;
                    no_answer_yet?: boolean;
                  };
                  const choiceId = payload.answer?.choice_id;
                  const choice =
                    event.version === detail.version.version
                      ? (choices.find((item) => item.id === choiceId)?.label ??
                        choiceId)
                      : choiceId;
                  return (
                    <li
                      key={event.id}
                      className="rounded-md border p-base text-sm space-y-half"
                    >
                      <p className="flex flex-wrap gap-x-half text-xs text-low">
                        <span>Version {event.version}</span>
                        <Age date={event.created_at} />
                      </p>
                      {payload.no_answer_yet && <p>No answer yet</p>}
                      {choice && (
                        <p className="break-words text-high">{choice}</p>
                      )}
                      {payload.answer?.text && (
                        <p className="whitespace-pre-wrap break-words text-high">
                          {payload.answer.text}
                        </p>
                      )}
                    </li>
                  );
                })}
              </ol>
            </section>
          )}
          {detail.thread.length > 0 && (
            <section aria-label="Follow-ups" className="space-y-half">
              <h3 className="text-sm font-medium text-high">Follow-ups</h3>
              <ol className="space-y-half">
                {detail.thread.map((event) => {
                  const text =
                    event.event_type === 'follow_up_posted' &&
                    event.payload &&
                    typeof event.payload === 'object' &&
                    !Array.isArray(event.payload)
                      ? String(event.payload.text ?? '')
                      : null;
                  return (
                    <li
                      key={event.id}
                      className="rounded-md border p-base text-sm space-y-half"
                    >
                      <p className="flex flex-wrap gap-x-half text-xs text-low">
                        <span className="font-medium text-normal">
                          {text !== null
                            ? 'You'
                            : event.actor_kind === 'agent_mcp'
                              ? `Agent published version ${event.version}`
                              : `Version ${event.version}`}
                        </span>
                        <Age date={event.created_at} />
                      </p>
                      {text !== null && (
                        <p className="whitespace-pre-wrap break-words text-high">
                          {text}
                        </p>
                      )}
                    </li>
                  );
                })}
              </ol>
            </section>
          )}
        </div>
        <div className="sticky bottom-0 bg-primary border-t p-base md:px-double space-y-base pb-[max(12px,env(safe-area-inset-bottom))]">
          {error && (
            <p role="alert" className="text-sm text-error break-words">
              {error}
            </p>
          )}
          {saved && (
            <p role="status" className="text-sm text-success">
              Answer saved
            </p>
          )}
          {isOpen && (
            <div className="space-y-half">
              {!draft.choice_id &&
                !draft.text?.trim() &&
                detail.version.contract.allow_no_answer_yet && (
                  <p className="text-sm text-low">No answer yet</p>
                )}
              <button
                className={`w-full min-h-11 rounded-md bg-brand hover:bg-brand-hover text-on-brand font-medium disabled:opacity-50 ${focusRing} focus-visible:ring-offset-2`}
                disabled={!canSubmit}
                onClick={() => void submit('close')}
              >
                Submit and close
              </button>
              <button
                className={`w-full min-h-11 rounded-md border text-high hover:bg-secondary disabled:opacity-50 ${focusRing}`}
                disabled={!canSubmit}
                onClick={() => void submit('keep_open')}
              >
                Submit and keep
              </button>
            </div>
          )}
          <div className="flex items-center gap-base">
            {isOpen && (
              <Popover open={scheduleOpen} onOpenChange={setScheduleOpen}>
                <PopoverTrigger asChild>
                  <button type="button" className={quietButton} disabled={busy}>
                    Snooze
                  </button>
                </PopoverTrigger>
                <PopoverContent
                  aria-label="Input schedule"
                  align="start"
                  side="top"
                  className="new-design max-w-[var(--radix-popover-content-available-width)] max-h-[var(--radix-popover-content-available-height)] overflow-y-auto space-y-base"
                  onOpenAutoFocus={(event) => {
                    event.preventDefault();
                    scheduleControl.current?.focus();
                  }}
                >
                  <label className="block space-y-half">
                    <span className="block text-sm font-medium text-high">
                      Show at (UTC)
                    </span>
                    <input
                      ref={scheduleControl}
                      type="datetime-local"
                      step="60"
                      value={scheduleTime}
                      disabled={busy}
                      className={`block w-full min-h-11 rounded-md border bg-secondary px-base text-high ${focusRing}`}
                      onChange={(event) => {
                        setScheduleTime(event.target.value);
                        scheduleRequest.current = null;
                      }}
                    />
                  </label>
                  <div className="flex flex-wrap gap-base">
                    <button
                      className={quietButton}
                      disabled={busy || !scheduleTime}
                      onClick={() => void schedule(false)}
                    >
                      Save schedule
                    </button>
                    {detail.input.show_at && (
                      <button
                        className={quietButton}
                        disabled={busy}
                        onClick={() => void schedule(true)}
                      >
                        Show now
                      </button>
                    )}
                  </div>
                </PopoverContent>
              </Popover>
            )}
            {undoSequence !== null && (
              <button
                className={quietButton}
                disabled={busy}
                onClick={() => status(true)}
              >
                Undo close
              </button>
            )}
            <div className="ml-auto">
              <DropdownMenu>
                <DropdownMenuTrigger asChild>
                  <button
                    type="button"
                    aria-label="Input actions"
                    className={iconButton}
                  >
                    <DotsThreeIcon className="size-5" weight="bold" />
                  </button>
                </DropdownMenuTrigger>
                <DropdownMenuContent align="end" className="new-design">
                  <DropdownMenuItem onSelect={retryPage}>
                    Reload page
                  </DropdownMenuItem>
                  {['open', 'answered'].includes(detail.input.status) && (
                    <DropdownMenuItem
                      variant="destructive"
                      disabled={busy}
                      onSelect={() => void status(false)}
                    >
                      Close input
                    </DropdownMenuItem>
                  )}
                </DropdownMenuContent>
              </DropdownMenu>
            </div>
          </div>
        </div>
      </aside>
    </div>
  );
}
