-- Caption-free copy of each clip plus its word timings, so captions can be
-- restyled or translated later without burning a second layer on top.
ALTER TABLE generated_clips ADD COLUMN clean_path TEXT;
ALTER TABLE generated_clips ADD COLUMN words_json TEXT;
