import { mailCore } from './mailCore';

/** A sender whose list the user left: its mail goes to Junk. */
export interface BlockedSender {
  accountId: string;
  email: string;
  since: number;
}

type Blocking = {
  blockedSenders?: () => Promise<BlockedSender[]>;
  unblockSender?: (accountId: string, email: string) => Promise<void>;
};

// ponytail: as in outbox.ts, the phone's own core gets these with the next uniffi bindings.
const core = () => mailCore() as unknown as Blocking;

export const canListBlocked = () => core().blockedSenders !== undefined;

export function blockedSenders(): Promise<BlockedSender[]> {
  const c = core();
  return c.blockedSenders ? c.blockedSenders.call(mailCore()) : Promise.resolve([]);
}

export function unblockSender(accountId: string, email: string): Promise<void> {
  const c = core();
  return c.unblockSender ? c.unblockSender.call(mailCore(), accountId, email) : Promise.resolve();
}
