-- Spread the first refresh of existing sites over the coming month. New
-- registrations are due on their first queued check, not during registration.
ALTER TABLE directory_sites ADD COLUMN next_image_check_at timestamptz NOT NULL DEFAULT now();
UPDATE directory_sites SET next_image_check_at = now() + random() * interval '30 days';
-- Keep gaps separate from the previous confirmed state, even on a new site.
ALTER TABLE directory_sites ADD COLUMN health_gap_at timestamptz;
-- A legacy homepage denial was never proof of an outage. Preserve raw history
-- and posted messages, but do not announce a recovery from that baseline.
DROP TRIGGER directory_observations_health_alert_capture ON directory_observations;
CREATE TRIGGER directory_observations_health_alert_capture
AFTER UPDATE OF is_alive ON directory_observations
FOR EACH ROW WHEN (OLD.is_alive OR COALESCE(OLD.status_code NOT IN (401,403,407,429,451), true))
EXECUTE FUNCTION directory_capture_health_alert();
