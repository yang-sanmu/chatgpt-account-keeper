import { createHash } from "node:crypto";

export const SCHEMA_VERSION = 19;

const SCHEMA_V1 = String.raw`
CREATE TABLE IF NOT EXISTS command_receipts (
  command_id TEXT PRIMARY KEY,
  method TEXT NOT NULL,
  response_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_command_receipts_expires ON command_receipts(expires_at);

CREATE TABLE IF NOT EXISTS app_settings (
  singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
  interval_minutes INTEGER NOT NULL DEFAULT 180 CHECK (interval_minutes > 0),
  jitter_minutes INTEGER NOT NULL DEFAULT 30 CHECK (jitter_minutes >= 0),
  headless INTEGER NOT NULL DEFAULT 1 CHECK (headless IN (0, 1)),
  status_check_minutes INTEGER NOT NULL DEFAULT 15 CHECK (status_check_minutes > 0),
  status_check_on_startup INTEGER NOT NULL DEFAULT 1 CHECK (status_check_on_startup IN (0, 1)),
  open_page_timeout_minutes INTEGER NOT NULL DEFAULT 0 CHECK (open_page_timeout_minutes >= 0),
  profile_auto_clean_enabled INTEGER NOT NULL DEFAULT 1 CHECK (profile_auto_clean_enabled IN (0, 1)),
  scheduler_enabled INTEGER NOT NULL DEFAULT 0 CHECK (scheduler_enabled IN (0, 1)),
  legacy_extra_json TEXT
);
INSERT OR IGNORE INTO app_settings(singleton_id) VALUES (1);

CREATE TABLE IF NOT EXISTS proxy_settings (
  singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
  subscription_url TEXT,
  subscription_updated_at TEXT,
  mihomo_path TEXT,
  clash_verge_dir TEXT,
  legacy_extra_json TEXT
);
INSERT OR IGNORE INTO proxy_settings(singleton_id) VALUES (1);

CREATE TABLE IF NOT EXISTS proxy_nodes (
  id TEXT PRIMARY KEY,
  sort_order INTEGER NOT NULL,
  name TEXT NOT NULL,
  raw_json TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  missing INTEGER NOT NULL DEFAULT 0 CHECK (missing IN (0, 1)),
  legacy_extra_json TEXT
);
CREATE INDEX IF NOT EXISTS idx_proxy_nodes_order ON proxy_nodes(sort_order);

CREATE TABLE IF NOT EXISTS groups (
  id TEXT PRIMARY KEY,
  sort_order INTEGER NOT NULL,
  name TEXT NOT NULL UNIQUE,
  proxy_id TEXT REFERENCES proxy_nodes(id) ON UPDATE CASCADE ON DELETE SET NULL,
  timezone TEXT,
  locale TEXT,
  timezone_manual INTEGER NOT NULL DEFAULT 0 CHECK (timezone_manual IN (0, 1)),
  legacy_extra_json TEXT
);
CREATE INDEX IF NOT EXISTS idx_groups_order ON groups(sort_order);

CREATE TABLE IF NOT EXISTS conversation_sets (
  id TEXT PRIMARY KEY,
  sort_order INTEGER NOT NULL,
  topic TEXT NOT NULL,
  min_rounds INTEGER NOT NULL CHECK (min_rounds >= 0),
  max_rounds INTEGER NOT NULL CHECK (max_rounds >= min_rounds),
  legacy_extra_json TEXT
);
CREATE INDEX IF NOT EXISTS idx_conversation_sets_order ON conversation_sets(sort_order);

CREATE TABLE IF NOT EXISTS accounts (
  id TEXT PRIMARY KEY,
  sort_order INTEGER NOT NULL,
  note TEXT NOT NULL DEFAULT '',
  profile_name TEXT NOT NULL UNIQUE,
  group_id TEXT REFERENCES groups(id) ON UPDATE CASCADE ON DELETE SET NULL,
  enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
  email TEXT,
  gpt_name TEXT,
  switch_rule TEXT NOT NULL DEFAULT 'random' CHECK (switch_rule IN ('random', 'sequential')),
  min_windows INTEGER NOT NULL DEFAULT 1 CHECK (min_windows > 0),
  max_windows INTEGER NOT NULL DEFAULT 3 CHECK (max_windows >= min_windows),
  rotation_current_set TEXT,
  rotation_windows_done INTEGER NOT NULL DEFAULT 0 CHECK (rotation_windows_done >= 0),
  rotation_windows_target INTEGER NOT NULL DEFAULT 0 CHECK (rotation_windows_target >= 0),
  legacy_extra_json TEXT
);
CREATE INDEX IF NOT EXISTS idx_accounts_order ON accounts(sort_order);
CREATE INDEX IF NOT EXISTS idx_accounts_group ON accounts(group_id);

CREATE TABLE IF NOT EXISTS account_status (
  account_id TEXT PRIMARY KEY REFERENCES accounts(id) ON UPDATE CASCADE ON DELETE CASCADE,
  state TEXT,
  email TEXT,
  detail TEXT,
  checked_at TEXT,
  last_check_state TEXT,
  last_check_detail TEXT,
  confirmed_state TEXT,
  confirmed_at TEXT,
  consecutive_unknowns INTEGER NOT NULL DEFAULT 0 CHECK (consecutive_unknowns >= 0),
  unknown_since TEXT,
  stale INTEGER NOT NULL DEFAULT 1 CHECK (stale IN (0, 1)),
  legacy_extra_json TEXT
);

CREATE TABLE IF NOT EXISTS scheduler_state (
  account_id TEXT PRIMARY KEY REFERENCES accounts(id) ON UPDATE CASCADE ON DELETE CASCADE,
  next_at TEXT,
  last_at TEXT,
  last_result_state TEXT,
  last_result_json TEXT
);

CREATE TABLE IF NOT EXISTS run_history (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  account_id TEXT,
  source TEXT NOT NULL DEFAULT 'legacy',
  finished_at TEXT,
  ok INTEGER CHECK (ok IS NULL OR ok IN (0, 1)),
  prompt TEXT,
  reply TEXT,
  error TEXT,
  payload_json TEXT NOT NULL,
  legacy_file TEXT,
  legacy_line INTEGER
);
CREATE INDEX IF NOT EXISTS idx_run_history_account_time ON run_history(account_id, finished_at DESC);

CREATE TABLE IF NOT EXISTS profile_maintenance_state (
  profile_name TEXT PRIMARY KEY,
  last_scanned_at TEXT,
  last_cleaned_at TEXT,
  size_bytes INTEGER,
  cache_bytes INTEGER,
  state_json TEXT
);

CREATE TABLE IF NOT EXISTS profile_fs_operations (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  profile_name TEXT NOT NULL,
  state TEXT NOT NULL,
  source_path TEXT,
  target_path TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  error_json TEXT
);
CREATE INDEX IF NOT EXISTS idx_profile_fs_operations_state ON profile_fs_operations(state);

CREATE TABLE IF NOT EXISTS migration_imports (
  id TEXT PRIMARY KEY,
  source_fingerprint TEXT NOT NULL UNIQUE,
  source_root TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('running', 'completed', 'failed')),
  manifest_json TEXT NOT NULL,
  counts_json TEXT,
  started_at TEXT NOT NULL,
  completed_at TEXT,
  app_version TEXT
);

CREATE TABLE IF NOT EXISTS migration_rejects (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  migration_id TEXT NOT NULL REFERENCES migration_imports(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  source_path TEXT,
  line_number INTEGER,
  raw_text TEXT,
  error TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_migration_rejects_import ON migration_rejects(migration_id);

INSERT OR IGNORE INTO app_settings(singleton_id) VALUES (1);
INSERT OR IGNORE INTO proxy_settings(singleton_id) VALUES (1);
`;

// Operation 之前只存在内存里：Agent 重启后所有任务结果和错误详情一起消失，
// 而"活动任务/错误中心"恰恰是用户排查失败的唯一入口。这里让它落库。
const SCHEMA_V2 = String.raw`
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
`;

// 早期原生端迁移把旧网页自动生成的 topic_xxxxxxxx 原样写进了主键，随后只能在
// 各页面临时隐藏它。这里一次性修正已经完成过旧版导入的数据库；新导入则由迁移
// 计划在写库前完成同样的映射。候选序号会避开已有人工标识和重复主题。
const SCHEMA_V3 = String.raw`
CREATE TEMP TABLE _legacy_conversation_id_map (
  legacy_id TEXT PRIMARY KEY,
  new_id TEXT NOT NULL UNIQUE
);

WITH RECURSIVE
generated AS (
  SELECT
    id AS legacy_id,
    CASE WHEN trim(topic) <> '' THEN trim(topic) ELSE '未命名会话' END AS base,
    row_number() OVER (
      PARTITION BY CASE WHEN trim(topic) <> '' THEN trim(topic) ELSE '未命名会话' END
      ORDER BY sort_order, id
    ) AS ordinal
  FROM conversation_sets
  WHERE EXISTS (SELECT 1 FROM migration_imports WHERE state = 'completed')
    AND length(id) = 14
    AND lower(substr(id, 1, 6)) = 'topic_'
    AND substr(id, 7) NOT GLOB '*[^A-Za-z0-9]*'
),
candidate_numbers(number) AS (
  VALUES (1)
  UNION ALL
  SELECT number + 1
  FROM candidate_numbers
  WHERE number <= (SELECT count(*) FROM conversation_sets)
),
candidate_names AS (
  SELECT
    bases.base,
    candidate_numbers.number,
    CASE
      WHEN candidate_numbers.number = 1 THEN bases.base
      ELSE bases.base || ' (' || candidate_numbers.number || ')'
    END AS candidate
  FROM (SELECT DISTINCT base FROM generated) AS bases
  CROSS JOIN candidate_numbers
),
available AS (
  SELECT
    base,
    candidate,
    row_number() OVER (PARTITION BY base ORDER BY number) AS ordinal
  FROM candidate_names
  WHERE NOT EXISTS (
    SELECT 1
    FROM conversation_sets AS existing
    WHERE existing.id = candidate_names.candidate
      AND NOT (
        length(existing.id) = 14
        AND lower(substr(existing.id, 1, 6)) = 'topic_'
        AND substr(existing.id, 7) NOT GLOB '*[^A-Za-z0-9]*'
      )
  )
    AND (
      candidate_names.candidate = candidate_names.base
      OR NOT EXISTS (
        SELECT 1
        FROM generated AS reserved
        WHERE reserved.base = candidate_names.candidate
      )
    )
)
INSERT INTO _legacy_conversation_id_map(legacy_id, new_id)
SELECT generated.legacy_id, available.candidate
FROM generated
JOIN available USING (base, ordinal);

UPDATE accounts
SET rotation_current_set = (
  SELECT new_id
  FROM _legacy_conversation_id_map
  WHERE legacy_id = accounts.rotation_current_set
)
WHERE length(rotation_current_set) = 14
  AND lower(substr(rotation_current_set, 1, 6)) = 'topic_'
  AND substr(rotation_current_set, 7) NOT GLOB '*[^A-Za-z0-9]*'
  AND EXISTS (SELECT 1 FROM migration_imports WHERE state = 'completed');

UPDATE scheduler_state
SET last_result_json = json_set(
  last_result_json,
  '$.setName',
  COALESCE(
    (
      SELECT new_id
      FROM _legacy_conversation_id_map
      WHERE legacy_id = json_extract(scheduler_state.last_result_json, '$.setName')
    ),
    CASE
      WHEN trim(COALESCE(json_extract(last_result_json, '$.topic'), '')) <> ''
        THEN trim(json_extract(last_result_json, '$.topic'))
      ELSE '未命名会话'
    END
  )
)
WHERE json_valid(last_result_json)
  AND length(json_extract(last_result_json, '$.setName')) = 14
  AND lower(substr(json_extract(last_result_json, '$.setName'), 1, 6)) = 'topic_'
  AND substr(json_extract(last_result_json, '$.setName'), 7) NOT GLOB '*[^A-Za-z0-9]*'
  AND EXISTS (SELECT 1 FROM migration_imports WHERE state = 'completed');

UPDATE run_history
SET payload_json = json_set(
  payload_json,
  '$.setName',
  COALESCE(
    (
      SELECT new_id
      FROM _legacy_conversation_id_map
      WHERE legacy_id = json_extract(run_history.payload_json, '$.setName')
    ),
    CASE
      WHEN trim(COALESCE(json_extract(payload_json, '$.topic'), '')) <> ''
        THEN trim(json_extract(payload_json, '$.topic'))
      ELSE '未命名会话'
    END
  )
)
WHERE source = 'legacy'
  AND json_valid(payload_json)
  AND length(json_extract(payload_json, '$.setName')) = 14
  AND lower(substr(json_extract(payload_json, '$.setName'), 1, 6)) = 'topic_'
  AND substr(json_extract(payload_json, '$.setName'), 7) NOT GLOB '*[^A-Za-z0-9]*'
  AND EXISTS (SELECT 1 FROM migration_imports WHERE state = 'completed');

CREATE TEMP TABLE _legacy_conversation_rows AS
SELECT
  mapping.new_id AS id,
  conversation_sets.sort_order,
  conversation_sets.topic,
  conversation_sets.min_rounds,
  conversation_sets.max_rounds,
  conversation_sets.legacy_extra_json
FROM conversation_sets
JOIN _legacy_conversation_id_map AS mapping ON mapping.legacy_id = conversation_sets.id;

DELETE FROM conversation_sets
WHERE id IN (SELECT legacy_id FROM _legacy_conversation_id_map);

INSERT INTO conversation_sets(id, sort_order, topic, min_rounds, max_rounds, legacy_extra_json)
SELECT id, sort_order, topic, min_rounds, max_rounds, legacy_extra_json
FROM _legacy_conversation_rows;

DROP TABLE _legacy_conversation_rows;
DROP TABLE _legacy_conversation_id_map;
`;

// 优惠资格跟登录健康状态使用同一次浏览器巡检，但有独立的可信时间与失败迟滞。
// 不把它塞进 legacy_extra_json：账号列表和筛选都需要稳定、可校验的结构化字段。
const SCHEMA_V4 = String.raw`
ALTER TABLE account_status ADD COLUMN promo_eligibility TEXT
  CHECK (promo_eligibility IS NULL OR promo_eligibility IN ('free_trial', 'half_price', 'both', 'none'));
ALTER TABLE account_status ADD COLUMN promo_checked_at TEXT;
ALTER TABLE account_status ADD COLUMN promo_stale INTEGER NOT NULL DEFAULT 0
  CHECK (promo_stale IN (0, 1));
ALTER TABLE account_status ADD COLUMN promo_check_detail TEXT;
`;

// 已执行的迁移内容不可修改；后续调整必须追加新版本，避免校验和阻断启动。
const SCHEMA_V5 = String.raw`
ALTER TABLE app_settings ADD COLUMN status_check_enabled INTEGER NOT NULL DEFAULT 0 CHECK (status_check_enabled IN (0, 1));
ALTER TABLE app_settings ADD COLUMN promo_check_enabled INTEGER NOT NULL DEFAULT 0 CHECK (promo_check_enabled IN (0, 1));
UPDATE app_settings SET status_check_on_startup=0, profile_auto_clean_enabled=0;
`;

// 自动调度会复用已经打开的 Chrome 检查优惠资格，不依赖后台状态巡检。
// 默认开启，让升级用户即使关闭了巡检，也能在正常调度时补齐优惠信息。
const SCHEMA_V6 = String.raw`
ALTER TABLE app_settings ADD COLUMN scheduled_promo_check_enabled INTEGER NOT NULL DEFAULT 1
  CHECK (scheduled_promo_check_enabled IN (0, 1));
`;

// Independent environment management can ship before the M1 network gate.
// Strict network policy/journal tables will be appended with the verified runtime.
const SCHEMA_V7 = String.raw`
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
`;

const SCHEMA_V8 = String.raw`
ALTER TABLE proxy_settings ADD COLUMN network_config_json TEXT NOT NULL
  DEFAULT '{"mode":"system","relayProxyId":null,"systemProxyUrl":null,"outboundInterface":null}';
`;

// These migrations were already applied by the toolkit/register-flow branch.
// Preserve their original SQL and checksums when returning to main.
const SCHEMA_V9 = String.raw`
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
`;

const SCHEMA_V10 = String.raw`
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
`;

const SCHEMA_V11 = String.raw`
CREATE TABLE temporary_windows (
  id TEXT PRIMARY KEY,
  proxy_id TEXT REFERENCES proxy_nodes(id) ON DELETE RESTRICT,
  config_json TEXT NOT NULL
);
`;

const SCHEMA_V12 = String.raw`
CREATE TABLE icloud_state (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  data_json TEXT NOT NULL
);
`;

const SCHEMA_V13 = String.raw`
CREATE TABLE account_plans (
  account_id TEXT PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
  sealed_token TEXT,
  plan_type TEXT,
  checked_at TEXT,
  check_detail TEXT
);
CREATE TRIGGER clear_plan_on_email_change AFTER UPDATE OF email ON accounts
WHEN lower(trim(coalesce(OLD.email, ''))) <> lower(trim(coalesce(NEW.email, '')))
BEGIN
  DELETE FROM account_plans WHERE account_id = NEW.id;
END;
`;

const SCHEMA_V14 = String.raw`
CREATE TABLE proxy_subscriptions (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  url TEXT UNIQUE,
  updated_at TEXT,
  attempted_at TEXT,
  error TEXT
);
ALTER TABLE proxy_nodes ADD COLUMN source_id TEXT REFERENCES proxy_subscriptions(id) DEFERRABLE INITIALLY DEFERRED;
ALTER TABLE proxy_nodes ADD COLUMN port_slot INTEGER;
CREATE INDEX idx_proxy_nodes_source ON proxy_nodes(source_id);

INSERT INTO proxy_subscriptions(id, name, url, updated_at)
SELECT 'legacy-subscription',
       CASE WHEN subscription_url IS NULL OR trim(subscription_url) = '' THEN '旧节点' ELSE '原有订阅' END,
       nullif(trim(subscription_url), ''), subscription_updated_at
FROM proxy_settings
WHERE nullif(trim(subscription_url), '') IS NOT NULL
   OR EXISTS (SELECT 1 FROM proxy_nodes WHERE substr(id, 1, 7) <> 'custom_');
UPDATE proxy_nodes SET source_id = 'legacy-subscription' WHERE substr(id, 1, 7) <> 'custom_';
WITH slots AS (SELECT id, row_number() OVER (ORDER BY sort_order, id) - 1 AS slot FROM proxy_nodes)
UPDATE proxy_nodes SET port_slot = (SELECT slot FROM slots WHERE slots.id = proxy_nodes.id);
UPDATE proxy_settings SET subscription_url = NULL, subscription_updated_at = NULL;
`;

const SCHEMA_V15 = String.raw`
ALTER TABLE proxy_subscriptions ADD COLUMN link_revision INTEGER NOT NULL DEFAULT 0;
`;

const SCHEMA_V16 = `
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
`;

const SCHEMA_V17 = String.raw`
ALTER TABLE proxy_nodes ADD COLUMN custom_name TEXT;
`;

const SCHEMA_V18 = String.raw`
ALTER TABLE proxy_nodes ADD COLUMN direct_outbound INTEGER NOT NULL DEFAULT 0 CHECK (direct_outbound IN (0, 1));
`;

// 临时窗口回收站刻意不加 proxy_id 外键约束，避免已进回收站的窗口阻塞代理节点删除或订阅更新；
// 恢复时再校验或重新选择出口节点。主页自定义预设独立落库，随数据目录持久保存。
const SCHEMA_V19 = String.raw`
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
`;

export const MIGRATIONS = Object.freeze([
  Object.freeze({
    version: 1,
    name: "initial-agent-schema",
    sql: SCHEMA_V1,
    checksum: createHash("sha256").update(SCHEMA_V1).digest("hex"),
  }),
  Object.freeze({
    version: 2,
    name: "durable-operations",
    sql: SCHEMA_V2,
    checksum: createHash("sha256").update(SCHEMA_V2).digest("hex"),
  }),
  Object.freeze({
    version: 3,
    name: "normalize-legacy-conversation-ids",
    sql: SCHEMA_V3,
    checksum: createHash("sha256").update(SCHEMA_V3).digest("hex"),
  }),
  Object.freeze({
    version: 4,
    name: "account-promo-eligibility",
    sql: SCHEMA_V4,
    checksum: createHash("sha256").update(SCHEMA_V4).digest("hex"),
  }),
  Object.freeze({ version: 5, name: "opt-in-automation", sql: SCHEMA_V5, checksum: createHash("sha256").update(SCHEMA_V5).digest("hex") }),
  Object.freeze({ version: 6, name: "scheduled-promo-check", sql: SCHEMA_V6, checksum: createHash("sha256").update(SCHEMA_V6).digest("hex") }),
  Object.freeze({ version: 7, name: "account-environments", sql: SCHEMA_V7, checksum: createHash("sha256").update(SCHEMA_V7).digest("hex") }),
  Object.freeze({ version: 8, name: "network-connection-modes", sql: SCHEMA_V8, checksum: createHash("sha256").update(SCHEMA_V8).digest("hex") }),
  Object.freeze({ version: 9, name: "toolkit", sql: SCHEMA_V9, checksum: createHash("sha256").update(SCHEMA_V9).digest("hex") }),
  Object.freeze({ version: 10, name: "register-flow", sql: SCHEMA_V10, checksum: createHash("sha256").update(SCHEMA_V10).digest("hex") }),
  Object.freeze({ version: 11, name: "temporary-windows", sql: SCHEMA_V11, checksum: createHash("sha256").update(SCHEMA_V11).digest("hex") }),
  Object.freeze({ version: 12, name: "icloud-hide-my-email", sql: SCHEMA_V12, checksum: createHash("sha256").update(SCHEMA_V12).digest("hex") }),
  Object.freeze({ version: 13, name: "account-plans", sql: SCHEMA_V13, checksum: createHash("sha256").update(SCHEMA_V13).digest("hex") }),
  Object.freeze({ version: 14, name: "proxy-subscriptions", sql: SCHEMA_V14, checksum: createHash("sha256").update(SCHEMA_V14).digest("hex") }),
  Object.freeze({ version: 15, name: "proxy-subscription-link-revision", sql: SCHEMA_V15, checksum: createHash("sha256").update(SCHEMA_V15).digest("hex") }),
  Object.freeze({ version: 16, name: "mail-settings-and-account-credentials", sql: SCHEMA_V16, checksum: createHash("sha256").update(SCHEMA_V16).digest("hex") }),
  Object.freeze({ version: 17, name: "proxy-node-custom-names", sql: SCHEMA_V17, checksum: createHash("sha256").update(SCHEMA_V17).digest("hex") }),
  Object.freeze({ version: 18, name: "proxy-node-direct-outbound", sql: SCHEMA_V18, checksum: createHash("sha256").update(SCHEMA_V18).digest("hex") }),
  Object.freeze({ version: 19, name: "temporary-windows-trash-and-homepage-presets", sql: SCHEMA_V19, checksum: createHash("sha256").update(SCHEMA_V19).digest("hex") }),
]);

export const MIGRATION_LEDGER_SQL = String.raw`
CREATE TABLE IF NOT EXISTS schema_migrations (
  version INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  checksum TEXT NOT NULL,
  applied_at TEXT NOT NULL,
  app_version TEXT
);
`;
