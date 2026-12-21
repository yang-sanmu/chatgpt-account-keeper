-- 1. 已纳管的自建 VPS 节点（配置、状态与加密凭据）
CREATE TABLE vps_nodes (
  id TEXT PRIMARY KEY,                            -- 例如 "vps_<32位hex>"
  tag TEXT NOT NULL UNIQUE COLLATE NOCASE,        -- 多机标签，如 "US-1" / "VPS-255-95"
  host TEXT NOT NULL,                             -- 服务器公网 IPv4 或域名
  ssh_port INTEGER NOT NULL DEFAULT 22,
  ssh_user TEXT NOT NULL DEFAULT 'root',
  ssh_auth_type TEXT NOT NULL DEFAULT 'key_file', -- 'key_file' | 'key_text' | 'password'
  ssh_key_path TEXT,                              -- key_file 模式下本地路径（非密文）
  save_ssh_secret INTEGER NOT NULL DEFAULT 0,     -- 默认 0（不落盘 SSH 密码/私钥内容）
  sealed_ssh_secret TEXT,                         -- AES-256-GCM 密文 JSON: { password?, privateKeyPem?, passphrase?, sudoPassword? }

  -- 部署参数
  vless_port INTEGER NOT NULL DEFAULT 56702,
  hy2_port INTEGER NOT NULL DEFAULT 443,
  sni_domain TEXT NOT NULL DEFAULT 'aws.amazon.com',
  optimize_system INTEGER NOT NULL DEFAULT 1,     -- 是否执行 Swap/BBR/journald 系统优化（默认开启，老机可关闭）
  clone_source_id TEXT REFERENCES vps_nodes(id) ON DELETE SET NULL,

  -- 公开/非私密正交状态（拆清部署、验机、复验与代理导入状态，不再揉成单一 status）
  deploy_status TEXT NOT NULL DEFAULT 'draft',    -- 'draft' | 'deploying' | 'deployed' | 'interrupted' | 'failed'
  probe_status TEXT NOT NULL DEFAULT 'untested',  -- 'untested' | 'clean' | 'warning' | 'failed'
  verify_status TEXT NOT NULL DEFAULT 'untested', -- 'untested' | 'passed' | 'partial' | 'failed'
  proxy_import_status TEXT NOT NULL DEFAULT 'not_imported', -- 'not_imported' | 'imported' | 'outdated'
  detected_ip TEXT,
  sing_box_version TEXT,
  reality_public_key TEXT,
  reality_short_id TEXT,
  cert_fingerprint TEXT,                          -- 64 位小写 SHA-256
  last_probe_json TEXT,                           -- 最近一次验机结果 JSON（分项：TCP/SSH Banner、TLS、HTTP、直出网卡）
  last_probe_at TEXT,
  last_verify_json TEXT,                          -- 最近一次部署后复验结果 JSON（Reality 握手 + mihomo VLESS/Hy2 实测 + 出口 IP）
  last_verify_at TEXT,
  last_deployed_at TEXT,
  last_error_code TEXT,
  last_error_message TEXT,

  -- 关联的本程序「分组与代理」自定义节点 ID（支持「换机替换」原地更新并保留分组绑定）
  imported_vless_node_id TEXT,
  imported_hy2_node_id TEXT,

  -- 高敏部署产物（全量 AES-256-GCM 加密，仅在导出/克隆/导入时内存解封；服务端私钥绝不离开本列）
  -- 密文内含 UUID、Reality 密钥对、Hy2 密码和证书、证书私钥及版本信息。
  sealed_deploy_secrets TEXT,

  note TEXT NOT NULL DEFAULT '',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE INDEX idx_vps_nodes_deploy_status ON vps_nodes(deploy_status);
CREATE INDEX idx_vps_nodes_updated_at ON vps_nodes(updated_at DESC);

-- Deleting from the regular proxy screen must also release VPS ownership.
CREATE TRIGGER vps_release_deleted_proxy AFTER DELETE ON proxy_nodes
BEGIN
  UPDATE vps_nodes
  SET imported_vless_node_id = NULLIF(imported_vless_node_id, OLD.id),
      imported_hy2_node_id = NULLIF(imported_hy2_node_id, OLD.id),
      proxy_import_status = CASE
        WHEN NULLIF(imported_vless_node_id, OLD.id) IS NULL
         AND NULLIF(imported_hy2_node_id, OLD.id) IS NULL THEN 'not_imported'
        ELSE 'outdated'
      END
  WHERE imported_vless_node_id = OLD.id OR imported_hy2_node_id = OLD.id;
END;

-- 2. 应用内独立 SSH Host Key (TOFU) 指纹库（不污染用户 ~/.ssh/known_hosts）
CREATE TABLE vps_known_hosts (
  host TEXT NOT NULL,
  port INTEGER NOT NULL,
  key_type TEXT NOT NULL,                         -- 如 ssh-ed25519 / rsa-sha2-256
  fingerprint_sha256 TEXT NOT NULL,               -- "SHA256:..."
  public_key_base64 TEXT NOT NULL,
  first_seen_at TEXT NOT NULL,
  last_seen_at TEXT NOT NULL,
  PRIMARY KEY (host, port)
);

-- 3. 部署与验机历史（脱敏摘要与截断日志，单机保留最近 20 条）
CREATE TABLE vps_deploy_runs (
  id TEXT PRIMARY KEY,
  vps_id TEXT NOT NULL REFERENCES vps_nodes(id) ON DELETE CASCADE,
  operation_id TEXT,
  action TEXT NOT NULL,                           -- 'probe' | 'deploy' | 'verify' | 'diagnose'
  status TEXT NOT NULL,                           -- 'running' | 'succeeded' | 'failed' | 'cancelled'
  summary_json TEXT,
  log_excerpt TEXT,                               -- 已脱敏日志（上限 64KB）
  error_code TEXT,
  error_message TEXT,
  started_at TEXT NOT NULL,
  finished_at TEXT
);

CREATE INDEX idx_vps_deploy_runs_vps_id ON vps_deploy_runs(vps_id, started_at DESC);
