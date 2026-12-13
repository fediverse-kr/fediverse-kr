-- Directory changes are captured in the same transaction as the source mutation.
-- Existing rows are intentionally not backfilled: alerts describe changes observed
-- after this migration is activated.
CREATE TABLE directory_alert_events (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    site_id uuid NOT NULL REFERENCES directory_sites(id) ON DELETE CASCADE,
    event_type text NOT NULL CHECK (event_type IN ('registered','changed','outage','recovery')),
    event_key text NOT NULL UNIQUE CHECK (length(event_key) BETWEEN 1 AND 512),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    public_materialized_at timestamptz
);
CREATE INDEX directory_alert_events_pending_public
    ON directory_alert_events(created_at, id)
    WHERE public_materialized_at IS NULL;

CREATE TABLE directory_alert_outbox (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    event_id uuid NOT NULL REFERENCES directory_alert_events(id) ON DELETE CASCADE,
    channel text NOT NULL CHECK (channel IN ('news','ping')),
    state text NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','running','sent','dead','skipped')),
    attempts integer NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 4),
    available_at timestamptz NOT NULL DEFAULT now(),
    lease_token uuid,
    lease_until timestamptz,
    last_error text,
    sent_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (event_id),
    CHECK ((state = 'running') = (lease_token IS NOT NULL AND lease_until IS NOT NULL))
);
CREATE INDEX directory_alert_outbox_ready
    ON directory_alert_outbox(state, available_at, created_at, id);

CREATE OR REPLACE FUNCTION directory_alert_public_site(p_site_id uuid)
RETURNS boolean
LANGUAGE sql
STABLE
AS $$
    SELECT EXISTS (
        SELECT 1
        FROM directory_sites
        WHERE id = p_site_id
          AND NOT is_hidden
          AND NOT is_force_hidden
    )
$$;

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

CREATE OR REPLACE FUNCTION directory_capture_health_alert()
RETURNS trigger
LANGUAGE plpgsql
AS $$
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

CREATE TRIGGER directory_sites_alert_capture
AFTER INSERT OR UPDATE OF name, description, is_hidden, is_force_hidden, is_closed ON directory_sites
FOR EACH ROW EXECUTE FUNCTION directory_capture_public_alert();
CREATE TRIGGER directory_site_details_alert_capture
AFTER INSERT OR UPDATE OF rules, language, tags, invite_only, approval_required, owner_comment
ON directory_site_details
FOR EACH ROW EXECUTE FUNCTION directory_capture_public_alert();
CREATE TRIGGER directory_observations_health_alert_capture
AFTER UPDATE OF is_alive ON directory_observations
FOR EACH ROW EXECUTE FUNCTION directory_capture_health_alert();

COMMENT ON TABLE directory_alert_events IS 'Transactional directory change facts; no historical backfill.';
COMMENT ON TABLE directory_alert_outbox IS 'Durable, leased, idempotent News/Ping delivery work.';