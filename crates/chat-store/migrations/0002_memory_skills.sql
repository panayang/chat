CREATE TABLE IF NOT EXISTS stored_memories (
    owner_id uuid PRIMARY KEY REFERENCES auth_users(id),
    revision bigint NOT NULL CHECK (revision >= 0),
    ciphertext bytea NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE TABLE IF NOT EXISTS stored_skills (
    owner_id uuid PRIMARY KEY REFERENCES auth_users(id),
    revision bigint NOT NULL CHECK (revision >= 0),
    ciphertext bytea NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
