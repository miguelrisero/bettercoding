-- Who parked a session's pending CLI prompt: 'initial' (the creation prompt),
-- 'manual_wakeup' (a user-scheduled wake-up the loop re-parked) or 'user' (a
-- held prompt the user chose to send). A terminal attach delivers a prompt
-- that has a source. A prompt parked before this column existed has none: it
-- may be automatic retry text, so it stays held until the user sends or
-- discards it.
ALTER TABLE sessions ADD COLUMN pending_cli_prompt_source TEXT;
