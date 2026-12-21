import { useEffect, useMemo, useRef, useState } from 'react';
import { Alert, Platform, Pressable, ScrollView, StyleSheet, Text, View } from 'react-native';
import { router, useTheme } from 'expo-router';
import { useTranslation } from 'react-i18next';
import { AlarmClock, AppWindow, ChevronDown, ChevronRight, FolderPlus, Inbox, LogOut, Plus, RefreshCw, Settings, TriangleAlert, type LucideIcon } from 'lucide-react-native';
import { Destination, MailboxRole, type Account, type Mailbox } from '@openmailbox/mail-core';

import { useAccounts, useMailboxes } from '@/core/hooks';
import { canCreateFolder, createFolder } from '@/core/folders';
import { cancelSend, canSendLater, scheduledSends } from '@/core/outbox';
import { queryClient } from '@/core/queryClient';
import { useQuery } from '@tanstack/react-query';
import { Button, Sheet } from '@/ui/components';
import { formatFullDate } from '@/utils/dates';
import { mailCore } from '@/core/mailCore';
import { UNIFIED_SCOPE } from '@/core/queryClient';
import { accountName } from '@/features/accounts/accountName';
import { mailboxBadge, mailboxIcon, mailboxName, visibleFolders } from '@/features/mailboxes/mailboxPresentation';
import { webBase } from '@/utils/webBase';
import { useSyncLabel } from '@/features/sync/useSyncLabel';
import { useSettingsStore } from '@/stores/settingsStore';
import { useSyncStore } from '@/stores/syncStore';
import { moveWithUndo } from '@/features/threads/moves';
import { accountColor } from '@/theme';
import { goBack } from '@/utils/navigation';

import { showMenu, type MenuItem } from './ContextMenu';
import { contextMenuProps, DRAG_TYPE, useDesk, useDomEvents } from './desk';
import { getPaneThreads } from './pane';

/** react-native-web adds `hovered` to the Pressable state. */
type Hover = { pressed: boolean; hovered?: boolean };

/** Web build behind a sign-in (password, passkey or OIDC): ends the session, back to the sign-in page. */
function SignOut() {
  const { t } = useTranslation();
  const { colors } = useTheme();
  const [shown, setShown] = useState(false);
  useEffect(() => {
    if (Platform.OS !== 'web') return;
    fetch(`${webBase()}/api/auth-config`)
      .then((response) => response.json())
      .then((config) => setShown(Boolean(config.password || config.passkey || config.webLogin)))
      .catch(() => {});
  }, []);
  if (!shown) return null;
  return (
    <Pressable
      accessibilityRole="button"
      accessibilityLabel={t('settings.signOut')}
      onPress={async () => {
        await fetch(`${webBase()}/api/logout`, { method: 'POST' }).catch(() => {});
        window.location.assign(`${webBase()}/login`);
      }}
      style={({ hovered }: Hover) => [styles.settings, hovered && { backgroundColor: colors.pressed }]}
    >
      <LogOut size={18} color={colors.textSecondary} />
    </Pressable>
  );
}

interface RowProps {
  icon: LucideIcon;
  title: string;
  badge?: number;
  depth?: number;
  selected?: boolean;
  disabled?: boolean;
  iconColor?: string;
  expanded?: boolean;
  onToggle?: () => void;
  onPress?: () => void;
  /** Right click. */
  menu?: () => MenuItem[];
  /** Threads dragged from the list land here (their keys). */
  onDrop?: (keys: string[]) => void;
}

function Row({ icon: Icon, title, badge, depth = 0, selected, disabled, iconColor, expanded, onToggle, onPress, menu, onDrop }: RowProps) {
  const { colors } = useTheme();
  const Chevron = expanded ? ChevronDown : ChevronRight;
  const ref = useRef<View>(null);
  const [dropping, setDropping] = useState(false);
  const accepts = (event: DragEvent) => !!onDrop && !!event.dataTransfer?.types.includes(DRAG_TYPE);
  useDomEvents(ref, {
    dragover: (event: DragEvent) => {
      if (!accepts(event)) return;
      event.preventDefault();
      setDropping(true);
    },
    dragleave: () => setDropping(false),
    drop: (event: DragEvent) => {
      setDropping(false);
      if (!accepts(event)) return;
      event.preventDefault();
      onDrop?.(JSON.parse(event.dataTransfer?.getData(DRAG_TYPE) || '[]'));
    },
  });
  return (
    <Pressable
      ref={ref}
      {...(menu ? contextMenuProps(({ clientX, clientY }) => showMenu(clientX, clientY, menu())) : {})}
      accessibilityRole="button"
      accessibilityState={{ selected, disabled }}
      disabled={disabled}
      onPress={onPress}
      style={({ hovered, pressed }: Hover) => [
        styles.row,
        { paddingLeft: 8 + Math.min(depth, 4) * 14 },
        dropping
          ? { backgroundColor: `${colors.primary}40` }
          : selected ? { backgroundColor: `${colors.primary}26` } : hovered || pressed ? { backgroundColor: colors.pressed } : null,
      ]}
    >
      <View style={styles.toggle}>
        {onToggle ? (
          <Pressable accessibilityRole="button" accessibilityState={{ expanded }} hitSlop={6} onPress={onToggle}>
            <Chevron size={13} color={colors.textSecondary} />
          </Pressable>
        ) : null}
      </View>
      <Icon size={16} color={disabled ? colors.textTertiary : (iconColor ?? colors.primary)} />
      <Text numberOfLines={1} style={[styles.title, { color: disabled ? colors.textTertiary : colors.text }, selected && styles.bold]}>
        {title}
      </Text>
      {badge ? <Text style={[styles.badge, { color: colors.textSecondary }, selected && styles.bold]}>{badge}</Text> : null}
    </Pressable>
  );
}

function AccountSection({ account, name, mailboxes, current }: { account: Account; name: string; mailboxes: Mailbox[]; current: string }) {
  const { t } = useTranslation();
  const { colors } = useTheme();
  const collapsedIds = useSettingsStore((state) => state.collapsedIds);
  const toggleCollapsed = useSettingsStore((state) => state.toggleCollapsed);
  const folders = useMemo(() => visibleFolders(mailboxes, collapsedIds), [mailboxes, collapsedIds]);
  const authRequired = useSyncStore((state) => state.authRequired[account.id] === true);
  const collapsed = collapsedIds.includes(account.id);
  const Chevron = collapsed ? ChevronRight : ChevronDown;
  const checkMail: MenuItem = { key: 'sync', label: t('accounts.syncNow'), Icon: RefreshCw, onPress: () => mailCore().syncNow(account.id) };
  const newFolder = (parent?: Mailbox): MenuItem[] =>
    canCreateFolder()
      ? [
          {
            key: 'new-folder',
            label: t(parent ? 'mailboxes.newSubfolder' : 'mailboxes.newFolder'),
            Icon: FolderPlus,
            onPress: () => {
              const name = window.prompt(t('mailboxes.folderName'))?.trim();
              if (!name) return;
              createFolder(account.id, name, parent?.id)
                .then(() => mailCore().syncNow(account.id))
                .catch((error: Error) => window.alert(`${t('mailboxes.createFolderFailed')}\n${error.message}`));
            },
          },
        ]
      : [];

  const folderMenu = (mailbox: Mailbox): MenuItem[] => [
    {
      key: 'window',
      label: t('threads.openInNewWindow'),
      Icon: AppWindow,
      disabled: !mailbox.selectable,
      onPress: () => window.open(`${webBase()}/mailbox/${encodeURIComponent(mailbox.id)}`, '_blank'),
    },
    ...newFolder(mailbox),
    { ...checkMail, separated: true },
  ];

  // Dragged list rows move to the folder (same account only, like the phone's move picker).
  const dropOn = (mailbox: Mailbox) => (keys: string[]) => {
    // A special folder takes a mixed selection (All Inboxes): each thread goes to its own account's one.
    const byRole = ROLE_DESTINATIONS.get(mailbox.role as MailboxRole);
    const threads = getPaneThreads().filter(
      (thread) =>
        keys.includes(thread.key) &&
        (byRole ? true : thread.accountId === mailbox.accountId) &&
        thread.mailboxId !== mailbox.id,
    );
    if (threads.length === 0) return;
    const open = useDesk.getState().open?.key;
    const destination = byRole ? byRole() : new Destination.Mailbox({ mailboxId: mailbox.id });
    moveWithUndo(threads, destination, t('undo.moved', { mailbox: mailboxName(mailbox, t) })).catch(
      () => undefined,
    );
    useDesk.setState({ selected: [] });
    if (threads.some((thread) => thread.key === open)) goBack();
  };

  return (
    <View style={styles.section}>
      <Pressable
        accessibilityRole="button"
        onPress={() => toggleCollapsed(account.id)}
        {...contextMenuProps(({ clientX, clientY }) => showMenu(clientX, clientY, [checkMail, ...newFolder()]))}
        style={styles.sectionHeader}
      >
        <View style={[styles.dot, { backgroundColor: accountColor(account.color) }]} />
        <Text numberOfLines={1} style={[styles.sectionTitle, { color: colors.textSecondary }]}>
          {name}
        </Text>
        <Chevron size={13} color={colors.textSecondary} />
      </Pressable>
      {authRequired ? (
        <Row
          icon={TriangleAlert}
          iconColor={colors.warning}
          title={t('accounts.reconnectRequired')}
          onPress={() => router.push(`/settings/account/${account.id}`)}
        />
      ) : null}
      {collapsed
        ? null
        : folders.map(({ mailbox, parent }) => (
            <Row
              key={mailbox.id}
              icon={mailboxIcon(mailbox)}
              title={mailboxName(mailbox, t)}
              badge={mailbox.selectable ? mailboxBadge(mailbox) : undefined}
              depth={mailbox.depth}
              disabled={!mailbox.selectable}
              selected={mailbox.id === current}
              expanded={parent ? !collapsedIds.includes(mailbox.id) : undefined}
              onToggle={parent ? () => toggleCollapsed(mailbox.id) : undefined}
              onPress={() => router.push(`/mailbox/${mailbox.id}`)}
              menu={() => folderMenu(mailbox)}
              onDrop={mailbox.selectable ? dropOn(mailbox) : undefined}
            />
          ))}
    </View>
  );
}

const ROLE_DESTINATIONS = new Map<MailboxRole, () => Destination>([
  [MailboxRole.Inbox, () => new Destination.Inbox()],
  [MailboxRole.Archive, () => new Destination.Archive()],
  [MailboxRole.Junk, () => new Destination.Junk()],
  [MailboxRole.Trash, () => new Destination.Trash()],
]);

/** Messages waiting for their time: the row opens their list, each can be called back. */
function ScheduledRow() {
  const { t } = useTranslation();
  const { colors } = useTheme();
  const [open, setOpen] = useState(false);
  const sends = useQuery({ queryKey: ['scheduledSends'], queryFn: scheduledSends, enabled: canSendLater(), refetchInterval: 60_000 }).data ?? [];
  if (sends.length === 0) return null;
  const cancel = async (id: string) => {
    const cancelled = await cancelSend(id).catch(() => false);
    if (!cancelled) Alert.alert(t('compose.tooLate'));
    queryClient.invalidateQueries({ queryKey: ['scheduledSends'] });
  };
  return (
    <>
      <Row icon={AlarmClock} title={t('compose.scheduledSends')} badge={sends.length} onPress={() => setOpen(true)} />
      <Sheet visible={open && sends.length > 0} onClose={() => setOpen(false)} title={t('compose.scheduledSends')}>
        {sends.map((send) => (
          <View key={send.id} style={styles.scheduled}>
            <View style={{ flex: 1 }}>
              <Text numberOfLines={1} style={[styles.title, { color: colors.text }]}>{send.subject || t('reader.noSubject')}</Text>
              <Text numberOfLines={1} style={{ color: colors.textSecondary }}>
                {formatFullDate(send.sendAt)} · {send.recipients.join(', ')}
              </Text>
            </View>
            <Button title={t('compose.cancelSend')} variant="link" onPress={() => void cancel(send.id)} />
          </View>
        ))}
      </Sheet>
    </>
  );
}

/** Compact desktop sidebar of the split layout; the phone keeps the full mailboxes screen. */
export function Sidebar({ current }: { current: string }) {
  const { t } = useTranslation();
  const { colors } = useTheme();
  const accounts = useAccounts();
  const mailboxes = useMailboxes();
  const accountNames = useSettingsStore((state) => state.accountNames);
  const syncLabel = useSyncLabel(accounts.map((account) => account.id));
  const unifiedUnread = mailboxes
    .filter((mailbox) => mailbox.role === MailboxRole.Inbox)
    .reduce((total, inbox) => total + inbox.unreadCount, 0);

  return (
    <View style={[styles.root, { backgroundColor: colors.groupedBackground }]}>
      <View style={styles.top}>
        <Pressable
          accessibilityRole="button"
          accessibilityLabel={t('settings.title')}
          onPress={() => router.push('/settings')}
          style={({ hovered }: Hover) => [styles.settings, hovered && { backgroundColor: colors.pressed }]}
        >
          <Settings size={18} color={colors.textSecondary} />
        </Pressable>
        <SignOut />
      </View>
      <ScrollView contentContainerStyle={styles.content}>
        {/* No account yet: settings, security and devices stay reachable; adding one is a click away. */}
        {accounts.length === 0 ? <Row icon={Plus} title={t('accounts.add')} onPress={() => router.push('/onboarding')} /> : null}
        <Row
          icon={Inbox}
          title={t('mailboxes.allInboxes')}
          badge={unifiedUnread}
          selected={current === UNIFIED_SCOPE}
          onPress={() => router.push(`/mailbox/${UNIFIED_SCOPE}`)}
        />
        <ScheduledRow />
        {accounts.map((account) => (
          <AccountSection
            key={account.id}
            account={account}
            name={accountName(account, accountNames)}
            mailboxes={mailboxes.filter((mailbox) => mailbox.accountId === account.id)}
            current={current}
          />
        ))}
      </ScrollView>
      {syncLabel ? <Text style={[styles.sync, { color: colors.textTertiary }]}>{syncLabel}</Text> : null}
    </View>
  );
}

const styles = StyleSheet.create({
  root: { flex: 1 },
  top: { flexDirection: 'row', alignItems: 'center', justifyContent: 'flex-end', gap: 2, padding: 8 },
  settings: { width: 34, height: 34, borderRadius: 8, alignItems: 'center', justifyContent: 'center' },
  content: { paddingHorizontal: 8, paddingBottom: 16 },
  scheduled: { flexDirection: 'row', alignItems: 'center', gap: 12, paddingHorizontal: 16, paddingVertical: 10 },
  row: { flexDirection: 'row', alignItems: 'center', gap: 8, height: 30, paddingRight: 10, borderRadius: 6 },
  toggle: { width: 13, marginRight: -4 },
  title: { flex: 1, fontSize: 13.5 },
  bold: { fontWeight: '600' },
  badge: { fontSize: 12, fontVariant: ['tabular-nums'] },
  section: { marginTop: 14 },
  sectionHeader: { flexDirection: 'row', alignItems: 'center', gap: 6, paddingHorizontal: 10, paddingBottom: 4 },
  dot: { width: 7, height: 7, borderRadius: 4 },
  sectionTitle: { flex: 1, fontSize: 11.5, fontWeight: '600', textTransform: 'uppercase', letterSpacing: 0.4 },
  sync: { fontSize: 11, paddingHorizontal: 16, paddingVertical: 8 },
});
