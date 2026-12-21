ALTER TABLE directory_sites ADD COLUMN next_description_check_at timestamptz NOT NULL DEFAULT now();
-- Spread upgrades over a day; newly registered sites remain due on their
-- first check unless registration already supplied a NodeInfo description.
UPDATE directory_sites SET next_description_check_at = now() + random() * interval '24 hours';
