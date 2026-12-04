
ALTER TABLE proxy_nodes ADD COLUMN direct_outbound INTEGER NOT NULL DEFAULT 0 CHECK (direct_outbound IN (0, 1));
