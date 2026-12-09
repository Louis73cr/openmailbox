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

const TILTS = [0, -4, 3, -2];

/**
 * What follows the pointer when mail is dragged: the first four cards stacked at slight angles,
 * with the count on top. The browser takes a picture of it at drag start, so it can go at once.
 */
export function setDragStack(event: DragEvent, cards: { title: string; subtitle: string }[], total: number, colors: { background: string; text: string; textSecondary: string; border: string; primary: string }) {
  if (!event.dataTransfer) return;
  const stack = document.createElement('div');
  stack.style.cssText = 'position:fixed;top:-1000px;left:-1000px;width:300px;height:96px;font:13px system-ui,-apple-system,sans-serif;pointer-events:none';
  cards.slice(0, 4).reverse().forEach((card, reversed, shown) => {
    const index = shown.length - 1 - reversed;
    const element = document.createElement('div');
    element.style.cssText = `position:absolute;left:14px;top:18px;width:260px;padding:8px 12px;border-radius:10px;box-sizing:border-box;background:${colors.background};border:1px solid ${colors.border};box-shadow:0 4px 14px rgba(0,0,0,.18);transform:rotate(${TILTS[index]}deg) translate(${index * 3}px,${index * 3}px)`;
    for (const [text, color, weight] of [[card.title, colors.text, 600], [card.subtitle, colors.textSecondary, 400]] as const) {
      const line = document.createElement('div');
      line.textContent = text;
      line.style.cssText = `color:${color};font-weight:${weight};white-space:nowrap;overflow:hidden;text-overflow:ellipsis`;
      element.appendChild(line);
    }
    stack.appendChild(element);
  });
  if (total > 1) {
    const badge = document.createElement('div');
    badge.textContent = String(total);
    badge.style.cssText = `position:absolute;left:258px;top:4px;min-width:24px;height:24px;padding:0 7px;box-sizing:border-box;border-radius:12px;background:${colors.primary};color:#fff;font-weight:700;line-height:24px;text-align:center;box-shadow:0 2px 6px rgba(0,0,0,.25)`;
    stack.appendChild(badge);
  }
  document.body.appendChild(stack);
  event.dataTransfer.setDragImage(stack, 30, 30);
  setTimeout(() => stack.remove(), 0);
}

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
