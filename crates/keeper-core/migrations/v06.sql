
ALTER TABLE app_settings ADD COLUMN scheduled_promo_check_enabled INTEGER NOT NULL DEFAULT 1
  CHECK (scheduled_promo_check_enabled IN (0, 1));
