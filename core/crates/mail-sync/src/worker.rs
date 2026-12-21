use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use mail_model::{
    Account, CoreEvent, Error, FetchedMessage, Mailbox, MailboxRole, Receiving, RemoteMailbox,
    RenderedBody, Result, SyncErrorKind, SyncStatus, now_millis,
};
use mail_store::{MailboxSyncState, Store};
use proto_imap::{ImapConnection, uid_set};
use tokio::sync::{mpsc, oneshot};

use crate::events::Events;
use crate::operations::{self, MAX_ATTEMPTS, Operation, Source};

const FETCH_BATCH_SIZE: usize = 50;
/// Batches of older inbox messages whose headers one sync checks again, so it stays quick.
const RECLASSIFY_BATCHES: usize = 20;
const CONNECTION_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const CONNECTION_CHECK_AFTER_MS: i64 = 30 * 1000;
const MAILBOX_LIST_MAX_AGE: Duration = Duration::from_secs(15 * 60);
const FLAG_RESYNC_INTERVAL_MS: i64 = 5 * 60 * 1000;
const ONE_DAY_MS: i64 = 24 * 60 * 60 * 1000;
const SYNC_WINDOW_MS: i64 = 30 * ONE_DAY_MS;

/// Whole mailboxes rather than the last [`SYNC_WINDOW_MS`] (a server keeps everything; a phone
/// fetches older mail on request).
static FULL_HISTORY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// For the whole process: every account then syncs its complete history.
pub fn set_full_history(on: bool) {
    FULL_HISTORY.store(on, Ordering::Relaxed);
}
const MAX_ACTIVE_MAILBOXES: usize = 5;

pub enum Command {
    Sync {
        mailbox_ids: Option<Vec<i64>>,
        force: bool,
    },
    LoadOlder {
        mailbox_id: i64,
    },
    FetchBody {
        email_id: i64,
        reply: oneshot::Sender<Result<RenderedBody>>,
    },
    SaveAttachment {
        email_id: i64,
        index: u32,
        directory: PathBuf,
        reply: oneshot::Sender<Result<String>>,
    },
    CreateFolder {
        name: String,
        parent: Option<String>,
        reply: oneshot::Sender<Result<String>>,
    },
    DrainOperations,
    Disconnect,
    SyncInboxes {
        reply: oneshot::Sender<()>,
    },
}

pub type Secret = Arc<RwLock<Option<String>>>;

/// When the running command last made progress, in milliseconds; 0 while the worker waits.
pub type Heartbeat = Arc<AtomicI64>;

pub struct Worker {
    pub account: Account,
    pub secret: Secret,
    pub store: Arc<Store>,
    pub events: Events,
    pub receiver: mpsc::UnboundedReceiver<Command>,
    heartbeat: Heartbeat,
    deferred: VecDeque<Command>,
    connection: Option<ImapConnection>,
    /// When the kept connection was last used, in milliseconds of wall time, which goes on while
    /// the phone sleeps.
    connection_used_at: i64,
    active_mailboxes: VecDeque<i64>,
    mailbox_list_refreshed_at: Option<Instant>,
}

impl Worker {
    pub fn new(
        account: Account,
        secret: Secret,
        store: Arc<Store>,
        events: Events,
        receiver: mpsc::UnboundedReceiver<Command>,
        heartbeat: Heartbeat,
    ) -> Worker {
        Worker {
            account,
            secret,
            store,
            events,
            receiver,
            heartbeat,
            deferred: VecDeque::new(),
            connection: None,
            connection_used_at: 0,
            active_mailboxes: VecDeque::new(),
            mailbox_list_refreshed_at: None,
        }
    }

    pub async fn run(mut self) {
        loop {
            let command = match self.deferred.pop_front() {
                Some(command) => command,
                None => {
                    let retry_delay = self.next_retry_delay();
                    tokio::select! {
                        command = self.receiver.recv() => match command {
                            Some(command) => command,
                            None => break,
                        },
                        _ = tokio::time::sleep(retry_delay.unwrap_or_default()), if retry_delay.is_some() => Command::DrainOperations,
                        _ = tokio::time::sleep(CONNECTION_IDLE_TIMEOUT), if self.connection.is_some() => Command::Disconnect,
                    }
                }
            };
            self.beat();
            self.handle(command).await;
            self.heartbeat.store(0, Ordering::SeqCst);
        }
        self.disconnect().await;
    }

    fn beat(&self) {
        self.heartbeat.store(now_millis(), Ordering::SeqCst);
    }

    async fn handle(&mut self, command: Command) {
        match command {
            Command::Sync { mailbox_ids, force } => {
                let mut targets = mailbox_ids;
                let mut force = force;
                while let Some(position) = self
                    .deferred
                    .iter()
                    .position(|queued| matches!(queued, Command::Sync { .. }))
                {
                    if let Some(Command::Sync {
                        mailbox_ids: queued_ids,
                        force: queued_force,
                    }) = self.deferred.remove(position)
                    {
                        force |= queued_force;
                        targets = match (targets, queued_ids) {
                            (Some(mut ids), Some(queued_ids)) => {
                                ids.extend(queued_ids);
                                Some(ids)
                            }
                            _ => None,
                        };
                    }
                }
                self.sync(targets, force).await;
            }
            Command::LoadOlder { mailbox_id } => {
                if let Ok(mut state) = self.store.mailbox_sync_state(mailbox_id) {
                    let start = state
                        .sync_since
                        .unwrap_or_else(|| now_millis() - SYNC_WINDOW_MS);
                    state.sync_since = Some(start - SYNC_WINDOW_MS);
                    state.synced_at = None;
                    if self
                        .store
                        .save_mailbox_sync_state(mailbox_id, &state)
                        .is_ok()
                    {
                        self.sync(Some(vec![mailbox_id]), true).await;
                    }
                }
            }
            Command::DrainOperations => {
                if let Err(error) = self.drain_operations().await {
                    self.report(error);
                }
            }
            Command::Disconnect => self.disconnect().await,
            Command::SyncInboxes { reply } => {
                let inboxes = self
                    .store
                    .mailbox_by_role(&self.account.id, MailboxRole::Inbox)
                    .ok()
                    .flatten()
                    .map(|inbox| vec![inbox.id]);
                self.sync(inboxes, true).await;
                let _ = reply.send(());
            }
            urgent => self.handle_urgent(urgent).await,
        }
    }

    async fn handle_urgent(&mut self, command: Command) {
        match command {
            Command::FetchBody { email_id, reply } => {
                let mut result = self.fetch_body(email_id).await;
                if retry_on_new_connection(&result) {
                    self.connection = None;
                    result = self.fetch_body(email_id).await;
                }
                if let Err(error) = &result {
                    self.forget_connection_on(error);
                }
                let _ = reply.send(result);
            }
            Command::CreateFolder {
                name,
                parent,
                reply,
            } => {
                let result = self.create_folder(&name, parent.as_deref()).await;
                if let Err(error) = &result {
                    self.forget_connection_on(error);
                }
                let _ = reply.send(result);
            }
            Command::SaveAttachment {
                email_id,
                index,
                directory,
                reply,
            } => {
                let mut result = self
                    .save_attachment(email_id, index, directory.clone())
                    .await;
                if retry_on_new_connection(&result) {
                    self.connection = None;
                    result = self.save_attachment(email_id, index, directory).await;
                }
                if let Err(error) = &result {
                    self.forget_connection_on(error);
                }
                let _ = reply.send(result);
            }
            other => self.deferred.push_back(other),
        }
    }

    /// New mail from a list the user left goes to Junk, on the server too.
    // ponytail: IMAP inboxes only; POP3 downloads would need the same check after storing.
    async fn junk_unsubscribed(&mut self, inbox: i64, messages: &[FetchedMessage]) -> Result<()> {
        let uids: Vec<u32> = messages.iter().map(|message| message.uid).collect();
        let found = self.store.unsubscribed_arrivals(inbox, &uids)?;
        let Some(junk) = self.store.mailbox_by_role(&self.account.id, MailboxRole::Junk)? else {
            return Ok(());
        };
        if found.is_empty() {
            return Ok(());
        }
        let sources = self.store.move_emails(&found, inbox, Some(junk.id))?;
        crate::operations::enqueue_relocation(&self.store, &self.account.id, sources, Some(junk.id), now_millis())?;
        self.events.mailboxes_changed([inbox, junk.id]);
        if let Err(error) = self.drain_operations().await {
            self.report(error);
        }
        Ok(())
    }

    /// As `serve_urgent`, inside a drain: another drain request waits its turn.
    async fn serve_urgent_between_operations(&mut self) {
        while let Ok(command) = self.receiver.try_recv() {
            match command {
                command @ (Command::FetchBody { .. }
                | Command::SaveAttachment { .. }
                | Command::CreateFolder { .. }) => {
                    Box::pin(self.handle_urgent(command)).await
                }
                other => self.deferred.push_back(other),
            }
        }
    }

    async fn serve_urgent(&mut self) {
        while let Ok(command) = self.receiver.try_recv() {
            match command {
                Command::DrainOperations => {
                    let _ = self.drain_operations().await;
                }
                command @ (Command::FetchBody { .. }
                | Command::SaveAttachment { .. }
                | Command::CreateFolder { .. }) => {
                    self.handle_urgent(command).await
                }
                other => self.deferred.push_back(other),
            }
        }
    }

    fn next_retry_delay(&self) -> Option<Duration> {
        let retry_at = self
            .store
            .next_operation_retry_at(&self.account.id)
            .ok()
            .flatten()?;
        Some(Duration::from_millis(
            retry_at.saturating_sub(now_millis()).max(0) as u64,
        ))
    }

    fn has_secret(&self) -> bool {
        self.secret
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    fn keep_connection(&mut self, connection: ImapConnection) {
        self.connection = Some(connection);
        self.connection_used_at = now_millis();
    }

    async fn take_connection(&mut self) -> Result<ImapConnection> {
        if let Some(mut connection) = self.connection.take() {
            // Servers and NATs drop idle connections without a word: one left aside a while is
            // checked first, so the command that needs it does not fail on a dead socket.
            let idle = now_millis() - self.connection_used_at > CONNECTION_CHECK_AFTER_MS;
            if !idle || connection.noop().await.is_ok() {
                return Ok(connection);
            }
        }
        let secret = self
            .secret
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or(Error::Auth)?;
        proto_imap::connect(&self.account.imap, &self.account.username, &secret).await
    }

    fn forget_connection_on(&mut self, error: &Error) {
        if matches!(error, Error::Network(_) | Error::Auth) {
            self.connection = None;
        }
    }

    async fn disconnect(&mut self) {
        if let Some(connection) = self.connection.take() {
            connection.logout().await;
        }
    }

    fn set_status(&self, status: SyncStatus) {
        self.events.emit(CoreEvent::SyncState {
            account_id: self.account.id.clone(),
            status,
        });
    }

    fn report(&mut self, error: Error) {
        self.forget_connection_on(&error);
        let (kind, message) = match &error {
            Error::Auth => {
                self.events.emit(CoreEvent::AuthRequired {
                    account_id: self.account.id.clone(),
                });
                (SyncErrorKind::Auth, error.to_string())
            }
            Error::Network(message) => (SyncErrorKind::Network, message.clone()),
            other => (SyncErrorKind::Server, other.to_string()),
        };
        self.set_status(SyncStatus::Failed { kind, message });
    }

    async fn sync(&mut self, mailbox_ids: Option<Vec<i64>>, force: bool) {
        if !self.has_secret() {
            return;
        }
        self.set_status(SyncStatus::Syncing);
        let mut result = self.sync_once(mailbox_ids.clone(), force).await;
        if matches!(result, Err(Error::Network(_))) {
            result = self.sync_once(mailbox_ids, force).await;
        }
        match result {
            Ok(()) => self.set_status(SyncStatus::Idle {
                last_synced_at: Some(now_millis()),
            }),
            Err(error) => self.report(error),
        }
    }

    async fn sync_once(&mut self, mailbox_ids: Option<Vec<i64>>, force: bool) -> Result<()> {
        self.drain_operations().await?;
        if let Receiving::Pop3 { leave_on_server } = self.account.receiving {
            return self.sync_pop3(leave_on_server).await;
        }
        let stale_list = self
            .mailbox_list_refreshed_at
            .is_none_or(|at| at.elapsed() > MAILBOX_LIST_MAX_AGE);
        if force || stale_list {
            self.refresh_mailbox_list().await?;
        }
        // The newest page of every mailbox comes first, so a new account shows its Sent mail
        // without waiting for a month of inbox.
        let mut unfinished = Vec::new();
        let targets = self.targets(mailbox_ids)?;
        for mailbox in &targets {
            if !self
                .sync_mailbox(mailbox, force, Some(FETCH_BATCH_SIZE))
                .await?
            {
                unfinished.push(mailbox);
            }
        }
        for mailbox in unfinished {
            self.sync_mailbox(mailbox, force, None).await?;
        }
        // After new mail, so it is not kept waiting.
        for mailbox in &targets {
            if mailbox.role == Some(MailboxRole::Inbox) {
                self.reclassify_older_messages(mailbox).await?;
            }
        }
        Ok(())
    }

    /// Downloads the messages not downloaded yet, then, unless they are left on the server,
    /// deletes them there: a message is only marked for deletion once stored here, and the
    /// server only deletes it when the session ends cleanly.
    async fn sync_pop3(&mut self, leave_on_server: bool) -> Result<()> {
        if self.mailbox_list_refreshed_at.is_none() {
            self.store
                .replace_mailboxes(&self.account.id, &pop3_mailboxes(&self.store, &self.account.id)?)?;
            self.mailbox_list_refreshed_at = Some(Instant::now());
            self.events.emit(CoreEvent::AccountsChanged);
        }
        let inbox = self
            .store
            .mailbox_by_role(&self.account.id, MailboxRole::Inbox)?
            .ok_or(Error::NotFound)?;
        let secret = self.secret()?;
        let mut pop =
            proto_pop3::connect(&self.account.imap, &self.account.username, &secret).await?;
        let listed = pop.uidl().await?;
        let sizes: HashMap<u32, u64> = pop.list().await?.into_iter().collect();
        let mut seen = self.store.pop3_seen(&self.account.id)?;
        let gone: Vec<&str> = seen
            .iter()
            .filter(|uidl| !listed.iter().any(|(_, listed)| listed == *uidl))
            .map(String::as_str)
            .collect();
        self.store.forget_pop3_seen(&self.account.id, &gone)?;
        for (number, uidl) in &listed {
            if !seen.contains(uidl) {
                // ponytail: a message over the limit stays on the server, never shown here.
                if sizes
                    .get(number)
                    .is_some_and(|size| *size > proto_pop3::MAX_MESSAGE_BYTES)
                {
                    continue;
                }
                let raw = pop.retr(*number).await?;
                self.beat();
                self.store_local(inbox.id, &raw, false, Some(uidl))?;
                seen.insert(uidl.clone());
                self.events.mailboxes_changed([inbox.id]);
            }
            if !leave_on_server {
                pop.dele(*number).await?;
            }
        }
        pop.quit().await
    }

    /// Stores a message that exists only on this device.
    fn store_local(
        &self,
        mailbox_id: i64,
        raw: &[u8],
        seen: bool,
        uidl: Option<&str>,
    ) -> Result<()> {
        let split = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map_or(raw.len(), |position| position + 4);
        let message = FetchedMessage {
            uid: 0,
            flags: mail_model::Flags {
                seen,
                ..Default::default()
            },
            internal_date: None,
            size: raw.len() as u32,
            headers: mail_mime::parse_summary(&raw[..split], &raw[split..]),
        };
        let body = mail_mime::render(raw).ok();
        self.store.insert_local_message(
            &self.account.id,
            mailbox_id,
            &message,
            raw,
            body.as_ref(),
            uidl,
        )?;
        Ok(())
    }

    fn secret(&self) -> Result<String> {
        self.secret
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or(Error::Auth)
    }

    /// Creates the folder on the server, then lists the folders again; returns its remote name.
    async fn create_folder(&mut self, name: &str, parent: Option<&str>) -> Result<String> {
        let mut connection = self.take_connection().await?;
        let created = connection.create_folder(name, parent).await;
        self.keep_connection(connection);
        let remote_name = created?;
        self.refresh_mailbox_list().await?;
        Ok(remote_name)
    }

    async fn refresh_mailbox_list(&mut self) -> Result<()> {
        let mut connection = self.take_connection().await?;
        let remote_mailboxes = connection.list_mailboxes().await;
        self.keep_connection(connection);
        self.store
            .replace_mailboxes(&self.account.id, &remote_mailboxes?)?;
        self.mailbox_list_refreshed_at = Some(Instant::now());
        self.events.emit(CoreEvent::AccountsChanged);
        Ok(())
    }

    fn targets(&mut self, mailbox_ids: Option<Vec<i64>>) -> Result<Vec<Mailbox>> {
        let mailboxes = self.store.list_mailboxes(Some(&self.account.id))?;
        if let Some(ids) = mailbox_ids {
            for id in &ids {
                self.active_mailboxes.retain(|active| active != id);
                self.active_mailboxes.push_front(*id);
            }
            self.active_mailboxes.truncate(MAX_ACTIVE_MAILBOXES);
            return Ok(mailboxes
                .into_iter()
                .filter(|mailbox| ids.contains(&mailbox.id) && mailbox.selectable)
                .collect());
        }
        Ok(mailboxes
            .into_iter()
            .filter(|mailbox| mailbox.selectable)
            .filter(|mailbox| {
                mailbox
                    .role
                    .is_some_and(MailboxRole::is_synced_in_background)
                    || self.active_mailboxes.contains(&mailbox.id)
            })
            .collect())
    }

    async fn with_imap<T>(
        &mut self,
        remote_name: Option<&str>,
        action: impl AsyncFnOnce(&mut ImapConnection) -> Result<T>,
    ) -> Result<T> {
        let mut connection = self.take_connection().await?;
        let result = async {
            if let Some(remote_name) = remote_name {
                connection.ensure_selected(remote_name).await?;
            }
            action(&mut connection).await
        }
        .await;
        self.beat();
        if !matches!(result, Err(Error::Network(_) | Error::Auth)) {
            self.keep_connection(connection);
        }
        result
    }

    /// Inbox messages stored before their sending headers were fetched get their category from
    /// those headers, a few batches per sync.
    async fn reclassify_older_messages(&mut self, mailbox: &Mailbox) -> Result<()> {
        for _ in 0..RECLASSIFY_BATCHES {
            let uids = self
                .store
                .uids_with_unknown_signals(mailbox.id, FETCH_BATCH_SIZE)?;
            if uids.is_empty() {
                break;
            }
            let summaries = self
                .with_imap(Some(&mailbox.remote_name), async |connection| {
                    connection.fetch_summaries(&uids).await
                })
                .await?;
            let messages: Vec<FetchedMessage> =
                summaries.into_iter().map(fetched_message).collect();
            if self
                .store
                .reclassify(&self.account.id, mailbox.id, &uids, &messages)?
            {
                self.events.mailboxes_changed([mailbox.id]);
            }
            self.serve_urgent().await;
        }
        Ok(())
    }

    /// With a `page`, fetches at most that many new messages, newest first, and returns false
    /// when more are left for a later call without one.
    async fn sync_mailbox(
        &mut self,
        mailbox: &Mailbox,
        force: bool,
        page: Option<usize>,
    ) -> Result<bool> {
        let remote_name = mailbox.remote_name.as_str();
        let (status, condstore) = self
            .with_imap(None, async |connection| {
                Ok((
                    connection.status(remote_name).await?,
                    connection.capabilities.condstore,
                ))
            })
            .await?;
        if self
            .store
            .set_mailbox_counts(mailbox.id, status.messages, status.unseen)?
        {
            self.events.mailboxes_changed([mailbox.id]);
        }
        let state = self.store.mailbox_sync_state(mailbox.id)?;
        let mut window_start = if FULL_HISTORY.load(Ordering::Relaxed) {
            0
        } else {
            state
                .sync_since
                .unwrap_or_else(|| now_millis() - SYNC_WINDOW_MS)
        };
        let flags_unchanged = match (condstore, status.highest_modseq) {
            (true, Some(modseq)) => state.highest_modseq == Some(modseq),
            _ => {
                !force
                    && state
                        .synced_at
                        .is_some_and(|at| now_millis() - at < FLAG_RESYNC_INTERVAL_MS)
            }
        };
        let unchanged = state.synced_at.is_some()
            // A wider window (full history turned on) has older mail to fetch.
            && state.sync_since == Some(window_start)
            && status.uid_next.is_some()
            && state.uidvalidity == status.uid_validity
            && state.uidnext == status.uid_next
            && flags_unchanged
            && (status.messages == 0 || !self.store.local_uids(mailbox.id)?.is_empty());
        if unchanged {
            return Ok(true);
        }

        let selected = self
            .with_imap(None, async |connection| {
                connection.select(remote_name).await
            })
            .await?;
        let same_validity =
            state.uidvalidity.is_some() && state.uidvalidity == selected.uid_validity;
        if state.uidvalidity.is_some() && !same_validity {
            self.store
                .remove_uids(mailbox.id, &self.store.local_uids(mailbox.id)?)?;
        }
        let local_uids: HashSet<u32> = self.store.local_uids(mailbox.id)?.into_iter().collect();
        if local_uids.is_empty() && selected.messages > 0 {
            // A quiet mailbox (Sent, Archive) still shows its latest page, however old.
            let first_of_page = selected
                .messages
                .saturating_sub(FETCH_BATCH_SIZE as u32 - 1)
                .max(1);
            let date = self
                .with_imap(Some(remote_name), async |connection| {
                    connection.internal_date(first_of_page).await
                })
                .await?;
            if let Some(date) = date {
                window_start = window_start.min(date - ONE_DAY_MS);
            }
        }
        let server_uids: HashSet<u32> = self
            .with_imap(Some(remote_name), async |connection| {
                connection.search_since(window_start).await
            })
            .await?
            .into_iter()
            .collect();
        let removed: Vec<u32> = local_uids.difference(&server_uids).copied().collect();
        self.store.remove_uids(mailbox.id, &removed)?;
        let held = operations::held_uids(&self.store, &self.account.id, mailbox.id)?;
        let mut new_uids: Vec<u32> = server_uids
            .difference(&local_uids)
            .filter(|uid| !held.contains(uid))
            .copied()
            .collect();
        new_uids.sort_unstable_by(|left, right| right.cmp(left));
        let unfinished = page.is_some_and(|page| new_uids.len() > page);
        if let Some(page) = page {
            new_uids.truncate(page);
        }
        for batch in new_uids.chunks(FETCH_BATCH_SIZE) {
            let summaries = self
                .with_imap(Some(remote_name), async |connection| {
                    connection.fetch_summaries(batch).await
                })
                .await?;
            let messages: Vec<FetchedMessage> = summaries
                .into_iter()
                .filter(|summary| !summary.flags.deleted)
                .map(fetched_message)
                .collect();
            self.store
                .insert_messages(&self.account.id, mailbox.id, &messages)?;
            self.events.mailboxes_changed([mailbox.id]);
            if mailbox.role == Some(MailboxRole::Inbox) {
                self.junk_unsubscribed(mailbox.id, &messages).await?;
            }
            self.serve_urgent().await;
        }
        if unfinished {
            return Ok(false);
        }

        let known_uids: Vec<u32> = local_uids.intersection(&server_uids).copied().collect();
        let changed_since = state.highest_modseq.filter(|_| condstore && same_validity);
        let flag_updates = match changed_since {
            Some(modseq) => {
                self.with_imap(Some(remote_name), async |connection| {
                    connection.fetch_flags("1:*", Some(modseq)).await
                })
                .await?
            }
            None if !known_uids.is_empty() => {
                let set = uid_set(&known_uids);
                self.with_imap(Some(remote_name), async |connection| {
                    connection.fetch_flags(&set, None).await
                })
                .await?
            }
            None => Vec::new(),
        };
        let updates: Vec<_> = flag_updates
            .iter()
            .map(|update| (update.uid, update.flags))
            .collect();
        let local_changes_pending = self.store.has_pending_operations(&self.account.id)?;
        // New messages were announced batch by batch; the rest only when it changed something, as
        // each announcement makes the app reload what it shows.
        let mut changed = !removed.is_empty();
        if !local_changes_pending {
            changed |= self.store.update_flags(mailbox.id, &updates)?;
            changed |= self.store.clear_unconfirmed_links(mailbox.id)?;
        }
        self.store.save_mailbox_sync_state(
            mailbox.id,
            &MailboxSyncState {
                uidvalidity: selected.uid_validity,
                uidnext: status.uid_next.max(selected.uid_next),
                highest_modseq: if local_changes_pending {
                    state.highest_modseq.filter(|_| same_validity)
                } else {
                    selected.highest_modseq.or(status.highest_modseq)
                },
                sync_since: Some(window_start),
                synced_at: (!local_changes_pending).then(now_millis),
            },
        )?;
        if changed {
            self.events.mailboxes_changed([mailbox.id]);
        }
        Ok(true)
    }

    async fn fetch_raw(&mut self, email_id: i64) -> Result<Vec<u8>> {
        if let Some(raw) = self.store.raw(email_id)? {
            return Ok(raw);
        }
        let (remote_name, uid) = self.store.fetch_location(email_id)?;
        self.with_imap(Some(&remote_name), async |connection| {
            connection.fetch_raw(uid).await
        })
        .await
    }

    async fn fetch_body(&mut self, email_id: i64) -> Result<RenderedBody> {
        if let Some(body) = self.store.body(email_id)? {
            return Ok(body);
        }
        let body = mail_mime::render(&self.fetch_raw(email_id).await?)?;
        self.store.save_body(email_id, &body)?;
        Ok(body)
    }

    async fn save_attachment(
        &mut self,
        email_id: i64,
        index: u32,
        directory: PathBuf,
    ) -> Result<String> {
        let raw = self.fetch_raw(email_id).await?;
        let (filename, bytes) = mail_mime::attachment(&raw, index).ok_or(Error::NotFound)?;
        let safe_name: String = filename
            .chars()
            .map(|character| {
                if matches!(character, '/' | '\\' | '\0') {
                    '_'
                } else {
                    character
                }
            })
            .collect();
        let target = directory
            .join(format!("{email_id}-{index}"))
            .join(safe_name);
        let parent = target.parent().ok_or(Error::NotFound)?;
        std::fs::create_dir_all(parent).map_err(|error| Error::Storage(error.to_string()))?;
        std::fs::write(&target, bytes).map_err(|error| Error::Storage(error.to_string()))?;
        Ok(target.to_string_lossy().into_owned())
    }

    pub async fn drain_operations(&mut self) -> Result<()> {
        if !self.has_secret() {
            return Ok(());
        }
        let mut changed_mailboxes = HashSet::new();
        for pending in self.store.due_operations(&self.account.id, now_millis())? {
            let Some(payload) = self.store.begin_operation(pending.id)? else {
                continue;
            };
            let Ok(operation) = serde_json::from_str::<Operation>(&payload) else {
                self.store
                    .fail_operation(pending.id, "unreadable operation")?;
                continue;
            };
            let result = self.execute(&operation, &mut changed_mailboxes).await;
            // A long queue (bulk moves) must not hold up a body, an attachment or a new folder.
            self.serve_urgent_between_operations().await;
            match result {
                Ok(()) => self.store.complete_operation(pending.id)?,
                Err(error @ (Error::Network(_) | Error::Auth)) => {
                    let attempts = pending.attempts + 1;
                    self.store.postpone_operation(
                        pending.id,
                        attempts,
                        now_millis() + operations::backoff_ms(attempts),
                        &error.to_string(),
                    )?;
                    return Err(error);
                }
                Err(error) => {
                    let attempts = pending.attempts + 1;
                    if attempts >= MAX_ATTEMPTS
                        || matches!(
                            error,
                            Error::Server(_) | Error::InvalidInput(_) | Error::NotFound
                        )
                    {
                        self.store.fail_operation(pending.id, &error.to_string())?;
                        self.events.emit(CoreEvent::OpFailed {
                            account_id: self.account.id.clone(),
                            message: error.to_string(),
                        });
                    } else {
                        self.store.postpone_operation(
                            pending.id,
                            attempts,
                            now_millis() + operations::backoff_ms(attempts),
                            &error.to_string(),
                        )?;
                    }
                }
            }
        }
        if !changed_mailboxes.is_empty() {
            for mailbox_id in &changed_mailboxes {
                if let Ok(mut state) = self.store.mailbox_sync_state(*mailbox_id) {
                    state.synced_at = None;
                    self.store.save_mailbox_sync_state(*mailbox_id, &state)?;
                }
            }
        }
        Ok(())
    }

    /// Fills in the UID of messages whose last move reached the server before their new
    /// mailbox was synced, by looking them up by Message-ID. Messages no longer there are dropped.
    async fn locate_on_server(&mut self, sources: &[Source]) -> Result<Vec<Source>> {
        let mut located = Vec::with_capacity(sources.len());
        let mut claimed: HashSet<(i64, u32)> = sources
            .iter()
            .filter_map(|source| source.uid.map(|uid| (source.mailbox_id, uid)))
            .collect();
        for source in sources {
            if source.uid.is_some() {
                located.push(*source);
                continue;
            }
            let Some(message_id) = self.store.email_message_id(source.email_id)? else {
                continue;
            };
            let remote_name = self.store.mailbox(source.mailbox_id)?.remote_name;
            let uids = self
                .with_imap(Some(&remote_name), async |connection| {
                    connection.search_message_id(&message_id).await
                })
                .await?;
            if let Some(uid) = newest_unclaimed(source.mailbox_id, uids, &mut claimed) {
                located.push(Source {
                    uid: Some(uid),
                    ..*source
                });
            }
        }
        Ok(located)
    }

    async fn execute(
        &mut self,
        operation: &Operation,
        changed_mailboxes: &mut HashSet<i64>,
    ) -> Result<()> {
        match operation {
            Operation::SetKeywords {
                email_ids,
                add,
                remove,
            } => {
                let locations = self.store.locations(email_ids)?;
                let sources: Vec<Source> = locations.into_iter().map(Source::from).collect();
                for (mailbox_id, uids) in group_by_mailbox(&sources) {
                    let remote_name = self.store.mailbox(mailbox_id)?.remote_name;
                    let added: Vec<&str> = add.iter().map(|keyword| keyword.imap_flag()).collect();
                    let removed: Vec<&str> =
                        remove.iter().map(|keyword| keyword.imap_flag()).collect();
                    self.with_imap(Some(&remote_name), async |connection| {
                        if !added.is_empty() {
                            connection.store_flags(&uids, true, &added).await?;
                        }
                        if !removed.is_empty() {
                            connection.store_flags(&uids, false, &removed).await?;
                        }
                        Ok(())
                    })
                    .await?;
                    changed_mailboxes.insert(mailbox_id);
                }
                Ok(())
            }
            Operation::Move {
                sources,
                target_mailbox_id,
            } => {
                let target = self.store.mailbox(*target_mailbox_id)?.remote_name;
                let sources = self.locate_on_server(sources).await?;
                for (mailbox_id, uids) in group_by_mailbox(&sources) {
                    let remote_name = self.store.mailbox(mailbox_id)?.remote_name;
                    self.with_imap(Some(&remote_name), async |connection| {
                        connection.move_messages(&uids, &target).await
                    })
                    .await?;
                    changed_mailboxes.insert(mailbox_id);
                }
                changed_mailboxes.insert(*target_mailbox_id);
                Ok(())
            }
            Operation::Delete { sources } => {
                let sources = self.locate_on_server(sources).await?;
                for (mailbox_id, uids) in group_by_mailbox(&sources) {
                    let remote_name = self.store.mailbox(mailbox_id)?.remote_name;
                    self.with_imap(Some(&remote_name), async |connection| {
                        connection.delete_messages(&uids).await
                    })
                    .await?;
                    changed_mailboxes.insert(mailbox_id);
                }
                Ok(())
            }
            Operation::Send {
                raw,
                envelope_from,
                recipients,
            } => {
                let secret = self
                    .secret
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
                    .ok_or(Error::Auth)?;
                proto_smtp::send(
                    &self.account.smtp,
                    &self.account.username,
                    &secret,
                    envelope_from,
                    recipients,
                    raw.as_bytes(),
                )
                .await?;
                if self.account.is_pop3() || !self.account.is_gmail() {
                    operations::enqueue(
                        &self.store,
                        &self.account.id,
                        &Operation::AppendSent { raw: raw.clone() },
                    )?;
                }
                Ok(())
            }
            Operation::AppendSent { raw } => {
                let Some(sent) = self
                    .store
                    .mailbox_by_role(&self.account.id, MailboxRole::Sent)?
                else {
                    return Ok(());
                };
                if self.account.is_pop3() {
                    self.store_local(sent.id, raw.as_bytes(), true, None)?;
                    self.events.mailboxes_changed([sent.id]);
                    return Ok(());
                }
                self.with_imap(None, async |connection| {
                    connection.append(&sent.remote_name, raw.as_bytes()).await
                })
                .await?;
                changed_mailboxes.insert(sent.id);
                Ok(())
            }
        }
    }
}

/// The folders of a POP3 account, which exist only on this device: the standard ones, and
/// those the user made (kept, with their mail, when the list is rebuilt).
pub(crate) fn pop3_mailboxes(store: &Store, account_id: &str) -> Result<Vec<RemoteMailbox>> {
    let made = store
        .list_mailboxes(Some(account_id))?
        .into_iter()
        .filter(|mailbox| mailbox.role.is_none())
        .map(|mailbox| RemoteMailbox {
            remote_name: mailbox.remote_name,
            name: mailbox.name,
            depth: mailbox.depth,
            role: None,
            selectable: true,
        });
    Ok([
        ("INBOX", "Inbox", MailboxRole::Inbox),
        ("Sent", "Sent", MailboxRole::Sent),
        ("Drafts", "Drafts", MailboxRole::Drafts),
        ("Archive", "Archive", MailboxRole::Archive),
        ("Junk", "Junk", MailboxRole::Junk),
        ("Trash", "Trash", MailboxRole::Trash),
    ]
    .into_iter()
    .map(|(remote_name, name, role)| RemoteMailbox {
        remote_name: remote_name.into(),
        name: name.into(),
        depth: 0,
        role: Some(role),
        selectable: true,
    })
    .chain(made)
    .collect())
}

fn fetched_message(summary: proto_imap::FetchedSummary) -> FetchedMessage {
    FetchedMessage {
        uid: summary.uid,
        flags: summary.flags,
        internal_date: summary.internal_date,
        size: summary.size,
        headers: mail_mime::parse_summary(&summary.header, &summary.text),
    }
}

/// A connection the server closed half-way answers a FETCH with nothing, then fails on the next
/// write: what the user is waiting for gets one more try on a new connection.
fn retry_on_new_connection<T>(result: &Result<T>) -> bool {
    matches!(result, Err(Error::NotFound | Error::Network(_)))
}

/// The newest of `found` that no other copy in the mailbox took yet, claimed for this copy.
fn newest_unclaimed(
    mailbox_id: i64,
    found: Vec<u32>,
    claimed: &mut HashSet<(i64, u32)>,
) -> Option<u32> {
    let uid = found
        .into_iter()
        .filter(|uid| !claimed.contains(&(mailbox_id, *uid)))
        .max()?;
    claimed.insert((mailbox_id, uid));
    Some(uid)
}

fn group_by_mailbox(sources: &[Source]) -> BTreeMap<i64, Vec<u32>> {
    let mut groups: BTreeMap<i64, Vec<u32>> = BTreeMap::new();
    for source in sources {
        if let Some(uid) = source.uid {
            groups.entry(source.mailbox_id).or_default().push(uid);
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_copies_of_a_message_take_different_uids() {
        let mut claimed = HashSet::from([(1, 9)]);
        assert_eq!(newest_unclaimed(1, vec![4, 9], &mut claimed), Some(4));
        assert_eq!(newest_unclaimed(1, vec![4, 9], &mut claimed), None);
        assert_eq!(newest_unclaimed(2, vec![4, 9], &mut claimed), Some(9));
    }
}
