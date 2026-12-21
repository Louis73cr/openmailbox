mod accounts;
mod categories;
mod correspondents;
mod emails;
mod mailboxes;
mod operations;
mod threads;
mod unsubscribed;
pub use unsubscribed::{SenderCount, Subscription};

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use mail_model::{Address, EmailSummary, Error, Result};
use rusqlite::{Connection, Row, Transaction};
use zeroize::Zeroize;

pub use emails::{MessageLocation, ReplyContext};
pub use mailboxes::MailboxSyncState;
pub use operations::{OperationRewrite, PendingOperation, ScheduledOperation};

const MIGRATIONS: &[&str] = &[
    include_str!("migrations/0001_initial.sql"),
    include_str!("migrations/0002_search_by_date.sql"),
    include_str!("migrations/0003_unsubscribe.sql"),
    include_str!("migrations/0004_correspondents.sql"),
    include_str!("migrations/0005_notified_until.sql"),
    include_str!("migrations/0006_categories.sql"),
    include_str!("migrations/0007_unknown_signals.sql"),
    include_str!("migrations/0008_store_settings.sql"),
    include_str!("migrations/0009_stored_signals.sql"),
    include_str!("migrations/0010_render_html_again.sql"),
    include_str!("migrations/0011_pop3.sql"),
    include_str!("migrations/0012_unsubscribed_senders.sql"),
];

pub struct Store {
    writer: Mutex<Connection>,
    reader: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        Store::open_with_key(path, None)
    }

    /// `key` is the raw 32-byte SQLCipher key; `None` keeps the database in plaintext.
    /// A plaintext database opened with a key is first converted (see `encrypt_in_place`).
    pub fn open_with_key(path: &Path, key: Option<&[u8; 32]>) -> Result<Store> {
        if let Some(key) = key {
            encrypt_in_place(path, key)?;
        }
        let writer = open_connection(path, key)?;
        migrate(&writer)?;
        let reader = open_connection(path, key)?;
        Ok(Store {
            writer: Mutex::new(writer),
            reader: Mutex::new(reader),
        })
    }

    fn read(&self) -> MutexGuard<'_, Connection> {
        self.reader
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write<T>(&self, operation: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        let mut connection = self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let transaction = connection.transaction().storage()?;
        let result = operation(&transaction)?;
        transaction.commit().storage()?;
        Ok(result)
    }
}

/// `PRAGMA key` with raw key bytes (Connection::key only exists from rusqlite 0.43).
/// The statement text holds the key, so it is wiped afterwards.
fn apply_key(connection: &Connection, schema: &str, key: &[u8; 32]) -> rusqlite::Result<()> {
    let mut hex: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
    let mut statement = format!("PRAGMA {schema}key = \"x'{hex}'\"");
    hex.zeroize();
    let result = connection.execute_batch(&statement);
    statement.zeroize();
    result
}

fn open_connection(path: &Path, key: Option<&[u8; 32]>) -> Result<Connection> {
    let connection = Connection::open(path).storage()?;
    if let Some(key) = key {
        apply_key(&connection, "", key).storage()?;
        // The key is only checked on first read: fail here with a clear error on a wrong key.
        connection
            .query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
            .map_err(|_| Error::Storage("cannot open the database with this key".into()))?;
    }
    connection
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA busy_timeout = 5000;",
        )
        .storage()?;
    Ok(connection)
}

/// Plaintext database + key -> encrypted copy next to it, verified, then atomically renamed over
/// the original. The plaintext file is untouched until the encrypted copy has been reopened.
fn encrypt_in_place(path: &Path, key: &[u8; 32]) -> Result<()> {
    convert_in_place(path, None, Some(key))
}

/// The reverse of `encrypt_in_place`, for turning local encryption off: same verify-then-swap.
/// A database that is already plaintext is left as is; a wrong key is an error.
pub fn decrypt_in_place(path: &Path, key: &[u8; 32]) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    convert_in_place(path, Some(key), None)
}

/// Copies the database from `from` (key or plaintext) to `to` with `sqlcipher_export`, checks the
/// copy, then renames it over the original.
fn convert_in_place(path: &Path, from: Option<&[u8; 32]>, to: Option<&[u8; 32]>) -> Result<()> {
    let source = Connection::open(path).storage()?;
    if let Some(key) = from {
        apply_key(&source, "", key).storage()?;
    }
    // Already in the target format (read fails) or new (no tables): nothing to convert.
    let tables: i64 =
        match source.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0)) {
            Ok(tables) => tables,
            Err(_) if from.is_some() => {
                drop(source);
                // Plaintext already (an earlier run finished), or the key is wrong.
                return open_connection(path, None)
                    .and_then(|plain| {
                        plain
                            .query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
                            .storage()
                    })
                    .map_err(|_| Error::Storage("cannot open the database with this key".into()));
            }
            Err(_) => return Ok(()),
        };
    if tables == 0 {
        return Ok(());
    }
    let temporary = sidecar(path, ".converting");
    remove_database_files(&temporary);

    let version: i64 = source
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .storage()?;
    source
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .storage()?;
    let exported = (|| -> rusqlite::Result<()> {
        source.execute(
            "ATTACH DATABASE ?1 AS target KEY ''",
            [temporary.to_string_lossy().as_ref()],
        )?;
        if let Some(key) = to {
            apply_key(&source, "target.", key)?;
        }
        source.query_row("SELECT sqlcipher_export('target')", [], |_| Ok(()))?;
        source.pragma_update(Some("target".into()), "user_version", version)?;
        source.execute_batch("DETACH DATABASE target")
    })();
    drop(source);
    let verified = exported.storage().and_then(|()| {
        let copy = open_connection(&temporary, to)?;
        let copy_version: i64 = copy
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .storage()?;
        let check: String = copy
            .query_row("PRAGMA quick_check", [], |row| row.get(0))
            .storage()?;
        let copy_tables: i64 = copy
            .query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
            .storage()?;
        if copy_version != version || check != "ok" || copy_tables != tables {
            return Err(Error::Storage("converted copy failed verification".into()));
        }
        Ok(())
    });
    if let Err(error) = verified {
        remove_database_files(&temporary);
        return Err(error);
    }
    // A leftover WAL in the old format must not be replayed onto the new file.
    let _ = std::fs::remove_file(sidecar(path, "-wal"));
    let _ = std::fs::remove_file(sidecar(path, "-shm"));
    let _ = std::fs::remove_file(sidecar(&temporary, "-wal"));
    let _ = std::fs::remove_file(sidecar(&temporary, "-shm"));
    std::fs::rename(&temporary, path).map_err(|error| Error::Storage(error.to_string()))
}

fn sidecar(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn remove_database_files(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(sidecar(path, suffix));
    }
}

fn migrate(connection: &Connection) -> Result<()> {
    migrate_with(connection, MIGRATIONS)?;
    add_notified_email_id(connection)?;
    categories::classify_again(connection)?;
    emails::refetch_undecoded(connection)
}

fn add_notified_email_id(connection: &Connection) -> Result<()> {
    let present: bool = connection
        .query_row(
            "SELECT count(*) > 0 FROM pragma_table_info('account') WHERE name = 'notified_email_id'",
            [],
            |row| row.get(0),
        )
        .storage()?;
    if !present {
        connection
            .execute_batch(
                "ALTER TABLE account ADD COLUMN notified_email_id INTEGER NOT NULL DEFAULT 0",
            )
            .storage()?;
    }
    Ok(())
}

fn migrate_with(connection: &Connection, migrations: &[&str]) -> Result<()> {
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .storage()?;
    for (index, migration) in migrations.iter().enumerate().skip(version as usize) {
        let transaction = connection.unchecked_transaction().storage()?;
        transaction.execute_batch(migration).storage()?;
        transaction
            .pragma_update(None, "user_version", index as i64 + 1)
            .storage()?;
        transaction.commit().storage()?;
    }
    Ok(())
}

pub(crate) trait StorageResult<T> {
    fn storage(self) -> Result<T>;
}

impl<T> StorageResult<T> for rusqlite::Result<T> {
    fn storage(self) -> Result<T> {
        self.map_err(|error| Error::Storage(error.to_string()))
    }
}

pub(crate) const EMAIL_COLUMNS: &str = "e.id, e.account_id, e.thread_id, e.subject, e.from_json, e.to_json, \
     e.cc_json, e.preview, e.received_at, e.is_seen, e.is_flagged, e.is_answered, e.has_attachment";

pub(crate) fn email_from_row(row: &Row, offset: usize) -> rusqlite::Result<EmailSummary> {
    Ok(EmailSummary {
        id: row.get(offset)?,
        account_id: row.get(offset + 1)?,
        thread_id: row.get(offset + 2)?,
        subject: row.get(offset + 3)?,
        from: addresses_from_json(&row.get::<_, String>(offset + 4)?),
        to: addresses_from_json(&row.get::<_, String>(offset + 5)?),
        cc: addresses_from_json(&row.get::<_, String>(offset + 6)?),
        preview: row.get(offset + 7)?,
        received_at: row.get(offset + 8)?,
        is_seen: row.get(offset + 9)?,
        is_flagged: row.get(offset + 10)?,
        is_answered: row.get(offset + 11)?,
        has_attachment: row.get(offset + 12)?,
    })
}

pub(crate) fn addresses_to_json(addresses: &[Address]) -> String {
    serde_json::to_string(addresses).unwrap_or_else(|_| "[]".to_owned())
}

pub(crate) fn addresses_from_json(json: &str) -> Vec<Address> {
    serde_json::from_str(json).unwrap_or_default()
}

pub(crate) fn placeholders(count: usize) -> String {
    vec!["?"; count].join(",")
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use mail_model::{Account, Security, ServerEndpoint};

    pub fn store() -> (Store, std::path::PathBuf) {
        let directory = std::env::temp_dir().join(format!("mail-store-test-{}", rand_suffix()));
        std::fs::create_dir_all(&directory).unwrap();
        let store = Store::open(&directory.join("mail.db")).unwrap();
        (store, directory)
    }

    fn rand_suffix() -> String {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        format!(
            "{}-{}-{}",
            std::process::id(),
            mail_model::now_millis(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        )
    }

    pub fn account(id: &str) -> Account {
        let endpoint = ServerEndpoint {
            host: "imap.example.com".into(),
            port: 993,
            security: Security::Tls,
        };
        Account {
            id: id.into(),
            email: format!("{id}@example.com"),
            display_name: id.into(),
            username: id.into(),
            imap: endpoint.clone(),
            smtp: endpoint,
            receiving: Default::default(),
            color: 0,
            created_at: 0,
        }
    }
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    #[test]
    fn a_version_one_database_keeps_its_search_index_after_migrating() {
        let directory =
            std::env::temp_dir().join(format!("mail-store-migration-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("mail.db");
        let _ = std::fs::remove_file(&path);
        {
            let connection = Connection::open(&path).unwrap();
            connection.execute_batch(MIGRATIONS[0]).unwrap();
            connection.pragma_update(None, "user_version", 1).unwrap();
            connection
                .execute_batch(
                    r#"INSERT INTO account VALUES ('a', 'a@x.org', 'A', 'a', 'h', 993, 'tls', 'h', 465, 'tls', 0, 0);
                       INSERT INTO mailbox (id, account_id, remote_name, name, role) VALUES (1, 'a', 'INBOX', 'INBOX', 'inbox');
                       INSERT INTO thread (id, account_id, root) VALUES (1, 'a', 'r@x');
                       INSERT INTO email (id, account_id, thread_id, subject, from_json, to_json, cc_json, reply_to_json, received_at)
                         VALUES (7, 'a', 1, 'Facture de novembre', '[{"name":"Inès","email":"ines@x.org"}]', '[]', '[]', '[]', 1000);
                       INSERT INTO email_mailbox VALUES (1, 7, 3);
                       INSERT INTO email_fts (rowid, subject, participants, body) VALUES (7, 'Facture de novembre', 'Inès ines@x.org', NULL);"#,
                )
                .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.search("facture", 10, &[]).unwrap()[0].email.id, 7);
        assert_eq!(store.search("ines", 10, &[]).unwrap().len(), 1);
        store.remove_uids(1, &[3]).unwrap();
        assert!(store.search("facture", 10, &[]).unwrap().is_empty());
        std::fs::remove_dir_all(&directory).ok();
    }
}

#[cfg(test)]
mod cached_html_tests {
    use super::*;

    #[test]
    fn cached_html_bodies_are_rendered_again_after_migrating() {
        let directory =
            std::env::temp_dir().join(format!("mail-store-cached-html-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("mail.db");
        let _ = std::fs::remove_file(&path);
        {
            let connection = Connection::open(&path).unwrap();
            migrate_with(&connection, &MIGRATIONS[..9]).unwrap();
            connection
                .execute_batch(
                    r#"INSERT INTO account (id, email, display_name, username, imap_host, imap_port, imap_security, smtp_host, smtp_port, smtp_security, color, created_at)
                         VALUES ('a', 'a@x.org', 'A', 'a', 'h', 993, 'tls', 'h', 465, 'tls', 0, 0);
                       INSERT INTO thread (id, account_id, root) VALUES (1, 'a', 'r@x');
                       INSERT INTO email (id, account_id, thread_id, from_json, to_json, cc_json, reply_to_json, received_at, body_state)
                         VALUES (7, 'a', 1, '[]', '[]', '[]', '[]', 1000, 2), (8, 'a', 1, '[]', '[]', '[]', '[]', 1000, 2);
                       INSERT INTO email_body (email_id, html, text, attachments_json, has_remote_content)
                         VALUES (7, 'Weekly deals<p>Hello</p>', 'Hello', '[]', 0), (8, NULL, 'Plain', '[]', 0);"#,
                )
                .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert!(store.body(7).unwrap().is_none());
        assert_eq!(store.body(8).unwrap().unwrap().text, "Plain");
        std::fs::remove_dir_all(&directory).ok();
    }
}

#[cfg(test)]
mod search_text_tests {
    use super::*;

    #[test]
    fn text_written_without_spaces_is_indexed_again_once() {
        let directory =
            std::env::temp_dir().join(format!("mail-store-search-text-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("mail.db");
        let _ = std::fs::remove_file(&path);
        {
            let connection = Connection::open(&path).unwrap();
            migrate_with(&connection, MIGRATIONS).unwrap();
            connection
                .execute_batch(
                    r#"INSERT INTO account (id, email, display_name, username, imap_host, imap_port, imap_security, smtp_host, smtp_port, smtp_security, color, created_at)
                         VALUES ('a', 'a@x.org', 'A', 'a', 'h', 993, 'tls', 'h', 465, 'tls', 0, 0);
                       INSERT INTO mailbox (id, account_id, remote_name, name) VALUES (1, 'a', 'INBOX', 'Inbox');
                       INSERT INTO thread (id, account_id, root) VALUES (1, 'a', 'r@x');
                       INSERT INTO email (id, account_id, thread_id, subject, from_json, to_json, cc_json, reply_to_json, received_at, preview, search_key)
                         VALUES (7, 'a', 1, '会議のお知らせ', '[{"name":"山田太郎","email":"y@x.jp"}]', '[]', '[]', '[]', 1000, '明日は10時です', 70),
                                (8, 'a', 1, 'Facture', '[]', '[]', '[]', '[]', 2000, 'Bonjour', 80);
                       INSERT INTO email_mailbox (mailbox_id, email_id, uid) VALUES (1, 7, 7), (1, 8, 8);
                       INSERT INTO email_fts (rowid, subject, participants, body)
                         VALUES (70, '会議のお知らせ', '山田太郎 y@x.jp', '明日は10時です'), (80, 'Facture', '', 'Bonjour');"#,
                )
                .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert!(store.search("お知らせ", 10, &[]).unwrap().is_empty());
        while store.index_text_without_spaces().unwrap() {}
        assert!(!store.index_text_without_spaces().unwrap());
        assert_eq!(store.search("お知らせ", 10, &[]).unwrap()[0].email.id, 7);
        assert_eq!(store.search("太郎", 10, &[]).unwrap()[0].email.id, 7);
        assert_eq!(store.search("10時", 10, &[]).unwrap()[0].email.id, 7);
        assert_eq!(store.search("factu", 10, &[]).unwrap()[0].email.id, 8);
        std::fs::remove_dir_all(&directory).ok();
    }
}

#[cfg(test)]
mod undecoded_tests {
    use super::*;

    #[test]
    fn mail_stored_with_undecoded_charsets_is_fetched_again_once() {
        let directory =
            std::env::temp_dir().join(format!("mail-store-undecoded-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("mail.db");
        let _ = std::fs::remove_file(&path);
        let insert = |connection: &Connection, id: i64, mailbox: i64, subject: &str, from: &str| {
            connection
                .execute(
                    "INSERT INTO email (id, account_id, thread_id, subject, from_json, to_json, cc_json, reply_to_json, received_at)
                       VALUES (?1, 'a', 1, ?2, ?3, '[]', '[]', '[]', 1000);",
                    rusqlite::params![id, subject, from],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO email_mailbox (mailbox_id, email_id, uid) VALUES (?1, ?2, ?2)",
                    [mailbox, id],
                )
                .unwrap();
        };
        {
            let connection = Connection::open(&path).unwrap();
            migrate_with(&connection, MIGRATIONS).unwrap();
            connection
                .execute_batch(
                    r#"INSERT INTO account (id, email, display_name, username, imap_host, imap_port, imap_security, smtp_host, smtp_port, smtp_security, color, created_at)
                         VALUES ('a', 'a@x.org', 'A', 'a', 'h', 993, 'tls', 'h', 465, 'tls', 0, 0);
                       INSERT INTO mailbox (id, account_id, remote_name, name, synced_at)
                         VALUES (1, 'a', 'INBOX', 'Inbox', 5), (2, 'a', 'Sent', 'Sent', 5), (3, 'a', 'Archive', 'Archive', 5);
                       INSERT INTO thread (id, account_id, root) VALUES (1, 'a', 'r@x');"#,
                )
                .unwrap();
            insert(&connection, 7, 1, "\u{1b}$B2q5D\u{1b}(B", "[]");
            insert(
                &connection,
                8,
                2,
                "Hello",
                r#"[{"name":"\u001b$B;3ED\u001b(B","email":"y@x.jp"}]"#,
            );
            insert(&connection, 9, 3, "Caf\u{e9}", "[]");
            insert(&connection, 10, 3, "\u{fffd}\u{fffd}", "[]");
        }
        let store = Store::open(&path).unwrap();
        assert!(store.local_uids(1).unwrap().is_empty());
        assert!(store.local_uids(2).unwrap().is_empty());
        assert_eq!(store.local_uids(3).unwrap(), [9]);
        assert_eq!(store.mailbox_sync_state(1).unwrap().synced_at, None);
        assert_eq!(store.mailbox_sync_state(3).unwrap().synced_at, None);

        drop(store);
        insert(&Connection::open(&path).unwrap(), 11, 1, "\u{fffd}", "[]");
        let store = Store::open(&path).unwrap();
        assert_eq!(store.local_uids(1).unwrap(), [11]);
        std::fs::remove_dir_all(&directory).ok();
    }
}

#[cfg(test)]
mod interrupted_migration_tests {
    use super::*;

    fn user_version(connection: &Connection) -> i64 {
        connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn a_migration_stopped_halfway_runs_again_from_its_start() {
        let connection = Connection::open_in_memory().unwrap();
        let stopped = [
            "CREATE TABLE a (x INTEGER);",
            "ALTER TABLE a ADD COLUMN y INTEGER; SELECT * FROM missing;",
        ];
        assert!(migrate_with(&connection, &stopped).is_err());
        assert_eq!(user_version(&connection), 1);

        let complete = [
            "CREATE TABLE a (x INTEGER);",
            "ALTER TABLE a ADD COLUMN y INTEGER;",
        ];
        migrate_with(&connection, &complete).unwrap();
        assert_eq!(user_version(&connection), 2);
    }
}

#[cfg(test)]
mod early_notified_until_tests {
    use super::*;

    #[test]
    fn a_database_from_the_first_notified_until_migration_gets_the_missing_column() {
        let directory = std::env::temp_dir().join(format!(
            "mail-store-notified-{}-{}",
            std::process::id(),
            mail_model::now_millis()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("mail.db");
        {
            let connection = Connection::open(&path).unwrap();
            for migration in &MIGRATIONS[..4] {
                connection.execute_batch(migration).unwrap();
            }
            connection
                .execute_batch(
                    "ALTER TABLE account ADD COLUMN notified_until INTEGER NOT NULL DEFAULT 0;
                     INSERT INTO account VALUES ('a', 'a@x.org', 'A', 'a', 'h', 993, 'tls', 'h', 465, 'tls', 0, 0, 0);",
                )
                .unwrap();
            connection.pragma_update(None, "user_version", 5).unwrap();
        }

        let store = Store::open(&path).unwrap();

        store.set_notified_until("a", 1_000).unwrap();
        assert_eq!(store.notified_until("a").unwrap(), (1_000, 0));
    }
}

#[cfg(test)]
mod correspondent_migration_tests {
    use super::*;

    #[test]
    fn migration_fills_correspondents_from_existing_mail() {
        let directory = std::env::temp_dir().join(format!(
            "mail-store-correspondents-{}-{}",
            std::process::id(),
            mail_model::now_millis()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("mail.db");
        {
            let connection = Connection::open(&path).unwrap();
            for migration in &MIGRATIONS[..2] {
                connection.execute_batch(migration).unwrap();
            }
            connection.pragma_update(None, "user_version", 2).unwrap();
            connection
                .execute_batch(
                    r#"INSERT INTO account VALUES ('a', 'a@x.org', 'A', 'a', 'h', 993, 'tls', 'h', 465, 'tls', 0, 0);
                       INSERT INTO thread (id, account_id, root) VALUES (1, 'a', 'r@x');
                       INSERT INTO email (id, account_id, thread_id, subject, from_json, to_json, cc_json, reply_to_json, received_at, search_key)
                         VALUES (7, 'a', 1, 'Facture', '[{"name":"Inès","email":"ines@x.org"}]', '[{"name":"A","email":"a@x.org"}]', '[]', '[]', 1000, 1),
                                (8, 'a', 1, 'Re: Facture', '[{"name":"A","email":"a@x.org"}]', '[{"name":"Paul","email":"paul@x.org"}]', '[]', '[]', 2000, 2);"#,
                )
                .unwrap();
        }
        let store = Store::open(&path).unwrap();
        let emails = |query| -> Vec<String> {
            store
                .suggest_addresses(query, 8)
                .unwrap()
                .into_iter()
                .map(|address| address.email)
                .collect()
        };
        assert_eq!(emails("ine"), vec!["ines@x.org"]);
        assert_eq!(emails("paul"), vec!["paul@x.org"]);
        assert!(emails("a@").is_empty());
        std::fs::remove_dir_all(&directory).ok();
    }
}

#[cfg(test)]
mod encryption_tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];

    #[test]
    fn a_plaintext_database_is_encrypted_without_losing_anything() {
        let directory =
            std::env::temp_dir().join(format!("mail-store-encrypt-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("mail.db");
        for suffix in ["", "-wal", "-shm", ".converting"] {
            let _ = std::fs::remove_file(sidecar(&path, suffix));
        }
        {
            let connection = Connection::open(&path).unwrap();
            connection.execute_batch(MIGRATIONS[0]).unwrap();
            connection.pragma_update(None, "user_version", 1).unwrap();
            connection
                .execute_batch(
                    r#"INSERT INTO account VALUES ('a', 'a@x.org', 'A', 'a', 'h', 993, 'tls', 'h', 465, 'tls', 0, 0);
                       INSERT INTO mailbox (id, account_id, remote_name, name, role) VALUES (1, 'a', 'INBOX', 'INBOX', 'inbox');
                       INSERT INTO thread (id, account_id, root) VALUES (1, 'a', 'r@x');
                       INSERT INTO email (id, account_id, thread_id, subject, from_json, to_json, cc_json, reply_to_json, received_at)
                         VALUES (7, 'a', 1, 'Facture de novembre', '[{"name":"Inès","email":"ines@x.org"}]', '[]', '[]', '[]', 1000);
                       INSERT INTO email_mailbox VALUES (1, 7, 3);
                       INSERT INTO email_fts (rowid, subject, participants, body) VALUES (7, 'Facture de novembre', 'Inès ines@x.org', NULL);"#,
                )
                .unwrap();
        }
        // Leave a stale temporary copy from a crashed attempt: it must be replaced.
        std::fs::write(sidecar(&path, ".converting"), b"garbage").unwrap();

        let store = Store::open_with_key(&path, Some(&KEY)).unwrap();
        assert_eq!(store.search("facture", 10, &[]).unwrap()[0].email.id, 7);
        drop(store);

        let bytes = std::fs::read(&path).unwrap();
        assert!(!bytes.starts_with(b"SQLite format 3"));
        assert!(!bytes.windows(7).any(|window| window == b"Facture"));
        assert!(!sidecar(&path, ".converting").exists());

        // Reopening with the key works; no key or a wrong key does not.
        let store = Store::open_with_key(&path, Some(&KEY)).unwrap();
        assert_eq!(store.search("ines", 10, &[]).unwrap().len(), 1);
        drop(store);
        assert!(Store::open(&path).is_err());
        assert!(Store::open_with_key(&path, Some(&[8; 32])).is_err());

        // Turning encryption off: a wrong key fails and changes nothing; the right one decrypts.
        assert!(decrypt_in_place(&path, &[8; 32]).is_err());
        decrypt_in_place(&path, &KEY).unwrap();
        assert!(std::fs::read(&path).unwrap().starts_with(b"SQLite format 3"));
        decrypt_in_place(&path, &KEY).unwrap();
        let store = Store::open(&path).unwrap();
        assert_eq!(store.search("facture", 10, &[]).unwrap()[0].email.id, 7);
        std::fs::remove_dir_all(&directory).ok();
    }
}
