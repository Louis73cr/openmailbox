// Passkey ceremonies for unlocking with the WebAuthn PRF extension: the authenticator turns a salt
// into 32 secret bytes that open a vault slot. No signature is checked anywhere: a wrong PRF output
// simply fails to decrypt. Web: the page's host is the relying party; apps: a fixed domain set at
// build time (`PASSKEY_RP_ID`, app.config.ts), without which passkeys stay hidden.
import { Platform } from 'react-native';
import Constants from 'expo-constants';
import * as Passkeys from 'react-native-passkeys';

/** The passkey manager created or used the passkey but returned no PRF output (Bitwarden, late 2026). */
export class NoPrfError extends Error {
  constructor() {
    super('no PRF output');
  }
}

export type PasskeySalt = { id: string; salt: string };
/** Both base64url. `prf` is secret: hand it on at once, never keep or log it. */
export type PasskeyOutput = { credentialId: string; prf: string };

const rpId = (): string | undefined =>
  Platform.OS === 'web' ? undefined : (Constants.expoConfig?.extra?.passkeyRpId as string | undefined) || undefined;

/** iOS 18+ / Android 9+ with a configured domain, or a browser with WebAuthn. */
export function passkeysAvailable(): boolean {
  try {
    if (Platform.OS === 'web') return Passkeys.isSupported();
    if (!rpId()) return false;
    const version = Number.parseInt(String(Platform.Version), 10);
    const recent = Platform.OS === 'ios' ? version >= 18 : Platform.OS === 'android' && version >= 28;
    return recent && Passkeys.isSupported();
  } catch {
    return false;
  }
}

export function toBase64Url(bytes: ArrayBuffer | Uint8Array): string {
  const view = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
  return btoa(String.fromCharCode(...view))
    .replace(/\+/g, '-')
    .replace(/\//g, '_')
    .replace(/=+$/, '');
}

export function fromBase64Url(text: string): ArrayBuffer {
  const binary = atob(text.replace(/-/g, '+').replace(/_/g, '/'));
  return Uint8Array.from(binary, (c) => c.charCodeAt(0)).buffer;
}

/** The PRF output of one of `credentials`, each evaluated on its own salt. */
export async function evaluatePasskey(credentials: PasskeySalt[], challenge: string): Promise<PasskeyOutput> {
  const response = await Passkeys.get({
    challenge,
    rpId: rpId(),
    allowCredentials: credentials.map(({ id }) => ({ type: 'public-key', id })),
    userVerification: 'required',
    extensions: { prf: { evalByCredential: Object.fromEntries(credentials.map(({ id, salt }) => [id, { first: salt }])) } },
  });
  if (!response) throw new Error('passkey cancelled');
  const prf = response.clientExtensionResults.prf?.results?.first;
  if (!prf) throw new NoPrfError();
  return { credentialId: response.id, prf };
}

/**
 * Creates a passkey and returns its PRF output on `salt`. Managers that only report PRF support at
 * creation are asked again right away; none at all: `NoPrfError` (the passkey exists but is useless,
 * the user may delete it from their manager).
 */
export async function createPasskey(userName: string, salt: string, userId: string, challenge: string): Promise<PasskeyOutput> {
  const created = await Passkeys.create({
    challenge,
    rp: { id: rpId(), name: 'Open Mailbox' },
    // A fresh id per passkey: one user id would make managers replace the previous passkey.
    user: { id: userId, name: userName, displayName: userName },
    pubKeyCredParams: [
      { type: 'public-key', alg: -7 },
      { type: 'public-key', alg: -257 },
    ],
    authenticatorSelection: { residentKey: 'required', userVerification: 'required' },
    extensions: { prf: { eval: { first: salt } } },
  });
  if (!created) throw new Error('passkey cancelled');
  const prf = created.clientExtensionResults.prf;
  if (prf?.enabled === false) throw new NoPrfError();
  if (prf?.results?.first) return { credentialId: created.id, prf: prf.results.first };
  return evaluatePasskey([{ id: created.id, salt }], challenge);
}
