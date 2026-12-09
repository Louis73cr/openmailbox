import { useEffect, useMemo, useRef, type ReactNode } from 'react';
import { Pressable, StyleSheet, TextInput, View } from 'react-native';
import { router, useTheme } from 'expo-router';
import { useTranslation } from 'react-i18next';
import {
  Archive, ChevronDown, Flag, FolderInput, Forward, Mail, MailOpen, Reply, ReplyAll, Search, ShieldAlert, SquarePen, Trash2,
  type LucideIcon,
} from 'lucide-react-native';
import type { Mailbox, ThreadSummary } from '@openmailbox/mail-core';

import { useMailboxes } from '@/core/hooks';
import { mailboxIcon, mailboxName } from '@/features/mailboxes/mailboxPresentation';
import { useSelectionActions } from '@/features/threads/components/SelectionToolbar';
import { THREAD_ACTION_PRESENTATION, type ThreadActionId } from '@/features/threads/threadActions';
import { useThreadActions } from '@/features/threads/useThreadActions';
import { goBack, openCompose } from '@/utils/navigation';

import { showMenu, type MenuItem } from './ContextMenu';
import { selectedThreads, useDesk } from './desk';
import { getPaneThreads, runThreadCommand } from './pane';

/** `toggleFlag` / `toggleRead` follow the targets' state, like the toolbar buttons of a desktop client. */
export type DeskCommand = ThreadActionId | 'toggleFlag' | 'toggleRead';

type Point = { x: number; y: number };
let deskRun: ((command: DeskCommand, at?: Point) => void) | null = null;
/** Runs a command on the selection (several threads) or the single selected / open thread. */
export const runDeskCommand = (command: DeskCommand, at?: Point) => deskRun?.(command, at);

let searchField: TextInput | null = null;
export const focusSearch = () => searchField?.focus();

let moveButton: View | null = null;
const below = (view: View | null): Point => {
  const rect = (view as unknown as HTMLElement | null)?.getBoundingClientRect?.();
  return rect ? { x: rect.left, y: rect.bottom + 4 } : { x: 200, y: 60 };
};

const MENU_ORDER: ThreadActionId[] = [
  'reply', 'replyAll', 'forward', 'print', 'markRead', 'markUnread', 'flag', 'unflag', 'move', 'archive', 'moveToInbox', 'junk', 'notJunk', 'delete',
];
const ALWAYS_FOR_MANY: ThreadActionId[] = ['markRead', 'markUnread', 'flag', 'unflag', 'delete'];
const FOR_MANY: ThreadActionId[] = [...ALWAYS_FOR_MANY, 'move', 'archive', 'junk'];
const SEPARATED: ThreadActionId[] = ['markRead', 'move'];

/** Context menu of list rows: the toolbar commands available for these threads (the clicked row or the selection). */
export function threadMenu(
  threads: ThreadSummary[],
  actionsFor: (thread: ThreadSummary) => ThreadActionId[],
  t: (key: string) => string,
  at: Point,
): MenuItem[] {
  const many = threads.length > 1;
  const oneAccount = new Set(threads.map((thread) => thread.accountId)).size === 1;
  const ids = MENU_ORDER.filter((action) =>
    many
      ? ALWAYS_FOR_MANY.includes(action) ||
        (FOR_MANY.includes(action) && (action !== 'move' || oneAccount) && threads.every((thread) => actionsFor(thread).includes(action)))
      : actionsFor(threads[0]).includes(action),
  );
  return ids.map((action) => {
    const { label, Icon, destructive } = THREAD_ACTION_PRESENTATION[action];
    return {
      key: action,
      label: t(label),
      Icon,
      destructive,
      separated: SEPARATED.includes(action),
      onPress: () => runDeskCommand(action, action === 'move' ? at : undefined),
    };
  });
}

export function useDeskCommands(mailboxId: string) {
  const { t } = useTranslation();
  const mailboxes = useMailboxes();
  const selected = useDesk((state) => state.selected);
  const open = useDesk((state) => state.open);
  const multi = useMemo(() => (selected.length > 1 ? selectedThreads() : []), [selected]);
  const bulk = useSelectionActions(multi, () => useDesk.setState({ selected: [] }));
  const threadActions = useThreadActions();
  const single = selected.length === 1 ? getPaneThreads().find((thread) => thread.key === selected[0]) : undefined;
  const target: ThreadSummary | undefined = multi.length > 0 ? undefined : (single ?? open);
  const targetOpen = !!target && target.key === open?.key;
  const targets = multi.length > 0 ? multi : target ? [target] : [];
  const actions = target ? threadActions.actionsFor(target) : [];

  const closeReaderIfAmong = (threads: ThreadSummary[]) => {
    if (open && threads.some((thread) => thread.key === open.key)) router.replace(`/mailbox/${encodeURIComponent(mailboxId)}`);
  };

  const moveTo = (mailbox: Mailbox) => {
    if (multi.length > 0) {
      bulk.moveTo(mailbox);
      closeReaderIfAmong(multi);
    } else if (target) {
      threadActions.moveTo(target, mailbox);
      if (targetOpen) goBack();
    }
  };

  const can = (action: ThreadActionId): boolean => {
    if (multi.length === 0) return actions.includes(action);
    const allowed: Partial<Record<ThreadActionId, boolean>> = {
      delete: true, archive: bulk.canArchive, junk: bulk.canJunk, move: bulk.canMove, flag: true, unflag: true, markRead: true, markUnread: true,
    };
    return allowed[action] ?? false;
  };

  const showMoveMenu = (at: Point) => {
    if (!can('move')) return;
    const accountId = targets[0].accountId;
    showMenu(
      at.x,
      at.y,
      mailboxes
        .filter((mailbox) => mailbox.accountId === accountId)
        .map((mailbox) => ({
          key: mailbox.id,
          label: mailboxName(mailbox, t),
          Icon: mailboxIcon(mailbox),
          depth: Math.min(mailbox.depth, 4),
          disabled: !mailbox.selectable || targets.every((thread) => thread.mailboxId === mailbox.id),
          onPress: () => moveTo(mailbox),
        })),
    );
  };

  const run = (command: DeskCommand, at?: Point) => {
    if (command === 'move') return showMoveMenu(at ?? below(moveButton));
    if (multi.length > 0) {
      const action: ThreadActionId =
        command === 'toggleFlag'
          ? multi.some((thread) => !thread.isFlagged) ? 'flag' : 'unflag'
          : command === 'toggleRead'
            ? multi.some((thread) => thread.unreadCount > 0) ? 'markRead' : 'markUnread'
            : command;
      if (!can(action)) return;
      if (action === 'flag' || action === 'unflag' || action === 'markRead' || action === 'markUnread') return bulk.mark(action);
      if (action === 'delete') bulk.remove();
      else if (action === 'archive') bulk.archive();
      else if (action === 'junk') bulk.junk();
      closeReaderIfAmong(multi);
      return;
    }
    if (!target) return;
    const action: ThreadActionId =
      command === 'toggleFlag'
        ? target.isFlagged ? 'unflag' : 'flag'
        : command === 'toggleRead'
          ? target.unreadCount > 0 ? 'markRead' : 'markUnread'
          : command;
    if (!actions.includes(action)) return;
    // The open thread pane runs its own actions: it confirms, then opens the next thread.
    if (targetOpen) runThreadCommand(action);
    else threadActions.run(action, target);
  };

  useEffect(() => {
    deskRun = run;
  });
  useEffect(() => () => {
    deskRun = null;
  }, []);

  return { run, can, targets };
}

type Hover = { pressed: boolean; hovered?: boolean };

function ToolButton({ label, Icon, onPress, disabled, active, children, buttonRef }: {
  label: string;
  Icon: LucideIcon;
  onPress: () => void;
  disabled?: boolean;
  active?: boolean;
  children?: ReactNode;
  buttonRef?: (view: View | null) => void;
}) {
  const { colors } = useTheme();
  const tint = disabled ? colors.textTertiary : colors.textSecondary;
  return (
    <Pressable
      ref={buttonRef}
      accessibilityRole="button"
      accessibilityLabel={label}
      disabled={disabled}
      onPress={onPress}
      {...({ title: label } as object)}
      style={({ hovered, pressed }: Hover) => [styles.button, !disabled && (hovered || pressed) && { backgroundColor: colors.pressed }]}
    >
      <Icon size={17} color={active ? colors.warning : tint} fill={active ? colors.warning : 'transparent'} />
      {children}
    </Pressable>
  );
}

/** Unified desktop toolbar above the message list and the reader. */
export function Toolbar({ desk, composeAccountId }: { desk: ReturnType<typeof useDeskCommands>; composeAccountId?: string }) {
  const { t } = useTranslation();
  const { colors } = useTheme();
  const query = useDesk((state) => state.query);
  const { run, can, targets } = desk;
  const none = targets.length === 0;
  const one = targets.length === 1;
  const flagged = !none && targets.every((thread) => thread.isFlagged);
  const unread = targets.some((thread) => thread.unreadCount > 0);
  const input = useRef<TextInput>(null);
  useEffect(() => {
    searchField = input.current;
  });
  const button = (action: DeskCommand, Icon: LucideIcon, label: string, disabled: boolean, active?: boolean) => (
    <ToolButton key={action} label={label} Icon={Icon} onPress={() => run(action)} disabled={disabled} active={active} />
  );
  const separator = <View style={[styles.separator, { backgroundColor: colors.border }]} />;

  return (
    <View style={[styles.bar, { borderBottomColor: colors.border }]}>
      <ToolButton
        label={t('compose.newMessage')}
        Icon={SquarePen}
        onPress={() => openCompose(composeAccountId ? { accountId: composeAccountId } : {})}
      />
      {separator}
      {button('reply', Reply, t('compose.reply'), !one || !can('reply'))}
      {button('replyAll', ReplyAll, t('compose.replyAll'), !one || !can('replyAll'))}
      {button('forward', Forward, t('compose.forward'), !one || !can('forward'))}
      {separator}
      {button('archive', Archive, t('threads.archive'), none || !can('archive'))}
      {button('delete', Trash2, t('threads.delete'), none || !can('delete'))}
      {button('junk', ShieldAlert, t('threads.junk'), none || !can('junk'))}
      <ToolButton
        label={t('threads.move')}
        Icon={FolderInput}
        onPress={() => run('move', below(moveButton))}
        disabled={none || !can('move')}
        buttonRef={(view) => {
          moveButton = view;
        }}
      >
        <ChevronDown size={12} color={colors.textSecondary} />
      </ToolButton>
      {separator}
      {button('toggleFlag', Flag, flagged ? t('threads.unflag') : t('threads.flag'), none, flagged)}
      {button('toggleRead', unread ? MailOpen : Mail, unread ? t('threads.markRead') : t('threads.markUnread'), none)}
      <View style={styles.spacer} />
      <View style={[styles.search, { backgroundColor: colors.surface, borderColor: colors.border }]}>
        <Search size={14} color={colors.textSecondary} />
        <TextInput
          ref={input}
          value={query}
          onChangeText={(text) => useDesk.setState({ query: text })}
          onKeyPress={(event) => {
            if (event.nativeEvent.key !== 'Escape') return;
            useDesk.setState({ query: '' });
            input.current?.blur();
          }}
          placeholder={t('search.placeholder')}
          placeholderTextColor={colors.textTertiary}
          accessibilityLabel={t('search.placeholder')}
          autoCorrect={false}
          style={[styles.input, { color: colors.text }]}
        />
      </View>
    </View>
  );
}

const styles = StyleSheet.create({
  bar: { flexDirection: 'row', alignItems: 'center', gap: 2, height: 46, paddingHorizontal: 10, borderBottomWidth: StyleSheet.hairlineWidth },
  button: { flexDirection: 'row', alignItems: 'center', gap: 2, height: 30, minWidth: 32, paddingHorizontal: 7, borderRadius: 6, justifyContent: 'center' },
  separator: { width: StyleSheet.hairlineWidth, height: 18, marginHorizontal: 6 },
  spacer: { flex: 1 },
  search: { flexDirection: 'row', alignItems: 'center', gap: 6, width: 220, height: 28, paddingHorizontal: 8, borderRadius: 7, borderWidth: StyleSheet.hairlineWidth },
  input: { flex: 1, fontSize: 13, height: 26, outlineStyle: 'none' } as object,
});
