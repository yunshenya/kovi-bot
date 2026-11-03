-- SPDX-License-Identifier: GPL-3.0-only
-- P6 records a send receipt on stream `sends`. The initial check list only
-- had the surfcore audit files; allow the receipt stream so a successful
-- drain can be stored.
ALTER TABLE surf_audit_events DROP CONSTRAINT IF EXISTS surf_audit_events_stream_check;
ALTER TABLE surf_audit_events
    ADD CONSTRAINT surf_audit_events_stream_check
    CHECK (stream IN ('tool-calls', 'owner-audit', 'gate-events', 'qq-public-feed', 'sends'));
