import { RemoteMailCore } from '@/core/remoteCore';

const fetchMock = jest.fn();
// The event stream goes through expo/fetch (React Native's fetch cannot stream a body).
jest.mock('expo/fetch', () => ({ fetch: (...args: unknown[]) => (globalThis.fetch as (...a: unknown[]) => unknown)(...args) }));
beforeAll(() => {
  globalThis.fetch = fetchMock as unknown as typeof fetch;
});

const server = jest.fn(async () => ({ url: 'https://mail.x.org', token: 'access' }));
const reply = (status: number, text: string) => ({ ok: status < 300, status, text: async () => text });

describe('server mode core', () => {
  it('calls the server RPC with the bearer token and passes core errors through', async () => {
    const core = new RemoteMailCore(server);
    fetchMock.mockResolvedValueOnce(reply(200, '[{"id":"a","email":"x@y.org","pop3":null}]'));
    expect(await core.listAccounts()).toEqual([{ id: 'a', email: 'x@y.org', pop3: undefined }]);
    const [url, init] = fetchMock.mock.calls[0] as [string, RequestInit];
    expect(url).toBe('https://mail.x.org/api/rpc/listAccounts');
    expect((init.headers as Record<string, string>).authorization).toBe('Bearer access');

    fetchMock.mockResolvedValueOnce(reply(422, '{"tag":"Server","inner":{"message":"POP off"}}'));
    await expect(core.removeAccount('a')).rejects.toMatchObject({ tag: 'Server', inner: { message: 'POP off' } });

    fetchMock.mockResolvedValueOnce(reply(401, ''));
    await expect(core.listAccounts()).rejects.toMatchObject({ tag: 'Auth' });
  });

  it('reads server events from the stream, split across chunks', async () => {
    const chunks = ['data: {"tag":"MailboxesChanged"', '}\n\ndata: {"tag":"Accounts"}\n\n'].map((text) => new TextEncoder().encode(text));
    const reader = { read: jest.fn(async () => (chunks.length ? { done: false, value: chunks.shift() } : { done: true })) };
    fetchMock.mockResolvedValueOnce({ ok: true, status: 200, body: { getReader: () => reader } });
    const events: unknown[] = [];
    const core = new RemoteMailCore(server);
    core.subscribe({ onEvent: (event: unknown) => events.push(event) });
    await new Promise((resolve) => setTimeout(resolve, 10));
    core.stop();
    expect(events).toEqual([{ tag: 'MailboxesChanged' }, { tag: 'Accounts' }]);
  });
});
