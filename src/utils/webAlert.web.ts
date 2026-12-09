import { Alert, type AlertButton } from 'react-native';

// react-native-web's Alert.alert does nothing: confirmations (delete forever, discard a draft, remove an account)
// and error messages never showed. The browser's own dialogs stand in.
// ponytail: two choices at most (cancel + the last other button); a custom dialog if a three-way alert appears.
Alert.alert = (title: string, message?: string, buttons?: AlertButton[]) => {
  const text = [title, message].filter(Boolean).join('\n\n');
  const cancel = buttons?.find((button) => button.style === 'cancel');
  const action = buttons?.filter((button) => button !== cancel).at(-1);
  if (!action || !cancel) {
    window.alert(text);
    (action ?? cancel)?.onPress?.();
  } else if (window.confirm(text)) action.onPress?.();
  else cancel.onPress?.();
};
