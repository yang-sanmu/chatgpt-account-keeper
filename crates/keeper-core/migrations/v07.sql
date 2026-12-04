
CREATE TABLE account_environments (
  account_id TEXT PRIMARY KEY REFERENCES accounts(id) ON UPDATE CASCADE ON DELETE CASCADE,
  mode TEXT NOT NULL CHECK (mode IN ('inherit', 'fixed')),
  locale TEXT,
  timezone TEXT,
  version INTEGER NOT NULL CHECK (version > 0),
  updated_at TEXT NOT NULL,
  CHECK ((mode = 'inherit' AND locale IS NULL AND timezone IS NULL)
    OR (mode = 'fixed' AND length(locale) > 0 AND length(timezone) > 0))
);
