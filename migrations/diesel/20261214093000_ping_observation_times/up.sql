-- Existing observations and queued events do not identify the first observation
-- of an incident. Leave them unknown instead of backfilling from polling/queue time.
ALTER TABLE directory_observations ADD COLUMN outage_started_at timestamptz;
ALTER TABLE directory_alert_events ADD COLUMN outage_started_at timestamptz,
    ADD COLUMN recovered_at timestamptz;

CREATE FUNCTION directory_keep_outage_start() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.is_alive THEN
        NEW.outage_started_at := NULL;
    ELSIF TG_OP = 'UPDATE' THEN
        IF NOT OLD.is_alive THEN
            NEW.outage_started_at := OLD.outage_started_at;
        END IF;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER directory_observations_keep_outage_start
BEFORE INSERT OR UPDATE OF is_alive ON directory_observations
FOR EACH ROW EXECUTE FUNCTION directory_keep_outage_start();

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
    INSERT INTO directory_alert_events(site_id, event_type, event_key, outage_started_at, recovered_at)
    VALUES (
        NEW.site_id,
        event_type,
        format('directory-health:%s:%s:%s', NEW.site_id, event_type, txid_current()),
        CASE WHEN NEW.is_alive THEN OLD.outage_started_at ELSE NEW.outage_started_at END,
        CASE WHEN NEW.is_alive THEN NEW.checked_at END
    )
    ON CONFLICT (event_key) DO NOTHING;
    RETURN NEW;
END;
$$;