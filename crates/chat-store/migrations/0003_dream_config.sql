CREATE TABLE IF NOT EXISTS stored_dream_config (
    owner_id uuid PRIMARY KEY REFERENCES auth_users(id) ON DELETE CASCADE,
    enabled boolean NOT NULL DEFAULT false,
    interval_seconds bigint NOT NULL DEFAULT 86400 CHECK (interval_seconds BETWEEN 60 AND 31536000),
    next_due_at timestamptz,
    last_run_at timestamptz
);
CREATE INDEX IF NOT EXISTS stored_dream_config_due_idx
    ON stored_dream_config(next_due_at)
    WHERE enabled = true;
