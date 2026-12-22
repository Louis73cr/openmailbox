import { useCallback, useEffect, useRef, useState } from 'react';
import { Alert, Platform, Share, StyleSheet, View } from 'react-native';
import { useRouter, useTheme } from 'expo-router';
import { useTranslation } from 'react-i18next';
import { CameraView, useCameraPermissions } from 'expo-camera';
import Svg, { Path } from 'react-native-svg';
import { CircleCheck } from 'lucide-react-native';
import { toQR } from 'toqr';
import { CoreError, type ChainStatus, type SyncDeviceInfo, type SyncServer } from '@openmailbox/mail-core';
import type { TFunction } from 'i18next';

import {
  accountsWithoutPassword,
  addAccountWithPassword,
  checkServer,
  confirmChain,
  enterServerMode,
  joinThroughServer,
  serverInChain,
  leaveChain,
  normalizeServerUrl,
  ServerCheckError,
  signIn,
  signInWithOidc,
  signOut,
  syncDevice,
  syncNow,
  syncServer,
  type ServerInfo,
} from '@/core/deviceSync';
import { chooseClientCert, clearClientCert, clientCertSupported, currentClientCert } from '@/core/clientCert';
import { isServerMode, localMailCore, mailCore } from '@/core/mailCore';
import { queryClient, queryKeys } from '@/core/queryClient';
import { reboot } from '@/core/boot';
import { describeCoreError } from '@/features/accounts/coreErrors';
import { RecoveryWords } from '@/features/security/RecoveryWords';
import { SettingsPage } from '@/features/settings/components/SettingsPage';
import { Button, FormField, FormSection, ListRow, Typography } from '@/ui/components';

type Step =
  | { kind: 'idle' }
  | { kind: 'words'; words: string }
  | { kind: 'restore' }
  | { kind: 'offer'; qr: string }
  | { kind: 'compare'; code: string }
  | { kind: 'added'; code: string }
  | { kind: 'scan' };

/** The chain code: 10 words, compared aloud between the two screens. Wraps, selectable. */
function ChainCode({ code }: { code: string }) {
  return (
    <Typography variant="h4" selectable align="center" style={styles.chainCode}>
      {code.split(' ').join('  ')}
    </Typography>
  );
}

/** `0f3a…` (64 hex) → groups of four, easier to compare aloud. */
const grouped = (fingerprint: string) => fingerprint.match(/.{1,4}/g)!.join(' ');

function ago(seconds: bigint, t: TFunction): string {
  if (seconds === 0n) return t('sync.never');
  const minutes = Math.max(0, Math.floor((Date.now() / 1000 - Number(seconds)) / 60));
  if (minutes < 1) return t('sync.justNow');
  if (minutes < 60) return t('sync.minutesAgo', { count: minutes });
  if (minutes < 60 * 24) return t('sync.hoursAgo', { count: Math.floor(minutes / 60) });
  return t('sync.daysAgo', { count: Math.floor(minutes / (60 * 24)) });
}

function QrCode({ text, size = 220 }: { text: string; size?: number }) {
  const cells = toQR(text);
  const width = Math.sqrt(cells.length);
  let path = '';
  cells.forEach((dark, index) => {
    if (dark) path += `M${index % width} ${Math.floor(index / width)}h1v1h-1z`;
  });
  // White background and quiet zone whatever the theme: scanners need contrast.
  return (
    <View style={[styles.qr, { width: size, height: size }]}>
      <Svg width={size - 32} height={size - 32} viewBox={`0 0 ${width} ${width}`}>
        <Path d={path} fill="#000" />
      </Svg>
    </View>
  );
}

/** Camera scan of the new device's QR code (`omb-sync:…`); typing or pasting the code stays possible below. */
function QrScanner({ onScanned }: { onScanned: (code: string) => void }) {
  const { t } = useTranslation();
  const { colors } = useTheme();
  const [permission, requestPermission] = useCameraPermissions();
  const done = useRef(false);
  if (!permission) return null;
  if (!permission.granted) {
    return permission.canAskAgain ? (
      <Button title={t('sync.scanAllow')} variant="link" onPress={() => void requestPermission()} />
    ) : (
      <Typography color={colors.textSecondary}>{t('sync.cameraDenied')}</Typography>
    );
  }
  return (
    <CameraView
      style={styles.camera}
      facing="back"
      barcodeScannerSettings={{ barcodeTypes: ['qr'] }}
      onBarcodeScanned={({ data }) => {
        if (done.current || !data.startsWith('omb-sync:')) return;
        done.current = true;
        onScanned(data);
        // Scannable again if adding failed (on success the scanner goes away).
        setTimeout(() => (done.current = false), 3000);
      }}
    />
  );
}

export default function DevicesSettingsScreen() {
  const { t } = useTranslation();
  const { colors } = useTheme();
  const router = useRouter();
  const [server, setServer] = useState<SyncServer | null>(null);
  const [url, setUrl] = useState('');
  const [info, setInfo] = useState<ServerInfo | null>(null);
  const [username, setUsername] = useState('');
  const [password, setPassword] = useState('');
  const [status, setStatus] = useState<ChainStatus | null>(null);
  const [devices, setDevices] = useState<SyncDeviceInfo[]>([]);
  const [step, setStep] = useState<Step>({ kind: 'idle' });
  const [input, setInput] = useState('');
  const [busy, setBusy] = useState(false);
  const serverMode = isServerMode();
  const [advanced, setAdvanced] = useState(false);
  /** `false`: the chain lacks the server's device (made on a device, advanced options). */
  const [serverMember, setServerMember] = useState<boolean>();
  const [message, setMessage] = useState<string>();
  /** Chain accounts with no password: the user types it here (`typing`: the one being typed). */
  const [missing, setMissing] = useState<string[]>([]);
  const [typing, setTyping] = useState<string>();

  const refresh = useCallback(async () => {
    const device = await syncDevice();
    const current = device.status();
    setStatus(current);
    setDevices(device.devices());
    setMissing(current.member ? accountsWithoutPassword(device.records(), await mailCore().listAccounts()) : []);
  }, []);

  useEffect(() => {
    void syncServer().then(setServer);
    void refresh();
  }, [refresh]);

  useEffect(() => {
    if (server && status?.member) void serverInChain(server).then(setServerMember, () => undefined);
  }, [server, status?.member]);

  /** Runs `work`, shows its error in the page; an expired session signs out. */
  const attempt = async (work: () => Promise<void>) => {
    setBusy(true);
    setMessage(undefined);
    try {
      await work();
    } catch (error) {
      if (CoreError.Auth.instanceOf(error) && server) {
        await signOut();
        setServer(null);
        setMessage(t('sync.sessionExpired'));
      } else if (CoreError.NotFound.instanceOf(error)) {
        setMessage(t('sync.codeExpired'));
      } else {
        setMessage(describeCoreError(error, t));
      }
    } finally {
      setBusy(false);
      await refresh().catch(() => undefined);
    }
  };

  /** Simple mode, right after signing in: the server adds this device; errors stay on the page. */
  const joinSimply = async (signedIn: SyncServer) => {
    try {
      const hadAccounts = !!queryClient.getQueryData<unknown[]>(queryKeys.accounts)?.length;
      const { words } = await joinThroughServer(signedIn);
      await refresh();
      if (words) {
        setStep({ kind: 'words', words });
        return;
      }
      if (!hadAccounts && queryClient.getQueryData<unknown[]>(queryKeys.accounts)?.length) router.replace('/');
    } catch (error) {
      setMessage(t('sync.joinFailed', { reason: error instanceof Error ? error.message : String(error) }));
    }
  };

  const verify = async () => {
    setBusy(true);
    setMessage(undefined);
    setInfo(null);
    try {
      const normalized = normalizeServerUrl(url);
      setInfo(await checkServer(normalized));
      setUrl(normalized);
    } catch (error) {
      setMessage(error instanceof ServerCheckError ? t(`sync.problems.${error.problem}`) : t('sync.problems.unreachable'));
    } finally {
      setBusy(false);
    }
  };

  const connect = async () => {
    setBusy(true);
    setMessage(undefined);
    try {
      const signedIn = await signIn(url, username.trim(), password);
      setPassword('');
      setServer(signedIn);
      await useServer();
    } catch {
      setMessage(t('sync.signInFailed'));
    } finally {
      setBusy(false);
    }
  };

  const connectOidc = async () => {
    if (!info?.oidc) return;
    setBusy(true);
    setMessage(undefined);
    try {
      const signedIn = await signInWithOidc(url, info.oidc);
      setServer(signedIn);
      await useServer();
    } catch {
      setMessage(t('sync.oidcFailed'));
    } finally {
      setBusy(false);
    }
  };

  const addFromQr = (code: string) =>
    void attempt(async () => {
      await syncNow();
      await (await syncDevice()).addDeviceFromQr(server!, code.trim());
      setInput('');
      setStep({ kind: 'added', code: (await syncDevice()).status().chainCode ?? '' });
    });

  const disconnect = async () => {
    await signOut();
    setServer(null);
    setInfo(null);
    await reboot();
  };

  /**
   * Server mode: the mail comes from the server, which alone keeps the mailbox passwords. This
   * device's own accounts (and their passwords) go, after a confirmation when there are some.
   */
  const useServer = async () => {
    const local = await localMailCore().listAccounts();
    const confirmed =
      local.length === 0 ||
      (await new Promise<boolean>((resolve) =>
        Alert.alert(t('sync.serverModeTitle'), t('sync.serverModeMessage', { count: local.length }), [
          { text: t('common.cancel'), style: 'cancel', onPress: () => resolve(false) },
          { text: t('sync.serverModeConfirm'), onPress: () => resolve(true) },
        ]),
      ));
    if (!confirmed) {
      await signOut();
      setServer(null);
      return;
    }
    await enterServerMode();
    await reboot();
    router.replace('/');
  };

  // New device: wait until the scanning device has added us, then compare chain codes.
  useEffect(() => {
    if (step.kind !== 'offer' || !server) return;
    const timer = setInterval(() => {
      void syncDevice()
        .then((device) => device.pull(server))
        .then((next) => {
          if (next.member && next.chainCode) setStep({ kind: 'compare', code: next.chainCode });
        })
        .catch(() => undefined);
    }, 3000);
    return () => clearInterval(timer);
  }, [step, server]);

  const member = !!status?.member;
  const confirmJoined = (joined: ChainStatus) => {
    confirmChain(joined);
    const hadAccounts = !!queryClient.getQueryData<unknown[]>(queryKeys.accounts)?.length;
    void syncNow()
      .then(() => {
        // Restored from onboarding (no account yet): the accounts are back, open the mail.
        if (!hadAccounts && queryClient.getQueryData<unknown[]>(queryKeys.accounts)?.length) router.replace('/');
      })
      .catch((error) => setMessage(describeCoreError(error, t)));
  };

  /** This device forgets its chain (keys included); mail and accounts stay. To join or make another. */
  const leave = () =>
    Alert.alert(t('sync.leaveTitle'), t('sync.leaveMessage'), [
      { text: t('common.cancel'), style: 'cancel' },
      {
        text: t('sync.leave'),
        style: 'destructive',
        onPress: () =>
          void attempt(async () => {
            await leaveChain();
            setServerMember(undefined);
            await refresh();
          }),
      },
    ]);

  const revoke = (device: SyncDeviceInfo) =>
    Alert.alert(
      t('sync.revokeTitle'),
      t('sync.revokeMessage', { fingerprint: grouped(device.fingerprint).slice(0, 19) }),
      [
        { text: t('common.cancel'), style: 'cancel' },
        {
          text: t('sync.revoke'),
          style: 'destructive',
          onPress: () =>
            void attempt(async () => {
              // Apply what is pending first: revoking pulls without applying.
              await syncNow();
              await (await syncDevice()).revoke(server!, device.fingerprint);
            }),
        },
      ],
    );

  return (
    <SettingsPage title={t('sync.title')}>
      {message ? (
        <Typography color="danger" align="center">
          {message}
        </Typography>
      ) : null}

      {!server ? (
        <FormSection title={t('sync.server')} footer={info ? undefined : t('sync.intro')}>
          <FormField
            label={t('sync.serverUrl')}
            value={url}
            onChangeText={(text) => {
              setUrl(text);
              setInfo(null);
            }}
            placeholder="https://mail.example.org"
            autoCapitalize="none"
            autoCorrect={false}
            keyboardType="url"
          />
          {info ? (
            <ListRow
              title={info.name}
              subtitle={t('sync.verified', { protocol: info.version, version: info.serverVersion })}
              leading={<CircleCheck size={22} color="#34c759" />}
              chevron={false}
            />
          ) : (
            <Button title={t('sync.check')} variant="link" loading={busy} disabled={!url.trim() || busy} onPress={() => void verify()} />
          )}
          {info?.oidc ? <Button title={info.oidcName ? t('sync.signInWith', { name: info.oidcName }) : t('sync.signInOidc')} variant="link" loading={busy} disabled={busy} onPress={() => void connectOidc()} /> : null}
          {info?.password ? <FormField label={t('sync.username')} value={username} onChangeText={setUsername} autoCapitalize="none" autoCorrect={false} /> : null}
          {info?.password ? <FormField label={t('sync.password')} value={password} onChangeText={setPassword} secureTextEntry /> : null}
          {info?.password ? (
            <Button title={t('sync.signIn')} variant="link" loading={busy} disabled={!username.trim() || !password || busy} onPress={() => void connect()} />
          ) : null}
        </FormSection>
      ) : (
        <FormSection title={t('sync.server')} footer={serverMode ? t('sync.serverModeOn') : undefined}>
          <ListRow title={server.url} chevron={false} />
          <ListRow title={t('sync.signOut')} chevron={false} destructive onPress={() => void disconnect()} />
        </FormSection>
      )}

      {clientCertSupported ? <ClientCertSection url={server?.url ?? url} /> : null}

      {/* Server mode: the server is the source, no sync chain on this device. */}
      {serverMode ? null : (
        <>
          {step.kind === 'words' ? (
            <RecoveryWords
              words={step.words}
              title={t('sync.wordsTitle')}
              hint={t('sync.wordsHint')}
              onDone={() => {
                setStep({ kind: 'idle' });
                void syncNow().catch(() => undefined);
              }}
            />
          ) : null}

          {step.kind === 'restore' ? (
            <FormSection footer={t('sync.restoreHint')}>
              <FormField
                label={t('sync.restoreWords')}
                value={input}
                onChangeText={setInput}
                multiline
                autoCapitalize="none"
                autoCorrect={false}
                secureTextEntry={false}
              />
              <Button
                title={t('sync.restoreAction')}
                variant="link"
                loading={busy}
                disabled={input.trim().split(/\s+/).length !== 24 || busy}
                onPress={() =>
                  void attempt(async () => {
                    const joined = await (await syncDevice()).restore(server!, input.trim().toLowerCase().split(/\s+/).join(' '));
                    setInput('');
                    setStep({ kind: 'idle' });
                    confirmJoined(joined);
                  })
                }
              />
            </FormSection>
          ) : null}

          {step.kind === 'offer' ? (
            <FormSection footer={t('sync.offerHint')}>
              <View style={[styles.padded, styles.center]}>
                <QrCode text={step.qr} />
                <Typography selectable align="center" style={styles.mono}>
                  {step.qr}
                </Typography>
                <Button title={t('sync.share')} variant="link" onPress={() => void Share.share({ message: step.qr })} />
                <Typography color={colors.textSecondary}>{t('sync.waiting')}</Typography>
              </View>
            </FormSection>
          ) : null}

          {step.kind === 'compare' ? (
            <FormSection title={t('sync.compareTitle')} footer={t('sync.compareNew')}>
              <View style={[styles.padded, styles.center]}>
                <ChainCode code={step.code} />
                <Button
                  title={t('sync.codesMatch')}
                  onPress={() => {
                    setStep({ kind: 'idle' });
                    void syncDevice().then((device) => {
                      confirmJoined(device.status());
                      return refresh();
                    });
                  }}
                />
                <Button
                  title={t('sync.codesDiffer')}
                  variant="link"
                  color="danger"
                  onPress={() =>
                    void attempt(async () => {
                      await leaveChain();
                      setStep({ kind: 'idle' });
                    })
                  }
                />
              </View>
            </FormSection>
          ) : null}

          {server && !member && step.kind === 'idle' ? (
            <FormSection footer={t('sync.joinServerHint')}>
              <Button
                title={t('sync.joinServer')}
                loading={busy}
                disabled={busy}
                onPress={() =>
                  void attempt(async () => {
                    await joinSimply(server);
                  })
                }
              />
              <ListRow title={t('sync.advanced')} chevron={false} onPress={() => setAdvanced((shown) => !shown)} />
            </FormSection>
          ) : null}

          {server && !member && step.kind === 'idle' && advanced ? (
            <FormSection title={t('sync.join')} footer={t('sync.createHint')}>
              <ListRow
                title={t('sync.addThis')}
                onPress={() =>
                  void attempt(async () => {
                    setStep({ kind: 'offer', qr: await (await syncDevice()).offerQr(server) });
                  })
                }
              />
              <ListRow title={t('sync.restore')} onPress={() => setStep({ kind: 'restore' })} />
              <ListRow
                title={t('sync.create')}
                onPress={() =>
                  void attempt(async () => {
                    const words = await (await syncDevice()).createChain(server);
                    const created = (await syncDevice()).status();
                    confirmChain(created);
                    setStep({ kind: 'words', words });
                  })
                }
              />
            </FormSection>
          ) : null}

          {step.kind === 'added' ? (
            <FormSection title={t('sync.compareTitle')} footer={t('sync.compareAdded', { code: step.code })}>
              <View style={[styles.padded, styles.center]}>
                <ChainCode code={step.code} />
                <Button title={t('sync.done')} onPress={() => setStep({ kind: 'idle' })} />
              </View>
            </FormSection>
          ) : null}

          {server && member && serverMember === false && step.kind === 'idle' ? (
            <FormSection footer={t('sync.joinServerHint')}>
              <Button
                title={t('sync.joinServer')}
                loading={busy}
                disabled={busy}
                onPress={() =>
                  void attempt(async () => {
                    await joinSimply(server);
                    setServerMember(await serverInChain(server));
                  })
                }
              />
            </FormSection>
          ) : null}

          {member && status ? (
            <FormSection title={t('sync.chain')}>
              <ListRow title={t('sync.chainCode')} chevron={false} />
              {status.chainCode ? (
                <View style={styles.padded}>
                  <ChainCode code={status.chainCode} />
                </View>
              ) : null}
              <ListRow title={t('sync.lastVerified')} detail={ago(status.lastVerified, t)} chevron={false} />
              {server ? <ListRow title={t('sync.syncNow')} chevron={false} onPress={() => void attempt(async () => void (await syncNow()))} /> : null}
              <ListRow title={t('sync.leave')} chevron={false} destructive onPress={leave} />
            </FormSection>
          ) : null}

          {member ? (
            <FormSection title={t('sync.devices')} footer={t('sync.devicesHint')}>
              {devices.map((device) => (
                <ListRow
                  key={device.fingerprint}
                  title={device.isSelf ? t('sync.thisDevice') : device.isRecovery ? t('sync.recovery') : t('sync.otherDevice')}
                  subtitle={grouped(device.fingerprint)}
                  chevron={false}
                  // The chain refuses to remove the recovery device (the 24 words).
                  onPress={device.isSelf || device.isRecovery || !server ? undefined : () => revoke(device)}
                />
              ))}
            </FormSection>
          ) : null}

          {member && missing.length > 0 ? (
            <FormSection title={t('sync.missingPasswords')} footer={t('sync.missingPasswordsHint')}>
              {missing.map((email) =>
                typing === email ? (
                  <View key={email}>
                    <FormField label={email} value={password} onChangeText={setPassword} secureTextEntry autoFocus />
                    <Button
                      title={t('sync.add')}
                      variant="link"
                      loading={busy}
                      disabled={!password || busy}
                      onPress={() =>
                        void attempt(async () => {
                          await addAccountWithPassword(email, password);
                          setPassword('');
                          setTyping(undefined);
                        })
                      }
                    />
                  </View>
                ) : (
                  <ListRow
                    key={email}
                    title={email}
                    detail={t('sync.enterPassword')}
                    onPress={() => {
                      setPassword('');
                      setTyping(email);
                    }}
                  />
                ),
              )}
            </FormSection>
          ) : null}

          {member && server && step.kind === 'idle' ? (
            <FormSection>
              <ListRow title={t('sync.addDevice')} onPress={() => setStep({ kind: 'scan' })} />
            </FormSection>
          ) : null}

          {step.kind === 'scan' ? (
            <FormSection footer={t('sync.scanHint')}>
              <View style={[styles.padded, styles.center]}>
                <QrScanner onScanned={addFromQr} />
              </View>
              <FormField label={t('sync.scanCode')} value={input} onChangeText={setInput} autoCapitalize="none" autoCorrect={false} />
              <Button
                title={t('sync.add')}
                variant="link"
                loading={busy}
                disabled={!input.trim().startsWith('omb-sync:') || busy}
                onPress={() => addFromQr(input)}
              />
            </FormSection>
          ) : null}
        </>
      )}
    </SettingsPage>
  );
}

const styles = StyleSheet.create({
  padded: { padding: 16, gap: 12 },
  center: { alignItems: 'center' },
  chainCode: { lineHeight: 30 },
  camera: { width: 260, height: 260, borderRadius: 12, overflow: 'hidden' },
  mono: { fontFamily: Platform.select({ ios: 'Menlo', default: 'monospace' }) },
  qr: { backgroundColor: '#fff', alignItems: 'center', justifyContent: 'center', borderRadius: 12 },
});

/** Android: the mTLS certificate this phone shows the server (picked from the system KeyChain). */
function ClientCertSection({ url }: { url: string }) {
  const { t } = useTranslation();
  const [alias, setAlias] = useState(currentClientCert);
  const target = url.trim() ? normalizeServerUrl(url) : '';
  const choose = async () => {
    const chosen = await chooseClientCert(target).catch(() => null);
    if (chosen) setAlias(chosen);
  };
  return (
    <FormSection title={t('sync.clientCert')} footer={t('sync.clientCertHint')}>
      <ListRow title={alias ?? t('sync.clientCertNone')} chevron={false} onPress={target ? () => void choose() : undefined} />
      {alias ? (
        <ListRow
          title={t('sync.clientCertRemove')}
          chevron={false}
          destructive
          onPress={() => {
            clearClientCert();
            setAlias(null);
          }}
        />
      ) : null}
    </FormSection>
  );
}
