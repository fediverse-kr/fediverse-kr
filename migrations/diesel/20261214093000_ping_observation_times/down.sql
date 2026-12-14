DROP TRIGGER directory_observations_keep_outage_start ON directory_observations;
DROP FUNCTION directory_keep_outage_start();

CREATE OR REPLACE FUNCTION directory_capture_health_alert() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    event_type text;
BEGIN
    IF current_setting('fedkr.legacy_import', true) = 'on' THEN RETURN NEW; END IF;
    IF NOT directory_alert_public_site(NEW.site_id)
       OR NEW.is_alive IS NOT DISTINCT FROM OLD.is_alive THEN
        RETURN NEW;
    END IF;
    event_type := CASE WHEN NEW.is_alive THEN 'recovery' ELSE 'outage' END;
    INSERT INTO directory_alert_events(site_id, event_type, event_key)
    VALUES (
        NEW.site_id,
        event_type,
        format('directory-health:%s:%s:%s', NEW.site_id, event_type, txid_current())
    )
    ON CONFLICT (event_key) DO NOTHING;
    RETURN NEW;
END;
$$;

ALTER TABLE directory_alert_events DROP COLUMN recovered_at, DROP COLUMN outage_started_at;
ALTER TABLE directory_observations DROP COLUMN outage_started_at;