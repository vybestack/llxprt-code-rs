PRAGMA user_version=1;
CREATE TABLE catalog (
  singleton INTEGER PRIMARY KEY CHECK(singleton=1),
  rev INTEGER NOT NULL CHECK(rev>=0), state BLOB NOT NULL
) STRICT;
-- A non-null pointer into this project's own membership enforces exactly one role,
-- even while creating the first member in the same transaction.
CREATE TABLE project (
  id TEXT PRIMARY KEY, rank INTEGER NOT NULL UNIQUE, coordinator TEXT NOT NULL,
  config BLOB NOT NULL,
  FOREIGN KEY(id, coordinator) REFERENCES member(project,id) DEFERRABLE INITIALLY DEFERRED
) STRICT;
CREATE TABLE member (
  id TEXT PRIMARY KEY, project TEXT NOT NULL REFERENCES project(id),
  archived INTEGER NOT NULL CHECK(archived IN (0,1)), binding BLOB NOT NULL,
  UNIQUE(project,id)
) STRICT;
CREATE TABLE receipt (
  token BLOB PRIMARY KEY, value BLOB NOT NULL
) STRICT;
