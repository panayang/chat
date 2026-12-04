CREATE TABLE IF NOT EXISTS stored_conversations (
    owner_id uuid NOT NULL REFERENCES auth_users(id),
    conversation_id uuid NOT NULL,
    revision bigint NOT NULL CHECK (revision >= 0),
    ciphertext bytea NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (owner_id, conversation_id)
);
CREATE TABLE IF NOT EXISTS conversation_shares (
    id uuid PRIMARY KEY,
    owner_id uuid NOT NULL,
    conversation_id uuid NOT NULL,
    token_digest bytea NOT NULL UNIQUE CHECK (octet_length(token_digest) = 32),
    recipient_id uuid REFERENCES auth_users(id),
    ciphertext bytea NOT NULL,
    expires_at timestamptz NOT NULL,
    revoked_at timestamptz,
    FOREIGN KEY (owner_id, conversation_id) REFERENCES stored_conversations(owner_id, conversation_id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS conversation_shares_owner_idx ON conversation_shares(owner_id, conversation_id);
-- Existing shares were issued in generation zero.
ALTER TABLE conversation_shares ADD COLUMN IF NOT EXISTS owner_generation bigint NOT NULL DEFAULT 0 CHECK (owner_generation >= 0);
