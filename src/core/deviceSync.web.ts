// The browser is not a member of the sync chain in V1 (docs/vault/README.md): the server holds its data.
export function startDeviceSync(): () => void {
  return () => undefined;
}

/** The browser is already the server's client: no separate server mode (see deviceSync.ts). */
export const startServerMode = async (): Promise<boolean> => false;
export const enterServerMode = async (): Promise<void> => undefined;
