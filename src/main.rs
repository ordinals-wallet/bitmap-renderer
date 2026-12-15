use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
};
use bitmap_renderer::Block;
use reqwest::Client;
use serde::Deserialize;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock, Semaphore};

const MAX_CONCURRENT_RENDERS: usize = 4;
const PNG_CACHE_CAPACITY: usize = 512;
const TIP_CACHE_TTL: Duration = Duration::from_secs(15);
const RPC_TIMEOUT: Duration = Duration::from_secs(30);

struct TipCache {
    height: u64,
    fetched_at: Instant,
}

struct PngLruCache {
    capacity: usize,
    entries: HashMap<u64, Bytes>,
    order: VecDeque<u64>,
}

impl PngLruCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::with_capacity(capacity),
            order: VecDeque::with_capacity(capacity),
        }
    }

    fn get(&mut self, key: u64) -> Option<Bytes> {
        let val = self.entries.get(&key)?.clone();
        if let Some(pos) = self.order.iter().position(|&k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key);
        Some(val)
    }

    fn insert(&mut self, key: u64, value: Bytes) {
        if self.capacity == 0 {
            return;
        }
        if self.entries.contains_key(&key) {
            if let Some(pos) = self.order.iter().position(|&k| k == key) {
                self.order.remove(pos);
            }
        } else {
            while self.entries.len() >= self.capacity {
                if let Some(evicted) = self.order.pop_front() {
                    self.entries.remove(&evicted);
                } else {
                    break;
                }
            }
        }
        self.entries.insert(key, value);
        self.order.push_back(key);
    }
}

struct AppState {
    rpc_url: String,
    rpc_user: String,
    rpc_pass: String,
    client: Client,
    render_semaphore: Arc<Semaphore>,
    png_cache: Mutex<PngLruCache>,
    tip_cache: RwLock<Option<TipCache>>,
    tip_refresh_lock: Mutex<()>,
    tip_cache_ttl: Duration,
}

impl AppState {
    fn new(rpc_url: String, rpc_user: String, rpc_pass: String) -> Self {
        let client = Client::builder()
            .timeout(RPC_TIMEOUT)
            .build()
            .expect("Failed to build HTTP client");

        Self {
            rpc_url,
            rpc_user,
            rpc_pass,
            client,
            render_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_RENDERS)),
            png_cache: Mutex::new(PngLruCache::new(PNG_CACHE_CAPACITY)),
            tip_cache: RwLock::new(None),
            tip_refresh_lock: Mutex::new(()),
            tip_cache_ttl: TIP_CACHE_TTL,
        }
    }
}

#[derive(Deserialize)]
struct BlockResponse {
    result: Block,
}

fn parse_canonical_height(filename: &str) -> Option<u64> {
    let stem = filename.strip_suffix(".png")?;
    let height: u64 = stem.parse().ok()?;
    if stem != height.to_string() {
        return None;
    }
    Some(height)
}

async fn get_block_count(state: &AppState) -> Result<u64, String> {
    let body = serde_json::json!({
        "jsonrpc": "1.0",
        "id": "bitmap",
        "method": "getblockcount",
        "params": []
    });

    let resp: serde_json::Value = state
        .client
        .post(&state.rpc_url)
        .basic_auth(&state.rpc_user, Some(&state.rpc_pass))
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("RPC request failed: {e}"))?
        .json()
        .await
        .map_err(|e| format!("Failed to parse block count response: {e}"))?;

    resp["result"]
        .as_u64()
        .ok_or_else(|| "No block count in response".to_string())
}

async fn get_cached_tip(state: &AppState) -> Result<u64, String> {
    {
        let guard = state.tip_cache.read().await;
        if let Some(cached) = guard.as_ref() {
            if cached.fetched_at.elapsed() < state.tip_cache_ttl {
                return Ok(cached.height);
            }
        }
    }

    let _refresh_guard = state.tip_refresh_lock.lock().await;
    {
        let guard = state.tip_cache.read().await;
        if let Some(cached) = guard.as_ref() {
            if cached.fetched_at.elapsed() < state.tip_cache_ttl {
                return Ok(cached.height);
            }
        }
    }

    let height = get_block_count(state).await?;
    let mut guard = state.tip_cache.write().await;
    *guard = Some(TipCache {
        height,
        fetched_at: Instant::now(),
    });
    Ok(height)
}

async fn get_block(state: &AppState, height: u64) -> Result<Block, String> {
    let hash_body = serde_json::json!({
        "jsonrpc": "1.0",
        "id": "bitmap",
        "method": "getblockhash",
        "params": [height]
    });

    let hash_resp: serde_json::Value = state
        .client
        .post(&state.rpc_url)
        .basic_auth(&state.rpc_user, Some(&state.rpc_pass))
        .json(&hash_body)
        .send()
        .await
        .map_err(|e| format!("RPC request failed: {e}"))?
        .json()
        .await
        .map_err(|e| format!("Failed to parse hash response: {e}"))?;

    let hash = hash_resp["result"]
        .as_str()
        .ok_or("No block hash in response")?;

    let block_body = serde_json::json!({
        "jsonrpc": "1.0",
        "id": "bitmap",
        "method": "getblock",
        "params": [hash, 2]
    });

    let block_bytes = state
        .client
        .post(&state.rpc_url)
        .basic_auth(&state.rpc_user, Some(&state.rpc_pass))
        .json(&block_body)
        .send()
        .await
        .map_err(|e| format!("RPC request failed: {e}"))?
        .bytes()
        .await
        .map_err(|e| format!("Failed to read block response: {e}"))?;

    let block_resp: BlockResponse = serde_json::from_slice(&block_bytes)
        .map_err(|e| format!("Failed to parse block response: {e}"))?;

    Ok(block_resp.result)
}

fn png_ok_response(png: Bytes) -> (StatusCode, HeaderMap, Bytes) {
    let mut headers = HeaderMap::new();
    headers.insert("content-type", HeaderValue::from_static("image/png"));
    headers.insert(
        "cache-control",
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    (StatusCode::OK, headers, png)
}

fn error_response(status: StatusCode, body: &'static str) -> (StatusCode, HeaderMap, Bytes) {
    let mut headers = HeaderMap::new();
    headers.insert("cache-control", HeaderValue::from_static("no-store"));
    (status, headers, Bytes::from_static(body.as_bytes()))
}

async fn handle_bitmap(
    State(state): State<Arc<AppState>>,
    Path(filename): Path<String>,
) -> impl IntoResponse {
    let height = match parse_canonical_height(&filename) {
        Some(h) => h,
        None => return error_response(StatusCode::BAD_REQUEST, "Invalid block number"),
    };

    if let Some(cached) = state.png_cache.lock().await.get(height) {
        return png_ok_response(cached);
    }

    let tip = match get_cached_tip(&state).await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("Failed to fetch chain tip: {e}");
            return error_response(StatusCode::BAD_GATEWAY, "Failed to fetch block");
        }
    };

    if height > tip {
        return error_response(StatusCode::NOT_FOUND, "Block not found");
    }

    let _permit = match state.render_semaphore.try_acquire() {
        Ok(permit) => permit,
        Err(_) => {
            let mut headers = HeaderMap::new();
            headers.insert("cache-control", HeaderValue::from_static("no-store"));
            headers.insert("retry-after", HeaderValue::from_static("2"));
            return (
                StatusCode::TOO_MANY_REQUESTS,
                headers,
                Bytes::from_static(b"Too many requests"),
            );
        }
    };

    if let Some(cached) = state.png_cache.lock().await.get(height) {
        return png_ok_response(cached);
    }

    let block = match get_block(&state, height).await {
        Ok(b) => b,
        Err(e) => {
            tracing::error!("Failed to fetch block {height}: {e}");
            return error_response(StatusCode::BAD_GATEWAY, "Failed to fetch block");
        }
    };

    let png = match tokio::task::spawn_blocking(move || bitmap_renderer::render_bitmap(&block)).await
    {
        Ok(bytes) => Bytes::from(bytes),
        Err(e) => {
            tracing::error!("Render task panicked for block {height}: {e}");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "Failed to render bitmap");
        }
    };

    state.png_cache.lock().await.insert(height, png.clone());

    png_ok_response(png)
}

fn build_app(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/{filename}", axum::routing::get(handle_bitmap))
        .layer(
            tower_http::trace::TraceLayer::new_for_http()
                .make_span_with(
                    tower_http::trace::DefaultMakeSpan::new().level(tracing::Level::INFO),
                )
                .on_response(
                    tower_http::trace::DefaultOnResponse::new().level(tracing::Level::INFO),
                ),
        )
        .with_state(state)
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let rpc_url = std::env::var("BTC_RPC_URL").unwrap_or_else(|_| "http://localhost:8332".into());
    let rpc_user = std::env::var("BTC_RPC_USER").unwrap_or_else(|_| "bitcoin".into());
    let rpc_pass = std::env::var("BTC_RPC_PASS").unwrap_or_else(|_| "bitcoin".into());
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(3080);

    let state = Arc::new(AppState::new(rpc_url, rpc_user, rpc_pass));
    let app = build_app(state);

    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("bitmap-renderer listening on {addr}");
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn canonical_height_accepts_only_exact_png_format() {
        assert_eq!(parse_canonical_height("0.png"), Some(0));
        assert_eq!(parse_canonical_height("2.png"), Some(2));
        assert_eq!(parse_canonical_height("800000.png"), Some(800000));

        // Cache-busting / non-canonical variants must be rejected
        assert_eq!(parse_canonical_height("0800000.png"), None);
        assert_eq!(parse_canonical_height("00.png"), None);
        assert_eq!(parse_canonical_height("+800000.png"), None);
        assert_eq!(parse_canonical_height("800000.png.png"), None);
        assert_eq!(parse_canonical_height("800000"), None);
        assert_eq!(parse_canonical_height("-1.png"), None);
        assert_eq!(parse_canonical_height(".png"), None);
        assert_eq!(parse_canonical_height("abc.png"), None);
        assert_eq!(parse_canonical_height("800000.PNG"), None);
    }

    #[test]
    fn lru_cache_evicts_least_recently_used_entry() {
        let mut cache = PngLruCache::new(2);
        cache.insert(1, Bytes::from_static(b"one"));
        cache.insert(2, Bytes::from_static(b"two"));

        // Touch key 1 so key 2 becomes LRU
        assert_eq!(cache.get(1), Some(Bytes::from_static(b"one")));

        // Inserting key 3 should evict key 2, keeping 1 and 3
        cache.insert(3, Bytes::from_static(b"three"));
        assert_eq!(cache.get(2), None);
        assert_eq!(cache.get(1), Some(Bytes::from_static(b"one")));
        assert_eq!(cache.get(3), Some(Bytes::from_static(b"three")));
    }

    struct MockRpcCounts {
        block_count_calls: AtomicUsize,
        block_hash_calls: AtomicUsize,
        block_calls: AtomicUsize,
    }

    async fn spawn_mock_rpc(tip: u64) -> (String, Arc<MockRpcCounts>) {
        let counts = Arc::new(MockRpcCounts {
            block_count_calls: AtomicUsize::new(0),
            block_hash_calls: AtomicUsize::new(0),
            block_calls: AtomicUsize::new(0),
        });
        let counts_clone = Arc::clone(&counts);

        let rpc_app = Router::new().route(
            "/",
            axum::routing::post(move |Json(payload): Json<serde_json::Value>| {
                let counts = Arc::clone(&counts_clone);
                async move {
                    let method = payload["method"].as_str().unwrap_or("");
                    match method {
                        "getblockcount" => {
                            counts.block_count_calls.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!({ "result": tip, "error": null }))
                        }
                        "getblockhash" => {
                            counts.block_hash_calls.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!({
                                "result": "0000000000000000000000000000000000000000000000000000000000000002",
                                "error": null
                            }))
                        }
                        "getblock" => {
                            counts.block_calls.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!({
                                "result": {
                                    "tx": [{ "vout": [{ "value": 50.0 }] }]
                                },
                                "error": null
                            }))
                        }
                        _ => Json(serde_json::json!({ "result": null, "error": "unknown" })),
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, rpc_app).await.unwrap();
        });
        (format!("http://{addr}/"), counts)
    }

    async fn spawn_renderer(state: Arc<AppState>) -> String {
        let app = build_app(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn route_canonicalization_tip_check_caching_and_rate_limit() {
        let (rpc_url, counts) = spawn_mock_rpc(850_000).await;
        let state = Arc::new(AppState::new(rpc_url, "u".into(), "p".into()));
        let base_url = spawn_renderer(Arc::clone(&state)).await;
        let client = Client::new();

        // 1. Non-canonical aliases are rejected with 400 before touching RPC
        for bad in ["0800000.png", "+800000.png", "800000.png.png", "800000"] {
            let resp = client.get(format!("{base_url}/{bad}")).send().await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "path {bad}");
            assert_eq!(resp.headers()["cache-control"], "no-store");
        }
        assert_eq!(counts.block_count_calls.load(Ordering::SeqCst), 0);

        // 2. Height above cached tip returns 404 without calling getblockhash/getblock
        let resp = client.get(format!("{base_url}/850001.png")).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(resp.headers()["cache-control"], "no-store");
        assert_eq!(counts.block_count_calls.load(Ordering::SeqCst), 1);
        assert_eq!(counts.block_hash_calls.load(Ordering::SeqCst), 0);
        assert_eq!(counts.block_calls.load(Ordering::SeqCst), 0);

        // Second check above tip uses cached tip (no extra getblockcount call)
        let resp = client.get(format!("{base_url}/999999.png")).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(counts.block_count_calls.load(Ordering::SeqCst), 1);

        // 3. Valid canonical height renders PNG and caches it in LRU
        let resp = client.get(format!("{base_url}/2.png")).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["content-type"], "image/png");
        assert_eq!(
            resp.headers()["cache-control"],
            "public, max-age=31536000, immutable"
        );
        let png1 = resp.bytes().await.unwrap();
        assert!(png1.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(counts.block_hash_calls.load(Ordering::SeqCst), 1);
        assert_eq!(counts.block_calls.load(Ordering::SeqCst), 1);

        // Second request for 2.png hits LRU cache (no extra RPC calls)
        let resp2 = client.get(format!("{base_url}/2.png")).send().await.unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        assert_eq!(resp2.bytes().await.unwrap(), png1);
        assert_eq!(counts.block_hash_calls.load(Ordering::SeqCst), 1);
        assert_eq!(counts.block_calls.load(Ordering::SeqCst), 1);

        // 4. Exhausting all 4 semaphore permits causes 429 + Retry-After: 2 for uncached height
        let held = state
            .render_semaphore
            .clone()
            .acquire_many_owned(MAX_CONCURRENT_RENDERS as u32)
            .await
            .unwrap();
        let resp_429 = client.get(format!("{base_url}/3.png")).send().await.unwrap();
        assert_eq!(resp_429.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(resp_429.headers()["retry-after"], "2");
        assert_eq!(resp_429.headers()["cache-control"], "no-store");

        // Cached height still serves 200 OK even when render semaphore is saturated
        let resp_cached = client.get(format!("{base_url}/2.png")).send().await.unwrap();
        assert_eq!(resp_cached.status(), StatusCode::OK);
        drop(held);
    }

    #[tokio::test]
    async fn rpc_errors_never_leak_internal_url_or_details() {
        let state = Arc::new(AppState::new(
            "http://127.0.0.1:1/secret-internal-rpc-endpoint".into(),
            "secret-user".into(),
            "secret-pass".into(),
        ));
        let base_url = spawn_renderer(state).await;
        let client = Client::new();

        let resp = client.get(format!("{base_url}/100.png")).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(resp.headers()["cache-control"], "no-store");
        let body = resp.text().await.unwrap();
        assert_eq!(body, "Failed to fetch block");
        assert!(!body.contains("127.0.0.1"));
        assert!(!body.contains("secret-internal-rpc-endpoint"));
        assert!(!body.contains("secret-user"));
        assert!(!body.contains("secret-pass"));
    }
}
