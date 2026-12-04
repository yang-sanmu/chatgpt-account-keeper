
CREATE TABLE temporary_windows_trash (
  id TEXT PRIMARY KEY,
  deleted_at TEXT NOT NULL,
  proxy_name_snapshot TEXT,
  config_json TEXT NOT NULL
);
CREATE INDEX idx_temporary_windows_trash_deleted ON temporary_windows_trash(deleted_at DESC);

CREATE TABLE temporary_window_homepage_presets (
  id TEXT PRIMARY KEY,
  label TEXT NOT NULL,
  url TEXT NOT NULL,
  sort_order INTEGER NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX idx_temporary_window_homepage_presets_order ON temporary_window_homepage_presets(sort_order, created_at);
