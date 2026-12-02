-- Capture the incident revision at the mutation, not at replay time. Never log notes or resolutions.
ALTER TABLE sse_events ADD COLUMN incident TEXT CHECK(incident IS NULL OR (topic='incidents' AND json_valid(incident)));
DROP TRIGGER IF EXISTS cursor_incidents_INSERT;
DROP TRIGGER IF EXISTS cursor_incidents_UPDATE;
CREATE TRIGGER cursor_incidents_INSERT AFTER INSERT ON incidents BEGIN
  INSERT INTO sse_events(epoch,topic,incident) SELECT epoch,'incidents',json_object('id',NEW.incident_id,'status',NEW.status,'version',NEW.version) FROM sse_epoch;
END;
CREATE TRIGGER cursor_incidents_UPDATE AFTER UPDATE ON incidents BEGIN
  INSERT INTO sse_events(epoch,topic,incident) SELECT epoch,'incidents',json_object('id',NEW.incident_id,'status',NEW.status,'version',NEW.version) FROM sse_epoch;
END;

-- A previous daemon may have recorded the failed reap only in the launch journal.
INSERT INTO incidents(incident_id,kind,severity,entity,generation,status)
SELECT 'reap:'||lower(hex(randomblob(16))),'reap_unconfirmed','critical',l.launch_id,l.generation,'open'
FROM launches l WHERE l.state='Failed(ReapUnconfirmed)'
  AND NOT EXISTS(SELECT 1 FROM confirmed_launch_absence a WHERE a.launch_id=l.launch_id)
  AND NOT EXISTS(SELECT 1 FROM incidents i WHERE i.kind='reap_unconfirmed' AND i.entity=l.launch_id AND i.generation=l.generation);
