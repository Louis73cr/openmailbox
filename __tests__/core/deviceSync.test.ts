import { Security, type Account } from '@openmailbox/mail-core';

import * as AuthSession from 'expo-auth-session';
import * as SecureStore from 'expo-secure-store';

import {
  accountsWithoutPassword,
  applyRemote,
  checkServer,
  localRecords,
  OIDC_REDIRECT_URI,
  plan,
  recordKey,
  signInWithOidc,
  syncServer,
  type LocalState,
  type Snapshot,
} from '@/core/deviceSync';
import { mailCore } from '@/core/mailCore';
import { readSecret } from '@/core/secrets';
import { useSettingsStore } from '@/stores/settingsStore';

jest.mock('@/core/vault', () => ({ SYNC_SERVER: 'sync-server', SYNC_KEY: 'sync-device-key', SYNC_DIRECTORY: 'sync' }));
jest.mock('expo-auth-session', () => {
  return {
    // Trailing slash as Authentik publishes it: it must reach the provider untouched.
    fetchDiscoveryAsync: jest.fn(async () => ({ tokenEndpoint: 'https://idp/token/', authorizationEndpoint: 'https://idp/auth' })),
    AuthRequest: jest.fn().mockImplementation((config: unknown) => ({
      config,
      codeVerifier: 'verifier',
      promptAsync: jest.fn(async () => ({ type: 'success', params: { code: 'the-code' } })),
    })),
  };
});

const endpoint = (host: string) => ({ host, port: 993, security: Security.Tls });
const account = (id: string, email: string): Account => ({
  id,
  email,
  displayName: 'Inès',
  username: email,
  imap: endpoint('imap.x.org'),
  smtp: endpoint('smtp.x.org'),
  color: 0,
});

const state = (overrides: Partial<LocalState> = {}): LocalState => ({
  themePreference: 'system',
  language: 'fr',
  hapticsEnabled: true,
  reduceMotion: false,
  loadRemoteImages: false,
  contactPictures: true,
  sentFromFooter: true,
  notificationsEnabled: true,
  filterEnabled: false,
  accountNames: {},
  identities: {},
  signatures: {},
  ...overrides,
});

describe('device sync records', () => {
  it('maps accounts by email, with their password, signature and synced settings', () => {
    const records = localRecords([account('a1', 'ines@x.org')], { a1: 'secret' }, state({ signatures: { a1: { text: 'Bises', html: '<p>Bises</p>' } } }));
    expect(records.get(recordKey('account/ines@x.org', 'password'))).toBe('secret');
    expect(JSON.parse(records.get(recordKey('account/ines@x.org', 'config'))!)).toEqual({
      username: 'ines@x.org',
      imap: endpoint('imap.x.org'),
      smtp: endpoint('smtp.x.org'),
    });
    expect(records.get(recordKey('identity/ines@x.org', 'name'))).toBe('Inès');
    expect(records.get(recordKey('signature/ines@x.org', 'text'))).toBe('Bises');
    expect(records.get(recordKey('settings', 'language'))).toBe('"fr"');
    // Per-device state is not synced.
    expect([...records.keys()].some((key) => key.includes('collapsedIds'))).toBe(false);
  });

  it('pushes local changes and deletions, applies remote ones, never pushes pending fields back', () => {
    const k = (field: string) => recordKey('settings', field);
    const base: Snapshot = new Map([
      [k('language'), '"fr"'],
      [k('reduceMotion'), 'false'],
      [k('gone'), '1'],
      [k('pending'), '1'],
    ]);
    const local: Snapshot = new Map([
      [k('language'), '"en"'], // changed here
      [k('reduceMotion'), 'false'],
      [k('pending'), '1'],
    ]);
    const remote: Snapshot = new Map([
      [k('language'), '"fr"'],
      [k('reduceMotion'), 'true'], // changed elsewhere
      [k('gone'), '1'],
      [k('pending'), '2'],
      [k('new'), '3'], // created elsewhere
    ]);
    const { push, apply } = plan(base, local, remote, new Set([k('pending')]));
    expect(push).toEqual([
      { object: 'settings', field: 'language', value: '"en"' },
      { object: 'settings', field: 'gone', value: undefined },
    ]);
    expect(apply.sort()).toEqual([k('new'), k('pending'), k('reduceMotion')].sort());
  });

  it('applies a remote account with its password, settings and signature; retries what it cannot apply', async () => {
    const core = mailCore() as unknown as Record<string, jest.Mock>;
    const added = account('b1', 'bob@y.org');
    core.addAccount.mockResolvedValueOnce(added);
    core.listAccounts.mockResolvedValueOnce([added]);
    const remote = localRecords([added], { b1: 'pw' }, state({ reduceMotion: true, signatures: { b1: { text: 'Bob', html: '<p>Bob</p>' } } }));
    remote.set(recordKey('identity/nobody@z.org', 'label'), 'Ghost');

    const failed = await applyRemote([...remote.keys()], remote, []);

    expect(core.addAccount).toHaveBeenCalledWith(expect.objectContaining({ email: 'bob@y.org', displayName: 'Inès' }), 'pw', undefined);
    expect(await readSecret('b1')).toBe('pw');
    expect(useSettingsStore.getState().reduceMotion).toBe(true);
    expect(useSettingsStore.getState().signatures.b1).toEqual({ text: 'Bob', html: '<p>Bob</p>' });
    // No such account: kept for later instead of being lost.
    expect(failed).toEqual([recordKey('identity/nobody@z.org', 'label')]);
  });

  it('lists chain accounts that have no password and are not on this device', () => {
    const records = localRecords([account('a1', 'ines@x.org'), account('a2', 'web@x.org')], { a1: 'pw', a2: null }, state());
    const asList = [...records].map(([key, value]) => {
      const [object, field] = key.split('\n');
      return { object, field, value };
    });
    expect(accountsWithoutPassword(asList, [])).toEqual(['web@x.org']);
    expect(accountsWithoutPassword(asList, [account('z', 'web@x.org')])).toEqual([]);
  });
});

describe('device sync sign-in with OIDC', () => {
  const fetchMock = jest.fn();
  beforeAll(() => {
    globalThis.fetch = fetchMock as unknown as typeof fetch;
  });

  it('reads the advertised provider, signs in with code + PKCE, refreshes the access token before it expires', async () => {
    fetchMock.mockResolvedValueOnce({
      ok: true,
      json: async () => ({ protocol: 'openmailbox', version: '1', auth: ['password', 'oidc'], oidc: { issuer: 'https://idp', client_id: 'openmailbox' } }),
    });
    const info = await checkServer('https://mail.x.org');
    const tokens = (access: string, refresh?: string) => ({
      ok: true,
      status: 200,
      json: async () => ({ access_token: access, refresh_token: refresh, expires_in: 300 }),
    });
    const tokenCall = (n: number) => {
      const [url, init] = fetchMock.mock.calls[n] as [string, RequestInit];
      return { url, body: Object.fromEntries(new URLSearchParams(String(init.body))) };
    };
    fetchMock.mockResolvedValueOnce(tokens('access-1', 'refresh-1'));
    expect(info.oidc).toEqual({ issuer: 'https://idp', clientId: 'openmailbox' });
    expect(info.password).toBe(true);

    expect(await signInWithOidc('https://mail.x.org', info.oidc!)).toEqual({ url: 'https://mail.x.org', token: 'access-1' });
    expect(AuthSession.AuthRequest).toHaveBeenCalledWith(expect.objectContaining({ usePKCE: true, redirectUri: OIDC_REDIRECT_URI, clientId: 'openmailbox' }));
    expect(tokenCall(1)).toEqual({
      url: 'https://idp/token/',
      body: { grant_type: 'authorization_code', client_id: 'openmailbox', code: 'the-code', redirect_uri: OIDC_REDIRECT_URI, code_verifier: 'verifier' },
    });
    expect(SecureStore.setItemAsync).toHaveBeenLastCalledWith('sync-server', expect.stringContaining('refresh-1'), {
      keychainAccessible: SecureStore.AFTER_FIRST_UNLOCK_THIS_DEVICE_ONLY,
    });
    expect(await syncServer()).toEqual({ url: 'https://mail.x.org', token: 'access-1' });
    expect(fetchMock).toHaveBeenCalledTimes(2);

    fetchMock.mockResolvedValueOnce(tokens('access-2'));
    jest.spyOn(Date, 'now').mockReturnValue(Date.now() + 10 * 60_000);
    expect(await syncServer()).toEqual({ url: 'https://mail.x.org', token: 'access-2' });
    expect(tokenCall(2).body).toEqual({ grant_type: 'refresh_token', client_id: 'openmailbox', refresh_token: 'refresh-1' });
    // The provider did not rotate it: the refresh token is kept.
    expect(SecureStore.setItemAsync).toHaveBeenLastCalledWith('sync-server', expect.stringContaining('refresh-1'), expect.anything());
  });
});
