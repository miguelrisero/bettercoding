import type { ReactNode } from 'react';
import { MessageSquareMoreIcon } from 'lucide-react';
import { cn } from '../lib/cn';

export interface ChatThinkingMessageRenderProps {
  content: string;
  workspaceId?: string;
  className?: string;
}

interface ChatThinkingMessageProps {
  content: string;
  className?: string;
  workspaceId?: string;
  renderMarkdown: (props: ChatThinkingMessageRenderProps) => ReactNode;
}

export function ChatThinkingMessage({
  content,
  className,
  workspaceId,
  renderMarkdown,
}: ChatThinkingMessageProps) {
  return (
    <div
      className={cn('flex items-start gap-base text-sm text-low', className)}
    >
      <MessageSquareMoreIcon className="shrink-0 size-icon-base pt-0.5" />
      {renderMarkdown({
        content,
        workspaceId: workspaceId,
        className: 'text-sm',
      })}
    </div>
  );
}
