CREATE TABLE IF NOT EXISTS auth_piv_credentials (
    id uuid PRIMARY KEY,
    user_id uuid NOT NULL REFERENCES auth_users(id),
    label text NOT NULL,
    subject_cn text NOT NULL,
    sha256_fingerprint bytea NOT NULL UNIQUE CHECK (octet_length(sha256_fingerprint) = 32),
    created_at timestamptz NOT NULL DEFAULT now(),
    revoked_at timestamptz
);
CREATE INDEX IF NOT EXISTS auth_piv_user_idx ON auth_piv_credentials(user_id);
