import { SpinnerIcon, type Icon } from '@phosphor-icons/react';
import { cn } from '../lib/cn';

interface PrimaryButtonProps {
  variant?: 'default' | 'secondary' | 'tertiary';
  actionIcon?: Icon | 'spinner';
  value?: string;
  onClick?: () => void;
  disabled?: boolean;
  children?: React.ReactNode;
  className?: string;
}

export function PrimaryButton({
  variant = 'default',
  actionIcon: ActionIcon,
  value,
  onClick,
  disabled,
  children,
  className,
}: PrimaryButtonProps) {
  const variantStyles =
    variant === 'default'
      ? 'bg-brand enabled:hover:bg-brand-hover text-on-brand'
      : variant === 'secondary'
        ? 'bg-primary border border-border enabled:hover:bg-secondary text-normal'
        : 'bg-secondary enabled:hover:bg-panel text-normal';

  return (
    <button
      className={cn(
        'rounded-lg px-base py-half text-cta min-h-cta flex gap-half items-center',
        'focus-visible:outline-none focus-visible:ring disabled:cursor-not-allowed disabled:opacity-40',
        variantStyles,
        className
      )}
      onClick={onClick}
      disabled={disabled}
    >
      {value}
      {children}
      {ActionIcon ? (
        ActionIcon === 'spinner' ? (
          <SpinnerIcon className={'size-icon-sm animate-spin'} weight="bold" />
        ) : (
          <ActionIcon className={'size-icon-xs'} weight="bold" />
        )
      ) : null}
    </button>
  );
}
