-- Build archives a publisher picked for a draft but has not published yet.
-- The draft holds only the opaque selection_id; the file location never
-- leaves the desktop. Size, modification time and (where the platform has
-- them) device and inode detect a file changed since it was picked, so a
-- different file is never published under the same selection.
CREATE TABLE IF NOT EXISTS archive_selections (
    selection_id TEXT PRIMARY KEY NOT NULL,
    publisher_npub TEXT NOT NULL,
    source_path TEXT NOT NULL,
    filename TEXT NOT NULL,
    size INTEGER NOT NULL CHECK (size >= 0),
    modified_unix_nanos INTEGER,
    device INTEGER,
    inode INTEGER,
    created_at INTEGER NOT NULL CHECK (created_at >= 0)
);

CREATE INDEX IF NOT EXISTS idx_archive_selections_publisher
    ON archive_selections (publisher_npub, created_at);
