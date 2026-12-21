import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { RefreshControl, StyleSheet, View } from 'react-native';
import { SafeAreaView } from 'react-native-safe-area-context';
import { Stack, useRouter, useTheme } from 'expo-router';
import { useTranslation } from 'react-i18next';
import { FlashList } from '@shopify/flash-list';
import Animated, { FadeIn, FadeOut } from 'react-native-reanimated';
import { ChevronDown, Inbox, ListFilter } from 'lucide-react-native';
import { MailboxRole, type ThreadSummary } from '@openmailbox/mail-core';
import { routeScreen, runThreadCommand, setPaneThreads, useInPane, usePaneParams } from '@/navigation/pane';
import { useDesk } from '@/navigation/desk';
import { DeskThreadRow } from '@/features/threads/components/DeskThreadRow';
import type { ThreadActionId } from '@/features/threads/threadActions';

import { BottomBar } from '@/components/BottomBar';
import { EMPTY_THREAD_FILTER, useAccounts, useCategoriesWithNewMail, useMailboxes, useThreads } from '@/core/hooks';
import { mailCore } from '@/core/mailCore';
import { queryClient, UNIFIED_SCOPE } from '@/core/queryClient';
import { accountName } from '@/features/accounts/accountName';
import { CategoryBar, DeskCategoryBar } from '@/features/categories/CategoryBar';
import { CategoryPicker } from '@/features/categories/CategoryPicker';
import { categoryOf, filterOf } from '@/features/categories/categories';
import { MailboxPicker } from '@/features/mailboxes/components/MailboxPicker';
import { mailboxName } from '@/features/mailboxes/mailboxPresentation';
import { SearchResults } from '@/features/search/SearchResults';
import { useIsSyncing, useSyncLabel } from '@/features/sync/useSyncLabel';
import { SwipeableThreadRow } from '@/features/threads/components/SwipeableThreadRow';
import { ThreadActionSheet } from '@/features/threads/components/ThreadActionSheet';
import { SelectionToolbar, useSelectionActions, type MarkAction } from '@/features/threads/components/SelectionToolbar';
import { THREAD_ACTION_PRESENTATION } from '@/features/threads/threadActions';
import { FilterPill } from '@/features/threads/components/FilterPill';
import { coreFilter, filterSummary } from '@/features/threads/threadFilter';
import { useThreadActions } from '@/features/threads/useThreadActions';
import { everySelected, useThreadSelection } from '@/features/threads/useThreadSelection';
import { accountColor } from '@/theme';
import { Chip, EmptyState, IconButton, ScreenHeader, Spinner, Typography, ViewContainer } from '@/ui/components';
import { useSettingsStore } from '@/stores/settingsStore';
import { LIQUID_GLASS, NATIVE_CHROME, translucentHeader } from '@/ui/nativeChrome';
import { haptic } from '@/utils/haptics';
import { goBack, openCompose } from '@/utils/navigation';

const MINIMUM_REFRESH_MS = 700;
const MARK_ACTIONS: MarkAction[] = ['markRead', 'markUnread', 'flag', 'unflag'];

function usePullToRefresh(accountIds: string[]) {
  const syncing = useIsSyncing(accountIds);
  const [requestedAt, setRequestedAt] = useState<number | null>(null);
  const [now, setNow] = useState(0);

  useEffect(() => {
    if (requestedAt === null) return;
    const timer = setTimeout(() => setNow(Date.now()), MINIMUM_REFRESH_MS);
    return () => clearTimeout(timer);
  }, [requestedAt]);

  useEffect(() => {
    if (requestedAt !== null && !syncing && now - requestedAt >= MINIMUM_REFRESH_MS) setRequestedAt(null);
  }, [now, requestedAt, syncing]);

  const refresh = useCallback(() => {
    haptic();
    setRequestedAt(Date.now());
    for (const accountId of accountIds) mailCore().syncNow(accountId);
  }, [accountIds]);

  return { refreshing: requestedAt !== null, refresh };
}

export function MailboxScreen() {
  const { id } = usePaneParams<{ id: string }>();
  const inPane = useInPane();
  const scope = id ?? UNIFIED_SCOPE;
  const unified = scope === UNIFIED_SCOPE;
  const { t } = useTranslation();
  const router = useRouter();
  const { colors } = useTheme();
  const accounts = useAccounts();
  const mailboxes = useMailboxes();
  const [localQuery, setQuery] = useState('');
  // Desktop: the toolbar's search field.
  const deskQuery = useDesk((state) => state.query);
  const query = inPane ? deskQuery : localQuery;
  const [searchActive, setSearchActive] = useState(false);
  const searching = searchActive || query.trim().length > 1;
  const mailbox = mailboxes.find((candidate) => candidate.id === scope);
  const categorized = unified || mailbox?.role === MailboxRole.Inbox;
  const inboxFilter = useSettingsStore((state) => state.inboxFilter);
  const setInboxFilter = useSettingsStore((state) => state.setInboxFilter);
  const accountNames = useSettingsStore((state) => state.accountNames);
  const filterEnabled = useSettingsStore((state) => state.filterEnabled);
  const setFilterEnabled = useSettingsStore((state) => state.setFilterEnabled);
  const filterCriteria = useSettingsStore((state) => state.filterCriteria);
  const today = new Date().toDateString();
  const filter = useMemo(
    () => (filterEnabled ? coreFilter(filterCriteria, accounts.map((candidate) => candidate.id), unified, new Date()) : EMPTY_THREAD_FILTER),
    [filterEnabled, filterCriteria, accounts, unified, today],
  );
  const filterKey = JSON.stringify(filter);
  const kept = useRef({ filterKey, threadIds: [] as string[] });
  const summary = filterSummary(filterCriteria, t);
  const barLayout = `${filterEnabled}:${summary}`;
  const [laidOutBar, setLaidOutBar] = useState(barLayout);
  useEffect(() => {
    const frame = requestAnimationFrame(() => setLaidOutBar(barLayout));
    return () => cancelAnimationFrame(frame);
  }, [barLayout]);
  const barSettling = laidOutBar !== barLayout;
  if (kept.current.filterKey !== filterKey) kept.current = { filterKey, threadIds: [] };
  const keep = useCallback(() => kept.current.threadIds, []);
  useEffect(() => {
    const current = kept.current;
    return () => {
      if (current.threadIds.length > 0) queryClient.invalidateQueries({ queryKey: ['threads', scope] });
    };
  }, [filterKey, scope]);
  const markKept = useCallback(
    (threadIds: string[]) => {
      if (filterEnabled) kept.current.threadIds = [...new Set([...kept.current.threadIds, ...threadIds])];
    },
    [filterEnabled],
  );
  const threads = useThreads(scope, filter, categorized ? categoryOf(inboxFilter) : undefined, keep);
  const categoriesWithNewMail = useCategoriesWithNewMail(scope, categorized);
  const markCategorySeen = useSettingsStore((state) => state.markCategorySeen);
  const newestShown = threads.isPlaceholderData ? undefined : threads.data?.[0]?.lastReceivedAt;

  useEffect(() => {
    if (categorized && inboxFilter !== 'all' && newestShown !== undefined) markCategorySeen(inboxFilter, newestShown);
  }, [categorized, inboxFilter, newestShown, markCategorySeen]);

  const account = accounts.find((candidate) => candidate.id === mailbox?.accountId);
  const accountIds = useMemo(
    () => (unified ? accounts.map((candidate) => candidate.id) : account ? [account.id] : []),
    [unified, accounts, account],
  );
  const scopedMailboxes = useMemo(
    () => (unified ? mailboxes.filter((candidate) => candidate.role === MailboxRole.Inbox) : mailbox ? [mailbox] : []),
    [unified, mailboxes, mailbox],
  );
  const unreadCount = scopedMailboxes.reduce((total, candidate) => total + candidate.unreadCount, 0);
  const syncLabel = useSyncLabel(accountIds);
  const { refreshing, refresh } = usePullToRefresh(accountIds);

  const accentByAccount = useMemo(
    () => new Map(accounts.map((candidate) => [candidate.id, accountColor(candidate.color)])),
    [accounts],
  );
  const showAccountAccent = unified && accounts.length > 1;

  useEffect(() => {
    if (!unified) mailCore().openMailbox(scope).catch(() => undefined);
  }, [scope, unified]);

  const [sheetThread, setSheetThread] = useState<ThreadSummary | null>(null);
  const [moving, setMoving] = useState<ThreadSummary | null>(null);
  const [categorizing, setCategorizing] = useState<ThreadSummary | null>(null);
  const selection = useThreadSelection();
  const selectionActions = useSelectionActions([...selection.selected.values()], selection.end);
  const threadActions = useThreadActions(setMoving, setCategorizing);
  const { run, actionsFor } = threadActions;
  const { toggle, start: startSelection } = selection;
  const selectFrom = useCallback(
    (thread: ThreadSummary) => {
      haptic();
      markKept([thread.threadId]);
      startSelection(thread);
    },
    [markKept, startSelection],
  );
  const runThreadAction = useCallback(
    (action: ThreadActionId, thread: ThreadSummary) => {
      markKept([thread.threadId]);
      run(action, thread);
    },
    [markKept, run],
  );
  const toggleSelected = useCallback(
    (thread: ThreadSummary) => {
      markKept([thread.threadId]);
      toggle(thread);
    },
    [markKept, toggle],
  );

  const openThread = useCallback(
    (thread: ThreadSummary) => {
      markKept([thread.threadId]);
      router.push({ pathname: '/thread/[threadId]', params: { threadId: thread.threadId, mailboxId: thread.mailboxId } });
    },
    [markKept, router],
  );

  const openId = useDesk((state) => state.open?.key);
  const runRowAction = useCallback(
    (action: ThreadActionId, thread: ThreadSummary) => {
      // The open thread's pane runs its actions itself, then opens the next thread.
      if (thread.key === openId) runThreadCommand(action);
      else runThreadAction(action, thread);
    },
    [openId, runThreadAction],
  );

  const renderItem = useCallback(
    ({ item }: { item: ThreadSummary }) => inPane ? (
      <DeskThreadRow
        thread={item}
        accountAccent={showAccountAccent ? accentByAccount.get(item.accountId) : undefined}
        actionsFor={actionsFor}
        onOpen={openThread}
        onAction={runRowAction}
      />
    ) : (
      <SwipeableThreadRow
        thread={item}
        accountAccent={showAccountAccent ? accentByAccount.get(item.accountId) : undefined}
        canArchive={actionsFor(item).includes('archive')}
        menuActions={selection.active ? undefined : actionsFor(item)}
        onOpen={selection.active ? toggleSelected : openThread}
        onLongPress={selectFrom}
        onAction={runThreadAction}
        onMore={setSheetThread}
        selected={selection.active ? selection.selected.has(item.key) : undefined}
      />
    ),
    [inPane, runRowAction, showAccountAccent, accentByAccount, actionsFor, openThread, runThreadAction, selection.active, selection.selected, toggleSelected, selectFrom],
  );

  const Categories = inPane ? DeskCategoryBar : CategoryBar;
  const title = unified ? t('mailboxes.allInboxes') : mailbox ? mailboxName(mailbox, t) : '';
  const subtitle = selection.active
    ? t('threads.selectedCount', { count: selection.selected.size })
    : [unified || !account ? null : accountName(account, accountNames), unreadCount > 0 ? t('threads.unreadCount', { count: unreadCount }) : null, syncLabel]
    .filter(Boolean)
    .join(' · ');
  const data = threads.data ?? [];
  useEffect(() => {
    if (inPane) setPaneThreads(data);
  }, [inPane, data]);
  const allSelected = selection.active && everySelected(selection.selected, data);
  const toggleAll = () => {
    markKept(data.map((thread) => thread.threadId));
    selection.toggleAll(data);
  };
  const compose = () => openCompose(account ? { accountId: account.id } : {});
  const loadOlder = () => {
    for (const candidate of scopedMailboxes) mailCore().loadOlder(candidate.id).catch(() => undefined);
  };

  const searchResults = searching ? (
    <Animated.View entering={FadeIn} exiting={FadeOut.duration(150)} style={[StyleSheet.absoluteFill, { backgroundColor: colors.background }]}>
      <SearchResults query={query} currentMailboxIds={scopedMailboxes.map((candidate) => candidate.id)} />
    </Animated.View>
  ) : null;
  const list = (
    <FlashList
      contentInsetAdjustmentBehavior="automatic"
      maintainVisibleContentPosition={{ disabled: true }}
      data={data}
      keyExtractor={(thread) => thread.key}
      renderItem={renderItem}
      extraData={selection.selected}
      onEndReachedThreshold={0.5}
      onEndReached={() => {
        if (threads.hasNextPage && !threads.isFetchingNextPage) threads.fetchNextPage();
      }}
      refreshControl={<RefreshControl refreshing={refreshing} onRefresh={refresh} tintColor={colors.textSecondary} />}
      contentContainerStyle={inPane ? styles.paneContent : styles.listContent}
      ListHeaderComponent={
        <View style={styles.header}>
          {NATIVE_CHROME ? null : (
            <Typography variant={inPane ? 'h3' : 'h1'} numberOfLines={1}>
              {title}
            </Typography>
          )}
          {/* Wide web: no bottom bar, so the filter (unread by default) is a chip beside the subtitle. */}
          <View style={styles.subtitleRow}>
            {subtitle ? (
              <Typography variant="caption" color={colors.textSecondary} numberOfLines={1} style={[styles.subtitle, styles.subtitleText]}>
                {subtitle}
              </Typography>
            ) : null}
            {inPane ? (
              <View style={styles.paneFilter}>
                <Chip small rounded active={filterEnabled} icon={<ListFilter size={14} color={colors.text} />} onPress={() => setFilterEnabled(!filterEnabled)}>
                  {summary}
                </Chip>
                <IconButton
                  accessibilityLabel={t('threads.filters.filteredBy')}
                  size={28}
                  onPress={() => router.push({ pathname: '/filters', params: unified ? { unified: '1' } : {} })}
                >
                  <ChevronDown size={16} color={colors.textSecondary} />
                </IconButton>
              </View>
            ) : null}
          </View>
          {categorized ? (
            <View style={inPane ? styles.deskCategories : styles.categories}>
              <Categories
                value={inboxFilter}
                withNewMail={categoriesWithNewMail.map(filterOf)}
                onChange={(filter) => {
                  selection.clear();
                  setInboxFilter(filter);
                }}
              />
            </View>
          ) : null}
        </View>
      }
      ListEmptyComponent={
        threads.isLoading ? (
          <EmptyState loading title="" />
        ) : (
          <EmptyState
            icon={<Inbox />}
            title={filterEnabled ? t('threads.filters.emptyFiltered') : t('threads.empty')}
            description={filterEnabled ? undefined : t('threads.emptyHint')}
          />
        )
      }
      ListFooterComponent={
        threads.isFetchingNextPage ? (
          <Spinner style={styles.footer} />
        ) : !threads.hasNextPage && data.length > 0 && !filterEnabled ? (
          <View style={styles.footer}>
            <IconButton glass round size={40} label={t('threads.loadOlder')} onPress={loadOlder} />
          </View>
        ) : null
      }
    />
  );
  const overlays = (
    <>
      <ThreadActionSheet
        thread={sheetThread}
        actions={sheetThread ? threadActions.actionsFor(sheetThread) : []}
        onAction={runThreadAction}
        onClose={() => setSheetThread(null)}
      />
      <MailboxPicker
        accountId={moving?.accountId}
        excludeMailboxId={moving?.mailboxId}
        visible={moving !== null}
        onSelect={(target) => moving && threadActions.moveTo(moving, target)}
        onClose={() => setMoving(null)}
      />
      <CategoryPicker sender={categorizing?.latest.from[0]} current={categorizing?.category} onClose={() => setCategorizing(null)} />
    </>
  );

  const filterPill = (bare?: boolean, enabled = filterEnabled) => (
    <FilterPill
      bare={bare}
      enabled={enabled}
      summary={summary}
      onToggle={() => setFilterEnabled(!filterEnabled)}
      onOpen={() => router.push({ pathname: '/filters', params: unified ? { unified: '1' } : {} })}
    />
  );

  const toolbarFilterPills = [false, true].map((enabled) => (
    <Stack.Toolbar.View key={String(enabled)} hidden={enabled !== filterEnabled || (enabled && barSettling)}>
      {filterPill(true, enabled)}
    </Stack.Toolbar.View>
  ));

  if (NATIVE_CHROME) {
    return (
      <>
        {list}
        {searchResults}
        {overlays}
        {selectionActions.picker}
        <Stack.Screen
          options={{
            headerShown: true,
            title,
            headerLargeTitle: true,
            ...translucentHeader(colors.background),
            headerShadowVisible: false,
            headerLargeTitleShadowVisible: false,
            headerBackButtonDisplayMode: 'minimal',
            headerBackVisible: !selection.active,
          }}
        />
        <Stack.Toolbar placement="right">
          {LIQUID_GLASS || selection.active ? null : (
            <Stack.Toolbar.Button icon="square.and.pencil" accessibilityLabel={t('compose.newMessage')} onPress={compose} />
          )}
          <Stack.Toolbar.Button onPress={selection.active ? selection.end : () => selection.start()} disabled={!selection.active && data.length === 0}>
            {selection.active ? t('threads.selectDone') : t('threads.select')}
          </Stack.Toolbar.Button>
        </Stack.Toolbar>
        {selection.active ? (
          <>
            <Stack.Toolbar placement="left">
              <Stack.Toolbar.Button onPress={toggleAll}>
                {allSelected ? t('threads.deselectAll') : t('threads.selectAll')}
              </Stack.Toolbar.Button>
            </Stack.Toolbar>
            <Stack.Toolbar placement="bottom">
              <Stack.Toolbar.Menu title={t('threads.mark')} disabled={selectionActions.empty}>
                {MARK_ACTIONS.map((action) => (
                  <Stack.Toolbar.MenuAction key={action} icon={THREAD_ACTION_PRESENTATION[action].symbol} onPress={() => selectionActions.mark(action)}>
                    {t(THREAD_ACTION_PRESENTATION[action].label)}
                  </Stack.Toolbar.MenuAction>
                ))}
              </Stack.Toolbar.Menu>
              <Stack.Toolbar.Spacer />
              <Stack.Toolbar.Button disabled={!selectionActions.canMove} onPress={selectionActions.move}>
                {t('threads.move')}
              </Stack.Toolbar.Button>
              <Stack.Toolbar.Spacer />
              {selectionActions.canArchive ? (
                <Stack.Toolbar.Button onPress={selectionActions.archive}>{t('threads.archive')}</Stack.Toolbar.Button>
              ) : null}
              <Stack.Toolbar.Button tintColor={colors.danger} disabled={selectionActions.empty} onPress={selectionActions.remove}>
                {t('threads.delete')}
              </Stack.Toolbar.Button>
            </Stack.Toolbar>
          </>
        ) : (
          <>
            {LIQUID_GLASS && barSettling ? null : (
              <Stack.SearchBar
                placement={LIQUID_GLASS && filterEnabled ? 'integratedButton' : 'automatic'}
                placeholder={t('search.placeholder')}
                hideWhenScrolling={false}
                onChangeText={(event) => setQuery(event.nativeEvent.text)}
                onFocus={() => setSearchActive(true)}
                onCancelButtonPress={() => {
                  setQuery('');
                  setSearchActive(false);
                }}
              />
            )}
            {LIQUID_GLASS ? (
              <Stack.Toolbar placement="bottom">
                {toolbarFilterPills}
                <Stack.Toolbar.Spacer />
                {barSettling ? null : <Stack.Toolbar.SearchBarSlot />}
                <Stack.Toolbar.Spacer width={1} />
                <Stack.Toolbar.Button icon="square.and.pencil" accessibilityLabel={t('compose.newMessage')} onPress={compose} />
              </Stack.Toolbar>
            ) : (
              <Stack.Toolbar placement="bottom">
                {toolbarFilterPills}
                <Stack.Toolbar.Spacer />
              </Stack.Toolbar>
            )}
          </>
        )}
      </>
    );
  }

  return (
    <ViewContainer>
      <SafeAreaView edges={['top']} style={styles.flex}>
        {inPane ? null : (
        <ScreenHeader
          onBack={selection.active ? undefined : goBack}
          left={
            selection.active ? (
              <IconButton
                glass
                round
                size={inPane ? 32 : 40}
                label={allSelected ? t('threads.deselectAll') : t('threads.selectAll')}
                onPress={toggleAll}
              />
            ) : undefined
          }
          right={
            <IconButton
              glass
              round
              size={inPane ? 32 : 40}
              label={selection.active ? t('threads.selectDone') : t('threads.select')}
              onPress={selection.active ? selection.end : () => selection.start()}
              disabled={!selection.active && data.length === 0}
            />
          }
        />
        )}
        {list}
        {inPane ? searchResults : null}
      </SafeAreaView>
      {inPane ? null : selection.active ? (
        <SelectionToolbar threads={[...selection.selected.values()]} onDone={selection.end} />
      ) : (
        <BottomBar composeAccountId={account?.id} left={filterPill()} collapseSearch={filterEnabled} />
      )}
      {overlays}
    </ViewContainer>
  );
}

const styles = StyleSheet.create({
  flex: { flex: 1 },
  header: { paddingHorizontal: 20, paddingBottom: 12 },
  subtitle: { marginTop: 2, fontSize: 13 },
  categories: { marginTop: 14, marginHorizontal: -20 },
  deskCategories: { marginTop: 8, marginHorizontal: -20 },
  subtitleRow: { flexDirection: 'row', alignItems: 'center', gap: 8 },
  subtitleText: { flexShrink: 1 },
  paneFilter: { flexDirection: 'row', alignItems: 'center', marginTop: 4 },
  listContent: { paddingBottom: 120 },
  paneContent: { paddingTop: 12, paddingBottom: 24 },
  footer: { marginVertical: 20, alignSelf: 'center' },
});
export default routeScreen(MailboxScreen);
