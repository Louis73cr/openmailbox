import { useRef, useState } from 'react';
import { Alert } from 'react-native';
import { useRouter, useTheme } from 'expo-router';
import { useTranslation } from 'react-i18next';
import { Check } from 'lucide-react-native';

import {
  addPasskey,
  canUseBiometrics,
  changeUnlockMethod,
  createRecoveryPhrase,
  disableEncryption,
  enableEncryption,
  hasRecoveryPhrase,
  MIN_PASSPHRASE_LENGTH,
  MIN_PIN_LENGTH,
  passkeys,
  removePasskey,
  restartPending,
  unlockedWithRecovery,
  unlockMethod,
  WrongSecretError,
  type UnlockMethod,
} from '@/core/vault';
import { NoPrfError, passkeysAvailable } from '@/features/security/passkey';
import { RecoveryWords } from '@/features/security/RecoveryWords';
import { SettingsPage } from '@/features/settings/components/SettingsPage';
import { Button, FormField, FormSection, ListRow, Typography } from '@/ui/components';

type Choice = UnlockMethod | 'off';
const METHODS: Choice[] = ['off', 'device', 'biometrics', 'pin', 'passphrase'];
const typed = (method: Choice) => method === 'pin' || method === 'passphrase';

export default function SecuritySettingsScreen() {
  const { t } = useTranslation();
  const { colors } = useTheme();
  const router = useRouter();
  const [current, setCurrent] = useState(unlockMethod);
  const [next, setNext] = useState(current);
  const [currentSecret, setCurrentSecret] = useState('');
  const [secret, setSecret] = useState('');
  const [confirmation, setConfirmation] = useState('');
  const [busy, setBusy] = useState(false);
  const [pending, setPending] = useState(restartPending);
  const [keys, setKeys] = useState(passkeys);
  const [hasRecovery, setHasRecovery] = useState(hasRecoveryPhrase);
  /** The 24 words, on screen once. */
  const [words, setWords] = useState<string>();
  /** Just turned on: offer the 24 words right away with the secret just chosen. */
  const [offerRecovery, setOfferRecovery] = useState(false);
  const chosenSecret = useRef<string>(undefined);
  // Opened with the 24 words (forgotten PIN or passphrase): no current secret to type.
  const needsCurrent = typed(current) && !unlockedWithRecovery();
  // Next to a method that asks for something (not `device`), never instead of it. A PIN or passphrase
  // in use is typed in the "current" field above (shown whenever the method is typed).
  const showPasskeys = next === current && current !== 'off' && current !== 'device' && passkeysAvailable();

  const changed = next !== current || typed(next);
  const problem = !typed(next) || !secret
    ? undefined
    : next === 'pin' && !new RegExp(`^\\d{${MIN_PIN_LENGTH},}$`).test(secret)
      ? t('security.pinTooShort', { count: MIN_PIN_LENGTH })
      : next === 'passphrase' && secret.length < MIN_PASSPHRASE_LENGTH
        ? t('security.passphraseTooShort', { count: MIN_PASSPHRASE_LENGTH })
        : confirmation && confirmation !== secret
          ? t('security.mismatch')
          : undefined;
  const ready = changed && !problem && (!needsCurrent || currentSecret) && (!typed(next) || confirmation === secret);

  const save = async () => {
    setBusy(true);
    try {
      if (next === 'off') await disableEncryption(currentSecret);
      else if (current === 'off') {
        await enableEncryption(next, secret);
        chosenSecret.current = secret;
        setOfferRecovery(true);
      } else await changeUnlockMethod(next, secret, currentSecret);
      setHasRecovery(hasRecoveryPhrase());
      setCurrent(next);
      setCurrentSecret('');
      setSecret('');
      setConfirmation('');
      const restart = restartPending();
      setPending(restart);
      Alert.alert(t(restart ? 'security.restart' : 'security.saved'));
    } catch (error) {
      Alert.alert(error instanceof WrongSecretError ? t(`security.wrong.${current}`) : t('security.changeFailed'));
    } finally {
      setBusy(false);
    }
  };

  const add = async () => {
    setBusy(true);
    try {
      await addPasskey(t('security.passkeyName', { date: new Date().toLocaleDateString() }), currentSecret);
      setKeys(passkeys());
      setCurrentSecret('');
      Alert.alert(t('security.passkeyAdded'));
    } catch (error) {
      Alert.alert(
        error instanceof WrongSecretError
          ? t(`security.wrong.${current}`)
          : t(error instanceof NoPrfError ? 'security.passkeyNoPrf' : 'security.passkeyFailed'),
      );
    } finally {
      setBusy(false);
    }
  };

  const makeRecovery = async (current?: string) => {
    setBusy(true);
    try {
      setWords(await createRecoveryPhrase(current));
      setHasRecovery(true);
      setOfferRecovery(false);
      chosenSecret.current = undefined;
      setCurrentSecret('');
    } catch (error) {
      Alert.alert(error instanceof WrongSecretError ? t(`security.wrong.${unlockMethod()}`) : t('security.changeFailed'));
    } finally {
      setBusy(false);
    }
  };

  const skipRecovery = () =>
    Alert.alert(t('security.skipRecoveryTitle'), t('security.skipRecoveryMessage'), [
      { text: t('common.cancel'), style: 'cancel' },
      {
        text: t('security.skipRecovery'),
        style: 'destructive',
        onPress: () => {
          setOfferRecovery(false);
          chosenSecret.current = undefined;
        },
      },
    ]);

  const remove = (id: string) =>
    Alert.alert(t('security.removePasskeyTitle'), t('security.removePasskeyMessage'), [
      { text: t('common.cancel'), style: 'cancel' },
      {
        text: t('security.removePasskey'),
        style: 'destructive',
        onPress: () => {
          removePasskey(id);
          setKeys(passkeys());
        },
      },
    ]);

  const secretInput = (method: Choice) =>
    ({
      secureTextEntry: true,
      autoCapitalize: 'none',
      autoCorrect: false,
      keyboardType: method === 'pin' ? 'number-pad' : 'default',
    }) as const;

  if (words) {
    return (
      <SettingsPage title={t('security.title')}>
        <RecoveryWords words={words} title={t('security.recoveryTitle')} hint={t('security.recoveryWordsHint')} onDone={() => setWords(undefined)} />
      </SettingsPage>
    );
  }

  if (offerRecovery) {
    return (
      <SettingsPage title={t('security.title')}>
        <FormSection title={t('security.recoveryTitle')} footer={t('security.recoveryHint')}>
          <ListRow title={t('security.createRecovery')} disabled={busy} onPress={() => void makeRecovery(chosenSecret.current)} />
          <ListRow title={t('security.skipRecovery')} chevron={false} destructive onPress={skipRecovery} />
        </FormSection>
      </SettingsPage>
    );
  }

  return (
    <SettingsPage title={t('security.title')}>
      {pending ? <Typography color={colors.warning}>{t('security.restart')}</Typography> : null}
      <FormSection title={t('security.method')} footer={t(`security.hints.${next}`)}>
        {METHODS.filter((method) => method !== 'biometrics' || current === 'biometrics' || canUseBiometrics()).map((method) => (
          <ListRow
            key={method}
            title={t(`security.methods.${method}`)}
            chevron={false}
            accessibilityState={{ selected: method === next }}
            trailing={method === next ? <Check size={20} color={colors.primary} /> : undefined}
            onPress={() => setNext(method)}
          />
        ))}
      </FormSection>

      {changed && needsCurrent ? (
        <FormSection>
          <FormField label={t('security.current')} value={currentSecret} onChangeText={setCurrentSecret} {...secretInput(current)} />
        </FormSection>
      ) : null}

      {typed(next) ? (
        <FormSection footer={problem}>
          <FormField label={t('security.new')} value={secret} onChangeText={setSecret} {...secretInput(next)} />
          <FormField label={t('security.confirm')} value={confirmation} onChangeText={setConfirmation} {...secretInput(next)} />
        </FormSection>
      ) : null}

      {showPasskeys ? (
        <FormSection title={t('security.passkeys')} footer={t('security.passkeysHint')}>
          {keys.map((key) => (
            <ListRow key={key.id} title={key.name} detail={t('security.removePasskey')} chevron={false} onPress={() => remove(key.id)} />
          ))}
          <ListRow
            title={t('security.addPasskey')}
            disabled={busy || (needsCurrent && !currentSecret)}
            onPress={() => void add()}
          />
        </FormSection>
      ) : null}

      {next === current && current !== 'off' ? (
        <FormSection title={t('security.recoveryTitle')} footer={t(hasRecovery ? 'security.recoveryHint' : 'security.noRecovery')}>
          <ListRow
            title={t(hasRecovery ? 'security.replaceRecovery' : 'security.createRecovery')}
            disabled={busy || (needsCurrent && !currentSecret)}
            onPress={() => void makeRecovery(currentSecret)}
          />
        </FormSection>
      ) : null}

      {current === 'off' && next !== 'off' ? (
        <FormSection title={t('security.receiveModeTitle')} footer={t('security.receiveMode')}>
          <ListRow title={t('security.addPopAccount')} onPress={() => router.push('/accounts/add')} />
        </FormSection>
      ) : null}

      <Button title={t('security.save')} loading={busy} disabled={!ready || busy} onPress={() => void save()} />
    </SettingsPage>
  );
}
