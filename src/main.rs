mod store;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{HeaderValue, StatusCode, header::LOCATION},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use rand::distr::{Alphanumeric, SampleString};
use serde::{Deserialize, Serialize};
use std::{fmt::Display, net::SocketAddr};
use store::LinkStore;
use url::Url;

const CODE_LEN: usize = 6;
const MAX_ATTEMPTS: usize = 8;
const MAX_URL_BYTES: usize = 2048;
const MAX_BODY_BYTES: usize = 16 * 1024;

#[derive(Deserialize)]
struct ShortenRequest {
    url: String,
}

#[derive(Serialize)]
struct ShortenResponse {
    code: String,
}

#[derive(Serialize)]
struct ErrorBody {
    error: &'static str,
}

struct ApiError(StatusCode, &'static str);

impl ApiError {
    fn storage(error: impl Display) -> Self {
        eprintln!("storage error: {error}");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "storage_error")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(ErrorBody { error: self.1 })).into_response()
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let addr: SocketAddr = std::env::var("APP_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:3000".into())
        .parse()?;
    let app = Router::new()
        .route("/", get(index))
        .route("/shorten", post(shorten))
        .route("/{code}", get(redirect))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(LinkStore::open().await?);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("Listening on http://{}", listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
}

async fn index() -> Html<&'static str> {
    Html(include_str!("../web/index.html"))
}

async fn shorten(
    State(store): State<LinkStore>,
    body: Result<Json<ShortenRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ShortenResponse>), ApiError> {
    let Json(body) = body.map_err(|error| ApiError(error.status(), "invalid_request_body"))?;
    let target = validate_url(&body.url)?;

    for _ in 0..MAX_ATTEMPTS {
        let code = Alphanumeric.sample_string(&mut rand::rng(), CODE_LEN);
        // 插入操作同时检查短码是否已占用，避免并发请求覆盖原有映射。
        if store
            .insert(&code, target.as_str())
            .await
            .map_err(ApiError::storage)?
        {
            return Ok((StatusCode::CREATED, Json(ShortenResponse { code })));
        }
    }

    Err(ApiError(
        StatusCode::SERVICE_UNAVAILABLE,
        "code_generation_exhausted",
    ))
}

async fn redirect(
    State(store): State<LinkStore>,
    Path(code): Path<String>,
) -> Result<Response, ApiError> {
    let not_found = || ApiError(StatusCode::NOT_FOUND, "code_not_found");
    if code.len() != CODE_LEN || !code.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err(not_found());
    }

    let target = store
        .get(&code)
        .await
        .map_err(ApiError::storage)?
        .ok_or_else(not_found)?;
    let location = HeaderValue::from_str(&target)
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "invalid_stored_url"))?;
    // 客户端收到 Location 后自行访问目标地址。
    Ok((StatusCode::FOUND, [(LOCATION, location)]).into_response())
}

fn validate_url(raw: &str) -> Result<Url, ApiError> {
    let invalid = || ApiError(StatusCode::BAD_REQUEST, "invalid_url");
    let raw = raw.trim();
    if raw.len() > MAX_URL_BYTES {
        return Err(invalid());
    }

    let url = Url::parse(raw).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || url.as_str().len() > MAX_URL_BYTES
    {
        return Err(invalid());
    }
    Ok(url)
}
