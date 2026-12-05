import { useEffect } from 'react';

const BASE_TITLE = 'Patricia Coding';

/**
 * Sets the document title based on the given parts.
 * Multiple callers can coexist — the most specific (deepest) component wins
 * because React runs child effects after parent effects.
 *
 * No cleanup is performed on unmount so that a parent-level caller
 * provides a stable fallback without competing with page-level callers.
 */
export function usePageTitle(...parts: (string | null | undefined)[]) {
  const filtered = parts.filter(Boolean) as string[];
  const title =
    filtered.length > 0
      ? `${filtered.join(' - ')} | ${BASE_TITLE}`
      : BASE_TITLE;

  useEffect(() => {
    document.title = title;
  }, [title]);
}
