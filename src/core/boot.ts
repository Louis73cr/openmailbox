import { AppState } from 'react-native';

import { categoryOf } from '@/features/categories/categories';
import { useSettingsStore } from '@/stores/settingsStore';
import { useSyncStore } from '@/stores/syncStore';

import { CoreEventListener } from './events';
import { EMPTY_THREAD_FILTER, mailboxesQuery, threadsQuery } from './hooks';
import { isServerMode, mailCore } from './mailCore';
import { enterServerMode, startServerMode } from './deviceSync';
import { queryClient, queryKeys, UNIFIED_SCOPE } from './queryClient';
import { readSecret } from './secrets';

let booted: Promise<void> | null = null;

async function start(): Promise<void> {
  // Signed in to a server before server mode existed: its own copies (and passwords) go now.
  if (await startServerMode()) await enterServerMode();
  const core = mailCore();
  core.subscribe(new CoreEventListener());
  const accounts = await core.listAccounts();
  queryClient.setQueryData(queryKeys.accounts, accounts);

  if (accounts.length > 0) {
    const category = categoryOf(useSettingsStore.getState().inboxFilter);
    await Promise.all([
      queryClient.prefetchQuery(mailboxesQuery),
      queryClient.prefetchInfiniteQuery(threadsQuery(UNIFIED_SCOPE, EMPTY_THREAD_FILTER, category)),
    ]);
  }
  // Server mode: the server holds the mailbox passwords.
  await Promise.all(
    (isServerMode() ? [] : accounts).map(async (account) => {
      const secret = await readSecret(account.id);
      if (secret) core.unlockAccount(account.id, secret);
      else useSyncStore.getState().setAuthRequired(account.id, true);
    }),
  );
  if (AppState.currentState === 'active') core.onForeground();
}

/** After switching between this device's mail and the server's. */
export function reboot(): Promise<void> {
  booted = null;
  queryClient.clear();
  return boot();
}

export function boot(): Promise<void> {
  booted ??= start().catch((error) => {
    booted = null;
    throw error;
  });
  return booted;
}
