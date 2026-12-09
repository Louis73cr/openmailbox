import { Alert, Pressable, StyleSheet, View, type AlertButton } from 'react-native';
import { useTheme } from 'expo-router';
import { create } from 'zustand';

import { Typography } from '@/ui/components';

// react-native-web's Alert.alert does nothing: confirmations and error messages show in the app's own
// dialog (AlertHost, mounted at the root), never the browser's.
type Shown = { title: string; message?: string; buttons: AlertButton[] };
const useAlerts = create<{ queue: Shown[] }>(() => ({ queue: [] }));

Alert.alert = (title: string, message?: string, buttons?: AlertButton[]) =>
  useAlerts.setState(({ queue }) => ({ queue: [...queue, { title, message, buttons: buttons?.length ? buttons : [{ text: 'OK' }] }] }));

export function AlertHost() {
  const { colors } = useTheme();
  const shown = useAlerts((state) => state.queue[0]);
  if (!shown) return null;
  const press = (button: AlertButton) => {
    useAlerts.setState(({ queue }) => ({ queue: queue.slice(1) }));
    button.onPress?.();
  };
  const cancel = shown.buttons.find((button) => button.style === 'cancel');
  return (
    <View style={styles.overlay}>
      <Pressable accessibilityRole="none" style={StyleSheet.absoluteFill} onPress={() => cancel && press(cancel)} />
      <View accessibilityRole="alert" style={[styles.dialog, { backgroundColor: colors.card }]}>
        <Typography weight="600" style={[styles.title, { color: colors.text }]}>
          {shown.title}
        </Typography>
        {shown.message ? (
          <Typography variant="caption" color="secondary" style={styles.message}>
            {shown.message}
          </Typography>
        ) : null}
        <View style={styles.buttons}>
          {shown.buttons.map((button, index) => {
            const main = button !== cancel && index === shown.buttons.length - 1;
            const color = button.style === 'destructive' ? '#ff3b30' : main ? '#fff' : colors.text;
            const background = main ? (button.style === 'destructive' ? 'transparent' : colors.primary) : 'transparent';
            return (
              <Pressable
                key={`${index}-${button.text}`}
                accessibilityRole="button"
                onPress={() => press(button)}
                style={({ pressed }) => [
                  styles.button,
                  { backgroundColor: background, borderColor: colors.border },
                  pressed && styles.hovered,
                ]}
              >
                <Typography weight={main ? '600' : '400'} style={{ color }}>
                  {button.text}
                </Typography>
              </Pressable>
            );
          })}
        </View>
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  overlay: { ...StyleSheet.absoluteFill, zIndex: 1000, alignItems: 'center', justifyContent: 'center', backgroundColor: 'rgba(0,0,0,0.3)' },
  dialog: { width: 320, maxWidth: '90%', borderRadius: 14, padding: 20, boxShadow: '0 12px 40px rgba(0,0,0,0.3)' } as object,
  title: { fontSize: 15, textAlign: 'center' },
  message: { marginTop: 6, fontSize: 13, textAlign: 'center' },
  buttons: { marginTop: 18, flexDirection: 'row', justifyContent: 'center', gap: 8, flexWrap: 'wrap' },
  button: { minWidth: 90, paddingHorizontal: 14, paddingVertical: 7, borderRadius: 8, borderWidth: StyleSheet.hairlineWidth, alignItems: 'center' },
  hovered: { opacity: 0.85 },
});
