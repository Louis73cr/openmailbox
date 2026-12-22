import { Platform } from 'react-native';
import { requireOptionalNativeModule } from 'expo';

interface ClientCertModule {
  current(): { alias: string; host: string | null } | null;
  choose(host: string): Promise<string | null>;
  clear(): void;
}

// Android only (modules/client-cert): iOS and the web leave client certificates to the system.
const native = Platform.OS === 'android' ? requireOptionalNativeModule<ClientCertModule>('ClientCert') : null;

export const clientCertSupported = native != null;

/** The certificate offered to the server (mTLS), as its KeyChain alias. */
export function currentClientCert(): string | null {
  return native?.current()?.alias ?? null;
}

/** Android's picker; the certificate then goes to `url`'s host only. */
export async function chooseClientCert(url: string): Promise<string | null> {
  if (!native) return null;
  return native.choose(new URL(url).hostname);
}

export function clearClientCert(): void {
  native?.clear();
}
