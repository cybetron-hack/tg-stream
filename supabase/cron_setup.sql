-- Enable pg_cron and pg_net in Supabase SQL Editor (Dashboard -> SQL Editor)
CREATE EXTENSION IF NOT EXISTS pg_cron;
CREATE EXTENSION IF NOT EXISTS pg_net;

-- Replace <PROJECT_REF> and <APEX_OPS_KEY> before running.
-- Runs enrich-catalog?force=true every 24 hours at 03:00 UTC (24x7 automated self-healing).
SELECT cron.schedule(
  'enrich-catalog-daily',
  '0 3 * * *',
  $$
  SELECT net.http_post(
    url := 'https://<PROJECT_REF>.supabase.co/functions/v1/enrich-catalog?force=true',
    headers := jsonb_build_object(
      'Authorization', 'Bearer <APEX_OPS_KEY>',
      'Content-Type', 'application/json'
    ),
    body := '{}'::jsonb
  );
  $$
);
