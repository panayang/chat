ALTER TABLE budget_accounts
    ADD COLUMN IF NOT EXISTS period_days integer NOT NULL DEFAULT 30 CHECK (period_days >= 0);
ALTER TABLE budget_accounts
    ADD COLUMN IF NOT EXISTS period_start timestamptz NOT NULL DEFAULT clock_timestamp();
ALTER TABLE budget_accounts
    ADD COLUMN IF NOT EXISTS default_user_limit_microusd bigint CHECK (default_user_limit_microusd IS NULL OR default_user_limit_microusd >= 0);
