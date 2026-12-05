-- Media a publisher added to a draft Store Page but has not uploaded yet.
-- The draft holds only the opaque staged_id; the file location never leaves
-- the desktop. Size and modification time detect a file changed since it was
-- picked, so a different file is never uploaded under the same entry.
CREATE TABLE IF NOT EXISTS blossom_staged_media (
    staged_id TEXT PRIMARY KEY NOT NULL,
    publisher_pubkey TEXT NOT NULL,
    path TEXT NOT NULL,
    filename TEXT NOT NULL,
    mime_type TEXT NOT NULL,
    size INTEGER NOT NULL CHECK (size >= 0),
    modified_unix_nanos INTEGER,
    created_at INTEGER NOT NULL CHECK (created_at >= 0)
);

CREATE INDEX IF NOT EXISTS idx_blossom_staged_media_publisher
    ON blossom_staged_media (publisher_pubkey, created_at);
