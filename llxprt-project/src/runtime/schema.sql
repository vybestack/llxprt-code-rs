-- Additive extension of the v1 catalog, created atomically on first submit.
CREATE TABLE IF NOT EXISTS runtime (singleton INTEGER PRIMARY KEY CHECK(singleton=1), epoch INTEGER NOT NULL) STRICT;
INSERT OR IGNORE INTO runtime VALUES(1,0);
CREATE TABLE IF NOT EXISTS run (
 id TEXT PRIMARY KEY, session TEXT NOT NULL REFERENCES member(id),
 state TEXT NOT NULL CHECK(state IN ('queued','running','failed','interrupted','succeeded','external_busy')),
 epoch INTEGER NOT NULL, bytes INTEGER NOT NULL, spec BLOB NOT NULL,
 seq INTEGER NOT NULL, snapshot BLOB NOT NULL
) STRICT;
CREATE UNIQUE INDEX IF NOT EXISTS one_writer ON run(session) WHERE state IN ('queued','running');
CREATE INDEX IF NOT EXISTS admission ON run(state);
CREATE TABLE IF NOT EXISTS event (
 run TEXT NOT NULL REFERENCES run(id),seq INTEGER NOT NULL,body BLOB NOT NULL,PRIMARY KEY(run,seq)
) STRICT;
