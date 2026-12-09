// Desktop web (split layout) state shared by the list, the toolbar, the sidebar and the keyboard.
import { useEffect, type RefObject } from 'react';
import type { View } from 'react-native';
import { create } from 'zustand';
import type { ThreadSummary } from '@openmailbox/mail-core';

import { webBase } from '@/utils/webBase';

import { getPaneThreads } from './pane';

interface DeskState {
  /** Keys (`mailboxId:threadId`) of the threads selected in the list. */
  selected: string[];
  anchor?: string;
  /** Toolbar search field. */
  query: string;
  /** The thread shown in the reader pane. */
  open?: ThreadSummary;
}

export const useDesk = create<DeskState>(() => ({ selected: [], query: '' }));

export const selectedThreads = () => {
  const { selected } = useDesk.getState();
  return getPaneThreads().filter((thread) => selected.includes(thread.key));
};

export function selectThread(thread: ThreadSummary, mode: 'single' | 'toggle' | 'range' = 'single') {
  const { selected, anchor } = useDesk.getState();
  if (mode === 'single') return useDesk.setState({ selected: [thread.key], anchor: thread.key });
  if (mode === 'toggle') {
    const next = selected.includes(thread.key) ? selected.filter((key) => key !== thread.key) : [...selected, thread.key];
    return useDesk.setState({ selected: next, anchor: thread.key });
  }
  const keys = getPaneThreads().map((candidate) => candidate.key);
  const to = keys.indexOf(thread.key);
  const from = anchor ? keys.indexOf(anchor) : -1;
  useDesk.setState({ selected: from < 0 ? [thread.key] : keys.slice(Math.min(from, to), Math.max(from, to) + 1) });
}

export const DRAG_TYPE = 'application/x-openmailbox-threads';

/** react-native-web refs are DOM nodes: listen to events it doesn't forward (drag and drop, double click). */
export function useDomEvents(ref: RefObject<View | null>, events: Record<string, (event: any) => void>, draggable = false) {
  useEffect(() => {
    const element = ref.current as unknown as HTMLElement | null;
    if (!element?.addEventListener) return;
    if (draggable) element.draggable = true;
    const entries = Object.entries(events);
    for (const [name, listener] of entries) element.addEventListener(name, listener);
    return () => {
      for (const [name, listener] of entries) element.removeEventListener(name, listener);
    };
  });
}

/** A message opened in its own window, like a double click in a desktop mail client. */
export function openThreadWindow({ threadId, mailboxId }: Pick<ThreadSummary, 'threadId' | 'mailboxId'>) {
  window.open(`${webBase()}/thread/${encodeURIComponent(threadId)}?mailboxId=${encodeURIComponent(mailboxId)}`, '_blank', 'popup,width=900,height=820');
}

/** Right click props for a View or Pressable (react-native-web forwards `onContextMenu`; RN types don't know it). */
export const contextMenuProps = (handler: (event: MouseEvent) => void): object => ({
  onContextMenu: (event: { nativeEvent: MouseEvent; preventDefault: () => void }) => {
    event.preventDefault();
    handler(event.nativeEvent);
  },
});
