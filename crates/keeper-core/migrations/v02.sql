
CREATE TABLE IF NOT EXISTS operations (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  resource_id TEXT,
  state TEXT NOT NULL,
  stage TEXT,
  message TEXT,
  progress REAL,
  blocks_update INTEGER NOT NULL DEFAULT 1 CHECK (blocks_update IN (0, 1)),
  started_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  finished_at TEXT,
  result_json TEXT,
  error_json TEXT
);
CREATE INDEX IF NOT EXISTS idx_operations_started ON operations(started_at DESC);
CREATE INDEX IF NOT EXISTS idx_operations_state ON operations(state);
