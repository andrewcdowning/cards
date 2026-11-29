//! SPIKE entry point: the data plane as a Lambda function behind API Gateway.
//!
//! Uses the in-memory backend, so data lasts only as long as one warm execution environment. That is deliberate: the spike is
//! about the host, not the database. A real deployment replaces `MemStore` with a cloud store crate and `MemBlobStore` with an
//! S3-backed `BlobStore`.

use chuck_data::blob::MemBlobStore;
use chuck_http::api::Plane;
use chuck_testkit::mem::MemStore;
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<(), lambda_http::Error> {
    // API Gateway REST APIs put the stage name ("/prod") in the path; the router's paths do not include it.
    std::env::set_var("AWS_LAMBDA_HTTP_IGNORE_STAGE_IN_PATH", "true");
    let app = chuck_lambda::app(Arc::new(MemStore::new()), Arc::new(MemBlobStore::default()), &[Plane::Data], std::env::var("CHUCK_STAGE").ok().as_deref());
    lambda_http::run(app).await
}
