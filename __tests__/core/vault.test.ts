import { VaultUnlock } from '@openmailbox/mail-core';

jest.unmock('@/core/vault');

const mockFiles = new Map<string, string>();
jest.mock('expo-file-system', () => {
  class File {
    path: string;
    constructor(_directory: unknown, name: string) {
      this.path = name;
    }
    get exists() {
      return mockFiles.has(this.path);
    }
    textSync() {
      return mockFiles.get(this.path)!;
    }
    write(text: string) {
      mockFiles.set(this.path, text);
    }
    moveSync(target: File) {
      mockFiles.set(target.path, mockFiles.get(this.path)!);
      mockFiles.delete(this.path);
    }
    delete() {
      mockFiles.delete(this.path);
    }
  }
  return { File, Directory: File, Paths: { document: {} } };
});

// Fake vault: the header records the accepted secrets, `;`-separated (main method first, then passkeys).
const mockHex = (bytes: ArrayBuffer) => Array.from(new Uint8Array(bytes), (byte) => byte.toString(16).padStart(2, '0')).join('');
const mockBase64Url = (bytes: Uint8Array) => btoa(String.fromCharCode(...bytes)).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
const mockSecretOf = (how: VaultUnlock) =>
  VaultUnlock.Keystore.instanceOf(how)
    ? 'keystore'
    : VaultUnlock.Pin.instanceOf(how)
      ? `pin:${how.inner.pin}`
      : VaultUnlock.Prf.instanceOf(how)
        ? `prf:${mockHex(how.inner.credentialId)}=${mockHex(how.inner.output)}`
        : VaultUnlock.Recovery.instanceOf(how)
          ? `recovery:${how.inner.words.trim().split(/\s+/).join(' ')}`
          : 'passphrase';
const mockExtraSlotsOf = (header: string) => header.split(';').slice(1);
const mockPasskeysOf = (header: string) => mockExtraSlotsOf(header).filter((entry) => entry.startsWith('prf:'));
let mockPhrases = 0;
// Sealed secrets: `<account>:<secret>` as bytes, under any key.
const mockBytes = (text: string) => Uint8Array.from(text, (c) => c.charCodeAt(0)).buffer;
const mockText = (bytes: ArrayBuffer) => String.fromCharCode(...new Uint8Array(bytes));
const mockKey = new Uint8Array([1, 2, 3]).buffer;
const mockDecrypt = jest.fn(async (_directory: string, _key: ArrayBuffer) => undefined);
jest.mock('@openmailbox/mail-core', () => {
  const actual = jest.requireActual('@openmailbox/mail-core');
  const check = (header: string, how: unknown) => {
    if (!header.split(';').includes(mockSecretOf(how as VaultUnlock))) throw new actual.CoreError.Auth();
  };
  return {
    ...actual,
    vaultRandomKey: () => new Uint8Array(32).buffer,
    vaultCreate: async (how: VaultUnlock) => ({ headerJson: mockSecretOf(how), key: mockKey }),
    vaultUnlock: async (header: string, how: VaultUnlock) => (check(header, how), mockKey),
    vaultDecryptDatabase: (directory: string, key: ArrayBuffer) => mockDecrypt(directory, key),
    vaultReplaceMethod: async (header: string, current: VaultUnlock, next: VaultUnlock) => (
      check(header, current), [mockSecretOf(next), ...mockExtraSlotsOf(header)].join(';')
    ),
    vaultAddRecoverySlot: async (header: string, current: VaultUnlock) => {
      check(header, current);
      const words = Array.from({ length: 24 }, (_, index) => `w${index}x${mockPhrases}`).join(' ');
      mockPhrases++;
      const kept = header.split(';').filter((entry) => !entry.startsWith('recovery:'));
      return { headerJson: [...kept, `recovery:${words}`].join(';'), words };
    },
    vaultHasRecovery: (header: string) => header.split(';').some((entry) => entry.startsWith('recovery:')),
    vaultSealSecret: (_key: ArrayBuffer, account: string, secret: string) => mockBytes(`${account}:${secret}`),
    vaultOpenSecret: (_key: ArrayBuffer, account: string, sealed: ArrayBuffer) => mockText(sealed).slice(account.length + 1),
    vaultPrfSlots: (header: string) =>
      mockPasskeysOf(header).map((entry) => ({
        credentialId: new Uint8Array(entry.slice(4, entry.indexOf('=')).match(/../g)!.map((pair) => parseInt(pair, 16))).buffer,
        salt: new Uint8Array(32).fill(3).buffer,
        name: 'Phone',
      })),
    vaultAddPrfSlot: async (header: string, current: VaultUnlock, credentialId: ArrayBuffer, _salt: ArrayBuffer, _name: string, output: ArrayBuffer) => (
      check(header, current), `${header};prf:${mockHex(credentialId)}=${mockHex(output)}`
    ),
    vaultRemovePrfSlot: (header: string, credentialId: ArrayBuffer) =>
      header.split(';').filter((entry) => !entry.startsWith(`prf:${mockHex(credentialId)}=`)).join(';'),
  };
});

// The authenticator: credential "cred", PRF output 32 × 5, unless a test says otherwise.
const mockPrf = mockBase64Url(new Uint8Array(32).fill(5));
const mockCredential = mockBase64Url(Uint8Array.from('cred', (c) => c.charCodeAt(0)));
jest.mock('react-native-passkeys', () => ({
  isSupported: () => true,
  create: jest.fn(async () => ({ id: mockCredential, clientExtensionResults: { prf: { enabled: true } } })),
  get: jest.fn(async () => ({ id: mockCredential, clientExtensionResults: { prf: { results: { first: mockPrf } } } })),
}));

import * as SecureStore from 'expo-secure-store';

import { openMailCore } from '@/core/mailCore';
import { deleteAllSecrets, readSecret, saveSecret } from '@/core/secrets';
import * as Passkeys from 'react-native-passkeys';

import { NoPrfError } from '@/features/security/passkey';
import {
  addPasskey,
  canAddPasskey,
  changeUnlockMethod,
  createRecoveryPhrase,
  hasRecoveryPhrase,
  unlockWithRecoveryPhrase,
  disableEncryption,
  enableEncryption,
  restartPending,
  unlock,
  unlockMethod,
  unlockSilently,
  unlockWithPasskey,
  passkeys,
  removePasskey,
  VaultWipedError,
  WrongSecretError,
} from '@/core/vault';

describe('vault', () => {
  it('is off by default; on with a PIN, ten wrong PINs wipe everything, IMAP passwords included', async () => {
    expect(await unlockSilently()).toBe(true);
    expect(openMailCore).toHaveBeenLastCalledWith(undefined);
    expect(unlockMethod()).toBe('off');
    expect(mockFiles.size).toBe(0);

    await enableEncryption('pin', '123456');
    expect(unlockMethod()).toBe('pin');
    expect(restartPending()).toBe(true);
    await expect(changeUnlockMethod('device', undefined, '000000')).rejects.toBeInstanceOf(WrongSecretError);

    await saveSecret('account-1', 'imap password');
    await unlock('123456');
    expect(openMailCore).toHaveBeenLastCalledWith(mockKey);
    expect(restartPending()).toBe(false);
    for (let left = 9; left > 0; left--) await expect(unlock('000000')).rejects.toEqual(new WrongSecretError(left));
    await expect(unlock('000000')).rejects.toBeInstanceOf(VaultWipedError);
    expect(mockFiles.size).toBe(0);
    expect(await readSecret('account-1')).toBeNull();
  });

  it('turning encryption off decrypts the database at the next start, then drops the vault', async () => {
    await enableEncryption('passphrase', 'correct horse battery');
    await disableEncryption('correct horse battery');
    expect(unlockMethod()).toBe('off');
    expect(restartPending()).toBe(true);

    let next!: typeof import('@/core/vault');
    let reopened!: jest.Mock;
    jest.isolateModules(() => {
      next = require('@/core/vault');
      reopened = require('@/core/mailCore').openMailCore;
    });
    expect(await next.unlockSilently()).toBe(true);
    expect(mockDecrypt).toHaveBeenCalledWith(expect.stringContaining('mail'), mockKey);
    expect(reopened).toHaveBeenLastCalledWith(undefined);
    expect(mockFiles.size).toBe(0);
  });

  it('adds a passkey next to the PIN, unlocks with it, keeps it across a method change, removes it', async () => {
    await enableEncryption('pin', '123456');
    expect(canAddPasskey()).toBe(true);
    await expect(addPasskey('Phone', '000000')).rejects.toBeInstanceOf(WrongSecretError);
    expect(Passkeys.create).not.toHaveBeenCalled();

    await addPasskey('Phone', '123456');
    // Creation only reported PRF support: the output came from an immediate `get` on the new salt.
    const get = (Passkeys.get as jest.Mock).mock.calls.at(-1)![0];
    expect(get.allowCredentials).toEqual([{ type: 'public-key', id: mockCredential }]);
    expect(Object.keys(get.extensions.prf.evalByCredential)).toEqual([mockCredential]);
    expect(passkeys()).toEqual([{ id: mockCredential, name: 'Phone' }]);

    await unlockWithPasskey();
    expect(openMailCore).toHaveBeenLastCalledWith(mockKey);
    // Another output (wrong passkey): refused, no PIN attempt counted.
    (Passkeys.get as jest.Mock).mockResolvedValueOnce({
      id: mockCredential,
      clientExtensionResults: { prf: { results: { first: mockBase64Url(new Uint8Array(32).fill(6)) } } },
    });
    await expect(unlockWithPasskey()).rejects.toBeInstanceOf(WrongSecretError);

    await changeUnlockMethod('passphrase', 'correct horse battery', '123456');
    expect(passkeys()).toHaveLength(1);
    removePasskey(mockCredential);
    expect(passkeys()).toEqual([]);
    await expect(unlockWithPasskey()).rejects.toBeInstanceOf(WrongSecretError);
  });

  it('refuses a passkey manager without PRF and never offers passkeys with the device key', async () => {
    mockFiles.clear();
    await enableEncryption('passphrase', 'correct horse battery');
    (Passkeys.get as jest.Mock).mockResolvedValueOnce({ id: mockCredential, clientExtensionResults: {} });
    await expect(addPasskey('Bitwarden', 'correct horse battery')).rejects.toBeInstanceOf(NoPrfError);
    expect(passkeys()).toEqual([]);
    (Passkeys.create as jest.Mock).mockResolvedValueOnce({ id: mockCredential, clientExtensionResults: { prf: { enabled: false } } });
    await expect(addPasskey('Bitwarden', 'correct horse battery')).rejects.toBeInstanceOf(NoPrfError);

    await changeUnlockMethod('device', undefined, 'correct horse battery');
    expect(canAddPasskey()).toBe(false);
    await expect(addPasskey('Phone')).rejects.toThrow();
  });

  it('counts a PIN attempt before checking it: an interrupted check still counts', async () => {
    mockFiles.clear();
    await enableEncryption('pin', '123456');
    const core = jest.requireMock('@openmailbox/mail-core') as { vaultUnlock: (...args: unknown[]) => Promise<ArrayBuffer> };
    const real = core.vaultUnlock;
    core.vaultUnlock = async () => {
      expect(await SecureStore.getItemAsync('vault-pin-failures')).toBe('1');
      throw new Error('killed');
    };
    await expect(unlock('000000')).rejects.toThrow('killed');
    core.vaultUnlock = real;
    await expect(unlock('000000')).rejects.toEqual(new WrongSecretError(8));
    await unlock('123456');
    expect(await SecureStore.getItemAsync('vault-pin-failures')).toBeNull();
  });

  it('the 24-word phrase opens the vault, replaces a forgotten PIN and survives method changes', async () => {
    mockFiles.clear();
    await enableEncryption('pin', '123456');
    expect(hasRecoveryPhrase()).toBe(false);
    await expect(createRecoveryPhrase('000000')).rejects.toBeInstanceOf(WrongSecretError);
    const words = await createRecoveryPhrase('123456');
    expect(words.split(' ')).toHaveLength(24);
    expect(hasRecoveryPhrase()).toBe(true);

    for (let left = 9; left > 7; left--) await expect(unlock('000000')).rejects.toEqual(new WrongSecretError(left));
    await expect(unlockWithRecoveryPhrase('wrong '.repeat(24))).rejects.toBeInstanceOf(WrongSecretError);
    await unlockWithRecoveryPhrase(`  ${words.replace(/ /g, '\n')} `);
    expect(openMailCore).toHaveBeenLastCalledWith(mockKey);
    // Attempts start over.
    await expect(unlock('000000')).rejects.toEqual(new WrongSecretError(9));

    await changeUnlockMethod('passphrase', 'correct horse battery', words);
    expect(unlockMethod()).toBe('passphrase');
    expect(hasRecoveryPhrase()).toBe(true);
    // A new phrase replaces the old one.
    const next = await createRecoveryPhrase('correct horse battery');
    await expect(unlockWithRecoveryPhrase(words)).rejects.toBeInstanceOf(WrongSecretError);
    await unlockWithRecoveryPhrase(next);
  });

  it('IMAP passwords: moved off the backed-up keychain class, sealed while the vault is on, plain again once off', async () => {
    mockFiles.clear();
    await deleteAllSecrets(); // a fresh start: no vault key
    // Saved by an older version.
    await SecureStore.setItemAsync('account-secret-old', 'legacy pw');
    await SecureStore.setItemAsync('account-secret-ids', JSON.stringify(['old']));
    expect(await readSecret('old')).toBe('legacy pw');
    expect(await SecureStore.getItemAsync('account-secret-old')).toBeNull();
    expect(SecureStore.setItemAsync).toHaveBeenLastCalledWith('account-password-ids', expect.anything(), {
      keychainAccessible: SecureStore.AFTER_FIRST_UNLOCK_THIS_DEVICE_ONLY,
    });
    expect(await SecureStore.getItemAsync('account-password-old')).toBe('p:legacy pw');

    await enableEncryption('pin', '123456');
    await unlock('123456');
    expect(await SecureStore.getItemAsync('account-password-old')).toMatch(/^s:/);
    expect(await readSecret('old')).toBe('legacy pw');
    await saveSecret('new', 'new pw');
    expect(await SecureStore.getItemAsync('account-password-new')).toMatch(/^s:/);

    await disableEncryption('123456');
    let next!: typeof import('@/core/vault');
    let secrets!: typeof import('@/core/secrets');
    jest.isolateModules(() => {
      next = require('@/core/vault');
      secrets = require('@/core/secrets');
    });
    expect(await next.unlockSilently()).toBe(true);
    expect(await SecureStore.getItemAsync('account-password-new')).toBe('p:new pw');
    expect(await secrets.readSecret('old')).toBe('legacy pw');
  });
});
