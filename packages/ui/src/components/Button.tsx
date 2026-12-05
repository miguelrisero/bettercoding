import * as React from 'react';
import { twMerge } from 'tailwind-merge';
import { Slot } from '@radix-ui/react-slot';
import { cva, type VariantProps } from 'class-variance-authority';

import { cn } from '../lib/cn';

const buttonVariants = cva(
  'inline-flex items-center justify-center whitespace-nowrap text-sm font-medium transition-colors focus-visible:outline-none focus-visible:ring disabled:pointer-events-none disabled:opacity-40 disabled:cursor-not-allowed',
  {
    variants: {
      variant: {
        default:
          'bg-brand text-on-brand hover:bg-brand-hover focus-visible:ring-on-brand',
        destructive: 'border border-error text-error hover:bg-error/10',
        outline:
          'border border-border bg-primary text-normal hover:bg-secondary',
        secondary: 'bg-secondary text-normal hover:bg-panel',
        ghost: 'hover:bg-panel',
        link: 'hover:underline',
        icon: 'bg-transparent text-low hover:text-normal',
      },
      size: {
        default: 'h-10 px-4 py-2 rounded-lg',
        xs: 'h-8 px-2 text-xs rounded-md',
        sm: 'h-9 px-3 rounded-md',
        lg: 'h-11 px-8 rounded-lg',
        icon: 'h-10 w-10 rounded-md',
      },
    },
    compoundVariants: [{ variant: 'icon', class: 'p-0 h-4' }],
    defaultVariants: {
      variant: 'default',
      size: 'default',
    },
  }
);

export interface ButtonProps
  extends React.ButtonHTMLAttributes<HTMLButtonElement>,
    VariantProps<typeof buttonVariants> {
  asChild?: boolean;
}

const Button = React.forwardRef<HTMLButtonElement, ButtonProps>(
  ({ className, variant, size, asChild = false, ...props }, ref) => {
    const Comp = asChild ? Slot : 'button';
    return (
      <Comp
        className={twMerge(cn(buttonVariants({ variant, size, className })))}
        ref={ref}
        {...props}
      />
    );
  }
);
Button.displayName = 'Button';

export { Button, buttonVariants };
