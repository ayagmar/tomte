ALTER TABLE host_sample_key ADD COLUMN visible INTEGER NOT NULL DEFAULT 0 CHECK(visible IN (0,1));
CREATE TABLE control_outcomes (
 request_key TEXT PRIMARY KEY, request BLOB NOT NULL CHECK(length(request)=32), status INTEGER NOT NULL,
 outcome TEXT NOT NULL CHECK(json_valid(outcome))
) STRICT;
CREATE TABLE steering (
 attempt_id TEXT NOT NULL REFERENCES attempts, generation INTEGER NOT NULL CHECK(generation>0),
 choice TEXT NOT NULL CHECK(choice IN ('explain_blocker','summarize_evidence','verify_assumptions')),
 note TEXT, state TEXT NOT NULL CHECK(state IN ('pending','consumed','expired')),
 PRIMARY KEY(attempt_id,generation)
) STRICT;
-- All three journals are append-only. A turn observed before a park/resume or another
-- operator's steering no longer has the same version, even if no new Launch exists.
CREATE VIEW steering_targets AS SELECT *, generation + journal_seq + requests AS version FROM (
 SELECT a.attempt_id,a.task_id,a.created_at,
   (SELECT coalesce(max(generation),0)+1 FROM launches WHERE attempt_id=a.attempt_id) AS generation,
   (SELECT coalesce(max(seq),0) FROM attempt_events WHERE attempt_id=a.attempt_id) AS journal_seq,
   (SELECT count(*) FROM steering WHERE attempt_id=a.attempt_id) AS requests
 FROM attempts a
);
-- Staging a private brief is not delivery. Only a committed registration can publish it.
CREATE TABLE staged_steering (
 launch_id TEXT PRIMARY KEY, attempt_id TEXT NOT NULL, generation INTEGER NOT NULL,
 FOREIGN KEY(attempt_id,generation) REFERENCES steering
) STRICT;
CREATE TRIGGER guard_staged_steering BEFORE INSERT ON launches WHEN EXISTS (
 SELECT 1 FROM staged_steering b JOIN steering s USING(attempt_id,generation)
 WHERE b.launch_id=NEW.launch_id AND (s.state!='pending' OR b.attempt_id!=NEW.attempt_id OR b.generation!=NEW.generation)
) BEGIN SELECT RAISE(ABORT,'steering generation superseded'); END;
CREATE TRIGGER supersede_steering AFTER INSERT ON launches BEGIN
 UPDATE steering SET state=CASE WHEN generation=NEW.generation AND EXISTS (
   SELECT 1 FROM staged_steering WHERE launch_id=NEW.launch_id
 ) THEN 'consumed' ELSE 'expired' END
 WHERE attempt_id=NEW.attempt_id AND generation<=NEW.generation AND state='pending';
END;
