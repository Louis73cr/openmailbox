import type { Draft } from '@openmailbox/mail-core';

import { mailCore } from './mailCore';

/** A message waiting in the outbox: the undo window, or a scheduled send. */
export interface ScheduledSend {
  id: string;
  accountId: string;
  sendAt: number;
  recipients: string[];
  subject?: string | null;
}

type Outbox = {
  sendLater?: (draft: Draft, sendAtMs: number) => Promise<string>;
  cancelSend?: (id: string) => Promise<boolean>;
  scheduledSends?: () => Promise<ScheduledSend[]>;
};

// ponytail: the server and web cores have these; the phone's own core gets them when the uniffi
// bindings are generated again (then this file goes, and mailCore() has them typed).
const outbox = () => mailCore() as unknown as Outbox;

/** Whether this core can hold a message back (undo send, scheduled send). */
export const canSendLater = () => outbox().sendLater !== undefined;

/** Queues `draft` to leave at `sendAtMs`; resolves to the id `cancelSend` takes. */
export function sendLater(draft: Draft, sendAtMs: number): Promise<string> {
  const core = outbox();
  return core.sendLater ? core.sendLater.call(mailCore(), draft, sendAtMs) : Promise.reject(new Error('unsupported'));
}

/** `false` when the message already left. */
export function cancelSend(id: string): Promise<boolean> {
  const core = outbox();
  return core.cancelSend ? core.cancelSend.call(mailCore(), id) : Promise.resolve(false);
}

export function scheduledSends(): Promise<ScheduledSend[]> {
  const core = outbox();
  return core.scheduledSends ? core.scheduledSends.call(mailCore()) : Promise.resolve([]);
}
