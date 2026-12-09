import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { CoreError, Security, type Account, type Pop3Options, type ServerConfig, type ServerEndpoint } from '@openmailbox/mail-core';

import { mailCore } from '@/core/mailCore';
import { queryClient, queryKeys } from '@/core/queryClient';
import { saveSecret } from '@/core/secrets';
import { isEmail } from '@/utils/addresses';

import { describeCoreError } from './coreErrors';
import type { MailProvider } from './providers';

export type SetupPhase = 'idle' | 'discovering' | 'connecting';

function emptyServers(email: string): ServerConfig {
  return {
    imap: { host: '', port: 993, security: Security.Tls },
    smtp: { host: '', port: 465, security: Security.Tls },
    username: email,
  };
}

/** The usual server of the other protocol, from the host of this one. */
function otherIncoming(servers: ServerConfig, pop3: boolean): ServerEndpoint {
  if (pop3 && servers.pop3) return servers.pop3;
  // imap.x ↔ pop.x; any other name (ssl0.ovh.net, mail.x) usually serves both protocols.
  const host = servers.imap.host;
  const swapped = /^(imap|pop3?)\./.test(host) ? host.replace(/^(imap|pop3?)\./, pop3 ? 'pop.' : 'imap.') : host;
  return { host: swapped, port: pop3 ? 995 : 993, security: Security.Tls };
}

export function useAccountSetup(provider: MailProvider, onDone: (account: Account) => void) {
  const { t } = useTranslation();
  const [email, setEmail] = useState(provider.account?.email ?? '');
  const [password, setPassword] = useState(provider.account?.password ?? '');
  const [displayName, setDisplayName] = useState('');
  const [servers, setServers] = useState<ServerConfig | null>(provider.servers ?? null);
  const [manual, setManual] = useState(provider.identifier === 'local' || !!provider.editableServers);
  const [phase, setPhase] = useState<SetupPhase>('idle');
  /** Set when receiving with POP3; `servers.imap` is then the POP3 server. */
  const [pop3, setPop3] = useState<Pop3Options | null>(null);
  const [otherEndpoint, setOtherEndpoint] = useState<ServerEndpoint | null>(null);
  const [error, setError] = useState<string | null>(null);

  const updateEmail = (value: string) => {
    setEmail(value.trim());
    if (!provider.servers && !manual) setServers(null);
  };

  const showManualSettings = async () => {
    if (!servers) {
      setPhase('discovering');
      const discovered = isEmail(email) ? await mailCore().discover(email).catch(() => null) : null;
      setServers(discovered ?? emptyServers(email));
      setPhase('idle');
    }
    setManual(true);
  };

  const setReceiving = (usePop3: boolean) => {
    if (!servers || usePop3 === (pop3 !== null)) return;
    setPop3(usePop3 ? { leaveOnServer: false } : null);
    setOtherEndpoint(servers.imap);
    setServers({ ...servers, imap: otherEndpoint ?? otherIncoming(servers, usePop3) });
  };

  const submit = async () => {
    setError(null);
    try {
      let configuration = servers;
      if (!configuration) {
        setPhase('discovering');
        configuration = await mailCore().discover(email);
        setServers(configuration);
      }
      setPhase('connecting');
      const account = await mailCore().addAccount(
        {
          email,
          displayName: displayName.trim() || email,
          username: configuration.username || email,
          imap: configuration.imap,
          smtp: configuration.smtp,
        },
        password,
        pop3 ?? undefined,
      );
      await saveSecret(account.id, password);
      queryClient.setQueryData(queryKeys.accounts, await mailCore().listAccounts());
      onDone(account);
    } catch (failure) {
      setError(describeCoreError(failure, t));
      if (!CoreError.Auth.instanceOf(failure)) {
        setServers((current) => current ?? emptyServers(email));
        setManual(true);
      }
    } finally {
      setPhase('idle');
    }
  };

  return {
    email,
    password,
    displayName,
    servers,
    manual,
    phase,
    error,
    busy: phase !== 'idle',
    canSubmit: isEmail(email) && password.length > 0 && phase === 'idle' && (!manual || servers !== null),
    setEmail: updateEmail,
    setPassword,
    setDisplayName,
    setServers,
    pop3,
    setReceiving,
    setLeaveOnServer: (leaveOnServer: boolean) => setPop3({ leaveOnServer }),
    showManualSettings,
    submit,
  };
}
