CREATE TABLE icloud_accounts (
  id TEXT PRIMARY KEY,
  display_name TEXT NOT NULL,
  sort_order INTEGER NOT NULL DEFAULT 0,
  profile_rel TEXT NOT NULL UNIQUE COLLATE NOCASE,
  data_json TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

INSERT OR IGNORE INTO icloud_accounts (
  id,
  display_name,
  sort_order,
  profile_rel,
  data_json,
  created_at,
  updated_at
)
SELECT
  'icloud_primary',
  '默认 iCloud',
  0,
  'icloud-profiles/primary',
  data_json,
  CAST(strftime('%s', 'now') AS INTEGER) * 1000,
  CAST(strftime('%s', 'now') AS INTEGER) * 1000
FROM icloud_state
WHERE id = 1;
