-- Records that the publisher's NIP/BUD-03 kind 10063 Blossom server list was
-- checked once, so servers the user later removes are never re-imported.
CREATE TABLE IF NOT EXISTS blossom_server_list_imports (
    publisher_pubkey TEXT PRIMARY KEY NOT NULL,
    source_event_id TEXT,
    imported_count INTEGER NOT NULL CHECK (imported_count >= 0),
    imported_at INTEGER NOT NULL CHECK (imported_at >= 0)
);
