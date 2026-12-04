
CREATE TABLE temporary_windows (
  id TEXT PRIMARY KEY,
  proxy_id TEXT REFERENCES proxy_nodes(id) ON DELETE RESTRICT,
  config_json TEXT NOT NULL
);
