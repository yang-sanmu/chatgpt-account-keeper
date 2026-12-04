
ALTER TABLE proxy_settings ADD COLUMN network_config_json TEXT NOT NULL
  DEFAULT '{"mode":"system","relayProxyId":null,"systemProxyUrl":null,"outboundInterface":null}';
