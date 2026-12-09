import { useEffect, useState } from 'react';
import { Alert } from 'react-native';
import { useTranslation } from 'react-i18next';

import { createPasskey, NoPrfError, passkeysAvailable, toBase64Url } from '@/features/security/passkey';
import { SettingsPage } from '@/features/settings/components/SettingsPage';
import { Button, FormField, FormSection, ListRow, Typography } from '@/ui/components';

// Web build: the vault is on the server (mail-web), opened by the login password; a passkey adds a
// second way in at sign-in (PROTOCOL.md, "Passkeys"). Routes under the page's base path.
const base: string = (window as { __OMW_BASE__?: string }).__OMW_BASE__ ?? '';

type Listed = { user: string; passkeys: { id: string; name: string }[] };

async function request(path: string, body?: unknown): Promise<Response> {
  return fetch(`${base}/api/${path}`, {
    method: body === undefined ? 'GET' : 'POST',
    credentials: 'same-origin',
    headers: { 'content-type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
}

class WrongPasswordError extends Error {}

async function addPasskey(user: string, password: string, name: string): Promise<void> {
  const check = await request('passkeys', { password });
  if (check.status === 401) throw new WrongPasswordError();
  if (!check.ok) throw new Error(await check.text());
  const random = () => toBase64Url(crypto.getRandomValues(new Uint8Array(32)));
  const salt = random();
  const created = await createPasskey(user, salt, random(), random());
  const response = await request('passkeys', { password, ...created, salt, name });
  if (response.status === 401) throw new WrongPasswordError();
  if (!response.ok) throw new Error(await response.text());
}

export default function SecuritySettingsScreen() {
  const { t } = useTranslation();
  /** `null`: passkeys do not apply (no password account) or the browser has no WebAuthn. */
  const [listed, setListed] = useState<Listed | null>();
  const [password, setPassword] = useState('');
  const [busy, setBusy] = useState(false);

  const refresh = async () => {
    const response = await request('passkeys');
    setListed(response.ok && passkeysAvailable() ? ((await response.json()) as Listed) : null);
  };

  useEffect(() => {
    refresh().catch(() => setListed(null));
  }, []);

  const add = async () => {
    if (!listed) return;
    setBusy(true);
    try {
      await addPasskey(listed.user, password, t('security.passkeyName', { date: new Date().toLocaleDateString() }));
      setPassword('');
      await refresh();
      Alert.alert(t('security.passkeyAdded'));
    } catch (error) {
      Alert.alert(
        t(error instanceof WrongPasswordError ? 'security.wrongPassword' : error instanceof NoPrfError ? 'security.passkeyNoPrf' : 'security.passkeyFailed'),
      );
    } finally {
      setBusy(false);
    }
  };

  const remove = (id: string) =>
    Alert.alert(t('security.removePasskeyTitle'), t('security.removePasskeyMessage'), [
      { text: t('common.cancel'), style: 'cancel' },
      {
        text: t('security.removePasskey'),
        style: 'destructive',
        onPress: () => void request('passkeys/delete', { credentialId: id }).then(refresh),
      },
    ]);

  return (
    <SettingsPage title={t('security.title')}>
      {listed === null ? <Typography>{t('security.passkeysPasswordOnly')}</Typography> : null}
      {listed ? (
        <>
          <FormSection title={t('security.passkeys')} footer={t('security.passkeysHint')}>
            {listed.passkeys.map((key) => (
              <ListRow key={key.id} title={key.name} detail={t('security.removePasskey')} chevron={false} onPress={() => remove(key.id)} />
            ))}
            <FormField
              label={t('security.accountPassword')}
              value={password}
              onChangeText={setPassword}
              secureTextEntry
              autoCapitalize="none"
              autoCorrect={false}
              autoComplete="current-password"
            />
          </FormSection>
          <Button title={t('security.addPasskey')} loading={busy} disabled={!password || busy} onPress={() => void add()} />
        </>
      ) : null}
    </SettingsPage>
  );
}
