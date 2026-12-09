ALTER TABLE account ADD COLUMN incoming_protocol TEXT NOT NULL DEFAULT 'imap';
ALTER TABLE account ADD COLUMN leave_on_server INTEGER NOT NULL DEFAULT 0;

-- Unique ids (UIDL) of the POP3 messages already downloaded.
CREATE TABLE pop3_seen (
  account_id TEXT NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  uidl       TEXT NOT NULL,
  PRIMARY KEY (account_id, uidl)
) WITHOUT ROWID;

-- Whole source of messages that exist only here (POP3), for attachments and re-rendering.
CREATE TABLE email_raw (
  email_id INTEGER PRIMARY KEY REFERENCES email(id) ON DELETE CASCADE,
  raw      BLOB NOT NULL
);
