DO $$ BEGIN
    IF EXISTS(SELECT 1 FROM member_dm_logins)
       OR EXISTS(SELECT 1 FROM member_linked_accounts WHERE provider = 'dm_login')
       OR EXISTS(SELECT 1 FROM member_api_logins WHERE provider = 'dm') THEN
        RAISE EXCEPTION 'DM login challenges or identities must be preserved; downgrade refused';
    END IF;
END $$;
DROP TABLE member_dm_logins;

ALTER TABLE member_api_logins DROP CONSTRAINT member_api_logins_provider_check;
ALTER TABLE member_api_logins ADD CONSTRAINT member_api_logins_provider_check
    CHECK (provider IN ('mastodon', 'misskey'));

ALTER TABLE member_linked_accounts DROP CONSTRAINT member_linked_accounts_provider_check;
ALTER TABLE member_linked_accounts ADD CONSTRAINT member_linked_accounts_provider_check
    CHECK (provider IN ('activitypub_post', 'mastodon_oauth', 'misskey_miauth'));
