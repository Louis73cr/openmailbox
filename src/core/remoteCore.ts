// Server mode: the Rust core runs on the Open Mailbox server (core/crates/mail-web), which fetches,
// sends and keeps the mail and alone knows the mailbox passwords; this device only shows it.
// Same wire format as the web build (modules/mail-core/src/index.web.ts), with a bearer token.
import { File } from 'expo-file-system';
import { fetch as streamingFetch } from 'expo/fetch';
import type { Draft, EventListener, MailCoreLike } from '@openmailbox/mail-core';

const noNulls = (_key: string, value: unknown) => (value === null ? undefined : value);

/** The server and a fresh access token (refreshed by the caller), or null once signed out. */
export type ServerAccess = () => Promise<{ url: string; token?: string } | null>;

const authError = () => Object.assign(new Error('signed out of the server'), { tag: 'Auth', inner: {} });

export class RemoteMailCore implements MailCoreLike {
  private stopped = false;

  constructor(private readonly access: ServerAccess) {}

  private async request(path: string, init: RequestInit = {}, get: typeof fetch = fetch): Promise<Response> {
    const server = await this.access();
    if (!server?.token) throw authError();
    const response = await get(`${server.url}${path}`, {
      ...init,
      headers: { ...(init.headers as Record<string, string>), authorization: `Bearer ${server.token}` },
    });
    if (response.status === 401) throw authError();
    return response;
  }

  private async call<T>(method: string, ...args: unknown[]): Promise<T> {
    const response = await this.request(`/api/rpc/${method}`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(args.map((arg) => (arg === undefined ? null : arg))),
    });
    const text = await response.text();
    if (response.status === 422) throw Object.assign(new Error(text), JSON.parse(text, noNulls));
    if (!response.ok) throw Object.assign(new Error(text || String(response.status)), { tag: 'Network', inner: { message: text } });
    return (text ? JSON.parse(text, noNulls) : undefined) as T;
  }

  /** Any RPC of the server (settings that only exist there, such as the AI connector). */
  rpc = <T>(method: string, ...args: unknown[]) => this.call<T>(method, ...args);
  serverUrl = async () => (await this.access())?.url ?? null;

  /** Server events (SSE) for as long as the app runs; reconnects after a drop. */
  subscribe(listener: EventListener): void {
    const listen = async () => {
      while (!this.stopped) {
        try {
          // React Native's own fetch has no response body stream: the events never arrived.
          const response = await this.request('/api/events', { headers: { accept: 'text/event-stream' } }, streamingFetch as unknown as typeof fetch);
          if (!response.ok || !response.body) throw new Error(`events: ${response.status}`);
          const reader = response.body!.getReader();
          const decoder = new TextDecoder();
          let buffer = '';
          for (;;) {
            const { done, value } = await reader.read();
            if (done) break;
            buffer += decoder.decode(value, { stream: true });
            let end: number;
            while ((end = buffer.indexOf('\n\n')) >= 0) {
              const data = buffer
                .slice(0, end)
                .split('\n')
                .filter((line) => line.startsWith('data:'))
                .map((line) => line.slice(5).trimStart())
                .join('\n');
              buffer = buffer.slice(end + 2);
              if (data) listener.onEvent(JSON.parse(data, noNulls));
            }
          }
        } catch (error) {
          if ((error as { tag?: string }).tag === 'Auth') return;
        }
        await new Promise((resolve) => setTimeout(resolve, 5000));
      }
    };
    void listen();
  }

  stop(): void {
    this.stopped = true;
  }

  /** Local files (picked, shared) go to the server first: the draft then names the uploaded copy. */
  private async uploaded(path: string, filename: string): Promise<string> {
    const bytes = await new File(path.startsWith('file:') ? path : `file://${path}`).bytes();
    const response = await this.request(`/api/upload?name=${encodeURIComponent(filename)}`, {
      method: 'POST',
      headers: { 'content-type': 'application/octet-stream' },
      body: bytes,
    });
    if (!response.ok) throw Object.assign(new Error(await response.text()), { tag: 'Network', inner: { message: 'upload' } });
    return (await response.json()).path;
  }

  discover = (email: string) => this.call<any>('discover', email);
  addAccount = (config: any, secret: string, pop3: any) => this.call<any>('addAccount', config, secret, pop3);
  unlockAccount = (accountId: string, secret: string) => void this.call('unlockAccount', accountId, secret);
  updatePassword = (accountId: string, secret: string) => this.call<void>('updatePassword', accountId, secret);
  listAccounts = () => this.call<any>('listAccounts');
  renameAccount = (accountId: string, displayName: string) => this.call<void>('renameAccount', accountId, displayName);
  removeAccount = (accountId: string) => this.call<void>('removeAccount', accountId);
  listMailboxes = (accountId: string | undefined) => this.call<any>('listMailboxes', accountId);
  listThreads = (scope: any, filter: any, category: any, cursor: string | undefined, limit: number) =>
    this.call<any>('listThreads', scope, filter, category, cursor, limit);
  threadEmails = (threadId: string, contextMailboxId: string | undefined) => this.call<any>('threadEmails', threadId, contextMailboxId);
  checkNewMail = (budgetMs: number) => this.call<any>('checkNewMail', budgetMs);
  body = (emailId: string) => this.call<any>('body', emailId);
  unsubscribe = (emailId: string) => this.call<any>('unsubscribe', emailId);
  /** Downloads it into `directory` (opened, shared or forwarded from there). */
  saveAttachment = async (emailId: string, index: number, directory: string) => {
    const response = await this.request(`/api/attachment/${encodeURIComponent(emailId)}/${index}`);
    if (!response.ok) throw Object.assign(new Error(String(response.status)), { tag: 'Network', inner: { message: 'attachment' } });
    const disposition = response.headers.get('content-disposition') ?? '';
    const named = /filename\*=UTF-8''([^;]+)/i.exec(disposition)?.[1] ?? /filename="?([^";]+)"?/i.exec(disposition)?.[1];
    const filename = (named ? decodeURIComponent(named) : `attachment-${index}`).replace(/[/\\]/g, '_');
    const target = new File(`file://${directory}/${emailId}-${index}`, filename);
    target.parentDirectory.create({ intermediates: true, idempotent: true });
    if (target.exists) target.delete();
    target.write(new Uint8Array(await response.arrayBuffer()));
    return decodeURIComponent(target.uri.replace(/^file:\/\//, ''));
  };
  suggestAddresses = (query: string, limit: number) => this.call<any>('suggestAddresses', query, limit);
  search = (query: string, limit: number, mailboxIds: string[]) => this.call<any>('search', query, limit, mailboxIds);
  setSenderCategory = (sender: string, category: any) => this.call<void>('setSenderCategory', sender, category);
  setKeywords = (emailIds: string[], add: any[], remove: any[]) => this.call<void>('setKeywords', emailIds, add, remove);
  setThreadKeywords = (mailboxId: string, threadId: string, add: any[], remove: any[]) =>
    this.call<void>('setThreadKeywords', mailboxId, threadId, add, remove);
  moveThread = (mailboxId: string, threadId: string, destination: any, holdMs: number) =>
    this.call<any>('moveThread', mailboxId, threadId, destination, holdMs);
  moveEmails = (emailIds: string[], fromMailboxId: string, destination: any, holdMs: number) =>
    this.call<any>('moveEmails', emailIds, fromMailboxId, destination, holdMs);
  send = async (draft: Draft) => {
    const attachments = await Promise.all(
      draft.attachments.map(async (file) => ({ ...file, path: await this.uploaded(file.path, file.filename) })),
    );
    return this.call<void>('send', { ...draft, attachments });
  };
  sendLater = async (draft: Draft, sendAtMs: number) => {
    const attachments = await Promise.all(
      draft.attachments.map(async (file) => ({ ...file, path: await this.uploaded(file.path, file.filename) })),
    );
    return this.call<string>('sendLater', { ...draft, attachments }, sendAtMs);
  };
  cancelSend = (id: string) => this.call<boolean>('cancelSend', id);
  scheduledSends = () => this.call<unknown[]>('scheduledSends');
  blockedSenders = () => this.call<unknown[]>('blockedSenders');
  unblockSender = (accountId: string, email: string) => this.call<void>('unblockSender', accountId, email);
  syncNow = (accountId: string | undefined) => void this.call('syncNow', accountId).catch(() => undefined);
  openMailbox = (mailboxId: string) => this.call<void>('openMailbox', mailboxId);
  loadOlder = (mailboxId: string) => this.call<void>('loadOlder', mailboxId);
  createFolder = (accountId: string, name: string, parentMailboxId: string | undefined) =>
    this.call<unknown>('createFolder', accountId, name, parentMailboxId);
  onForeground = () => void this.call('onForeground').catch(() => undefined);
  /** The server keeps syncing: nothing to stop here. */
  onBackground = () => {};
}
