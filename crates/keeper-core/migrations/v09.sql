
CREATE TABLE tool_records (
  kind TEXT NOT NULL,
  id TEXT NOT NULL,
  payload TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (kind, id)
);
CREATE INDEX idx_tool_records_updated ON tool_records(kind, updated_at DESC);
CREATE TABLE tool_credentials (
  account_id TEXT PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
  sealed TEXT NOT NULL,
  expires_at INTEGER,
  updated_at TEXT NOT NULL
);
