import { Platform } from 'react-native';
import { router } from 'expo-router';

import { SPLIT_MIN_WIDTH } from '@/navigation/pane';
import { webBase } from '@/utils/webBase';

let splitBack: (() => boolean) | null = null;

/** The split layout closes the open pane instead of walking the browser history. */
export function setSplitBack(back: (() => boolean) | null): void {
  splitBack = back;
}

export function goBack(): void {
  if (splitBack?.()) return;
  if (router.canGoBack()) router.back();
  // A compose or message window opened by the desktop layout closes itself.
  else if (Platform.OS === 'web' && window.opener) window.close();
  else router.replace('/');
}

/** Desktop web writes in a window floating over the mailbox, like a webmail; elsewhere the compose screen. */
export function openCompose(params: Record<string, string> = {}): void {
  // A message window (opened by double click) has no mailbox behind it: the compose route there.
  if (Platform.OS === 'web' && window.innerWidth >= SPLIT_MIN_WIDTH && !window.opener) {
    // Required here, not imported: the window pulls in the compose screen, which imports this file.
    const { openComposeWindow } = require('@/navigation/ComposeWindow') as typeof import('@/navigation/ComposeWindow');
    openComposeWindow(params);
    return;
  }
  router.push({ pathname: '/compose', params });
}
