DO $$ BEGIN
    IF EXISTS (
        SELECT 1 FROM directory_alert_outbox
        WHERE state IN ('pending', 'running')
    ) THEN
        RAISE EXCEPTION 'Directory alert delivery is still pending; downgrade refused';
    END IF;
END $$;
DROP TRIGGER IF EXISTS directory_observations_health_alert_capture ON directory_observations;
DROP TRIGGER IF EXISTS directory_site_details_alert_capture ON directory_site_details;
DROP TRIGGER IF EXISTS directory_sites_alert_capture ON directory_sites;
DROP FUNCTION IF EXISTS directory_capture_health_alert();
DROP FUNCTION IF EXISTS directory_capture_public_alert();
DROP FUNCTION IF EXISTS directory_alert_public_site(uuid);
DROP TABLE directory_alert_outbox;
DROP TABLE directory_alert_events;