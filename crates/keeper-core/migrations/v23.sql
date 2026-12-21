-- DigitalOcean 多账号管理与节点池（DO Pool）

-- 1. 全局节点池默认配置（单行表）
CREATE TABLE do_pool_settings (
  singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
  default_tag TEXT NOT NULL DEFAULT 'vpn-pool',
  default_size TEXT NOT NULL DEFAULT 's-1vcpu-512mb-10gb',
  default_count INTEGER NOT NULL DEFAULT 10,
  clash_script_path TEXT NOT NULL DEFAULT '',
  api_network_mode TEXT NOT NULL DEFAULT 'account_proxy', -- 'account_proxy' | 'direct' | 'inherit'
  script_name_prefix TEXT NOT NULL DEFAULT '[自建] DO',
  include_hy2_in_script INTEGER NOT NULL DEFAULT 0,
  create_dedicated_group INTEGER NOT NULL DEFAULT 0,
  dedicated_group_name TEXT NOT NULL DEFAULT 'DO 节点池',
  updated_at TEXT NOT NULL
);

-- 2. 预设 VPN 密钥模板（服务端私钥与证书密钥经 AES-256-GCM 加密）
CREATE TABLE do_pool_presets (
  id TEXT PRIMARY KEY,                            -- 例如 "dopreset_<32位hex>"
  name TEXT NOT NULL UNIQUE COLLATE NOCASE,
  is_active INTEGER NOT NULL DEFAULT 0,
  base_image TEXT NOT NULL DEFAULT 'debian-12-x64',
  vless_port INTEGER NOT NULL DEFAULT 56702,
  hy2_port INTEGER NOT NULL DEFAULT 443,
  sni_domain TEXT NOT NULL DEFAULT 'aws.amazon.com',
  source_vps_id TEXT REFERENCES vps_nodes(id) ON DELETE SET NULL,
  reality_public_key TEXT NOT NULL,
  reality_short_id TEXT NOT NULL,
  cert_fingerprint TEXT NOT NULL,                 -- 64 位小写 SHA-256
  key_fingerprint TEXT NOT NULL,                  -- 密钥组合指纹，用于校验快照是否过期
  sealed_secrets TEXT,                            -- AES-256-GCM 密文 JSON: { uuid, privateKey, hy2Pass, certB64, keyB64 }
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE INDEX idx_do_pool_presets_active ON do_pool_presets(is_active);

-- 3. DigitalOcean 账号（每账号独立浏览器 Profile、可选出口代理与加密 API Token）
CREATE TABLE do_accounts (
  id TEXT PRIMARY KEY,                            -- 例如 "doacc_<32位hex>"
  name TEXT NOT NULL UNIQUE COLLATE NOCASE,
  sort_order INTEGER NOT NULL DEFAULT 0,
  enabled INTEGER NOT NULL DEFAULT 1,             -- 是否参与批量拉起
  lifecycle_status TEXT NOT NULL DEFAULT 'active',-- 'active' | 'disabled' | 'closed'
  sealed_api_token TEXT,                          -- AES-256-GCM 密文（dop_v1_...）
  token_hint TEXT,                                -- 脱敏显示（例如 dop_v1_****abcd）
  email TEXT,
  do_account_status TEXT,                         -- DO API 返回的 active / warning / locked
  droplet_limit INTEGER,
  balance_json TEXT,                              -- 缓存余额与本月消耗 JSON
  region TEXT NOT NULL DEFAULT '',                -- 留空自动选可用区
  size TEXT NOT NULL DEFAULT '',                  -- 留空继承全局 default_size
  snapshot_mode TEXT NOT NULL DEFAULT 'auto',     -- 'auto' | 'pinned' | 'cloud_init'
  pinned_snapshot_id TEXT NOT NULL DEFAULT '',
  default_count INTEGER,                          -- NULL 继承全局 default_count
  profile_rel TEXT NOT NULL UNIQUE COLLATE NOCASE,-- 严格限定为 do-profiles/<id>
  browser_engine TEXT NOT NULL DEFAULT 'chrome',  -- 'chrome' | 'edge'
  proxy_id TEXT,                                  -- NULL 表示直连，否则引用 proxy_nodes(id)
  timezone_mode TEXT NOT NULL DEFAULT 'auto',     -- 'auto' | 'fixed'
  locale_mode TEXT NOT NULL DEFAULT 'auto',       -- 'auto' | 'fixed'
  timezone TEXT,
  locale TEXT,
  exit_ip TEXT,
  detected_at TEXT,
  note TEXT NOT NULL DEFAULT '',
  last_synced_at TEXT,
  last_error TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE INDEX idx_do_accounts_sort ON do_accounts(sort_order ASC, created_at ASC);
CREATE INDEX idx_do_accounts_proxy_id ON do_accounts(proxy_id);

-- 4. 各账号 Droplet 快照缓存
CREATE TABLE do_snapshots (
  account_id TEXT NOT NULL REFERENCES do_accounts(id) ON DELETE CASCADE,
  snapshot_id TEXT NOT NULL,
  name TEXT NOT NULL,
  regions_json TEXT NOT NULL DEFAULT '[]',
  size_gb REAL NOT NULL DEFAULT 0,
  min_disk_size INTEGER NOT NULL DEFAULT 0,
  preset_id TEXT REFERENCES do_pool_presets(id) ON DELETE SET NULL,
  preset_key_fingerprint TEXT,
  created_at TEXT,
  synced_at TEXT NOT NULL,
  PRIMARY KEY (account_id, snapshot_id)
);

CREATE INDEX idx_do_snapshots_account ON do_snapshots(account_id);

-- 5. 节点池运行实例缓存（关联本程序分组与代理节点）
CREATE TABLE do_droplets (
  account_id TEXT NOT NULL REFERENCES do_accounts(id) ON DELETE CASCADE,
  droplet_id INTEGER NOT NULL,
  name TEXT NOT NULL,
  region TEXT NOT NULL,
  size_slug TEXT NOT NULL,
  status TEXT NOT NULL,
  public_ipv4 TEXT,
  tags_json TEXT NOT NULL DEFAULT '[]',
  batch_tag TEXT,
  is_temp_mother INTEGER NOT NULL DEFAULT 0,
  preset_id TEXT REFERENCES do_pool_presets(id) ON DELETE SET NULL,
  use_cloud_init INTEGER NOT NULL DEFAULT 0,
  imported_vless_node_id TEXT,
  imported_hy2_node_id TEXT,
  created_at TEXT,
  synced_at TEXT NOT NULL,
  PRIMARY KEY (account_id, droplet_id)
);

CREATE INDEX idx_do_droplets_account ON do_droplets(account_id);
CREATE INDEX idx_do_droplets_batch_tag ON do_droplets(batch_tag);

-- 从常规代理页删除节点时同步解除 DO 实例的代理绑定
CREATE TRIGGER do_droplet_release_deleted_proxy AFTER DELETE ON proxy_nodes
BEGIN
  UPDATE do_droplets
  SET imported_vless_node_id = NULLIF(imported_vless_node_id, OLD.id),
      imported_hy2_node_id = NULLIF(imported_hy2_node_id, OLD.id)
  WHERE imported_vless_node_id = OLD.id OR imported_hy2_node_id = OLD.id;
END;

-- 6. 节点池批量任务日志（脱敏摘要与截断日志，保留最近 30 条）
CREATE TABLE do_pool_runs (
  id TEXT PRIMARY KEY,
  operation_id TEXT,
  action TEXT NOT NULL,                           -- 'sync' | 'build-snapshots' | 'up' | 'down' | 'recreate' | 'import-proxies' | 'verify'
  status TEXT NOT NULL,                           -- 'running' | 'succeeded' | 'failed' | 'cancelled'
  summary_json TEXT,
  log_excerpt TEXT,                               -- 已脱敏日志（上限 64KB）
  error_message TEXT,
  started_at TEXT NOT NULL,
  finished_at TEXT
);

CREATE INDEX idx_do_pool_runs_started_at ON do_pool_runs(started_at DESC);
