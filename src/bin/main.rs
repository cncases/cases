use axum::{
    Router,
    extract::Request,
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
    routing::get,
};
use cases::{
    AppState, CONFIG, RequestLog, Tan, api_search, case, export, health, help,
    kv_sep_partition_option, search, style,
};
use fjall::Config;

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::net::TcpListener;
use tower::ServiceBuilder;
use tower_http::{compression::CompressionLayer, timeout::TimeoutLayer};
use tracing::info;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[cfg(not(target_os = "windows"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

async fn access_log(req: Request, next: Next) -> Response {
    let start = Instant::now();
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let version = req.version();

    let res = next.run(req).await;

    let latency = start.elapsed().as_secs_f64() * 1000.0;
    let status = res.status().as_u16();
    let head = format!("{{{} {} {:?}}}", method, path, version);

    if let Some(log) = res.extensions().get::<RequestLog>() {
        info!(
            status,
            latency = %format!("{:.2}ms", latency),
            keywords = %log.keywords,
            total = log.total,
            offset = log.offset,
            limit = log.limit,
            "{head}",
        );
    } else {
        info!(
            status,
            latency = %format!("{:.2}ms", latency),
            "{head}",
        );
    }

    res
}

#[tokio::main]
async fn main() {
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(
            "info,tantivy=warn,html5ever=error",
        ))
        .with(tracing_subscriber::fmt::layer())
        .init();

    let addr: SocketAddr = CONFIG.addr.parse().unwrap();
    let searcher = Arc::new(Tan::searcher().unwrap());

    let keyspace = Config::new(CONFIG.db.as_str()).open().unwrap();
    let db = keyspace
        .open_partition("cases", kv_sep_partition_option())
        .unwrap();

    let app_state = AppState { db, searcher };

    let middleware_stack = ServiceBuilder::new()
        .layer(middleware::from_fn(access_log))
        .layer(CompressionLayer::new())
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(10),
        ));

    let app = Router::new()
        .route("/", get(search))
        .route("/case/{id}", get(case))
        .route("/style.css", get(style))
        .route("/help.txt", get(help))
        .route("/api/search", get(api_search))
        .route("/.well-known/search", get(api_search))
        .route("/export", get(export))
        .route("/health", get(health))
        .layer(middleware_stack)
        .with_state(app_state);

    info!("listening on http://{}", addr);
    let listener = TcpListener::bind(addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}
