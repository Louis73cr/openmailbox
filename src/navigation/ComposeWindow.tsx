import { StyleSheet, View } from 'react-native';
import { useTheme } from 'expo-router';
import { create } from 'zustand';

import ComposeScreen from '../../app/compose';

/** Desktop web: the message being written, floating over the mailbox like a webmail's compose window. */
export const useComposeWindow = create<{ params: Record<string, string> | null; opened: number }>(() => ({ params: null, opened: 0 }));

export const openComposeWindow = (params: Record<string, string>) =>
  useComposeWindow.setState((state) => ({ params, opened: state.opened + 1 }));

const closeComposeWindow = () => useComposeWindow.setState({ params: null });

export function ComposeWindow() {
  const { colors } = useTheme();
  const { params, opened } = useComposeWindow();
  if (!params) return null;
  return (
    <View style={[styles.window, { backgroundColor: colors.background, borderColor: colors.border }]}>
      {/* `opened` key: a new message starts a fresh screen. */}
      <ComposeScreen key={opened} params={params} onClose={closeComposeWindow} />
    </View>
  );
}

const styles = StyleSheet.create({
  window: {
    position: 'absolute',
    right: 24,
    bottom: 0,
    width: 600,
    height: '80%',
    maxHeight: 720,
    minHeight: 420,
    borderTopLeftRadius: 12,
    borderTopRightRadius: 12,
    borderWidth: StyleSheet.hairlineWidth,
    overflow: 'hidden',
    boxShadow: '0 8px 32px rgba(0,0,0,0.28)',
  } as object,
});
