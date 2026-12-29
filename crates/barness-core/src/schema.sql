CREATE TABLE sessions (
  id         INTEGER PRIMARY KEY,
  parent_id  INTEGER REFERENCES sessions(id) ON DELETE CASCADE,
  project    TEXT NOT NULL,
  description TEXT,
  created_at INTEGER NOT NULL,
  outcome    TEXT CHECK (json_valid(outcome)),
  is_orchestrator INTEGER NOT NULL CHECK (is_orchestrator IN (0, 1))
) STRICT;

CREATE TABLE messages (
  session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  position   INTEGER NOT NULL,
  created_at INTEGER NOT NULL,
  message    TEXT NOT NULL CHECK (json_valid(message)),
  PRIMARY KEY (session_id, position)
) STRICT;

CREATE INDEX sessions_by_project ON sessions(project);
CREATE INDEX sessions_by_parent ON sessions(parent_id);

CREATE TABLE summaries (
  id                  INTEGER PRIMARY KEY,
  session_id          INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  position            INTEGER NOT NULL,
  first_kept_position INTEGER NOT NULL,
  created_at          INTEGER NOT NULL,
  summary             TEXT NOT NULL
) STRICT;

CREATE INDEX summaries_by_session ON summaries(session_id);
