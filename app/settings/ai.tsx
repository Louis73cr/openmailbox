import { useCallback, useEffect, useState } from 'react';
import { Alert, StyleSheet, View } from 'react-native';
import { useTheme } from 'expo-router';
import { useTranslation } from 'react-i18next';
import * as Clipboard from 'expo-clipboard';

import { hasServer, serverRpc, serverUrl } from '@/core/serverRpc';
import { SettingsPage } from '@/features/settings/components/SettingsPage';
import { Button, FormSection, ListRow, Typography } from '@/ui/components';

/** The server's MCP endpoint (core/crates/mail-web/src/mcp.rs): an AI assistant reads the mail with a token. */
export default function AiScreen() {
  const { t } = useTranslation();
  const { colors } = useTheme();
  const [enabled, setEnabled] = useState<boolean | null>(null);
  const [endpoint, setEndpoint] = useState<string | null>(null);
  const [token, setToken] = useState<string | null>(null);
  const [copied, setCopied] = useState<string | null>(null);
  const available = hasServer();

  useEffect(() => {
    if (!available) return;
    void serverUrl().then((url) => setEndpoint(url ? `${url}/api/mcp` : null));
    serverRpc<boolean>('mcpEnabled').then(setEnabled, () => setEnabled(false));
  }, [available]);

  const copy = useCallback((text: string) => {
    void Clipboard.setStringAsync(text).then(() => setCopied(text));
  }, []);

  const create = () =>
    serverRpc<string>('mcpCreateToken').then(
      (created) => {
        setToken(created);
        setEnabled(true);
      },
      (error) => Alert.alert(t('ai.failed'), String(error)),
    );

  const revoke = () =>
    Alert.alert(t('ai.revokeTitle'), t('ai.revokeMessage'), [
      { text: t('common.cancel'), style: 'cancel' },
      {
        text: t('ai.revoke'),
        style: 'destructive',
        onPress: () =>
          serverRpc('mcpRevoke').then(
            () => {
              setToken(null);
              setEnabled(false);
            },
            (error) => Alert.alert(t('ai.failed'), String(error)),
          ),
      },
    ]);

  if (!available) {
    return (
      <SettingsPage title={t('ai.title')}>
        <FormSection footer={t('ai.needsServer')}>{null}</FormSection>
      </SettingsPage>
    );
  }

  const command = token && endpoint ? `claude mcp add --transport http openmailbox ${endpoint} --header "Authorization: Bearer ${token}"` : null;
  const block = (text: string) => (
    <View style={[styles.code, { backgroundColor: colors.surface, borderColor: colors.border }]}>
      <Typography selectable style={styles.mono}>
        {text}
      </Typography>
      <Button variant="secondary" size="small" title={copied === text ? t('ai.copied') : t('ai.copy')} onPress={() => copy(text)} />
    </View>
  );

  return (
    <SettingsPage title={t('ai.title')}>
      <FormSection footer={t('ai.description')}>
        <ListRow title={t('ai.status')} detail={enabled === null ? '…' : enabled ? t('ai.on') : t('ai.off')} />
      </FormSection>

      {endpoint ? (
        <FormSection title={t('ai.endpoint')}>
          <View style={styles.padded}>{block(endpoint)}</View>
        </FormSection>
      ) : null}

      {token ? (
        <FormSection title={t('ai.token')} footer={t('ai.tokenOnce')}>
          <View style={styles.padded}>
            {block(token)}
            {command ? (
              <>
                <Typography variant="caption" color={colors.textSecondary}>
                  {t('ai.claudeCode')}
                </Typography>
                {block(command)}
              </>
            ) : null}
          </View>
        </FormSection>
      ) : null}

      <View style={styles.actions}>
        <Button title={enabled ? t('ai.newToken') : t('ai.enable')} onPress={() => void create()} />
        {enabled ? <Button variant="secondary" color="danger" title={t('ai.revoke')} onPress={revoke} /> : null}
      </View>
    </SettingsPage>
  );
}

const styles = StyleSheet.create({
  padded: { padding: 12, gap: 10 },
  code: { borderWidth: StyleSheet.hairlineWidth, borderRadius: 8, padding: 10, gap: 8, alignItems: 'flex-start' },
  mono: { fontFamily: 'monospace', fontSize: 13 },
  actions: { flexDirection: 'row', gap: 12, paddingHorizontal: 16, paddingVertical: 8, flexWrap: 'wrap' },
});
