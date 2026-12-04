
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
