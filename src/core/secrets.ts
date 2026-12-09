// IMAP/SMTP passwords in the OS keystore, never in backups (THIS_DEVICE_ONLY). With the local vault on,
// they are also sealed under a key derived from the database key (vault_seal_secret): the keystore copy
// alone is useless without unlocking the vault.
import { vaultOpenSecret, vaultSealSecret } from '@openmailbox/mail-core';
import * as SecureStore from 'expo-secure-store';

const OPTIONS: SecureStore.SecureStoreOptions = { keychainAccessible: SecureStore.AFTER_FIRST_UNLOCK_THIS_DEVICE_ONLY };
/** Before 1.5 passwords were AFTER_FIRST_UNLOCK (iCloud Keychain / backups): moved at first read. */
const LEGACY: SecureStore.SecureStoreOptions = { keychainAccessible: SecureStore.AFTER_FIRST_UNLOCK };

const keyOf = (accountId: string) => `account-password-${accountId}`;
const legacyKeyOf = (accountId: string) => `account-secret-${accountId}`;
/** SecureStore can't list its keys: the ids with a stored password, so a wipe can erase them all. */
const INDEX = 'account-password-ids';
const LEGACY_INDEX = 'account-secret-ids';
/** Stored values: `p:<password>` or `s:<hex of the sealed password>`. */
const PLAIN = 'p:';
const SEALED = 's:';

export const toHex = (bytes: ArrayBuffer) => Array.from(new Uint8Array(bytes), (byte) => byte.toString(16).padStart(2, '0')).join('');
export const fromHex = (hex: string) => new Uint8Array(hex.match(/../g)?.map((pair) => parseInt(pair, 16)) ?? []).buffer;

/** The database key while the vault is open (set by vault.ts), null without a vault. */
let vaultKey: ArrayBuffer | null = null;

async function storedIds(): Promise<string[]> {
  const ids = await Promise.all([INDEX, LEGACY_INDEX].map(async (index) => JSON.parse((await SecureStore.getItemAsync(index, OPTIONS)) ?? '[]') as string[]));
  return [...new Set(ids.flat())];
}

async function track(accountId: string, keep: boolean): Promise<void> {
  const ids = JSON.parse((await SecureStore.getItemAsync(INDEX, OPTIONS)) ?? '[]') as string[];
  if (ids.includes(accountId) === keep) return;
  const next = keep ? [...ids, accountId] : ids.filter((id) => id !== accountId);
  await SecureStore.setItemAsync(INDEX, JSON.stringify(next), OPTIONS);
}

export async function saveSecret(accountId: string, secret: string): Promise<void> {
  const value = vaultKey ? SEALED + toHex(vaultSealSecret(vaultKey, accountId, secret)) : PLAIN + secret;
  await SecureStore.setItemAsync(keyOf(accountId), value, OPTIONS);
  await track(accountId, true);
}

/** `null` when none, or sealed while the vault is locked. */
async function read(accountId: string, key: ArrayBuffer | null): Promise<string | null> {
  const value = await SecureStore.getItemAsync(keyOf(accountId), OPTIONS);
  if (value?.startsWith(SEALED)) return key ? vaultOpenSecret(key, accountId, fromHex(value.slice(SEALED.length))) : null;
  if (value?.startsWith(PLAIN)) return value.slice(PLAIN.length);
  return SecureStore.getItemAsync(legacyKeyOf(accountId), LEGACY);
}

export async function readSecret(accountId: string): Promise<string | null> {
  const value = await SecureStore.getItemAsync(keyOf(accountId), OPTIONS);
  const secret = await read(accountId, vaultKey);
  // Legacy item, or plaintext while the vault is open: stored again in the current form.
  if (secret !== null && (!value || (vaultKey && value.startsWith(PLAIN)))) {
    await saveSecret(accountId, secret);
    await SecureStore.deleteItemAsync(legacyKeyOf(accountId), LEGACY);
  }
  return secret;
}

/**
 * The vault opened (`key`) or is being turned off (`null`, `previous`: the key the passwords are sealed
 * under): every password is stored again, sealed under `key` or in plaintext.
 */
export async function setVaultKey(key: ArrayBuffer | null, previous: ArrayBuffer | null = vaultKey ?? key): Promise<void> {
  const ids = await storedIds();
  const secrets = await Promise.all(ids.map(async (id) => [id, await read(id, previous)] as const));
  vaultKey = key;
  for (const [id, secret] of secrets) {
    const stored = await SecureStore.getItemAsync(keyOf(id), OPTIONS);
    if (secret === null || stored?.startsWith(key ? SEALED : PLAIN)) continue;
    await saveSecret(id, secret);
    await SecureStore.deleteItemAsync(legacyKeyOf(id), LEGACY);
  }
}

export async function deleteSecret(accountId: string): Promise<void> {
  await SecureStore.deleteItemAsync(keyOf(accountId), OPTIONS);
  await SecureStore.deleteItemAsync(legacyKeyOf(accountId), LEGACY);
  await track(accountId, false);
}

/** Erases every stored IMAP password (vault wipe). `knownIds`: ids of accounts listed before the wipe, if any. */
export async function deleteAllSecrets(knownIds: string[] = []): Promise<void> {
  for (const id of new Set([...(await storedIds()), ...knownIds])) {
    await SecureStore.deleteItemAsync(keyOf(id), OPTIONS);
    await SecureStore.deleteItemAsync(legacyKeyOf(id), LEGACY);
  }
  await SecureStore.deleteItemAsync(INDEX, OPTIONS);
  await SecureStore.deleteItemAsync(LEGACY_INDEX, LEGACY);
  vaultKey = null;
}
