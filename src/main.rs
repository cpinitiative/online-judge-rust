use aws_sdk_s3::presigning::PresigningConfig;
use axum::{
    extract::{DefaultBodyLimit, State},
    routing::{get, post},
    Json, Router,
};
use error::AppError;
use lambda_http::{run, tracing, Error};

mod compile;
mod compile_and_execute;
mod error;
mod execute;
mod isolation;
mod run_command;
mod types;

use compile::compile_handler;
use compile_and_execute::compile_and_execute_handler;
use execute::execute_handler;
use serde::Serialize;
use uuid::Uuid;

/// The largest request that a Lambda function URL lets through. axum's default limit is 2 MiB.
///
/// Lambda counts the body after escaping it as a JSON string, so it can refuse a smaller body that
/// has many newlines or quotes. `/large-input` has no such limit.
const MAX_REQUEST_BYTES: usize = 6 * 1024 * 1024;

#[derive(Clone)]
struct AppState {
    s3_client: aws_sdk_s3::Client,
}

async fn index_page() -> &'static str {
    "Serverless Online Judge (Rust)"
}

#[derive(Serialize)]
struct LargeInputResponse {
    presigned_url: String,
    input_id: String,
}

async fn large_input_handler(
    State(state): State<AppState>,
) -> Result<Json<LargeInputResponse>, AppError> {
    let id = Uuid::new_v4();

    let presigned_url = state
        .s3_client
        .put_object()
        .bucket("online-judge-rust-data")
        .key(format!("inputs/{id}.txt"))
        .presigned(PresigningConfig::expires_in(
            std::time::Duration::from_secs(60 * 5),
        )?)
        .await?;
    Ok(Json(LargeInputResponse {
        presigned_url: presigned_url.uri().to_string(),
        input_id: id.to_string(),
    }))
}

fn app(state: AppState) -> Router {
    Router::new()
        .route("/", get(index_page))
        .route("/compile", post(compile_handler))
        .route("/execute", post(execute_handler))
        .route("/compile-and-execute", post(compile_and_execute_handler))
        .route("/large-input", post(large_input_handler))
        .layer(axum::middleware::from_fn(isolation::isolate))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(state)
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    tracing::init_default_subscriber();

    let config = aws_config::load_from_env().await;
    let s3_client = aws_sdk_s3::Client::new(&config);

    isolation::start()?;

    run(app(AppState { s3_client })).await
}

#[cfg(test)]
mod tests {
    use aws_sdk_s3::config::BehaviorVersion;
    use axum::{
        body::Body,
        http::{header::CONTENT_TYPE, Request, StatusCode},
    };
    use lambda_http::tower::ServiceExt;

    use super::*;

    /// Posts JSON of exactly `len` bytes that isn't a valid request, so that nothing gets run.
    async fn post_json(path: &str, len: usize) -> StatusCode {
        let config = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .build();
        let state = AppState {
            s3_client: aws_sdk_s3::Client::from_conf(config),
        };
        let request = Request::post(path)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(format!(
                r#"{{"stdin":"{}"}}"#,
                "x".repeat(len - r#"{"stdin":""}"#.len())
            )))
            .unwrap();
        app(state).oneshot(request).await.unwrap().status()
    }

    #[tokio::test]
    async fn accepts_requests_up_to_the_lambda_limit() {
        for path in ["/compile", "/execute", "/compile-and-execute"] {
            // The whole body was read, and then lacked the required fields
            assert_eq!(
                post_json(path, MAX_REQUEST_BYTES).await,
                StatusCode::UNPROCESSABLE_ENTITY
            );
            assert_eq!(
                post_json(path, MAX_REQUEST_BYTES + 1).await,
                StatusCode::PAYLOAD_TOO_LARGE
            );
        }
    }
}
