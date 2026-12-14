-- Refuse a lossy downgrade when the new lifecycle facts are in use.
DROP TRIGGER catalog_development_alert_capture ON catalog_software_state;
DROP TRIGGER catalog_registration_alert_capture ON catalog_software;
DROP FUNCTION directory_capture_software_alert();
DROP TRIGGER directory_signup_alert_capture ON directory_observations;
ALTER TABLE catalog_software_state DROP CONSTRAINT catalog_software_state_development_status_check,
    ADD CONSTRAINT catalog_software_state_development_status_check
        CHECK (development_status IN ('discontinued','renamed','uncertain'));
ALTER TABLE directory_alert_events
    ALTER COLUMN site_id SET NOT NULL,
    ADD CONSTRAINT directory_alert_events_event_type_check CHECK (event_type IN ('registered','changed','outage','recovery')),
    DROP CONSTRAINT directory_alert_subject,
    DROP COLUMN software_id;

CREATE OR REPLACE FUNCTION directory_capture_public_alert()
RETURNS trigger
LANGUAGE plpgsql
AS $$
DECLARE
    site_id uuid;
    changed boolean := false;
BEGIN
    IF current_setting('fedkr.legacy_import', true) = 'on' THEN RETURN NEW; END IF;
    IF TG_TABLE_NAME = 'directory_sites' THEN
        site_id := NEW.id;
    ELSE
        site_id := NEW.site_id;
    END IF;
    IF NOT directory_alert_public_site(site_id) THEN
        RETURN NEW;
    END IF;

    IF TG_TABLE_NAME = 'directory_sites' THEN
        IF TG_OP = 'INSERT' THEN
            INSERT INTO directory_alert_events(site_id, event_type, event_key)
            VALUES (NEW.id, 'registered', format('directory-registration:%s', NEW.id))
            ON CONFLICT (event_key) DO NOTHING;
            RETURN NEW;
        END IF;
        changed := NEW.name IS DISTINCT FROM OLD.name
            OR NEW.description IS DISTINCT FROM OLD.description
            OR NEW.is_hidden IS DISTINCT FROM OLD.is_hidden
            OR NEW.is_force_hidden IS DISTINCT FROM OLD.is_force_hidden
            OR NEW.is_closed IS DISTINCT FROM OLD.is_closed;
    ELSE
        IF TG_OP = 'INSERT' THEN
            changed := NEW.rules IS NOT NULL
                OR NEW.language IS NOT NULL
                OR (NEW.tags IS NOT NULL AND cardinality(NEW.tags) > 0)
                OR NEW.invite_only IS NOT NULL
                OR NEW.approval_required IS NOT NULL
                OR NEW.owner_comment IS NOT NULL;
        ELSE
            changed := NEW.rules IS DISTINCT FROM OLD.rules
                OR NEW.language IS DISTINCT FROM OLD.language
                OR NEW.tags IS DISTINCT FROM OLD.tags
                OR NEW.invite_only IS DISTINCT FROM OLD.invite_only
                OR NEW.approval_required IS DISTINCT FROM OLD.approval_required
                OR NEW.owner_comment IS DISTINCT FROM OLD.owner_comment;
        END IF;
    END IF;

    IF changed THEN
        INSERT INTO directory_alert_events(site_id, event_type, event_key)
        VALUES (site_id, 'changed', format('directory-public-change:%s:%s', site_id, txid_current()))
        ON CONFLICT (event_key) DO NOTHING;
    END IF;
    RETURN NEW;
END;
$$;
