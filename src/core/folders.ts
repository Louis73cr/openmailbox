import { mailCore } from './mailCore';

type FolderMaker = { createFolder?: (accountId: string, name: string, parentMailboxId: string | undefined) => Promise<unknown> };

// ponytail: the server and web cores have createFolder; the phone's own core gets it when the
// uniffi bindings are generated again (then this file goes, and mailCore().createFolder is typed).
const maker = () => (mailCore() as unknown as FolderMaker).createFolder;

export const canCreateFolder = () => maker() !== undefined;

/** A new folder of `accountId`, under `parentMailboxId` or at the top (local for POP3 accounts). */
export function createFolder(accountId: string, name: string, parentMailboxId?: string): Promise<unknown> {
  const create = maker();
  if (!create) return Promise.reject(new Error('unsupported'));
  return create.call(mailCore(), accountId, name, parentMailboxId);
}
