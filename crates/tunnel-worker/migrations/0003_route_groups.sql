-- Several clients may serve one (kind, matcher), forming a route group. SQLite
-- cannot alter a table constraint, so the table is rebuilt; nothing references
-- routes, so dropping it cascades nowhere.
CREATE TABLE routes_new (
  id           TEXT PRIMARY KEY,
  client_id    TEXT NOT NULL REFERENCES clients(id) ON DELETE CASCADE,
  kind         TEXT NOT NULL,
  matcher      TEXT NOT NULL,
  target       TEXT NOT NULL,
  strip_prefix INTEGER NOT NULL DEFAULT 1,
  created_at   INTEGER NOT NULL,
  UNIQUE(kind, matcher, client_id)
);

INSERT INTO routes_new (id, client_id, kind, matcher, target, strip_prefix, created_at)
  SELECT id, client_id, kind, matcher, target, strip_prefix, created_at FROM routes;

DROP TABLE routes;
ALTER TABLE routes_new RENAME TO routes;

CREATE INDEX idx_routes_client ON routes(client_id);
