-- A later task edit cannot widen a running builder's write authority.
CREATE TABLE attempt_specs (
 attempt_id TEXT PRIMARY KEY REFERENCES attempts, spec_oid TEXT NOT NULL,
 write_paths TEXT NOT NULL CHECK(json_type(write_paths)='array'),
 dual_review INTEGER NOT NULL CHECK(dual_review IN (0,1))
) STRICT;
CREATE TRIGGER pin_attempt_spec AFTER INSERT ON attempts BEGIN
 INSERT INTO attempt_specs SELECT NEW.attempt_id,d.spec_oid,d.write_paths,d.dual_review
 FROM task_deps d JOIN task_specs s ON s.task_id=d.task_id AND s.head_oid=d.spec_oid
 WHERE d.task_id=NEW.task_id;
END;
-- Unknown pre-upgrade write authority overlaps the whole tree until absence.
CREATE TABLE legacy_scopes (launch_id TEXT PRIMARY KEY REFERENCES launches) STRICT;
INSERT INTO legacy_scopes SELECT launch_id FROM launches EXCEPT SELECT launch_id FROM confirmed_launch_absence;
CREATE TABLE builder_grants (
 launch_id TEXT PRIMARY KEY REFERENCES launches DEFERRABLE INITIALLY DEFERRED,
 worker_id INTEGER NOT NULL UNIQUE REFERENCES lane_leases
) STRICT;
CREATE TABLE conflict_tickets (ticket INTEGER PRIMARY KEY AUTOINCREMENT,task_id TEXT NOT NULL UNIQUE,spec_oid TEXT NOT NULL) STRICT;
CREATE TABLE receipt_evidence (attempt_id TEXT NOT NULL REFERENCES attempts, evidence TEXT NOT NULL CHECK(json_valid(evidence)), PRIMARY KEY(attempt_id,evidence)) STRICT;
CREATE TABLE dag_snapshots (
 launch_id TEXT PRIMARY KEY REFERENCES launches DEFERRABLE INITIALLY DEFERRED,
 base_oid TEXT NOT NULL, revisions TEXT NOT NULL CHECK(json_type(revisions)='object')
) STRICT;
CREATE TABLE shifts (
 id INTEGER PRIMARY KEY, state TEXT NOT NULL CHECK(state IN ('running','ended')),
 boot_id TEXT NOT NULL, deadline INTEGER NOT NULL CHECK(deadline>=0),
 max_launches INTEGER NOT NULL CHECK(max_launches>0),spent INTEGER NOT NULL DEFAULT 0 CHECK(spent BETWEEN 0 AND max_launches)
) STRICT;
CREATE UNIQUE INDEX one_running_shift ON shifts(state) WHERE state='running';
CREATE TABLE shift_attempts (shift_id INTEGER NOT NULL REFERENCES shifts,attempt_id TEXT NOT NULL REFERENCES attempts,PRIMARY KEY(shift_id,attempt_id)) STRICT;
CREATE TRIGGER queue_shift_attempt AFTER INSERT ON attempts WHEN NEW.admission='scheduler' BEGIN
 INSERT INTO shift_attempts SELECT id,NEW.attempt_id FROM shifts WHERE state='running';
END;
CREATE TABLE review_seats (
 attempt_id TEXT NOT NULL, epoch INTEGER NOT NULL, seat INTEGER NOT NULL CHECK(seat IN (1,2)),
 launch_id TEXT NOT NULL UNIQUE, op_id TEXT NOT NULL UNIQUE, workspace TEXT NOT NULL UNIQUE,
 result TEXT CHECK(result IN ('pass','changes','infra')), PRIMARY KEY(attempt_id,epoch,seat),
 FOREIGN KEY(attempt_id,epoch) REFERENCES review_rounds
) STRICT;
CREATE TRIGGER frozen_seat BEFORE UPDATE OF attempt_id,epoch,seat,launch_id,op_id,workspace ON review_seats BEGIN SELECT RAISE(ABORT,'immutable seat assignment'); END;
CREATE TRIGGER final_seat BEFORE UPDATE OF result ON review_seats WHEN OLD.result IS NOT NULL BEGIN SELECT RAISE(ABORT,'immutable seat verdict'); END;
CREATE TRIGGER frozen_attempt_spec BEFORE UPDATE ON attempt_specs BEGIN SELECT RAISE(ABORT,'immutable attempt specification'); END;
CREATE INDEX open_decision_deadlines ON decisions(boot_id,deadline_elapsed_ms) WHERE status='open';
