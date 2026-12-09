// The server's own RPCs from the phone: only in server mode (a local core has no server).
import { mailCore } from './mailCore';
import { RemoteMailCore } from './remoteCore';

const remote = () => {
  const core = mailCore();
  return core instanceof RemoteMailCore ? core : null;
};

export const hasServer = () => remote() !== null;
export const serverUrl = async () => (await remote()?.serverUrl()) ?? null;
export function serverRpc<T>(method: string, ...args: unknown[]): Promise<T> {
  const core = remote();
  return core ? core.rpc<T>(method, ...args) : Promise.reject(new Error('no server'));
}
