-- DO 节点池账号级区域与机型目录缓存（来自 DigitalOcean /v2/regions 与 /v2/sizes）
ALTER TABLE do_accounts ADD COLUMN catalog_json TEXT;
