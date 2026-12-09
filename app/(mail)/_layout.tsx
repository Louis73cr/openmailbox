import { useEffect, useRef, useState } from 'react';
import { Platform, StyleSheet, View } from 'react-native';
import { router, Slot, Stack, useGlobalSearchParams, usePathname, useTheme } from 'expo-router';
import { useTranslation } from 'react-i18next';
import { Mail } from 'lucide-react-native';

import { useMailboxes } from '@/core/hooks';
import { UNIFIED_SCOPE } from '@/core/queryClient';
import { ComposeWindow } from '@/navigation/ComposeWindow';
import { ContextMenuHost, isMenuOpen } from '@/navigation/ContextMenu';
import { selectThread, useDesk } from '@/navigation/desk';
import { getPaneThreads, PaneContext, SplitHiddenContext, useSplitLayout, type PaneThread } from '@/navigation/pane';
import { focusSearch, Toolbar, useDeskCommands, type DeskCommand } from '@/navigation/Toolbar';
import { webBase } from '@/utils/webBase';
import { EmptyState } from '@/ui/components';
import { openCompose, setSplitBack } from '@/utils/navigation';
import { Sidebar } from '@/navigation/Sidebar';

import { MailboxScreen } from './mailbox/[id]';
import { ThreadScreen } from './thread/[threadId]';

const threadHref = ({ threadId, mailboxId }: PaneThread) => ({ pathname: '/thread/[threadId]' as const, params: { threadId, mailboxId } });

/** Single keys (no modifier), as before. */
const COMMAND_KEYS: Record<string, DeskCommand> = {
  Delete: 'delete',
  Backspace: 'delete',
  e: 'archive',
  r: 'reply',
  a: 'replyAll',
  f: 'forward',
  s: 'toggleFlag',
  u: 'toggleRead',
  m: 'move',
};

/** Cmd (macOS) or Ctrl, following desktop mail conventions. */
function modifiedCommand(key: string, shift: boolean): DeskCommand | undefined {
  if (key === 'Backspace' || key === 'Delete') return 'delete';
  if (key === 'r') return shift ? 'replyAll' : 'reply';
  if (!shift) return undefined;
  return ({ f: 'forward', u: 'toggleRead', l: 'toggleFlag', j: 'junk' } as Record<string, DeskCommand>)[key];
}

function typing(target: EventTarget | null): boolean {
  const element = target as HTMLElement | null;
  return !!element && (element.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT', 'IFRAME'].includes(element.tagName));
}

const segment = (pathname: string, prefix: string) =>
  pathname.startsWith(prefix) ? decodeURIComponent(pathname.slice(prefix.length).split('/')[0]) : undefined;

const WIDTHS_KEY = 'openmailbox.paneWidths';
const clamp = (value: number, min: number, max: number) => Math.min(Math.max(value, min), max);

function usePaneWidths() {
  const [widths, setWidths] = useState<{ sidebar: number; list: number }>(() => {
    try {
      return { sidebar: 240, list: 420, ...JSON.parse(localStorage.getItem(WIDTHS_KEY) ?? '{}') };
    } catch {
      return { sidebar: 240, list: 420 };
    }
  });
  const resize = (pane: 'sidebar' | 'list', delta: number) =>
    setWidths((current) => ({ ...current, [pane]: clamp(current[pane] + delta, pane === 'sidebar' ? 170 : 300, pane === 'sidebar' ? 420 : 760) }));
  const save = () => setWidths((current) => (localStorage.setItem(WIDTHS_KEY, JSON.stringify(current)), current));
  return { widths, resize, save };
}

/** Drag handle between two panes. */
function Splitter({ onMove, onEnd }: { onMove: (delta: number) => void; onEnd: () => void }) {
  return (
    <View
      accessible={false}
      style={styles.splitter}
      onPointerDown={(event) => {
        let last = (event.nativeEvent as unknown as PointerEvent).clientX;
        document.body.style.userSelect = 'none';
        const move = (pointer: PointerEvent) => {
          onMove(pointer.clientX - last);
          last = pointer.clientX;
        };
        const up = () => {
          window.removeEventListener('pointermove', move);
          window.removeEventListener('pointerup', up);
          document.body.style.userSelect = '';
          onEnd();
        };
        window.addEventListener('pointermove', move);
        window.addEventListener('pointerup', up);
      }}
    />
  );
}

/** Desktop web: mailboxes | threads | open thread, driven by the same URLs as the phone stack. */
function MailSplit() {
  const { colors } = useTheme();
  const { t } = useTranslation();
  const pathname = usePathname();
  const { mailboxId } = useGlobalSearchParams<{ mailboxId?: string }>();
  const lastMailbox = useRef(UNIFIED_SCOPE);
  const routedMailbox = segment(pathname, '/mailbox/');
  if (routedMailbox) lastMailbox.current = routedMailbox;
  const threadId = segment(pathname, '/thread/');
  const mailbox = lastMailbox.current;
  const openThread = useRef(threadId);
  openThread.current = threadId;
  const openIndex = useRef(-1);
  if (threadId) {
    const index = getPaneThreads().findIndex((thread) => thread.threadId === threadId);
    if (index >= 0) openIndex.current = index;
  }
  const selectedCount = useDesk((state) => state.selected.length);
  const desk = useDeskCommands(mailbox);
  const deskRef = useRef(desk);
  deskRef.current = desk;
  const composeAccountId = useMailboxes().find((candidate) => candidate.id === mailbox)?.accountId;
  const { widths, resize, save } = usePaneWidths();

  // The selection follows the open thread (row click, arrows, next thread after a delete) and resets with the mailbox.
  useEffect(() => {
    useDesk.setState({ selected: [], anchor: undefined });
  }, [mailbox]);
  useEffect(() => {
    if (!threadId || !mailboxId) return;
    const key = `${mailboxId}:${threadId}`;
    if (!useDesk.getState().selected.includes(key)) useDesk.setState({ selected: [key], anchor: key });
  }, [threadId, mailboxId]);

  useEffect(() => {
    // Leaving a thread (delete, archive, move…) opens the next one, like a desktop mail client.
    setSplitBack(() => {
      if (!openThread.current) return false;
      const threads = getPaneThreads();
      const index = openIndex.current;
      const next = [threads[index], threads[index + 1], threads[index - 1]].find(
        (thread) => thread && thread.threadId !== openThread.current,
      );
      if (next) router.replace(threadHref(next));
      else router.replace(`/mailbox/${encodeURIComponent(lastMailbox.current)}`);
      return true;
    });
    return () => setSplitBack(null);
  }, []);

  useEffect(() => {
    let cursor: string | undefined;
    const onKey = (event: KeyboardEvent) => {
      if (typing(event.target) || isMenuOpen()) return;
      const path = window.location.pathname.slice(webBase().length) || '/';
      if (!(path === '/' || path.startsWith('/mailbox/') || path.startsWith('/thread/'))) return;
      const key = event.key.length === 1 ? event.key.toLowerCase() : event.key;
      const mod = event.metaKey || event.ctrlKey;
      const run = deskRef.current.run;
      if (mod) {
        const command = modifiedCommand(key, event.shiftKey);
        if (key === 'a' && event.ctrlKey && (event.metaKey || event.altKey)) run('archive');
        else if (key === 'a' && !event.shiftKey && !event.altKey) useDesk.setState({ selected: getPaneThreads().map((thread) => thread.key) });
        else if (key === 'n' && !event.shiftKey) openCompose();
        else if (key === 'f' && event.altKey) focusSearch();
        else if (command && !event.altKey) run(command);
        else return;
        event.preventDefault();
        return;
      }
      if (event.altKey) return;
      const threads = getPaneThreads();
      const index = openThread.current ? threads.findIndex((thread) => thread.threadId === openThread.current) : -1;
      const step = key === 'ArrowDown' || key === 'j' ? 1 : key === 'ArrowUp' || key === 'k' ? -1 : 0;
      if (step && event.shiftKey) {
        // Shift+arrows extend the selection from the open thread.
        const from = Math.max(cursor ? threads.findIndex((thread) => thread.key === cursor) : index, 0);
        const target = threads[clamp(from + step, 0, threads.length - 1)];
        if (!target) return;
        selectThread(target, 'range');
        cursor = target.key;
      } else if (step) {
        cursor = undefined;
        const target = threads[index < 0 ? 0 : clamp(index + step, 0, threads.length - 1)];
        if (target) selectThread(target);
        if (target && target.threadId !== openThread.current) router.replace(threadHref(target));
      } else if (key === 'Escape') {
        const { query, selected } = useDesk.getState();
        if (query) useDesk.setState({ query: '' });
        else if (selected.length > 1) useDesk.setState({ selected: selected.slice(-1) });
        else if (openThread.current) router.replace(`/mailbox/${encodeURIComponent(lastMailbox.current)}`);
        else return;
      } else if (key === 'c' || key === 'n') {
        openCompose();
      } else if (key === '/') {
        focusSearch();
      } else if (COMMAND_KEYS[key] && !event.shiftKey) {
        run(COMMAND_KEYS[key]);
      } else {
        return;
      }
      event.preventDefault();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  const border = { borderRightWidth: StyleSheet.hairlineWidth, borderColor: colors.border };
  return (
    <View style={styles.row}>
      <View style={[{ width: widths.sidebar }, border]}>
        <Sidebar current={mailbox} />
      </View>
      <Splitter onMove={(delta) => resize('sidebar', delta)} onEnd={save} />
      <View style={styles.main}>
        <Toolbar desk={desk} composeAccountId={composeAccountId} />
        <View style={styles.row}>
          <View style={[{ width: widths.list }, border]}>
            <PaneContext.Provider value={{ params: { id: mailbox }, selectedThreadId: threadId }}>
              <MailboxScreen key={mailbox} />
            </PaneContext.Provider>
          </View>
          <Splitter onMove={(delta) => resize('list', delta)} onEnd={save} />
          <View style={styles.reader}>
            {selectedCount > 1 ? (
              <EmptyState icon={<Mail size={40} color={colors.textSecondary} />} title={t('threads.selectedCount', { count: selectedCount })} />
            ) : threadId ? (
              <PaneContext.Provider value={{ params: { threadId, mailboxId } }}>
                <ThreadScreen key={threadId} />
              </PaneContext.Provider>
            ) : (
              <EmptyState icon={<Mail size={40} color={colors.textSecondary} />} title={t('threads.noSelection')} />
            )}
          </View>
        </View>
      </View>
      <ContextMenuHost />
    </View>
  );
}

export default function MailLayout() {
  const { colors } = useTheme();
  const split = useSplitLayout();
  // Web: one compose window over either layout, so resizing the browser keeps the message being written.
  const compose = Platform.OS === 'web' ? <ComposeWindow fullScreen={!split} /> : null;
  if (!split) {
    return (
      <>
        <Stack screenOptions={{ headerShown: false, contentStyle: { backgroundColor: colors.background } }} />
        {compose}
      </>
    );
  }
  return (
    <>
      <MailSplit />
      <SplitHiddenContext.Provider value>
        <Slot />
      </SplitHiddenContext.Provider>
      {compose}
    </>
  );
}

const styles = StyleSheet.create({
  row: { flex: 1, flexDirection: 'row' },
  main: { flex: 1 },
  reader: { flex: 1 },
  splitter: { width: 7, marginHorizontal: -3.5, zIndex: 1, cursor: 'col-resize' } as object,
});
