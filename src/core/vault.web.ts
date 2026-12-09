// The browser talks to the mail-web server: no local database, so no local vault.
export async function unlockSilently(): Promise<boolean> {
  return true;
}
