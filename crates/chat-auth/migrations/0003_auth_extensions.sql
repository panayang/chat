CREATE TABLE IF NOT EXISTS auth_webauthn_ceremonies (
    id uuid PRIMARY KEY,
    user_id uuid REFERENCES auth_users(id) ON DELETE CASCADE,
    purpose text NOT NULL,
    challenge_json text NOT NULL,
    expires_at timestamptz NOT NULL
);
CREATE INDEX IF NOT EXISTS auth_webauthn_ceremonies_user_idx ON auth_webauthn_ceremonies(user_id);
CREATE INDEX IF NOT EXISTS auth_webauthn_ceremonies_expires_idx ON auth_webauthn_ceremonies(expires_at);

ALTER TABLE auth_sessions ADD COLUMN IF NOT EXISTS rotated_from uuid;

ALTER TABLE auth_piv_credentials
    ADD COLUMN IF NOT EXISTS spki_sha256_fingerprint bytea
    CHECK (spki_sha256_fingerprint IS NULL OR octet_length(spki_sha256_fingerprint) = 32);

ALTER TABLE auth_security_events DROP CONSTRAINT IF EXISTS auth_security_events_kind_check;
ALTER TABLE auth_security_events ADD CONSTRAINT auth_security_events_kind_check CHECK (
    kind IN (
        'passkey_added', 'passkey_revoked', 'passkey_restored',
        'session_started', 'session_revoked', 'session_restored',
        'totp_activated',
        'piv_added', 'piv_revoked', 'piv_restored',
        'account_disabled', 'account_reenabled'
    )
);

CREATE OR REPLACE FUNCTION chat_auth_log_security_event() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE event_kind text;
DECLARE event_user uuid;
BEGIN
    IF TG_TABLE_NAME='auth_passkeys' THEN
        event_user := NEW.user_id;
        IF TG_OP='INSERT' THEN event_kind := 'passkey_added';
        ELSIF OLD.revoked_at IS NULL AND NEW.revoked_at IS NOT NULL THEN event_kind := 'passkey_revoked';
        ELSIF OLD.revoked_at IS NOT NULL AND NEW.revoked_at IS NULL THEN event_kind := 'passkey_restored';
        END IF;
    ELSIF TG_TABLE_NAME='auth_piv_credentials' THEN
        event_user := NEW.user_id;
        IF TG_OP='INSERT' THEN event_kind := 'piv_added';
        ELSIF OLD.revoked_at IS NULL AND NEW.revoked_at IS NOT NULL THEN event_kind := 'piv_revoked';
        ELSIF OLD.revoked_at IS NOT NULL AND NEW.revoked_at IS NULL THEN event_kind := 'piv_restored';
        END IF;
    ELSIF TG_TABLE_NAME='auth_sessions' THEN
        event_user := NEW.user_id;
        IF TG_OP='INSERT' THEN event_kind := 'session_started';
        ELSIF OLD.revoked_at IS NULL AND NEW.revoked_at IS NOT NULL THEN event_kind := 'session_revoked';
        ELSIF OLD.revoked_at IS NOT NULL AND NEW.revoked_at IS NULL THEN event_kind := 'session_restored';
        END IF;
    ELSIF TG_TABLE_NAME='auth_users' THEN
        event_user := NEW.id;
        IF (OLD.state='pending_mfa' AND NEW.state='active' AND NEW.totp_ciphertext IS NOT NULL)
           OR (OLD.state='active' AND NEW.state='active' AND OLD.totp_ciphertext IS NULL AND NEW.totp_ciphertext IS NOT NULL) THEN
            event_kind := 'totp_activated';
        ELSIF OLD.state <> 'disabled' AND NEW.state='disabled' THEN event_kind := 'account_disabled';
        ELSIF OLD.state='disabled' AND NEW.state='active' THEN event_kind := 'account_reenabled';
        END IF;
    END IF;
    IF event_kind IS NOT NULL THEN
        INSERT INTO auth_security_events(user_id,kind) VALUES (event_user,event_kind);
    END IF;
    RETURN NEW;
END;
$$;

DROP TRIGGER IF EXISTS chat_auth_piv_security_event ON auth_piv_credentials;
CREATE TRIGGER chat_auth_piv_security_event AFTER INSERT OR UPDATE OF revoked_at ON auth_piv_credentials
FOR EACH ROW EXECUTE FUNCTION chat_auth_log_security_event();

CREATE OR REPLACE FUNCTION chat_auth_require_active_factor(target uuid) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE account auth_users%ROWTYPE;
BEGIN
    SELECT * INTO account FROM auth_users WHERE id=target FOR UPDATE;
    IF FOUND AND account.state='active' AND account.totp_ciphertext IS NULL
       AND NOT EXISTS (SELECT 1 FROM auth_passkeys WHERE user_id=target AND revoked_at IS NULL)
       AND NOT EXISTS (SELECT 1 FROM auth_piv_credentials WHERE user_id=target AND revoked_at IS NULL) THEN
        RAISE EXCEPTION 'active account must retain an enrolled second factor' USING ERRCODE='23514';
    END IF;
END;
$$;

DROP TRIGGER IF EXISTS chat_auth_piv_owner_lock ON auth_piv_credentials;
CREATE TRIGGER chat_auth_piv_owner_lock BEFORE INSERT OR UPDATE OR DELETE ON auth_piv_credentials
FOR EACH ROW EXECUTE FUNCTION chat_auth_lock_factor_owner();

DROP TRIGGER IF EXISTS chat_auth_piv_factor_constraint ON auth_piv_credentials;
CREATE CONSTRAINT TRIGGER chat_auth_piv_factor_constraint AFTER INSERT OR UPDATE OR DELETE ON auth_piv_credentials
DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION chat_auth_check_factor_trigger();
