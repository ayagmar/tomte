-- One revision-tagged row per folded Git spec, including leaves without edges.
CREATE TABLE task_deps (
 task_id TEXT PRIMARY KEY REFERENCES task_specs(task_id) ON DELETE CASCADE,
 spec_oid TEXT NOT NULL CHECK(length(CAST(spec_oid AS BLOB)) IN (40,64)
    AND length(spec_oid)=length(CAST(spec_oid AS BLOB)) AND spec_oid NOT GLOB '*[^0-9a-f]*' AND trim(spec_oid,'0')!=''),
 depends_on TEXT NOT NULL CHECK(json_type(depends_on)='array'),
 lane TEXT NOT NULL CHECK(lane IN ('product','maintenance')),
 write_paths TEXT NOT NULL CHECK(json_type(write_paths)='array'),
 dual_review INTEGER NOT NULL CHECK(dual_review IN (0,1)),
 version INTEGER NOT NULL CHECK(version>0)
) STRICT;
-- Only a fold of the Git ref may populate task_deps, never the legacy cache.
CREATE TABLE decisions (
 decision_id TEXT PRIMARY KEY CHECK(length(decision_id)>0), attempt_id TEXT NOT NULL REFERENCES attempts,
 boot_id TEXT NOT NULL CHECK(length(boot_id)>0), deadline_elapsed_ms INTEGER NOT NULL CHECK(deadline_elapsed_ms>=0),
 status TEXT NOT NULL CHECK(status IN ('open','answered','expired_defaulted','cancelled')),
 choice TEXT, rationale TEXT, version INTEGER NOT NULL DEFAULT 1 CHECK(version>0),
 CHECK((status='answered')=(choice IS NOT NULL) AND (status='answered')=(rationale IS NOT NULL))
) STRICT;
CREATE INDEX decisions_by_attempt ON decisions(attempt_id,status);
CREATE TABLE incidents (
 incident_id TEXT PRIMARY KEY CHECK(length(incident_id)>0), severity TEXT NOT NULL CHECK(severity IN ('warning','critical')),
 kind TEXT NOT NULL CHECK(kind IN ('reap_unconfirmed','outcome_unknown','other')), entity TEXT NOT NULL CHECK(length(entity)>0),
 generation INTEGER CHECK(generation>=0) CHECK((kind='reap_unconfirmed')=(generation IS NOT NULL)),
 status TEXT NOT NULL CHECK(status IN ('open','acknowledged','resolved')), note TEXT, resolution TEXT,
 version INTEGER NOT NULL DEFAULT 1 CHECK(version>0),
 CHECK((status!='open')=(note IS NOT NULL) AND (status='resolved')=(resolution IS NOT NULL))
) STRICT;
CREATE INDEX incidents_by_entity ON incidents(kind,entity,status);
CREATE TABLE host_cordons (
 host_id TEXT NOT NULL CHECK(length(host_id)>0), capability TEXT NOT NULL CHECK(capability IN ('heavy','browser','forge','runtime-claude','runtime-pi','all')),
 cause_key TEXT NOT NULL CHECK(length(cause_key)>0), state TEXT NOT NULL CHECK(state IN ('manual','cooling')),
 asserted_boot_id TEXT NOT NULL CHECK(length(asserted_boot_id)>0), asserted_elapsed_ms INTEGER NOT NULL CHECK(asserted_elapsed_ms>=0),
 not_before_elapsed_ms INTEGER CHECK(not_before_elapsed_ms>=asserted_elapsed_ms), version INTEGER NOT NULL CHECK(version>0),
 CHECK((state='cooling')=(not_before_elapsed_ms IS NOT NULL)), PRIMARY KEY(host_id,capability,cause_key)
) STRICT;
CREATE TABLE outcome_receipts (
 receipt_id TEXT PRIMARY KEY CHECK(length(receipt_id)>0), record TEXT NOT NULL CHECK(json_type(record)='object'),
 task_id TEXT GENERATED ALWAYS AS (json_extract(record,'$.task_id')) STORED NOT NULL,
 spec_oid TEXT GENERATED ALWAYS AS (json_extract(record,'$.spec_oid')) STORED NOT NULL
 CHECK(json_type(record,'$.spec_oid') IS 'text' AND length(CAST(spec_oid AS BLOB)) IN (40,64)
    AND length(spec_oid)=length(CAST(spec_oid AS BLOB)) AND spec_oid NOT GLOB '*[^0-9a-f]*' AND trim(spec_oid,'0')!=''),
 final_state TEXT GENERATED ALWAYS AS (json_extract(record,'$.final_state')) STORED NOT NULL CHECK(final_state IN ('Parked','Succeeded','Exhausted')),
 version INTEGER NOT NULL DEFAULT 1 CHECK(version=1),
 CHECK(json_type(record,'$.evidence') IS 'array' AND json_type(record,'$.open_decisions') IS 'array' AND json_type(record,'$.open_incidents') IS 'array'),
 CHECK(json_type(record,'$.why_summary') IS 'text' AND json_type(record,'$.launches_spent') IS 'integer' AND json_extract(record,'$.launches_spent')>=0 AND json_type(record,'$.reworks_spent') IS 'integer' AND json_extract(record,'$.reworks_spent')>=0)
) STRICT;
CREATE TRIGGER receipts_no_replace BEFORE INSERT ON outcome_receipts WHEN EXISTS (SELECT 1 FROM outcome_receipts WHERE receipt_id=NEW.receipt_id) BEGIN SELECT RAISE(ABORT,'immutable receipt'); END;
CREATE INDEX receipts_by_task ON outcome_receipts(task_id,receipt_id);
CREATE TRIGGER receipts_no_update BEFORE UPDATE ON outcome_receipts BEGIN SELECT RAISE(ABORT,'immutable receipt'); END;
CREATE TRIGGER receipts_no_delete BEFORE DELETE ON outcome_receipts BEGIN SELECT RAISE(ABORT,'immutable receipt'); END;
CREATE TABLE lane_leases (worker_id INTEGER PRIMARY KEY AUTOINCREMENT, attempt_id TEXT NOT NULL REFERENCES attempts, version INTEGER NOT NULL DEFAULT 1 CHECK(version=1)) STRICT;
CREATE INDEX leases_by_attempt ON lane_leases(attempt_id);
CREATE TABLE sse_epoch (singleton INTEGER PRIMARY KEY CHECK(singleton=1), epoch TEXT NOT NULL UNIQUE) STRICT;
INSERT INTO sse_epoch VALUES(1,lower(hex(randomblob(16))));
CREATE TABLE sse_events (cursor INTEGER PRIMARY KEY AUTOINCREMENT, epoch TEXT NOT NULL REFERENCES sse_epoch(epoch), topic TEXT NOT NULL) STRICT;
