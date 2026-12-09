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

/** Desktop web writes in its own window, like a desktop mail client; elsewhere the compose screen. */
export function openCompose(params: Record<string, string> = {}): void {
  if (Platform.OS === 'web' && window.innerWidth >= SPLIT_MIN_WIDTH) {
    const query = new URLSearchParams(Object.entries(params).filter(([, value]) => value)).toString();
    if (window.open(`${webBase()}/compose${query ? `?${query}` : ''}`, '_blank', 'popup,width=780,height=760')) return;
  }
  router.push({ pathname: '/compose', params });
}
