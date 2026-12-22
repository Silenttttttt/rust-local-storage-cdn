//! Who may do what through the S3 API.
//!
//! - The admin key (`S3_ACCESS_KEY` / `S3_SECRET_KEY`, the original single key) may do anything
//!   the API offers, exactly as before this module existed.
//! - Scoped keys (`S3_KEYS`, a JSON array) each name the buckets they reach and the actions they
//!   may take there. A scoped key can never create, delete or list buckets, and never reaches a
//!   bucket it doesn't name. Typical: a backup writer gets `read,write,delete,list` on its bucket;
//!   an audit writer gets `read,write,list` (no delete) on a write-once bucket.
//!
//! ```json
//! [{"access_key":"truco-backup","secret_key":"…","buckets":["truco-backups"],
//!   "actions":["read","write","delete","list"]}]
//! ```
//!
//! Object Lock retention (see `storage::StorageManager::check_not_locked`) is enforced below
//! this layer and binds every key, the admin's included.

use serde::Deserialize;

use crate::s3::error::S3Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    /// GetObject, HeadObject, GetObjectRetention.
    Read,
    /// PutObject, CopyObject (destination), multipart uploads.
    Write,
    /// DeleteObject, DeleteObjects, AbortMultipartUpload.
    Delete,
    /// ListObjects(V2).
    List,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScopedKey {
    pub access_key: String,
    pub secret_key: String,
    pub buckets: Vec<String>,
    pub actions: Vec<Action>,
}

#[derive(Debug, Clone)]
pub struct Credential {
    pub access_key: String,
    pub secret_key: String,
    /// `None`: the admin key (every bucket, every action, bucket management).
    pub scope: Option<(Vec<String>, Vec<Action>)>,
}

impl Credential {
    pub fn is_admin(&self) -> bool {
        self.scope.is_none()
    }

    /// Bucket-level operations (create / delete / list buckets): the admin key only.
    pub fn require_admin(&self) -> Result<(), S3Error> {
        if self.is_admin() {
            Ok(())
        } else {
            Err(S3Error::access_denied("This key may not manage buckets"))
        }
    }

    pub fn require(&self, action: Action, bucket: &str) -> Result<(), S3Error> {
        match &self.scope {
            None => Ok(()),
            Some((buckets, actions)) => {
                if !buckets.iter().any(|b| b == bucket) {
                    return Err(S3Error::access_denied("This key does not reach this bucket"));
                }
                if !actions.contains(&action) {
                    return Err(S3Error::access_denied("This key may not do that in this bucket"));
                }
                Ok(())
            }
        }
    }
}

/// Parses `S3_KEYS`. Refuses (at startup) anything ambiguous: an empty field, a duplicate access
/// key, a key reusing the admin access key, a key with no bucket or no action.
pub fn parse_scoped_keys(raw: &str, admin_access_key: &str) -> Result<Vec<ScopedKey>, String> {
    let keys: Vec<ScopedKey> =
        serde_json::from_str(raw).map_err(|e| format!("S3_KEYS is not valid JSON: {}", e))?;
    let mut seen = std::collections::HashSet::new();
    for k in &keys {
        if k.access_key.trim().is_empty() || k.secret_key.len() < 16 {
            return Err("S3_KEYS: every key needs an access_key and a secret_key of 16+ characters".into());
        }
        if k.access_key == admin_access_key {
            return Err(format!("S3_KEYS: {} reuses the admin access key", k.access_key));
        }
        if !seen.insert(k.access_key.clone()) {
            return Err(format!("S3_KEYS: {} appears twice", k.access_key));
        }
        if k.buckets.is_empty() || k.buckets.iter().any(|b| b.trim().is_empty()) || k.actions.is_empty() {
            return Err(format!("S3_KEYS: {} needs at least one bucket and one action", k.access_key));
        }
    }
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scoped(buckets: &[&str], actions: &[Action]) -> Credential {
        Credential {
            access_key: "k".into(),
            secret_key: "s".into(),
            scope: Some((buckets.iter().map(|b| b.to_string()).collect(), actions.to_vec())),
        }
    }

    #[test]
    fn admin_may_do_anything() {
        let admin = Credential { access_key: "a".into(), secret_key: "s".into(), scope: None };
        assert!(admin.require_admin().is_ok());
        assert!(admin.require(Action::Delete, "anything").is_ok());
    }

    #[test]
    fn scoped_key_reaches_only_its_buckets_and_actions() {
        let anchor = scoped(&["truco-anchor"], &[Action::Read, Action::Write, Action::List]);
        assert!(anchor.require(Action::Write, "truco-anchor").is_ok());
        assert!(anchor.require(Action::Delete, "truco-anchor").is_err());
        assert!(anchor.require(Action::Read, "truco-backups").is_err());
        assert!(anchor.require_admin().is_err());
    }

    #[test]
    fn parse_refuses_ambiguous_keys() {
        let ok = r#"[{"access_key":"b","secret_key":"0123456789abcdef","buckets":["x"],"actions":["read"]}]"#;
        assert_eq!(parse_scoped_keys(ok, "admin").unwrap().len(), 1);
        assert!(parse_scoped_keys("not json", "admin").is_err());
        let dup = r#"[{"access_key":"b","secret_key":"0123456789abcdef","buckets":["x"],"actions":["read"]},
                      {"access_key":"b","secret_key":"0123456789abcdef","buckets":["y"],"actions":["read"]}]"#;
        assert!(parse_scoped_keys(dup, "admin").is_err());
        let admin_reuse = r#"[{"access_key":"admin","secret_key":"0123456789abcdef","buckets":["x"],"actions":["read"]}]"#;
        assert!(parse_scoped_keys(admin_reuse, "admin").is_err());
        let short = r#"[{"access_key":"b","secret_key":"short","buckets":["x"],"actions":["read"]}]"#;
        assert!(parse_scoped_keys(short, "admin").is_err());
        let no_bucket = r#"[{"access_key":"b","secret_key":"0123456789abcdef","buckets":[],"actions":["read"]}]"#;
        assert!(parse_scoped_keys(no_bucket, "admin").is_err());
        let bad_action = r#"[{"access_key":"b","secret_key":"0123456789abcdef","buckets":["x"],"actions":["admin"]}]"#;
        assert!(parse_scoped_keys(bad_action, "admin").is_err());
    }
}
