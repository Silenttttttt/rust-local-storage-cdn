use axum::http::{HeaderMap, Method, StatusCode, Uri};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use crate::{
    config::S3Config,
    s3::{error::S3Error, policy::Credential},
};

type HmacSha256 = Hmac<Sha256>;

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts a key of any length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

struct ParsedAuth {
    access_key: String,
    date: String,
    region: String,
    signed_headers: Vec<String>,
    signature: String,
}

fn parse_authorization(header: &str) -> Option<ParsedAuth> {
    let header = header.strip_prefix("AWS4-HMAC-SHA256 ")?;

    let mut credential = None;
    let mut signed_headers = None;
    let mut signature = None;
    for part in header.split(',') {
        let part = part.trim();
        if let Some(v) = part.strip_prefix("Credential=") {
            credential = Some(v);
        } else if let Some(v) = part.strip_prefix("SignedHeaders=") {
            signed_headers = Some(v);
        } else if let Some(v) = part.strip_prefix("Signature=") {
            signature = Some(v);
        }
    }

    let mut cred_parts = credential?.splitn(5, '/');
    let access_key = cred_parts.next()?.to_string();
    let date = cred_parts.next()?.to_string();
    let region = cred_parts.next()?.to_string();
    cred_parts.next()?; // service, always "s3" for our purposes
    cred_parts.next()?; // "aws4_request"

    let mut signed_headers: Vec<String> = signed_headers?.split(';').map(|s| s.to_lowercase()).collect();
    signed_headers.sort();

    Some(ParsedAuth {
        access_key,
        date,
        region,
        signed_headers,
        signature: signature?.to_string(),
    })
}

/// AWS SigV4 URI encoding: unreserved characters pass through unencoded, everything else is
/// percent-encoded with uppercase hex. `preserve_slash` keeps '/' literal, used for path
/// segments but not query-string components.
fn uri_encode(input: &str, preserve_slash: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let c = byte as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
            out.push(c);
        } else if preserve_slash && c == '/' {
            out.push(c);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

fn decode_or_original(s: &str) -> String {
    urlencoding::decode(s).map(|c| c.into_owned()).unwrap_or_else(|_| s.to_string())
}

fn canonical_uri(path: &str) -> String {
    if path.is_empty() {
        return "/".to_string();
    }
    path.split('/')
        .map(|segment| uri_encode(&decode_or_original(segment), false))
        .collect::<Vec<_>>()
        .join("/")
}

fn canonical_query_string(query: &str) -> String {
    if query.is_empty() {
        return String::new();
    }
    let mut pairs: Vec<(String, String)> = query
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|pair| {
            let mut it = pair.splitn(2, '=');
            let k = decode_or_original(it.next().unwrap_or(""));
            let v = decode_or_original(it.next().unwrap_or(""));
            (k, v)
        })
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(k, v)| format!("{}={}", uri_encode(&k, false), uri_encode(&v, false)))
        .collect::<Vec<_>>()
        .join("&")
}

fn canonical_headers(headers: &HeaderMap, sorted_signed_header_names: &[String]) -> String {
    let mut lines = Vec::with_capacity(sorted_signed_header_names.len());
    for name in sorted_signed_header_names {
        let value = headers
            .get(name.as_str())
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let collapsed = value.trim().split_whitespace().collect::<Vec<_>>().join(" ");
        lines.push(format!("{}:{}", name, collapsed));
    }
    let mut result = lines.join("\n");
    result.push('\n');
    result
}

fn canonical_request(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    sorted_signed_headers: &[String],
    hashed_payload: &str,
) -> String {
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method.as_str(),
        canonical_uri(uri.path()),
        canonical_query_string(uri.query().unwrap_or("")),
        canonical_headers(headers, sorted_signed_headers),
        sorted_signed_headers.join(";"),
        hashed_payload,
    )
}

fn signing_key(secret_key: &str, date: &str, region: &str) -> Vec<u8> {
    let k_date = hmac_sha256(format!("AWS4{}", secret_key).as_bytes(), date.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    hmac_sha256(&k_service, b"aws4_request")
}

/// The credential an access key names: the admin key, or one of `S3_KEYS`.
fn find_credential(s3_config: &S3Config, access_key: &str) -> Option<Credential> {
    if constant_time_eq(access_key.as_bytes(), s3_config.access_key.as_bytes()) {
        return Some(Credential {
            access_key: s3_config.access_key.clone(),
            secret_key: s3_config.secret_key.clone(),
            scope: None,
        });
    }
    s3_config.scoped_keys.iter().find(|k| k.access_key == access_key).map(|k| Credential {
        access_key: k.access_key.clone(),
        secret_key: k.secret_key.clone(),
        scope: Some((k.buckets.clone(), k.actions.clone())),
    })
}

/// `/v2/bucket/key?q` → `/bucket/key?q`; `/v2` or `/v2/` → `/`. None when the path isn't under /v2.
fn without_v2_prefix(uri: &Uri) -> Option<Uri> {
    let path = uri.path();
    let rest = if path == "/v2" {
        "/"
    } else {
        path.strip_prefix("/v2").filter(|r| r.starts_with('/'))?
    };
    let rebuilt = match uri.query() {
        Some(q) => format!("{}?{}", rest, q),
        None => rest.to_string(),
    };
    rebuilt.parse().ok()
}

/// Verifies an incoming request's AWS SigV4 `Authorization` header against the admin key or a
/// scoped key (`S3_KEYS`), and returns the credential it was signed with. `uri` must be the
/// *original*, pre-route-stripping URI (e.g. axum's `OriginalUri`) since that's what the client
/// actually signed - or, with `accept_unprefixed_path`, that URI without its `/v2` prefix (a
/// gateway mapped `/` to `/v2/`).
pub fn verify_sigv4(
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    body: &[u8],
    s3_config: &S3Config,
) -> std::result::Result<Credential, S3Error> {
    let declared = declared_payload_hash(headers, uri)?;
    let hashed_payload = match declared {
        Some(d) => d.to_string(),
        None => sha256_hex(body),
    };
    let credential = check_signature(headers, method, uri, &hashed_payload, s3_config)?;
    // The signature covers the declared hash; the body must match it.
    if hashed_payload != "UNSIGNED-PAYLOAD" && declared.is_some() && sha256_hex(body) != hashed_payload {
        return Err(S3Error::signature_does_not_match());
    }
    Ok(credential)
}

/// Checks the signature from the headers alone, before the body is read, when the client declared
/// the payload hash (`x-amz-content-sha256`, which aws-cli, pgBackRest and every SDK send). Lets
/// the S3 router refuse an unsigned or wrongly signed upload without buffering its body (the body
/// is still compared with the declared hash by `verify_sigv4` in the handler). `Ok(None)`: no
/// declared hash, so the signature can only be checked with the body.
pub fn verify_headers_only(
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    s3_config: &S3Config,
) -> std::result::Result<Option<Credential>, S3Error> {
    match declared_payload_hash(headers, uri)? {
        Some(declared) => check_signature(headers, method, uri, declared, s3_config).map(Some),
        None => Ok(None),
    }
}

/// `x-amz-content-sha256` as sent (a hex hash or UNSIGNED-PAYLOAD); streaming payloads refused.
fn declared_payload_hash<'a>(headers: &'a HeaderMap, uri: &Uri) -> std::result::Result<Option<&'a str>, S3Error> {
    match headers.get("x-amz-content-sha256").and_then(|v| v.to_str().ok()) {
        Some(v) if v.starts_with("STREAMING-") => Err(S3Error::new(
            StatusCode::NOT_IMPLEMENTED,
            "NotImplemented",
            "Chunked/streaming signed payloads (STREAMING-AWS4-HMAC-SHA256-PAYLOAD) are not supported yet",
            uri.path().to_string(),
        )),
        other => Ok(other),
    }
}

fn check_signature(
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    hashed_payload: &str,
    s3_config: &S3Config,
) -> std::result::Result<Credential, S3Error> {
    let auth_header = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| S3Error::access_denied("Missing Authorization header"))?;

    let parsed = parse_authorization(auth_header)
        .ok_or_else(|| S3Error::invalid_request("Malformed Authorization header"))?;

    let credential = find_credential(s3_config, &parsed.access_key).ok_or_else(S3Error::signature_does_not_match)?;

    let amz_date = headers
        .get("x-amz-date")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| S3Error::invalid_request("Missing x-amz-date header"))?;

    let request_time = chrono::NaiveDateTime::parse_from_str(amz_date, "%Y%m%dT%H%M%SZ")
        .map_err(|_| S3Error::invalid_request("Invalid x-amz-date"))?;
    let request_time = chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(request_time, chrono::Utc);
    let skew_seconds = (chrono::Utc::now() - request_time).num_seconds().abs();
    if skew_seconds > 900 {
        return Err(S3Error::new(
            StatusCode::FORBIDDEN,
            "RequestTimeTooSkewed",
            "The difference between the request time and the current time is too large",
            uri.path().to_string(),
        ));
    }

    let signing_key = signing_key(&credential.secret_key, &parsed.date, &parsed.region);
    let credential_scope = format!("{}/{}/s3/aws4_request", parsed.date, parsed.region);
    let signature_for = |signed_uri: &Uri| {
        let canonical = canonical_request(method, signed_uri, headers, &parsed.signed_headers, hashed_payload);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{}\n{}\n{}",
            amz_date,
            credential_scope,
            sha256_hex(canonical.as_bytes()),
        );
        hex::encode(hmac_sha256(&signing_key, string_to_sign.as_bytes()))
    };

    if constant_time_eq(signature_for(uri).as_bytes(), parsed.signature.as_bytes()) {
        return Ok(credential);
    }
    if s3_config.accept_unprefixed_path {
        if let Some(unprefixed) = without_v2_prefix(uri) {
            if constant_time_eq(signature_for(&unprefixed).as_bytes(), parsed.signature.as_bytes()) {
                return Ok(credential);
            }
        }
    }
    Err(S3Error::signature_does_not_match())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    /// Mirrors what a real SigV4 client does, to build a correctly-signed synthetic request for
    /// testing `verify_sigv4` end-to-end without depending on a hand-copied external test vector.
    fn client_sign(
        method: &Method,
        uri: &Uri,
        headers: &mut HeaderMap,
        body: &[u8],
        access_key: &str,
        secret_key: &str,
        region: &str,
        date: &str,      // YYYYMMDD
        amz_date: &str,  // YYYYMMDDTHHMMSSZ
    ) {
        let hashed_payload = sha256_hex(body);
        headers.insert("x-amz-date", HeaderValue::from_str(amz_date).unwrap());
        headers.insert("x-amz-content-sha256", HeaderValue::from_str(&hashed_payload).unwrap());

        let mut signed_header_names: Vec<String> = headers.keys().map(|k| k.as_str().to_lowercase()).collect();
        signed_header_names.sort();

        let canonical = canonical_request(method, uri, headers, &signed_header_names, &hashed_payload);
        let credential_scope = format!("{}/{}/s3/aws4_request", date, region);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{}\n{}\n{}",
            amz_date,
            credential_scope,
            sha256_hex(canonical.as_bytes()),
        );
        let key = signing_key(secret_key, date, region);
        let signature = hex::encode(hmac_sha256(&key, string_to_sign.as_bytes()));

        let auth = format!(
            "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}",
            access_key, credential_scope, signed_header_names.join(";"), signature
        );
        headers.insert(axum::http::header::AUTHORIZATION, HeaderValue::from_str(&auth).unwrap());
    }

    fn test_config() -> S3Config {
        S3Config {
            access_key: "AKIATESTACCESSKEY".to_string(),
            secret_key: "test-secret-key-value".to_string(),
            region: "us-east-1".to_string(),
            scoped_keys: Vec::new(),
            accept_unprefixed_path: false,
        }
    }

    #[test]
    fn accepts_correctly_signed_request() {
        let cfg = test_config();
        let uri: Uri = "/v2/mybucket/path/to/object.txt".parse().unwrap();
        let method = Method::PUT;
        let body = b"hello world".to_vec();

        // The skew check compares x-amz-date against real "now", so sign with the current time
        // to keep the test stable regardless of when it runs.
        let now = chrono::Utc::now();
        let date = now.format("%Y%m%d").to_string();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("localhost:9000"));
        client_sign(&method, &uri, &mut headers, &body, &cfg.access_key, &cfg.secret_key, &cfg.region, &date, &amz_date);

        let result = verify_sigv4(&headers, &method, &uri, &body, &cfg);
        assert!(result.is_ok(), "expected valid signature to verify, got {:?}", result.err());
    }

    #[test]
    fn header_only_check_refuses_before_the_body_and_accepts_a_good_signature() {
        let cfg = test_config();
        let uri: Uri = "/v2/mybucket/big.bin".parse().unwrap();
        let method = Method::PUT;
        let body = b"payload".to_vec();
        let now = chrono::Utc::now();
        let date = now.format("%Y%m%d").to_string();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("localhost:9000"));
        client_sign(&method, &uri, &mut headers, &body, &cfg.access_key, &cfg.secret_key, &cfg.region, &date, &amz_date);
        assert!(matches!(verify_headers_only(&headers, &method, &uri, &cfg), Ok(Some(_))));

        let mut forged = headers.clone();
        forged.insert("x-amz-content-sha256", HeaderValue::from_static("UNSIGNED-PAYLOAD"));
        assert!(verify_headers_only(&forged, &method, &uri, &cfg).is_err(), "changed signed header");
        let mut unsigned = headers.clone();
        unsigned.remove(axum::http::header::AUTHORIZATION);
        assert!(verify_headers_only(&unsigned, &method, &uri, &cfg).is_err(), "no Authorization");
        let mut undeclared = headers.clone();
        undeclared.remove("x-amz-content-sha256");
        assert!(matches!(verify_headers_only(&undeclared, &method, &uri, &cfg), Ok(None)));
    }

    #[test]
    fn rejects_tampered_body() {
        let cfg = test_config();
        let uri: Uri = "/v2/mybucket/object.txt".parse().unwrap();
        let method = Method::PUT;
        let body = b"original body".to_vec();

        let now = chrono::Utc::now();
        let date = now.format("%Y%m%d").to_string();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("localhost:9000"));
        client_sign(&method, &uri, &mut headers, &body, &cfg.access_key, &cfg.secret_key, &cfg.region, &date, &amz_date);

        let tampered_body = b"tampered body!!".to_vec();
        let result = verify_sigv4(&headers, &method, &uri, &tampered_body, &cfg);
        assert!(result.is_err(), "tampered body must not verify");
    }

    #[test]
    fn rejects_wrong_secret_key() {
        let cfg = test_config();
        let uri: Uri = "/v2/mybucket/object.txt".parse().unwrap();
        let method = Method::GET;
        let body: Vec<u8> = vec![];

        let now = chrono::Utc::now();
        let date = now.format("%Y%m%d").to_string();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("localhost:9000"));
        client_sign(&method, &uri, &mut headers, &body, &cfg.access_key, "wrong-secret", &cfg.region, &date, &amz_date);

        let result = verify_sigv4(&headers, &method, &uri, &body, &cfg);
        assert!(result.is_err(), "signature made with wrong secret key must not verify");
    }

    #[test]
    fn rejects_stale_timestamp() {
        let cfg = test_config();
        let uri: Uri = "/v2/mybucket/object.txt".parse().unwrap();
        let method = Method::GET;
        let body: Vec<u8> = vec![];

        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("localhost:9000"));
        // Clearly outside the 15 minute skew window.
        client_sign(&method, &uri, &mut headers, &body, &cfg.access_key, &cfg.secret_key, &cfg.region, "20200101", "20200101T000000Z");

        let result = verify_sigv4(&headers, &method, &uri, &body, &cfg);
        assert!(result.is_err(), "stale timestamp must be rejected");
    }

    fn signed(method: Method, signed_uri: &str, access_key: &str, secret_key: &str) -> HeaderMap {
        let uri: Uri = signed_uri.parse().unwrap();
        let now = chrono::Utc::now();
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("storage.example.ts.net:8443"));
        client_sign(
            &method, &uri, &mut headers, b"", access_key, secret_key, "us-east-1",
            &now.format("%Y%m%d").to_string(), &now.format("%Y%m%dT%H%M%SZ").to_string(),
        );
        headers
    }

    fn with_scoped_key(accept_unprefixed_path: bool) -> S3Config {
        let mut cfg = test_config();
        cfg.accept_unprefixed_path = accept_unprefixed_path;
        cfg.scoped_keys = vec![crate::s3::policy::ScopedKey {
            access_key: "truco-backup".into(),
            secret_key: "scoped-secret-0123456789".into(),
            buckets: vec!["truco-backups".into()],
            actions: vec![crate::s3::policy::Action::Read],
        }];
        cfg
    }

    #[test]
    fn scoped_key_verifies_and_carries_its_scope() {
        let cfg = with_scoped_key(false);
        let headers = signed(Method::GET, "/v2/truco-backups/a", "truco-backup", "scoped-secret-0123456789");
        let cred = verify_sigv4(&headers, &Method::GET, &"/v2/truco-backups/a".parse().unwrap(), b"", &cfg).unwrap();
        assert!(!cred.is_admin());
        assert!(cred.require(crate::s3::policy::Action::Read, "truco-backups").is_ok());
        assert!(cred.require(crate::s3::policy::Action::Read, "other").is_err());
        let admin = signed(Method::GET, "/v2/x", &cfg.access_key, &cfg.secret_key);
        assert!(verify_sigv4(&admin, &Method::GET, &"/v2/x".parse().unwrap(), b"", &cfg).unwrap().is_admin());
    }

    #[test]
    fn unknown_key_and_scoped_key_with_admin_secret_are_refused() {
        let cfg = with_scoped_key(false);
        let unknown = signed(Method::GET, "/v2/x", "nobody", "whatever-secret-value");
        assert!(verify_sigv4(&unknown, &Method::GET, &"/v2/x".parse().unwrap(), b"", &cfg).is_err());
        let swapped = signed(Method::GET, "/v2/x", "truco-backup", &cfg.secret_key);
        assert!(verify_sigv4(&swapped, &Method::GET, &"/v2/x".parse().unwrap(), b"", &cfg).is_err());
    }

    #[test]
    fn unprefixed_signature_only_when_enabled() {
        // The client signed `/truco-backups/a?list-type=2`; a gateway forwarded it as `/v2/...`.
        let received: Uri = "/v2/truco-backups/a?list-type=2".parse().unwrap();
        let headers = signed(Method::GET, "/truco-backups/a?list-type=2", "truco-backup", "scoped-secret-0123456789");
        assert!(verify_sigv4(&headers, &Method::GET, &received, b"", &with_scoped_key(false)).is_err());
        assert!(verify_sigv4(&headers, &Method::GET, &received, b"", &with_scoped_key(true)).is_ok());
        // Root listing: `/` signed, `/v2/` received.
        let root = signed(Method::GET, "/", "truco-backup", "scoped-secret-0123456789");
        assert!(verify_sigv4(&root, &Method::GET, &"/v2/".parse().unwrap(), b"", &with_scoped_key(true)).is_ok());
        // A different path is still refused even with the option on.
        let other = signed(Method::GET, "/truco-backups/b", "truco-backup", "scoped-secret-0123456789");
        assert!(verify_sigv4(&other, &Method::GET, &received, b"", &with_scoped_key(true)).is_err());
    }

    #[test]
    fn without_v2_prefix_maps_only_v2_paths() {
        assert_eq!(without_v2_prefix(&"/v2/b/k?x=1".parse().unwrap()).unwrap().to_string(), "/b/k?x=1");
        assert_eq!(without_v2_prefix(&"/v2".parse().unwrap()).unwrap().to_string(), "/");
        assert_eq!(without_v2_prefix(&"/v2/".parse().unwrap()).unwrap().to_string(), "/");
        assert!(without_v2_prefix(&"/v2x/b".parse().unwrap()).is_none());
        assert!(without_v2_prefix(&"/b/k".parse().unwrap()).is_none());
    }
}
