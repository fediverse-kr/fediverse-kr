DO $$ BEGIN
    IF EXISTS(SELECT 1 FROM member_linked_accounts WHERE provider <> 'activitypub_post')
       OR EXISTS(SELECT 1 FROM member_oauth_clients) THEN
        RAISE EXCEPTION 'API login identities or registered apps must be preserved; downgrade refused';
    END IF;
END $$;
DROP TABLE member_api_logins;
DROP TABLE member_oauth_clients;
ALTER TABLE member_linked_accounts DROP CONSTRAINT member_linked_accounts_provider_check;
ALTER TABLE member_linked_accounts ADD CONSTRAINT member_linked_accounts_provider_check CHECK (provider = 'activitypub_post');
