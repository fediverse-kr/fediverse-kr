-- Use the existing ordered, leased outbox. A fact belongs to exactly one subject.
ALTER TABLE directory_alert_events
    ALTER COLUMN site_id DROP NOT NULL,
    ADD COLUMN software_id bigint REFERENCES catalog_software(id) ON DELETE CASCADE,
    DROP CONSTRAINT directory_alert_events_event_type_check,
    ADD CONSTRAINT directory_alert_subject CHECK (
        (site_id IS NOT NULL AND software_id IS NULL AND event_type IN
            ('registered','changed','policy','signup_open','signup_closed','closed','reopened','outage','recovery'))
        OR (site_id IS NULL AND software_id IS NOT NULL AND event_type IN
            ('software_registered','software_discontinued','software_resumed')));
CREATE INDEX directory_alert_software_order ON directory_alert_events(software_id, created_at, id)
    WHERE software_id IS NOT NULL;

-- Old generic changes cannot be distinguished from editorial changes. Keep the
-- history but never replay it under the new policy.
UPDATE directory_alert_events SET public_materialized_at = now()
WHERE event_type = 'changed' AND public_materialized_at IS NULL;
UPDATE directory_alert_outbox o SET state = 'skipped', lease_token = NULL, lease_until = NULL, updated_at = now()
FROM directory_alert_events e WHERE o.event_id = e.id AND e.event_type = 'changed'
    AND o.channel = 'news' AND o.state IN ('pending','running');

-- Missing status is not evidence of renewed maintenance.
ALTER TABLE catalog_software_state DROP CONSTRAINT catalog_software_state_development_status_check,
    ADD CONSTRAINT catalog_software_state_development_status_check
        CHECK (development_status IN ('discontinued','renamed','uncertain','resumed'));

CREATE OR REPLACE FUNCTION directory_capture_public_alert() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    target uuid;
    kind text;
BEGIN
    IF current_setting('fedkr.legacy_import', true) = 'on' THEN RETURN NEW; END IF;
    IF TG_TABLE_NAME = 'directory_sites' THEN
        target := NEW.id;
        IF NEW.is_hidden OR NEW.is_force_hidden THEN RETURN NEW; END IF;
        IF TG_OP = 'INSERT' THEN
            kind := 'registered';
        ELSIF NEW.is_closed IS DISTINCT FROM OLD.is_closed THEN
            kind := CASE WHEN NEW.is_closed THEN 'closed' ELSE 'reopened' END;
        END IF;
    ELSE
        target := NEW.site_id;
        IF NOT EXISTS (SELECT 1 FROM directory_sites WHERE id = target
            AND NOT is_hidden AND NOT is_force_hidden AND NOT is_closed) THEN RETURN NEW; END IF;
        IF TG_TABLE_NAME = 'directory_observations' THEN
            -- Only changes between known settings; never first discovery or missing metadata.
            IF OLD.registration_open <> NEW.registration_open AND NOT EXISTS (
                SELECT 1 FROM directory_site_details WHERE site_id = target AND invite_only IS TRUE
            ) THEN
                kind := CASE WHEN NEW.registration_open THEN 'signup_open' ELSE 'signup_closed' END;
            END IF;
        ELSIF NEW.invite_only IS DISTINCT FROM OLD.invite_only
           OR NEW.approval_required IS DISTINCT FROM OLD.approval_required THEN
            kind := 'policy';
        END IF;
    END IF;
    IF kind IS NOT NULL THEN
        INSERT INTO directory_alert_events(site_id, event_type, event_key)
        VALUES (target, kind, format('directory-news:%s:%s:%s',target,
            CASE WHEN kind IN ('registered','policy','signup_open','signup_closed') THEN 'listing' ELSE kind END,
            txid_current())) ON CONFLICT (event_key) DO NOTHING;
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER directory_signup_alert_capture AFTER UPDATE OF registration_open ON directory_observations
FOR EACH ROW EXECUTE FUNCTION directory_capture_public_alert();

CREATE FUNCTION directory_capture_software_alert() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    target bigint;
    kind text;
BEGIN
    IF current_setting('fedkr.legacy_import', true) = 'on' THEN RETURN NEW; END IF;
    IF TG_TABLE_NAME = 'catalog_software' THEN
        target := NEW.id;
        kind := 'software_registered';
    ELSE
        target := NEW.software_id;
        IF NEW.development_status = 'discontinued' AND OLD.development_status IS DISTINCT FROM 'discontinued' THEN
            kind := 'software_discontinued';
        ELSIF NEW.development_status = 'resumed' AND OLD.development_status = 'discontinued' THEN
            kind := 'software_resumed';
        END IF;
    END IF;
    IF kind IS NOT NULL THEN
        INSERT INTO directory_alert_events(software_id, event_type, event_key)
        VALUES (target, kind, format('software-news:%s:%s',target,txid_current()))
        ON CONFLICT (event_key) DO NOTHING;
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER catalog_registration_alert_capture AFTER INSERT ON catalog_software
FOR EACH ROW EXECUTE FUNCTION directory_capture_software_alert();
CREATE TRIGGER catalog_development_alert_capture AFTER INSERT OR UPDATE OF development_status ON catalog_software_state
FOR EACH ROW EXECUTE FUNCTION directory_capture_software_alert();
