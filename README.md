# Rust 短链接服务开发文档

用 Axum 和 Tokio 实现两个 HTTP 接口。第一版用 `DashMap` 保存短码映射，跑通请求提取、状态共享、并发写入和 302 跳转。第二版用 SQLx 和 SQLite 持久化映射，并用进程内缓存加速跳转。两个阶段共用同一份 HTTP 层代码。

## 运行当前 HTTPS 版本

当前仓库的监听器只接受 HTTPS。首页、静态资源、`POST /shorten` 和短码跳转都是同源 HTTPS 请求。TLS 保护请求路径、短码、查询参数、请求体中的长链接，以及响应中的短码和 `Location`。

首次运行时用 OpenSSL 生成本机开发证书。如果证书已经存在，可以直接运行 `cargo run --locked`。以下命令使用 Git for Windows 附带的 OpenSSL。

```powershell
$openssl = 'C:\Program Files\Git\usr\bin\openssl.exe'
New-Item -ItemType Directory -Path .tls -Force | Out-Null
& $openssl req -x509 -newkey rsa:3072 -sha256 -days 90 -noenc `
  -subj '/CN=localhost' -addext 'subjectAltName=DNS:localhost,IP:127.0.0.1,IP:::1' `
  -addext 'basicConstraints=critical,CA:FALSE' `
  -addext 'keyUsage=critical,digitalSignature,keyEncipherment' -addext 'extendedKeyUsage=serverAuth' `
  -out .tls/localhost-cert.pem -keyout .tls/localhost-key.pem
cargo run --locked
```

启动后访问 `https://127.0.0.1:3000/`。浏览器需要信任这份本机证书，命令行测试可用 `curl.exe --cacert .tls/localhost-cert.pem` 单独指定信任的证书。默认目录 `.tls/` 已由 Git 忽略。部署时用 `TLS_CERT_PATH` 和 `TLS_KEY_PATH` 指定与访问域名匹配、受客户端信任的 PEM 证书链及私钥。以前生成的短码可以通过 `https://` 地址继续访问。 [Axum Server 的 Rustls 配置](https://docs.rs/axum-server/0.9.2/axum_server/tls_rustls/struct.RustlsConfig.html)

## 1. 接口约定

默认监听 `127.0.0.1:3000`。可以通过环境变量 `APP_ADDR` 修改监听地址。

| 方法和路径 | 输入 | 成功响应 |
| --- | --- | --- |
| `POST /shorten` | `Content-Type: application/json`，请求体 `{"url":"https://example.com/docs?a=1"}` | `201 Created`，响应体 `{"code":"aB39xZ"}` |
| `GET /{code}` | 6 位区分大小写的 ASCII 字母或数字 | `302 Found`，`Location: https://example.com/docs?a=1`，响应体为空 |

调用方把服务地址和短码拼成短链接，例如 `https://127.0.0.1:3000/aB39xZ`。Axum 0.8 用 `/{code}` 注册路径参数。这里显式设置 `302` 和 `Location`，因为 Axum 的 `Redirect::temporary` 返回 `307`。 [Axum 路由](https://docs.rs/axum/0.8.8/axum/routing/struct.Router.html) · [Axum Redirect](https://docs.rs/axum/latest/axum/response/struct.Redirect.html)

服务去掉 URL 首尾空白，接受带主机名且不含用户名或密码的 `http` 或 `https` URL，并保存解析后的序列化结果。清理后和序列化后的 URL 均须在 2048 字节以内，请求体上限为 16 KiB。重复提交同一 URL 会创建新的短码。

| HTTP 状态 | JSON `error` | 触发条件 |
| --- | --- | --- |
| `400` | `invalid_url` | URL 不符合要求 |
| `400` / `413` / `415` / `422` | `invalid_request_body` | JSON 语法错误、请求体超限、缺少 JSON 媒体类型、JSON 字段缺失或类型错误 |
| `404` | `code_not_found` | 短码格式错误或查不到映射 |
| `400` | `invalid_host` | 服务监听回环地址时，请求使用了非本机 Host |
| `408` | `request_body_timeout` | 创建请求的请求体在 5 秒内未读完 |
| `429` | `creation_rate_limited` / `creation_busy` | 创建请求触发频率或并发上限，响应包含 `Retry-After` |
| `503` | `code_generation_exhausted` | 8 次生成尝试均遇到短码冲突 |
| `500` | `storage_error` / `invalid_stored_url` | 存储操作失败，或已有记录无法构造 `Location` 响应头 |

表中的 JSON 由应用生成，例如 `{"error":"code_not_found"}`。未注册路径、不支持的 HTTP 方法和无法解码的路径参数由 Axum 返回默认响应。 [Axum 请求体限制](https://docs.rs/axum/latest/axum/extract/struct.DefaultBodyLimit.html)

## 2. 第一版 · DashMap 内存存储

以下两个阶段适合在新项目中逐步练习。当前仓库的启动方式见上面的 HTTPS 配置。准备支持 Rust 2024 edition 的稳定版工具链和 `curl.exe`。

```powershell
rustc --version
cargo --version
cargo new shortlink --bin --edition 2024
Set-Location shortlink
```

### `Cargo.toml`

```toml
[package]
name = "shortlink"
version = "0.1.0"
edition = "2024"

[dependencies]
axum = "0.8"
dashmap = "6"
rand = "0.9"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["macros", "net", "rt-multi-thread"] }
url = "2"
```

### `src/main.rs`

```rust
mod store;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{HeaderValue, StatusCode, header::LOCATION},
    response::{IntoResponse, Response},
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
        .route("/shorten", post(shorten))
        .route("/{code}", get(redirect))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(LinkStore::open().await?);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("Listening on http://{}", listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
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
```

### `src/store.rs`

```rust
use dashmap::{DashMap, mapref::entry::Entry};
use std::{convert::Infallible, sync::Arc};

#[derive(Clone)]
pub struct LinkStore {
    links: Arc<DashMap<String, String>>,
}

impl LinkStore {
    pub async fn open() -> Result<Self, Infallible> {
        Ok(Self {
            links: Arc::new(DashMap::new()),
        })
    }

    // true 表示写入成功，false 表示短码冲突，调用方可重新生成。
    pub async fn insert(&self, code: &str, target: &str) -> Result<bool, Infallible> {
        if let Entry::Vacant(entry) = self.links.entry(code.to_owned()) {
            entry.insert(target.to_owned());
            return Ok(true);
        }
        Ok(false)
    }

    pub async fn get(&self, code: &str) -> Result<Option<String>, Infallible> {
        // 在函数内复制 URL，DashMap 的分片锁随临时引用释放。
        Ok(self.links.get(code).map(|entry| entry.value().clone()))
    }
}
```

`State<LinkStore>` 提取共享状态，`Path<String>` 提取路径参数，`Json<ShortenRequest>` 按结构体解析请求。`Arc` 让状态副本共享一张表，`Entry::Vacant` 在同一个分片锁内检查并写入。存储方法统一暴露异步接口，内存版调用可直接完成。`Option` 表示有无映射，`Result` 表示操作是否成功，`Infallible` 表达当前内存实现没有可返回的存储错误。 [DashMap Entry](https://docs.rs/dashmap/6.1.0/dashmap/mapref/entry/enum.Entry.html)

```powershell
cargo fmt
cargo check
cargo run
```

第一版的映射随进程退出被清空，常驻内存随链接数量增长。保留这一版可以作为内存性能基线。

## 3. 第二版 · SQLx、SQLite 与内存缓存

新增 `migrations/`，替换 `src/store.rs`，并更新依赖。`src/main.rs` 可直接复用。SQLite 文件保存完整映射，Moka 缓存热点数据，容量目标为 10,000 条，到达容量时由缓存执行淘汰。 [Moka 异步缓存](https://docs.rs/moka/latest/moka/future/struct.Cache.html)

- **创建**。先向 SQLite 插入。写入成功后填充缓存并返回 `201`。`PRIMARY KEY` 保证并发下短码唯一，`ON CONFLICT(code) DO NOTHING` 把短码冲突转成零行写入。 [SQLite UPSERT](https://www.sqlite.org/lang_upsert.html)
- **跳转**。先查缓存。缓存未命中时使用短码查询数据库，查到就回填缓存。数据库返回零行时，接口返回 `404`。数据库操作报错时，接口返回 `500`。
- **重启**。缓存重新从空开始。已写入 SQLite 的链接可在第一次访问时从数据库恢复到缓存。

### 更新 `Cargo.toml`

删去 `dashmap = "6"`，在 `[dependencies]` 加入以下两行。

```toml
moka = { version = "0.12", features = ["future"] }
sqlx = { version = "0.9.1", default-features = false, features = ["runtime-tokio", "sqlite", "macros", "migrate"] }
```

### `migrations/0001_create_links.sql`

```sql
CREATE TABLE links (
    code TEXT COLLATE BINARY NOT NULL PRIMARY KEY,
    target_url TEXT NOT NULL
);
```

### 替换 `src/store.rs`

```rust
use moka::future::Cache;
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
};
use std::{str::FromStr, time::Duration};

#[derive(Clone)]
pub struct LinkStore {
    pool: SqlitePool,
    cache: Cache<String, String>,
}

impl LinkStore {
    pub async fn open() -> Result<Self, Box<dyn std::error::Error>> {
        let database_url =
            std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite://links.db".into());
        let options = SqliteConnectOptions::from_str(&database_url)?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await?;
        sqlx::migrate!().run(&pool).await?;

        Ok(Self {
            pool,
            cache: Cache::new(10_000),
        })
    }

    pub async fn insert(&self, code: &str, target: &str) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            "INSERT INTO links (code, target_url) VALUES (?, ?) ON CONFLICT(code) DO NOTHING",
            code,
            target,
        )
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Ok(false);
        }
        // 写入已提交。即使缓存随后被清空，请求也可以从数据库读取。
        self.cache.insert(code.to_owned(), target.to_owned()).await;
        Ok(true)
    }

    pub async fn get(&self, code: &str) -> Result<Option<String>, sqlx::Error> {
        if let Some(target) = self.cache.get(code).await {
            return Ok(Some(target));
        }

        let target = sqlx::query_scalar!("SELECT target_url FROM links WHERE code = ?", code)
            .fetch_optional(&self.pool)
            .await?;
        if let Some(target) = &target {
            self.cache.insert(code.to_owned(), target.clone()).await;
        }
        Ok(target)
    }
}
```

### 初始化数据库和编译期检查

首次使用数据库进行编译期检查之前，先在开发库建表。`query!` 和 `query_scalar!` 在编译期读取开发库的查询元数据。SQLite 使用 `?` 绑定参数，`fetch_optional()` 把零行结果表示为 `None`。`migrate!()` 会将迁移打包进二进制文件，服务在开始监听前给运行库应用待执行迁移。 [SQLx 查询宏](https://docs.rs/sqlx/0.8.6/sqlx/macro.query.html) · [SQLx 迁移宏](https://docs.rs/sqlx/0.8.6/sqlx/macro.migrate.html)

```powershell
cargo install sqlx-cli --version 0.9.1 --locked --no-default-features --features sqlite
$env:DATABASE_URL = 'sqlite://links.db'
sqlx database create
sqlx migrate run
sqlx migrate build-script
cargo fmt
cargo check
cargo run
```

`sqlite://links.db` 相对进程的工作目录解析。在项目根目录执行这些命令可让 CLI、编译器和服务使用同一个文件。`sqlx migrate build-script` 生成 `build.rs`，让 Cargo 在迁移目录有新增文件时重新打包。把 `links.db`、`links.db-wal` 和 `links.db-shm` 加入 `.gitignore`，提交 `Cargo.lock`、`build.rs` 和迁移文件。 [SQLx CLI](https://github.com/transact-rs/sqlx/blob/v0.8.6/sqlx-cli/README.md)

### 离线构建和 CI

保持 `DATABASE_URL` 指向已迁移的开发数据库，执行 `cargo sqlx prepare` 并提交生成的 `.sqlx/`。改动查询或数据库结构后重新应用迁移并更新元数据。CI 可以在已迁移的临时库上运行 `cargo sqlx prepare --check`。以下命令通过 `SQLX_OFFLINE` 启用编译期离线查询校验，运行期仍会连接 SQLite 并执行迁移。 [SQLx 离线模式](https://docs.rs/sqlx/0.8.6/sqlx/macro.query.html#offline-mode) · [SQLx CLI](https://github.com/transact-rs/sqlx/blob/v0.8.6/sqlx-cli/README.md)

```powershell
$env:SQLX_OFFLINE = 'true'
cargo check --locked
Remove-Item Env:SQLX_OFFLINE
```

## 4. 接口验收

在另一个 PowerShell 窗口中运行。保留 `$short`，以便重启后继续验证同一个链接。

```powershell
$base = 'https://127.0.0.1:3000'
$cert = '.tls/localhost-cert.pem'
$target = 'https://example.com/docs?a=1'
$body = @{ url = $target } | ConvertTo-Json -Compress
$response = @($body | curl.exe --silent --show-error --fail --cacert $cert `
  -H 'Content-Type: application/json' --data-binary '@-' --write-out "`n%{http_code}" "$base/shorten")
if ($LASTEXITCODE -ne 0 -or $response[-1] -ne '201') { throw 'Expected HTTP 201' }
$created = $response[0] | ConvertFrom-Json
if ($created.code -cnotmatch '^[A-Za-z0-9]{6}$') { throw 'Invalid short code' }
$short = "$base/$($created.code)"
curl.exe --cacert $cert -i $short
curl.exe --cacert $cert -i "$base/bad-code"
```

首个 `curl.exe` 应显示 `HTTP/1.1 302 Found` 与 `location: https://example.com/docs?a=1`。第二个应显示 `404 Not Found` 和 `code_not_found`。使用 `-i` 查看原始跳转响应，curl 默认停在该响应。

| 场景 | 验收结果 |
| --- | --- |
| 发送合法请求 | 返回 `201`，短码匹配 `[A-Za-z0-9]{6}`，用该短码访问返回 `302` 和正确的 `Location` |
| 发送 `{"url":"ftp://example.com/file"}` 或 `{"url":"/relative"}` | 返回 `400 invalid_url` |
| 发送不完整 JSON、空对象 `{}`、缺少 `Content-Type` 的 JSON 或超过 16 KiB 的请求体 | 分别返回 `400`、`422`、`415`、`413` |
| 请求格式合法但数据库或内存表中不存在的短码 | 返回 `404 code_not_found` |
| 并发创建链接 | 每个成功响应的短码唯一，逐个查询能跳转至对应 URL |
| 用同一个短码、两个不同的 URL 调用存储层 `insert` | 第一次返回 `true`，第二次返回 `false`，读取仍得到第一次的 URL |
| 重启服务后执行 `curl.exe -i $short` | 第一版返回 `404`。第二版第一次访问就返回 `302`，后续访问可命中缓存 |

## 5. 性能对比

本节的历史压测基于表中的提交，早于下文的安全加固。当前版本对创建请求实施限流，按相同并发参数运行会触发 `429`。复查历史数据时请使用对应的提交。

在同步阻塞的线程池模型中，请求等待 I/O 时仍占用工作线程。在 Tokio 中，任务等待异步网络或数据库操作时可以让出工作线程，由运行时调度其他任务。这个差异可用并发压测观察，具体吞吐量取决于访问模式和存储成本。 [Tokio 并发模型](https://tokio.rs/tokio/tutorial/spawning#concurrency)

用 release 模式运行服务，先按接口验收步骤创建待测短链接，再对实际短链接发请求。压测工具 `oha` 的 `--redirect 0` 让客户端停在短链接服务返回的 `302` 响应。 [oha 安装](https://github.com/hatoo/oha#installation) · [oha 命令行参数](https://github.com/hatoo/oha/blob/master/src/main.rs)

```powershell
# 服务窗口
cargo run --release
```

```powershell
# 压测窗口，先按接口验收步骤生成该进程可用的 $short
oha --no-tui --redirect 0 -n 10000 -c 64 $short

# 在单独的测试实例中测创建接口的吞吐量
$requestFile = New-TemporaryFile
$body | Set-Content -LiteralPath $requestFile.FullName -Encoding ascii
oha --no-tui -n 10000 -c 64 -m POST -T application/json -D $requestFile.FullName "$base/shorten"
Remove-Item -LiteralPath $requestFile.FullName
```

| 工况 | 测量方式 |
| --- | --- |
| 内存版跳转 | 对第一版的有效短链接压测 |
| 持久化版缓存命中 | 预先访问第二版链接，再对同一链接压测 |
| 持久化版冷读 | 重启第二版后，各访问一批已有且互不相同的短码一次，并记录首轮吞吐量与 P95 延迟 |
| 持久化版创建 | 单独重复 `POST /shorten` 并确认响应为 `201`，记录写入延迟和错误率 |

记录吞吐量、P50/P95/P99 延迟、操作预期状态码占比和网络错误数。与其他后端框架对比时，统一机器、并发、连接复用、响应体、持久化策略和数据规模。SQLite WAL 允许读与写并行，仍只有一个写入者，连接数与写入吞吐量要通过测量确定。 [SQLite WAL](https://www.sqlite.org/wal.html)

### 本机跳转压测结果（2026-11-27）

环境为 Windows 11 Pro x64（构建 26200）、AMD Ryzen 7 PRO 8845HS（8 核 16 线程）、Rust 1.100.0 和 oha 1.17.0。两个提交分别用 `cargo build --release --locked` 构建，客户端和服务通过同一台机器的回环地址通信，使用 HTTP/1.1 连接复用。 [oha 1.17.0](https://github.com/hatoo/oha/releases/tag/v1.17.0)

每次启动一个独立的服务实例，通过 `POST /shorten` 创建指向同一目标地址的短码，并验证一次 `302` 和 `Location`。先用 64 个并发连接预热 2,000 个请求，再用上面的命令测量 10,000 个请求，加 `--output-format json` 采集结果。每版测量 6 轮，轮间交替先测的版本。吞吐量取 `summary.requestsPerSec`，P95 取 `latencyPercentiles.p95` 并换算为毫秒。汇总列取各轮指标的中位数。 [oha JSON 输出字段](https://raw.githubusercontent.com/hatoo/oha/v1.17.0/schema.json)

| 版本 | 提交 | 吞吐量中位数（请求/秒） | P95 中位数（毫秒） |
| --- | --- | ---: | ---: |
| 第一版 · DashMap | `7a97b9d` | 84,756 | 1.296 |
| 第二版 · SQLite + Moka 缓存命中 | `a08b67c` | 86,397 | 1.230 |

| 轮次 | 第一版请求/秒 | 第一版 P95（毫秒） | 第二版请求/秒 | 第二版 P95（毫秒） |
| --- | ---: | ---: | ---: | ---: |
| 1 | 74,367 | 1.5095 | 85,017 | 1.2283 |
| 2 | 83,421 | 1.3390 | 71,785 | 1.6023 |
| 3 | 88,411 | 1.2301 | 52,726 | 2.3236 |
| 4 | 86,781 | 1.2636 | 87,890 | 1.1962 |
| 5 | 86,092 | 1.2512 | 87,777 | 1.2317 |
| 6 | 83,146 | 1.3285 | 88,599 | 1.2024 |

正式测量的 120,000 个请求全部返回 `302`，传输错误为 0。第二版的吞吐量中位数高 1.9%，P95 中位数低 5.1%。单轮持续约 0.11 至 0.19 秒，轮间波动大于中位数差异。这组结果适用于本机单一热点短码的跳转，两版表现接近。

### 第二版重启后冷读与缓存命中（2026-11-27）

使用同一台机器和第二版的同一个 release 构建 `a08b67c`。在独立的 SQLite 文件中预置 10,000 个不同短码，全部指向同一目标地址。每轮重新启动一个服务进程，用 64 条预先建立的 HTTP/1.1 连接发送 10,000 个请求。冷读从进程启动后的首次 GET 开始，每个短码只访问一次。缓存命中组先访问同一批短码各一次，再开始计时。两组各测 6 轮，交替先测的组。

oha 的 `--urls-from-file` 会为每个请求随机抽取 URL。这里用同一个 Tokio/Hyper 客户端按固定排列遍历短码，并验证每次响应的 `302`、`Location` 和空响应体。吞吐量按总请求数除以测量时长计算，P95 取当轮延迟排序后的第 9,500 个值。下表的缓存命中结果使用与冷读相同的数据集和客户端，上一节的 oha 结果来自单一热点短码。 [oha URL 列表行为](https://github.com/hatoo/oha/blob/v1.17.0/README.md#urls-from-file-feature)

| 场景 | 吞吐量中位数（请求/秒） | P95 中位数（毫秒） |
| --- | ---: | ---: |
| 重启后冷读 · SQLite 查表并回填 Moka | 27,808 | 3.268 |
| 预热后读取 · Moka 缓存命中 | 74,175 | 1.359 |

| 轮次 | 冷读请求/秒 | 冷读 P95（毫秒） | 缓存命中请求/秒 | 缓存命中 P95（毫秒） |
| --- | ---: | ---: | ---: | ---: |
| 1 | 23,619 | 3.7573 | 76,400 | 1.2641 |
| 2 | 25,467 | 3.9227 | 78,140 | 1.2316 |
| 3 | 26,413 | 3.2694 | 72,781 | 1.3924 |
| 4 | 29,521 | 2.9326 | 73,245 | 1.3723 |
| 5 | 29,202 | 3.2662 | 60,342 | 1.7801 |
| 6 | 30,103 | 2.9000 | 75,106 | 1.3463 |

正式测量的 120,000 个请求全部返回 `302`，传输错误为 0。冷读的吞吐量中位数比缓存命中低 62.5%，P95 是缓存命中的 2.40 倍。这里的冷读指应用重启后 Moka 为空，SQLite 文件页可能仍在操作系统缓存中。

### 第二版创建短链接写入压测（2026-11-27）

沿用本机环境和第二版 release 构建 `a08b67c`。每轮用独立的空 SQLite WAL 数据库启动服务，并用 oha 1.17.0 对同一长链接重复发送 `POST /shorten`。按上面的命令使用 64 个并发连接，先预热 2,000 个请求，再正式测量 10,000 个请求，并通过 `--output-format json` 保存每轮结果。共测 6 轮。

吞吐量和 P95 分别取各轮 `summary.requestsPerSec` 和 `latencyPercentiles.p95` 的中位数，P95 换算为毫秒。错误率按正式请求中未收到 `201 Created` 的比例计算，包含其他 HTTP 状态和传输错误。 [oha JSON 输出字段](https://raw.githubusercontent.com/hatoo/oha/v1.17.0/schema.json)

| 轮次 | 吞吐量（请求/秒） | P95（毫秒） | HTTP 201 | 错误率 |
| --- | ---: | ---: | ---: | ---: |
| 1 | 845.89 | 121.7242 | 10,000 | 0.00% |
| 2 | 1,182.51 | 68.4364 | 10,000 | 0.00% |
| 3 | 1,176.34 | 65.4042 | 10,000 | 0.00% |
| 4 | 1,073.92 | 78.5725 | 10,000 | 0.00% |
| 5 | 1,127.22 | 73.5743 | 10,000 | 0.00% |
| 6 | 1,145.11 | 60.0712 | 10,000 | 0.00% |
| 汇总 | **1,136.17** | **71.01** | **60,000** | **0.00%** |

服务停止后核对了每轮 SQLite 文件。每个数据库均保留 12,000 条有效映射，包含 2,000 条预热写入和 10,000 条正式写入。正式测量的非 `201` 响应和传输错误均为 0。

## 6. 常见问题与运行边界

| 现象 | 排查方法 |
| --- | --- |
| 构建报 `no such table: links` | 检查 `DATABASE_URL` 指向的开发库，并在同一项目目录执行 `sqlx migrate run` |
| 无数据库环境下查询宏编译失败 | 检查 `.sqlx/` 是否已生成并随项目提交，确认其中包含当前查询的元数据 |
| 服务启动报端口已被占用 | 结束旧进程，或设置 `$env:APP_ADDR = '127.0.0.1:3001'` 后重启并更新测试地址 |
| 第二版重启后链接丢失 | 确认启动目录和 `DATABASE_URL` 指向原来的数据库文件。容器部署需要为数据库目录挂载持久卷 |

6 位 Base62 短码共有 `62⁶ = 56,800,235,584` 个组合。随机抽取仍可能发生碰撞，由 `DashMap::entry` 或 SQLite 主键兜底。短码用于定位公开链接，知道短码即可访问。样例默认监听回环地址。公网部署需要为创建接口设置限流，并为用户提交的链接准备举报和下架流程。目标站点由浏览器或 HTTP 客户端访问。

### 当前版本的安全防护

- 本机监听模式只接受 `localhost` 或回环 IP 作为 Host。创建接口以 TCP 对端 IP 计数，60 秒窗口内每个来源最多 60 次、每个进程最多 600 次，同时最多处理 16 个创建请求。
- 首页用内容安全策略限制脚本、样式和连接来源，并禁止被其他网页嵌入。跳转响应不缓存，也不向目标页面发送来源地址。
- 对外提供服务时，短链接仍可指向外部站点。公网部署应在入口对创建接口加身份验证或可信域名白名单，并配置连接限额和存储配额。反向代理连接回环上游时应转发本机 Host，并在入口按真实客户端限流。
- SQLite 使用应用自行创建和管理的数据库文件。当前锁定 SQLx 0.9.1 和 `libsqlite3-sys` 0.40.0，后者包含 SQLite 依赖安全修复。 [RustSec RUSTSEC-2026-0459](https://rustsec.org/advisories/RUSTSEC-2026-0459.html)
