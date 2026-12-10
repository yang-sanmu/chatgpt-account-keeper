CREATE TABLE temporary_window_groups (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL UNIQUE COLLATE NOCASE,
  sort_order INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX idx_temporary_window_groups_order ON temporary_window_groups(sort_order, created_at);

ALTER TABLE temporary_windows
  ADD COLUMN group_id TEXT REFERENCES temporary_window_groups(id) ON DELETE SET NULL;
CREATE INDEX idx_temporary_windows_group_id ON temporary_windows(group_id);
