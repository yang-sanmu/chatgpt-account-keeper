
ALTER TABLE app_settings ADD COLUMN status_check_enabled INTEGER NOT NULL DEFAULT 0 CHECK (status_check_enabled IN (0, 1));
ALTER TABLE app_settings ADD COLUMN promo_check_enabled INTEGER NOT NULL DEFAULT 0 CHECK (promo_check_enabled IN (0, 1));
UPDATE app_settings SET status_check_on_startup=0, profile_auto_clean_enabled=0;
