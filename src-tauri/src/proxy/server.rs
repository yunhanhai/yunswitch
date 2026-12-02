//! HTTP代理服务器
//!
//! 基于Axum的HTTP服务器，处理代理请求
//!
//! Uses a manual hyper HTTP/1.1 accept loop with `preserve_header_case(true)` so
//! that the original header-name casing from the CLI client is captured in a
//! `HeaderCaseMap` extension.  This map is later forwarded to the upstream via
//! the hyper-based HTTP client, producing wire-level header casing identical to
//! a direct (non-proxied) CLI request.

use super::{
    diagnostics::Diagnostics,
    failover_switch::FailoverSwitchManager,
    handlers,
    log_codes::srv as log_srv,
    provider_router::ProviderRouter,
    providers::{codex_chat_history::CodexChatHistoryStore, gemini_shadow::GeminiShadowStore},
    types::*,
    ProxyError,
};
use crate::database::Database;
use axum::{
    extract::DefaultBodyLimit,
    routing::{any, get, post},
    Router,
};
use hyper_util::rt::TokioIo;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::{oneshot, RwLock};
use tokio::task::{JoinHandle, JoinSet};

#[cfg(test)]
mod diagnostics_tests;
#[cfg(test)]
mod proxy_evidence_tests;

/// 代理服务器状态（共享）
#[derive(Clone)]
pub struct ProxyState {
    pub db: Arc<Database>,
    pub(crate) diagnostics: Arc<Diagnostics>,
    pub config: Arc<RwLock<ProxyConfig>>,
    pub status: Arc<RwLock<ProxyStatus>>,
    pub start_time: Arc<RwLock<Option<std::time::Instant>>>,
    /// 每个应用类型当前使用的 provider (app_type -> (provider_id, provider_name))
    pub current_providers: Arc<RwLock<std::collections::HashMap<String, (String, String)>>>,
    /// 共享的 ProviderRouter（持有熔断器状态，跨请求保持）
    pub provider_router: Arc<ProviderRouter>,
    /// Gemini Native shadow state，用于 thoughtSignature / tool call 回放
    pub gemini_shadow: Arc<GeminiShadowStore>,
    /// Codex Chat bridge history，用于恢复 previous_response_id 指向的 tool call
    pub codex_chat_history: Arc<CodexChatHistoryStore>,
    /// AppHandle，用于发射事件和更新托盘菜单
    pub app_handle: Option<tauri::AppHandle>,
    /// 故障转移切换管理器
    pub failover_manager: Arc<FailoverSwitchManager>,
}

/// 代理HTTP服务器
pub struct ProxyServer {
    config: ProxyConfig,
    state: ProxyState,
    shutdown_tx: Arc<RwLock<Option<oneshot::Sender<()>>>>,
    /// 服务器任务句柄，用于等待服务器实际关闭
    server_handle: Arc<RwLock<Option<JoinHandle<()>>>>,
}

/// Mark a connection accepted from the loopback interface using its TCP peer.
#[derive(Clone, Copy)]
pub(super) struct LoopbackPeer(pub u16);

impl ProxyServer {
    pub fn new(
        config: ProxyConfig,
        db: Arc<Database>,
        app_handle: Option<tauri::AppHandle>,
    ) -> Self {
        // 创建共享的 ProviderRouter（熔断器状态将跨所有请求保持）
        let provider_router = Arc::new(ProviderRouter::new(db.clone()));
        // 创建故障转移切换管理器
        let failover_manager = Arc::new(FailoverSwitchManager::new(db.clone()));

        let state = ProxyState {
            db,
            diagnostics: Arc::new(Diagnostics::default()),
            config: Arc::new(RwLock::new(config.clone())),
            status: Arc::new(RwLock::new(ProxyStatus::default())),
            start_time: Arc::new(RwLock::new(None)),
            current_providers: Arc::new(RwLock::new(std::collections::HashMap::new())),
            provider_router,
            gemini_shadow: Arc::new(GeminiShadowStore::default()),
            codex_chat_history: Arc::new(CodexChatHistoryStore::default()),
            app_handle,
            failover_manager,
        };

        Self {
            config,
            state,
            shutdown_tx: Arc::new(RwLock::new(None)),
            server_handle: Arc::new(RwLock::new(None)),
        }
    }

    pub async fn start(&self) -> Result<ProxyServerInfo, ProxyError> {
        // 检查是否已在运行
        if self.shutdown_tx.read().await.is_some() {
            return Err(ProxyError::AlreadyRunning);
        }

        let addr: SocketAddr =
            format!("{}:{}", self.config.listen_address, self.config.listen_port)
                .parse()
                .map_err(|e| ProxyError::BindFailed(format!("无效的地址: {e}")))?;

        // 创建关闭通道
        let (shutdown_tx, shutdown_rx) = oneshot::channel();

        // 构建路由
        let app = self.build_router();

        // 绑定监听器
        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .map_err(|e| ProxyError::BindFailed(e.to_string()))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| ProxyError::BindFailed(e.to_string()))?;
        let actual_port = local_addr.port();
        self.state.diagnostics.start();

        log::info!("[{}] 代理服务器启动于 {local_addr}", log_srv::STARTED);

        // 更新全局代理端口，用于系统代理检测
        crate::proxy::http_client::set_proxy_port(actual_port);

        // 保存关闭句柄
        *self.shutdown_tx.write().await = Some(shutdown_tx);

        // 更新状态
        let mut status = self.state.status.write().await;
        status.running = true;
        status.address = self.config.listen_address.clone();
        status.port = actual_port;
        drop(status);

        // 记录启动时间
        *self.state.start_time.write().await = Some(std::time::Instant::now());

        // 启动服务器 — 使用手动 hyper HTTP/1.1 accept loop
        // 开启 preserve_header_case 以捕获客户端请求头的原始大小写
        let state = self.state.clone();
        let handle = tokio::spawn(async move {
            let mut shutdown_rx = shutdown_rx;
            // The listener owns its connections. Detached keep-alive tasks must
            // not survive a stop/restart and keep serving the previous state.
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    _ = &mut shutdown_rx => {
                        break;
                    }
                    Some(result) = connections.join_next(), if !connections.is_empty() => {
                        if let Err(error) = result {
                            log::debug!("[{SRV}] connection task ended: {error}", SRV = log_srv::CONN_ERR);
                        }
                    }
                    result = listener.accept() => {
                        let (stream, remote_addr) = match result {
                            Ok(v) => v,
                            Err(e) => {
                                log::error!("[{SRV}] accept 失败: {e}", SRV = log_srv::ACCEPT_ERR);
                                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                continue;
                            }
                        };
                        let loopback = remote_addr.ip().to_canonical().is_loopback();

                        let app = app.clone();
                        connections.spawn(async move {
                            // Peek raw TCP bytes to capture original header casing
                            // before hyper parses (and lowercases) the header names.
                            let original_cases = {
                                let mut peek_buf = vec![0u8; 8192];
                                match stream.peek(&mut peek_buf).await {
                                    Ok(n) => {
                                        let cases = super::hyper_client::OriginalHeaderCases::from_raw_bytes(&peek_buf[..n]);
                                        log::debug!(
                                            "[ProxyServer] Peeked {} bytes, captured {} header casings",
                                            n, cases.cases.len()
                                        );
                                        cases
                                    }
                                    Err(e) => {
                                        log::debug!("[ProxyServer] peek failed (non-fatal): {e}");
                                        super::hyper_client::OriginalHeaderCases::default()
                                    }
                                }
                            };

                            // service_fn 将 axum Router（tower::Service）桥接到 hyper
                            let service = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                                let mut router = app.clone();
                                let cases = original_cases.clone();
                                async move {
                                    // 将 hyper::body::Incoming 转为 axum::body::Body，保留 extensions
                                    let (mut parts, body) = req.into_parts();

                                    // Insert our own header case map alongside hyper's internal one
                                    parts.extensions.insert(cases);
                                    if loopback {
                                        parts.extensions.insert(LoopbackPeer(actual_port));
                                    }

                                    let body = axum::body::Body::new(body);
                                    let axum_req = http::Request::from_parts(parts, body);
                                    <Router as tower::Service<http::Request<axum::body::Body>>>::call(&mut router, axum_req).await
                                }
                            });

                            if let Err(e) = hyper::server::conn::http1::Builder::new()
                                .preserve_header_case(true)
                                .serve_connection(TokioIo::new(stream), service)
                                .await
                            {
                                // Connection reset / broken pipe 等在代理场景下很常见，debug 级别
                                log::debug!("[{SRV}] connection error: {e}", SRV = log_srv::CONN_ERR);
                            }
                        });
                    }
                }
            }

            // Include clients blocked in the initial peek as well as active
            // HTTP connections; stop() waits until their sockets are released.
            drop(listener);
            state.diagnostics.stop();
            connections.shutdown().await;

            // 服务器停止后更新状态
            state.status.write().await.running = false;
            *state.start_time.write().await = None;
        });

        // 保存服务器任务句柄
        *self.server_handle.write().await = Some(handle);

        Ok(ProxyServerInfo {
            address: self.config.listen_address.clone(),
            port: actual_port,
            started_at: chrono::Utc::now().to_rfc3339(),
        })
    }

    pub async fn stop(&self) -> Result<(), ProxyError> {
        // 1. 发送关闭信号
        if let Some(tx) = self.shutdown_tx.write().await.take() {
            self.state.diagnostics.stop();
            let _ = tx.send(());
        } else {
            return Err(ProxyError::NotRunning);
        }

        // 2. 等待服务器任务结束（带 5 秒超时保护）
        if let Some(mut handle) = self.server_handle.write().await.take() {
            match tokio::time::timeout(std::time::Duration::from_secs(5), &mut handle).await {
                Ok(Ok(())) => {
                    log::info!("[{}] 代理服务器已完全停止", log_srv::STOPPED);
                    Ok(())
                }
                Ok(Err(e)) => {
                    log::warn!("[{}] 代理服务器任务异常终止: {e}", log_srv::TASK_ERROR);
                    Err(ProxyError::StopFailed(e.to_string()))
                }
                Err(_) => {
                    // Dropping a JoinHandle detaches it. Abort the owner so its
                    // JoinSet also cancels every connection if shutdown stalls.
                    handle.abort();
                    let _ = handle.await;
                    self.state.status.write().await.running = false;
                    *self.state.start_time.write().await = None;
                    log::warn!(
                        "[{}] 代理服务器停止超时（5秒），强制继续",
                        log_srv::STOP_TIMEOUT
                    );
                    Err(ProxyError::StopTimeout)
                }
            }
        } else {
            Ok(())
        }
    }

    pub(crate) fn diagnostics(&self) -> Arc<Diagnostics> {
        self.state.diagnostics.clone()
    }

    pub async fn get_status(&self) -> ProxyStatus {
        let mut status = self.state.status.read().await.clone();
        self.state.diagnostics.apply_status(&mut status);

        // 计算运行时间
        if let Some(start) = *self.state.start_time.read().await {
            status.uptime_seconds = start.elapsed().as_secs();
        }

        // 从 current_providers HashMap 获取每个应用类型当前正在使用的 provider
        let current_providers = self.state.current_providers.read().await;
        status.active_targets = current_providers
            .iter()
            .map(|(app_type, (provider_id, provider_name))| ActiveTarget {
                app_type: app_type.clone(),
                provider_id: provider_id.clone(),
                provider_name: provider_name.clone(),
            })
            .collect();

        status
    }

    pub(crate) async fn rate_limit_waits_for_ui(&self) -> Vec<RateLimitWaiting> {
        self.state
            .status
            .read()
            .await
            .active_rate_limit_waits
            .values()
            .cloned()
            .collect()
    }

    /// 更新某个应用类型当前“目标供应商”（用于 UI 展示 active_targets）
    ///
    /// 注意：这不代表该供应商一定已经处理过请求，而是用于“热切换/启用故障转移立即切 P1”
    /// 等场景下，让 UI 能立刻反映最新目标。
    pub async fn set_active_target(&self, app_type: &str, provider_id: &str, provider_name: &str) {
        let mut current_providers = self.state.current_providers.write().await;
        current_providers.insert(
            app_type.to_string(),
            (provider_id.to_string(), provider_name.to_string()),
        );
    }

    fn build_router(&self) -> Router {
        Router::new()
            // 健康检查
            .route("/health", get(handlers::health_check))
            .route("/status", get(handlers::get_status))
            // Claude API (支持带前缀和不带前缀两种格式)
            .route("/v1/messages", post(handlers::handle_messages))
            .route("/claude/v1/messages", post(handlers::handle_messages))
            // Claude Desktop 3P 本地 gateway（独立 provider namespace）
            .route(
                "/claude-desktop/v1/models",
                get(handlers::handle_claude_desktop_models),
            )
            .route(
                "/claude-desktop/v1/messages",
                post(handlers::handle_claude_desktop_messages),
            )
            // OpenAI Chat Completions API (Codex CLI，支持带前缀和不带前缀)
            .route("/chat/completions", post(handlers::handle_chat_completions))
            .route(
                "/v1/chat/completions",
                post(handlers::handle_chat_completions),
            )
            .route(
                "/v1/v1/chat/completions",
                post(handlers::handle_chat_completions),
            )
            .route(
                "/codex/v1/chat/completions",
                post(handlers::handle_chat_completions),
            )
            // OpenAI Models API (Codex CLI reachability check)
            .route("/models", get(handlers::handle_models))
            .route("/v1/models", get(handlers::handle_models))
            // OpenAI Responses API (Codex CLI，支持带前缀和不带前缀)
            .route("/responses", post(handlers::handle_responses))
            .route("/v1/responses", post(handlers::handle_responses))
            .route("/v1/v1/responses", post(handlers::handle_responses))
            .route("/codex/v1/responses", post(handlers::handle_responses))
            // Grok Build uses the Responses protocol but has an independent
            // provider namespace and failover queue.
            .route(
                "/grokbuild/v1/responses",
                post(handlers::handle_grokbuild_responses),
            )
            // OpenAI Responses Compact API (Codex CLI 远程压缩，透传)
            .route(
                "/responses/compact",
                post(handlers::handle_responses_compact),
            )
            .route(
                "/v1/responses/compact",
                post(handlers::handle_responses_compact),
            )
            .route(
                "/v1/v1/responses/compact",
                post(handlers::handle_responses_compact),
            )
            .route(
                "/codex/v1/responses/compact",
                post(handlers::handle_responses_compact),
            )
            .route(
                "/grokbuild/v1/responses/compact",
                post(handlers::handle_grokbuild_responses_compact),
            )
            // Codex standalone Alpha Search API. All local aliases normalize to
            // the selected provider's canonical sibling `/alpha/search` route.
            .route("/alpha/search", post(handlers::handle_alpha_search))
            .route("/v1/alpha/search", post(handlers::handle_alpha_search))
            .route("/v1/v1/alpha/search", post(handlers::handle_alpha_search))
            .route(
                "/codex/v1/alpha/search",
                post(handlers::handle_alpha_search),
            )
            // Gemini API (支持带前缀和不带前缀)
            //
            // 用 `any(..)` 覆盖所有 HTTP 方法：除了 POST `:generateContent` /
            // `:streamGenerateContent` / `:countTokens` 之外，Gemini SDK / CLI 还会发
            // GET `/models`、GET `/models/<id>` 等只读端点。如果只挂 POST，这些 GET
            // 请求会在路由层 404，绕过本地代理的统计、整流和故障转移。
            .route("/v1beta/*path", any(handlers::handle_gemini))
            .route("/gemini/v1beta/*path", any(handlers::handle_gemini))
            // Gemini 的 GA 版本也叫 /v1，给原 SDK 留一条出口
            .route("/gemini/v1/*path", any(handlers::handle_gemini))
            // 提高默认请求体大小限制（避免 413 Payload Too Large）
            .layer(DefaultBodyLimit::max(200 * 1024 * 1024))
            .with_state(self.state.clone())
    }

    /// 在不重启服务的情况下更新运行时配置
    pub async fn apply_runtime_config(&self, config: &ProxyConfig) {
        *self.state.config.write().await = config.clone();
    }

    /// 热更新熔断器配置
    ///
    /// 将新配置应用到所有已创建的熔断器实例
    pub async fn update_circuit_breaker_configs(
        &self,
        config: super::circuit_breaker::CircuitBreakerConfig,
    ) {
        self.state.provider_router.update_all_configs(config).await;
    }

    pub async fn update_circuit_breaker_config_for_app(
        &self,
        app_type: &str,
        config: super::circuit_breaker::CircuitBreakerConfig,
    ) {
        self.state
            .provider_router
            .update_app_configs(app_type, config)
            .await;
    }

    /// 重置指定 Provider 的熔断器
    pub async fn reset_provider_circuit_breaker(&self, provider_id: &str, app_type: &str) {
        self.state
            .provider_router
            .reset_provider_breaker(provider_id, app_type)
            .await;
    }

    /// 读取运行中熔断器的实时统计（含恢复倒计时与致命标记）。
    ///
    /// 返回 `None` 表示该 provider 从未在本进程内创建过熔断器实例
    /// （典型：刚启动、还没有任何请求打到它）。
    pub async fn get_provider_circuit_breaker_stats(
        &self,
        provider_id: &str,
        app_type: &str,
    ) -> Option<super::circuit_breaker::CircuitBreakerStats> {
        self.state
            .provider_router
            .get_circuit_breaker_stats(provider_id, app_type)
            .await
    }

    /// 当前处于限流冷却中的 provider 列表（按 app 过滤）
    pub async fn rate_limit_cooldowns_for_app(
        &self,
        app_type: &str,
    ) -> Vec<super::rate_limit::CooldownSnapshot> {
        self.state
            .provider_router
            .rate_limit_cooldown_snapshots()
            .await
            .into_iter()
            .filter(|snapshot| snapshot.app_type == app_type)
            .collect()
    }

    /// 单个 provider 的剩余限流冷却秒数（O(1) 点查，供健康轮询使用）
    pub async fn rate_limit_cooldown_secs(&self, provider_id: &str, app_type: &str) -> u64 {
        self.state
            .provider_router
            .rate_limit_cooldown_secs(provider_id, app_type)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{Provider, ProviderMeta};
    use axum::http::{header, HeaderMap, StatusCode};
    use serde_json::{json, Value};
    use tokio::sync::Mutex;

    #[derive(Debug)]
    struct CapturedRequest {
        path_and_query: String,
        authorization: Option<String>,
        body: Value,
    }

    async fn read_keep_alive_status(stream: &mut tokio::net::TcpStream) -> Value {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        stream
            .write_all(b"GET /status HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n")
            .await
            .expect("write status request");
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            assert!(headers.len() < 8192, "bounded response headers");
            headers.push(stream.read_u8().await.expect("response header"));
        }
        let headers = String::from_utf8(headers).expect("HTTP headers");
        assert!(headers.starts_with("HTTP/1.1 200"));
        let length = headers
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().expect("content length"))
            })
            .expect("JSON content length");
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.expect("response body");
        serde_json::from_slice(&body).expect("status JSON")
    }

    #[tokio::test]
    async fn stopped_proxy_closes_keep_alive_connections_before_restart() {
        use tokio::io::AsyncReadExt;
        use tokio::time::{timeout, Duration};

        let db = Arc::new(Database::memory().expect("memory database"));
        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                ..ProxyConfig::default()
            },
            db.clone(),
            None,
        );
        let info = proxy.start().await.expect("start old proxy");
        let mut old_connection = tokio::net::TcpStream::connect(("127.0.0.1", info.port))
            .await
            .expect("old keep-alive connection");
        let status = timeout(
            Duration::from_secs(3),
            read_keep_alive_status(&mut old_connection),
        )
        .await
        .expect("initial status completes");
        assert_eq!(status["running"], true);

        proxy.stop().await.expect("stop old proxy");
        let replacement = ProxyServer::new(
            ProxyConfig {
                listen_port: info.port,
                ..ProxyConfig::default()
            },
            db,
            None,
        );
        replacement.start().await.expect("restart on same port");
        let mut byte = [0];
        let closed = timeout(Duration::from_secs(1), old_connection.read(&mut byte)).await;
        replacement.stop().await.expect("stop replacement proxy");
        assert!(
            matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
            "stopped proxy must close old HTTP connections: {closed:?}"
        );
    }

    #[tokio::test]
    async fn stopped_proxy_closes_connections_waiting_for_request_headers() {
        use tokio::io::AsyncReadExt;
        use tokio::time::{timeout, Duration};

        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                ..ProxyConfig::default()
            },
            Arc::new(Database::memory().expect("memory database")),
            None,
        );
        let info = proxy.start().await.expect("start proxy");
        let mut idle = tokio::net::TcpStream::connect(("127.0.0.1", info.port))
            .await
            .expect("idle connection");
        // A later processed request proves the accept loop ran after idle connected.
        let mut ready = tokio::net::TcpStream::connect(("127.0.0.1", info.port))
            .await
            .expect("status connection");
        timeout(Duration::from_secs(3), read_keep_alive_status(&mut ready))
            .await
            .expect("status request completes");
        proxy.stop().await.expect("stop with pending header read");
        let mut byte = [0];
        let closed = timeout(Duration::from_secs(1), idle.read(&mut byte)).await;
        assert!(
            matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
            "idle socket survived stop: {closed:?}"
        );
    }

    #[tokio::test]
    async fn alpha_search_routes_forward_to_canonical_upstream() {
        let captured = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
        let mock_app = Router::new().route(
            "/v1/alpha/search",
            post({
                let captured = captured.clone();
                move |request: axum::extract::Request| {
                    let captured = captured.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = axum::body::to_bytes(body, 1024 * 1024)
                            .await
                            .expect("read mock request body");
                        captured.lock().await.push(CapturedRequest {
                            path_and_query: parts
                                .uri
                                .path_and_query()
                                .map(|value| value.as_str().to_string())
                                .unwrap_or_else(|| parts.uri.path().to_string()),
                            authorization: parts
                                .headers
                                .get(header::AUTHORIZATION)
                                .and_then(|value| value.to_str().ok())
                                .map(ToString::to_string),
                            body: serde_json::from_slice(&body).expect("parse mock request body"),
                        });

                        let mut headers = HeaderMap::new();
                        headers.insert(
                            header::CONTENT_TYPE,
                            "application/json".parse().expect("content type"),
                        );
                        headers.insert(
                            "x-upstream-request-id",
                            "search-1".parse().expect("request id"),
                        );
                        (
                            StatusCode::ACCEPTED,
                            headers,
                            r#"{"encrypted_output":"ciphertext"}"#,
                        )
                    }
                }
            }),
        );
        let mock_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind mock upstream");
        let mock_addr = mock_listener.local_addr().expect("mock upstream address");
        let mock_handle = tokio::spawn(async move {
            axum::serve(mock_listener, mock_app)
                .await
                .expect("serve mock upstream");
        });

        let db = Arc::new(Database::memory().expect("memory database"));
        let provider = Provider::with_id(
            "alpha-search-upstream".to_string(),
            "Alpha Search Upstream".to_string(),
            json!({
                "base_url": format!("http://{mock_addr}/v1"),
                "auth": {"OPENAI_API_KEY": "upstream-secret"}
            }),
            None,
        );
        db.save_provider("codex", &provider)
            .expect("save test provider");
        db.set_current_provider("codex", &provider.id)
            .expect("select test provider");

        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                enable_logging: false,
                non_streaming_timeout: 10,
                ..ProxyConfig::default()
            },
            db.clone(),
            None,
        );
        let proxy_info = proxy.start().await.expect("start test proxy");
        let client = reqwest::Client::new();
        let aliases = [
            "/alpha/search",
            "/v1/alpha/search",
            "/v1/v1/alpha/search",
            "/codex/v1/alpha/search",
        ];

        for (index, path) in aliases.iter().enumerate() {
            let response = client
                .post(format!(
                    "http://127.0.0.1:{}{}?client_version=0.144.6",
                    proxy_info.port, path
                ))
                .header(header::AUTHORIZATION, "Bearer client-secret")
                .json(&json!({
                    "id": format!("search-{index}"),
                    "model": "gpt-5.6-sol",
                    "commands": {"search_query": [{"q": "test"}]}
                }))
                .send()
                .await
                .expect("send alpha search request");

            assert_eq!(response.status(), StatusCode::ACCEPTED, "alias {path}");
            assert_eq!(
                response
                    .headers()
                    .get("x-upstream-request-id")
                    .and_then(|value| value.to_str().ok()),
                Some("search-1"),
                "alias {path}"
            );
            assert_eq!(
                response.text().await.expect("read proxy response"),
                r#"{"encrypted_output":"ciphertext"}"#,
                "alias {path}"
            );
        }

        // Full-URL providers were the known flaw in the original PR: without a
        // sibling-endpoint rewrite, this request would be posted back to
        // `/v1/responses` instead of `/v1/alpha/search`.
        let mut full_url_provider = Provider::with_id(
            "alpha-search-full-url".to_string(),
            "Alpha Search Full URL".to_string(),
            json!({
                "base_url": format!("http://{mock_addr}/v1/responses?api-version=test"),
                "auth": {"OPENAI_API_KEY": "full-url-secret"}
            }),
            None,
        );
        full_url_provider.meta = Some(ProviderMeta {
            is_full_url: Some(true),
            ..ProviderMeta::default()
        });
        db.save_provider("codex", &full_url_provider)
            .expect("save full URL provider");
        db.set_current_provider("codex", &full_url_provider.id)
            .expect("select full URL provider");

        let response = client
            .post(format!(
                "http://127.0.0.1:{}/v1/alpha/search?client_version=0.144.6",
                proxy_info.port
            ))
            .header(header::AUTHORIZATION, "Bearer client-secret")
            .json(&json!({
                "id": "search-full-url",
                "model": "gpt-5.6-sol",
                "commands": {"search_query": [{"q": "full URL"}]}
            }))
            .send()
            .await
            .expect("send full URL alpha search request");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(
            response.text().await.expect("read full URL response"),
            r#"{"encrypted_output":"ciphertext"}"#
        );

        proxy.stop().await.expect("stop test proxy");
        mock_handle.abort();

        let captured = captured.lock().await;
        assert_eq!(captured.len(), aliases.len() + 1);
        for (index, request) in captured.iter().take(aliases.len()).enumerate() {
            assert_eq!(
                request.path_and_query,
                "/v1/alpha/search?client_version=0.144.6"
            );
            assert_eq!(
                request.authorization.as_deref(),
                Some("Bearer upstream-secret")
            );
            assert_eq!(request.body["id"], format!("search-{index}"));
            assert_eq!(request.body["model"], "gpt-5.6-sol");
            assert_eq!(request.body["commands"]["search_query"][0]["q"], "test");
        }

        let full_url_request = captured.last().expect("full URL request captured");
        assert_eq!(
            full_url_request.path_and_query,
            "/v1/alpha/search?api-version=test&client_version=0.144.6"
        );
        assert_eq!(
            full_url_request.authorization.as_deref(),
            Some("Bearer full-url-secret")
        );
        assert_eq!(full_url_request.body["id"], "search-full-url");
        assert_eq!(
            full_url_request.body["commands"]["search_query"][0]["q"],
            "full URL"
        );
    }

    #[tokio::test]
    async fn codex_stream_guard_preserves_final_429_headers_and_recovers_before_output() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let mock_app = Router::new().fallback(move || {
            let counter = counter.clone();
            async move {
                let index = counter.fetch_add(1, Ordering::SeqCst);
                let text = if index < 2 {
                    concat!(
                        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"status\":\"in_progress\",\"output\":[]}}\n\n",
                        "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"id\":\"failed_attempt\",\"status\":\"failed\",\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"private_error\",\"retry_after_seconds\":1}}}\n\n"
                    )
                } else {
                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"successful_attempt\",\"status\":\"completed\",\"output\":[]}}\n\n"
                };
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    text,
                )
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let mock_handle =
            tokio::spawn(async move { axum::serve(listener, mock_app).await.unwrap() });
        let db = Arc::new(Database::memory().unwrap());
        let provider = Provider::with_id(
            "guard-gateway".into(),
            "Guard gateway".into(),
            json!({"base_url":format!("http://{address}/v1"),"auth":{"OPENAI_API_KEY":"fake"}}),
            None,
        );
        db.save_provider("codex", &provider).unwrap();
        db.set_current_provider("codex", &provider.id).unwrap();
        let mut app_config = db.get_proxy_config_for_app("codex").await.unwrap();
        app_config.auto_failover_enabled = false;
        app_config.rate_limit_retry_enabled = false;
        app_config.same_provider_retries = 0;
        db.update_proxy_config_for_app(app_config.clone())
            .await
            .unwrap();
        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                enable_logging: false,
                ..ProxyConfig::default()
            },
            db.clone(),
            None,
        );
        let info = proxy.start().await.unwrap();
        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{}/v1/responses", info.port);
        let body = json!({"model":"fake-model","stream":true,"input":"hello"});
        let first = client.post(&url).json(&body).send().await.unwrap();
        assert_eq!(first.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(first.headers()[header::RETRY_AFTER], "1");
        let error = first.json::<Value>().await.unwrap();
        assert_eq!(error["error"]["type"], "rate_limit_error");
        assert_eq!(error["error"]["retry_after_seconds"], 1);
        assert!(!error.to_string().contains("private_error"));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        app_config.rate_limit_retry_enabled = true;
        app_config.rate_limit_max_wait_secs = 5;
        db.update_proxy_config_for_app(app_config).await.unwrap();
        let recovered = client.post(&url).json(&body).send().await.unwrap();
        assert_eq!(recovered.status(), StatusCode::OK);
        assert!(recovered.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .contains("text/event-stream"));
        let text = recovered.text().await.unwrap();
        assert!(text.contains("successful_attempt"));
        assert!(!text.contains("failed_attempt"));
        assert!(!text.contains("response.failed"));
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        let status = proxy.get_status().await;
        assert_eq!(status.rate_limit_waits_for("codex").count, 1);
        assert_eq!(status.total_requests, 2);
        proxy.stop().await.unwrap();
        mock_handle.abort();
    }

    #[tokio::test]
    async fn cancelled_codex_wait_drops_request_and_clears_waiting_snapshot() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        use tokio::time::{timeout, Duration};
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let upstream = Router::new().fallback(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("retry-after", "3")],
                    r#"{"error":{"code":"rate_limit_exceeded"}}"#,
                )
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let upstream_handle =
            tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let db = Arc::new(Database::memory().unwrap());
        let provider = Provider::with_id(
            "cancel-gateway".into(),
            "Cancel gateway".into(),
            json!({"base_url":format!("http://{address}/v1"),"auth":{"OPENAI_API_KEY":"fake"}}),
            None,
        );
        db.save_provider("codex", &provider).unwrap();
        db.set_current_provider("codex", &provider.id).unwrap();
        let mut config = db.get_proxy_config_for_app("codex").await.unwrap();
        config.rate_limit_retry_enabled = true;
        config.rate_limit_max_wait_secs = 5;
        config.auto_failover_enabled = false;
        db.update_proxy_config_for_app(config).await.unwrap();
        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                enable_logging: false,
                ..ProxyConfig::default()
            },
            db,
            None,
        );
        let info = proxy.start().await.unwrap();
        let body = r#"{"model":"synthetic","stream":true,"input":"cancel"}"#;
        let wire = format!("POST /v1/responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",body.len());
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", info.port))
            .await
            .unwrap();
        stream.write_all(wire.as_bytes()).await.unwrap();
        timeout(Duration::from_secs(3), async {
            loop {
                if proxy.get_status().await.rate_limit_waiting.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("request enters retry wait");
        let diagnostics = proxy.diagnostics();
        let running = serde_json::to_value(diagnostics.snapshot()).unwrap();
        let id = running["active"][0]["id"].as_str().unwrap().to_owned();
        drop(stream);
        let cleared = timeout(Duration::from_millis(800), async {
            loop {
                let status = proxy.get_status().await;
                if status.active_connections == 0 && status.rate_limit_waiting.is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        let trace = serde_json::to_value(diagnostics.detail(&id)).unwrap();
        assert_eq!(trace["current"]["phase"], "cancelled");
        assert_eq!(trace["current"]["reason"], "clientDisconnected");
        let cooldown_after_cancel = proxy
            .state
            .provider_router
            .rate_limit_cooldown_secs(&provider.id, "codex")
            .await;
        tokio::time::sleep(Duration::from_millis(3100)).await;
        let final_status = proxy.get_status().await;
        proxy.stop().await.unwrap();
        upstream_handle.abort();
        assert!(
            cleared.is_ok(),
            "client disconnect left waiting state behind: {final_status:?}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "cancelled request must not retry"
        );
        assert!(
            final_status.last_error.is_none(),
            "cancellation left a wait message in last_error"
        );
        assert!(
            cooldown_after_cancel > 0,
            "cancellation erased a real upstream cooldown"
        );
    }

    #[tokio::test]
    async fn concurrent_codex_success_does_not_clear_another_requests_wait() {
        use tokio::io::AsyncWriteExt;
        use tokio::time::{timeout, Duration};
        let upstream = Router::new().fallback(|axum::Json(body): axum::Json<Value>| async move {
            if body["input"] == "waiting" {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("retry-after", "5")],
                    axum::Json(json!({"error":{"code":"rate_limit_exceeded"}})),
                )
            } else {
                (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    axum::Json(json!({"id":"resp_once","object":"response","status":"completed","output":[]})),
                )
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let upstream_handle =
            tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let db = Arc::new(Database::memory().unwrap());
        let provider = Provider::with_id(
            "concurrent-gateway".into(),
            "Concurrent gateway".into(),
            json!({"base_url":format!("http://{address}/v1"),"auth":{"OPENAI_API_KEY":"fake"}}),
            None,
        );
        db.save_provider("codex", &provider).unwrap();
        db.set_current_provider("codex", &provider.id).unwrap();
        let mut config = db.get_proxy_config_for_app("codex").await.unwrap();
        config.rate_limit_retry_enabled = true;
        config.rate_limit_max_wait_secs = 10;
        config.auto_failover_enabled = false;
        db.update_proxy_config_for_app(config).await.unwrap();
        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                enable_logging: false,
                ..ProxyConfig::default()
            },
            db,
            None,
        );
        let info = proxy.start().await.unwrap();
        let body = r#"{"model":"synthetic","stream":true,"input":"waiting"}"#;
        let mut waiting = tokio::net::TcpStream::connect(("127.0.0.1", info.port))
            .await
            .unwrap();
        waiting.write_all(format!("POST /v1/responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        timeout(Duration::from_secs(2), async {
            while proxy.get_status().await.rate_limit_waiting.is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("first request waits");
        let response = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{}/v1/responses", info.port))
            .json(&json!({"model":"synthetic","input":"success"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.bytes().await.unwrap();
        let status = proxy.get_status().await;
        assert!(
            status.rate_limit_waiting.is_some(),
            "success cleared another request's wait"
        );
        assert_eq!(status.success_requests, 1);
        drop(waiting);
        timeout(Duration::from_secs(1), async {
            while proxy.get_status().await.rate_limit_waiting.is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("cancelled request clears only its wait");
        proxy.stop().await.unwrap();
        upstream_handle.abort();
    }

    #[tokio::test]
    async fn cancelled_codex_half_open_request_releases_probe_for_the_next_request() {
        use tokio::io::AsyncWriteExt;
        use tokio::time::{timeout, Duration};
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let upstream = Router::new().fallback(move |axum::Json(body): axum::Json<Value>| {
            let entered = entered_tx.clone();
            async move {
                if body["input"] == "cancel" {
                    entered.send(()).unwrap();
                    std::future::pending::<()>().await;
                }
                axum::Json(json!({"id":"resp_recovered","object":"response","status":"completed","output":[]}))
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let upstream_handle =
            tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let db = Arc::new(Database::memory().unwrap());
        for id in ["probe-a", "probe-b"] {
            let provider = Provider::with_id(
                id.into(),
                id.into(),
                json!({"base_url":format!("http://{address}/v1"),"auth":{"OPENAI_API_KEY":"fake"}}),
                None,
            );
            db.save_provider("codex", &provider).unwrap();
            db.add_to_failover_queue("codex", id).unwrap();
        }
        db.set_current_provider("codex", "probe-a").unwrap();
        let mut config = db.get_proxy_config_for_app("codex").await.unwrap();
        config.auto_failover_enabled = true;
        config.circuit_failure_threshold = 1;
        config.circuit_timeout_seconds = 0;
        db.update_proxy_config_for_app(config).await.unwrap();
        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                enable_logging: false,
                ..ProxyConfig::default()
            },
            db.clone(),
            None,
        );
        proxy
            .state
            .provider_router
            .record_result(
                "probe-a",
                "codex",
                None,
                false,
                Some("synthetic failure".into()),
            )
            .await
            .unwrap();
        let before = db.get_provider_health("probe-a", "codex").await.unwrap();
        let info = proxy.start().await.unwrap();
        let body = r#"{"model":"synthetic","stream":true,"input":"cancel"}"#;
        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", info.port))
            .await
            .unwrap();
        client.write_all(format!("POST /v1/responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        timeout(Duration::from_secs(2), entered_rx.recv())
            .await
            .expect("upstream receives the probe")
            .unwrap();
        assert_eq!(
            proxy
                .state
                .provider_router
                .get_circuit_breaker_stats("probe-a", "codex")
                .await
                .unwrap()
                .half_open_probes,
            1
        );
        drop(client);
        timeout(Duration::from_secs(1), async {
            loop {
                let status = proxy.get_status().await;
                let stats = proxy
                    .state
                    .provider_router
                    .get_circuit_breaker_stats("probe-a", "codex")
                    .await
                    .unwrap();
                if status.active_connections == 0 && stats.half_open_probes == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("disconnect releases the actual forwarder's probe");
        let after = db.get_provider_health("probe-a", "codex").await.unwrap();
        assert_eq!(after.consecutive_failures, before.consecutive_failures);
        assert_eq!(after.last_failure_at, before.last_failure_at);
        let response = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{}/v1/responses", info.port))
            .json(&json!({"model":"synthetic","input":"recover"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.text().await.unwrap().contains("resp_recovered"));
        assert_eq!(
            proxy.get_status().await.current_provider_id.as_deref(),
            Some("probe-a")
        );
        proxy.stop().await.unwrap();
        upstream_handle.abort();
    }

    // End-to-end runtime check for the Claude→Codex converted-provider shape:
    // a real ProxyServer forwards a Codex Responses request through the real
    // forwarder to a mock Anthropic Messages upstream, and we assert the wire
    // shape the upstream actually receives (path rewrite, version header,
    // credential swap, Anthropic body, no Codex fingerprints).
    #[tokio::test]
    async fn converted_codex_provider_reaches_anthropic_upstream_in_messages_shape() {
        struct CapturedAnthropicRequest {
            path: String,
            authorization: Option<String>,
            anthropic_version: Option<String>,
            accept: Option<String>,
            fingerprint_headers: Vec<String>,
            body: Value,
        }

        let captured = Arc::new(Mutex::new(Vec::<CapturedAnthropicRequest>::new()));
        let mock_app = Router::new().route(
            "/v1/messages",
            post({
                let captured = captured.clone();
                move |request: axum::extract::Request| {
                    let captured = captured.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let body_bytes = axum::body::to_bytes(body, 1024 * 1024)
                            .await
                            .expect("read mock request body");
                        let fingerprint_headers = parts
                            .headers
                            .keys()
                            .map(|name| name.as_str().to_ascii_lowercase())
                            .filter(|name| {
                                matches!(
                                    name.as_str(),
                                    "originator"
                                        | "session_id"
                                        | "x-stainless-lang"
                                        | "openai-beta"
                                        | "x-codex-window-id"
                                )
                            })
                            .collect();
                        captured.lock().await.push(CapturedAnthropicRequest {
                            path: parts.uri.path().to_string(),
                            authorization: parts
                                .headers
                                .get(header::AUTHORIZATION)
                                .and_then(|value| value.to_str().ok())
                                .map(ToString::to_string),
                            anthropic_version: parts
                                .headers
                                .get("anthropic-version")
                                .and_then(|value| value.to_str().ok())
                                .map(ToString::to_string),
                            accept: parts
                                .headers
                                .get(header::ACCEPT)
                                .and_then(|value| value.to_str().ok())
                                .map(ToString::to_string),
                            fingerprint_headers,
                            body: serde_json::from_slice(&body_bytes)
                                .expect("parse mock request body"),
                        });

                        // A minimal valid Anthropic Messages response; the Codex-side
                        // response transform is covered by unit tests, so JSON is fine.
                        let payload = json!({
                            "id": "msg_1",
                            "type": "message",
                            "role": "assistant",
                            "model": "kimi-k2-turbo-preview",
                            "content": [{ "type": "text", "text": "pong" }],
                            "stop_reason": "end_turn",
                            "usage": {
                                "input_tokens": 1,
                                "output_tokens": 1
                            }
                        });
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/json")],
                            serde_json::to_string(&payload).expect("serialize mock response"),
                        )
                    }
                }
            }),
        );
        let mock_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind mock anthropic upstream");
        let mock_addr = mock_listener.local_addr().expect("mock upstream address");
        let mock_handle = tokio::spawn(async move {
            axum::serve(mock_listener, mock_app)
                .await
                .expect("serve mock anthropic upstream");
        });

        let db = Arc::new(Database::memory().expect("memory database"));
        // The exact shape the conversion produces: converted endpoint + key +
        // Anthropic model name in the top-level model, wire_api = "anthropic"
        // in TOML, and meta.apiFormat = "anthropic".
        let provider = Provider::with_id(
            "kimi-codex-converted".to_string(),
            "Kimi (Codex)".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "converted-upstream-key" },
                "config": format!(
                    "model_provider = \"custom\"\n\
                     model = \"kimi-k2-turbo-preview\"\n\
                     model_reasoning_effort = \"high\"\n\
                     disable_response_storage = true\n\n\
                     [model_providers.custom]\n\
                     name = \"Kimi\"\n\
                     base_url = \"http://{mock_addr}\"\n\
                     wire_api = \"anthropic\"\n\
                     requires_openai_auth = true\n"
                ),
                "modelCatalog": { "models": [] }
            }),
            None,
        );
        db.save_provider("codex", &provider)
            .expect("save converted provider");
        db.set_current_provider("codex", &provider.id)
            .expect("select converted provider");

        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                enable_logging: false,
                non_streaming_timeout: 10,
                ..ProxyConfig::default()
            },
            db.clone(),
            None,
        );
        let proxy_info = proxy.start().await.expect("start test proxy");
        let client = reqwest::Client::new();

        // What the Codex CLI sends to cc-switch: a native Responses request.
        let response = client
            .post(format!("http://127.0.0.1:{}/v1/responses", proxy_info.port))
            .header(header::AUTHORIZATION, "Bearer converted-upstream-key")
            .header("originator", "codex_cli_rs")
            .header("x-stainless-lang", "rust")
            .header("anthropic-version", "2023-06-01")
            .json(&json!({
                "model": "kimi-k2-turbo-preview",
                "max_output_tokens": 1024,
                "instructions": "You are a helpful assistant.",
                "input": [
                    { "role": "user", "content": [{ "type": "input_text", "text": "Hello" }] }
                ]
            }))
            .send()
            .await
            .expect("send responses request");

        assert_eq!(response.status(), StatusCode::OK, "proxy round-trip");
        let response_text = response.text().await.expect("read proxied response");
        let response_body: Value =
            serde_json::from_str(&response_text).expect("parse proxied response");
        // The proxy converts the Anthropic reply back into a Responses-shaped
        // body for Codex (object: "response", output[].type = "message" with
        // output_text) — proof the round trip preserves semantics.
        assert_eq!(response_body["object"], "response");
        assert_eq!(response_body["status"], "completed");
        assert_eq!(
            response_body["output"][0]["content"][0]["type"],
            "output_text"
        );
        assert_eq!(response_body["output"][0]["content"][0]["text"], "pong");

        proxy.stop().await.expect("stop test proxy");
        mock_handle.abort();

        let captured = captured.lock().await;
        assert_eq!(captured.len(), 1, "exactly one upstream request");
        let upstream = &captured[0];

        // Path rewritten from Codex's /responses to Anthropic /v1/messages.
        assert_eq!(upstream.path, "/v1/messages");
        // anthropic-version supplied (client's value passes through).
        assert_eq!(upstream.anthropic_version.as_deref(), Some("2023-06-01"));
        // Credential swapped to the provider's stored key via Bearer
        // (meta.apiKeyField unset → default ANTHROPIC_AUTH_TOKEN strategy).
        assert_eq!(
            upstream.authorization.as_deref(),
            Some("Bearer converted-upstream-key")
        );
        // Accept normalized to application/json (Codex sends event-stream).
        assert_eq!(upstream.accept.as_deref(), Some("application/json"));
        // No Codex/OpenAI fingerprint headers leak to the Anthropic gateway.
        assert!(
            upstream.fingerprint_headers.is_empty(),
            "fingerprint headers leaked: {:?}",
            upstream.fingerprint_headers
        );
        // Body is Anthropic Messages shape: max_tokens required, system hoisted
        // from instructions (the cache injector upgrades the string to text
        // blocks with a leading ephemeral cache_control breakpoint), messages
        // rebuilt from input.
        assert_eq!(upstream.body["model"], "kimi-k2-turbo-preview");
        assert_eq!(upstream.body["max_tokens"], 1024);
        assert_eq!(upstream.body["system"][0]["type"], "text");
        assert_eq!(
            upstream.body["system"][0]["text"],
            "You are a helpful assistant."
        );
        assert_eq!(
            upstream.body["system"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(upstream.body["messages"][0]["role"], "user");
        assert_eq!(upstream.body["messages"][0]["content"][0]["type"], "text");
        assert!(upstream.body.get("instructions").is_none());
    }

    // Streaming variant of the round trip: the Codex CLI almost always sends
    // stream:true, so exercise the SSE path end to end — the mock upstream
    // replies with an Anthropic SSE event stream, and the client must receive
    // a Responses SSE stream (response.created → output_text.delta → completed).
    #[tokio::test]
    async fn converted_codex_provider_streams_anthropic_sse_back_as_responses_sse() {
        // A minimal but valid Anthropic SSE stream: message_start, one text
        // block (start/delta/stop), message_delta with stop_reason, message_stop.
        let anthropic_sse: Arc<str> = concat!(
            "event: message_start\n",
            r#"data: {"type":"message_start","message":{"id":"msg_s1","type":"message","role":"assistant","model":"kimi-k2-turbo-preview","content":[],"stop_reason":null,"usage":{"input_tokens":1,"output_tokens":0}}}"#,
            "\n\n",
            "event: content_block_start\n",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            "\n\n",
            "event: content_block_delta\n",
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"stream pong"}}"#,
            "\n\n",
            "event: content_block_stop\n",
            r#"data: {"type":"content_block_stop","index":0}"#,
            "\n\n",
            "event: message_delta\n",
            r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}"#,
            "\n\n",
            "event: message_stop\n",
            r#"data: {"type":"message_stop"}"#,
            "\n\n",
        )
        .into();

        let mock_app = Router::new().route(
            "/v1/messages",
            post(move || {
                let anthropic_sse = anthropic_sse.clone();
                async move {
                    (
                        StatusCode::OK,
                        [
                            (header::CONTENT_TYPE, "text/event-stream"),
                            (header::CACHE_CONTROL, "no-cache"),
                        ],
                        anthropic_sse.to_string(),
                    )
                }
            }),
        );
        let mock_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind mock anthropic upstream");
        let mock_addr = mock_listener.local_addr().expect("mock upstream address");
        let mock_handle = tokio::spawn(async move {
            axum::serve(mock_listener, mock_app)
                .await
                .expect("serve mock anthropic upstream");
        });

        let db = Arc::new(Database::memory().expect("memory database"));
        let provider = Provider::with_id(
            "kimi-codex-converted-streaming".to_string(),
            "Kimi (Codex)".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "converted-upstream-key" },
                "config": format!(
                    "model_provider = \"custom\"\n\
                     model = \"kimi-k2-turbo-preview\"\n\
                     model_reasoning_effort = \"high\"\n\
                     disable_response_storage = true\n\n\
                     [model_providers.custom]\n\
                     name = \"Kimi\"\n\
                     base_url = \"http://{mock_addr}\"\n\
                     wire_api = \"anthropic\"\n\
                     requires_openai_auth = true\n"
                )
            }),
            None,
        );
        db.save_provider("codex", &provider)
            .expect("save converted provider");
        db.set_current_provider("codex", &provider.id)
            .expect("select converted provider");

        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                enable_logging: false,
                non_streaming_timeout: 10,
                ..ProxyConfig::default()
            },
            db.clone(),
            None,
        );
        let proxy_info = proxy.start().await.expect("start test proxy");
        let client = reqwest::Client::new();

        // stream:true in the body is what drives the SSE branch.
        let response = client
            .post(format!("http://127.0.0.1:{}/v1/responses", proxy_info.port))
            .header(header::AUTHORIZATION, "Bearer converted-upstream-key")
            .json(&json!({
                "model": "kimi-k2-turbo-preview",
                "max_output_tokens": 1024,
                "stream": true,
                "input": [
                    { "role": "user", "content": [{ "type": "input_text", "text": "Hello" }] }
                ]
            }))
            .send()
            .await
            .expect("send streaming responses request");

        assert_eq!(response.status(), StatusCode::OK, "streaming round-trip");
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .expect("content type")
            .to_string();
        assert!(
            content_type.contains("text/event-stream"),
            "expected SSE content type, got {content_type}"
        );
        let sse_body = response.text().await.expect("read SSE stream");

        proxy.stop().await.expect("stop test proxy");
        mock_handle.abort();

        // The proxied SSE stream must carry the Responses event lifecycle and
        // the text payload from the Anthropic deltas.
        assert!(sse_body.contains("event: response.created"));
        assert!(sse_body.contains("event: response.output_text.delta"));
        assert!(sse_body.contains("stream pong"));
        assert!(sse_body.contains("event: response.completed"));
    }
    // Direct-mode variant (dual-protocol probe result): the converted provider
    // declares wire_api = "responses" and no anthropic apiFormat, so the proxy
    // must forward a native Responses request to a Responses upstream verbatim —
    // no /v1/messages rewrite, no anthropic-version, no body transform.
    #[tokio::test]
    async fn converted_codex_provider_in_direct_mode_passes_responses_through() {
        #[derive(Debug)]
        struct CapturedDirectRequest {
            path: String,
            authorization: Option<String>,
            anthropic_version: Option<String>,
            body: Value,
        }

        let captured = Arc::new(Mutex::new(Vec::<CapturedDirectRequest>::new()));
        let mock_app = Router::new().route(
            "/v1/responses",
            post({
                let captured = captured.clone();
                move |request: axum::extract::Request| {
                    let captured = captured.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let body_bytes = axum::body::to_bytes(body, 1024 * 1024)
                            .await
                            .expect("read mock request body");
                        captured.lock().await.push(CapturedDirectRequest {
                            path: parts.uri.path().to_string(),
                            authorization: parts
                                .headers
                                .get(header::AUTHORIZATION)
                                .and_then(|value| value.to_str().ok())
                                .map(ToString::to_string),
                            anthropic_version: parts
                                .headers
                                .get("anthropic-version")
                                .and_then(|value| value.to_str().ok())
                                .map(ToString::to_string),
                            body: serde_json::from_slice(&body_bytes)
                                .expect("parse mock request body"),
                        });

                        let payload = json!({
                            "id": "resp_direct_1",
                            "object": "response",
                            "status": "completed",
                            "model": "kimi-k2-turbo-preview",
                            "output": [{
                                "id": "resp_direct_1_msg_0",
                                "type": "message",
                                "status": "completed",
                                "role": "assistant",
                                "content": [{ "type": "output_text", "text": "direct pong", "annotations": [] }]
                            }],
                            "usage": { "input_tokens": 1, "output_tokens": 1, "total_tokens": 2 }
                        });
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/json")],
                            serde_json::to_string(&payload).expect("serialize mock response"),
                        )
                    }
                }
            }),
        );
        let mock_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind mock responses upstream");
        let mock_addr = mock_listener.local_addr().expect("mock upstream address");
        let mock_handle = tokio::spawn(async move {
            axum::serve(mock_listener, mock_app)
                .await
                .expect("serve mock responses upstream");
        });

        let db = Arc::new(Database::memory().expect("memory database"));
        // Exactly what the dual-protocol probe produces: wire_api = "responses"
        // and NO meta.apiFormat, so providerNeedsRouting stays false.
        let provider = Provider::with_id(
            "kimi-codex-direct".to_string(),
            "Kimi (Codex)".to_string(),
            json!({
                "auth": { "OPENAI_API_KEY": "direct-upstream-key" },
                "config": format!(
                    "model_provider = \"custom\"\n\
                     model = \"kimi-k2-turbo-preview\"\n\
                     model_reasoning_effort = \"high\"\n\
                     disable_response_storage = true\n\n\
                     [model_providers.custom]\n\
                     name = \"Kimi\"\n\
                     base_url = \"http://{mock_addr}/v1\"\n\
                     wire_api = \"responses\"\n\
                     requires_openai_auth = true\n"
                )
            }),
            None,
        );
        db.save_provider("codex", &provider)
            .expect("save direct provider");
        db.set_current_provider("codex", &provider.id)
            .expect("select direct provider");

        let proxy = ProxyServer::new(
            ProxyConfig {
                listen_port: 0,
                enable_logging: false,
                non_streaming_timeout: 10,
                ..ProxyConfig::default()
            },
            db.clone(),
            None,
        );
        let proxy_info = proxy.start().await.expect("start test proxy");
        let client = reqwest::Client::new();

        let response = client
            .post(format!("http://127.0.0.1:{}/v1/responses", proxy_info.port))
            .header(header::AUTHORIZATION, "Bearer direct-upstream-key")
            .json(&json!({
                "model": "kimi-k2-turbo-preview",
                "max_output_tokens": 1024,
                "input": [
                    { "role": "user", "content": [{ "type": "input_text", "text": "Hello" }] }
                ]
            }))
            .send()
            .await
            .expect("send direct responses request");

        assert_eq!(response.status(), StatusCode::OK, "direct round-trip");
        let response_body: Value = response.json().await.expect("read proxied response");
        assert_eq!(response_body["object"], "response");
        assert_eq!(
            response_body["output"][0]["content"][0]["text"],
            "direct pong"
        );

        proxy.stop().await.expect("stop test proxy");
        mock_handle.abort();

        let captured = captured.lock().await;
        assert_eq!(captured.len(), 1, "exactly one upstream request");
        let upstream = &captured[0];

        // Direct mode must NOT rewrite to the Anthropic endpoint.
        assert_eq!(upstream.path, "/v1/responses");
        // ...and must NOT inject Anthropic protocol headers.
        assert!(
            upstream.anthropic_version.is_none(),
            "direct mode must not send anthropic-version"
        );
        // Credential still swapped to the provider's stored key.
        assert_eq!(
            upstream.authorization.as_deref(),
            Some("Bearer direct-upstream-key")
        );
        // Body forwarded as Responses shape (not converted to Messages).
        assert_eq!(upstream.body["model"], "kimi-k2-turbo-preview");
        assert!(upstream.body.get("input").is_some());
        assert!(upstream.body.get("messages").is_none());
        assert!(upstream.body.get("max_tokens").is_none());
    }
}
