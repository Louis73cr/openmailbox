import { useCallback, useEffect, useRef, useState } from 'react';
import { AppState } from 'react-native';
import * as SplashScreen from 'expo-splash-screen';

import { boot } from '@/core/boot';
import { startDeviceSync } from '@/core/deviceSync';
import { isServerMode, mailCore } from '@/core/mailCore';
import { unlockSilently } from '@/core/vault';
import { setupOnlineManager } from '@/services/shared/network';

SplashScreen.preventAutoHideAsync().catch(() => undefined);

/** `locked`: the vault needs the user (PIN, passphrase, biometrics); call `start` once it is unlocked. */
export function useAppInitialization(): { isReady: boolean; locked: boolean; start: () => void } {
  const [state, setState] = useState<'starting' | 'locked' | 'ready'>('starting');
  const opened = useRef(false);

  const start = useCallback(() => {
    opened.current = true;
    setState('starting');
    boot()
      // Server mode: no sync chain, the server is the source.
      .then(() => void (isServerMode() || startDeviceSync()))
      .catch((error) => console.warn('[boot] mail core failed to start:', String(error)))
      .finally(() => setState('ready'));
  }, []);

  useEffect(() => setupOnlineManager(), []);

  useEffect(() => {
    if (state !== 'starting') SplashScreen.hideAsync().catch(() => undefined);
  }, [state]);

  useEffect(() => {
    unlockSilently()
      .catch((error) => {
        console.warn('[vault] silent unlock failed:', String(error));
        return false;
      })
      .then((unlocked) => (unlocked ? start() : setState('locked')));
    const subscription = AppState.addEventListener('change', (appState) => {
      if (!opened.current) return;
      if (appState === 'active') mailCore().onForeground();
      else if (appState === 'background') mailCore().onBackground();
    });
    return () => subscription.remove();
  }, [start]);

  return { isReady: state === 'ready', locked: state === 'locked', start };
}
