import { MailCore, type MailCoreLike } from '@openmailbox/mail-core';

let instance: MailCoreLike | null = null;

export function mailCore(): MailCoreLike {
  instance ??= MailCore.open('');
  return instance;
}

export function attachmentsDirectory(): string {
  return '';
}

// Server mode (mailCore.ts) is the phone's; the browser always talks to its own server.
export const isServerMode = () => false;
export const setRemoteCore = (_core: MailCoreLike | null): void => undefined;
export const localMailCore = mailCore;
