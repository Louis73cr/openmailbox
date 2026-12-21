//! Lists the user left: a sender that keeps writing after it goes to Junk.

use mail_model::Result;
use rusqlite::{OptionalExtension, params};

use crate::{StorageResult, Store};

impl Store {
    /// The user left the list of `email_id`'s sender at `now` (ms).
    pub fn record_unsubscribe(&self, email_id: i64, now: i64) -> Result<()> {
        self.write(|transaction| {
            transaction
                .execute(
                    "INSERT INTO unsubscribed_sender (account_id, email, since)
                     SELECT account_id, sender, ?2 FROM email WHERE id = ?1 AND sender IS NOT NULL
                     ON CONFLICT (account_id, email) DO UPDATE SET since = excluded.since",
                    params![email_id, now],
                )
                .storage()
                .map(drop)
        })
    }

    /// `(since, received_at)` when the user left the list of `email_id`'s sender.
    pub fn unsubscribe_of(&self, email_id: i64) -> Result<Option<(i64, i64)>> {
        self.read()
            .query_row(
                "SELECT u.since, e.received_at FROM email e
                 JOIN unsubscribed_sender u ON u.account_id = e.account_id AND u.email = e.sender
                 WHERE e.id = ?1",
                [email_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .storage()
    }

    /// Every sender whose list the user left, `(account_id, email, since)`, the latest first.
    pub fn blocked_senders(&self) -> Result<Vec<(String, String, i64)>> {
        let connection = self.read();
        let mut statement = connection
            .prepare_cached("SELECT account_id, email, since FROM unsubscribed_sender ORDER BY since DESC")
            .storage()?;
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .storage()?
            .collect::<rusqlite::Result<_>>()
            .storage()
    }

    /// `email` reaches `account_id`'s inbox again.
    pub fn unblock_sender(&self, account_id: &str, email: &str) -> Result<()> {
        self.write(|transaction| {
            transaction
                .execute("DELETE FROM unsubscribed_sender WHERE account_id = ?1 AND email = ?2", params![account_id, email])
                .storage()
                .map(drop)
        })
    }

    /// Lets `email_id`'s sender reach the inbox again.
    pub fn forget_unsubscribe(&self, email_id: i64) -> Result<()> {
        self.write(|transaction| {
            transaction
                .execute(
                    "DELETE FROM unsubscribed_sender WHERE (account_id, email) =
                     (SELECT account_id, sender FROM email WHERE id = ?1)",
                    [email_id],
                )
                .storage()
                .map(drop)
        })
    }

    /// The messages among `uids` of `mailbox_id` sent after the user left their sender's list.
    pub fn unsubscribed_arrivals(&self, mailbox_id: i64, uids: &[u32]) -> Result<Vec<i64>> {
        let connection = self.read();
        let mut statement = connection
            .prepare_cached(
                "SELECT e.id FROM email_mailbox m
                 JOIN email e ON e.id = m.email_id
                 JOIN unsubscribed_sender u ON u.account_id = e.account_id AND u.email = e.sender
                 WHERE m.mailbox_id = ?1 AND m.uid = ?2 AND e.received_at > u.since",
            )
            .storage()?;
        let mut found = vec![];
        for uid in uids {
            let id: Option<i64> = statement.query_row(params![mailbox_id, uid], |row| row.get(0)).optional().storage()?;
            found.extend(id);
        }
        Ok(found)
    }
}

/// A sender that writes to lists (`List-Unsubscribe`, `List-Id` or bulk), over every folder.
#[derive(Debug, Clone, PartialEq)]
pub struct Subscription {
    pub account_id: String,
    pub sender: String,
    pub count: u32,
    pub last_received_at: i64,
    /// RFC 8058 one-click unsubscription offered.
    pub one_click: bool,
    /// The newest message: what an unsubscription uses.
    pub email_id: i64,
    pub thread_id: i64,
    pub mailbox_id: i64,
    /// When the user left this list, if they did.
    pub unsubscribed_since: Option<i64>,
}

/// How many conversations a sender has in a folder, with some of their subjects.
#[derive(Debug, Clone, PartialEq)]
pub struct SenderCount {
    pub sender: String,
    pub threads: u32,
    pub subjects: Vec<String>,
}

impl Store {
    /// The lists the user gets mail from, the biggest first.
    pub fn subscriptions(&self, account_id: Option<&str>, limit: u32) -> Result<Vec<Subscription>> {
        let connection = self.read();
        let mut statement = connection
            .prepare_cached(
                // SQLite takes the bare columns (e.id, …) from the row holding max(received_at).
                "SELECT e.account_id, e.sender, count(*) AS n, max(e.received_at), e.id, e.thread_id,
                        (SELECT mailbox_id FROM email_mailbox WHERE email_id = e.id LIMIT 1),
                        sum((e.signals >> 3) & 1) > 0,
                        (SELECT since FROM unsubscribed_sender u WHERE u.account_id = e.account_id AND u.email = e.sender)
                 FROM email e
                 WHERE e.signals & 1 AND e.sender IS NOT NULL AND (?1 IS NULL OR e.account_id = ?1)
                 GROUP BY e.account_id, e.sender
                 ORDER BY n DESC LIMIT ?2",
            )
            .storage()?;
        statement
            .query_map(params![account_id, limit], |row| {
                Ok(Subscription {
                    account_id: row.get(0)?,
                    sender: row.get(1)?,
                    count: row.get(2)?,
                    last_received_at: row.get(3)?,
                    email_id: row.get(4)?,
                    thread_id: row.get(5)?,
                    mailbox_id: row.get::<_, Option<i64>>(6)?.unwrap_or_default(),
                    one_click: row.get(7)?,
                    unsubscribed_since: row.get(8)?,
                })
            })
            .storage()?
            .collect::<rusqlite::Result<_>>()
            .storage()
    }

    /// The senders of a folder by number of conversations, with up to 3 subjects each.
    pub fn top_senders(&self, mailbox_id: i64, limit: u32) -> Result<Vec<SenderCount>> {
        let connection = self.read();
        let mut statement = connection
            .prepare_cached(
                "SELECT e.sender, count(DISTINCT e.thread_id) AS n FROM email_mailbox m
                 JOIN email e ON e.id = m.email_id
                 WHERE m.mailbox_id = ?1 AND e.sender IS NOT NULL
                 GROUP BY e.sender ORDER BY n DESC LIMIT ?2",
            )
            .storage()?;
        let counts: Vec<(String, u32)> = statement
            .query_map(params![mailbox_id, limit], |row| Ok((row.get(0)?, row.get(1)?)))
            .storage()?
            .collect::<rusqlite::Result<_>>()
            .storage()?;
        let mut subjects = connection
            .prepare_cached(
                "SELECT DISTINCT e.subject FROM email_mailbox m JOIN email e ON e.id = m.email_id
                 WHERE m.mailbox_id = ?1 AND e.sender = ?2 AND e.subject IS NOT NULL
                 ORDER BY e.received_at DESC LIMIT 3",
            )
            .storage()?;
        counts
            .into_iter()
            .map(|(sender, threads)| {
                let subjects = subjects
                    .query_map(params![mailbox_id, sender], |row| row.get(0))
                    .storage()?
                    .collect::<rusqlite::Result<_>>()
                    .storage()?;
                Ok(SenderCount { sender, threads, subjects })
            })
            .collect()
    }

    /// The conversations of a folder with a message from `sender` (exact address, any case).
    pub fn sender_threads(&self, mailbox_id: i64, sender: &str) -> Result<Vec<i64>> {
        let connection = self.read();
        let mut statement = connection
            .prepare_cached(
                "SELECT DISTINCT e.thread_id FROM email_mailbox m JOIN email e ON e.id = m.email_id
                 WHERE m.mailbox_id = ?1 AND e.sender = lower(?2)",
            )
            .storage()?;
        statement
            .query_map(params![mailbox_id, sender.trim()], |row| row.get(0))
            .storage()?
            .collect::<rusqlite::Result<_>>()
            .storage()
    }
}
