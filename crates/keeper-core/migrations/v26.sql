-- iCloud 隐私邮箱全局申请配置（单行表）
CREATE TABLE icloud_global_config (
  singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
  mode TEXT NOT NULL DEFAULT 'until_limit',
  batch_size INTEGER NOT NULL DEFAULT 5,
  interval_minutes INTEGER NOT NULL DEFAULT 61,
  max_email_count INTEGER,
  updated_at INTEGER NOT NULL
);
