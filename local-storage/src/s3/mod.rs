pub mod auth;
pub mod error;
pub mod handlers;
pub mod policy;
pub mod xml;

use axum::{
    routing::{delete, get, head, post, put},
    Router,
};

use crate::app::AppState;

/// S3-compatible v2 API, path-style routing (bucket as first path segment) matching what
/// aws-cli/boto3/rclone/mc expect when pointed at this service with `--endpoint-url
/// http://host:port/v2`. Only mounted when S3_ACCESS_KEY/S3_SECRET_KEY are configured (see
/// app::create_router).
pub fn router(max_body_bytes: usize) -> Router<AppState> {
    Router::new()
        .route("/v2", get(handlers::list_buckets))
        .route("/v2/", get(handlers::list_buckets))
        .route("/v2/:bucket", put(handlers::create_bucket))
        .route("/v2/:bucket", delete(handlers::delete_bucket))
        .route("/v2/:bucket", get(handlers::list_objects))
        .route("/v2/:bucket", head(handlers::head_bucket))
        .route("/v2/:bucket", post(handlers::bucket_post))
        // Some clients list with a trailing slash (`/bucket/?list-type=2`).
        .route("/v2/:bucket/", get(handlers::list_objects))
        .route("/v2/:bucket/*key", put(handlers::put_object))
        .route("/v2/:bucket/*key", get(handlers::get_object))
        .route("/v2/:bucket/*key", head(handlers::head_object))
        .route("/v2/:bucket/*key", delete(handlers::delete_object))
        .route("/v2/:bucket/*key", post(handlers::object_post))
        // Backup files and multipart parts are larger than axum's 2 MB default.
        .layer(axum::extract::DefaultBodyLimit::max(max_body_bytes))
}
