import { StyleSheet, View } from 'react-native';
import { Redirect, Slot, Stack, usePathname, useTheme } from 'expo-router';

import { SettingsPaneContext } from '@/features/settings/components/SettingsPage';
import { useSplitLayout } from '@/navigation/pane';

import SettingsScreen from './index';

/** Phone and narrow web: the usual stack. Desktop web: a preferences window, sections on the left. */
export default function SettingsLayout() {
  const { colors } = useTheme();
  const pathname = usePathname();
  if (!useSplitLayout()) {
    return <Stack screenOptions={{ headerShown: false, contentStyle: { backgroundColor: colors.background } }} />;
  }
  if (pathname === '/settings') return <Redirect href="/settings/accounts" />;
  return (
    <View style={styles.row}>
      <View style={[styles.nav, { borderColor: colors.border }]}>
        <SettingsPaneContext.Provider value="nav">
          <SettingsScreen />
        </SettingsPaneContext.Provider>
      </View>
      <View style={styles.detail}>
        <SettingsPaneContext.Provider value="detail">
          <Slot />
        </SettingsPaneContext.Provider>
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  row: { flex: 1, flexDirection: 'row' },
  nav: { width: 320, borderRightWidth: StyleSheet.hairlineWidth },
  detail: { flex: 1 },
});
