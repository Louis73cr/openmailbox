import type { ReactNode } from 'react';
import { Platform, Pressable, StyleSheet, View } from 'react-native';
import { useTheme } from 'expo-router';
import { useTranslation } from 'react-i18next';

import { ActionList, Sheet, Typography } from '@/ui/components';

import { MAIL_FONT } from '@/features/composer/signature';

import { LinkPrompt } from './LinkPrompt';

const SIZES = [
  { key: 'small', px: 13, bold: false },
  { key: 'normal', px: 15, bold: false },
  { key: 'large', px: 18, bold: false },
  { key: 'title', px: 22, bold: true },
] as const;
const PALETTES = {
  text: [
    ['black', '#1a1a1a'],
    ['grey', '#6b7280'],
    ['red', '#dc2626'],
    ['orange', '#ea580c'],
    ['yellow', '#ca8a04'],
    ['green', '#16a34a'],
    ['blue', '#2563eb'],
    ['purple', '#7c3aed'],
  ],
  highlight: [
    ['yellow', '#fef08a'],
    ['green', '#bbf7d0'],
    ['blue', '#bfdbfe'],
    ['purple', '#e9d5ff'],
    ['pink', '#fbcfe8'],
    ['orange', '#fed7aa'],
    ['red', '#fecaca'],
    ['grey', '#e5e7eb'],
  ],
} as const;

export type FormatPanel = 'font' | 'size' | 'text' | 'highlight' | 'link' | null;

/** Web: fonts every mail client can show (generic fallbacks last). */
const FONTS = [
  { key: 'default', css: MAIL_FONT },
  { key: 'serif', css: 'Georgia, "Times New Roman", serif' },
  { key: 'mono', css: 'Menlo, Consolas, "Courier New", monospace' },
  { key: 'wide', css: 'Verdana, Geneva, sans-serif' },
  { key: 'narrow', css: '"Arial Narrow", "Helvetica Neue", Arial, sans-serif' },
  { key: 'rounded', css: '"Trebuchet MS", "Segoe UI", sans-serif' },
] as const;

interface Props {
  panel: FormatPanel;
  link: string | null;
  accessoryId?: string;
  onClose: () => void;
  onSize: (px: number, bold: boolean) => void;
  onFont?: (css: string) => void;
  onColor: (kind: 'text' | 'highlight', hex: string) => void;
  onSaveLink: (url: string) => void;
  onRemoveLink: () => void;
}

export function FormatSheets({ panel, link, accessoryId, onClose, onSize, onFont, onColor, onSaveLink, onRemoveLink }: Props) {
  const { t } = useTranslation();
  const { colors } = useTheme();
  const after = (action: () => void) => {
    onClose();
    action();
  };
  const kind = panel === 'highlight' ? 'highlight' : 'text';

  return (
    <>
      {WEB ? (
        <Popover visible={panel === 'font'} onClose={onClose}>
          {FONTS.map(({ key, css }) => (
            <Pressable
              key={key}
              accessibilityRole="menuitem"
              onPress={() => after(() => onFont?.(css))}
              style={({ hovered }: Hover) => [styles.menuItem, hovered && { backgroundColor: colors.primary }]}
            >
              {({ hovered }: Hover) => <Typography style={{ fontFamily: css, color: hovered ? '#fff' : colors.text }}>{t(`signature.fonts.${key}`)}</Typography>}
            </Pressable>
          ))}
        </Popover>
      ) : null}
      {WEB ? (
        <Popover visible={panel === 'size'} onClose={onClose}>
          {SIZES.map(({ key, px, bold }) => (
            <Pressable
              key={key}
              accessibilityRole="menuitem"
              onPress={() => after(() => onSize(px, bold))}
              style={({ hovered }: Hover) => [styles.menuItem, hovered && { backgroundColor: colors.primary }]}
            >
              {({ hovered }: Hover) => (
                <Typography
                  style={{
                    fontSize: px - 1,
                    fontWeight: bold ? '700' : '400',
                    color: hovered ? '#fff' : colors.text,
                  }}
                >
                  {t(`signature.sizes.${key}`)}
                </Typography>
              )}
            </Pressable>
          ))}
        </Popover>
      ) : (
        <Sheet visible={panel === 'size'} onClose={onClose} title={t('signature.textSize')}>
          <ActionList
            actions={SIZES.map(({ key, px, bold }) => ({
              key,
              title: t(`signature.sizes.${key}`),
              onPress: () => after(() => onSize(px, bold)),
            }))}
          />
        </Sheet>
      )}
      <ColorHolder
        visible={panel === 'text' || panel === 'highlight'}
        onClose={onClose}
        title={kind === 'highlight' ? t('signature.highlight') : t('signature.textColor')}
      >
        <View style={styles.swatches}>
          {PALETTES[kind].map(([name, color]) => (
            <Pressable
              key={name}
              accessibilityRole="button"
              accessibilityLabel={t(`signature.colors.${name}`)}
              onPress={() => after(() => onColor(kind, color))}
              style={({ pressed }) => [styles.swatch, { backgroundColor: color, borderColor: colors.textTertiary }, pressed ? styles.pressed : null]}
            />
          ))}
        </View>
      </ColorHolder>
      {panel === 'link' ? <LinkPrompt link={link} accessoryId={accessoryId} onClose={onClose} onSave={onSaveLink} onRemove={onRemoveLink} /> : null}
    </>
  );
}

type Hover = { pressed: boolean; hovered?: boolean };
const WEB = Platform.OS === 'web';

// Desktop web: small menus just above the toolbar button (where the pointer last went down), not sheets.
let pointer = { x: 0, y: 0 };
if (WEB && typeof window !== 'undefined') {
  window.addEventListener('pointerdown', (event) => (pointer = { x: event.clientX, y: event.clientY }), true);
}

function Popover({ visible, onClose, children }: { visible: boolean; onClose: () => void; title?: string; children: ReactNode }) {
  const { colors } = useTheme();
  if (!visible) return null;
  const position = {
    left: Math.max(8, Math.min(pointer.x - 20, window.innerWidth - 300)),
    bottom: window.innerHeight - pointer.y + 12,
  };
  return (
    <View style={styles.popoverLayer}>
      <Pressable accessibilityRole="none" style={StyleSheet.absoluteFill} onPress={onClose} />
      <View accessibilityRole="menu" style={[styles.popover, position, { backgroundColor: colors.card, borderColor: colors.border }]}>
        {children}
      </View>
    </View>
  );
}

const ColorHolder = WEB ? Popover : Sheet;

const styles = StyleSheet.create({
  popoverLayer: {
    position: 'fixed',
    top: 0,
    left: 0,
    right: 0,
    bottom: 0,
    zIndex: 1000,
  } as object,
  popover: {
    position: 'absolute',
    minWidth: 150,
    padding: 4,
    borderRadius: 8,
    borderWidth: StyleSheet.hairlineWidth,
    boxShadow: '0 6px 24px rgba(0,0,0,0.2)',
  } as object,
  menuItem: { paddingHorizontal: 10, paddingVertical: 4, borderRadius: 5 },
  swatches: WEB
    ? { flexDirection: 'row', gap: 6, padding: 6 }
    : {
        flexDirection: 'row',
        justifyContent: 'space-between',
        paddingHorizontal: 20,
        paddingTop: 8,
        paddingBottom: 20,
      },
  swatch: WEB ? { width: 22, height: 22, borderRadius: 11, borderWidth: 1 } : { width: 36, height: 36, borderRadius: 18, borderWidth: 1 },
  pressed: { opacity: 0.6 },
});
