-- Senders whose list the user left: their later mail goes to Junk (`since`: ms).
CREATE TABLE unsubscribed_sender (
  account_id TEXT NOT NULL REFERENCES account(id) ON DELETE CASCADE,
  email      TEXT NOT NULL COLLATE NOCASE,
  since      INTEGER NOT NULL,
  PRIMARY KEY (account_id, email)
) WITHOUT ROWID;
