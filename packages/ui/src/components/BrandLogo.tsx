import { cn } from '../lib/cn';

interface BrandLogoProps {
  className?: string;
}

/**
 * Patricia mark and "Patricia Coding" wordmark. Sized by its font size: the
 * mark is about 1em, so the wordmark cap height is about 72% of the mark.
 */
export function BrandLogo({ className }: BrandLogoProps) {
  return (
    <span
      className={cn(
        'inline-flex items-center gap-[0.22em] whitespace-nowrap select-none',
        'font-app-heading font-extrabold leading-none tracking-tight text-high',
        className
      )}
    >
      <span className="relative size-[1em] shrink-0 rounded-[22.5%] bg-attention">
        <img
          src="/patricia-head.svg"
          alt=""
          className="absolute left-[11.07%] top-[10%] h-[80%] w-[77.86%]"
        />
      </span>
      Patricia Coding
    </span>
  );
}
