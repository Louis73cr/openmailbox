use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use mail_sync::Engine;
/// Rust callers (mail-web): every account syncs its whole history, not the last 30 days.
pub use mail_sync::set_full_history;

pub mod device_sync;
mod local_vault;

uniffi::setup_scaffolding!();

#[derive(Debug, thiserror::Error, uniffi::Error)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(tag = "tag", content = "inner", rename_all_fields = "camelCase")
)]
pub enum CoreError {
    #[error("network: {message}")]
    Network { message: String },
    #[error("authentication failed")]
    Auth,
    #[error("server: {message}")]
    Server { message: String },
    #[error("storage: {message}")]
    Storage { message: String },
    #[error("not found")]
    NotFound,
    #[error("invalid input: {message}")]
    InvalidInput { message: String },
}

impl From<mail_model::Error> for CoreError {
    fn from(error: mail_model::Error) -> CoreError {
        use mail_model::Error;
        match error {
            Error::Network(message) => CoreError::Network { message },
            Error::Auth => CoreError::Auth,
            Error::Server(message) => CoreError::Server { message },
            Error::Storage(message) => CoreError::Storage { message },
            Error::NotFound => CoreError::NotFound,
            Error::InvalidInput(message) => CoreError::InvalidInput { message },
        }
    }
}

type CoreResult<T> = Result<T, CoreError>;

fn parse_id(value: &str) -> CoreResult<i64> {
    value.parse().map_err(|_| CoreError::InvalidInput {
        message: format!("invalid id: {value}"),
    })
}

fn parse_ids(values: &[String]) -> CoreResult<Vec<i64>> {
    values.iter().map(|value| parse_id(value)).collect()
}

#[derive(Debug, Clone, Copy, uniffi::Enum)]
#[cfg_attr(
    feature = "serde",
    derive(serde_repr::Serialize_repr, serde_repr::Deserialize_repr)
)]
#[repr(u8)]
pub enum Security {
    Tls,
    StartTls,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct ServerEndpoint {
    pub host: String,
    pub port: u16,
    pub security: Security,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct ServerConfig {
    pub imap: ServerEndpoint,
    /// The provider's POP3 server, when known.
    pub pop3: Option<ServerEndpoint>,
    pub smtp: ServerEndpoint,
    pub username: String,
}

/// Set on an account that receives mail with POP3 (from the server given as `imap`) instead of
/// IMAP: the inbox is downloaded, every other folder exists only on the device.
#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct Pop3Options {
    /// Keep the messages on the server after downloading them, rather than deleting them there.
    pub leave_on_server: bool,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct AccountConfig {
    pub email: String,
    pub display_name: String,
    pub username: String,
    pub imap: ServerEndpoint,
    pub smtp: ServerEndpoint,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct Account {
    pub id: String,
    pub email: String,
    pub display_name: String,
    pub username: String,
    pub imap: ServerEndpoint,
    pub smtp: ServerEndpoint,
    pub color: u32,
    #[cfg_attr(feature = "serde", serde(default))]
    pub pop3: Option<Pop3Options>,
}

#[derive(Debug, Clone, Copy, uniffi::Enum)]
#[cfg_attr(
    feature = "serde",
    derive(serde_repr::Serialize_repr, serde_repr::Deserialize_repr)
)]
#[repr(u8)]
pub enum MailboxRole {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Junk,
    Archive,
    All,
    Flagged,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct Mailbox {
    pub id: String,
    pub account_id: String,
    pub name: String,
    pub depth: u32,
    pub parent_id: Option<String>,
    pub role: Option<MailboxRole>,
    pub selectable: bool,
    pub total_count: u32,
    pub unread_count: u32,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct Address {
    pub name: Option<String>,
    pub email: String,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct EmailSummary {
    pub id: String,
    pub account_id: String,
    pub thread_id: String,
    pub subject: Option<String>,
    pub from: Vec<Address>,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub preview: Option<String>,
    pub received_at: f64,
    pub is_seen: bool,
    pub is_flagged: bool,
    pub is_answered: bool,
    pub has_attachment: bool,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct SearchHit {
    pub email: EmailSummary,
    pub mailbox_id: String,
}

/// Inbox categories, from the most to the least important.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
#[cfg_attr(
    feature = "serde",
    derive(serde_repr::Serialize_repr, serde_repr::Deserialize_repr)
)]
#[repr(u8)]
pub enum Category {
    Primary,
    Transactions,
    Updates,
    Promotions,
}

impl From<mail_model::Category> for Category {
    fn from(category: mail_model::Category) -> Category {
        match category {
            mail_model::Category::Primary => Category::Primary,
            mail_model::Category::Transactions => Category::Transactions,
            mail_model::Category::Updates => Category::Updates,
            mail_model::Category::Promotions => Category::Promotions,
        }
    }
}

impl From<Category> for mail_model::Category {
    fn from(category: Category) -> mail_model::Category {
        match category {
            Category::Primary => mail_model::Category::Primary,
            Category::Transactions => mail_model::Category::Transactions,
            Category::Updates => mail_model::Category::Updates,
            Category::Promotions => mail_model::Category::Promotions,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct ThreadSummary {
    pub key: String,
    pub thread_id: String,
    pub mailbox_id: String,
    pub account_id: String,
    pub latest: EmailSummary,
    pub message_count: u32,
    pub unread_count: u32,
    pub is_flagged: bool,
    pub has_attachment: bool,
    pub last_received_at: f64,
    pub category: Category,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct NewMessage {
    pub mailbox_id: String,
    pub email: EmailSummary,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct ThreadPage {
    pub threads: Vec<ThreadSummary>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct Attachment {
    pub index: u32,
    pub filename: String,
    pub mime_type: String,
    pub size: f64,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct RenderedBody {
    pub html: Option<String>,
    pub text: String,
    pub has_remote_content: bool,
    pub attachments: Vec<Attachment>,
    pub unsubscribe: Option<Unsubscribe>,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct Unsubscribe {
    pub https_url: Option<String>,
    pub mailto: Option<String>,
    pub one_click: bool,
}

/// A list the user gets mail from (see `MailCore::subscriptions`).
#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct Subscription {
    pub account_id: String,
    pub sender: String,
    pub count: u32,
    pub last_received_at: f64,
    pub one_click: bool,
    pub email_id: String,
    pub thread_id: String,
    pub mailbox_id: String,
    pub unsubscribed_since: Option<f64>,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct SenderCount {
    pub sender: String,
    pub threads: u32,
    pub subjects: Vec<String>,
}

/// The user left this sender's list at `since` (ms); `ignored`: this email came after, so the
/// sender did not honour it (it went to Junk).
#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct UnsubscribeStatus {
    pub since: f64,
    pub ignored: bool,
}

#[derive(Debug, Clone, uniffi::Enum)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(tag = "tag", content = "inner", rename_all_fields = "camelCase")
)]
pub enum UnsubscribeOutcome {
    Done,
    OpenInBrowser { url: String },
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct Draft {
    pub account_id: String,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub subject: String,
    pub body_text: String,
    pub body_html: Option<String>,
    pub in_reply_to_email_id: Option<String>,
    pub attachments: Vec<OutgoingAttachment>,
    pub from: Option<Address>,
}

#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct OutgoingAttachment {
    pub path: String,
    pub filename: String,
    pub mime_type: String,
}

#[derive(Debug, Clone, Copy, uniffi::Enum)]
#[cfg_attr(
    feature = "serde",
    derive(serde_repr::Serialize_repr, serde_repr::Deserialize_repr)
)]
#[repr(u8)]
pub enum Keyword {
    Seen,
    Flagged,
    Answered,
}

#[derive(Debug, Clone, uniffi::Enum)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(tag = "tag", content = "inner", rename_all_fields = "camelCase")
)]
pub enum Destination {
    Mailbox { mailbox_id: String },
    Inbox,
    Archive,
    Junk,
    Trash,
}

impl Destination {
    fn into_engine(self) -> CoreResult<mail_sync::Destination> {
        Ok(match self {
            Destination::Mailbox { mailbox_id } => {
                mail_sync::Destination::Mailbox(parse_id(&mailbox_id)?)
            }
            Destination::Inbox => mail_sync::Destination::Inbox,
            Destination::Archive => mail_sync::Destination::Archive,
            Destination::Junk => mail_sync::Destination::Junk,
            Destination::Trash => mail_sync::Destination::Trash,
        })
    }
}

/// A sender whose list the user left: its mail goes to Junk.
#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct BlockedSender {
    pub account_id: String,
    pub email: String,
    pub since: f64,
}

/// A message waiting in the outbox (undo window or scheduled send).
#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct ScheduledSend {
    pub id: String,
    pub account_id: String,
    pub send_at: f64,
    pub recipients: Vec<String>,
    pub subject: Option<String>,
}

/// Where a move left the messages; `target_mailbox_id` is absent when they were deleted for good.
#[derive(Debug, Clone, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct Relocation {
    pub email_ids: Vec<String>,
    pub target_mailbox_id: Option<String>,
}

impl From<mail_sync::Relocation> for Relocation {
    fn from(relocation: mail_sync::Relocation) -> Self {
        Self {
            email_ids: relocation.email_ids.iter().map(i64::to_string).collect(),
            target_mailbox_id: relocation.target_mailbox_id.map(|id| id.to_string()),
        }
    }
}

#[derive(Debug, Clone, uniffi::Enum)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(tag = "tag", content = "inner", rename_all_fields = "camelCase")
)]
pub enum ThreadScope {
    Unified,
    Mailbox { mailbox_id: String },
}

#[derive(Debug, Clone, Default, uniffi::Record)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct ThreadFilter {
    pub unread: bool,
    pub flagged: bool,
    pub to_me: bool,
    pub cc_me: bool,
    pub with_attachment: bool,
    pub since: Option<f64>,
    pub account_ids: Vec<String>,
    pub keep_thread_ids: Vec<String>,
}

impl TryFrom<ThreadFilter> for mail_model::ThreadFilter {
    type Error = CoreError;

    fn try_from(filter: ThreadFilter) -> CoreResult<Self> {
        Ok(Self {
            unread: filter.unread,
            flagged: filter.flagged,
            to_me: filter.to_me,
            cc_me: filter.cc_me,
            with_attachment: filter.with_attachment,
            since: filter.since.map(|since| since as i64),
            account_ids: filter.account_ids,
            keep_thread_ids: parse_ids(&filter.keep_thread_ids)?,
        })
    }
}

#[derive(Debug, Clone, Copy, uniffi::Enum)]
#[cfg_attr(
    feature = "serde",
    derive(serde_repr::Serialize_repr, serde_repr::Deserialize_repr)
)]
#[repr(u8)]
pub enum SyncErrorKind {
    Network,
    Auth,
    Server,
}

#[derive(Debug, Clone, uniffi::Enum)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(tag = "tag", content = "inner", rename_all_fields = "camelCase")
)]
pub enum SyncStatus {
    Idle {
        last_synced_at: Option<f64>,
    },
    Syncing,
    Failed {
        kind: SyncErrorKind,
        message: String,
    },
    Offline,
}

#[derive(Debug, Clone, uniffi::Enum)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(tag = "tag", content = "inner", rename_all_fields = "camelCase")
)]
pub enum CoreEvent {
    MailboxesChanged {
        mailbox_ids: Vec<String>,
    },
    AccountsChanged,
    SyncState {
        account_id: String,
        status: SyncStatus,
    },
    AuthRequired {
        account_id: String,
    },
    OpFailed {
        account_id: String,
        message: String,
    },
}

#[uniffi::export(with_foreign)]
pub trait EventListener: Send + Sync {
    fn on_event(&self, event: CoreEvent);
}

impl From<mail_model::Security> for Security {
    fn from(security: mail_model::Security) -> Security {
        match security {
            mail_model::Security::Tls => Security::Tls,
            mail_model::Security::StartTls => Security::StartTls,
        }
    }
}

impl From<Security> for mail_model::Security {
    fn from(security: Security) -> mail_model::Security {
        match security {
            Security::Tls => mail_model::Security::Tls,
            Security::StartTls => mail_model::Security::StartTls,
        }
    }
}

impl From<mail_model::ServerEndpoint> for ServerEndpoint {
    fn from(endpoint: mail_model::ServerEndpoint) -> ServerEndpoint {
        ServerEndpoint {
            host: endpoint.host,
            port: endpoint.port,
            security: endpoint.security.into(),
        }
    }
}

impl From<ServerEndpoint> for mail_model::ServerEndpoint {
    fn from(endpoint: ServerEndpoint) -> mail_model::ServerEndpoint {
        mail_model::ServerEndpoint {
            host: endpoint.host,
            port: endpoint.port,
            security: endpoint.security.into(),
        }
    }
}

impl From<mail_model::Account> for Account {
    fn from(account: mail_model::Account) -> Account {
        Account {
            id: account.id,
            email: account.email,
            display_name: account.display_name,
            username: account.username,
            imap: account.imap.into(),
            smtp: account.smtp.into(),
            color: account.color,
            pop3: match account.receiving {
                mail_model::Receiving::Imap => None,
                mail_model::Receiving::Pop3 { leave_on_server } => Some(Pop3Options { leave_on_server }),
            },
        }
    }
}

impl From<mail_model::MailboxRole> for MailboxRole {
    fn from(role: mail_model::MailboxRole) -> MailboxRole {
        use mail_model::MailboxRole as Role;
        match role {
            Role::Inbox => MailboxRole::Inbox,
            Role::Sent => MailboxRole::Sent,
            Role::Drafts => MailboxRole::Drafts,
            Role::Trash => MailboxRole::Trash,
            Role::Junk => MailboxRole::Junk,
            Role::Archive => MailboxRole::Archive,
            Role::All => MailboxRole::All,
            Role::Flagged => MailboxRole::Flagged,
        }
    }
}

impl From<mail_model::Mailbox> for Mailbox {
    fn from(mailbox: mail_model::Mailbox) -> Mailbox {
        Mailbox {
            id: mailbox.id.to_string(),
            account_id: mailbox.account_id,
            name: mailbox.name,
            depth: mailbox.depth,
            parent_id: mailbox.parent_id.map(|id| id.to_string()),
            role: mailbox.role.map(Into::into),
            selectable: mailbox.selectable,
            total_count: mailbox.total_count,
            unread_count: mailbox.unread_count,
        }
    }
}

impl From<mail_model::Address> for Address {
    fn from(address: mail_model::Address) -> Address {
        Address {
            name: address.name,
            email: address.email,
        }
    }
}

impl From<Address> for mail_model::Address {
    fn from(address: Address) -> mail_model::Address {
        mail_model::Address {
            name: address.name,
            email: address.email.trim().to_owned(),
        }
    }
}

fn convert_all<From, To: std::convert::From<From>>(addresses: Vec<From>) -> Vec<To> {
    addresses.into_iter().map(Into::into).collect()
}

impl From<mail_model::EmailSummary> for EmailSummary {
    fn from(email: mail_model::EmailSummary) -> EmailSummary {
        EmailSummary {
            id: email.id.to_string(),
            account_id: email.account_id,
            thread_id: email.thread_id.to_string(),
            subject: email.subject,
            from: convert_all(email.from),
            to: convert_all(email.to),
            cc: convert_all(email.cc),
            preview: email.preview,
            received_at: email.received_at as f64,
            is_seen: email.is_seen,
            is_flagged: email.is_flagged,
            is_answered: email.is_answered,
            has_attachment: email.has_attachment,
        }
    }
}

impl From<mail_model::ThreadSummary> for ThreadSummary {
    fn from(thread: mail_model::ThreadSummary) -> ThreadSummary {
        ThreadSummary {
            key: format!("{}:{}", thread.mailbox_id, thread.thread_id),
            thread_id: thread.thread_id.to_string(),
            mailbox_id: thread.mailbox_id.to_string(),
            account_id: thread.account_id,
            latest: thread.latest.into(),
            message_count: thread.message_count,
            unread_count: thread.unread_count,
            is_flagged: thread.is_flagged,
            has_attachment: thread.has_attachment,
            last_received_at: thread.last_received_at as f64,
            category: thread.category.into(),
        }
    }
}

impl From<mail_model::RenderedBody> for RenderedBody {
    fn from(body: mail_model::RenderedBody) -> RenderedBody {
        RenderedBody {
            html: body.html,
            text: body.text,
            has_remote_content: body.has_remote_content,
            attachments: body
                .attachments
                .into_iter()
                .map(|attachment| Attachment {
                    index: attachment.index,
                    filename: attachment.filename,
                    mime_type: attachment.mime_type,
                    size: attachment.size as f64,
                })
                .collect(),
            unsubscribe: body.unsubscribe.map(|unsubscribe| Unsubscribe {
                https_url: unsubscribe.https_url,
                mailto: unsubscribe.mailto,
                one_click: unsubscribe.one_click,
            }),
        }
    }
}

impl From<Keyword> for mail_model::Keyword {
    fn from(keyword: Keyword) -> mail_model::Keyword {
        match keyword {
            Keyword::Seen => mail_model::Keyword::Seen,
            Keyword::Flagged => mail_model::Keyword::Flagged,
            Keyword::Answered => mail_model::Keyword::Answered,
        }
    }
}

impl From<mail_model::SyncStatus> for SyncStatus {
    fn from(status: mail_model::SyncStatus) -> SyncStatus {
        use mail_model::SyncStatus as Status;
        match status {
            Status::Idle { last_synced_at } => SyncStatus::Idle {
                last_synced_at: last_synced_at.map(|at| at as f64),
            },
            Status::Syncing => SyncStatus::Syncing,
            Status::Failed { kind, message } => SyncStatus::Failed {
                kind: match kind {
                    mail_model::SyncErrorKind::Network => SyncErrorKind::Network,
                    mail_model::SyncErrorKind::Auth => SyncErrorKind::Auth,
                    mail_model::SyncErrorKind::Server => SyncErrorKind::Server,
                },
                message,
            },
            Status::Offline => SyncStatus::Offline,
        }
    }
}

impl From<mail_model::CoreEvent> for CoreEvent {
    fn from(event: mail_model::CoreEvent) -> CoreEvent {
        use mail_model::CoreEvent as Event;
        match event {
            Event::MailboxesChanged { mailbox_ids } => CoreEvent::MailboxesChanged {
                mailbox_ids: mailbox_ids.iter().map(ToString::to_string).collect(),
            },
            Event::AccountsChanged => CoreEvent::AccountsChanged,
            Event::SyncState { account_id, status } => CoreEvent::SyncState {
                account_id,
                status: status.into(),
            },
            Event::AuthRequired { account_id } => CoreEvent::AuthRequired { account_id },
            Event::OpFailed {
                account_id,
                message,
            } => CoreEvent::OpFailed {
                account_id,
                message,
            },
        }
    }
}

fn keywords(values: Vec<Keyword>) -> Vec<mail_model::Keyword> {
    values.into_iter().map(Into::into).collect()
}

/// A JavaScript reload creates a new `MailCore` while the previous one is still alive in the
/// process: reusing it keeps a single sync engine per database.
static OPEN_CORES: LazyLock<Mutex<HashMap<String, Arc<MailCore>>>> =
    LazyLock::new(Default::default);

#[derive(uniffi::Object)]
pub struct MailCore {
    engine: Arc<Engine>,
    runtime: tokio::runtime::Runtime,
}

impl MailCore {
    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Engine) -> mail_model::Result<T> + Send + 'static,
    ) -> CoreResult<T> {
        let engine = self.engine.clone();
        self.runtime
            .spawn_blocking(move || work(&engine))
            .await
            .map_err(|error| CoreError::Storage {
                message: error.to_string(),
            })?
            .map_err(Into::into)
    }

    async fn asynchronous<T: Send + 'static, F>(
        &self,
        work: impl FnOnce(Arc<Engine>) -> F,
    ) -> CoreResult<T>
    where
        F: Future<Output = mail_model::Result<T>> + Send + 'static,
    {
        self.runtime
            .spawn(work(self.engine.clone()))
            .await
            .map_err(|error| CoreError::Network {
                message: error.to_string(),
            })?
            .map_err(Into::into)
    }
}

#[uniffi::export]
impl MailCore {
    #[uniffi::constructor]
    pub fn open(data_directory: String) -> CoreResult<Arc<MailCore>> {
        MailCore::open_encrypted(data_directory, None)
    }

    /// `key`: the 32-byte database key, or `None` for a plaintext database.
    #[uniffi::constructor]
    pub fn open_encrypted(
        data_directory: String,
        key: Option<Vec<u8>>,
    ) -> CoreResult<Arc<MailCore>> {
        let key: Option<[u8; 32]> = match key {
            None => None,
            Some(bytes) => Some(bytes.try_into().map_err(|_| CoreError::Storage {
                message: "the database key must be 32 bytes".into(),
            })?),
        };
        let mut open_cores = OPEN_CORES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(core) = open_cores.get(&data_directory) {
            return Ok(core.clone());
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("mail-core")
            .enable_all()
            .build()
            .map_err(|error| CoreError::Storage {
                message: error.to_string(),
            })?;
        let engine = Engine::open_with_key(
            &PathBuf::from(&data_directory),
            runtime.handle().clone(),
            key.as_ref(),
        )?;
        let core = Arc::new(MailCore { engine, runtime });
        open_cores.insert(data_directory, core.clone());
        Ok(core)
    }

    pub fn subscribe(&self, listener: Arc<dyn EventListener>) {
        self.engine
            .set_event_sink(Arc::new(move |event| listener.on_event(event.into())));
    }

    pub async fn discover(&self, email: String) -> CoreResult<ServerConfig> {
        let config = self
            .asynchronous(async move |engine| engine.discover(&email).await)
            .await?;
        Ok(ServerConfig {
            imap: config.imap.into(),
            pop3: config.pop3.map(Into::into),
            smtp: config.smtp.into(),
            username: config.username,
        })
    }

    /// `pop3`: receive with POP3 rather than IMAP.
    #[uniffi::method(default(pop3))]
    pub async fn add_account(
        &self,
        config: AccountConfig,
        secret: String,
        pop3: Option<Pop3Options>,
    ) -> CoreResult<Account> {
        let config = mail_model::AccountConfig {
            email: config.email,
            display_name: config.display_name,
            username: config.username,
            imap: config.imap.into(),
            smtp: config.smtp.into(),
            receiving: match pop3 {
                None => mail_model::Receiving::Imap,
                Some(options) => mail_model::Receiving::Pop3 {
                    leave_on_server: options.leave_on_server,
                },
            },
        };
        let account = self
            .asynchronous(async move |engine| engine.add_account(config, secret).await)
            .await?;
        Ok(account.into())
    }

    pub fn unlock_account(&self, account_id: String, secret: String) {
        self.engine.unlock_account(&account_id, secret);
    }

    pub async fn update_password(&self, account_id: String, secret: String) -> CoreResult<()> {
        self.asynchronous(async move |engine| engine.update_password(&account_id, secret).await)
            .await
    }

    pub async fn list_accounts(&self) -> CoreResult<Vec<Account>> {
        Ok(convert_all(
            self.blocking(|engine| engine.list_accounts()).await?,
        ))
    }

    pub async fn rename_account(&self, account_id: String, display_name: String) -> CoreResult<()> {
        self.blocking(move |engine| engine.rename_account(&account_id, &display_name))
            .await
    }

    pub async fn remove_account(&self, account_id: String) -> CoreResult<()> {
        self.blocking(move |engine| engine.remove_account(&account_id))
            .await
    }

    pub async fn list_mailboxes(&self, account_id: Option<String>) -> CoreResult<Vec<Mailbox>> {
        Ok(convert_all(
            self.blocking(move |engine| engine.list_mailboxes(account_id.as_deref()))
                .await?,
        ))
    }

    /// `category` keeps the threads of that category only; `None` lists them all.
    pub async fn list_threads(
        &self,
        scope: ThreadScope,
        filter: ThreadFilter,
        category: Option<Category>,
        cursor: Option<String>,
        limit: u32,
    ) -> CoreResult<ThreadPage> {
        let filter = mail_model::ThreadFilter::try_from(filter)?;
        let scope = match scope {
            ThreadScope::Unified => mail_model::ThreadScope::Unified,
            ThreadScope::Mailbox { mailbox_id } => {
                mail_model::ThreadScope::Mailbox(parse_id(&mailbox_id)?)
            }
        };
        let page = self
            .blocking(move |engine| {
                engine.list_threads(
                    scope,
                    &filter,
                    category.map(Into::into),
                    cursor.as_deref(),
                    limit,
                )
            })
            .await?;
        Ok(ThreadPage {
            threads: convert_all(page.threads),
            next_cursor: page.next_cursor,
        })
    }

    pub async fn thread_emails(
        &self,
        thread_id: String,
        context_mailbox_id: Option<String>,
    ) -> CoreResult<Vec<EmailSummary>> {
        let thread_id = parse_id(&thread_id)?;
        let context_mailbox_id = context_mailbox_id.as_deref().map(parse_id).transpose()?;
        Ok(convert_all(
            self.blocking(move |engine| engine.thread_emails(thread_id, context_mailbox_id))
                .await?,
        ))
    }

    /// Syncs the inboxes within `budget_ms` and returns the unread messages not notified yet.
    pub async fn check_new_mail(&self, budget_ms: u32) -> CoreResult<Vec<NewMessage>> {
        let budget = Duration::from_millis(budget_ms.into());
        let found = self
            .asynchronous(async move |engine| engine.check_new_mail(budget).await)
            .await?;
        Ok(found
            .into_iter()
            .map(|message| NewMessage {
                mailbox_id: message.mailbox_id.to_string(),
                email: message.email.into(),
            })
            .collect())
    }

    pub async fn body(&self, email_id: String) -> CoreResult<RenderedBody> {
        let email_id = parse_id(&email_id)?;
        Ok(self
            .asynchronous(async move |engine| engine.body(email_id).await)
            .await?
            .into())
    }

    /// When the user left the list of this email's sender; `None`: never (or let it back).
    pub async fn unsubscribe_status(&self, email_id: String) -> CoreResult<Option<UnsubscribeStatus>> {
        let email_id = parse_id(&email_id)?;
        self.blocking(move |engine| {
            engine.unsubscribe_status(email_id).map(|status| {
                status.map(|(since, received_at)| UnsubscribeStatus {
                    since: since as f64,
                    ignored: received_at > since,
                })
            })
        })
        .await
    }

    /// A new folder of the account, under `parent_mailbox_id` or at the top.
    pub async fn create_folder(&self, account_id: String, name: String, parent_mailbox_id: Option<String>) -> CoreResult<Mailbox> {
        let parent = parent_mailbox_id.as_deref().map(parse_id).transpose()?;
        Ok(self
            .asynchronous(async move |engine| engine.create_folder(&account_id, &name, parent).await)
            .await?
            .into())
    }

    /// The lists the user gets mail from (every folder, Trash included), the biggest first.
    pub async fn subscriptions(&self, account_id: Option<String>, limit: u32) -> CoreResult<Vec<Subscription>> {
        let found = self.blocking(move |engine| engine.subscriptions(account_id.as_deref(), limit)).await?;
        Ok(found
            .into_iter()
            .map(|s| Subscription {
                account_id: s.account_id,
                sender: s.sender,
                count: s.count,
                last_received_at: s.last_received_at as f64,
                one_click: s.one_click,
                email_id: s.email_id.to_string(),
                thread_id: s.thread_id.to_string(),
                mailbox_id: s.mailbox_id.to_string(),
                unsubscribed_since: s.unsubscribed_since.map(|since| since as f64),
            })
            .collect())
    }

    /// The senders of a folder by number of conversations, with a few subjects.
    pub async fn top_senders(&self, mailbox_id: String, limit: u32) -> CoreResult<Vec<SenderCount>> {
        let mailbox_id = parse_id(&mailbox_id)?;
        let found = self.blocking(move |engine| engine.top_senders(mailbox_id, limit)).await?;
        Ok(found.into_iter().map(|s| SenderCount { sender: s.sender, threads: s.threads, subjects: s.subjects }).collect())
    }

    /// The conversations of a folder with a message from this exact address.
    pub async fn sender_threads(&self, mailbox_id: String, sender: String) -> CoreResult<Vec<String>> {
        let mailbox_id = parse_id(&mailbox_id)?;
        let found = self.blocking(move |engine| engine.sender_threads(mailbox_id, &sender)).await?;
        Ok(found.into_iter().map(|id| id.to_string()).collect())
    }

    /// The sender of this email reaches the inbox again.
    /// Senders whose mail goes to Junk since the user left their list, the latest first.
    pub async fn blocked_senders(&self) -> CoreResult<Vec<BlockedSender>> {
        let senders = self.blocking(|engine| engine.blocked_senders()).await?;
        Ok(senders
            .into_iter()
            .map(|(account_id, email, since)| BlockedSender { account_id, email, since: since as f64 })
            .collect())
    }

    /// `email` reaches `account_id`'s inbox again.
    pub async fn unblock_sender(&self, account_id: String, email: String) -> CoreResult<()> {
        self.blocking(move |engine| engine.unblock_sender(&account_id, &email)).await
    }

    pub async fn cancel_unsubscribe(&self, email_id: String) -> CoreResult<()> {
        let email_id = parse_id(&email_id)?;
        self.blocking(move |engine| engine.cancel_unsubscribe(email_id)).await
    }

    pub async fn unsubscribe(&self, email_id: String) -> CoreResult<UnsubscribeOutcome> {
        let email_id = parse_id(&email_id)?;
        self.blocking(move |engine| {
            engine.unsubscribe(email_id).map(|outcome| match outcome {
                mail_model::UnsubscribeOutcome::Done => UnsubscribeOutcome::Done,
                mail_model::UnsubscribeOutcome::OpenInBrowser { url } => {
                    UnsubscribeOutcome::OpenInBrowser { url }
                }
            })
        })
        .await
    }

    pub async fn save_attachment(
        &self,
        email_id: String,
        index: u32,
        directory: String,
    ) -> CoreResult<String> {
        let email_id = parse_id(&email_id)?;
        self.asynchronous(async move |engine| {
            engine
                .save_attachment(email_id, index, PathBuf::from(directory))
                .await
        })
        .await
    }

    pub async fn suggest_addresses(&self, query: String, limit: u32) -> CoreResult<Vec<Address>> {
        self.blocking(move |engine| engine.suggest_addresses(&query, limit).map(convert_all))
            .await
    }

    /// Every mailbox when `mailbox_ids` is empty.
    pub async fn search(
        &self,
        query: String,
        limit: u32,
        mailbox_ids: Vec<String>,
    ) -> CoreResult<Vec<SearchHit>> {
        let mailbox_ids = parse_ids(&mailbox_ids)?;
        let hits = self
            .blocking(move |engine| engine.search(&query, limit, &mailbox_ids))
            .await?;
        Ok(hits
            .into_iter()
            .map(|hit| SearchHit {
                email: hit.email.into(),
                mailbox_id: hit.mailbox_id.to_string(),
            })
            .collect())
    }

    /// Moves every message from `sender`, past and future, to `category`.
    pub async fn set_sender_category(&self, sender: String, category: Category) -> CoreResult<()> {
        self.blocking(move |engine| engine.set_sender_category(&sender, category.into()))
            .await
    }

    pub async fn set_keywords(
        &self,
        email_ids: Vec<String>,
        add: Vec<Keyword>,
        remove: Vec<Keyword>,
    ) -> CoreResult<()> {
        let email_ids = parse_ids(&email_ids)?;
        self.blocking(move |engine| {
            engine.set_keywords(&email_ids, &keywords(add), &keywords(remove))
        })
        .await
    }

    pub async fn set_thread_keywords(
        &self,
        mailbox_id: String,
        thread_id: String,
        add: Vec<Keyword>,
        remove: Vec<Keyword>,
    ) -> CoreResult<()> {
        let (mailbox_id, thread_id) = (parse_id(&mailbox_id)?, parse_id(&thread_id)?);
        self.blocking(move |engine| {
            engine.set_thread_keywords(mailbox_id, thread_id, &keywords(add), &keywords(remove))
        })
        .await
    }

    pub async fn move_thread(
        &self,
        mailbox_id: String,
        thread_id: String,
        destination: Destination,
        hold_ms: u32,
    ) -> CoreResult<Relocation> {
        let (mailbox_id, thread_id) = (parse_id(&mailbox_id)?, parse_id(&thread_id)?);
        let destination = destination.into_engine()?;
        let hold = Duration::from_millis(hold_ms.into());
        self.blocking(move |engine| {
            engine
                .move_thread(mailbox_id, thread_id, destination, hold)
                .map(Relocation::from)
        })
        .await
    }

    pub async fn move_emails(
        &self,
        email_ids: Vec<String>,
        from_mailbox_id: String,
        destination: Destination,
        hold_ms: u32,
    ) -> CoreResult<Relocation> {
        let (email_ids, from_mailbox_id) = (parse_ids(&email_ids)?, parse_id(&from_mailbox_id)?);
        let destination = destination.into_engine()?;
        let hold = Duration::from_millis(hold_ms.into());
        self.blocking(move |engine| {
            engine
                .move_emails(&email_ids, from_mailbox_id, destination, hold)
                .map(Relocation::from)
        })
        .await
    }

    pub async fn send(&self, draft: Draft) -> CoreResult<()> {
        let draft = model_draft(draft)?;
        self.blocking(move |engine| engine.send(draft)).await
    }

    /// Sends no sooner than `send_at_ms` (epoch ms): an undo window or a scheduled send.
    /// Returns the id `cancel_send` takes.
    pub async fn send_later(&self, draft: Draft, send_at_ms: f64) -> CoreResult<String> {
        let draft = model_draft(draft)?;
        let id = self.blocking(move |engine| engine.send_later(draft, send_at_ms as i64)).await?;
        Ok(id.to_string())
    }

    /// `false` when the message is already on its way.
    pub async fn cancel_send(&self, id: String) -> CoreResult<bool> {
        let id = parse_id(&id)?;
        self.blocking(move |engine| engine.cancel_send(id)).await
    }

    pub async fn scheduled_sends(&self) -> CoreResult<Vec<ScheduledSend>> {
        let sends = self.blocking(|engine| engine.scheduled_sends()).await?;
        Ok(sends
            .into_iter()
            .map(|send| ScheduledSend {
                id: send.id.to_string(),
                account_id: send.account_id,
                send_at: send.send_at as f64,
                recipients: send.recipients,
                subject: send.subject,
            })
            .collect())
    }

    pub fn sync_now(&self, account_id: Option<String>) {
        self.engine.sync_now(account_id.as_deref());
    }
}

fn model_draft(draft: Draft) -> CoreResult<mail_model::Draft> {
    Ok(mail_model::Draft {
            account_id: draft.account_id,
            to: convert_all(draft.to),
            cc: convert_all(draft.cc),
            bcc: convert_all(draft.bcc),
            subject: draft.subject,
            body_text: draft.body_text,
            body_html: draft.body_html,
            in_reply_to_email_id: draft
                .in_reply_to_email_id
                .as_deref()
                .map(parse_id)
                .transpose()?,
            attachments: draft
                .attachments
                .into_iter()
                .map(|attachment| mail_model::OutgoingAttachment {
                    path: attachment.path,
                    filename: attachment.filename,
                    mime_type: attachment.mime_type,
                })
                .collect(),
            from: draft.from.map(Into::into),
    })
}

#[uniffi::export]
impl MailCore {

    pub async fn open_mailbox(&self, mailbox_id: String) -> CoreResult<()> {
        let mailbox_id = parse_id(&mailbox_id)?;
        self.blocking(move |engine| engine.open_mailbox(mailbox_id))
            .await
    }

    pub async fn load_older(&self, mailbox_id: String) -> CoreResult<()> {
        let mailbox_id = parse_id(&mailbox_id)?;
        self.blocking(move |engine| engine.load_older(mailbox_id))
            .await
    }

    pub fn on_foreground(&self) {
        self.engine.on_foreground();
    }

    pub fn on_background(&self) {
        self.engine.on_background();
    }
}
