-- S3 API as a backup target (2026-12-22): what pgBackRest and a write-once audit store need.
-- Kept in tables of their own so the `files` row shape (and every compiled query on it) is
-- unchanged.

-- Write-once (Object Lock, COMPLIANCE semantics): a bucket must be created with object lock on
-- before any object in it may carry a retention date.
CREATE TABLE bucket_object_lock (
    bucket VARCHAR(255) PRIMARY KEY REFERENCES buckets(name) ON DELETE CASCADE ON UPDATE CASCADE,
    enabled_at TIMESTAMP WITH TIME ZONE NOT NULL DEFAULT NOW()
);

-- One row per locked object. Until retain_until passes, nobody (not even the admin key, not the
-- REST API, not the TTL sweep, not a bucket delete) may delete or overwrite (bucket, key).
CREATE TABLE object_locks (
    bucket VARCHAR(255) NOT NULL,
    key VARCHAR(1024) NOT NULL,
    mode VARCHAR(16) NOT NULL CHECK (mode IN ('COMPLIANCE', 'GOVERNANCE')),
    retain_until TIMESTAMP WITH TIME ZONE NOT NULL,
    PRIMARY KEY (bucket, key)
);

-- Multipart uploads in progress (parts live on disk under <STORAGE_PATH>/.multipart/<upload_id>/).
CREATE TABLE multipart_uploads (
    upload_id VARCHAR(64) PRIMARY KEY,
    bucket VARCHAR(255) NOT NULL REFERENCES buckets(name) ON DELETE CASCADE ON UPDATE CASCADE,
    key VARCHAR(1024) NOT NULL,
    content_type VARCHAR(255),
    lock_mode VARCHAR(16),
    retain_until TIMESTAMP WITH TIME ZONE,
    access_key VARCHAR(128) NOT NULL,
    created_at TIMESTAMP WITH TIME ZONE NOT NULL DEFAULT NOW()
);
CREATE INDEX idx_multipart_uploads_created ON multipart_uploads (created_at);

-- ListObjectsV2 walks keys in byte order (S3's order) from a cursor.
CREATE INDEX idx_files_bucket_key_c ON files (bucket, key COLLATE "C");
