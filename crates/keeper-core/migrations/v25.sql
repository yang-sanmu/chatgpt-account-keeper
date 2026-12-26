-- DO 节点池定时一键全删停费配置与状态（单行表）
CREATE TABLE do_pool_auto_down (
  singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
  fixed_times_enabled INTEGER NOT NULL DEFAULT 0,
  fixed_times_json TEXT NOT NULL DEFAULT '[]',
  countdown_duration_minutes INTEGER,
  countdown_target_at TEXT,
  include_temp_mothers INTEGER NOT NULL DEFAULT 1,
  remove_imported_proxies INTEGER NOT NULL DEFAULT 1,
  last_triggered_at TEXT,
  last_trigger_kind TEXT,
  last_trigger_label TEXT,
  last_status TEXT,
  last_summary TEXT,
  last_run_id TEXT,
  updated_at TEXT NOT NULL
);
