import { useEffect, useRef } from 'react';
import { Modal, Pressable, ScrollView, StyleSheet, Text, View, useWindowDimensions } from 'react-native';
import { useTheme } from 'expo-router';
import type { LucideIcon } from 'lucide-react-native';
import { create } from 'zustand';

import { contextMenuProps } from './desk';

export interface MenuItem {
  key: string;
  label: string;
  Icon?: LucideIcon;
  destructive?: boolean;
  disabled?: boolean;
  /** Draws a separator above the item. */
  separated?: boolean;
  depth?: number;
  onPress: () => void;
}

const useMenu = create<{ menu: { x: number; y: number; items: MenuItem[] } | null }>(() => ({ menu: null }));

/** Opens a desktop menu at window coordinates (right click position, or below a toolbar button). */
export const showMenu = (x: number, y: number, items: MenuItem[]) => useMenu.setState({ menu: { x, y, items } });
export const isMenuOpen = () => useMenu.getState().menu !== null;

const WIDTH = 240;
const ITEM_HEIGHT = 28;

type Hover = { pressed: boolean; hovered?: boolean; focused?: boolean };

/** Rendered once by the split layout; RN Modal gives the overlay, outside click and Escape. */
export function ContextMenuHost() {
  const menu = useMenu((state) => state.menu);
  const { colors } = useTheme();
  const { width, height } = useWindowDimensions();
  const first = useRef<View>(null);
  const close = () => useMenu.setState({ menu: null });
  useEffect(() => {
    if (menu) (first.current as unknown as HTMLElement | null)?.focus?.();
  }, [menu]);
  if (!menu) return null;

  const full = menu.items.length * ITEM_HEIGHT + 12;
  const maxHeight = height - 16;
  const left = Math.max(8, Math.min(menu.x, width - WIDTH - 8));
  const top = menu.y + Math.min(full, maxHeight) > height - 8 ? Math.max(8, height - 8 - Math.min(full, maxHeight)) : menu.y;
  // Arrow keys move between items (Tab works too); Enter or Space activates the focused one.
  const onKeyDown = (event: { key: string; target: unknown; preventDefault: () => void }) => {
    const item = event.target as HTMLElement;
    const next = event.key === 'ArrowDown' ? item.nextElementSibling : event.key === 'ArrowUp' ? item.previousElementSibling : null;
    if (next) {
      event.preventDefault();
      (next as HTMLElement).focus();
    }
  };

  return (
    <Modal transparent visible animationType="none" onRequestClose={close}>
      <Pressable
        accessible={false}
        style={StyleSheet.absoluteFill}
        onPress={close}
        {...contextMenuProps(close)}
      />
      <ScrollView
        role="menu"
        style={[styles.menu, { left, top, maxHeight, backgroundColor: colors.card, borderColor: colors.border }]}
        contentContainerStyle={styles.content}
        {...({ onKeyDown } as object)}
      >
        {menu.items.map((item, index) => (
          <Pressable
            key={item.key}
            ref={index === 0 ? first : undefined}
            role="menuitem"
            disabled={item.disabled}
            onPress={() => {
              close();
              item.onPress();
            }}
            style={({ hovered, focused }: Hover) => [
              styles.item,
              { paddingLeft: 10 + (item.depth ?? 0) * 14 },
              item.separated && index > 0 && { borderTopWidth: StyleSheet.hairlineWidth, borderTopColor: colors.border, marginTop: 4 },
              (hovered || focused) && !item.disabled && { backgroundColor: colors.primary },
            ]}
          >
            {({ hovered, focused }: Hover) => {
              const tint = item.disabled
                ? colors.textTertiary
                : (hovered || focused)
                  ? colors.primaryText
                  : item.destructive
                    ? colors.danger
                    : colors.text;
              return (
                <>
                  {item.Icon ? <item.Icon size={15} color={tint} /> : null}
                  <Text numberOfLines={1} style={[styles.label, { color: tint }]}>
                    {item.label}
                  </Text>
                </>
              );
            }}
          </Pressable>
        ))}
      </ScrollView>
    </Modal>
  );
}

const styles = StyleSheet.create({
  menu: {
    position: 'absolute',
    width: WIDTH,
    flexGrow: 0,
    borderRadius: 8,
    borderWidth: StyleSheet.hairlineWidth,
    boxShadow: '0 8px 28px rgba(0,0,0,0.22)',
  },
  content: { padding: 5 },
  item: { flexDirection: 'row', alignItems: 'center', gap: 8, height: ITEM_HEIGHT, paddingRight: 10, borderRadius: 5, outlineStyle: 'none' } as object,
  label: { flex: 1, fontSize: 13 },
});
