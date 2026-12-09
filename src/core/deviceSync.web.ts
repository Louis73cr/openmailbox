// The browser is not a member of the sync chain in V1 (docs/vault/README.md): the server holds its data.
export function startDeviceSync(): () => void {
  return () => undefined;
}
