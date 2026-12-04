
CREATE TABLE account_plans (
  account_id TEXT PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
  sealed_token TEXT,
  plan_type TEXT,
  checked_at TEXT,
  check_detail TEXT
);
CREATE TRIGGER clear_plan_on_email_change AFTER UPDATE OF email ON accounts
WHEN lower(trim(coalesce(OLD.email, ''))) <> lower(trim(coalesce(NEW.email, '')))
BEGIN
  DELETE FROM account_plans WHERE account_id = NEW.id;
END;
