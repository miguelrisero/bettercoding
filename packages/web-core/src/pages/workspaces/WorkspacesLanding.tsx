import { useEffect } from 'react';
import { LoaderCircleIcon } from 'lucide-react';
import { useAppNavigation } from '@/shared/hooks/useAppNavigation';

export function WorkspacesLanding() {
  const appNavigation = useAppNavigation();

  useEffect(() => {
    appNavigation.goToWorkspacesCreate({
      replace: true,
    });
  }, [appNavigation]);

  return (
    <div className="flex h-full flex-1 items-center justify-center bg-primary">
      <LoaderCircleIcon className="size-6 animate-spin text-low" />
    </div>
  );
}
