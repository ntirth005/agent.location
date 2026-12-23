CREATE TABLE feedback (
  id INTEGER PRIMARY KEY,
  created_at TEXT NOT NULL,
  rating INTEGER,
  message TEXT NOT NULL,
  contact TEXT,
  visitor TEXT NOT NULL -- daily hash, only for the limit
);
CREATE INDEX feedback_visitor ON feedback (visitor);
