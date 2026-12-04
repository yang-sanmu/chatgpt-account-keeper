
ALTER TABLE account_status ADD COLUMN promo_eligibility TEXT
  CHECK (promo_eligibility IS NULL OR promo_eligibility IN ('free_trial', 'half_price', 'both', 'none'));
ALTER TABLE account_status ADD COLUMN promo_checked_at TEXT;
ALTER TABLE account_status ADD COLUMN promo_stale INTEGER NOT NULL DEFAULT 0
  CHECK (promo_stale IN (0, 1));
ALTER TABLE account_status ADD COLUMN promo_check_detail TEXT;
