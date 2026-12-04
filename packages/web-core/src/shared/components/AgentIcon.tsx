import { BaseCodingAgent } from 'shared/types';
import { cn } from '@/shared/lib/utils';

type AgentIconProps = {
  agent: BaseCodingAgent | null | undefined;
  className?: string;
};

export function getAgentName(
  agent: BaseCodingAgent | null | undefined
): string {
  if (!agent) return 'Agent';
  switch (agent) {
    case BaseCodingAgent.CLAUDE_CODE:
      return 'Claude Code';
    case BaseCodingAgent.CODEX:
      return 'Codex';
    case BaseCodingAgent.ANTIGRAVITY:
      return 'Antigravity';
    default:
      // Sessions stored by an older release can name an agent this build
      // does not ship; show the stored name.
      return String(agent);
  }
}

export function AgentIcon({ agent, className = 'h-4 w-4' }: AgentIconProps) {
  if (!agent) {
    return null;
  }

  const agentName = getAgentName(agent);
  let iconPath = '';

  switch (agent) {
    case BaseCodingAgent.CLAUDE_CODE:
      iconPath = '/agents/claude-dark.svg';
      break;
    case BaseCodingAgent.CODEX:
      iconPath = '/agents/codex-dark.svg';
      break;
    case BaseCodingAgent.ANTIGRAVITY:
      iconPath = '/ide/antigravity-dark.svg';
      break;
    default:
      return null;
  }

  return (
    <img
      src={iconPath}
      alt={agentName}
      className={cn('agent-mark', className)}
    />
  );
}
