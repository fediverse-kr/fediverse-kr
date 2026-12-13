-- Direct-message login stores only a one-time code digest. The existing API-login
-- transaction is used as the atomic membership/session completion bridge.
ALTER TABLE member_linked_accounts DROP CONSTRAINT member_linked_accounts_provider_check;
ALTER TABLE member_linked_accounts ADD CONSTRAINT member_linked_accounts_provider_check
    CHECK (provider IN ('activitypub_post', 'mastodon_oauth', 'misskey_miauth', 'dm_login'));

ALTER TABLE member_api_logins DROP CONSTRAINT member_api_logins_provider_check;
ALTER TABLE member_api_logins ADD CONSTRAINT member_api_logins_provider_check
    CHECK (provider IN ('mastodon', 'misskey', 'dm'));

CREATE TABLE member_dm_logins (
    id UUID PRIMARY KEY,
    actor_url TEXT NOT NULL CHECK (length(actor_url) BETWEEN 1 AND 2048),
    handle TEXT NOT NULL CHECK (length(handle) BETWEEN 3 AND 512),
    display_name TEXT NOT NULL CHECK (char_length(display_name) BETWEEN 1 AND 64),
    profile_url TEXT NOT NULL CHECK (length(profile_url) BETWEEN 1 AND 2048),
    outbox_url TEXT NOT NULL CHECK (length(outbox_url) BETWEEN 1 AND 2048),
    actor_published_at TIMESTAMPTZ,
    member_id UUID REFERENCES member_users(id) ON DELETE CASCADE,
    session_id UUID,
    browser_hash BYTEA NOT NULL CHECK (octet_length(browser_hash) = 32),
    code_hash BYTEA NOT NULL CHECK (octet_length(code_hash) = 32),
    attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 8),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL,
    claimed_at TIMESTAMPTZ,
    consumed_at TIMESTAMPTZ,
    CHECK ((member_id IS NULL) = (session_id IS NULL)),
    CHECK (expires_at > created_at),
    FOREIGN KEY (session_id, member_id)
        REFERENCES member_sessions(id, member_id) ON DELETE CASCADE
);
CREATE INDEX member_dm_logins_expiry_idx ON member_dm_logins(expires_at);
