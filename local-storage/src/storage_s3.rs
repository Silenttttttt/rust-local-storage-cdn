//! Storage operations the S3 API needs as a backup target (pgBackRest) and a write-once audit
//! store: byte-ordered listing from a cursor, conditional writes, Object Lock retention and
//! multipart uploads. A child module of `storage`, so it shares `StorageManager`'s internals.
//!
//! Retention binds everything that can remove or replace an object: `store_file` (every upload
//! path, REST or S3, CopyObject included), `delete_file` (REST, S3, the TTL sweep) and
//! `delete_bucket` all refuse while a lock is in force. Nothing (no key, the admin's included)
//! can shorten or lift a lock: there is no API for it.

use super::*;
use chrono::{DateTime, Utc};
use sqlx::Row;
use std::sync::OnceLock;

/// Uploads in progress live here, under the storage root (not a valid bucket name: buckets are
/// created through `create_bucket`, which names them by the request path, and a leading dot is
/// refused by `valid_bucket_name`).
pub const MULTIPART_DIR: &str = ".multipart";
/// Open multipart uploads per access key (pgBackRest keeps one per process).
const MAX_OPEN_UPLOADS_PER_KEY: i64 = 16;

/// `S3_MAX_RETENTION_DAYS` (default 3650): the furthest retain-until date a lock may carry.
fn max_retention_days() -> i64 {
    static DAYS: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *DAYS.get_or_init(|| {
        std::env::var("S3_MAX_RETENTION_DAYS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|d: &i64| (1..=36_500).contains(d))
            .unwrap_or(3650)
    })
}

/// Total bytes of an upload's stored parts, leaving out `except` (a part being replaced).
async fn parts_size(dir: &std::path::Path, except: Option<i32>) -> Result<u64> {
    let mut total = 0u64;
    let mut entries = match fs::read_dir(dir).await {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let Some(number) = name.to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        if Some(number) == except {
            continue;
        }
        total += entry.metadata().await?.len();
    }
    Ok(total)
}
pub const MAX_PARTS: i32 = 10_000;
/// Multipart uploads untouched this long are swept (an aborted pgBackRest run, a killed client).
pub const STALE_MULTIPART_HOURS: i64 = 48;

#[derive(Debug, Clone, PartialEq)]
pub struct ObjectLock {
    /// `COMPLIANCE` or `GOVERNANCE`; both are enforced as COMPLIANCE (nobody may bypass).
    pub mode: String,
    pub retain_until: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct MultipartUpload {
    pub upload_id: String,
    pub bucket: String,
    pub key: String,
    pub content_type: Option<String>,
    pub lock: Option<ObjectLock>,
}

/// Serializes writes to the SAME (bucket, key): the existence / lock check and the write happen as
/// one step, so a locked write can never race an overwrite of that key. Different keys hash to
/// (almost always) different shards and proceed in parallel. One replica runs at a time (the
/// deployment's `replicas: 1`), so an in-process lock is enough.
const WRITE_SHARDS: usize = 256;

pub(super) fn write_gate(bucket: &str, key: &str) -> &'static tokio::sync::Mutex<()> {
    static GATES: OnceLock<Vec<tokio::sync::Mutex<()>>> = OnceLock::new();
    let gates = GATES.get_or_init(|| (0..WRITE_SHARDS).map(|_| tokio::sync::Mutex::new(())).collect());
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&(bucket, key), &mut h);
    &gates[(std::hash::Hasher::finish(&h) as usize) % WRITE_SHARDS]
}

/// S3 bucket names: 3-63 characters, lowercase letters, digits, dots and hyphens, starting and
/// ending with a letter or digit.
pub fn valid_bucket_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (3..=63).contains(&bytes.len())
        && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'.' || *b == b'-')
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
}

fn valid_upload_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

impl StorageManager {
    // ---- buckets ----

    pub async fn bucket_row_exists(&self, bucket: &str) -> Result<bool> {
        Ok(sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM buckets WHERE name = $1)")
            .bind(bucket)
            .fetch_one(&self.pool)
            .await?)
    }

    /// CreateBucket; `object_lock` turns write-once retention on for the bucket (it can never be
    /// turned off).
    pub async fn create_bucket_s3(&self, bucket: &str, object_lock: bool) -> Result<()> {
        if !valid_bucket_name(bucket) {
            return Err(StorageError::InvalidBucket(format!("invalid bucket name: {}", bucket)));
        }
        self.create_bucket(bucket).await?;
        if object_lock {
            sqlx::query("INSERT INTO bucket_object_lock (bucket) VALUES ($1) ON CONFLICT (bucket) DO NOTHING")
                .bind(bucket)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    pub async fn bucket_lock_enabled(&self, bucket: &str) -> Result<bool> {
        Ok(sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM bucket_object_lock WHERE bucket = $1)")
            .bind(bucket)
            .fetch_one(&self.pool)
            .await?)
    }

    // ---- locks ----

    pub async fn object_lock(&self, bucket: &str, key: &str) -> Result<Option<ObjectLock>> {
        let row = sqlx::query("SELECT mode, retain_until FROM object_locks WHERE bucket = $1 AND key = $2")
            .bind(bucket)
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| ObjectLock { mode: r.get("mode"), retain_until: r.get("retain_until") }))
    }

    /// Refuses while (bucket, key) is under retention.
    pub async fn check_not_locked(&self, bucket: &str, key: &str) -> Result<()> {
        if let Some(lock) = self.object_lock(bucket, key).await? {
            if lock.retain_until > Utc::now() {
                return Err(StorageError::Forbidden(format!(
                    "{}/{} is write-once ({}) until {}",
                    bucket,
                    key,
                    lock.mode,
                    lock.retain_until.to_rfc3339()
                )));
            }
        }
        Ok(())
    }

    pub async fn check_bucket_has_no_active_locks(&self, bucket: &str) -> Result<()> {
        let locked: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM object_locks WHERE bucket = $1 AND retain_until > NOW()")
                .bind(bucket)
                .fetch_one(&self.pool)
                .await?;
        if locked > 0 {
            return Err(StorageError::Forbidden(format!(
                "bucket {} holds {} write-once object(s) still under retention",
                bucket, locked
            )));
        }
        Ok(())
    }

    /// Checks a requested lock: the bucket must have Object Lock on and the date must be ahead.
    async fn validate_lock(&self, bucket: &str, lock: &ObjectLock) -> Result<()> {
        if !self.bucket_lock_enabled(bucket).await? {
            return Err(StorageError::BadRequest(format!(
                "bucket {} has no Object Lock configuration",
                bucket
            )));
        }
        if lock.mode != "COMPLIANCE" && lock.mode != "GOVERNANCE" {
            return Err(StorageError::BadRequest(format!("unknown Object Lock mode {}", lock.mode)));
        }
        if lock.retain_until <= Utc::now() {
            return Err(StorageError::BadRequest("retain-until date must be in the future".into()));
        }
        // Nobody can shorten or remove a lock, the admin included, so a far-future date (a stolen
        // write key locking junk until 9999) would hold the disk for good.
        let max_days = max_retention_days();
        if lock.retain_until > Utc::now() + chrono::Duration::days(max_days) {
            return Err(StorageError::BadRequest(format!(
                "retain-until date is more than {} days away (S3_MAX_RETENTION_DAYS)",
                max_days
            )));
        }
        Ok(())
    }

    // ---- writes ----

    /// PutObject (and the last step of a multipart upload): `if_none_match` refuses (as
    /// `AlreadyExists`) when the key exists; `lock` stores the object under retention. The
    /// existence check, the lock and the write happen under one gate, and the lock row is
    /// written before the bytes, so there is no moment where a locked upload exists unlocked.
    pub async fn put_object_s3(
        &self,
        bucket: &str,
        key: &str,
        content: Vec<u8>,
        content_type: Option<String>,
        if_none_match: bool,
        lock: Option<ObjectLock>,
        opts: StoreOptions,
    ) -> Result<StoredFile> {
        if !super::safe_relative_key(key) {
            return Err(StorageError::InvalidKey(format!("invalid key: {}", key)));
        }
        let _gate = write_gate(bucket, key).lock().await;
        let exists = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM files WHERE bucket = $1 AND key = $2 AND (expires_at IS NULL OR expires_at > NOW()))",
        )
        .bind(bucket)
        .bind(key)
        .fetch_one(&self.pool)
        .await?;
        if if_none_match && exists {
            return Err(StorageError::AlreadyExists { bucket: bucket.into(), key: key.into() });
        }
        self.check_not_locked(bucket, key).await?;
        let Some(lock) = lock else {
            return self.store_file_unchecked(bucket, key, content, content_type, opts).await;
        };
        self.validate_lock(bucket, &lock).await?;
        sqlx::query(
            "INSERT INTO object_locks (bucket, key, mode, retain_until) VALUES ($1, $2, $3, $4)
             ON CONFLICT (bucket, key) DO UPDATE SET mode = EXCLUDED.mode, retain_until = EXCLUDED.retain_until
             WHERE object_locks.retain_until <= NOW()",
        )
        .bind(bucket)
        .bind(key)
        .bind(&lock.mode)
        .bind(lock.retain_until)
        .execute(&self.pool)
        .await?;
        match self.store_file_unchecked(bucket, key, content, content_type, opts).await {
            Ok(file) => Ok(file),
            Err(e) => {
                // Nothing was stored: don't leave a lock on a key that holds no object (it would
                // block the client's retry until the date). Only when no object exists.
                if !exists {
                    let _ = sqlx::query("DELETE FROM object_locks WHERE bucket = $1 AND key = $2")
                        .bind(bucket)
                        .bind(key)
                        .execute(&self.pool)
                        .await;
                }
                Err(e)
            }
        }
    }

    // ---- listing ----

    /// Keys of `bucket` starting with `prefix`, after `after` (exclusive), in byte order (S3's
    /// order), skipping expired files. `prefix` is matched literally (no LIKE wildcards).
    pub async fn list_keys(&self, bucket: &str, prefix: &str, after: Option<&str>, limit: i64) -> Result<Vec<FileInfo>> {
        let files: Vec<StoredFile> = sqlx::query_as(
            r#"SELECT * FROM files
               WHERE bucket = $1
                 AND left(key, char_length($2)) = $2
                 AND ($3::text IS NULL OR key COLLATE "C" > $3::text COLLATE "C")
                 AND (expires_at IS NULL OR expires_at > NOW())
               ORDER BY key COLLATE "C"
               LIMIT $4"#,
        )
        .bind(bucket)
        .bind(prefix)
        .bind(after)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(files.into_iter().map(FileInfo::from).collect())
    }

    // ---- multipart ----

    fn multipart_path(&self, upload_id: &str) -> PathBuf {
        self.base_path.join(MULTIPART_DIR).join(upload_id)
    }

    pub async fn multipart_create(
        &self,
        bucket: &str,
        key: &str,
        content_type: Option<String>,
        lock: Option<ObjectLock>,
        access_key: &str,
    ) -> Result<String> {
        if !super::safe_relative_key(key) {
            return Err(StorageError::InvalidKey(format!("invalid key: {}", key)));
        }
        if !self.bucket_row_exists(bucket).await? {
            return Err(StorageError::InvalidBucket(bucket.to_string()));
        }
        self.check_not_locked(bucket, key).await?;
        if let Some(lock) = &lock {
            self.validate_lock(bucket, lock).await?;
        }
        let open: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM multipart_uploads WHERE access_key = $1")
            .bind(access_key)
            .fetch_one(&self.pool)
            .await?;
        if open >= MAX_OPEN_UPLOADS_PER_KEY {
            return Err(StorageError::BadRequest(format!(
                "{} multipart uploads already open for this key; complete or abort one",
                open
            )));
        }
        let upload_id = Uuid::new_v4().simple().to_string();
        fs::create_dir_all(self.multipart_path(&upload_id)).await?;
        sqlx::query(
            "INSERT INTO multipart_uploads (upload_id, bucket, key, content_type, lock_mode, retain_until, access_key)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(&upload_id)
        .bind(bucket)
        .bind(key)
        .bind(content_type)
        .bind(lock.as_ref().map(|l| l.mode.clone()))
        .bind(lock.as_ref().map(|l| l.retain_until))
        .bind(access_key)
        .execute(&self.pool)
        .await?;
        Ok(upload_id)
    }

    pub async fn multipart_get(&self, upload_id: &str) -> Result<Option<MultipartUpload>> {
        if !valid_upload_id(upload_id) {
            return Ok(None);
        }
        let row = sqlx::query(
            "SELECT upload_id, bucket, key, content_type, lock_mode, retain_until FROM multipart_uploads WHERE upload_id = $1",
        )
        .bind(upload_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| {
            let mode: Option<String> = r.get("lock_mode");
            let until: Option<DateTime<Utc>> = r.get("retain_until");
            MultipartUpload {
                upload_id: r.get("upload_id"),
                bucket: r.get("bucket"),
                key: r.get("key"),
                content_type: r.get("content_type"),
                lock: mode.zip(until).map(|(mode, retain_until)| ObjectLock { mode, retain_until }),
            }
        }))
    }

    /// Stores one part (written to a temporary name, then renamed: a part is never half there).
    /// Returns its MD5 (hex), the part's ETag.
    pub async fn multipart_put_part(&self, upload_id: &str, part_number: i32, content: &[u8]) -> Result<String> {
        if !(1..=MAX_PARTS).contains(&part_number) {
            return Err(StorageError::BadRequest(format!("part number must be 1..{}", MAX_PARTS)));
        }
        let dir = self.multipart_path(upload_id);
        // The parts together can't exceed the largest object: otherwise they pile up on disk, and
        // Complete would have to refuse them anyway.
        let others = parts_size(&dir, Some(part_number)).await?;
        let max = self.max_file_size() as u64;
        if others + content.len() as u64 > max {
            return Err(StorageError::PayloadTooLarge(format!("the upload's parts exceed {} bytes", max)));
        }
        let tmp = dir.join(format!("{}.tmp-{}", part_number, Uuid::new_v4().simple()));
        fs::write(&tmp, content).await?;
        fs::rename(&tmp, dir.join(part_number.to_string())).await?;
        // created_at is not refreshed here: an upload is swept STALE_MULTIPART_HOURS after it
        // started, however many parts keep arriving.
        Ok(format!("{:x}", md5::compute(content)))
    }

    /// Bytes the listed parts take on disk (each must exist), checked against the largest object
    /// before Complete reads any of them into memory.
    pub async fn multipart_size(&self, upload_id: &str, parts: &[(i32, String)]) -> Result<u64> {
        let dir = self.multipart_path(upload_id);
        let mut total = 0u64;
        for (number, _) in parts {
            if !(1..=MAX_PARTS).contains(number) {
                return Err(StorageError::BadRequest(format!("part number must be 1..{}", MAX_PARTS)));
            }
            let meta = fs::metadata(dir.join(number.to_string()))
                .await
                .map_err(|_| StorageError::BadRequest(format!("part {} was not uploaded", number)))?;
            total += meta.len();
        }
        let max = self.max_file_size() as u64;
        if total > max {
            return Err(StorageError::PayloadTooLarge(format!("object is {} bytes, the limit is {}", total, max)));
        }
        Ok(total)
    }

    /// Assembles the listed parts (ascending part numbers, each ETag matching its stored part)
    /// into the object, then removes the upload. Returns the stored file and the multipart ETag
    /// (`md5(concat(part md5s))-N`, as S3 computes it).
    pub async fn multipart_complete(
        &self,
        upload: &MultipartUpload,
        parts: &[(i32, String)],
        opts: StoreOptions,
    ) -> Result<(StoredFile, String)> {
        if parts.is_empty() {
            return Err(StorageError::BadRequest("CompleteMultipartUpload lists no parts".into()));
        }
        let dir = self.multipart_path(&upload.upload_id);
        let mut content = Vec::new();
        let mut md5s = Vec::with_capacity(parts.len() * 16);
        let mut previous = 0;
        for (number, etag) in parts {
            if *number <= previous {
                return Err(StorageError::BadRequest("parts must be listed in ascending order".into()));
            }
            previous = *number;
            let bytes = fs::read(dir.join(number.to_string()))
                .await
                .map_err(|_| StorageError::BadRequest(format!("part {} was not uploaded", number)))?;
            let digest = md5::compute(&bytes);
            if etag.trim_matches('"').to_ascii_lowercase() != format!("{:x}", digest) {
                return Err(StorageError::BadRequest(format!("part {} ETag does not match", number)));
            }
            md5s.extend_from_slice(&digest.0);
            content.extend_from_slice(&bytes);
        }
        let max = self.max_file_size();
        if content.len() > max {
            return Err(StorageError::PayloadTooLarge(format!("object is {} bytes, the limit is {}", content.len(), max)));
        }
        let file = self
            .put_object_s3(
                &upload.bucket,
                &upload.key,
                content,
                upload.content_type.clone(),
                false,
                upload.lock.clone(),
                opts,
            )
            .await?;
        let etag = format!("{:x}-{}", md5::compute(&md5s), parts.len());
        self.multipart_abort(&upload.upload_id).await?;
        Ok((file, etag))
    }

    /// Removes an upload and its parts (also the last step of `multipart_complete`).
    pub async fn multipart_abort(&self, upload_id: &str) -> Result<()> {
        if !valid_upload_id(upload_id) {
            return Err(StorageError::BadRequest("invalid upload id".into()));
        }
        sqlx::query("DELETE FROM multipart_uploads WHERE upload_id = $1")
            .bind(upload_id)
            .execute(&self.pool)
            .await?;
        match fs::remove_dir_all(self.multipart_path(upload_id)).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Removes uploads untouched for `STALE_MULTIPART_HOURS`. Returns how many.
    pub async fn sweep_stale_multipart(&self) -> Result<usize> {
        let stale: Vec<String> = sqlx::query_scalar(
            "SELECT upload_id FROM multipart_uploads WHERE created_at < NOW() - make_interval(hours => $1::int)",
        )
        .bind(STALE_MULTIPART_HOURS as i32)
        .fetch_all(&self.pool)
        .await?;
        for id in &stale {
            self.multipart_abort(id).await?;
        }
        Ok(stale.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_names() {
        for ok in ["truco-backups", "abc", "a.b-c1"] {
            assert!(valid_bucket_name(ok), "{}", ok);
        }
        for bad in [".multipart", "ab", "Truco", "-x-", "x_y", &"a".repeat(64)] {
            assert!(!valid_bucket_name(bad), "{}", bad);
        }
    }

    #[test]
    fn same_key_same_gate_other_keys_spread() {
        assert!(std::ptr::eq(write_gate("b", "k"), write_gate("b", "k")));
        let distinct: std::collections::HashSet<*const tokio::sync::Mutex<()>> =
            (0..64).map(|i| write_gate("b", &format!("k{}", i)) as *const _).collect();
        assert!(distinct.len() > 32, "keys spread over shards: {}", distinct.len());
    }

    #[test]
    fn upload_ids() {
        assert!(valid_upload_id(&Uuid::new_v4().simple().to_string()));
        assert!(!valid_upload_id("../../etc"));
        assert!(!valid_upload_id("abc"));
    }
}
