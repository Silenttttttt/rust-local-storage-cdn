//! The S3-compatible API (mounted at /v2). Every handler first verifies the SigV4 signature
//! (which names the credential: the admin key or a scoped `S3_KEYS` key, see `policy`), then
//! checks that credential may take this exact action on this exact bucket, and only then
//! touches storage. Write-once retention is enforced underneath, in storage, for every key.

use axum::{
    body::Bytes,
    extract::{OriginalUri, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

use crate::{
    app::AppState,
    errors::StorageError,
    s3::{
        auth::verify_sigv4,
        error::S3Error,
        policy::{Action, Credential},
        xml::{self, to_xml},
    },
    storage::{s3_ext::ObjectLock, StoreOptions},
};

/// Uses the untouched original URI (routes are nested under /v2; the client signed the full path
/// it actually sent, or the path without /v2 behind a gateway: see `auth::verify_sigv4`).
fn verify(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &axum::http::Uri,
    body: &[u8],
) -> Result<Credential, S3Error> {
    let s3_config = state
        .s3_config
        .clone()
        .ok_or_else(|| S3Error::not_implemented("S3 v2 API is not configured"))?;
    verify_sigv4(headers, method, uri, body, &s3_config)
}

fn etag(hash_md5: &str) -> String {
    format!("\"{}\"", hash_md5)
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn xml_response<T: serde::Serialize>(status: StatusCode, body: &T) -> Response {
    (status, [(header::CONTENT_TYPE, "application/xml")], to_xml(body)).into_response()
}

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

/// Content-MD5 and x-amz-checksum-sha256, when sent, must match the body (S3 answers BadDigest).
fn check_integrity(headers: &HeaderMap, body: &[u8]) -> Result<(), S3Error> {
    if let Some(declared) = header_str(headers, "content-md5") {
        if b64().encode(md5::compute(body).0) != declared.trim() {
            return Err(S3Error::bad_digest("The Content-MD5 you specified did not match what we received"));
        }
    }
    if let Some(declared) = header_str(headers, "x-amz-checksum-sha256") {
        if b64().encode(Sha256::digest(body)) != declared.trim() {
            return Err(S3Error::bad_digest("The SHA256 you specified did not match the calculated checksum"));
        }
    }
    // Checksums this service doesn't compute (aws-cli sends CRC64NVME by default) are acceptable
    // only when the signature already covers the body: `verify_sigv4` checked the body against a
    // signed x-amz-content-sha256 (anything but UNSIGNED-PAYLOAD), which is a stronger guarantee.
    for other in ["x-amz-checksum-crc32", "x-amz-checksum-crc32c", "x-amz-checksum-crc64nvme", "x-amz-checksum-sha1"] {
        if headers.contains_key(other) && !payload_hash_signed(headers) {
            return Err(S3Error::not_implemented(format!(
                "{} is verified here only with a signed payload; use Content-MD5 or x-amz-checksum-sha256",
                other
            )));
        }
    }
    Ok(())
}

/// The request signed the body's SHA-256 (already checked against the body in `verify_sigv4`).
fn payload_hash_signed(headers: &HeaderMap) -> bool {
    header_str(headers, "x-amz-content-sha256")
        .map(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or(false)
}

/// The Object Lock a PUT / CreateMultipartUpload asks for. A lock needs an integrity header
/// (as S3 requires). Legal holds aren't supported.
fn requested_lock(headers: &HeaderMap) -> Result<Option<ObjectLock>, S3Error> {
    if headers.contains_key("x-amz-object-lock-legal-hold") {
        return Err(S3Error::not_implemented("Object Lock legal holds are not supported"));
    }
    let mode = header_str(headers, "x-amz-object-lock-mode");
    let until = header_str(headers, "x-amz-object-lock-retain-until-date");
    match (mode, until) {
        (None, None) => Ok(None),
        (Some(mode), Some(until)) => {
            let retain_until = DateTime::parse_from_rfc3339(until)
                .map_err(|_| S3Error::invalid_request("x-amz-object-lock-retain-until-date is not an ISO 8601 date"))?
                .with_timezone(&Utc);
            Ok(Some(ObjectLock { mode: mode.to_string(), retain_until }))
        }
        _ => Err(S3Error::invalid_request(
            "x-amz-object-lock-mode and x-amz-object-lock-retain-until-date go together",
        )),
    }
}

fn require_integrity_for_lock(headers: &HeaderMap) -> Result<(), S3Error> {
    let other_checksum = ["x-amz-checksum-crc32", "x-amz-checksum-crc32c", "x-amz-checksum-crc64nvme", "x-amz-checksum-sha1"]
        .iter()
        .any(|h| headers.contains_key(*h));
    if headers.contains_key("content-md5")
        || headers.contains_key("x-amz-checksum-sha256")
        || (other_checksum && payload_hash_signed(headers))
    {
        Ok(())
    } else {
        Err(S3Error::invalid_request(
            "Content-MD5 OR x-amz-checksum- HTTP header is required for Put Object requests with Object Lock parameters",
        ))
    }
}

fn add_lock_headers(response_headers: &mut HeaderMap, lock: &Option<ObjectLock>) {
    if let Some(lock) = lock {
        if lock.retain_until > Utc::now() {
            if let Ok(v) = HeaderValue::from_str(&lock.mode) {
                response_headers.insert("x-amz-object-lock-mode", v);
            }
            if let Ok(v) = HeaderValue::from_str(&lock.retain_until.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)) {
                response_headers.insert("x-amz-object-lock-retain-until-date", v);
            }
        }
    }
}

/// A bucket must exist for anything but the admin's legacy auto-create on PutObject.
async fn require_bucket(state: &AppState, bucket: &str) -> Result<(), S3Error> {
    let storage = state.storage.read().await;
    if storage.bucket_row_exists(bucket).await.map_err(S3Error::from)? {
        Ok(())
    } else {
        Err(S3Error::no_such_bucket(bucket))
    }
}

// ---- Buckets ----

pub async fn list_buckets(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, S3Error> {
    let cred = verify(&state, &headers, &method, &uri, &body)?;

    let storage = state.storage.read().await;
    let buckets = storage.list_buckets_with_created_at().await.map_err(S3Error::from)?;
    // A scoped key sees only its own buckets.
    let visible = buckets.into_iter().filter(|(name, _)| match &cred.scope {
        None => true,
        Some((allowed, _)) => allowed.contains(name),
    });

    let result = xml::ListAllMyBucketsResult {
        xmlns: xml::XMLNS.to_string(),
        owner: xml::Owner { id: "local".to_string(), display_name: "local".to_string() },
        buckets: xml::Buckets {
            bucket: visible
                .map(|(name, created_at)| xml::BucketEntry { name, creation_date: created_at.to_rfc3339() })
                .collect(),
        },
    };
    Ok(xml_response(StatusCode::OK, &result))
}

pub async fn create_bucket(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    Path(bucket): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, S3Error> {
    let cred = verify(&state, &headers, &method, &uri, &body)?;
    cred.require_admin()?;
    let object_lock = header_str(&headers, "x-amz-bucket-object-lock-enabled")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    let storage = state.storage.read().await;
    storage.create_bucket_s3(&bucket, object_lock).await.map_err(S3Error::from)?;

    Ok((StatusCode::OK, [(header::LOCATION, format!("/{}", bucket))]).into_response())
}

pub async fn delete_bucket(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    Path(bucket): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, S3Error> {
    let cred = verify(&state, &headers, &method, &uri, &body)?;
    cred.require_admin()?;

    let storage = state.storage.read().await;
    storage.delete_bucket(&bucket).await.map_err(S3Error::from)?;

    Ok(StatusCode::NO_CONTENT.into_response())
}

/// HeadBucket: 200 if the bucket exists and the key may list it.
pub async fn head_bucket(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    Path(bucket): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, S3Error> {
    let cred = verify(&state, &headers, &method, &uri, &body)?;
    cred.require(Action::List, &bucket)?;
    require_bucket(&state, &bucket).await?;
    Ok(StatusCode::OK.into_response())
}

/// One past every key that starts with `prefix` in byte order (U+10FFFF encodes as F4 8F BF BF,
/// above any byte a following UTF-8 character can start with): the cursor that skips a whole
/// CommonPrefix.
fn after_all_under(prefix: &str) -> String {
    format!("{}\u{10FFFF}", prefix)
}

/// S3's `encoding-type=url`: percent-encode everything but unreserved characters and `/`.
fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// What one listing page holds (`T`: a key, or a record carrying one).
#[derive(Debug, PartialEq)]
pub struct ListingPage<T> {
    pub keys: Vec<T>,
    pub common_prefixes: Vec<String>,
    pub truncated: bool,
    /// The cursor to continue from (exclusive), when truncated.
    pub next_cursor: Option<String>,
    /// v1 NextMarker: the last key or common prefix returned.
    pub last_returned: Option<String>,
}

impl<T> Default for ListingPage<T> {
    fn default() -> Self {
        Self { keys: Vec::new(), common_prefixes: Vec::new(), truncated: false, next_cursor: None, last_returned: None }
    }
}

/// Anything listed carries its key.
pub trait Keyed {
    fn key(&self) -> &str;
}
impl Keyed for String {
    fn key(&self) -> &str {
        self
    }
}
impl Keyed for crate::models::FileInfo {
    fn key(&self) -> &str {
        &self.key
    }
}

/// Groups a stream of byte-ordered keys into Contents and CommonPrefixes, S3-style. `fetch(cursor)`
/// returns the next batch of keys after `cursor` (exclusive), empty at the end. Common prefixes
/// count toward `max_keys`, like S3.
pub async fn paginate<T, F, Fut>(
    prefix: &str,
    delimiter: Option<&str>,
    start: Option<String>,
    max_keys: usize,
    mut fetch: F,
) -> Result<ListingPage<T>, S3Error>
where
    T: Keyed,
    F: FnMut(Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<T>, S3Error>>,
{
    let mut page = ListingPage::default();
    let mut cursor = start;
    let mut skip: Option<String> = None;
    let mut emitted = 0usize;
    loop {
        let batch = fetch(cursor.clone()).await?;
        if batch.is_empty() {
            return Ok(page);
        }
        let mut next_cursor = batch.last().map(|item| item.key().to_string());
        for item in batch {
            let key = item.key().to_string();
            if let Some(cp) = &skip {
                if key.starts_with(cp.as_str()) {
                    continue;
                }
                skip = None;
            }
            let grouped = delimiter.filter(|d| !d.is_empty()).and_then(|d| {
                key[prefix.len()..].find(d).map(|i| key[..prefix.len() + i + d.len()].to_string())
            });
            if emitted == max_keys {
                page.truncated = true;
                return Ok(page);
            }
            emitted += 1;
            match grouped {
                Some(cp) => {
                    page.next_cursor = Some(after_all_under(&cp));
                    page.last_returned = Some(cp.clone());
                    page.common_prefixes.push(cp.clone());
                    skip = Some(cp);
                }
                None => {
                    page.next_cursor = Some(key.clone());
                    page.last_returned = Some(key);
                    page.keys.push(item);
                }
            }
        }
        // The batch ended inside a CommonPrefix: jump over the rest of it.
        if let (Some(cp), Some(last)) = (&skip, &next_cursor) {
            if last.starts_with(cp.as_str()) {
                next_cursor = Some(after_all_under(cp));
            }
        }
        cursor = next_cursor;
    }
}

pub async fn list_objects(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    Path(bucket): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, S3Error> {
    let cred = verify(&state, &headers, &method, &uri, &body)?;

    // Bucket subresources clients ask for.
    if query.contains_key("location") {
        cred.require(Action::List, &bucket)?;
        require_bucket(&state, &bucket).await?;
        let region = state.s3_config.as_ref().map(|c| c.region.clone()).unwrap_or_default();
        return Ok(xml_response(StatusCode::OK, &xml::LocationConstraint { xmlns: xml::XMLNS.into(), region }));
    }
    if query.contains_key("object-lock") {
        cred.require(Action::List, &bucket)?;
        require_bucket(&state, &bucket).await?;
        let storage = state.storage.read().await;
        if !storage.bucket_lock_enabled(&bucket).await.map_err(S3Error::from)? {
            return Err(S3Error::new(
                StatusCode::NOT_FOUND,
                "ObjectLockConfigurationNotFoundError",
                "Object Lock configuration does not exist for this bucket",
                format!("/{}", bucket),
            ));
        }
        return Ok(xml_response(
            StatusCode::OK,
            &xml::ObjectLockConfiguration { xmlns: xml::XMLNS.into(), object_lock_enabled: "Enabled".into() },
        ));
    }
    for unsupported in ["uploads", "versions", "versioning", "policy", "acl", "lifecycle", "tagging", "cors"] {
        if query.contains_key(unsupported) {
            return Err(S3Error::not_implemented(format!("?{} is not supported", unsupported)));
        }
    }

    cred.require(Action::List, &bucket)?;
    require_bucket(&state, &bucket).await?;

    let v2 = query.get("list-type").map(|v| v == "2").unwrap_or(false);
    let prefix = query.get("prefix").cloned().unwrap_or_default();
    let delimiter = query.get("delimiter").cloned().filter(|d| !d.is_empty());
    let url_encoding = match query.get("encoding-type").map(String::as_str) {
        None => false,
        Some("url") => true,
        Some(_) => return Err(S3Error::invalid_request("encoding-type must be url")),
    };
    let max_keys: usize = match query.get("max-keys") {
        None => 1000,
        Some(v) => v.parse::<i64>().map_err(|_| S3Error::invalid_request("max-keys must be an integer"))?.clamp(0, 1000) as usize,
    };

    let continuation_token = query.get("continuation-token").cloned();
    let start_after = query.get("start-after").cloned();
    let marker = query.get("marker").cloned();
    let start = if v2 {
        match &continuation_token {
            Some(token) => Some(
                String::from_utf8(
                    base64::engine::general_purpose::URL_SAFE_NO_PAD
                        .decode(token)
                        .map_err(|_| S3Error::invalid_request("The continuation token provided is incorrect"))?,
                )
                .map_err(|_| S3Error::invalid_request("The continuation token provided is incorrect"))?,
            ),
            None => start_after.clone(),
        }
    } else {
        // v1: a marker that is a CommonPrefix (ends with the delimiter) skips everything under it.
        marker.clone().map(|m| match &delimiter {
            Some(d) if m.ends_with(d.as_str()) => after_all_under(&m),
            _ => m,
        })
    };

    let storage = state.storage.read().await;
    let page: ListingPage<crate::models::FileInfo> = if max_keys == 0 {
        ListingPage::default()
    } else {
        paginate(&prefix, delimiter.as_deref(), start, max_keys, |cursor| {
            let storage = &storage;
            let bucket = &bucket;
            let prefix = &prefix;
            async move {
                storage
                    .list_keys(bucket, prefix, cursor.as_deref(), 1000)
                    .await
                    .map_err(S3Error::from)
            }
        })
        .await?
    };

    let enc = |v: String| if url_encoding { url_encode(&v) } else { v };
    let contents = page
        .keys
        .iter()
        .map(|f| xml::Content {
            key: enc(f.key.clone()),
            last_modified: f.upload_time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            etag: etag(&f.hash_md5),
            size: f.original_size,
            storage_class: "STANDARD".to_string(),
        })
        .collect::<Vec<_>>();
    let result = xml::ListBucketResult {
        xmlns: xml::XMLNS.to_string(),
        name: bucket,
        prefix: enc(prefix),
        delimiter: delimiter.map(enc),
        encoding_type: url_encoding.then(|| "url".to_string()),
        marker: (!v2).then(|| marker.clone().unwrap_or_default()),
        next_marker: if !v2 && page.truncated { page.last_returned.clone().map(enc) } else { None },
        key_count: v2.then(|| contents.len() + page.common_prefixes.len()),
        max_keys: max_keys as i64,
        is_truncated: page.truncated,
        continuation_token: if v2 { continuation_token } else { None },
        next_continuation_token: if v2 && page.truncated {
            page.next_cursor.as_ref().map(|c| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(c))
        } else {
            None
        },
        start_after: if v2 { start_after.map(enc) } else { None },
        common_prefixes: page.common_prefixes.into_iter().map(|p| xml::CommonPrefix { prefix: enc(p) }).collect(),
        contents,
    };
    Ok(xml_response(StatusCode::OK, &result))
}

// ---- Objects ----

/// PUT on a key: UploadPart (`?partNumber&uploadId`), CopyObject (`x-amz-copy-source`), or
/// PutObject.
pub async fn put_object(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    Path((bucket, key)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, S3Error> {
    let cred = verify(&state, &headers, &method, &uri, &body)?;
    for unsupported in ["retention", "legal-hold", "tagging", "acl"] {
        if query.contains_key(unsupported) {
            // Notably: no API can shorten or lift a retention date.
            return Err(S3Error::not_implemented(format!("PUT ?{} is not supported", unsupported)));
        }
    }
    cred.require(Action::Write, &bucket)?;

    if let (Some(part), Some(upload_id)) = (query.get("partNumber"), query.get("uploadId")) {
        let part_number: i32 = part.parse().map_err(|_| S3Error::invalid_request("partNumber must be an integer"))?;
        check_integrity(&headers, &body)?;
        let storage = state.storage.read().await;
        let upload = storage
            .multipart_get(upload_id)
            .await
            .map_err(S3Error::from)?
            .filter(|u| u.bucket == bucket && u.key == key)
            .ok_or_else(|| S3Error::no_such_upload(upload_id))?;
        let md5 = storage
            .multipart_put_part(&upload.upload_id, part_number, &body)
            .await
            .map_err(S3Error::from)?;
        return Ok((StatusCode::OK, [(header::ETAG, etag(&md5))]).into_response());
    }

    if !cred.is_admin() {
        require_bucket(&state, &bucket).await?;
    }

    // CopyObject shares the PutObject route/method in the real S3 API, disambiguated by this header.
    if let Some(source) = header_str(&headers, "x-amz-copy-source") {
        let decoded = percent_decode(source.split('?').next().unwrap_or(source));
        let decoded = decoded.trim_start_matches('/');
        let (src_bucket, src_key) = decoded
            .split_once('/')
            .ok_or_else(|| S3Error::invalid_request("Invalid x-amz-copy-source"))?;
        cred.require(Action::Read, src_bucket)?;
        if requested_lock(&headers)?.is_some() {
            return Err(S3Error::not_implemented("Object Lock on CopyObject is not supported"));
        }

        let storage = state.storage.read().await;
        let (content, content_type) = storage.get_file(src_bucket, src_key).await.map_err(S3Error::from)?;
        let file = storage
            .store_file(&bucket, &key, content, content_type, StoreOptions::default())
            .await
            .map_err(S3Error::from)?;

        let result = xml::CopyObjectResult {
            xmlns: xml::XMLNS.to_string(),
            etag: etag(&file.hash_md5),
            last_modified: file.upload_time.map(|t| t.to_rfc3339()).unwrap_or_default(),
        };
        return Ok(xml_response(StatusCode::OK, &result));
    }

    check_integrity(&headers, &body)?;
    let lock = requested_lock(&headers)?;
    if lock.is_some() {
        require_integrity_for_lock(&headers)?;
    }
    let if_none_match = match header_str(&headers, "if-none-match") {
        None => false,
        Some(v) if v.trim() == "*" => true,
        Some(_) => return Err(S3Error::not_implemented("If-None-Match supports only *")),
    };
    if headers.contains_key("if-match") {
        return Err(S3Error::not_implemented("If-Match on PutObject is not supported"));
    }

    let content_type = header_str(&headers, header::CONTENT_TYPE.as_str()).map(|s| s.to_string());

    // Custom header, not a standard S3 one - real S3's own object expiration
    // is a bucket-wide Lifecycle policy, a much bigger feature than a
    // per-PutObject TTL. Same semantics as the custom REST API's own
    // `ttl_seconds` query param: omit entirely for a permanent object (the
    // default, and the only behavior before this existed).
    let expires_at = match header_str(&headers, "x-ttl-seconds") {
        None => None,
        Some(raw) => {
            let ttl: i64 = raw
                .parse()
                .map_err(|_| S3Error::invalid_request("X-Ttl-Seconds must be a positive integer"))?;
            if ttl <= 0 {
                return Err(S3Error::invalid_request("X-Ttl-Seconds must be a positive integer"));
            }
            if lock.is_some() {
                return Err(S3Error::invalid_request("X-Ttl-Seconds can't be combined with Object Lock"));
            }
            Some(crate::storage::expiry_after(ttl).ok_or_else(|| {
                S3Error::invalid_request("X-Ttl-Seconds is too large (at most 100 years)")
            })?)
        }
    };

    let opts = StoreOptions { expires_at, ..StoreOptions::default() };
    let storage = state.storage.read().await;
    let file = match storage
        .put_object_s3(&bucket, &key, body.to_vec(), content_type, if_none_match, lock, opts)
        .await
    {
        Ok(file) => file,
        Err(StorageError::AlreadyExists { .. }) => {
            return Err(S3Error::precondition_failed(format!("/{}/{}", bucket, key)));
        }
        Err(e) => return Err(S3Error::from(e)),
    };

    Ok((StatusCode::OK, [(header::ETAG, etag(&file.hash_md5))]).into_response())
}

/// `bytes=a-b`, `bytes=a-`, `bytes=-n` → an inclusive byte range within `len`.
fn parse_range(value: &str, len: usize) -> Result<Option<(usize, usize)>, S3Error> {
    let Some(spec) = value.trim().strip_prefix("bytes=") else { return Ok(None) };
    if spec.contains(',') || len == 0 {
        return Err(S3Error::invalid_range());
    }
    let (a, b) = spec.split_once('-').ok_or_else(S3Error::invalid_range)?;
    let range = match (a.trim(), b.trim()) {
        ("", n) => {
            let n: usize = n.parse().map_err(|_| S3Error::invalid_range())?;
            if n == 0 {
                return Err(S3Error::invalid_range());
            }
            (len.saturating_sub(n), len - 1)
        }
        (a, "") => {
            let a: usize = a.parse().map_err(|_| S3Error::invalid_range())?;
            (a, len - 1)
        }
        (a, b) => {
            let a: usize = a.parse().map_err(|_| S3Error::invalid_range())?;
            let b: usize = b.parse().map_err(|_| S3Error::invalid_range())?;
            (a, b.min(len - 1))
        }
    };
    if range.0 > range.1 || range.0 >= len {
        return Err(S3Error::invalid_range());
    }
    Ok(Some(range))
}

pub async fn get_object(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    Path((bucket, key)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, S3Error> {
    let cred = verify(&state, &headers, &method, &uri, &body)?;
    cred.require(Action::Read, &bucket)?;
    let storage = state.storage.read().await;

    if query.contains_key("retention") {
        storage.get_file_info(&bucket, &key).await.map_err(S3Error::from)?;
        let lock = storage.object_lock(&bucket, &key).await.map_err(S3Error::from)?;
        let lock = lock.ok_or_else(|| {
            S3Error::new(StatusCode::NOT_FOUND, "NoSuchObjectLockConfiguration", "The specified object does not have a ObjectLock configuration", format!("/{}/{}", bucket, key))
        })?;
        return Ok(xml_response(
            StatusCode::OK,
            &xml::Retention {
                xmlns: xml::XMLNS.into(),
                mode: lock.mode,
                retain_until_date: lock.retain_until.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            },
        ));
    }
    for unsupported in ["uploadId", "legal-hold", "tagging", "acl", "versionId"] {
        if query.contains_key(unsupported) {
            return Err(S3Error::not_implemented(format!("GET ?{} is not supported", unsupported)));
        }
    }

    // The whole object is read into memory (and decompressed): wait for that much of the S3
    // memory budget first, so parallel reads of big objects can't exhaust it.
    let info = storage.get_file_info(&bucket, &key).await.map_err(S3Error::from)?;
    let _memory = super::reserve_read(info.file_size.max(0) as u64 + info.original_size.max(0) as u64).await?;
    let (content, content_type) = storage.get_file(&bucket, &key).await.map_err(S3Error::from)?;
    let lock = storage.object_lock(&bucket, &key).await.map_err(S3Error::from)?;

    let mut response_headers = HeaderMap::new();
    if let Some(ct) = content_type {
        if let Ok(v) = ct.parse() {
            response_headers.insert(header::CONTENT_TYPE, v);
        }
    }
    if let Ok(v) = etag(&info.hash_md5).parse() {
        response_headers.insert(header::ETAG, v);
    }
    if let Ok(v) = info.upload_time.format("%a, %d %b %Y %H:%M:%S GMT").to_string().parse() {
        response_headers.insert(header::LAST_MODIFIED, v);
    }
    response_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    add_lock_headers(&mut response_headers, &lock);

    if let Some(range) = header_str(&headers, header::RANGE.as_str()) {
        if let Some((a, b)) = parse_range(range, content.len())? {
            if let Ok(v) = format!("bytes {}-{}/{}", a, b, content.len()).parse() {
                response_headers.insert(header::CONTENT_RANGE, v);
            }
            return Ok((StatusCode::PARTIAL_CONTENT, response_headers, content[a..=b].to_vec()).into_response());
        }
    }
    Ok((StatusCode::OK, response_headers, content).into_response())
}

pub async fn head_object(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    Path((bucket, key)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, S3Error> {
    let cred = verify(&state, &headers, &method, &uri, &body)?;
    cred.require(Action::Read, &bucket)?;

    let storage = state.storage.read().await;
    let info = storage.get_file_info(&bucket, &key).await.map_err(S3Error::from)?;
    let lock = storage.object_lock(&bucket, &key).await.map_err(S3Error::from)?;

    let mut response_headers = HeaderMap::new();
    if let Ok(v) = info.content_type.parse() {
        response_headers.insert(header::CONTENT_TYPE, v);
    }
    if let Ok(v) = etag(&info.hash_md5).parse() {
        response_headers.insert(header::ETAG, v);
    }
    // The object's own size (before this service's compression), what a GET returns.
    if let Ok(v) = HeaderValue::from_str(&info.original_size.to_string()) {
        response_headers.insert(header::CONTENT_LENGTH, v);
    }
    if let Ok(v) = info.upload_time.format("%a, %d %b %Y %H:%M:%S GMT").to_string().parse() {
        response_headers.insert(header::LAST_MODIFIED, v);
    }
    response_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    add_lock_headers(&mut response_headers, &lock);

    Ok((StatusCode::OK, response_headers).into_response())
}

/// DELETE on a key: AbortMultipartUpload (`?uploadId`) or DeleteObject.
pub async fn delete_object(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    Path((bucket, key)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, S3Error> {
    let cred = verify(&state, &headers, &method, &uri, &body)?;
    let storage = state.storage.read().await;

    if let Some(upload_id) = query.get("uploadId") {
        // Aborting an upload removes nothing stored: the writer may do it.
        cred.require(Action::Write, &bucket)?;
        let upload = storage
            .multipart_get(upload_id)
            .await
            .map_err(S3Error::from)?
            .filter(|u| u.bucket == bucket && u.key == key)
            .ok_or_else(|| S3Error::no_such_upload(upload_id))?;
        storage.multipart_abort(&upload.upload_id).await.map_err(S3Error::from)?;
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    if query.contains_key("versionId") {
        return Err(S3Error::not_implemented("versioned deletes are not supported"));
    }

    cred.require(Action::Delete, &bucket)?;
    // S3's DeleteObject is idempotent: deleting an already-absent key is still a success.
    match storage.delete_file(&bucket, &key).await {
        Ok(()) | Err(StorageError::NotFound { .. }) => Ok(StatusCode::NO_CONTENT.into_response()),
        Err(e) => Err(S3Error::from(e)),
    }
}

/// POST on a key: CreateMultipartUpload (`?uploads`) or CompleteMultipartUpload (`?uploadId`).
pub async fn object_post(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    Path((bucket, key)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, S3Error> {
    let cred = verify(&state, &headers, &method, &uri, &body)?;
    cred.require(Action::Write, &bucket)?;
    let storage = state.storage.read().await;

    if query.contains_key("uploads") {
        let lock = requested_lock(&headers)?;
        let content_type = header_str(&headers, header::CONTENT_TYPE.as_str()).map(|s| s.to_string());
        let upload_id = storage
            .multipart_create(&bucket, &key, content_type, lock, &cred.access_key)
            .await
            .map_err(|e| match e {
                StorageError::InvalidBucket(_) => S3Error::no_such_bucket(&bucket),
                other => S3Error::from(other),
            })?;
        return Ok(xml_response(
            StatusCode::OK,
            &xml::InitiateMultipartUploadResult { xmlns: xml::XMLNS.into(), bucket, key, upload_id },
        ));
    }

    if let Some(upload_id) = query.get("uploadId") {
        check_integrity(&headers, &body)?;
        let upload = storage
            .multipart_get(upload_id)
            .await
            .map_err(S3Error::from)?
            .filter(|u| u.bucket == bucket && u.key == key)
            .ok_or_else(|| S3Error::no_such_upload(upload_id))?;
        let request: xml::CompleteMultipartUpload = quick_xml::de::from_str(
            std::str::from_utf8(&body).map_err(|_| S3Error::invalid_request("body is not valid UTF-8"))?,
        )
        .map_err(|e| S3Error::new(StatusCode::BAD_REQUEST, "MalformedXML", format!("Invalid CompleteMultipartUpload XML: {}", e), ""))?;
        let parts: Vec<(i32, String)> = request.part.into_iter().map(|p| (p.part_number, p.etag)).collect();
        // The whole object is assembled in memory: size it from disk first, then wait for that
        // much of the S3 memory budget (s3::reserve_memory).
        let size = storage.multipart_size(&upload.upload_id, &parts).await.map_err(|e| match e {
            StorageError::BadRequest(msg) => S3Error::new(StatusCode::BAD_REQUEST, "InvalidPart", msg, ""),
            other => S3Error::from(other),
        })?;
        let _memory = super::reserve_memory(size).await?;
        let (_, multipart_etag) = storage
            .multipart_complete(&upload, &parts, StoreOptions::default())
            .await
            .map_err(|e| match e {
                StorageError::BadRequest(msg) => S3Error::new(StatusCode::BAD_REQUEST, "InvalidPart", msg, ""),
                other => S3Error::from(other),
            })?;
        return Ok(xml_response(
            StatusCode::OK,
            &xml::CompleteMultipartUploadResult {
                xmlns: xml::XMLNS.into(),
                location: format!("/{}/{}", bucket, key),
                bucket,
                key,
                etag: etag(&multipart_etag),
            },
        ));
    }

    Err(S3Error::invalid_request("Unsupported POST operation on an object"))
}

/// POST on a bucket: DeleteObjects (`?delete`).
pub async fn bucket_post(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    Path(bucket): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, S3Error> {
    let cred = verify(&state, &headers, &method, &uri, &body)?;

    if !query.contains_key("delete") {
        return Err(S3Error::invalid_request("Unsupported POST operation on bucket"));
    }
    cred.require(Action::Delete, &bucket)?;
    check_integrity(&headers, &body)?;

    let request: xml::DeleteRequest = quick_xml::de::from_str(
        std::str::from_utf8(&body).map_err(|_| S3Error::invalid_request("Delete request body is not valid UTF-8"))?,
    )
    .map_err(|e| S3Error::new(StatusCode::BAD_REQUEST, "MalformedXML", format!("Invalid Delete XML body: {}", e), ""))?;
    if request.object.len() > 1000 {
        return Err(S3Error::new(StatusCode::BAD_REQUEST, "MalformedXML", "A Delete request takes at most 1000 keys", ""));
    }

    let storage = state.storage.read().await;
    let mut deleted = Vec::new();
    let mut errors = Vec::new();

    for object in request.object {
        match storage.delete_file(&bucket, &object.key).await {
            Ok(()) | Err(StorageError::NotFound { .. }) => {
                if !request.quiet {
                    deleted.push(xml::DeletedEntry { key: object.key });
                }
            }
            Err(StorageError::Forbidden(message)) => {
                errors.push(xml::DeleteErrorEntry { key: object.key, code: "AccessDenied".to_string(), message });
            }
            Err(e) => {
                errors.push(xml::DeleteErrorEntry {
                    key: object.key,
                    code: "InternalError".to_string(),
                    message: e.to_string(),
                });
            }
        }
    }

    let result = xml::DeleteResult { xmlns: xml::XMLNS.to_string(), deleted, error: errors };
    Ok(xml_response(StatusCode::OK, &result))
}

/// Percent-decoding for `x-amz-copy-source` (clients URL-encode the source key).
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&value[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake store: `keys` in byte order, served `batch` at a time after a cursor.
    async fn list(keys: &[&str], prefix: &str, delimiter: Option<&str>, start: Option<String>, max: usize, batch: usize) -> ListingPage<String> {
        let mut sorted: Vec<String> = keys.iter().map(|k| k.to_string()).filter(|k| k.starts_with(prefix)).collect();
        sorted.sort();
        paginate(prefix, delimiter, start, max, |cursor| {
            let sorted = sorted.clone();
            async move {
                Ok(sorted
                    .into_iter()
                    .filter(|k| cursor.as_ref().map(|c| k.as_str() > c.as_str()).unwrap_or(true))
                    .take(batch)
                    .collect())
            }
        })
        .await
        .unwrap()
    }

    const KEYS: &[&str] = &[
        "archive/truco/18-1/0000000100000000/000000010000000000000001-aa.zst",
        "archive/truco/18-1/0000000100000000/000000010000000000000002-bb.zst",
        "archive/truco/18-1/0000000100000001/000000010000000100000001-cc.zst",
        "archive/truco/archive.info",
        "archive/truco/archive.info.copy",
        "backup/truco/20261222-001500F/backup.manifest",
        "backup/truco/20261222-001500F_20261223-020000D/backup.manifest",
        "backup/truco/backup.info",
    ];

    #[tokio::test]
    async fn delimiter_groups_folders_like_s3() {
        let page = list(KEYS, "archive/truco/", Some("/"), None, 1000, 1000).await;
        assert_eq!(page.common_prefixes, vec!["archive/truco/18-1/"]);
        assert_eq!(page.keys, vec!["archive/truco/archive.info", "archive/truco/archive.info.copy"]);
        assert!(!page.truncated);
        let page = list(KEYS, "backup/truco/", Some("/"), None, 1000, 1000).await;
        // `_` in a label is a literal character, never a wildcard.
        assert_eq!(page.common_prefixes, vec!["backup/truco/20261222-001500F/", "backup/truco/20261222-001500F_20261223-020000D/"]);
        assert_eq!(page.keys, vec!["backup/truco/backup.info"]);
    }

    #[tokio::test]
    async fn pages_through_everything_exactly_once_at_any_page_and_batch_size() {
        for delimiter in [None, Some("/")] {
            let full = list(KEYS, "", delimiter, None, 1000, 1000).await;
            let mut want: Vec<String> = full.keys.iter().chain(full.common_prefixes.iter()).cloned().collect();
            want.sort();
            for max in 1..=4 {
                for batch in 1..=3 {
                    let mut got = Vec::new();
                    let mut start = None;
                    loop {
                        let page = list(KEYS, "", delimiter, start.clone(), max, batch).await;
                        assert!(page.keys.len() + page.common_prefixes.len() <= max);
                        got.extend(page.keys.clone());
                        got.extend(page.common_prefixes.clone());
                        if !page.truncated {
                            break;
                        }
                        start = page.next_cursor.clone();
                    }
                    got.sort();
                    assert_eq!(got, want, "delimiter {:?} max {} batch {}", delimiter, max, batch);
                }
            }
        }
    }

    #[tokio::test]
    async fn exact_fit_is_not_truncated() {
        let page = list(&["a", "b"], "", None, None, 2, 1000).await;
        assert_eq!(page.keys, vec!["a", "b"]);
        assert!(!page.truncated);
        let page = list(&["a", "b", "c"], "", None, None, 2, 1000).await;
        assert!(page.truncated);
        assert_eq!(page.next_cursor.as_deref(), Some("b"));
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-3", 10).unwrap(), Some((0, 3)));
        assert_eq!(parse_range("bytes=5-", 10).unwrap(), Some((5, 9)));
        assert_eq!(parse_range("bytes=-4", 10).unwrap(), Some((6, 9)));
        assert_eq!(parse_range("bytes=8-100", 10).unwrap(), Some((8, 9)));
        assert!(parse_range("bytes=10-12", 10).is_err());
        assert!(parse_range("bytes=0-1,4-5", 10).is_err());
        assert_eq!(parse_range("items=0-1", 10).unwrap(), None);
    }

    #[test]
    fn integrity_headers() {
        let body = b"{\"n\":1}";
        let mut h = HeaderMap::new();
        h.insert("content-md5", b64().encode(md5::compute(body).0).parse().unwrap());
        assert!(check_integrity(&h, body).is_ok());
        assert!(check_integrity(&h, b"other").is_err());
        let mut h = HeaderMap::new();
        h.insert("x-amz-checksum-sha256", b64().encode(Sha256::digest(body)).parse().unwrap());
        assert!(check_integrity(&h, body).is_ok());
        assert!(check_integrity(&h, b"other").is_err());
        let mut h = HeaderMap::new();
        h.insert("x-amz-checksum-crc32", "AAAAAA==".parse().unwrap());
        assert!(check_integrity(&h, body).is_err(), "unverifiable checksum on an unsigned payload");
        h.insert("x-amz-content-sha256", "UNSIGNED-PAYLOAD".parse().unwrap());
        assert!(check_integrity(&h, body).is_err());
        h.insert("x-amz-content-sha256", hex::encode(Sha256::digest(body)).parse().unwrap());
        assert!(check_integrity(&h, body).is_ok(), "signed payload hash covers it");
    }

    #[test]
    fn lock_headers_parse_and_pair() {
        let mut h = HeaderMap::new();
        assert_eq!(requested_lock(&h).unwrap(), None);
        h.insert("x-amz-object-lock-mode", "COMPLIANCE".parse().unwrap());
        assert!(requested_lock(&h).is_err(), "mode without a date");
        h.insert("x-amz-object-lock-retain-until-date", "2031-12-07T13:00:00Z".parse().unwrap());
        let lock = requested_lock(&h).unwrap().unwrap();
        assert_eq!(lock.mode, "COMPLIANCE");
        assert!(require_integrity_for_lock(&h).is_err());
        h.insert("x-amz-object-lock-legal-hold", "ON".parse().unwrap());
        assert!(requested_lock(&h).is_err());
    }

    #[test]
    fn url_encoding_and_copy_source() {
        assert_eq!(url_encode("a b/c+d%"), "a%20b/c%2Bd%25");
        assert_eq!(percent_decode("/bucket/a%20b%2Bc"), "/bucket/a b+c");
        assert_eq!(percent_decode("/b/100%"), "/b/100%");
    }
}
