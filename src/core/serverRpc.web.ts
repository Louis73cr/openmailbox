// The browser is the server's own client: same origin, its session cookie.
const base = (): string => (window as { __OMW_BASE__?: string }).__OMW_BASE__ ?? '';

export const hasServer = () => true;
export const serverUrl = async () => `${window.location.origin}${base()}`;
export async function serverRpc<T>(method: string, ...args: unknown[]): Promise<T> {
  const response = await fetch(`${base()}/api/rpc/${method}`, {
    method: 'POST',
    credentials: 'include',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(args),
  });
  if (!response.ok) throw new Error((await response.text()) || String(response.status));
  return (await response.json()) as T;
}
