-- A restart restores continuity, never a live or healthy observation.
CREATE TABLE host_sample_key (
 singleton INTEGER PRIMARY KEY CHECK(singleton=1), boot_id TEXT NOT NULL,
 elapsed_ms INTEGER NOT NULL CHECK(elapsed_ms>=0), accepted_ms INTEGER NOT NULL CHECK(accepted_ms>=elapsed_ms),
 sample_seq INTEGER NOT NULL CHECK(sample_seq>0)
) STRICT;

-- `pending` latches a streak until the sampler asserts its cooldown in the same transaction.
CREATE TABLE infra_streak (
 singleton INTEGER PRIMARY KEY CHECK(singleton=1), consecutive INTEGER NOT NULL CHECK(consecutive BETWEEN 0 AND 3),
 pending INTEGER NOT NULL CHECK(pending IN (0,1))
) STRICT;
-- Carry forward the previous registration-ordered history at upgrade. Don't replay a consumed streak.
WITH ordered AS (
 SELECT rowid AS n,state IN ('Failed(IsolationUnsupported)','Failed(SetupTimeout)','Failed(Crash)') AS fault
 FROM launches WHERE terminal=1
), windows AS (
 SELECT n,sum(fault) OVER (ORDER BY n ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS faults FROM ordered
)
INSERT INTO infra_streak SELECT 1,
 min(3,(SELECT count(*) FROM ordered WHERE n>coalesce((SELECT max(n) FROM ordered WHERE NOT fault),0))),
 EXISTS(SELECT 1 FROM windows WHERE faults=3 AND n>coalesce((SELECT CAST(value AS INTEGER) FROM meta WHERE key='last_infra_streak'),0));
DELETE FROM meta WHERE key='last_infra_streak';

-- From here count in terminal transition order, even if registration order differs.
CREATE TRIGGER count_infra_terminal AFTER UPDATE OF terminal ON launches WHEN OLD.terminal=0 AND NEW.terminal=1
BEGIN
 UPDATE infra_streak SET consecutive=CASE WHEN NEW.state IN ('Failed(IsolationUnsupported)','Failed(SetupTimeout)','Failed(Crash)') THEN min(consecutive+1,3) ELSE 0 END;
 UPDATE infra_streak SET pending=1 WHERE consecutive=3;
END;
