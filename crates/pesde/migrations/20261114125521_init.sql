CREATE TABLE IF NOT EXISTS `package_cache` (
    id TEXT PRIMARY KEY NOT NULL,
    inspection BLOB NOT NULL,
    layout BLOB NOT NULL,
    checksum TEXT
) WITHOUT ROWID;