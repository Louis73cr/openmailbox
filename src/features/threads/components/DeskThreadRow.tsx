import { memo, useRef } from 'react';
import { Pressable, StyleSheet, View, type GestureResponderEvent } from 'react-native';
import { useTheme } from 'expo-router';
import { useTranslation } from 'react-i18next';
import { AppWindow } from 'lucide-react-native';
import type { ThreadSummary } from '@openmailbox/mail-core';

import { showMenu } from '@/navigation/ContextMenu';
import { displayName } from '@/utils/addresses';
import { contextMenuProps, DRAG_TYPE, openThreadWindow, selectedThreads, selectThread, setDragStack, useDesk, useDomEvents } from '@/navigation/desk';
import { threadMenu } from '@/navigation/Toolbar';

import { THREAD_ACTION_PRESENTATION, type ThreadActionId } from '../threadActions';

import { ThreadRow } from './ThreadRow';

interface DeskThreadRowProps {
  thread: ThreadSummary;
  accountAccent?: string;
  actionsFor: (thread: ThreadSummary) => ThreadActionId[];
  onOpen: (thread: ThreadSummary) => void;
  /** Hover buttons act on this row only. */
  onAction: (action: ThreadActionId, thread: ThreadSummary) => void;
}

type Hover = { pressed: boolean; hovered?: boolean };

/**
 * Desktop web list row (split layout): click selects and opens, Cmd/Ctrl-click and Shift-click extend the selection,
 * double click opens a window, right click opens the context menu, rows drag onto sidebar folders, hover shows actions.
 * Replaces the phone's swipes, long press preview and action sheet.
 */
function DeskThreadRowImpl({ thread, accountAccent, actionsFor, onOpen, onAction }: DeskThreadRowProps) {
  const { t } = useTranslation();
  const { colors } = useTheme();
  const ref = useRef<View>(null);
  const actions = actionsFor(thread);

  useDomEvents(
    ref,
    {
      dragstart: (event: DragEvent) => {
        const { selected } = useDesk.getState();
        const keys = selected.includes(thread.key) ? selected : [thread.key];
        event.dataTransfer?.setData(DRAG_TYPE, JSON.stringify(keys));
        // The grabbed thread on top, then the rest of the selection in list order.
        const dragged = [thread, ...(keys.length > 1 ? selectedThreads().filter((other) => other.key !== thread.key) : [])];
        const card = (summary: ThreadSummary) => ({
          title: displayName(summary.latest.from[0]) || t('threads.unknownSender'),
          subtitle: summary.latest.subject || t('reader.noSubject'),
        });
        setDragStack(event, dragged.slice(0, 4).map(card), keys.length, colors);
        if (event.dataTransfer) event.dataTransfer.effectAllowed = 'move';
      },
      dblclick: () => openThreadWindow(thread),
    },
    true,
  );

  const press = (_: ThreadSummary, event?: GestureResponderEvent) => {
    const mouse = event as unknown as MouseEvent | undefined;
    if (mouse?.shiftKey) selectThread(thread, 'range');
    else if (mouse?.metaKey || mouse?.ctrlKey) selectThread(thread, 'toggle');
    else {
      selectThread(thread);
      onOpen(thread);
    }
  };

  const hoverButton = (action: ThreadActionId) => {
    const { label, Icon } = THREAD_ACTION_PRESENTATION[action];
    return (
      <Pressable
        key={action}
        accessibilityRole="button"
        accessibilityLabel={t(label)}
        {...({ title: t(label) } as object)}
        onPress={() => onAction(action, thread)}
        style={({ hovered }: Hover) => [styles.hoverButton, hovered && { backgroundColor: colors.pressed }]}
      >
        <Icon size={15} color={colors.textSecondary} />
      </Pressable>
    );
  };
  const hoverActions = [
    actions.includes('archive') ? 'archive' : 'delete',
    thread.isFlagged ? 'unflag' : 'flag',
    thread.unreadCount > 0 ? 'markRead' : 'markUnread',
  ] as ThreadActionId[];

  return (
    <View
      ref={ref}
      style={styles.root}
      {...contextMenuProps(({ clientX: x, clientY: y }) => {
        const inSelection = useDesk.getState().selected.includes(thread.key);
        if (!inSelection) selectThread(thread);
        const threads = inSelection ? selectedThreads() : [thread];
        const items = threadMenu(threads.length > 0 ? threads : [thread], actionsFor, t, { x, y });
        if (threads.length <= 1) {
          items.unshift({ key: 'window', label: t('threads.openInNewWindow'), Icon: AppWindow, onPress: () => openThreadWindow(thread) });
          if (items[1]) items[1].separated = true;
        }
        showMenu(x, y, items);
      })}
    >
      <ThreadRow thread={thread} accountAccent={accountAccent} onOpen={press} hoverActions={hoverActions.map(hoverButton)} />
    </View>
  );
}

export const DeskThreadRow = memo(DeskThreadRowImpl);

const styles = StyleSheet.create({
  root: { userSelect: 'none' } as object,
  hoverButton: { width: 26, height: 24, alignItems: 'center', justifyContent: 'center', borderRadius: 5 },
});
