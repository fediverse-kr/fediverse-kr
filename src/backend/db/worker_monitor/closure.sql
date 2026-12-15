-- Only the new NodeInfo worker writes the three transport-error labels below.
-- A historic homepage failure, a denied probe, a server reply (even 5xx),
-- a gap in the job ledger or an unpaired sample all disqualify the interval.
WITH candidates AS (
  SELECT s.id, s.domain, o.checked_at AS latest, o.nodeinfo_checked_at AS good
  FROM directory_sites s JOIN directory_observations o ON o.site_id=s.id
  WHERE NOT (s.is_closed OR s.is_hidden OR s.is_force_hidden OR o.is_alive)
    AND s.health_gap_at IS NULL AND o.nodeinfo_error IS NULL AND o.status_code IS NULL
    AND o.checked_at BETWEEN now()-interval '15 minutes' AND now()
    AND o.nodeinfo_checked_at BETWEEN now()-interval '30 days' AND now()-interval '14 days'
    AND EXISTS (SELECT FROM directory_health_checks h WHERE h.site_id=s.id
      AND h.is_alive AND h.status_code=200 AND h.checked_at=o.nodeinfo_checked_at)
), samples AS (
  SELECT c.*,h.checked_at,lag(h.checked_at) OVER (PARTITION BY c.id ORDER BY h.checked_at) AS previous,
    (NOT h.is_alive AND h.status_code IS NULL AND h.error IN
      ('nodeinfo_network_error','nodeinfo_unreachable_host','nodeinfo_request_timeout')
      AND j.state='complete' AND NOT j.owner_requested) IS TRUE AS confirmed
  FROM candidates c JOIN directory_health_checks h ON h.site_id=c.id AND h.checked_at>c.good
    LEFT JOIN directory_jobs j ON j.id=h.job_id AND j.site_id=c.id
), evidence AS (
  SELECT id,domain,good,latest,min(checked_at) AS started,count(*) AS failures
  FROM samples GROUP BY id,domain,good,latest
  HAVING bool_and(confirmed) AND max(checked_at)=latest
     AND min(checked_at)-good<=interval '45 minutes'
     AND max(checked_at)-min(checked_at)>=interval '14 days'
     AND max(checked_at-previous)<=interval '15 minutes'
), reviewed AS (
  SELECT id::text AS site_id,domain,good AS last_good,started,latest,failures
  FROM evidence e WHERE NOT EXISTS (
    SELECT FROM directory_jobs j LEFT JOIN directory_health_checks h
      ON h.job_id=j.id AND h.site_id=j.site_id
    WHERE j.site_id=e.id AND coalesce(j.completed_at,j.scheduled_at)>e.good AND j.scheduled_at<=now()
      AND (j.state='dead' OR (j.state='complete' AND h.job_id IS NULL))
  ) ORDER BY started,domain LIMIT 50
)
SELECT coalesce(jsonb_agg(to_jsonb(r) ORDER BY started,domain),'[]'::jsonb)::text AS value FROM reviewed r
