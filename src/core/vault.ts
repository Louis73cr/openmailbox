// Local vault (docs/vault/README.md, "Chiffrement local et déverrouillage"): optional. Without vault.json
// the database is plaintext (the default). Once enabled, the SQLCipher key is wrapped by one unlock method.
// The header (non-secret) lives next to the database; key material in the OS keystore.
import {
  CoreError,
  VaultUnlock,
  vaultAddPrfSlot,
  vaultAddRecoverySlot,
  vaultCreate,
  vaultDecryptDatabase,
  vaultHasRecovery,
  vaultPrfSlots,
  vaultRandomKey,
  vaultRemovePrfSlot,
  vaultReplaceMethod,
  vaultUnlock,
} from '@openmailbox/mail-core';
import { Directory, File, Paths } from 'expo-file-system';
import * as SecureStore from 'expo-secure-store';

import { createPasskey, evaluatePasskey, fromBase64Url, toBase64Url } from '@/features/security/passkey';

import { documentPath, openMailCore } from './mailCore';
import { deleteAllSecrets, fromHex, setVaultKey, toHex } from './secrets';

export { fromHex, toHex };

/** `device`: keystore key, no prompt (default). `biometrics`: keystore key behind the system biometric prompt. */
export type UnlockMethod = 'device' | 'biometrics' | 'pin' | 'passphrase';

export const MAX_PIN_FAILURES = 10;
export const MIN_PIN_LENGTH = 6;
export const MIN_PASSPHRASE_LENGTH = 12;

export class WrongSecretError extends Error {
  constructor(readonly attemptsLeft?: number) {
    super('wrong secret');
  }
}
/** Too many wrong PINs: the vault and the mail database were erased. */
export class VaultWipedError extends Error {}

/**
 * `pending`: just enabled, the open database is still plaintext until the next start.
 * `disabling`: turned off; the next start decrypts the database (with the device key) and drops the vault.
 */
type Stored = { method: UnlockMethod; header: string; pending?: boolean; disabling?: boolean };

// Readable after the first unlock since boot, so the background mail check can open the database.
const DEVICE: SecureStore.SecureStoreOptions = { keychainAccessible: SecureStore.AFTER_FIRST_UNLOCK_THIS_DEVICE_ONLY };
const BIOMETRIC: SecureStore.SecureStoreOptions = {
  keychainService: 'openmailbox-vault-biometric',
  requireAuthentication: true,
  keychainAccessible: SecureStore.WHEN_UNLOCKED_THIS_DEVICE_ONLY,
};
const DEVICE_KEY = 'vault-device-key';
const BIOMETRIC_KEY = 'vault-biometric-key';
/** The hardware-bound half of the PIN key: useless without the PIN, erased after too many failures. */
const PIN_SECRET = 'vault-pin-secret';
const PIN_FAILURES = 'vault-pin-failures';

/** Device-sync state (src/core/deviceSync.ts): erased with the vault. */
export const SYNC_DIRECTORY = 'sync';
export const SYNC_KEY = 'sync-device-key';
export const SYNC_SERVER = 'sync-server';

let unlocked = false;
/** Opened with the 24 words this session: they stand for a forgotten PIN or passphrase to choose a new one. */
let recovered: string | undefined;

const headerFile = () => new File(Paths.document, 'vault.json');

function stored(): Stored | null {
  const file = headerFile();
  return file.exists ? (JSON.parse(file.textSync()) as Stored) : null;
}

function store(value: Stored): void {
  const temporary = new File(Paths.document, 'vault.json.tmp');
  temporary.write(JSON.stringify(value));
  temporary.moveSync(headerFile(), { overwrite: true });
}

async function readKey(name: string, options: SecureStore.SecureStoreOptions): Promise<ArrayBuffer> {
  const value = await SecureStore.getItemAsync(name, options);
  if (!value) throw new Error(`missing ${name}`);
  return fromHex(value);
}

/** Reuses a key already in the keystore: overwriting one a slot still needs would lose the data. */
async function ensureKey(name: string, options: SecureStore.SecureStoreOptions): Promise<ArrayBuffer> {
  const value = await SecureStore.getItemAsync(name, options);
  if (value) return fromHex(value);
  const key = vaultRandomKey();
  await SecureStore.setItemAsync(name, toHex(key), options);
  return key;
}

async function presented(method: UnlockMethod, secret = '', create = false): Promise<VaultUnlock> {
  const key = create ? ensureKey : readKey;
  switch (method) {
    case 'device':
      return new VaultUnlock.Keystore({ key: await key(DEVICE_KEY, DEVICE) });
    case 'biometrics':
      return new VaultUnlock.Keystore({ key: await key(BIOMETRIC_KEY, BIOMETRIC) });
    case 'pin':
      return new VaultUnlock.Pin({ pin: secret, hardwareSecret: await key(PIN_SECRET, DEVICE) });
    case 'passphrase':
      return new VaultUnlock.Passphrase({ passphrase: secret });
  }
}

/** Drops the keystore entries the current method does not use. */
async function forgetUnusedKeys(method: UnlockMethod): Promise<void> {
  if (method !== 'device') await SecureStore.deleteItemAsync(DEVICE_KEY, DEVICE);
  if (method !== 'biometrics') await SecureStore.deleteItemAsync(BIOMETRIC_KEY, BIOMETRIC);
  if (method !== 'pin') await SecureStore.deleteItemAsync(PIN_SECRET, DEVICE);
}

async function open(key?: ArrayBuffer): Promise<void> {
  openMailCore(key);
  unlocked = true;
  await setVaultKey(key ?? null);
  const vault = stored();
  if (vault?.pending) store({ method: vault.method, header: vault.header });
}

/** `off`: no local encryption (the default). */
export function unlockMethod(): UnlockMethod | 'off' {
  const vault = stored();
  return !vault || vault.disabling ? 'off' : vault.method;
}

/** A change of encryption on/off waits for the next start (the database is open meanwhile). */
export function restartPending(): boolean {
  const vault = stored();
  return !!(vault?.pending || vault?.disabling);
}

export const canUseBiometrics = () => SecureStore.canUseBiometricAuthentication();

/** Drops the vault once the database is plaintext again. */
async function dropVault(): Promise<void> {
  recovered = undefined;
  await forgetUnusedKeys('passphrase');
  await SecureStore.deleteItemAsync(PIN_FAILURES, DEVICE);
  const file = headerFile();
  if (file.exists) file.delete();
}

/**
 * Opens the database when no user input is needed: already open, no vault (plaintext), or the `device`
 * method. A vault being turned off is decrypted here first; if that fails it stays encrypted.
 */
export async function unlockSilently(): Promise<boolean> {
  if (unlocked) return true;
  const vault = stored();
  if (!vault) {
    await open();
    return true;
  }
  if (vault.method !== 'device') return false;
  const key = await vaultUnlock(vault.header, await presented('device'));
  if (vault.disabling) {
    try {
      await vaultDecryptDatabase(documentPath('mail'), key);
      await setVaultKey(null, key);
      await open();
      await dropVault();
      return true;
    } catch (error) {
      console.warn('[vault] decryption failed, the database stays encrypted:', String(error));
    }
  }
  await open(key);
  return true;
}

/** Unlocks with the current method; `secret` is the PIN or passphrase. Biometrics shows the system prompt. */
export async function unlock(secret?: string): Promise<void> {
  const vault = stored();
  if (!vault) throw new Error('no vault');
  if (vault.disabling) {
    await unlockSilently();
    return;
  }
  const pin = vault.method === 'pin';
  // Counted before trying, so killing the app during the check does not give a free attempt.
  const failures = pin ? Number((await SecureStore.getItemAsync(PIN_FAILURES, DEVICE)) ?? 0) + 1 : 0;
  if (pin) await SecureStore.setItemAsync(PIN_FAILURES, String(failures), DEVICE);
  let key: ArrayBuffer;
  try {
    key = await vaultUnlock(vault.header, await presented(vault.method, secret));
  } catch (error) {
    if (!CoreError.Auth.instanceOf(error)) throw error;
    if (!pin) throw new WrongSecretError();
    if (failures >= MAX_PIN_FAILURES) {
      await wipeVault();
      throw new VaultWipedError();
    }
    throw new WrongSecretError(MAX_PIN_FAILURES - failures);
  }
  if (pin) await SecureStore.deleteItemAsync(PIN_FAILURES, DEVICE);
  await open(key);
}

/** 24 whitespace-separated words: a recovery phrase rather than a PIN or passphrase. */
const isPhrase = (secret?: string) => secret?.trim().split(/\s+/).length === 24;

/** The vault's own method, or its recovery phrase when `current` is 24 words (forgotten PIN or passphrase). */
async function currentUnlock(vault: Stored, current?: string): Promise<VaultUnlock> {
  const words = current || recovered;
  return isPhrase(words) ? new VaultUnlock.Recovery({ words: words! }) : presented(vault.method, current);
}

/** Unlocked with the 24 words: changing the method needs no current PIN or passphrase. */
export const unlockedWithRecovery = () => recovered !== undefined;

/** Whether the 24-word phrase can open the vault. */
export function hasRecoveryPhrase(): boolean {
  const vault = stored();
  return !!vault && !vault.disabling && vaultHasRecovery(vault.header);
}

/**
 * Gives the vault a new 24-word phrase (the previous one stops working); show the words once.
 * `current` is the PIN or passphrase in use.
 */
export async function createRecoveryPhrase(current?: string): Promise<string> {
  const vault = stored();
  if (!vault || vault.disabling) throw new Error('no vault');
  try {
    const { headerJson, words } = await vaultAddRecoverySlot(vault.header, await currentUnlock(vault, current));
    store({ ...vault, header: headerJson });
    return words;
  } catch (error) {
    throw CoreError.Auth.instanceOf(error) ? new WrongSecretError() : error;
  }
}

/** Last resort before a wipe: opens with the 24 words. Resets the PIN attempts. */
export async function unlockWithRecoveryPhrase(words: string): Promise<void> {
  const vault = stored();
  if (!vault) throw new Error('no vault');
  let key: ArrayBuffer;
  try {
    key = await vaultUnlock(vault.header, new VaultUnlock.Recovery({ words }));
  } catch (error) {
    throw CoreError.Auth.instanceOf(error) || CoreError.InvalidInput.instanceOf(error) ? new WrongSecretError() : error;
  }
  await SecureStore.deleteItemAsync(PIN_FAILURES, DEVICE);
  recovered = words;
  await open(key);
}

/**
 * Turns local encryption on with `method`; the database is encrypted in place at the next start.
 * Turning it back on while an "off" is pending just keeps the existing vault under the new method.
 */
export async function enableEncryption(method: UnlockMethod, secret?: string): Promise<void> {
  const vault = stored();
  if (vault?.disabling) {
    await changeUnlockMethod(method, secret);
    return;
  }
  if (vault) throw new Error('already encrypted');
  const created = await vaultCreate(await presented(method, secret, true));
  store({ method, header: created.headerJson, pending: true });
  await forgetUnusedKeys(method);
}

/**
 * Turns local encryption off (`current`: the PIN or passphrase in use). The vault moves to a device key
 * so the next start can decrypt the database without asking, then drops it.
 */
export async function disableEncryption(current?: string): Promise<void> {
  await changeUnlockMethod('device', undefined, current, true);
}

/** Makes `next` the only unlock method. `current` is the PIN or passphrase in use, if any. The database key stays. */
export async function changeUnlockMethod(next: UnlockMethod, nextSecret?: string, current?: string, disabling = false): Promise<void> {
  const vault = stored();
  if (!vault) throw new Error('no vault');
  const how = await currentUnlock(vault, current);
  let header: string;
  try {
    header = await vaultReplaceMethod(vault.header, how, await presented(next, nextSecret, true));
  } catch (error) {
    throw CoreError.Auth.instanceOf(error) ? new WrongSecretError() : error;
  }
  store({ method: next, header, pending: vault.pending, disabling: disabling || undefined });
  recovered = undefined;
  await SecureStore.deleteItemAsync(PIN_FAILURES, DEVICE);
  await forgetUnusedKeys(next);
}

export type Passkey = { id: string; name: string };

/** Passkeys that also open the vault (WebAuthn PRF), next to the main method; `id` is base64url. */
export function passkeys(): Passkey[] {
  const vault = stored();
  if (!vault || vault.disabling) return [];
  return vaultPrfSlots(vault.header).map((slot) => ({ id: toBase64Url(slot.credentialId), name: slot.name }));
}

/** Only next to a method that asks for something: `device` has no unlock screen to skip. */
export function canAddPasskey(): boolean {
  const method = unlockMethod();
  return method !== 'off' && method !== 'device';
}

/** Creates a passkey and adds its slot. `current` is the PIN or passphrase in use, checked first. */
export async function addPasskey(name: string, current?: string): Promise<void> {
  const vault = stored();
  if (!vault || !canAddPasskey()) throw new Error('no vault to add a passkey to');
  const how = await presented(vault.method, current);
  try {
    await vaultUnlock(vault.header, how);
  } catch (error) {
    throw CoreError.Auth.instanceOf(error) ? new WrongSecretError() : error;
  }
  const salt = vaultRandomKey();
  const created = await createPasskey(name, toBase64Url(salt), toBase64Url(vaultRandomKey()), toBase64Url(vaultRandomKey()));
  const output = fromBase64Url(created.prf);
  try {
    const header = await vaultAddPrfSlot(vault.header, how, fromBase64Url(created.credentialId), salt, name, output);
    store({ ...vault, header });
  } finally {
    new Uint8Array(output).fill(0);
  }
}

/** Needs no secret: the main method stays. */
export function removePasskey(id: string): void {
  const vault = stored();
  if (!vault) return;
  store({ ...vault, header: vaultRemovePrfSlot(vault.header, fromBase64Url(id)) });
}

/** Unlocks with one of the vault's passkeys (system passkey sheet). */
export async function unlockWithPasskey(): Promise<void> {
  const vault = stored();
  if (!vault) throw new Error('no vault');
  const slots = vaultPrfSlots(vault.header).map((slot) => ({ id: toBase64Url(slot.credentialId), salt: toBase64Url(slot.salt) }));
  const { credentialId, prf } = await evaluatePasskey(slots, toBase64Url(vaultRandomKey()));
  const output = fromBase64Url(prf);
  try {
    await open(await vaultUnlock(vault.header, new VaultUnlock.Prf({ credentialId: fromBase64Url(credentialId), output })));
  } catch (error) {
    throw CoreError.Auth.instanceOf(error) ? new WrongSecretError() : error;
  } finally {
    new Uint8Array(output).fill(0);
  }
}

/**
 * Erases the vault, its keys, the mail database, the IMAP passwords and this device's sync state.
 * The next start begins from scratch (the 24-word phrase can then bring the accounts back).
 */
export async function wipeVault(): Promise<void> {
  await dropVault();
  await deleteAllSecrets();
  for (const key of [SYNC_KEY, SYNC_SERVER]) await SecureStore.deleteItemAsync(key, DEVICE);
  for (const name of ['mail', SYNC_DIRECTORY]) {
    const directory = new Directory(Paths.document, name);
    if (directory.exists) directory.delete();
  }
}
