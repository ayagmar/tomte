-- Registration on v15 did not prove dispatch. Never replay an old note or
-- report a v15 registration as confirmed delivery. Keep the original audit
-- rows offline. A still-upcoming turn needs a fresh request after upgrade.
DROP TRIGGER guard_staged_steering;
DROP TRIGGER supersede_steering;
DROP VIEW steering_targets;
ALTER TABLE steering RENAME TO steering_v15;
CREATE TABLE steering (
 attempt_id TEXT NOT NULL REFERENCES attempts, generation INTEGER NOT NULL CHECK(generation>0),
 choice TEXT NOT NULL CHECK(choice IN ('explain_blocker','summarize_evidence','verify_assumptions')),
 note TEXT, state TEXT NOT NULL CHECK(state IN ('pending','bound','consumed','expired')),
 bound_launch TEXT UNIQUE REFERENCES launches,
 CHECK(state NOT IN ('bound','consumed') OR bound_launch IS NOT NULL),
 PRIMARY KEY(attempt_id,generation)
) STRICT;
INSERT INTO steering SELECT attempt_id,generation,choice,NULL,'expired',NULL FROM steering_v15 WHERE state!='pending';
ALTER TABLE staged_steering RENAME TO staged_steering_v15;
DROP TRIGGER IF EXISTS cursor_steering_INSERT;
DROP TRIGGER IF EXISTS cursor_steering_UPDATE;
DROP TRIGGER IF EXISTS cursor_steering_DELETE;
CREATE VIEW steering_targets AS SELECT *, generation + journal_seq + requests AS version FROM (
 SELECT a.attempt_id,a.task_id,a.created_at,
   (SELECT coalesce(max(generation),0)+1 FROM launches WHERE attempt_id=a.attempt_id) AS generation,
   (SELECT coalesce(max(seq),0) FROM attempt_events WHERE attempt_id=a.attempt_id) AS journal_seq,
   (SELECT count(*) FROM steering WHERE attempt_id=a.attempt_id) AS requests
 FROM attempts a
);
CREATE TABLE staged_steering (
 launch_id TEXT PRIMARY KEY, attempt_id TEXT NOT NULL, generation INTEGER NOT NULL,
 FOREIGN KEY(attempt_id,generation) REFERENCES steering
) STRICT;
CREATE TRIGGER guard_staged_steering BEFORE INSERT ON launches WHEN EXISTS (
 SELECT 1 FROM staged_steering b JOIN steering s USING(attempt_id,generation)
 WHERE b.launch_id=NEW.launch_id AND (s.state!='pending' OR b.attempt_id!=NEW.attempt_id OR b.generation!=NEW.generation)
) BEGIN SELECT RAISE(ABORT,'steering generation superseded'); END;
CREATE TRIGGER bind_steering AFTER INSERT ON launches BEGIN
 UPDATE steering SET state='bound',bound_launch=NEW.launch_id
 WHERE state='pending' AND attempt_id=NEW.attempt_id AND generation=NEW.generation
 AND EXISTS(SELECT 1 FROM staged_steering WHERE launch_id=NEW.launch_id);
 UPDATE steering SET state='expired' WHERE attempt_id=NEW.attempt_id AND generation<=NEW.generation
 AND state IN ('pending','bound') AND bound_launch IS NOT NEW.launch_id;
END;
CREATE TRIGGER expire_undispatched AFTER UPDATE OF terminal ON launches WHEN NEW.terminal=1 BEGIN
 UPDATE steering SET state='expired' WHERE state='bound' AND bound_launch=NEW.launch_id;
END;
-- Existing owner-wide outcomes have no session provenance. Keep their audit
-- history but exclude them from all newly issued session namespaces.
ALTER TABLE control_outcomes RENAME TO legacy_control_outcomes;
CREATE TABLE control_outcomes (
 session_id BLOB NOT NULL CHECK(length(session_id)=32), request_key TEXT NOT NULL,
 request BLOB NOT NULL CHECK(length(request)=32), status INTEGER NOT NULL,
 outcome TEXT NOT NULL CHECK(json_valid(outcome)), PRIMARY KEY(session_id,request_key)
) STRICT;
INSERT INTO sse_events(epoch,topic) SELECT epoch,'steering' FROM sse_epoch;
