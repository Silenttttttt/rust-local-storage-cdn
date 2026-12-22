pub mod auth;
pub mod error;
pub mod handlers;
pub mod policy;
pub mod xml;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, head, post, put},
    Router,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tower_http::timeout::TimeoutLayer;

use crate::app::AppState;
use error::S3Error;

/// Bodies up to this size are read without a budget reservation (XML requests, small objects).
const SMALL_BODY: u64 = 1 << 20;
/// Memory an upload costs per body byte: the buffered body, the copy handed to storage, the copy
/// hashed, and a compressed version.
const PUT_FACTOR: u64 = 4;
/// Memory a multipart Complete costs per object byte: the assembled object, the copy hashed, and
/// a compressed version.
const COMPLETE_FACTOR: u64 = 3;
/// S3 requests in flight at once (beyond: 503 SlowDown, which every S3 client retries).
const MAX_IN_FLIGHT: usize = 32;
/// Longest an S3 request may take (a slow upload would otherwise hold its budget for good).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How long a request waits for budget before giving up with 503 SlowDown.
const BUDGET_WAIT: Duration = Duration::from_secs(5 * 60);

/// `S3_MEMORY_BUDGET_MB` (default 3072): memory all S3 uploads and multipart Completes in flight
/// may hold together. Requests over it wait; one that alone exceeds it is refused (413).
fn budget_mb() -> u64 {
    static MB: OnceLock<u64> = OnceLock::new();
    *MB.get_or_init(|| {
        std::env::var("S3_MEMORY_BUDGET_MB")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|mb: &u64| (64..=1 << 20).contains(mb))
            .unwrap_or(3072)
    })
}

fn budget() -> &'static Arc<Semaphore> {
    static BUDGET: OnceLock<Arc<Semaphore>> = OnceLock::new();
    BUDGET.get_or_init(|| Arc::new(Semaphore::new(budget_mb() as usize)))
}

fn in_flight() -> &'static Arc<Semaphore> {
    static IN_FLIGHT: OnceLock<Arc<Semaphore>> = OnceLock::new();
    IN_FLIGHT.get_or_init(|| Arc::new(Semaphore::new(MAX_IN_FLIGHT)))
}

fn too_large(message: String) -> S3Error {
    S3Error::new(StatusCode::PAYLOAD_TOO_LARGE, "EntityTooLarge", message, "")
}

fn slow_down() -> S3Error {
    S3Error::new(StatusCode::SERVICE_UNAVAILABLE, "SlowDown", "Please reduce your request rate", "")
}

/// Waits for `bytes × factor` of the memory budget (whole MiB). Held until the permit drops.
async fn reserve(bytes: u64, factor: u64) -> Result<OwnedSemaphorePermit, S3Error> {
    let mb = (bytes.saturating_mul(factor)).div_ceil(1 << 20).max(1);
    if mb > budget_mb() {
        return Err(too_large(format!(
            "this request needs {} MiB of memory, more than the S3 budget of {} MiB (S3_MEMORY_BUDGET_MB)",
            mb,
            budget_mb()
        )));
    }
    match tokio::time::timeout(BUDGET_WAIT, budget().clone().acquire_many_owned(mb as u32)).await {
        Ok(Ok(permit)) => Ok(permit),
        _ => Err(slow_down()),
    }
}

/// Budget for a multipart Complete of a `bytes`-long object (called by the handler once it knows
/// the size from disk; the Complete request itself holds no budget, so this can't deadlock).
pub async fn reserve_memory(bytes: u64) -> Result<OwnedSemaphorePermit, S3Error> {
    reserve(bytes, COMPLETE_FACTOR).await
}

/// Budget for a GET: `bytes` = the stored size plus the decompressed size (both are in memory).
pub async fn reserve_read(bytes: u64) -> Result<OwnedSemaphorePermit, S3Error> {
    reserve(bytes, 1).await
}

/// In front of every S3 route, before any body is read:
/// 1. at most MAX_IN_FLIGHT requests;
/// 2. the signature, from the headers (`auth::verify_headers_only`): an unsigned or wrongly signed
///    request is refused without its body being read. A body over SMALL_BODY must declare its hash
///    (x-amz-content-sha256), so that this check is possible, and must state its length;
/// 3. a large body waits for its share of the memory budget.
///
/// The handlers still verify everything (signature and body hash) themselves.
async fn guard(State(state): State<AppState>, request: Request<Body>, next: Next) -> Response {
    let Ok(_slot) = in_flight().clone().try_acquire_owned() else {
        return slow_down().into_response();
    };
    let Some(s3_config) = state.s3_config.clone() else {
        return next.run(request).await;
    };
    let headers = request.headers();
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if length.is_none() && headers.contains_key(header::TRANSFER_ENCODING) {
        return S3Error::new(StatusCode::LENGTH_REQUIRED, "MissingContentLength", "Content-Length is required", "")
            .into_response();
    }
    let length = length.unwrap_or(0);
    match auth::verify_headers_only(headers, request.method(), request.uri(), &s3_config) {
        Err(e) => return e.into_response(),
        Ok(None) if length > SMALL_BODY => {
            return S3Error::access_denied("x-amz-content-sha256 is required for a body over 1 MiB").into_response();
        }
        _ => {}
    }
    let _memory = if length > SMALL_BODY {
        match reserve(length, PUT_FACTOR).await {
            Ok(permit) => Some(permit),
            Err(e) => return e.into_response(),
        }
    } else {
        None
    };
    next.run(request).await
}

/// S3-compatible v2 API, path-style routing (bucket as first path segment) matching what
/// aws-cli/boto3/rclone/mc expect when pointed at this service with `--endpoint-url
/// http://host:port/v2`. Only mounted when S3_ACCESS_KEY/S3_SECRET_KEY are configured (see
/// app::create_router).
pub fn router(state: AppState, max_body_bytes: usize) -> Router<AppState> {
    // No body larger than one request may hold under the budget.
    let max_body = max_body_bytes.min((budget_mb() / PUT_FACTOR) as usize * (1 << 20));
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
        .layer(axum::extract::DefaultBodyLimit::max(max_body))
        .layer(TimeoutLayer::new(REQUEST_TIMEOUT))
        .layer(middleware::from_fn_with_state(state, guard))
}
