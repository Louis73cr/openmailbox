import { MailCore, type MailCoreLike } from '@openmailbox/mail-core';
import { Paths } from 'expo-file-system';

let instance: MailCoreLike | null = null;

function directoryPath(uri: string, name: string): string {
  return decodeURIComponent(uri.replace(/^file:\/\//, '')).replace(/\/?$/, `/${name}`);
}

/** A directory of the app's documents, as a plain path for the Rust core. */
export const documentPath = (name: string) => directoryPath(Paths.document.uri, name);

/**
 * Opens the database: plaintext without `key` (local encryption off, the default), else SQLCipher with
 * the vault key (src/core/vault.ts); a plaintext database is then encrypted in place.
 */
export function openMailCore(key?: ArrayBuffer): void {
  instance ??= MailCore.openEncrypted(documentPath('mail'), key);
}

/** Server mode (src/core/remoteCore.ts): the server's core instead of this device's. */
let remote: MailCoreLike | null = null;

export function setRemoteCore(core: MailCoreLike | null): void {
  remote = core;
}

export const isServerMode = () => remote !== null;

export function mailCore(): MailCoreLike {
  if (remote) return remote;
  if (!instance) throw new Error('mail core is locked');
  return instance;
}

/** This device's own core, whatever the mode (accounts to remove when switching to the server). */
export function localMailCore(): MailCoreLike {
  if (!instance) throw new Error('mail core is locked');
  return instance;
}

export function attachmentsDirectory(): string {
  return directoryPath(Paths.cache.uri, 'attachments');
}
