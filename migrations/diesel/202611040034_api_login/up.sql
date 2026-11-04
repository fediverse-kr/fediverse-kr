-- API approval is distinct from a verified public post. No user access token is stored.
ALTER TABLE member_linked_accounts DROP CONSTRAINT member_linked_accounts_provider_check;
ALTER TABLE member_linked_accounts ADD CONSTRAINT member_linked_accounts_provider_check
    CHECK (provider IN ('activitypub_post', 'mastodon_oauth', 'misskey_miauth'));
CREATE TABLE member_oauth_clients (
    origin TEXT NOT NULL CHECK (length(origin) <= 512),
    redirect_uri TEXT NOT NULL CHECK (length(redirect_uri) <= 2048),
    state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'ready', 'failed')),
    credentials BYTEA,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (origin, redirect_uri),
    CHECK ((state = 'ready') = (credentials IS NOT NULL))
);
-- A pending/failed registry row is deliberately NOT automatically retried or deleted.
-- A timeout may mean that the remote app exists even though its response was lost.
CREATE TABLE member_api_logins (
    id UUID PRIMARY KEY,
    provider TEXT NOT NULL CHECK (provider IN ('mastodon', 'misskey')),
    origin TEXT NOT NULL,
    actor_url TEXT NOT NULL,
    handle TEXT NOT NULL,
    member_id UUID REFERENCES member_users(id) ON DELETE CASCADE,
    session_id UUID,
    browser_hash BYTEA NOT NULL CHECK (octet_length(browser_hash) = 32),
    state_hash BYTEA NOT NULL UNIQUE CHECK (octet_length(state_hash) = 32),
    secret BYTEA NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL DEFAULT now() + interval '10 minutes',
    claimed_at TIMESTAMPTZ,
    consumed_at TIMESTAMPTZ,
    CHECK ((member_id IS NULL) = (session_id IS NULL)),
    CHECK (expires_at > created_at),
    FOREIGN KEY (session_id, member_id) REFERENCES member_sessions(id, member_id) ON DELETE CASCADE
);
CREATE INDEX member_api_logins_expiry_idx ON member_api_logins(expires_at);
