mod security;
mod store;

use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, FromRequest, Path, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use axum_server::tls_rustls::RustlsConfig;
use rand::distr::{Alphanumeric, SampleString};
use security::CreationLimits;
use serde::{Deserialize, Serialize};
use std::{
    fmt::Display,
    io,
    net::{SocketAddr, TcpListener},
    sync::Arc,
    time::Duration,
};
use store::LinkStore;
use url::Url;

const CODE_LEN: usize = 6;
const MAX_ATTEMPTS: usize = 8;
const MAX_URL_BYTES: usize = 2048;
const MAX_BODY_BYTES: usize = 16 * 1024;
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct AppState {
    store: LinkStore,
    creation: Arc<CreationLimits>,
}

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

struct ApiError {
    status: StatusCode,
    code: &'static str,
    retry_after: Option<&'static str>,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str) -> Self {
        Self {
            status,
            code,
            retry_after: None,
        }
    }

    fn retry_later(code: &'static str, after: &'static str) -> Self {
        Self {
            retry_after: Some(after),
            ..Self::new(StatusCode::TOO_MANY_REQUESTS, code)
        }
    }

    fn storage(error: impl Display) -> Self {
        eprintln!("storage error: {error}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "storage_error")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.status, Json(ErrorBody { error: self.code })).into_response();
        if let Some(after) = self.retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static(after));
        }
        response
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let addr: SocketAddr = std::env::var("APP_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:3000".into())
        .parse()?;
    let cert =
        std::env::var_os("TLS_CERT_PATH").unwrap_or_else(|| ".tls/localhost-cert.pem".into());
    let key = std::env::var_os("TLS_KEY_PATH").unwrap_or_else(|| ".tls/localhost-key.pem".into());
    let tls = RustlsConfig::from_pem_file(&cert, &key)
        .await
        .map_err(|error| {
            io::Error::other(format!(
                "Cannot load TLS files. Check TLS_CERT_PATH and TLS_KEY_PATH: {error}"
            ))
        })?;

    let app = Router::new()
        .route("/", get(index))
        .route("/assets/app.css", get(stylesheet))
        .route("/assets/app.js", get(javascript))
        .route("/shorten", post(shorten))
        .route("/{code}", get(redirect))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn_with_state(
            addr.ip().is_loopback(),
            security::protect,
        ))
        .with_state(AppState {
            store: LinkStore::open().await?,
            creation: Arc::new(CreationLimits::new()),
        });

    let listener = TcpListener::bind(addr)?;
    let bound_addr = listener.local_addr()?;
    let server = axum_server::from_tcp_rustls(listener, tls)?;
    println!("Listening on https://{bound_addr}");
    server
        .serve(app.into_make_service_with_connect_info::<SocketAddr>())
        .await?;
    Ok(())
}

async fn index() -> Html<&'static str> {
    Html(include_str!("../web/index.html"))
}

async fn stylesheet() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../web/app.css"),
    )
}

async fn javascript() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("../web/app.js"),
    )
}

async fn shorten(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Result<(StatusCode, Json<ShortenResponse>), ApiError> {
    let _permit = state.creation.acquire(peer.ip())?;
    let Json(body) = tokio::time::timeout(
        BODY_READ_TIMEOUT,
        Json::<ShortenRequest>::from_request(request, &state),
    )
    .await
    .map_err(|_| ApiError::new(StatusCode::REQUEST_TIMEOUT, "request_body_timeout"))?
    .map_err(|error| ApiError::new(error.status(), "invalid_request_body"))?;
    let target = validate_url(&body.url)?;

    for _ in 0..MAX_ATTEMPTS {
        let code = Alphanumeric.sample_string(&mut rand::rng(), CODE_LEN);
        // 插入操作同时检查短码是否已占用，避免并发请求覆盖原有映射。
        if state
            .store
            .insert(&code, target.as_str())
            .await
            .map_err(ApiError::storage)?
        {
            return Ok((StatusCode::CREATED, Json(ShortenResponse { code })));
        }
    }

    Err(ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "code_generation_exhausted",
    ))
}

async fn redirect(
    State(state): State<AppState>,
    Path(code): Path<String>,
) -> Result<Response, ApiError> {
    let not_found = || ApiError::new(StatusCode::NOT_FOUND, "code_not_found");
    if code.len() != CODE_LEN || !code.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return Err(not_found());
    }

    let target = state
        .store
        .get(&code)
        .await
        .map_err(ApiError::storage)?
        .ok_or_else(not_found)?;
    let location = HeaderValue::from_str(&target)
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "invalid_stored_url"))?;
    // 客户端收到 Location 后自行访问目标地址。
    Ok((
        StatusCode::FOUND,
        [
            (header::LOCATION, location),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
    )
        .into_response())
}

fn validate_url(raw: &str) -> Result<Url, ApiError> {
    let invalid = || ApiError::new(StatusCode::BAD_REQUEST, "invalid_url");
    let raw = raw.trim();
    if raw.len() > MAX_URL_BYTES {
        return Err(invalid());
    }

    let url = Url::parse(raw).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.as_str().len() > MAX_URL_BYTES
    {
        return Err(invalid());
    }
    Ok(url)
}
