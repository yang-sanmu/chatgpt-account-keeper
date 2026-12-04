
CREATE TABLE flow_pools (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  sealed TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE flow_proxies (
  id TEXT PRIMARY KEY,
  pool_id TEXT NOT NULL REFERENCES flow_pools(id) ON DELETE CASCADE,
  enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
  disabled_reason TEXT CHECK (disabled_reason IN ('manual', 'refresh_failed', 'uncertain')),
  state TEXT NOT NULL DEFAULT 'idle' CHECK (state IN ('idle', 'held', 'refreshing', 'cooldown')),
  sort_order INTEGER NOT NULL,
  sealed TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX idx_flow_proxies_pool ON flow_proxies(pool_id, sort_order);
CREATE TABLE flow_leases (
  proxy_id TEXT PRIMARY KEY REFERENCES flow_proxies(id) ON DELETE CASCADE,
  run_id TEXT NOT NULL,
  node TEXT NOT NULL,
  phase TEXT NOT NULL CHECK (phase IN ('held', 'refreshing', 'cooldown')),
  submitted INTEGER NOT NULL DEFAULT 0 CHECK (submitted IN (0, 1)),
  acquired_at TEXT NOT NULL
);
CREATE TABLE registrations (
  id TEXT PRIMARY KEY,
  email TEXT NOT NULL COLLATE NOCASE UNIQUE,
  status TEXT NOT NULL CHECK (status IN ('pending', 'registered', '2fa_pending', '2fa_enabled', '2fa_failed', 'dead')),
  version INTEGER NOT NULL DEFAULT 1,
  sealed TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  imported_account_id TEXT REFERENCES accounts(id) ON DELETE SET NULL
);
CREATE TABLE registration_addresses (
  address TEXT PRIMARY KEY COLLATE NOCASE,
  created_at TEXT NOT NULL,
  outcome TEXT
);
ALTER TABLE tool_credentials ADD COLUMN source TEXT NOT NULL DEFAULT 'browser'
  CHECK (source IN ('browser', 'registration'));
