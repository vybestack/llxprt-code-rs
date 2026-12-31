-- Additive extension of the v1 catalog, created atomically on first submit.
CREATE TABLE IF NOT EXISTS runtime (singleton INTEGER PRIMARY KEY CHECK(singleton=1), epoch INTEGER NOT NULL) STRICT;
INSERT OR IGNORE INTO runtime VALUES(1,0);
CREATE TABLE IF NOT EXISTS run (
 id TEXT PRIMARY KEY, session TEXT NOT NULL REFERENCES member(id),
 state TEXT NOT NULL CHECK(state IN ('queued','running','failed','interrupted','succeeded','external_busy')),
 epoch INTEGER NOT NULL, bytes INTEGER NOT NULL, spec BLOB NOT NULL,
 seq INTEGER NOT NULL, snapshot BLOB NOT NULL
) STRICT;
CREATE UNIQUE INDEX IF NOT EXISTS active_writer ON run(session) WHERE state='running';
CREATE INDEX IF NOT EXISTS admission ON run(state);
CREATE TABLE IF NOT EXISTS event (
 run TEXT NOT NULL REFERENCES run(id),seq INTEGER NOT NULL,body BLOB NOT NULL,PRIMARY KEY(run,seq)
) STRICT;
-- A chain is extended only at its tail, in an immediate transaction. Keep
-- cancellation intent separate from the underlying attempt outcome.
CREATE TABLE IF NOT EXISTS queue (
 run TEXT PRIMARY KEY REFERENCES run(id), parent TEXT UNIQUE REFERENCES run(id),
 resumed INTEGER NOT NULL DEFAULT 0, cancel INTEGER NOT NULL DEFAULT 0,
 controls BLOB NOT NULL DEFAULT x''
) STRICT;
CREATE VIEW IF NOT EXISTS eligible AS
 SELECT r.id FROM run r LEFT JOIN queue q ON q.run=r.id
 LEFT JOIN run p ON p.id=q.parent WHERE r.state='queued'
 AND (q.parent IS NULL OR p.state='succeeded' OR q.resumed=1)
 AND NOT EXISTS (SELECT 1 FROM run w WHERE w.session=r.session AND w.state='running');
