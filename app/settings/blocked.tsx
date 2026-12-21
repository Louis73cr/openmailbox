import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useTheme } from 'expo-router';
import { useTranslation } from 'react-i18next';
import { Undo2 } from 'lucide-react-native';

import { useAccounts } from '@/core/hooks';
import { blockedSenders, unblockSender } from '@/core/blocked';
import { SettingsPage } from '@/features/settings/components/SettingsPage';
import { FormSection, ListRow } from '@/ui/components';

/** The senders whose list the user left: their mail goes to Junk until let back here. */
export default function BlockedSendersScreen() {
  const { t } = useTranslation();
  const { colors } = useTheme();
  const accounts = useAccounts();
  const client = useQueryClient();
  const { data = [], isLoading } = useQuery({ queryKey: ['blockedSenders'], queryFn: blockedSenders });
  const accountName = (id: string) => accounts.find((account) => account.id === id)?.email ?? '';

  const unblock = async (accountId: string, email: string) => {
    await unblockSender(accountId, email).catch(() => undefined);
    await client.invalidateQueries({ queryKey: ['blockedSenders'] });
  };

  return (
    <SettingsPage title={t('blocked.title')}>
      <FormSection footer={isLoading ? undefined : data.length === 0 ? t('blocked.empty') : t('blocked.footer')}>
        {data.map((sender) => (
          <ListRow
            key={`${sender.accountId}:${sender.email}`}
            title={sender.email}
            subtitle={t('blocked.since', { date: new Date(sender.since).toLocaleDateString(), account: accountName(sender.accountId) })}
            trailing={<Undo2 size={18} color={colors.primary} />}
            chevron={false}
            accessibilityLabel={t('blocked.unblock', { email: sender.email })}
            onPress={() => void unblock(sender.accountId, sender.email)}
          />
        ))}
      </FormSection>
    </SettingsPage>
  );
}
