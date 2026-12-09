import { useEffect, useState } from 'react';
import { Alert, KeyboardAvoidingView, StyleSheet, View } from 'react-native';
import { SafeAreaView } from 'react-native-safe-area-context';
import { useTranslation } from 'react-i18next';
import { Lock } from 'lucide-react-native';
import { useTheme } from 'expo-router';

import {
  hasRecoveryPhrase,
  passkeys,
  unlock,
  unlockMethod,
  unlockSilently,
  unlockWithPasskey,
  unlockWithRecoveryPhrase,
  VaultWipedError,
  wipeVault,
  WrongSecretError,
} from '@/core/vault';
import { NoPrfError, passkeysAvailable } from '@/features/security/passkey';
import { Button, TextField, Typography, ViewContainer } from '@/ui/components';

/** Shown at start until the vault opens; `onUnlocked` then boots the app. */
export function UnlockScreen({ onUnlocked }: { onUnlocked: () => void }) {
  const { t } = useTranslation();
  const { colors } = useTheme();
  const method = unlockMethod();
  const typed = method === 'pin' || method === 'passphrase';
  const [secret, setSecret] = useState('');
  const [error, setError] = useState<string>();
  const [busy, setBusy] = useState(false);
  const [withPasskey] = useState(() => passkeysAvailable() && passkeys().length > 0);
  const [withWords] = useState(hasRecoveryPhrase);
  /** Typing the 24 words instead (last resort before a wipe). */
  const [recovering, setRecovering] = useState(false);
  const [words, setWords] = useState('');

  const startOver = async () => {
    await wipeVault();
    if (await unlockSilently()) onUnlocked();
  };

  const submit = async () => {
    setBusy(true);
    setError(undefined);
    try {
      await unlock(secret);
      onUnlocked();
    } catch (failure) {
      setSecret('');
      if (failure instanceof VaultWipedError) {
        Alert.alert(t('security.wiped'), t('sync.afterWipe'));
        await startOver();
      } else if (failure instanceof WrongSecretError) {
        setError(
          failure.attemptsLeft === undefined ? t(`security.wrong.${method}`) : t('security.attemptsLeft', { count: failure.attemptsLeft }),
        );
      } else {
        setError(t('security.unlockFailed'));
      }
    } finally {
      setBusy(false);
    }
  };

  const submitWords = async () => {
    setBusy(true);
    setError(undefined);
    try {
      await unlockWithRecoveryPhrase(words);
      setWords('');
      if (typed) Alert.alert(t('security.recovered'));
      onUnlocked();
    } catch (failure) {
      setError(t(failure instanceof WrongSecretError ? 'security.wrongWords' : 'security.unlockFailed'));
    } finally {
      setBusy(false);
    }
  };

  const submitPasskey = async () => {
    setBusy(true);
    setError(undefined);
    try {
      await unlockWithPasskey();
      onUnlocked();
    } catch (failure) {
      setError(t(failure instanceof NoPrfError ? 'security.passkeyNoPrf' : 'security.passkeyFailed'));
    } finally {
      setBusy(false);
    }
  };

  // Biometrics: show the system prompt right away.
  useEffect(() => {
    if (method === 'biometrics') void submit();
  }, []);

  const reset = () =>
    // The 24-word phrase brings accounts back after the wipe (onboarding > restore from another device).
    Alert.alert(t('security.resetTitle'), `${t('security.resetMessage')}\n\n${t('sync.afterWipe')}`, [
      { text: t('common.cancel'), style: 'cancel' },
      { text: t('security.reset'), style: 'destructive', onPress: () => void startOver() },
    ]);

  return (
    <ViewContainer>
      <SafeAreaView style={styles.flex}>
        <KeyboardAvoidingView style={[styles.flex, styles.content]} behavior="padding">
          <View style={styles.header}>
            <Lock size={40} color={colors.primary} />
            <Typography variant="h3" align="center">
              {t('security.locked')}
            </Typography>
          </View>
          {recovering ? (
            <TextField
              value={words}
              onChangeText={setWords}
              placeholder={t('sync.restoreWords')}
              accessibilityLabel={t('sync.restoreWords')}
              multiline
              autoFocus
              autoCapitalize="none"
              autoCorrect={false}
              error={error}
            />
          ) : typed ? (
            <TextField
              value={secret}
              onChangeText={setSecret}
              onSubmitEditing={() => void submit()}
              placeholder={t(`security.methods.${method}`)}
              accessibilityLabel={t(`security.methods.${method}`)}
              secureTextEntry
              autoFocus
              autoCapitalize="none"
              autoCorrect={false}
              keyboardType={method === 'pin' ? 'number-pad' : 'default'}
              error={error}
            />
          ) : error ? (
            <Typography color="danger" align="center">
              {error}
            </Typography>
          ) : null}
          {recovering ? (
            <Button
              title={t('security.unlock')}
              loading={busy}
              disabled={words.trim().split(/\s+/).length !== 24}
              onPress={() => void submitWords()}
            />
          ) : (
            <Button title={t('security.unlock')} loading={busy} disabled={typed && !secret} onPress={() => void submit()} />
          )}
          {withWords ? (
            <Button
              title={t(recovering ? 'common.back' : 'security.unlockWithWords')}
              variant="link"
              disabled={busy}
              onPress={() => {
                setError(undefined);
                setRecovering(!recovering);
              }}
            />
          ) : null}
          {withPasskey && !recovering ? (
            <Button title={t('security.unlockWithPasskey')} variant="link" disabled={busy} onPress={() => void submitPasskey()} />
          ) : null}
          <Button title={t('security.forgot')} variant="link" color="danger" onPress={reset} />
        </KeyboardAvoidingView>
      </SafeAreaView>
    </ViewContainer>
  );
}

const styles = StyleSheet.create({
  flex: { flex: 1 },
  content: { justifyContent: 'center', padding: 24, gap: 16, maxWidth: 480, width: '100%', alignSelf: 'center' },
  header: { alignItems: 'center', gap: 12, marginBottom: 8 },
});
