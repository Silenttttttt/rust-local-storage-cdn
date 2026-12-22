use serde::{Serialize, Deserialize};

pub const XMLNS: &str = "http://s3.amazonaws.com/doc/2006-03-01/";

pub fn to_xml<T: Serialize>(value: &T) -> String {
    let body = quick_xml::se::to_string(value).unwrap_or_default();
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n{}", body)
}

#[derive(Serialize)]
#[serde(rename = "ListAllMyBucketsResult")]
pub struct ListAllMyBucketsResult {
    #[serde(rename = "@xmlns")]
    pub xmlns: String,
    #[serde(rename = "Owner")]
    pub owner: Owner,
    #[serde(rename = "Buckets")]
    pub buckets: Buckets,
}

#[derive(Serialize)]
pub struct Owner {
    #[serde(rename = "ID")]
    pub id: String,
    #[serde(rename = "DisplayName")]
    pub display_name: String,
}

#[derive(Serialize)]
pub struct Buckets {
    #[serde(rename = "Bucket", default)]
    pub bucket: Vec<BucketEntry>,
}

#[derive(Serialize)]
pub struct BucketEntry {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "CreationDate")]
    pub creation_date: String,
}

/// ListObjects (v1) and ListObjectsV2 share this shape; the version-specific fields are optional.
#[derive(Serialize)]
#[serde(rename = "ListBucketResult")]
pub struct ListBucketResult {
    #[serde(rename = "@xmlns")]
    pub xmlns: String,
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "Prefix")]
    pub prefix: String,
    #[serde(rename = "Delimiter", skip_serializing_if = "Option::is_none")]
    pub delimiter: Option<String>,
    #[serde(rename = "EncodingType", skip_serializing_if = "Option::is_none")]
    pub encoding_type: Option<String>,
    /// v1 only.
    #[serde(rename = "Marker", skip_serializing_if = "Option::is_none")]
    pub marker: Option<String>,
    /// v1 only, when truncated.
    #[serde(rename = "NextMarker", skip_serializing_if = "Option::is_none")]
    pub next_marker: Option<String>,
    /// v2 only.
    #[serde(rename = "KeyCount", skip_serializing_if = "Option::is_none")]
    pub key_count: Option<usize>,
    #[serde(rename = "MaxKeys")]
    pub max_keys: i64,
    #[serde(rename = "IsTruncated")]
    pub is_truncated: bool,
    #[serde(rename = "ContinuationToken", skip_serializing_if = "Option::is_none")]
    pub continuation_token: Option<String>,
    #[serde(rename = "NextContinuationToken", skip_serializing_if = "Option::is_none")]
    pub next_continuation_token: Option<String>,
    #[serde(rename = "StartAfter", skip_serializing_if = "Option::is_none")]
    pub start_after: Option<String>,
    #[serde(rename = "Contents", default)]
    pub contents: Vec<Content>,
    #[serde(rename = "CommonPrefixes", default)]
    pub common_prefixes: Vec<CommonPrefix>,
}

#[derive(Serialize)]
pub struct CommonPrefix {
    #[serde(rename = "Prefix")]
    pub prefix: String,
}

#[derive(Serialize)]
#[serde(rename = "InitiateMultipartUploadResult")]
pub struct InitiateMultipartUploadResult {
    #[serde(rename = "@xmlns")]
    pub xmlns: String,
    #[serde(rename = "Bucket")]
    pub bucket: String,
    #[serde(rename = "Key")]
    pub key: String,
    #[serde(rename = "UploadId")]
    pub upload_id: String,
}

#[derive(Deserialize, Debug)]
#[serde(rename = "CompleteMultipartUpload")]
pub struct CompleteMultipartUpload {
    #[serde(rename = "Part", default)]
    pub part: Vec<CompletedPart>,
}

#[derive(Deserialize, Debug)]
pub struct CompletedPart {
    #[serde(rename = "PartNumber")]
    pub part_number: i32,
    #[serde(rename = "ETag")]
    pub etag: String,
}

#[derive(Serialize)]
#[serde(rename = "CompleteMultipartUploadResult")]
pub struct CompleteMultipartUploadResult {
    #[serde(rename = "@xmlns")]
    pub xmlns: String,
    #[serde(rename = "Location")]
    pub location: String,
    #[serde(rename = "Bucket")]
    pub bucket: String,
    #[serde(rename = "Key")]
    pub key: String,
    #[serde(rename = "ETag")]
    pub etag: String,
}

#[derive(Serialize)]
#[serde(rename = "Retention")]
pub struct Retention {
    #[serde(rename = "@xmlns")]
    pub xmlns: String,
    #[serde(rename = "Mode")]
    pub mode: String,
    #[serde(rename = "RetainUntilDate")]
    pub retain_until_date: String,
}

#[derive(Serialize)]
#[serde(rename = "ObjectLockConfiguration")]
pub struct ObjectLockConfiguration {
    #[serde(rename = "@xmlns")]
    pub xmlns: String,
    #[serde(rename = "ObjectLockEnabled")]
    pub object_lock_enabled: String,
}

#[derive(Serialize)]
#[serde(rename = "LocationConstraint")]
pub struct LocationConstraint {
    #[serde(rename = "@xmlns")]
    pub xmlns: String,
    #[serde(rename = "$text")]
    pub region: String,
}

#[derive(Serialize)]
pub struct Content {
    #[serde(rename = "Key")]
    pub key: String,
    #[serde(rename = "LastModified")]
    pub last_modified: String,
    #[serde(rename = "ETag")]
    pub etag: String,
    #[serde(rename = "Size")]
    pub size: i64,
    #[serde(rename = "StorageClass")]
    pub storage_class: String,
}

#[derive(Deserialize, Debug)]
#[serde(rename = "Delete")]
pub struct DeleteRequest {
    #[serde(rename = "Object", default)]
    pub object: Vec<ObjectIdentifier>,
    /// Quiet mode: report only the keys that failed.
    #[serde(rename = "Quiet", default)]
    pub quiet: bool,
}

#[derive(Deserialize, Debug)]
pub struct ObjectIdentifier {
    #[serde(rename = "Key")]
    pub key: String,
}

#[derive(Serialize)]
#[serde(rename = "DeleteResult")]
pub struct DeleteResult {
    #[serde(rename = "@xmlns")]
    pub xmlns: String,
    #[serde(rename = "Deleted", default)]
    pub deleted: Vec<DeletedEntry>,
    #[serde(rename = "Error", default)]
    pub error: Vec<DeleteErrorEntry>,
}

#[derive(Serialize)]
pub struct DeletedEntry {
    #[serde(rename = "Key")]
    pub key: String,
}

#[derive(Serialize)]
pub struct DeleteErrorEntry {
    #[serde(rename = "Key")]
    pub key: String,
    #[serde(rename = "Code")]
    pub code: String,
    #[serde(rename = "Message")]
    pub message: String,
}

#[derive(Serialize)]
#[serde(rename = "CopyObjectResult")]
pub struct CopyObjectResult {
    #[serde(rename = "@xmlns")]
    pub xmlns: String,
    #[serde(rename = "ETag")]
    pub etag: String,
    #[serde(rename = "LastModified")]
    pub last_modified: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_all_my_buckets_result_has_expected_shape() {
        let result = ListAllMyBucketsResult {
            xmlns: XMLNS.to_string(),
            owner: Owner { id: "local".to_string(), display_name: "local".to_string() },
            buckets: Buckets {
                bucket: vec![BucketEntry { name: "mybucket".to_string(), creation_date: "2024-01-01T00:00:00+00:00".to_string() }],
            },
        };
        let xml = to_xml(&result);
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"));
        assert!(xml.contains("<ListAllMyBucketsResult"));
        assert!(xml.contains(&format!("xmlns=\"{}\"", XMLNS)));
        assert!(xml.contains("<Name>mybucket</Name>"));
        assert!(xml.contains("<Owner>"));
        assert!(xml.contains("<Buckets>"));
    }

    #[test]
    fn delete_request_parses_from_xml() {
        let xml = r#"<Delete><Object><Key>a.txt</Key></Object><Object><Key>b/c.txt</Key></Object></Delete>"#;
        let parsed: DeleteRequest = quick_xml::de::from_str(xml).expect("should parse");
        assert_eq!(parsed.object.len(), 2);
        assert_eq!(parsed.object[0].key, "a.txt");
        assert_eq!(parsed.object[1].key, "b/c.txt");
    }

    #[test]
    fn list_bucket_result_serializes_contents() {
        let result = ListBucketResult {
            xmlns: XMLNS.to_string(),
            name: "mybucket".to_string(),
            prefix: "".to_string(),
            delimiter: Some("/".to_string()),
            encoding_type: None,
            marker: None,
            next_marker: None,
            key_count: Some(2),
            max_keys: 1000,
            is_truncated: true,
            continuation_token: None,
            next_continuation_token: Some("dG9r".to_string()),
            start_after: None,
            common_prefixes: vec![CommonPrefix { prefix: "dir/".to_string() }],
            contents: vec![Content {
                key: "file.txt".to_string(),
                last_modified: "2024-01-01T00:00:00+00:00".to_string(),
                etag: "\"abc123\"".to_string(),
                size: 42,
                storage_class: "STANDARD".to_string(),
            }],
        };
        let xml = to_xml(&result);
        assert!(xml.contains("<Key>file.txt</Key>"));
        assert!(xml.contains("<Size>42</Size>"));
        assert!(xml.contains("<IsTruncated>true</IsTruncated>"));
        assert!(xml.contains("<CommonPrefixes><Prefix>dir/</Prefix></CommonPrefixes>"));
        assert!(xml.contains("<NextContinuationToken>dG9r</NextContinuationToken>"));
        assert!(xml.contains("<Delimiter>/</Delimiter>"));
        assert!(!xml.contains("<Marker>"), "v1-only fields left out when absent");
    }

    #[test]
    fn complete_multipart_and_quiet_delete_parse() {
        let xml = r#"<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>"a"</ETag></Part><Part><PartNumber>2</PartNumber><ETag>"b"</ETag></Part></CompleteMultipartUpload>"#;
        let parsed: CompleteMultipartUpload = quick_xml::de::from_str(xml).expect("should parse");
        assert_eq!(parsed.part.len(), 2);
        assert_eq!(parsed.part[1].part_number, 2);
        let quiet: DeleteRequest =
            quick_xml::de::from_str("<Delete><Quiet>true</Quiet><Object><Key>a</Key></Object></Delete>").unwrap();
        assert!(quiet.quiet);
    }

    #[test]
    fn location_constraint_is_text() {
        let xml = to_xml(&LocationConstraint { xmlns: XMLNS.to_string(), region: "us-east-1".into() });
        assert!(xml.contains(">us-east-1</LocationConstraint>"), "{}", xml);
    }
}
