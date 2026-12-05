import { cn } from '../lib/cn';
import type { Icon } from '@phosphor-icons/react';

interface IconButtonProps {
  icon: Icon;
  iconClassName?: string;
  onClick?: () => void;
  disabled?: boolean;
  variant?: 'default' | 'tertiary';
  'aria-label': string;
  title?: string;
  className?: string;
}

export function IconButton({
  icon: IconComponent,
  iconClassName,
  onClick,
  disabled,
  variant = 'default',
  'aria-label': ariaLabel,
  title,
  className,
}: IconButtonProps) {
  const variantStyles = disabled
    ? 'opacity-40 cursor-not-allowed'
    : variant === 'default'
      ? 'text-low hover:text-normal hover:bg-panel'
      : 'bg-secondary hover:bg-panel text-normal';

  return (
    <button
      type="button"
      className={cn(
        'flex items-center justify-center p-half rounded-md transition-colors focus-visible:outline-none focus-visible:ring',
        variantStyles,
        className
      )}
      onClick={onClick}
      disabled={disabled}
      aria-label={ariaLabel}
      title={title}
    >
      <IconComponent
        className={cn('size-icon-sm', iconClassName)}
        weight="bold"
      />
    </button>
  );
}
