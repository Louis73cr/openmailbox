import { useCallback, useEffect, useState } from 'react';
import { Alert, StyleSheet, View } from 'react-native';
import { useTheme } from 'expo-router';
import { useTranslation } from 'react-i18next';
import * as Clipboard from 'expo-clipboard';
import { Bot } from 'lucide-react-native';

import { hasServer, serverRpc, serverUrl } from '@/core/serverRpc';
import { SettingsPage } from '@/features/settings/components/SettingsPage';
import { Button, FormSection, ListRow, Toggle, Typography } from '@/ui/components';
import { formatListDate } from '@/utils/dates';

type Scope = 'read' | 'organize' | 'send' | 'unsubscribe';
interface Grant {
  id: string;
  name: string;
  scopes: Scope[];
  created_at: number;
}

/**
 * AI assistants on the server's MCP endpoint (core/crates/mail-web/src/mcp.rs). Assistants such as
 * Claude connect with the server address alone and ask the permissions on a sign-in page; others
 * (Claude Code) take a token made here with the chosen permissions.
 */
export default function AiScreen() {
  const { t } = useTranslation();
  const { colors } = useTheme();
  const [grants, setGrants] = useState<Grant[] | null>(null);
  const [endpoint, setEndpoint] = useState<string | null>(null);
  const [token, setToken] = useState<string | null>(null);
  const [copied, setCopied] = useState<string | null>(null);
  const [organize, setOrganize] = useState(false);
  const [send, setSend] = useState(false);
  const [unsubscribe, setUnsubscribe] = useState(false);
  const available = hasServer();

  const reload = useCallback(() => serverRpc<Grant[]>('mcpGrants').then(setGrants, () => setGrants([])), []);
  useEffect(() => {
    if (!available) return;
    void serverUrl().then((url) => setEndpoint(url ? `${url}/api/mcp` : null));
    void reload();
  }, [available, reload]);

  const copy = (text: string) => void Clipboard.setStringAsync(text).then(() => setCopied(text));
  const scopeLabel = (scopes: Scope[]) => scopes.map((scope) => t(`ai.scope.${scope}`)).join(' · ');

  const create = () => {
    const scopes: Scope[] = [
      'read',
      ...(organize ? (['organize'] as const) : []),
      ...(send ? (['send'] as const) : []),
      ...(unsubscribe ? (['unsubscribe'] as const) : []),
    ];
    serverRpc<string>('mcpCreateToken', t('ai.manualName'), scopes).then(
      (created) => {
        setToken(created);
        void reload();
      },
      (error) => Alert.alert(t('ai.failed'), String(error)),
    );
  };

  const revoke = (grant: Grant) =>
    Alert.alert(t('ai.revokeTitle', { name: grant.name }), t('ai.revokeMessage'), [
      { text: t('common.cancel'), style: 'cancel' },
      {
        text: t('ai.revoke'),
        style: 'destructive',
        onPress: () => serverRpc('mcpRevoke', grant.id).then(reload, (error) => Alert.alert(t('ai.failed'), String(error))),
      },
    ]);

  if (!available) {
    return (
      <SettingsPage title={t('ai.title')}>
        <FormSection footer={t('ai.needsServer')}>{null}</FormSection>
      </SettingsPage>
    );
  }

  const block = (text: string) => (
    <View style={[styles.code, { backgroundColor: colors.surface, borderColor: colors.border }]}>
      <Typography selectable style={styles.mono}>
        {text}
      </Typography>
      <Button variant="secondary" size="small" title={copied === text ? t('ai.copied') : t('ai.copy')} onPress={() => copy(text)} />
    </View>
  );
  const command = token && endpoint ? `claude mcp add --transport http openmailbox ${endpoint} --header "Authorization: Bearer ${token}"` : null;

  return (
    <SettingsPage title={t('ai.title')}>
      <FormSection title={t('ai.connectTitle')} footer={t('ai.connectHelp')}>
        {endpoint ? <View style={styles.padded}>{block(endpoint)}</View> : null}
      </FormSection>

      <FormSection title={t('ai.connected')} footer={grants?.length === 0 ? t('ai.none') : t('ai.revokeHelp')}>
        {(grants ?? []).map((grant) => (
          <ListRow
            key={grant.id}
            title={grant.name || t('ai.manualName')}
            subtitle={`${scopeLabel(grant.scopes)} — ${formatListDate(grant.created_at)}`}
            leading={<Bot size={22} color={colors.primary} />}
            trailing={<Button variant="link" color="danger" size="small" title={t('ai.revoke')} onPress={() => revoke(grant)} />}
          />
        ))}
      </FormSection>

      <FormSection title={t('ai.tokenTitle')} footer={t('ai.tokenHelp')}>
        <ListRow title={t('ai.scope.read')} subtitle={t('ai.scopeHelp.read')} trailing={<Toggle value disabled />} />
        <ListRow title={t('ai.scope.organize')} subtitle={t('ai.scopeHelp.organize')} trailing={<Toggle value={organize} onValueChange={setOrganize} />} />
        <ListRow title={t('ai.scope.send')} subtitle={t('ai.scopeHelp.send')} trailing={<Toggle value={send} onValueChange={setSend} />} />
        <ListRow
          title={t('ai.scope.unsubscribe')}
          subtitle={t('ai.scopeHelp.unsubscribe')}
          trailing={<Toggle value={unsubscribe} onValueChange={setUnsubscribe} />}
        />
      </FormSection>
      <View style={styles.actions}>
        <Button title={t('ai.createToken')} onPress={create} />
      </View>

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
    </SettingsPage>
  );
}

const styles = StyleSheet.create({
  padded: { padding: 12, gap: 10 },
  code: { borderWidth: StyleSheet.hairlineWidth, borderRadius: 8, padding: 10, gap: 8, alignItems: 'flex-start' },
  mono: { fontFamily: 'monospace', fontSize: 13 },
  actions: { flexDirection: 'row', gap: 12, paddingHorizontal: 16, paddingBottom: 8 },
});
