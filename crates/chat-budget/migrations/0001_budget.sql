-- Values are integer micro-USD; never use floating point for ledger balances.
CREATE TABLE IF NOT EXISTS budget_accounts (
    account_id text PRIMARY KEY,
    limit_microusd bigint NOT NULL CHECK (limit_microusd >= 0),
    spent_microusd bigint NOT NULL DEFAULT 0 CHECK (spent_microusd >= 0),
    reserved_microusd bigint NOT NULL DEFAULT 0 CHECK (reserved_microusd >= 0)
);
CREATE TABLE IF NOT EXISTS budget_reservations (
    request_id uuid PRIMARY KEY,
    user_id uuid NOT NULL,
    reserved_microusd bigint NOT NULL CHECK (reserved_microusd > 0),
    actual_microusd bigint CHECK (actual_microusd >= 0),
    state text NOT NULL CHECK (state IN ('reserved', 'in_flight', 'settled', 'released')),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CHECK ((state = 'settled') = (actual_microusd IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS budget_reservations_user_idx ON budget_reservations (user_id, created_at);
-- Nullable for historical ledger entries and non-conversation calls.
ALTER TABLE budget_reservations ADD COLUMN IF NOT EXISTS conversation_id uuid;
ALTER TABLE budget_reservations ADD COLUMN IF NOT EXISTS leaf_id uuid;
CREATE UNIQUE INDEX IF NOT EXISTS budget_one_open_prompt_idx
    ON budget_reservations(user_id, conversation_id, leaf_id)
    WHERE conversation_id IS NOT NULL AND leaf_id IS NOT NULL AND state IN ('reserved', 'in_flight');
