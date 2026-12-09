use std::borrow::Cow;
use std::collections::HashSet;

use mail_model::{
    Address, Category, Error, FetchedMessage, Flags, Keyword, NewMessage, RenderedBody, Result,
    SearchHit, now_millis,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params, params_from_iter};

use crate::categories::category_of;
use crate::correspondents::record_received;
use crate::threads::refresh_threads;
use crate::{
    EMAIL_COLUMNS, StorageResult, Store, addresses_from_json, addresses_to_json, email_from_row,
    placeholders,
};

const INDEXED_BODY_LIMIT: usize = 20_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageLocation {
    pub email_id: i64,
    pub mailbox_id: i64,
    pub uid: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct ReplyContext {
    pub account_id: String,
    pub message_id: Option<String>,
    pub references: Vec<String>,
    pub subject: Option<String>,
    pub from: Vec<Address>,
    pub reply_to: Vec<Address>,
}

impl Store {
    pub fn local_uids(&self, mailbox_id: i64) -> Result<Vec<u32>> {
        let connection = self.read();
        let mut statement = connection
            .prepare_cached(
                "SELECT uid FROM email_mailbox WHERE mailbox_id = ?1 AND uid IS NOT NULL",
            )
            .storage()?;
        statement
            .query_map([mailbox_id], |row| row.get(0))
            .storage()?
            .collect::<rusqlite::Result<_>>()
            .storage()
    }

    pub fn insert_messages(
        &self,
        account_id: &str,
        mailbox_id: i64,
        messages: &[FetchedMessage],
    ) -> Result<()> {
        self.write(|transaction| insert_in(transaction, account_id, mailbox_id, messages).map(drop))
    }

    /// Stores a message that exists only on this device (downloaded with POP3, or the sent copy of
    /// a POP3 account) with its source and body, under the next free uid of the mailbox. `uidl`
    /// records the POP3 message as downloaded in the same transaction, so a message is never
    /// deleted from the server before it is stored, nor stored twice.
    pub fn insert_local_message(
        &self,
        account_id: &str,
        mailbox_id: i64,
        message: &FetchedMessage,
        raw: &[u8],
        body: Option<&RenderedBody>,
        uidl: Option<&str>,
    ) -> Result<i64> {
        self.write(|transaction| {
            let uid: u32 = transaction
                .query_row(
                    "SELECT coalesce(max(uid), 0) + 1 FROM email_mailbox WHERE mailbox_id = ?1",
                    [mailbox_id],
                    |row| row.get(0),
                )
                .storage()?;
            let message = FetchedMessage { uid, ..message.clone() };
            let email_id = insert_in(transaction, account_id, mailbox_id, &[message])?[0];
            transaction
                .execute(
                    "INSERT OR REPLACE INTO email_raw (email_id, raw) VALUES (?1, ?2)",
                    params![email_id, raw],
                )
                .storage()?;
            if let Some(body) = body {
                save_body_in(transaction, email_id, body)?;
            }
            if let Some(uidl) = uidl {
                transaction
                    .execute(
                        "INSERT OR IGNORE INTO pop3_seen (account_id, uidl) VALUES (?1, ?2)",
                        params![account_id, uidl],
                    )
                    .storage()?;
            }
            transaction
                .execute(
                    "UPDATE mailbox SET
                       total_count = (SELECT count(*) FROM email_mailbox WHERE mailbox_id = ?1),
                       unread_count = (SELECT count(*) FROM email_mailbox em JOIN email e ON e.id = em.email_id
                                       WHERE em.mailbox_id = ?1 AND NOT e.is_seen)
                     WHERE id = ?1",
                    [mailbox_id],
                )
                .storage()?;
            Ok(email_id)
        })
    }

    /// The stored source of a message that exists only on this device.
    pub fn raw(&self, email_id: i64) -> Result<Option<Vec<u8>>> {
        self.read()
            .query_row(
                "SELECT raw FROM email_raw WHERE email_id = ?1",
                [email_id],
                |row| row.get(0),
            )
            .optional()
            .storage()
    }

    /// The POP3 unique ids already downloaded for the account.
    pub fn pop3_seen(&self, account_id: &str) -> Result<HashSet<String>> {
        let connection = self.read();
        let mut statement = connection
            .prepare_cached("SELECT uidl FROM pop3_seen WHERE account_id = ?1")
            .storage()?;
        statement
            .query_map([account_id], |row| row.get(0))
            .storage()?
            .collect::<rusqlite::Result<_>>()
            .storage()
    }

    /// Forgets the downloaded POP3 ids the server no longer lists.
    pub fn forget_pop3_seen(&self, account_id: &str, uidls: &[&str]) -> Result<()> {
        self.write(|transaction| {
            let mut statement = transaction
                .prepare_cached("DELETE FROM pop3_seen WHERE account_id = ?1 AND uidl = ?2")
                .storage()?;
            for uidl in uidls {
                statement.execute(params![account_id, uidl]).storage()?;
            }
            Ok(())
        })
    }

    pub fn update_flags(&self, mailbox_id: i64, updates: &[(u32, Flags)]) -> Result<bool> {
        self.write(|transaction| {
            let mut touched_threads = HashSet::new();
            let mut find = transaction
                .prepare_cached(
                    "SELECT email_id FROM email_mailbox WHERE mailbox_id = ?1 AND uid = ?2",
                )
                .storage()?;
            for (uid, flags) in updates {
                let email_id: Option<i64> = find
                    .query_row(params![mailbox_id, uid], |row| row.get(0))
                    .optional()
                    .storage()?;
                if let Some(email_id) = email_id {
                    touched_threads.extend(apply_flags(transaction, email_id, *flags)?);
                }
            }
            refresh_threads(transaction, &touched_threads)?;
            Ok(!touched_threads.is_empty())
        })
    }

    pub fn remove_uids(&self, mailbox_id: i64, uids: &[u32]) -> Result<()> {
        if uids.is_empty() {
            return Ok(());
        }
        self.write(|transaction| {
            let mut email_ids = Vec::with_capacity(uids.len());
            let mut statement = transaction
                .prepare_cached("DELETE FROM email_mailbox WHERE mailbox_id = ?1 AND uid = ?2 RETURNING email_id")
                .storage()?;
            for uid in uids {
                let email_id: Option<i64> =
                    statement.query_row(params![mailbox_id, uid], |row| row.get(0)).optional().storage()?;
                email_ids.extend(email_id);
            }
            remove_orphans(transaction, &email_ids)
        })
    }

    /// Returns whether any link was cleared.
    pub fn clear_unconfirmed_links(&self, mailbox_id: i64) -> Result<bool> {
        self.write(|transaction| {
            let email_ids: Vec<i64> = transaction
                .prepare_cached("DELETE FROM email_mailbox WHERE mailbox_id = ?1 AND uid IS NULL RETURNING email_id")
                .storage()?
                .query_map([mailbox_id], |row| row.get(0))
                .storage()?
                .collect::<rusqlite::Result<_>>()
                .storage()?;
            remove_orphans(transaction, &email_ids)?;
            Ok(!email_ids.is_empty())
        })
    }

    pub fn thread_email_ids(&self, mailbox_id: i64, thread_id: i64) -> Result<Vec<i64>> {
        let connection = self.read();
        let mut statement = connection
            .prepare_cached(
                "SELECT e.id FROM email e
                 WHERE e.thread_id = ?2
                   AND EXISTS (SELECT 1 FROM email_mailbox em WHERE em.mailbox_id = ?1 AND em.email_id = e.id)",
            )
            .storage()?;
        statement
            .query_map([mailbox_id, thread_id], |row| row.get(0))
            .storage()?
            .collect::<rusqlite::Result<_>>()
            .storage()
    }

    pub fn set_keywords(
        &self,
        email_ids: &[i64],
        add: &[Keyword],
        remove: &[Keyword],
    ) -> Result<Vec<i64>> {
        self.write(|transaction| {
            let mut touched_threads = HashSet::new();
            let changes = add.iter().map(|keyword| (*keyword, true)).chain(remove.iter().map(|keyword| (*keyword, false)));
            for (keyword, value) in changes {
                let column = keyword.column();
                let changed: Vec<(i64, i64)> = transaction
                    .prepare(&format!(
                        "UPDATE email SET {column} = ?1 WHERE {column} != ?1 AND id IN ({})
                         RETURNING id, thread_id",
                        placeholders(email_ids.len())
                    ))
                    .storage()?
                    .query_map(
                        params_from_iter(std::iter::once(value as i64).chain(email_ids.iter().copied())),
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .storage()?
                    .collect::<rusqlite::Result<_>>()
                    .storage()?;
                if keyword == Keyword::Seen {
                    let delta = if value { -1 } else { 1 };
                    for (email_id, _) in &changed {
                        transaction
                            .prepare_cached(
                                "UPDATE mailbox SET unread_count = MAX(unread_count + ?2, 0)
                                 WHERE id IN (SELECT mailbox_id FROM email_mailbox WHERE email_id = ?1)",
                            )
                            .storage()?
                            .execute(params![email_id, delta])
                            .storage()?;
                    }
                }
                touched_threads.extend(changed.into_iter().map(|(_, thread_id)| thread_id));
            }
            refresh_threads(transaction, &touched_threads)?;
            mailboxes_of(transaction, email_ids)
        })
    }

    pub fn move_emails(
        &self,
        email_ids: &[i64],
        from_mailbox_id: i64,
        to_mailbox_id: Option<i64>,
    ) -> Result<Vec<MessageLocation>> {
        self.write(|transaction| {
            let id_list = placeholders(email_ids.len());
            let sources: Vec<(MessageLocation, bool)> = transaction
                .prepare(&format!(
                    "DELETE FROM email_mailbox WHERE mailbox_id = ? AND email_id IN ({id_list})
                     RETURNING email_id, uid, (SELECT is_seen FROM email WHERE id = email_id)"
                ))
                .storage()?
                .query_map(
                    params_from_iter(std::iter::once(from_mailbox_id).chain(email_ids.iter().copied())),
                    |row| {
                        Ok((
                            MessageLocation { email_id: row.get(0)?, mailbox_id: from_mailbox_id, uid: row.get(1)? },
                            row.get(2)?,
                        ))
                    },
                )
                .storage()?
                .collect::<rusqlite::Result<_>>()
                .storage()?;
            let moved = sources.len() as i64;
            let moved_unread = sources.iter().filter(|(_, seen)| !seen).count() as i64;
            adjust_counts(transaction, from_mailbox_id, -moved, -moved_unread)?;
            let moved_ids: Vec<i64> = sources.iter().map(|(location, _)| location.email_id).collect();
            match to_mailbox_id {
                Some(target) => {
                    let mut link = transaction
                        .prepare_cached(
                            "INSERT INTO email_mailbox (mailbox_id, email_id, uid) VALUES (?1, ?2, NULL)
                             ON CONFLICT DO NOTHING",
                        )
                        .storage()?;
                    for email_id in &moved_ids {
                        link.execute([target, *email_id]).storage()?;
                    }
                    adjust_counts(transaction, target, moved, moved_unread)?;
                    refresh_threads(transaction, &thread_ids_of(transaction, &moved_ids)?)?;
                }
                None => remove_orphans(transaction, &moved_ids)?,
            }
            Ok(sources.into_iter().map(|(location, _)| location).collect())
        })
    }

    pub fn fetch_location(&self, email_id: i64) -> Result<(String, u32)> {
        let connection = self.read();
        connection
            .query_row(
                "SELECT m.remote_name, em.uid FROM email_mailbox em JOIN mailbox m ON m.id = em.mailbox_id
                 WHERE em.email_id = ?1 AND em.uid IS NOT NULL
                 ORDER BY CASE m.role WHEN 'inbox' THEN 0 ELSE 1 END LIMIT 1",
                [email_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .storage()?
            .ok_or(Error::NotFound)
    }

    pub fn locations(&self, email_ids: &[i64]) -> Result<Vec<MessageLocation>> {
        let connection = self.read();
        let mut statement = connection
            .prepare(&format!(
                "SELECT email_id, mailbox_id, uid FROM email_mailbox WHERE email_id IN ({})",
                placeholders(email_ids.len())
            ))
            .storage()?;
        statement
            .query_map(params_from_iter(email_ids), |row| {
                Ok(MessageLocation {
                    email_id: row.get(0)?,
                    mailbox_id: row.get(1)?,
                    uid: row.get(2)?,
                })
            })
            .storage()?
            .collect::<rusqlite::Result<_>>()
            .storage()
    }

    pub fn account_of_email(&self, email_id: i64) -> Result<String> {
        let connection = self.read();
        connection
            .query_row(
                "SELECT account_id FROM email WHERE id = ?1",
                [email_id],
                |row| row.get(0),
            )
            .optional()
            .storage()?
            .ok_or(Error::NotFound)
    }

    pub fn unread_inbox_emails_after(
        &self,
        account_id: &str,
        (received_since, after_email_id): (i64, i64),
    ) -> Result<Vec<NewMessage>> {
        let connection = self.read();
        let mut statement = connection
            .prepare_cached(&format!(
                "SELECT {EMAIL_COLUMNS}, m.id FROM email e
                 JOIN email_mailbox em ON em.email_id = e.id
                 JOIN mailbox m ON m.id = em.mailbox_id
                 WHERE m.account_id = ?1 AND m.role = 'inbox' AND e.is_seen = 0
                   AND e.received_at >= ?2 AND e.id > ?3
                   AND COALESCE(e.category, 0) = 0
                 ORDER BY e.received_at, e.id"
            ))
            .storage()?;
        statement
            .query_map(params![account_id, received_since, after_email_id], |row| {
                Ok(NewMessage {
                    email: email_from_row(row, 0)?,
                    mailbox_id: row.get(13)?,
                })
            })
            .storage()?
            .collect::<rusqlite::Result<_>>()
            .storage()
    }

    pub fn email_message_id(&self, email_id: i64) -> Result<Option<String>> {
        self.read()
            .query_row(
                "SELECT message_id FROM email WHERE id = ?1",
                [email_id],
                |row| row.get(0),
            )
            .optional()
            .storage()
            .map(Option::flatten)
    }

    pub fn reply_context(&self, email_id: i64) -> Result<ReplyContext> {
        let connection = self.read();
        connection
            .query_row(
                "SELECT account_id, message_id, references_header, subject, from_json, reply_to_json
                 FROM email WHERE id = ?1",
                [email_id],
                |row| {
                    Ok(ReplyContext {
                        account_id: row.get(0)?,
                        message_id: row.get(1)?,
                        references: row
                            .get::<_, Option<String>>(2)?
                            .map(|header| header.split_whitespace().map(str::to_owned).collect())
                            .unwrap_or_default(),
                        subject: row.get(3)?,
                        from: addresses_from_json(&row.get::<_, String>(4)?),
                        reply_to: addresses_from_json(&row.get::<_, String>(5)?),
                    })
                },
            )
            .optional()
            .storage()?
            .ok_or(Error::NotFound)
    }

    pub fn body(&self, email_id: i64) -> Result<Option<RenderedBody>> {
        let connection = self.read();
        connection
            .query_row(
                "SELECT html, text, attachments_json, has_remote_content, unsubscribe_json FROM email_body WHERE email_id = ?1",
                [email_id],
                |row| {
                    Ok(RenderedBody {
                        html: row.get(0)?,
                        text: row.get(1)?,
                        attachments: serde_json::from_str(&row.get::<_, String>(2)?).unwrap_or_default(),
                        has_remote_content: row.get(3)?,
                        unsubscribe: row
                            .get::<_, Option<String>>(4)?
                            .and_then(|json| serde_json::from_str(&json).ok()),
                    })
                },
            )
            .optional()
            .storage()
    }

    pub fn save_body(&self, email_id: i64, body: &RenderedBody) -> Result<()> {
        self.write(|transaction| save_body_in(transaction, email_id, body))
    }

    /// Messages matching `query`, newest first, in `mailbox_ids` or in every mailbox when it is
    /// empty. Each comes with the mailbox to open it in: its inbox copy when it has one.
    pub fn search(&self, query: &str, limit: u32, mailbox_ids: &[i64]) -> Result<Vec<SearchHit>> {
        let match_expression = fts_query(query);
        if match_expression.is_empty() {
            return Ok(Vec::new());
        }
        // ponytail: a scoped search looks at the newest 5,000 matches only; widen if users miss older ones.
        let candidates = if mailbox_ids.is_empty() { limit } else { 5_000 };
        let scope = serde_json::to_string(mailbox_ids).unwrap_or_else(|_| "[]".to_owned());
        let connection = self.read();
        let mut statement = connection
            .prepare_cached(&format!(
                "SELECT * FROM (
                   SELECT {EMAIL_COLUMNS}, e.search_key,
                     (SELECT em.mailbox_id FROM email_mailbox em JOIN mailbox m ON m.id = em.mailbox_id
                      WHERE em.email_id = e.id
                        AND (?3 = '[]' OR em.mailbox_id IN (SELECT value FROM json_each(?3)))
                      ORDER BY m.role = 'inbox' DESC LIMIT 1) AS hit_mailbox_id
                   FROM email e
                   WHERE e.search_key IN (
                     SELECT rowid FROM email_fts WHERE email_fts MATCH ?1 ORDER BY rowid DESC LIMIT ?4))
                 WHERE hit_mailbox_id IS NOT NULL
                 ORDER BY search_key DESC LIMIT ?2"
            ))
            .storage()?;
        statement
            .query_map(params![match_expression, limit, scope, candidates], |row| {
                Ok(SearchHit {
                    email: email_from_row(row, 0)?,
                    mailbox_id: row.get(14)?,
                })
            })
            .storage()?
            .collect::<rusqlite::Result<_>>()
            .storage()
    }
}

fn save_body_in(transaction: &Transaction, email_id: i64, body: &RenderedBody) -> Result<()> {
    transaction
        .execute(
            "INSERT OR REPLACE INTO email_body (email_id, html, text, attachments_json, has_remote_content, unsubscribe_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                email_id,
                body.html,
                body.text,
                serde_json::to_string(&body.attachments).unwrap_or_else(|_| "[]".into()),
                body.has_remote_content,
                body.unsubscribe
                    .as_ref()
                    .and_then(|unsubscribe| serde_json::to_string(unsubscribe).ok()),
            ],
        )
        .storage()?;
    transaction
        .execute("UPDATE email SET body_state = 2 WHERE id = ?1", [email_id])
        .storage()?;
    let indexed_body: String = body.text.chars().take(INDEXED_BODY_LIMIT).collect();
    transaction
        .execute(
            "DELETE FROM email_fts WHERE rowid = (SELECT search_key FROM email WHERE id = ?1)",
            [email_id],
        )
        .storage()?;
    let subject: Option<String> = transaction
        .query_row(
            "SELECT subject FROM email WHERE id = ?1",
            [email_id],
            |row| row.get(0),
        )
        .storage()?;
    transaction
        .execute(
            "INSERT INTO email_fts (rowid, subject, participants, body)
             SELECT search_key, ?2, ?3, ?4 FROM email WHERE id = ?1",
            params![
                email_id,
                subject.as_deref().map(searchable),
                searchable(&participants_of_email(transaction, email_id)?),
                searchable(&indexed_body)
            ],
        )
        .storage()?;
    Ok(())
}

/// Inserts or links `messages` in the mailbox; returns their email ids.
fn insert_in(
    transaction: &Transaction,
    account_id: &str,
    mailbox_id: i64,
    messages: &[FetchedMessage],
) -> Result<Vec<i64>> {
    let mut touched_threads = HashSet::new();
    let mut email_ids = Vec::with_capacity(messages.len());
    let account_email: String = transaction
        .query_row(
            "SELECT email FROM account WHERE id = ?1",
            [account_id],
            |row| row.get(0),
        )
        .storage()?;
    for message in messages {
        let existing = find_by_message_id(transaction, account_id, message)?;
        let (email_id, thread_id) = match existing {
            Some(found) => found,
            None => {
                let category = category_of(transaction, &account_email, &message.headers)?;
                let inserted =
                    insert_email(transaction, account_id, mailbox_id, message, category)?;
                record_received(
                    transaction,
                    &account_email,
                    &message.headers.from,
                    message.internal_date.unwrap_or_default(),
                )?;
                inserted
            }
        };
        transaction
            .prepare_cached(
                "INSERT INTO email_mailbox (mailbox_id, email_id, uid) VALUES (?1, ?2, ?3)
                 ON CONFLICT (mailbox_id, email_id) DO UPDATE SET uid = excluded.uid",
            )
            .storage()?
            .execute(params![mailbox_id, email_id, message.uid])
            .storage()?;
        if existing.is_some() {
            apply_flags(transaction, email_id, message.flags)?;
        }
        touched_threads.insert(thread_id);
        email_ids.push(email_id);
    }
    refresh_threads(transaction, &touched_threads)?;
    Ok(email_ids)
}

fn find_by_message_id(
    transaction: &Transaction,
    account_id: &str,
    message: &FetchedMessage,
) -> Result<Option<(i64, i64)>> {
    let Some(message_id) = &message.headers.message_id else {
        return Ok(None);
    };
    transaction
        .prepare_cached(
            "SELECT id, thread_id FROM email WHERE account_id = ?1 AND message_id = ?2 LIMIT 1",
        )
        .storage()?
        .query_row(params![account_id, message_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()
        .storage()
}

/// IMAP keeps flags per copy while the store keeps one email per Message-ID. When an email has
/// several copies (the inbox and the Sent copy of a message sent to oneself), a flag set on any
/// copy wins, otherwise every sync of each folder would flip the flags of the other.
fn apply_flags(transaction: &Transaction, email_id: i64, incoming: Flags) -> Result<Option<i64>> {
    let (thread_id, current, copies): (i64, Flags, i64) = transaction
        .prepare_cached(
            "SELECT thread_id, is_seen, is_flagged, is_answered, is_draft,
               (SELECT COUNT(*) FROM email_mailbox WHERE email_id = ?1)
             FROM email WHERE id = ?1",
        )
        .storage()?
        .query_row([email_id], |row| {
            let current = Flags {
                seen: row.get(1)?,
                flagged: row.get(2)?,
                answered: row.get(3)?,
                draft: row.get(4)?,
                deleted: false,
            };
            Ok((row.get(0)?, current, row.get(5)?))
        })
        .storage()?;
    let merged = if copies > 1 {
        Flags {
            seen: current.seen || incoming.seen,
            flagged: current.flagged || incoming.flagged,
            answered: current.answered || incoming.answered,
            draft: current.draft || incoming.draft,
            deleted: false,
        }
    } else {
        Flags {
            deleted: false,
            ..incoming
        }
    };
    if merged == current {
        return Ok(None);
    }
    transaction
        .prepare_cached(
            "UPDATE email SET is_seen = ?2, is_flagged = ?3, is_answered = ?4, is_draft = ?5 WHERE id = ?1",
        )
        .storage()?
        .execute(params![email_id, merged.seen, merged.flagged, merged.answered, merged.draft])
        .storage()?;
    Ok(Some(thread_id))
}

fn insert_email(
    transaction: &Transaction,
    account_id: &str,
    mailbox_id: i64,
    message: &FetchedMessage,
    category: Category,
) -> Result<(i64, i64)> {
    let headers = &message.headers;
    let root = headers
        .thread_root()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("local:{mailbox_id}:{}", message.uid));
    let thread_id: i64 = transaction
        .prepare_cached(
            "INSERT INTO thread (account_id, root) VALUES (?1, ?2)
             ON CONFLICT (account_id, root) DO UPDATE SET root = excluded.root RETURNING id",
        )
        .storage()?
        .query_row(params![account_id, root], |row| row.get(0))
        .storage()?;
    let received_at = message
        .internal_date
        .or(headers.date)
        .unwrap_or_else(now_millis);
    let references = (!headers.references.is_empty()).then(|| headers.references.join(" "));
    let email_id: i64 = transaction
        .prepare_cached(
            "INSERT INTO email (account_id, thread_id, message_id, references_header, subject, from_json, to_json,
               cc_json, reply_to_json, received_at, size, preview, has_attachment, is_seen, is_flagged,
               is_answered, is_draft, category, sender, signals)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)
             RETURNING id",
        )
        .storage()?
        .query_row(
            params![
                account_id,
                thread_id,
                headers.message_id,
                references,
                headers.subject,
                addresses_to_json(&headers.from),
                addresses_to_json(&headers.to),
                addresses_to_json(&headers.cc),
                addresses_to_json(&headers.reply_to),
                received_at,
                message.size,
                headers.preview,
                headers.has_attachment,
                message.flags.seen,
                message.flags.flagged,
                message.flags.answered,
                message.flags.draft,
                category.code(),
                headers.from.first().map(|address| address.email.to_lowercase()),
                headers.signals.bits(),
            ],
            |row| row.get(0),
        )
        .storage()?;
    let search_key = (received_at << 20) | (email_id & 0xF_FFFF);
    transaction
        .prepare_cached("UPDATE email SET search_key = ?2 WHERE id = ?1")
        .storage()?
        .execute([email_id, search_key])
        .storage()?;
    let participants = headers
        .from
        .iter()
        .chain(&headers.to)
        .chain(&headers.cc)
        .flat_map(|address| address.name.iter().chain(std::iter::once(&address.email)))
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    transaction
        .prepare_cached(
            "INSERT INTO email_fts (rowid, subject, participants, body) VALUES (?1, ?2, ?3, ?4)",
        )
        .storage()?
        .execute(params![
            search_key,
            headers.subject.as_deref().map(searchable),
            searchable(&participants),
            headers.preview.as_deref().map(searchable)
        ])
        .storage()?;
    Ok((email_id, thread_id))
}

fn participants_of_email(transaction: &Transaction, email_id: i64) -> Result<String> {
    let (from, to, cc): (String, String, String) = transaction
        .query_row(
            "SELECT from_json, to_json, cc_json FROM email WHERE id = ?1",
            [email_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .storage()?;
    Ok([from, to, cc]
        .iter()
        .flat_map(|json| addresses_from_json(json))
        .flat_map(|address| {
            address
                .name
                .into_iter()
                .chain(std::iter::once(address.email))
        })
        .collect::<Vec<_>>()
        .join(" "))
}

fn thread_ids_of(transaction: &Transaction, email_ids: &[i64]) -> Result<HashSet<i64>> {
    if email_ids.is_empty() {
        return Ok(HashSet::new());
    }
    transaction
        .prepare(&format!(
            "SELECT DISTINCT thread_id FROM email WHERE id IN ({})",
            placeholders(email_ids.len())
        ))
        .storage()?
        .query_map(params_from_iter(email_ids), |row| row.get(0))
        .storage()?
        .collect::<rusqlite::Result<_>>()
        .storage()
}

fn mailboxes_of(transaction: &Transaction, email_ids: &[i64]) -> Result<Vec<i64>> {
    if email_ids.is_empty() {
        return Ok(Vec::new());
    }
    transaction
        .prepare(&format!(
            "SELECT DISTINCT mailbox_id FROM email_mailbox WHERE email_id IN ({})",
            placeholders(email_ids.len())
        ))
        .storage()?
        .query_map(params_from_iter(email_ids), |row| row.get(0))
        .storage()?
        .collect::<rusqlite::Result<_>>()
        .storage()
}

fn remove_orphans(transaction: &Transaction, email_ids: &[i64]) -> Result<()> {
    let touched_threads = thread_ids_of(transaction, email_ids)?;
    let mut delete = transaction
        .prepare_cached("DELETE FROM email WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM email_mailbox WHERE email_id = ?1)")
        .storage()?;
    for email_id in email_ids {
        delete.execute([email_id]).storage()?;
    }
    refresh_threads(transaction, &touched_threads)
}

pub(crate) fn refetch_undecoded(connection: &Connection) -> Result<()> {
    let done: bool = connection
        .query_row(
            "SELECT count(*) > 0 FROM store_setting WHERE key = 'decoder'",
            [],
            |row| row.get(0),
        )
        .storage()?;
    if done {
        return Ok(());
    }
    let transaction = connection.unchecked_transaction().storage()?;
    let unlinked: Vec<(i64, i64)> = transaction
        .prepare(
            r"DELETE FROM email_mailbox WHERE email_id IN (
                SELECT id FROM email WHERE
                  instr(subject, char(65533)) OR instr(subject, char(27))
                  OR instr(preview, char(65533)) OR instr(preview, char(27))
                  OR instr(from_json, char(65533)) OR instr(from_json, '\u001b')
                  OR instr(to_json, char(65533)) OR instr(to_json, '\u001b'))
              RETURNING email_id, mailbox_id",
        )
        .storage()?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .storage()?
        .collect::<rusqlite::Result<_>>()
        .storage()?;
    let mut email_ids: Vec<i64> = unlinked.iter().map(|(email_id, _)| *email_id).collect();
    email_ids.sort_unstable();
    email_ids.dedup();
    remove_orphans(&transaction, &email_ids)?;
    let mut unsynced = transaction
        .prepare("UPDATE mailbox SET synced_at = NULL WHERE id = ?1")
        .storage()?;
    for (_, mailbox_id) in &unlinked {
        unsynced.execute([mailbox_id]).storage()?;
    }
    drop(unsynced);
    transaction
        .execute(
            "INSERT INTO store_setting (key, value) VALUES ('decoder', 1)",
            [],
        )
        .storage()?;
    transaction.commit().storage()
}

fn adjust_counts(
    transaction: &Transaction,
    mailbox_id: i64,
    total_delta: i64,
    unread_delta: i64,
) -> Result<()> {
    transaction
        .prepare_cached(
            "UPDATE mailbox SET total_count = MAX(total_count + ?2, 0), unread_count = MAX(unread_count + ?3, 0)
             WHERE id = ?1",
        )
        .storage()?
        .execute(params![mailbox_id, total_delta, unread_delta])
        .storage()?;
    Ok(())
}

fn fts_query(query: &str) -> String {
    query
        .split_whitespace()
        .map(|term| searchable(&term.replace('"', "")).trim().to_owned())
        .filter(|term| !term.is_empty())
        .map(|term| format!("\"{term}\"*"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn written_without_spaces(character: char) -> bool {
    matches!(
        character,
        '\u{0E00}'..='\u{0EFF}'
            | '\u{1000}'..='\u{109F}'
            | '\u{1780}'..='\u{17FF}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{31F0}'..='\u{31FF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7AF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FF66}'..='\u{FF9F}'
            | '\u{20000}'..='\u{3134F}'
    )
}

fn full_width(character: char) -> bool {
    ('\u{FF01}'..='\u{FF5E}').contains(&character)
}

fn indexed_differently(text: &str) -> bool {
    !text.is_ascii()
        && text
            .chars()
            .any(|character| written_without_spaces(character) || full_width(character))
}

fn searchable(text: &str) -> Cow<'_, str> {
    if !indexed_differently(text) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() * 2);
    for character in text.chars() {
        if written_without_spaces(character) {
            out.push(' ');
            out.push(character);
            out.push(' ');
        } else if full_width(character) {
            out.push(char::from_u32(character as u32 - 0xFEE0).unwrap_or(character));
        } else {
            out.push(character);
        }
    }
    Cow::Owned(out)
}

const REINDEX_BATCH: usize = 500;

impl Store {
    pub fn index_text_without_spaces(&self) -> Result<bool> {
        self.write(|transaction| {
            let after: i64 = transaction
                .query_row(
                    "SELECT value FROM store_setting WHERE key = 'search_text'",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .storage()?
                .unwrap_or(0);
            if after == i64::MAX {
                return Ok(false);
            }
            let rows: Vec<(i64, Option<i64>, Option<String>, String, Option<String>)> = transaction
                .prepare_cached(
                    "SELECT e.id, e.search_key, e.subject, e.from_json || e.to_json || e.cc_json,
                       COALESCE(substr(b.text, 1, ?1), e.preview)
                     FROM email e LEFT JOIN email_body b ON b.email_id = e.id
                     WHERE e.id > ?2 ORDER BY e.id LIMIT ?3",
                )
                .storage()?
                .query_map(
                    params![INDEXED_BODY_LIMIT as i64, after, REINDEX_BATCH as i64],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                )
                .storage()?
                .collect::<rusqlite::Result<_>>()
                .storage()?;
            let changed = rows.iter().filter_map(|(email_id, search_key, subject, addresses, body)| {
                let differs = [subject.as_deref(), Some(addresses.as_str()), body.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(indexed_differently);
                Some((*email_id, (*search_key)?, subject, body)).filter(|_| differs)
            });
            for (email_id, search_key, subject, body) in changed {
                transaction
                    .prepare_cached("DELETE FROM email_fts WHERE rowid = ?1")
                    .storage()?
                    .execute([search_key])
                    .storage()?;
                transaction
                    .prepare_cached(
                        "INSERT INTO email_fts (rowid, subject, participants, body) VALUES (?1, ?2, ?3, ?4)",
                    )
                    .storage()?
                    .execute(params![
                        search_key,
                        subject.as_deref().map(searchable),
                        searchable(&participants_of_email(transaction, email_id)?),
                        body.as_deref().map(searchable)
                    ])
                    .storage()?;
            }
            let next = match rows.last() {
                Some((email_id, ..)) if rows.len() == REINDEX_BATCH => *email_id,
                _ => i64::MAX,
            };
            transaction
                .execute(
                    "INSERT INTO store_setting (key, value) VALUES ('search_text', ?1)
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                    [next],
                )
                .storage()?;
            Ok(next != i64::MAX)
        })
    }
}
