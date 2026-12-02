-- The provider stop a CLI agent waits at: the stamp of its StopFailure report
-- and the raw `error` reason. Reports that keep the agent at that stop keep it.
ALTER TABLE workspace_cli_activity ADD COLUMN stop_seq INTEGER;
ALTER TABLE workspace_cli_activity ADD COLUMN stop_reason TEXT;
-- The stop an automatic retry answers. A retry is sent only while the agent
-- still waits at that exact stop; a row without one is never sent.
ALTER TABLE scheduled_wakeups ADD COLUMN stop_seq INTEGER;
ALTER TABLE scheduled_wakeups ADD COLUMN stop_session_id TEXT;
ALTER TABLE scheduled_wakeups ADD COLUMN stop_reason TEXT;
