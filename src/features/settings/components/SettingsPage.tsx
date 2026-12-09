import React, { createContext, useContext } from 'react';
import { KeyboardAvoidingView, StyleSheet, View } from 'react-native';
import { ScrollView } from 'react-native-gesture-handler';
import { SafeAreaView } from 'react-native-safe-area-context';
import { router, usePathname } from 'expo-router';

import { ScreenHeader, ViewContainer } from '@/ui/components';
import { goBack } from '@/utils/navigation';

const MAX_CONTENT_WIDTH = 700;

/** Desktop web preferences (app/settings/_layout.tsx): the section list column, or the open section. */
export const SettingsPaneContext = createContext<'nav' | 'detail' | null>(null);

interface Props {
  title: string;
  children: React.ReactNode;
}

export function SettingsPage({ title, children }: Props) {
  const pane = useContext(SettingsPaneContext);
  const pathname = usePathname();
  // Desktop: the list column leaves the preferences, a section only goes back from its sub-pages.
  const onBack =
    pane === 'nav' ? () => router.replace('/') : pane === 'detail' && pathname.split('/').length <= 3 ? undefined : goBack;

  return (
    <ViewContainer grouped>
      <SafeAreaView edges={['top']} style={styles.flex}>
        <View style={styles.column}>
          <ScreenHeader title={title} onBack={onBack} />
        </View>
        <KeyboardAvoidingView style={styles.flex} behavior="padding">
          <ScrollView
            style={styles.flex}
            contentContainerStyle={styles.scroll}
            keyboardShouldPersistTaps="handled"
            contentInsetAdjustmentBehavior="automatic"
          >
            <View style={[styles.column, styles.sections]}>{children}</View>
          </ScrollView>
        </KeyboardAvoidingView>
      </SafeAreaView>
    </ViewContainer>
  );
}

const styles = StyleSheet.create({
  flex: { flex: 1 },
  scroll: { paddingTop: 8, paddingBottom: 40, paddingHorizontal: 16, gap: 28 },
  column: { width: '100%', maxWidth: MAX_CONTENT_WIDTH, alignSelf: 'center' },
  sections: { gap: 28 },
});
