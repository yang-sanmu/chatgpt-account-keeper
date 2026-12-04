
CREATE TABLE IF NOT EXISTS mail_settings (
  singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
  imap_host TEXT,
  imap_port INTEGER NOT NULL DEFAULT 993 CHECK (imap_port BETWEEN 1 AND 65535),
  imap_tls INTEGER NOT NULL DEFAULT 1 CHECK (imap_tls IN (0, 1)),
  imap_user TEXT,
  imap_sealed_password TEXT,
  auto_relogin_default INTEGER NOT NULL DEFAULT 0 CHECK (auto_relogin_default IN (0, 1)),
  relogin_headless INTEGER CHECK (relogin_headless IN (0, 1)),
  updated_at TEXT NOT NULL
);

INSERT OR IGNORE INTO mail_settings (
  singleton_id, imap_host, imap_port, imap_tls, imap_user, imap_sealed_password,
  auto_relogin_default, relogin_headless, updated_at
) VALUES (
  1, NULL, 993, 1, NULL, NULL, 0, NULL, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
);

CREATE TABLE IF NOT EXISTS account_credentials (
  account_id TEXT PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
  sealed_password TEXT,
  sealed_totp_secret TEXT,
  updated_at TEXT NOT NULL
);
