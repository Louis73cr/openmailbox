import { AlertHost } from '@/utils/webAlert';
import '@/utils/i18n';

import { Stack, useTheme } from 'expo-router';
import { StatusBar } from 'expo-status-bar';
import { View } from 'react-native';
import { useTranslation } from 'react-i18next';

import FakeSplash from '@/components/FakeSplash';
import { OfflineBanner } from '@/components/OfflineBanner';
import { Providers } from '@/components/Providers';
import { NotificationBridge } from '@/components/NotificationBridge';
import { UndoToast } from '@/components/UndoToast';
import { UnlockScreen } from '@/features/security/UnlockScreen';
import { composeTitleKey, type ComposeMode } from '@/features/composer/prefill';
import { useAppInitialization } from '@/hooks/useAppInitialization';
import { useLanguageSync } from '@/hooks/useLanguageSync';
import { useSyncOnReconnect } from '@/hooks/useSyncOnReconnect';
import { NATIVE_CHROME, translucentHeader } from '@/ui/nativeChrome';

function ThemedStatusBar() {
  const { dark } = useTheme();
  return <StatusBar style={dark ? 'light' : 'dark'} />;
}

function Navigator() {
  const { colors } = useTheme();
  const { t } = useTranslation();
  const modalHeader = (title: string, background = colors.background) => ({
    presentation: 'modal' as const,
    headerShown: NATIVE_CHROME,
    ...translucentHeader(background),
    title,
  });
  return (
    <Stack screenOptions={{ headerShown: false, contentStyle: { backgroundColor: colors.background } }}>
      <Stack.Screen
        name="compose"
        options={({ route }) => modalHeader(t(composeTitleKey((route.params as { mode?: ComposeMode } | undefined)?.mode)))}
      />
      <Stack.Screen name="accounts/add" options={modalHeader(t('accounts.setup.chooseProvider'), colors.groupedBackground)} />
      <Stack.Screen
        name="signature"
        options={{ ...modalHeader(t('accounts.signature')), headerTransparent: false, headerStyle: { backgroundColor: colors.background } }}
      />
      <Stack.Screen name="attachment" options={({ route }) => modalHeader((route.params as { name?: string } | undefined)?.name ?? '')} />
      <Stack.Screen
        name="filters"
        options={{
          presentation: 'formSheet',
          sheetAllowedDetents: [0.6, 1],
          sheetGrabberVisible: true,
          headerShown: NATIVE_CHROME,
          ...translucentHeader(colors.groupedBackground),
          title: t('threads.filters.title'),
          contentStyle: { backgroundColor: colors.groupedBackground },
        }}
      />
    </Stack>
  );
}

export default function RootLayout() {
  const { isReady, locked, start } = useAppInitialization();
  useLanguageSync();
  useSyncOnReconnect(isReady);

  return (
    <Providers>
      <View style={{ flex: 1 }}>
        <ThemedStatusBar />
        {isReady ? <OfflineBanner /> : null}
        {isReady ? <Navigator /> : locked ? <UnlockScreen onUnlocked={start} /> : <FakeSplash />}
        {isReady ? <UndoToast /> : null}
        {isReady ? <NotificationBridge /> : null}
        <AlertHost />
      </View>
    </Providers>
  );
}
