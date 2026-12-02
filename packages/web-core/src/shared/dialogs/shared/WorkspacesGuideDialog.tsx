import { useEffect, useCallback, useRef } from 'react';
import { createPortal } from 'react-dom';
import { useTranslation } from 'react-i18next';
import { create, useModal } from '@ebay/nice-modal-react';
import { defineModal, type NoProps } from '@/shared/lib/modals';
import { useUserSystem } from '@/shared/hooks/useUserSystem';
import {
  GuideDialogShell,
  type GuideDialogTopic,
} from '@bettercoding/ui/components/GuideDialogShell';

export const WORKSPACES_GUIDE_ID = 'workspaces-guide';

const TOPIC_IDS = [
  'welcome',
  'commandBar',
  'contextBar',
  'sidebar',
  'multiRepo',
  'sessions',
  'preview',
  'diffs',
] as const;

const TOPIC_IMAGES: Record<(typeof TOPIC_IDS)[number], string> = {
  welcome: '/guide-images/welcome.png',
  commandBar: '/guide-images/command-bar.png',
  contextBar: '/guide-images/context-bar.png',
  sidebar: '/guide-images/sidebar.png',
  multiRepo: '/guide-images/multi-repo.png',
  sessions: '/guide-images/sessions.png',
  preview: '/guide-images/preview.png',
  diffs: '/guide-images/diffs.png',
};

const WorkspacesGuideDialogImpl = create<NoProps>(() => {
  const modal = useModal();
  const { t } = useTranslation('common');
  const { config, updateAndSaveConfig } = useUserSystem();
  const hasMarkedSeen = useRef(false);

  // Every open (auto-show or the command bar action) marks the guide seen.
  // The ref keeps a failed save from retrying in a loop.
  useEffect(() => {
    if (hasMarkedSeen.current || !config) return;
    hasMarkedSeen.current = true;

    const seenFeatures = config.showcases?.seen_features ?? [];
    if (seenFeatures.includes(WORKSPACES_GUIDE_ID)) return;

    void updateAndSaveConfig({
      showcases: { seen_features: [...seenFeatures, WORKSPACES_GUIDE_ID] },
    });
  }, [config, updateAndSaveConfig]);

  const topics: GuideDialogTopic[] = TOPIC_IDS.map((topicId) => ({
    id: topicId,
    title: t(`workspacesGuide.${topicId}.title`),
    content: t(`workspacesGuide.${topicId}.content`),
    imageSrc: TOPIC_IMAGES[topicId],
  }));

  const handleClose = useCallback(() => {
    modal.hide();
    modal.resolve();
    modal.remove();
  }, [modal]);

  // Handle ESC key
  useEffect(() => {
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        handleClose();
      }
    };
    window.addEventListener('keydown', handleKeyDown);
    return () => window.removeEventListener('keydown', handleKeyDown);
  }, [handleClose]);

  return createPortal(
    <GuideDialogShell
      topics={topics}
      closeLabel={t('buttons.close')}
      onClose={handleClose}
    />,
    document.body
  );
});

export const WorkspacesGuideDialog = defineModal<void, void>(
  WorkspacesGuideDialogImpl
);
