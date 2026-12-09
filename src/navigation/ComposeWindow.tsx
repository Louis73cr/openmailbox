import { useEffect, useRef, useState } from 'react';
import { StyleSheet, View } from 'react-native';
import { useTheme } from 'expo-router';
import { create } from 'zustand';

import ComposeScreen from '../../app/compose';

/** Desktop web: the message being written, floating over the mailbox like a webmail's compose window. */
export const useComposeWindow = create<{ params: Record<string, string> | null; opened: number }>(() => ({ params: null, opened: 0 }));

// Empty values dropped, as the compose route's query string did: `accountId: ''` must mean "none".
export const openComposeWindow = (params: Record<string, string>) =>
  useComposeWindow.setState((state) => ({ params: Object.fromEntries(Object.entries(params).filter(([, value]) => value)), opened: state.opened + 1 }));

const closeComposeWindow = () => useComposeWindow.setState({ params: null });

const WIDTH = 600;
const HEIGHT = 640;
const MARGIN = 8;

/** Moved by its top strip, resized by its bottom right corner (CSS `resize`). */
export function ComposeWindow({ fullScreen }: { fullScreen: boolean }) {
  const { colors } = useTheme();
  const { params, opened } = useComposeWindow();
  const bar = useRef<View>(null);
  const frame = useRef<View>(null);
  const [place, setPlace] = useState({ x: 0, y: 0 });

  // Each new message starts in the bottom right corner.
  useEffect(() => {
    setPlace({ x: Math.max(MARGIN, window.innerWidth - WIDTH - 24), y: Math.max(MARGIN, window.innerHeight - HEIGHT - MARGIN) });
  }, [opened]);

  useEffect(() => {
    const handle = bar.current as unknown as HTMLElement | null;
    const element = frame.current as unknown as HTMLElement | null;
    if (!handle || !element) return;
    const down = (start: PointerEvent) => {
      const origin = { x: element.offsetLeft, y: element.offsetTop };
      const move = (event: PointerEvent) =>
        setPlace({
          x: Math.min(Math.max(origin.x + event.clientX - start.clientX, MARGIN - element.offsetWidth + 120), window.innerWidth - 120),
          y: Math.min(Math.max(origin.y + event.clientY - start.clientY, MARGIN), window.innerHeight - 60),
        });
      const up = () => {
        window.removeEventListener('pointermove', move);
        window.removeEventListener('pointerup', up);
        document.body.style.userSelect = '';
      };
      document.body.style.userSelect = 'none';
      window.addEventListener('pointermove', move);
      window.addEventListener('pointerup', up);
    };
    handle.addEventListener('pointerdown', down);
    return () => handle.removeEventListener('pointerdown', down);
  }, [params, fullScreen]);

  if (!params) return null;
  return (
    <View
      ref={frame}
      style={[
        fullScreen ? styles.fullScreen : [styles.window, { left: place.x, top: place.y }],
        { backgroundColor: colors.background, borderColor: colors.border },
      ]}
    >
      {fullScreen ? null : (
        <View ref={bar} style={styles.bar}>
          <View style={[styles.grip, { backgroundColor: colors.border }]} />
        </View>
      )}
      {/* `opened` key: a new message starts a fresh screen. */}
      <ComposeScreen key={opened} params={params} onClose={closeComposeWindow} />
    </View>
  );
}

const styles = StyleSheet.create({
  window: {
    position: 'fixed',
    width: WIDTH,
    height: HEIGHT,
    minWidth: 380,
    minHeight: 320,
    maxWidth: `calc(100vw - ${2 * MARGIN}px)`,
    maxHeight: `calc(100vh - ${2 * MARGIN}px)`,
    resize: 'both',
    borderRadius: 12,
    borderWidth: StyleSheet.hairlineWidth,
    overflow: 'hidden',
    zIndex: 50,
    boxShadow: '0 8px 32px rgba(0,0,0,0.28)',
  } as object,
  fullScreen: { position: 'fixed', top: 0, left: 0, right: 0, bottom: 0, zIndex: 50 } as object,
  bar: { height: 14, alignItems: 'center', justifyContent: 'center', cursor: 'move' } as object,
  grip: { width: 36, height: 4, borderRadius: 2 },
});
