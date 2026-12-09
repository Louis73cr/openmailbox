// Encrypted sync between this user's devices (docs/vault/README.md, phases 2 and 3). Opt-in: nothing
// happens until the user signs in to an Open Mailbox server and creates or joins a chain in
// Settings > Devices. The chain itself (crypto, per-field last-writer-wins) is in Rust
// (core/crates/mail-ffi/src/device_sync.rs); this file maps the app's state to records and back.
import { AppState } from 'react-native';
import * as AuthSession from 'expo-auth-session';
import { Directory, Paths } from 'expo-file-system';
import * as SecureStore from 'expo-secure-store';
import { SyncDevice, vaultRandomKey, type Account, type ChainStatus, type SyncDeviceLike, type SyncRecord, type SyncServer } from '@openmailbox/mail-core';

import { storage } from '@/storage';
import { useSettingsStore, type Identity, type Signature } from '@/stores/settingsStore';
import { useSyncStore } from '@/stores/syncStore';

import { documentPath, localMailCore, mailCore, setRemoteCore } from './mailCore';
import { RemoteMailCore } from './remoteCore';
import { queryClient, queryKeys } from './queryClient';
import { deleteSecret, fromHex, readSecret, saveSecret, toHex } from './secrets';
import { SYNC_DIRECTORY, SYNC_KEY, SYNC_SERVER } from './vault';

const OPTIONS: SecureStore.SecureStoreOptions = { keychainAccessible: SecureStore.AFTER_FIRST_UNLOCK_THIS_DEVICE_ONLY };
/** Chain code whose content this device applies: set when the user created, restored or confirmed it. */
const CONFIRMED = 'device-sync.confirmed';
/** Chain code of the last full sync: until then, everything local is new to the chain (no base). */
const SYNCED = 'device-sync.synced';
/** Record keys received but not applied yet (account not reachable...): retried, never pushed back. */
const PENDING = 'device-sync.pending';

// ---- Server ----

export type OidcProvider = { issuer: string; clientId: string };
export type ServerInfo = { name: string; version: string; serverVersion: string; password: boolean; oidc?: OidcProvider; oidcName?: string };
export type ServerProblem = 'invalidUrl' | 'https' | 'unreachable' | 'notOpenMailbox' | 'unsupportedVersion';
export class ServerCheckError extends Error {
  constructor(readonly problem: ServerProblem) {
    super(problem);
  }
}

const LOCAL_HOSTS = ['localhost', '127.0.0.1', '[::1]', '10.0.2.2'];

/** `mail.example.org` → `https://mail.example.org`; no trailing slash. */
export function normalizeServerUrl(input: string): string {
  const trimmed = input.trim().replace(/\/+$/, '');
  return /^[a-z]+:\/\//i.test(trimmed) ? trimmed : `https://${trimmed}`;
}

/** Checks `<url>/.well-known/openmailbox` before anything is sent there. HTTPS unless local. */
export async function checkServer(url: string): Promise<ServerInfo> {
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    throw new ServerCheckError('invalidUrl');
  }
  if (parsed.protocol !== 'https:' && !(parsed.protocol === 'http:' && LOCAL_HOSTS.includes(parsed.hostname))) {
    throw new ServerCheckError('https');
  }
  let response: Response;
  try {
    response = await fetch(`${url}/.well-known/openmailbox`, { headers: { accept: 'application/json' } });
  } catch {
    throw new ServerCheckError('unreachable');
  }
  const about = (await response.json().catch(() => null)) as Record<string, unknown> | null;
  if (!response.ok || about?.protocol !== 'openmailbox') throw new ServerCheckError('notOpenMailbox');
  if (String(about.version) !== '1') throw new ServerCheckError('unsupportedVersion');
  const auth = Array.isArray(about.auth) ? (about.auth as unknown[]) : ['password'];
  const oidc = about.oidc as { issuer?: unknown; client_id?: unknown; name?: unknown } | undefined;
  return {
    name: String(about.name ?? parsed.host),
    version: String(about.version),
    serverVersion: String(about.server_version ?? '?'),
    password: auth.includes('password'),
    oidc:
      auth.includes('oidc') && typeof oidc?.issuer === 'string' && typeof oidc.client_id === 'string'
        ? { issuer: oidc.issuer, clientId: oidc.client_id }
        : undefined,
    oidcName: typeof oidc?.name === 'string' && oidc.name ? oidc.name : undefined,
  };
}

export class SignInError extends Error {}

/** Signs in to the server's own accounts (mail-web `/api/login`) and keeps the session token. */
export async function signIn(url: string, username: string, password: string): Promise<SyncServer> {
  const response = await fetch(`${url}/api/login`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ username, password }),
  });
  const token = response.ok ? ((await response.json()) as { token?: string }).token : undefined;
  if (!token) throw new SignInError(String(response.status));
  const server = { url, token };
  await SecureStore.setItemAsync(SYNC_SERVER, JSON.stringify(server), OPTIONS);
  return server;
}

/**
 * The app's redirect for OIDC sign-in (authorization code + PKCE in the system browser). Register it
 * on the identity provider's client next to the web one.
 */
export const OIDC_REDIRECT_URI = 'openmailbox://oauthredirect';

/** SYNC_SERVER with OIDC: the access token is `token`, renewed with the refresh token before it expires. */
type StoredServer = SyncServer & { oidc?: OidcProvider & { refreshToken: string; expiresAt: number } };

interface Tokens {
  accessToken: string;
  refreshToken?: string;
  expiresIn?: number;
}

/**
 * Token endpoint call, done here: expo-auth-session strips the URL's trailing slash, and Authentik's
 * endpoint (`/application/o/token/`) answers 404 without it.
 */
async function tokenRequest(discovery: AuthSession.DiscoveryDocument, params: Record<string, string>): Promise<Tokens> {
  if (!discovery.tokenEndpoint) throw new SignInError('no token endpoint');
  const response = await fetch(discovery.tokenEndpoint, {
    method: 'POST',
    headers: { 'content-type': 'application/x-www-form-urlencoded', accept: 'application/json' },
    body: new URLSearchParams(params).toString(),
  });
  const body = (await response.json().catch(() => null)) as Record<string, unknown> | null;
  if (!response.ok || typeof body?.access_token !== 'string') {
    throw new SignInError(`token endpoint ${response.status}: ${String(body?.error ?? '')}`);
  }
  return {
    accessToken: body.access_token,
    refreshToken: typeof body.refresh_token === 'string' ? body.refresh_token : undefined,
    expiresIn: typeof body.expires_in === 'number' ? body.expires_in : undefined,
  };
}

async function keepTokens(url: string, provider: OidcProvider, tokens: Tokens, previousRefresh?: string): Promise<SyncServer> {
  const refreshToken = tokens.refreshToken ?? previousRefresh;
  if (!refreshToken) throw new SignInError('no refresh token (offline_access)');
  const stored: StoredServer = {
    url,
    token: tokens.accessToken,
    oidc: { ...provider, refreshToken, expiresAt: Date.now() + (tokens.expiresIn ?? 300) * 1000 },
  };
  await SecureStore.setItemAsync(SYNC_SERVER, JSON.stringify(stored), OPTIONS);
  return { url, token: tokens.accessToken };
}

/** Signs in with the identity provider the server advertises (`/.well-known/openmailbox`). */
export async function signInWithOidc(url: string, provider: OidcProvider): Promise<SyncServer> {
  const discovery = await AuthSession.fetchDiscoveryAsync(provider.issuer);
  const request = new AuthSession.AuthRequest({
    clientId: provider.clientId,
    redirectUri: OIDC_REDIRECT_URI,
    scopes: ['openid', 'profile', 'email', 'offline_access'],
    usePKCE: true,
  });
  // Checks `state` against the request.
  const result = await request.promptAsync(discovery);
  if (result.type !== 'success') throw new SignInError(result.type);
  const tokens = await tokenRequest(discovery, {
    grant_type: 'authorization_code',
    client_id: provider.clientId,
    code: result.params.code,
    redirect_uri: OIDC_REDIRECT_URI,
    code_verifier: request.codeVerifier!,
  });
  return keepTokens(url, provider, tokens);
}

let refreshing: Promise<SyncServer> | null = null;

/** One refresh at a time: providers may rotate the refresh token. Fails soft: the server then says Auth. */
function refresh(stored: StoredServer & { oidc: NonNullable<StoredServer['oidc']> }): Promise<SyncServer> {
  refreshing ??= (async () => {
    const { refreshToken, expiresAt: _expiresAt, ...provider } = stored.oidc;
    try {
      const discovery = await AuthSession.fetchDiscoveryAsync(provider.issuer);
      const tokens = await tokenRequest(discovery, { grant_type: 'refresh_token', client_id: provider.clientId, refresh_token: refreshToken });
      return await keepTokens(stored.url, provider, tokens, refreshToken);
    } catch (error) {
      console.warn('[device-sync] token refresh failed:', String(error));
      return { url: stored.url, token: stored.token };
    }
  })().finally(() => {
    refreshing = null;
  });
  return refreshing;
}

export async function syncServer(): Promise<SyncServer | null> {
  const value = await SecureStore.getItemAsync(SYNC_SERVER, OPTIONS);
  if (!value) return null;
  const stored = JSON.parse(value) as StoredServer;
  if (stored.oidc && Date.now() > stored.oidc.expiresAt - 60_000) return refresh({ ...stored, oidc: stored.oidc });
  return { url: stored.url, token: stored.token };
}

export async function signOut(): Promise<void> {
  await SecureStore.deleteItemAsync(SYNC_SERVER, OPTIONS);
  stopServerMode();
}

// ---- Server mode: signed in to a server, the mail is the server's ----

let remoteCore: RemoteMailCore | null = null;

/** At boot: a signed-in server serves the mail (no mailbox password on this device). */
export async function startServerMode(): Promise<boolean> {
  if (!(await SecureStore.getItemAsync(SYNC_SERVER, OPTIONS))) return false;
  remoteCore ??= new RemoteMailCore(syncServer);
  setRemoteCore(remoteCore);
  return true;
}

export function stopServerMode(): void {
  remoteCore?.stop();
  remoteCore = null;
  setRemoteCore(null);
}

/**
 * Right after signing in: this device's own accounts go (mail and passwords; the server has them
 * or gets them added), so does its sync chain, and the server's core takes over.
 */
export async function enterServerMode(): Promise<void> {
  const local = localMailCore();
  for (const account of await local.listAccounts()) {
    await local.removeAccount(account.id);
    await deleteSecret(account.id);
  }
  if ((await syncDevice()).status().member) await leaveChain();
  await startServerMode();
}

// ---- This device ----

let device: SyncDeviceLike | null = null;

/** The sync state is sealed under its own keystore key, so it works with local encryption on or off. */
export async function syncDevice(): Promise<SyncDeviceLike> {
  if (!device) {
    let key = await SecureStore.getItemAsync(SYNC_KEY, OPTIONS);
    if (!key) {
      key = toHex(vaultRandomKey());
      await SecureStore.setItemAsync(SYNC_KEY, key, OPTIONS);
    }
    device = SyncDevice.open(documentPath(SYNC_DIRECTORY), fromHex(key));
  }
  return device;
}

/** The user trusts this chain (created, restored, or chain codes compared): its content is applied. */
export function confirmChain(status: ChainStatus): void {
  if (status.chainCode) storage.set(CONFIRMED, status.chainCode);
}

/** Calls an RPC of the server's own chain device (mail-web `/api/rpc/<method>`, PROTOCOL.md). */
async function serverRpc<T>(server: SyncServer, method: string, args: unknown[] = []): Promise<T> {
  const response = await fetch(`${server.url}/api/rpc/${method}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', authorization: `Bearer ${server.token}` },
    body: JSON.stringify(args),
  });
  const body = (await response.json().catch(() => null)) as T & { message?: string };
  if (!response.ok) throw new Error(body?.message ?? `${method}: HTTP ${response.status} ${JSON.stringify(body) ?? ""}`);
  return body;
}

/**
 * Simple mode: the server is a chain member and adds this device itself, the sign-in being the
 * proof (no QR, no codes to compare). Without a chain yet, the server creates it and returns its
 * 24 recovery words, to show once (neither side keeps them).
 */
export async function joinThroughServer(server: SyncServer): Promise<{ words?: string }> {
  const device = await syncDevice();
  const onServer = await serverRpc<ChainStatus>(server, 'syncStatus');
  let words: string | undefined;
  if (!device.status().member) {
    if (!onServer.member) words = await serverRpc<string>(server, 'syncCreate');
    await serverRpc<string>(server, 'syncAddDevice', [await device.offerQr(server)]);
    confirmChain(await device.pull(server));
  } else if (!onServer.member) {
    // Chain made on this device (advanced options): it adds the server, which then publishes its accounts.
    await device.addDeviceFromQr(server, await serverRpc<string>(server, 'syncOfferQr'));
    await serverRpc(server, 'syncPublishAccounts');
  }
  await syncNow();
  return { words };
}

/** Whether the server's own device is in the chain (simple mode needs it). */
export async function serverInChain(server: SyncServer): Promise<boolean> {
  return (await serverRpc<ChainStatus>(server, 'syncStatus')).member;
}

/** Forgets this device's sync identity (e.g. the chain codes did not match): new keys, no chain. */
export async function leaveChain(): Promise<void> {
  device = null;
  base = null;
  await SecureStore.deleteItemAsync(SYNC_KEY, OPTIONS);
  const directory = new Directory(Paths.document, SYNC_DIRECTORY);
  if (directory.exists) directory.delete();
  for (const key of [CONFIRMED, SYNCED, PENDING]) storage.remove(key);
}

// ---- Records ----

/** Settings that make sense on every device (not ids, not per-device UI state). */
export const SYNCED_SETTINGS = [
  'themePreference',
  'language',
  'hapticsEnabled',
  'reduceMotion',
  'loadRemoteImages',
  'contactPictures',
  'sentFromFooter',
  'notificationsEnabled',
  'filterEnabled',
] as const;
type SyncedSettings = { [K in (typeof SYNCED_SETTINGS)[number]]: unknown };

export type LocalState = SyncedSettings & {
  accountNames: Record<string, string>;
  identities: Record<string, Identity[]>;
  signatures: Record<string, Signature>;
};

/** `object` + `field` as one map key. */
export type Snapshot = Map<string, string>;
const SEPARATOR = '\n';
export const recordKey = (object: string, field: string) => `${object}${SEPARATOR}${field}`;
const splitKey = (key: string) => key.split(SEPARATOR) as [string, string];

export function snapshotOf(records: SyncRecord[]): Snapshot {
  return new Map(records.flatMap((record) => (record.value === undefined ? [] : [[recordKey(record.object, record.field), record.value]])));
}

/**
 * The app's synced state as records (docs: `account/<email>`, `identity/<email>`, `signature/<email>`,
 * `settings`). Keyed by email: account ids differ from one device to the next.
 */
export function localRecords(accounts: Account[], passwords: Record<string, string | null>, state: LocalState): Snapshot {
  const records: Snapshot = new Map();
  const set = (object: string, field: string, value: string | undefined | null) => {
    if (value !== undefined && value !== null) records.set(recordKey(object, field), value);
  };
  for (const account of accounts) {
    const { email, id } = account;
    const endpoint = ({ host, port, security }: Account['imap']) => ({ host, port, security });
    set(`account/${email}`, 'config', JSON.stringify({ username: account.username, imap: endpoint(account.imap), smtp: endpoint(account.smtp), pop3: account.pop3 }));
    set(`account/${email}`, 'password', passwords[id]);
    set(`identity/${email}`, 'name', account.displayName);
    set(`identity/${email}`, 'label', state.accountNames[id]);
    if (state.identities[id]?.length) set(`identity/${email}`, 'aliases', JSON.stringify(state.identities[id]));
    set(`signature/${email}`, 'text', state.signatures[id]?.text);
    set(`signature/${email}`, 'html', state.signatures[id]?.html);
  }
  for (const name of SYNCED_SETTINGS) set('settings', name, JSON.stringify(state[name]));
  return records;
}

/**
 * Three-way merge against `base` (the chain state at the previous sync): a field changed here is pushed
 * (a missing one as a deletion), a field changed only remotely is applied. `pending` fields were
 * received but not applied yet: never pushed, applied again.
 */
export function plan(base: Snapshot, local: Snapshot, remote: Snapshot, pending: Set<string>): { push: SyncRecord[]; apply: string[] } {
  const push: SyncRecord[] = [];
  const apply: string[] = [];
  for (const key of new Set([...base.keys(), ...local.keys(), ...remote.keys()])) {
    const mine = local.get(key);
    const theirs = remote.get(key);
    if (mine === theirs) continue;
    if (!pending.has(key) && mine !== base.get(key)) {
      const [object, field] = splitKey(key);
      push.push({ object, field, value: mine });
    } else {
      apply.push(key);
    }
  }
  return { push, apply };
}

/** Applies remote fields to the app; returns the keys that could not be applied (retried next time). */
export async function applyRemote(keys: string[], remote: Snapshot, accounts: Account[]): Promise<string[]> {
  const core = mailCore();
  const settings = useSettingsStore.getState();
  const failed: string[] = [];
  const byObject = new Map<string, string[]>();
  for (const key of keys) {
    const [object, field] = splitKey(key);
    byObject.set(object, [...(byObject.get(object) ?? []), field]);
  }
  const value = (object: string, field: string) => remote.get(recordKey(object, field));
  let list = accounts;
  let accountsChanged = false;
  // Accounts first: identities and signatures need them.
  const ordered = [...byObject].sort(([a], [b]) => Number(!a.startsWith('account/')) - Number(!b.startsWith('account/')));

  for (const [object, fields] of ordered) {
    const slash = object.indexOf('/');
    const kind = slash < 0 ? object : object.slice(0, slash);
    const email = object.slice(slash + 1);
    const local = list.find((account) => account.email === email);
    try {
      if (kind === 'settings') {
        const changes = Object.fromEntries(
          fields.flatMap((field) => {
            const raw = value(object, field);
            return (SYNCED_SETTINGS as readonly string[]).includes(field) && raw !== undefined ? [[field, JSON.parse(raw)]] : [];
          }),
        );
        useSettingsStore.setState(changes);
      } else if (kind === 'account') {
        const config = value(object, 'config');
        const password = value(object, 'password');
        if (!config) {
          // Removed on another device.
          if (local && fields.includes('config')) {
            await core.removeAccount(local.id);
            await deleteSecret(local.id);
            settings.forgetAccount(local.id);
            list = list.filter((account) => account.id !== local.id);
            accountsChanged = true;
          }
        } else if (!local) {
          // Shown in Settings > Devices (accountsWithoutPassword) for the user to type it.
          if (!password) throw new Error('no password yet');
          const account = await addChainAccount(email, remote, password);
          list = [...list, account];
          accountsChanged = true;
        } else if (fields.includes('password') && password) {
          await core.updatePassword(local.id, password);
          await saveSecret(local.id, password);
          useSyncStore.getState().setAuthRequired(local.id, false);
        }
        // ponytail: server settings changed on an existing account are not applied (the core has no
        // API to edit them); add one if users move providers often.
      } else if (kind === 'identity' || kind === 'signature') {
        if (!local) throw new Error('account not added yet');
        if (kind === 'signature') {
          settings.setSignature(local.id, { text: value(object, 'text') ?? '', html: value(object, 'html') ?? '' });
          continue;
        }
        const name = value(object, 'name');
        if (fields.includes('name') && name && name !== local.displayName) {
          await core.renameAccount(local.id, name);
          accountsChanged = true;
        }
        if (fields.includes('label')) settings.setAccountName(local.id, value(object, 'label') ?? '');
        if (fields.includes('aliases')) {
          const aliases = value(object, 'aliases');
          useSettingsStore.setState(({ identities }) => {
            const { [local.id]: _previous, ...others } = identities;
            return { identities: aliases ? { ...others, [local.id]: JSON.parse(aliases) as Identity[] } : others };
          });
        }
      }
    } catch {
      failed.push(...fields.map((field) => recordKey(object, field)));
    }
  }
  if (accountsChanged) queryClient.setQueryData(queryKeys.accounts, await core.listAccounts());
  return failed;
}

/** Adds the chain's account `email` on this device with `password`. */
async function addChainAccount(email: string, remote: Snapshot, password: string): Promise<Account> {
  const config = remote.get(recordKey(`account/${email}`, 'config'));
  if (!config) throw new Error('account not in the chain');
  const { pop3, ...servers } = JSON.parse(config) as Pick<Account, 'username' | 'imap' | 'smtp' | 'pop3'>;
  const displayName = remote.get(recordKey(`identity/${email}`, 'name')) ?? email;
  const account = await mailCore().addAccount({ ...servers, email, displayName }, password, pop3);
  await saveSecret(account.id, password);
  return account;
}

/** Chain accounts not on this device because the chain has no password for them (e.g. added from the web). */
export function accountsWithoutPassword(records: SyncRecord[], accounts: Account[]): string[] {
  const remote = snapshotOf(records);
  const here = new Set(accounts.map((account) => account.email));
  return [...remote.keys()]
    .map(splitKey)
    .filter(([object, field]) => field === 'config' && object.startsWith('account/') && !remote.has(recordKey(object, 'password')))
    .map(([object]) => object.slice('account/'.length))
    .filter((email) => !here.has(email));
}

/** Adds a chain account the user typed the password of; its identity and signature follow at the next sync. */
export async function addAccountWithPassword(email: string, password: string): Promise<void> {
  const account = await addChainAccount(email, snapshotOf((await syncDevice()).records()), password);
  queryClient.setQueryData(queryKeys.accounts, (accounts: Account[] | undefined) => [...(accounts ?? []), account]);
  void syncNow().catch(() => undefined);
}

// ---- Sync ----

/** Chain state at the end of the previous sync in this process (records() can move without a sync, e.g. revoke). */
let base: Snapshot | null = null;
let applying = false;
let running: Promise<ChainStatus | null> | null = null;
let again = false;

async function readLocal(accounts: Account[]): Promise<Snapshot> {
  const passwords = Object.fromEntries(await Promise.all(accounts.map(async (account) => [account.id, await readSecret(account.id)] as const)));
  return localRecords(accounts, passwords, useSettingsStore.getState());
}

async function run(): Promise<ChainStatus | null> {
  const server = await syncServer();
  if (!server) return null;
  const chain = await syncDevice();
  const before = chain.status();
  // Not a member yet, or a chain the user has not confirmed: nothing to apply.
  if (!before.member || !before.chainCode || storage.getString(CONFIRMED) !== before.chainCode) return chain.pull(server);
  const previous = storage.getString(SYNCED) !== before.chainCode ? new Map<string, string>() : (base ?? snapshotOf(chain.records()));
  const status = await chain.pull(server);
  const remote = snapshotOf(chain.records());
  const accounts = await mailCore().listAccounts();
  const local = await readLocal(accounts);
  const pending = new Set(JSON.parse(storage.getString(PENDING) ?? '[]') as string[]);
  const { push, apply } = plan(previous, local, remote, pending);
  applying = true;
  let failed: string[];
  try {
    failed = await applyRemote(apply, remote, accounts);
  } finally {
    applying = false;
  }
  storage.set(PENDING, JSON.stringify(failed));
  const final = push.length > 0 ? await chain.push(server, push) : status;
  base = snapshotOf(chain.records());
  storage.set(SYNCED, before.chainCode);
  return final;
}

/** Pulls, applies, pushes. Concurrent calls share one run (and one more after it if asked meanwhile). */
export function syncNow(): Promise<ChainStatus | null> {
  if (running) {
    again = true;
    return running;
  }
  running = run().finally(() => {
    running = null;
    if (again) {
      again = false;
      void syncNow().catch(() => undefined);
    }
  });
  return running;
}

let timer: ReturnType<typeof setTimeout> | undefined;
function requestSync(): void {
  if (applying) return;
  clearTimeout(timer);
  timer = setTimeout(() => void syncNow().catch((error) => console.warn('[device-sync]', String(error))), 2000);
}

/** After boot: sync now, on foreground and background, and shortly after synced state changes. */
let stop: (() => void) | null = null;
export function startDeviceSync(): () => void {
  if (stop) return stop;
  requestSync();
  const settings = useSettingsStore.subscribe((state, previous) => {
    const keys = [...SYNCED_SETTINGS, 'accountNames', 'identities', 'signatures'] as const;
    if (keys.some((key) => state[key] !== previous[key])) requestSync();
  });
  const accounts = queryClient.getQueryCache().subscribe((event) => {
    if (event.type === 'updated' && event.query.queryKey[0] === queryKeys.accounts[0]) requestSync();
  });
  const app = AppState.addEventListener('change', (state) => {
    // Timers stop in the background: sync right away.
    if (state === 'active' || state === 'background') void syncNow().catch(() => undefined);
  });
  stop = () => {
    settings();
    accounts();
    app.remove();
    clearTimeout(timer);
    stop = null;
  };
  return stop;
}
