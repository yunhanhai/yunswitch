//! 请求转发器
//!
//! 负责将请求转发到上游Provider，支持故障转移

use super::hyper_client::{ProxyResponse, MAX_RESPONSE_BODY_BYTES};
use super::{
    body_filter::filter_private_params_with_whitelist,
    codex_response_guard::ReplayPolicy,
    content_encoding::{decompress_body_with_limit, get_content_encoding},
    diagnostics::{
        BudgetSource, BudgetValue, DiagnosticError, ErrorClass, Phase, Reason, RecoveryStopReason,
        RequestBudget, RequestTrace,
    },
    error::*,
    failover_switch::FailoverSwitchManager,
    json_canonical::{canonicalize_value, short_value_hash},
    log_codes::fwd as log_fwd,
    provider_router::ProviderRouter,
    providers::{
        codex_chat_history::CodexChatHistoryStore, gemini_shadow::GeminiShadowStore, get_adapter,
        AuthInfo, AuthStrategy, ProviderAdapter, ProviderType,
    },
    thinking_budget_rectifier::{rectify_thinking_budget, should_rectify_thinking_budget},
    thinking_rectifier::{
        normalize_thinking_type, rectify_anthropic_request, should_rectify_thinking_signature,
    },
    types::{CopilotOptimizerConfig, OptimizerConfig, ProxyStatus, RectifierConfig},
    ProxyError,
};
use crate::commands::{CodexOAuthState, CopilotAuthState, XaiOAuthState};
use crate::proxy::providers::copilot_auth::CopilotAuthManager;
use crate::proxy::providers::xai_oauth_auth::XaiOAuthManager;
use crate::services::provider::proxy_evidence::{ConfigurationProof, Observation};
use crate::{
    app_config::AppType,
    provider::{LocalProxyRequestOverrides, Provider},
};
use bytes::Bytes;
use futures::StreamExt;
use http::Extensions;
use serde_json::Value;
use std::future::{poll_fn, Future};
use std::sync::Arc;
use std::time::Duration;
use tauri::Manager;
use tokio::sync::RwLock;

const PROXY_AUTH_PLACEHOLDER: &str = "PROXY_MANAGED";

fn codex_bearer_access_token(headers: &http::HeaderMap) -> Option<&str> {
    let authorization = headers
        .get(http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .trim();
    let mut parts = authorization.split_whitespace();
    let scheme = parts.next()?;
    let token = parts.next()?;
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(token)
}

fn validate_codex_official_authorization(
    headers: &http::HeaderMap,
    provider: &Provider,
    expected_chatgpt_account_id: Option<&str>,
    managed_session_matches: Option<bool>,
) -> Result<(), ProxyError> {
    let authorization = headers
        .get(http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::trim);
    match authorization {
        None | Some("") => Err(ProxyError::AuthError(
            "Codex 官方登录不可用，请先在 Codex 中完成 ChatGPT 登录".to_string(),
        )),
        Some(value) if value.contains(PROXY_AUTH_PLACEHOLDER) => Err(ProxyError::AuthError(
            "已切换到 OpenAI 官方供应商，请重启 Codex 或新建会话以加载官方登录配置".to_string(),
        )),
        Some(_) => {
            let managed_account_id = provider
                .meta
                .as_ref()
                .and_then(|meta| meta.managed_account_id_for("codex_oauth"))
                .map(|account_id| account_id.trim().to_string())
                .filter(|account_id| !account_id.is_empty());
            if managed_account_id.is_some() {
                let request_account_id = headers
                    .get("chatgpt-account-id")
                    .and_then(|value| value.to_str().ok())
                    .map(str::trim)
                    .filter(|account_id| !account_id.is_empty());
                if request_account_id != expected_chatgpt_account_id
                    || managed_session_matches != Some(true)
                {
                    return Err(ProxyError::AuthError(
                        "当前 Codex 会话未加载所选 ChatGPT 账号，请重启 Codex 或新建会话后重试"
                            .to_string(),
                    ));
                }
            }
            Ok(())
        }
    }
}

pub struct ForwardResult {
    pub response: ProxyResponse,
    pub provider: Provider,
    pub claude_api_format: Option<String>,
    /// 实际发往上游的模型名（路由接管/模型映射后的真值）。
    ///
    /// usage 归因不能依赖 ctx.request_model（映射前的客户端别名）：上游响应
    /// 缺失 model 或回显别名时，接管流量会被记成 claude-* 并按其定价计费。
    pub outbound_model: Option<String>,
    /// 活跃连接 RAII guard：随响应一起流转到 response_processor / handle_claude_transform，
    /// 最终被 move 进流式 body future（或非流式响应作用域），覆盖整个响应生命周期。
    pub(crate) connection_guard: Option<ActiveConnectionGuard>,
    pub(crate) configuration_proof: Option<ConfigurationProof>,
}

pub struct ForwardError {
    pub error: ProxyError,
    pub provider: Option<Provider>,
}

/// 活跃连接 RAII guard
///
/// 构造时把 `ProxyStatus.active_connections` +1；Drop 时在 tokio runtime 上调度
/// 一个异步任务执行 -1，从而支持把 guard move 进流式 body future（stream 自然结束
/// 时 guard 与 future 一起 drop）。
///
/// 设计动机：之前在 `forward_with_retry` 出口处同步 -1，但流式响应的 body 实际
/// 在 `create_logged_passthrough_stream` 内还会继续 yield 字节流，导致 UI 的
/// `active_connections` 计数过早归零。RAII guard 让"减量"由 Rust 类型系统驱动，
/// 不需要每条出口路径都手动调用。
pub(crate) struct ActiveConnectionGuard {
    status: Arc<RwLock<ProxyStatus>>,
}

impl ActiveConnectionGuard {
    pub(crate) async fn acquire(status: Arc<RwLock<ProxyStatus>>) -> Self {
        {
            let mut s = status.write().await;
            s.active_connections = s.active_connections.saturating_add(1);
        }
        Self { status }
    }
}

impl Drop for ActiveConnectionGuard {
    fn drop(&mut self) {
        // Drop 不能 await：把减量操作调度到 tokio runtime
        let status = self.status.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut s = status.write().await;
                s.active_connections = s.active_connections.saturating_sub(1);
            });
        }
        // 没有 runtime 时静默丢失计数（仅 UI 展示用，可接受最终一致性）
    }
}

/// A cancelled sleep drops this guard and removes only its own waiting entry.
struct RateLimitWaitGuard {
    status: Arc<RwLock<ProxyStatus>>,
    id: u64,
    active: bool,
}

impl RateLimitWaitGuard {
    async fn acquire(
        status: Arc<RwLock<ProxyStatus>>,
        waiting: super::types::RateLimitWaiting,
    ) -> Self {
        static NEXT_WAIT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let mut guard = Self {
            status,
            id: NEXT_WAIT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            active: false,
        };
        {
            let mut status = guard.status.write().await;
            status.begin_rate_limit_wait(guard.id, waiting);
            guard.active = true;
        }
        guard
    }

    async fn finish(mut self) {
        let mut status = self.status.write().await;
        status.end_rate_limit_wait(self.id);
        self.active = false;
    }

    async fn extend(&self, total_secs: u64) {
        self.status
            .write()
            .await
            .extend_rate_limit_wait(self.id, total_secs);
    }
}

impl Drop for RateLimitWaitGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let Ok(mut status) = self.status.try_write() {
            status.end_rate_limit_wait(self.id);
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let status = self.status.clone();
            let id = self.id;
            handle.spawn(async move { status.write().await.end_rate_limit_wait(id) });
        }
    }
}

#[derive(Clone)]
pub struct RequestForwarder {
    /// 共享的 ProviderRouter（持有熔断器状态）
    router: Arc<ProviderRouter>,
    status: Arc<RwLock<ProxyStatus>>,
    current_providers: Arc<RwLock<std::collections::HashMap<String, (String, String)>>>,
    gemini_shadow: Arc<GeminiShadowStore>,
    codex_chat_history: Arc<CodexChatHistoryStore>,
    /// 故障转移切换管理器
    failover_manager: Arc<FailoverSwitchManager>,
    /// AppHandle，用于发射事件和更新托盘
    app_handle: Option<tauri::AppHandle>,
    /// 请求开始时的"当前供应商 ID"（用于判断是否需要同步 UI/托盘）
    current_provider_id_at_start: String,
    /// 代理会话 ID（用于 Gemini Native shadow replay）
    session_id: String,
    /// Session ID 是否由客户端提供；生成值不能作为上游缓存身份。
    session_client_provided: bool,
    /// 整流器配置
    rectifier_config: RectifierConfig,
    /// 优化器配置
    optimizer_config: OptimizerConfig,
    /// Copilot 优化器配置
    copilot_optimizer_config: CopilotOptimizerConfig,
    /// 非流式请求超时（秒）
    non_streaming_timeout: std::time::Duration,
    /// 流式请求响应头等待超时（秒）
    streaming_first_byte_timeout: std::time::Duration,
    /// Retained for diagnostics; response delivery uses RequestContext's same value.
    streaming_idle_timeout: u64,
    /// 单个客户端请求最多尝试的 provider 数。
    ///
    /// 由 `AppProxyConfig.max_retries` (UI: "请求失败时的重试次数, 0-10") 派生：
    /// `max_attempts = max_retries + 1`，所以 max_retries=0 表示仅尝试一家、
    /// max_retries=3（默认）表示最多 4 家。loop 同时受 providers.len() 自然限制。
    max_attempts: usize,
    /// 429 限流等待重试开关（per-app 配置）
    rate_limit_retry_enabled: bool,
    /// 429 等待重试的最长等待时间（秒）。超过则不等待、走故障转移。
    rate_limit_max_wait_secs: u64,
    /// 同一 Provider 在响应交付前失败时的额外重试次数（0 = 不重试）。
    ///
    /// 与 `max_attempts` 正交：后者数的是「最多换几家」，这里数的是「同一家再试几次」。
    /// 由 `with_same_provider_retry` 注入并夹到 `MAX_SAME_PROVIDER_RETRIES` 以内。
    same_provider_retries: u32,
    /// 同一 Provider 重试的退避基数（毫秒）：第 n 次等待 base * 2^(n-1)
    same_provider_retry_backoff_ms: u64,
    /// 同一 Provider 重试的单次等待上限（毫秒）
    same_provider_retry_max_backoff_ms: u64,
    /// model alias 索引（alias, provider_id) -> 该渠道的物理模型名。
    ///
    /// 由 `RequestContext::create_forwarder` 在请求入口一次性读入，转发时在内存里查。
    /// `None` 表示该 app 没有 alias 配置（安全阀：行为与引入此功能前完全一致）。
    model_alias_index: Option<super::model_alias::ModelAliasIndex>,
    /// 本请求的 app_type 字符串，用于日志与 alias 解析
    model_alias_app_type: &'static str,
}

impl RequestForwarder {
    /// 预防式 media 降级：发送前对 text-only 模型把图片块替换为标记。
    ///
    /// 受 `enabled && request_media_fallback` 管辖；其中"启发式模型名单预测"
    /// 再受 `request_media_heuristic` 单独管辖（显式声明 text-only 始终生效）。
    /// 返回被替换的图片块数量（0 = 未触发或开关关闭）。
    fn apply_media_prevention(&self, body: &mut Value, provider: &Provider) -> usize {
        if !(self.rectifier_config.enabled && self.rectifier_config.request_media_fallback) {
            return 0;
        }
        let replaced_images = super::media_sanitizer::replace_images_for_text_only_model(
            body,
            provider,
            self.rectifier_config.request_media_heuristic,
        );
        if replaced_images > 0 {
            let model = body.get("model").and_then(Value::as_str).unwrap_or("");
            log::info!(
                "[Media] Replaced {replaced_images} image block(s) with {} for text-only provider={}, model={}",
                super::media_sanitizer::UNSUPPORTED_IMAGE_MARKER,
                provider.id,
                model
            );
        }
        replaced_images
    }

    /// 反应式 media 重试判定：上游因图片输入报错后，是否应替换图片块并对同一供应商重试一次。
    ///
    /// 受 `enabled && request_media_fallback` 管辖；不涉及 `request_media_heuristic`——
    /// 这里是上游"实测"错误后的纯恢复，不是预测，故启发式开关与它无关。
    fn media_retry_should_trigger(
        &self,
        adapter_name: &str,
        already_retried: bool,
        provider_body: &Value,
        error: &ProxyError,
    ) -> bool {
        matches!(adapter_name, "Claude" | "Codex")
            && self.rectifier_config.enabled
            && self.rectifier_config.request_media_fallback
            && !already_retried
            && super::media_sanitizer::contains_image_blocks(provider_body)
            && super::media_sanitizer::is_unsupported_image_error(error)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        router: Arc<ProviderRouter>,
        non_streaming_timeout: u64,
        status: Arc<RwLock<ProxyStatus>>,
        current_providers: Arc<RwLock<std::collections::HashMap<String, (String, String)>>>,
        gemini_shadow: Arc<GeminiShadowStore>,
        codex_chat_history: Arc<CodexChatHistoryStore>,
        failover_manager: Arc<FailoverSwitchManager>,
        app_handle: Option<tauri::AppHandle>,
        current_provider_id_at_start: String,
        session_id: String,
        session_client_provided: bool,
        streaming_first_byte_timeout: u64,
        streaming_idle_timeout: u64,
        rectifier_config: RectifierConfig,
        optimizer_config: OptimizerConfig,
        copilot_optimizer_config: CopilotOptimizerConfig,
        max_retries: u32,
        rate_limit_retry_enabled: bool,
        rate_limit_max_wait_secs: u64,
    ) -> Self {
        // max_retries 是「失败后重试次数」语义，attempt 上限 = retries + 1。
        // saturating_add 防止 u32::MAX + 1 溢出。
        let max_attempts = (max_retries as usize).saturating_add(1);
        Self {
            router,
            status,
            current_providers,
            gemini_shadow,
            codex_chat_history,
            failover_manager,
            app_handle,
            current_provider_id_at_start,
            session_id,
            session_client_provided,
            rectifier_config,
            optimizer_config,
            copilot_optimizer_config,
            non_streaming_timeout: std::time::Duration::from_secs(non_streaming_timeout),
            streaming_first_byte_timeout: std::time::Duration::from_secs(
                streaming_first_byte_timeout,
            ),
            streaming_idle_timeout,
            max_attempts,
            rate_limit_retry_enabled,
            rate_limit_max_wait_secs,
            // 默认不重试同一家：由请求入口按配置注入（见 with_same_provider_retry），
            // 其余构造点（含测试）行为与引入前一致。
            same_provider_retries: 0,
            same_provider_retry_backoff_ms: 0,
            same_provider_retry_max_backoff_ms: 0,
            // 默认不启用 model alias：由请求入口按需注入（见 create_forwarder）。
            // 这样所有既有构造点（含测试）无需改动，行为与引入前一致。
            model_alias_index: None,
            model_alias_app_type: "",
        }
    }

    /// 注入 model alias 索引（同模型跨渠道切换）。
    ///
    /// 由 `RequestContext::create_forwarder` 在请求入口调用；索引为空时
    /// 等价于未启用，`resolve_upstream_model` 会直接走旧映射链路。
    pub fn with_model_aliases(
        mut self,
        index: super::model_alias::ModelAliasIndex,
        app_type: &'static str,
    ) -> Self {
        if index.is_empty() {
            return self;
        }
        self.model_alias_index = Some(index);
        self.model_alias_app_type = app_type;
        self
    }

    /// 注入「同一 Provider 失败后重试」配置。
    ///
    /// 配置来自数据库，可能经 SQL 备份导入绕过前端校验，这里统一夹住上限：
    /// 次数不超过 `MAX_SAME_PROVIDER_RETRIES`，单次等待不超过
    /// `MAX_SAME_PROVIDER_RETRY_BACKOFF_MS`，避免异常配置把请求挂住很久。
    pub fn with_same_provider_retry(
        mut self,
        retries: u32,
        backoff_ms: u32,
        max_backoff_ms: u32,
    ) -> Self {
        self.same_provider_retries = retries.min(Self::MAX_SAME_PROVIDER_RETRIES);
        self.same_provider_retry_backoff_ms =
            u64::from(backoff_ms).min(Self::MAX_SAME_PROVIDER_RETRY_BACKOFF_MS);
        self.same_provider_retry_max_backoff_ms =
            u64::from(max_backoff_ms).min(Self::MAX_SAME_PROVIDER_RETRY_BACKOFF_MS);
        self
    }

    /// 测试用：读出注入后的重试预算
    /// `(max_attempts, same_provider_retries, backoff_ms, max_backoff_ms)`。
    #[cfg(test)]
    pub(crate) fn retry_budget(&self) -> (usize, u32, u64, u64) {
        (
            self.max_attempts,
            self.same_provider_retries,
            self.same_provider_retry_backoff_ms,
            self.same_provider_retry_max_backoff_ms,
        )
    }

    /// 解析某渠道上该逻辑模型应使用的物理名。
    ///
    /// 优先级：alias 声明 > 交由调用方走旧映射链路。
    /// 返回 `Some` 时调用方应直接替换 `body["model"]`。
    fn resolve_alias_model(&self, provider: &Provider, requested_model: &str) -> Option<String> {
        let index = self.model_alias_index.as_ref()?;
        match super::model_alias::resolve_for_provider(index, requested_model, &provider.id) {
            super::model_alias::AliasResolution::Mapped(target) => {
                log::debug!(
                    "[{}] model alias: {} → {} (渠道 {})",
                    self.model_alias_app_type,
                    requested_model,
                    target,
                    provider.name
                );
                Some(target)
            }
            super::model_alias::AliasResolution::NotDeclared => None,
        }
    }

    /// 将 endpoint 路径中的 Gemini 模型名替换为该渠道的物理名（路径别名）。
    ///
    /// 仅当该 app 的模型名在路径中（`!model_name_lives_in_body`）且命中 alias 时重写；
    /// 否则原样返回。保留 `:action` 后缀与 `?query` 部分，新模型名做简单 URL 编码
    /// 转义（与现有路径风格一致，目前模型名均为 URL-safe，仅防御性处理）。
    fn rewrite_gemini_endpoint_for_alias(
        &self,
        provider: &Provider,
        endpoint: &str,
        requested_model: &str,
    ) -> Option<String> {
        if crate::proxy::handler_context::model_name_lives_in_body(self.model_alias_app_type) {
            return None;
        }
        let target = self.resolve_alias_model(provider, requested_model)?;
        let rewritten =
            crate::proxy::handler_context::rewrite_gemini_model_in_path(endpoint, &target)?;
        log::debug!(
            "[{}] model alias (path): {} → {} (渠道 {}) endpoint {} → {}",
            self.model_alias_app_type,
            requested_model,
            target,
            provider.name,
            endpoint,
            rewritten
        );
        Some(rewritten)
    }

    async fn record_success_result(
        &self,
        provider_id: &str,
        app_type: &str,
        permit: &mut super::circuit_breaker::AllowResult,
    ) {
        if permit.used_half_open_permit {
            if let Err(e) = self
                .router
                .record_result(provider_id, app_type, Some(permit), true, None)
                .await
            {
                log::warn!(
                    "[{app_type}] 记录 Provider 成功结果失败: provider_id={provider_id}, error={e}"
                );
            }
            return;
        }

        let router = self.router.clone();
        let provider_id = provider_id.to_string();
        let app_type = app_type.to_string();
        tokio::spawn(async move {
            if let Err(e) = router
                .record_result(&provider_id, &app_type, None, true, None)
                .await
            {
                log::warn!(
                    "[{app_type}] 异步记录 Provider 成功结果失败: provider_id={provider_id}, error={e}"
                );
            }
        });
    }

    /// Provider health and shared cooldown reflect the error even when the
    /// request's state makes replay unsafe. Replay eligibility is a separate
    /// decision and must not turn a real 5xx into a healthy provider result.
    async fn record_provider_failure(
        &self,
        provider: &Provider,
        app_type: &str,
        permit: &mut super::circuit_breaker::AllowResult,
        error: &ProxyError,
    ) {
        if self.categorize_proxy_error(error, provider) != ErrorCategory::Retryable {
            permit.release();
            return;
        }
        if let ProxyError::RateLimited { .. } = error {
            let seconds = rate_limit_cooling_for_rate_limited(error);
            if super::rate_limit::should_register_cooldown(
                self.rate_limit_retry_enabled,
                Some(seconds),
            ) {
                self.router
                    .note_rate_limited(
                        &provider.id,
                        app_type,
                        seconds,
                        extract_rate_limited_retry_after(error),
                    )
                    .await;
            }
            permit.release();
            return;
        }
        let result = if matches!(error, ProxyError::BillingExhausted(_)) {
            self.router
                .record_fatal_result(
                    &provider.id,
                    app_type,
                    Some(permit),
                    summarize_proxy_error(error),
                )
                .await
        } else {
            self.router
                .record_result(
                    &provider.id,
                    app_type,
                    Some(permit),
                    false,
                    Some(summarize_proxy_error(error)),
                )
                .await
        };
        if let Err(error) = result {
            log::warn!("[{app_type}] failed to record provider failure: {error}");
        }
    }

    async fn stop_stateful_recovery(
        &self,
        provider: &Provider,
        app_type: &str,
        permit: &mut super::circuit_breaker::AllowResult,
        error: ProxyError,
        trace: Option<&RequestTrace>,
    ) -> ForwardError {
        if let Some(trace) = trace {
            trace.recovery_stopped(RecoveryStopReason::StatefulRequest);
        }
        self.record_provider_failure(provider, app_type, permit, &error)
            .await;
        self.status.write().await.last_error = Some(summarize_proxy_error(&error));
        ForwardError {
            error,
            provider: Some(provider.clone()),
        }
    }

    /// One provider recovery may inspect an upstream response at a time. The
    /// round's existing wait cap covers queueing and shared cooldown extensions.
    /// The returned owner stays with the attempt until success/failure/cancel.
    async fn wait_for_rate_limit_recovery(
        &self,
        provider: &Provider,
        app_type: &str,
        wait_secs: u64,
        attempt: u32,
        reason: Reason,
        trace: Option<&RequestTrace>,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, u64> {
        let started = std::time::Instant::now();
        let Some(minimum) = started.checked_add(std::time::Duration::from_secs(wait_secs)) else {
            return Err(wait_secs);
        };
        let Some(budget) = started.checked_add(std::time::Duration::from_secs(
            self.rate_limit_max_wait_secs,
        )) else {
            return Err(wait_secs);
        };
        let waiting = RateLimitWaitGuard::acquire(
            self.status.clone(),
            super::types::RateLimitWaiting {
                provider_name: provider.name.clone(),
                provider_id: provider.id.clone(),
                app_type: app_type.to_string(),
                wait_secs,
                attempt,
                started_at: chrono::Utc::now().to_rfc3339(),
            },
        )
        .await;
        let permit = self
            .router
            .acquire_rate_limit_recovery(&provider.id, app_type);
        tokio::pin!(permit);
        let mut queued = false;
        let acquired = tokio::time::timeout_at(
            tokio::time::Instant::from_std(budget),
            poll_fn(|cx| {
                let result = permit.as_mut().poll(cx);
                if result.is_pending() && !queued {
                    queued = true;
                    if let Some(trace) = trace {
                        trace.step(
                            Phase::RecoveryQueued,
                            Reason::RecoveryPermit,
                            None,
                            Some(
                                budget
                                    .saturating_duration_since(std::time::Instant::now())
                                    .as_millis() as u64,
                            ),
                        );
                    }
                }
                result
            }),
        )
        .await;
        let permit = match acquired {
            Ok(permit) => permit,
            Err(_) => {
                waiting.finish().await;
                return Err(self
                    .router
                    .rate_limit_cooldown_secs(&provider.id, app_type)
                    .await
                    .max(1));
            }
        };
        let mut last_target = None;
        loop {
            let target = self
                .router
                .rate_limit_not_before(&provider.id, app_type)
                .await
                .map_or(minimum, |shared| shared.max(minimum));
            if target > budget {
                let remaining = target.saturating_duration_since(std::time::Instant::now());
                waiting.finish().await;
                return Err(remaining
                    .as_secs()
                    .saturating_add(u64::from(remaining.subsec_nanos() > 0))
                    .max(1));
            }
            let now = std::time::Instant::now();
            if now >= target {
                break;
            }
            if last_target != Some(target) {
                if let Some(trace) = trace {
                    let reason = if target > minimum {
                        Reason::SharedCooldown
                    } else {
                        reason
                    };
                    trace.step(
                        Phase::CoolingDown,
                        reason,
                        Some(target.saturating_duration_since(now).as_millis() as u64),
                        None,
                    );
                }
                last_target = Some(target);
            }
            let planned = target.saturating_duration_since(started);
            waiting
                .extend(
                    planned
                        .as_secs()
                        .saturating_add(u64::from(planned.subsec_nanos() > 0)),
                )
                .await;
            tokio::time::sleep_until(tokio::time::Instant::from_std(target)).await;
            // Recheck after every wake, including extensions made by other
            // requests while this task was asleep or waiting for the permit.
        }
        waiting.finish().await;
        Ok(permit)
    }

    /// 整流（thinking signature 或 budget）重试失败后的统一收尾。
    ///
    /// `None` 表示已记录熔断器、累积 `last_error`/`last_provider`，
    /// 调用方应 `continue` 让下一家 provider 继续故障转移；
    /// `Some(ForwardError)` 表示是客户端错误，没有 provider 能修复，
    /// 调用方应直接 `return` 把错误返回给客户端。
    #[allow(clippy::too_many_arguments)]
    async fn handle_rectifier_retry_failure(
        &self,
        retry_err: ProxyError,
        provider: &Provider,
        app_type_str: &str,
        permit: &mut super::circuit_breaker::AllowResult,
        rectifier_label: &str,
        last_error: &mut Option<ProxyError>,
        last_provider: &mut Option<Provider>,
    ) -> Option<ForwardError> {
        // Provider 错误：本家上游/网络确实出问题，下一家 provider 可能可用 → 继续故障转移。
        // 客户端错误：整流后请求仍违法，下一家也修不好 → 直接返回。
        let is_provider_error = match &retry_err {
            ProxyError::Timeout(_) | ProxyError::ForwardFailed(_) => true,
            ProxyError::UpstreamError { status, .. } => *status >= 500,
            _ => false,
        };

        if is_provider_error {
            let _ = self
                .router
                .record_result(
                    &provider.id,
                    app_type_str,
                    Some(permit),
                    false,
                    Some(summarize_proxy_error(&retry_err)),
                )
                .await;
            {
                let mut status = self.status.write().await;
                status.last_error = Some(format!(
                    "Provider {} {rectifier_label}重试失败: {}",
                    provider.name,
                    summarize_proxy_error(&retry_err)
                ));
            }
            *last_error = Some(retry_err);
            *last_provider = Some(provider.clone());
            return None;
        }

        permit.release();
        let mut status = self.status.write().await;
        status.last_error = Some(summarize_proxy_error(&retry_err));
        Some(ForwardError {
            error: retry_err,
            provider: Some(provider.clone()),
        })
    }

    /// 转发请求（带故障转移）
    ///
    /// Own the active transport lease through response delivery. Request completion
    /// counters are settled by the outer request lifecycle; provider health,
    /// cooldown and failover decisions keep their existing per-attempt timing.
    #[allow(clippy::too_many_arguments)]
    pub async fn forward_with_retry(
        &self,
        app_type: &AppType,
        method: http::Method,
        endpoint: &str,
        body: Value,
        headers: axum::http::HeaderMap,
        mut extensions: Extensions,
        providers: Vec<Provider>,
    ) -> Result<ForwardResult, ForwardError> {
        let guard = ActiveConnectionGuard::acquire(self.status.clone()).await;
        let budget = super::request_budget::RecoveryBudget::new();
        let trace = extensions.get::<RequestTrace>().cloned();
        extensions.insert(budget.clone());
        let result = match budget
            .run(self.forward_with_retry_inner(
                app_type, method, endpoint, body, headers, extensions, providers,
            ))
            .await
        {
            Ok(result) => result,
            Err(error) => {
                if let Some(trace) = &trace {
                    trace.recovery_budget(Some(0));
                    trace.recovery_stopped(RecoveryStopReason::RecoveryBudgetExhausted);
                    trace.note_error((&error).into());
                }
                let mut status = self.status.write().await;
                status.last_error = Some(error.to_string());
                Err(ForwardError {
                    error,
                    provider: None,
                })
            }
        };
        if matches!(&result, Err(error) if matches!(error.error, ProxyError::RecoveryBudgetExceeded))
        {
            if let Some(trace) = &trace {
                trace.recovery_budget(Some(0));
                trace.recovery_stopped(RecoveryStopReason::RecoveryBudgetExhausted);
            }
        }
        // 把 guard 注入到 Ok 结果，让它随响应一起流转到 response_processor，
        // 在流式 body 的 future 内才真正 drop。
        // Err 路径：guard 在函数 scope 内随返回值落地时自动 drop。
        result.map(|mut fr| {
            fr.connection_guard = Some(guard);
            fr
        })
    }

    /// 实际转发逻辑（不包含客户端维度的入口/出口计数）
    ///
    /// # Arguments
    /// * `app_type` - 应用类型
    /// * `method` - 客户端请求的 HTTP 方法（透传给上游，支持 GET/POST 等）
    /// * `endpoint` - API 端点
    /// * `body` - 请求体
    /// * `headers` - 请求头
    /// * `providers` - 已选择的 Provider 列表（由 RequestContext 提供，避免重复调用 select_providers）
    #[allow(clippy::too_many_arguments)]
    async fn forward_with_retry_inner(
        &self,
        app_type: &AppType,
        method: http::Method,
        endpoint: &str,
        body: Value,
        headers: axum::http::HeaderMap,
        extensions: Extensions,
        providers: Vec<Provider>,
    ) -> Result<ForwardResult, ForwardError> {
        // 获取适配器
        let adapter = get_adapter(app_type).ok_or_else(|| ForwardError {
            error: ProxyError::ConfigError(format!(
                "{} does not support proxy routing",
                app_type.as_str()
            )),
            provider: None,
        })?;
        let app_type_str = app_type.as_str();
        let trace = extensions.get::<RequestTrace>();

        if providers.is_empty() {
            if let Some(trace) = trace {
                trace.recovery_stopped(RecoveryStopReason::NoMoreCandidates);
            }
            return Err(ForwardError {
                error: ProxyError::NoAvailableProvider,
                provider: None,
            });
        }

        let mut last_error = None;
        let mut last_provider = None;
        let mut attempted_providers = 0usize;
        let mut reached_attempt_limit = false;

        // 单 Provider 场景下跳过熔断器检查（故障转移关闭时）
        let bypass_circuit_breaker = providers.len() == 1;

        // 依次尝试每个供应商
        for provider in providers.iter() {
            // 整流器重试标记：每个 provider 独立持有，避免标记跨 provider 短路故障转移
            // —— 首家 provider 整流后被 5xx/timeout 击落时，下家仍能用整流后的请求体走整流流程
            let mut rectifier_retried = false;
            let mut budget_rectifier_retried = false;
            let mut media_rectifier_retried = false;

            // 上限检查：尊重用户在 AppProxyConfig.max_retries 上配置的「重试次数」。
            // 放在熔断器 allow 检查之前，避免在已经超限时还占用 HalfOpen 探测名额。
            if attempted_providers >= self.max_attempts {
                reached_attempt_limit = true;
                log::warn!(
                    "[{app_type_str}] 已达最大尝试次数上限 ({}/{}), 停止故障转移",
                    attempted_providers,
                    self.max_attempts
                );
                break;
            }

            // 发起请求前先获取熔断器放行许可（HalfOpen 会占用探测名额）
            // 单 Provider 场景下跳过此检查，避免熔断器阻塞所有请求；
            // 但额度耗尽属于终态，恢复窗口内快速失败而不是重复打上游。
            let mut permit = if bypass_circuit_breaker {
                if self
                    .router
                    .is_fatally_open(&provider.id, app_type_str)
                    .await
                {
                    if let Some(trace) = trace {
                        trace.provider(&provider.id, false);
                    }
                    log::warn!(
                        "[{app_type_str}] Provider {} 额度耗尽（致命熔断中），快速失败",
                        provider.name
                    );
                    return Err(ForwardError {
                        error: ProxyError::BillingExhausted(
                            "该供应商额度已耗尽，熔断恢复窗口结束后将自动重试".to_string(),
                        ),
                        provider: Some(provider.clone()),
                    });
                }
                super::circuit_breaker::AllowResult::without_probe(true)
            } else {
                self.router
                    .allow_provider_request(&provider.id, app_type_str)
                    .await
            };

            if !permit.allowed {
                continue;
            }

            if let Some(budget) = extensions.get::<super::request_budget::RecoveryBudget>() {
                budget.constrain(provider);
            }

            // Keep this outside the send future so a timeout after the final
            // outgoing body check cannot reset the recovery decision.
            let mut replay_policy = ReplayPolicy::new(app_type, &method, endpoint, provider, &body);

            // PRE-SEND 优化器：每个 provider 独立决定是否优化
            // clone body 以避免 Bedrock 优化字段泄漏到非 Bedrock provider（failover 场景）
            let mut provider_body =
                if self.optimizer_config.enabled && is_bedrock_provider(provider) {
                    let mut b = body.clone();
                    if self.optimizer_config.thinking_optimizer {
                        super::thinking_optimizer::optimize(&mut b, &self.optimizer_config);
                    }
                    if self.optimizer_config.cache_injection {
                        super::cache_injector::inject(&mut b, &self.optimizer_config);
                    }
                    b
                } else {
                    body.clone()
                };

            attempted_providers += 1;
            if let Some(trace) = trace {
                trace.provider(&provider.id, attempted_providers > 1);
            }

            // 更新状态中的当前 Provider 信息（per-attempt 维度的标识）
            //
            // active_connections 已由
            // forward_with_retry wrapper 在客户端请求维度统一处理，这里只刷
            // 新「正在尝试哪个 provider」的展示字段。
            {
                let mut status = self.status.write().await;
                status.current_provider = Some(provider.name.clone());
                status.current_provider_id = Some(provider.id.clone());
            }

            // 转发请求。默认每个 Provider 只尝试一次，两种例外会对同一家重发，
            // 都不消耗 attempted_providers 配额：
            // - 429 限流等待重试（rate_limit_retry_enabled）：节奏控制，不是 provider 故障；
            // - 同一 Provider 退避重试（same_provider_retries）：瞬时故障先重试本家再换家。
            // 两者计数互相独立；熔断器只在本循环结束后按最终结果记录一次。
            let mut rate_limit_attempt: u32 = 0;
            let mut same_provider_attempt: u32 = 0;
            let mut recovery_permit = None;
            let forward_outcome = loop {
                match self
                    .forward(
                        app_type,
                        &method,
                        provider,
                        endpoint,
                        &provider_body,
                        &headers,
                        &extensions,
                        adapter.as_ref(),
                        &mut replay_policy,
                    )
                    .await
                {
                    Ok(ok) => break Ok(ok),
                    Err(error) if replay_policy == ReplayPolicy::Stateful => break Err(error),
                    Err(ProxyError::RateLimited {
                        retry_after_secs,
                        body,
                    }) => {
                        rate_limit_attempt += 1;
                        match self.rate_limit_wait_secs(retry_after_secs, rate_limit_attempt) {
                            Some(wait_secs) => {
                                log::info!(
                                    "[{app_type_str}] Provider {} 限流，等待 {wait_secs}s 后重试（第 {rate_limit_attempt} 次）",
                                    provider.name
                                );
                                // Prefer healthy alternatives and share the actual
                                // deadline with all rate-limit recovery attempts.
                                if super::rate_limit::should_register_cooldown(
                                    self.rate_limit_retry_enabled,
                                    Some(wait_secs),
                                ) {
                                    self.router
                                        .note_rate_limited(
                                            &provider.id,
                                            app_type_str,
                                            wait_secs,
                                            retry_after_secs,
                                        )
                                        .await;
                                }
                                // Publish a renewed limit before waking the next
                                // queued recovery. Release before requeueing so
                                // this request cannot deadlock on its own gate.
                                recovery_permit.take();
                                match self
                                    .wait_for_rate_limit_recovery(
                                        provider,
                                        app_type_str,
                                        wait_secs,
                                        rate_limit_attempt,
                                        if retry_after_secs.is_some_and(|seconds| seconds > 0) {
                                            Reason::RetryAfter
                                        } else {
                                            Reason::RateLimitBackoff
                                        },
                                        trace,
                                    )
                                    .await
                                {
                                    Ok(permit) => {
                                        recovery_permit = Some(permit);
                                        if let Some(trace) = trace {
                                            trace.step(
                                                Phase::Retrying,
                                                Reason::RateLimitRecovery,
                                                None,
                                                None,
                                            );
                                        }
                                    }
                                    Err(seconds) => {
                                        if let Some(trace) = trace {
                                            trace.note_error(DiagnosticError::new(
                                                ErrorClass::RecoveryWaitLimit,
                                            ));
                                        }
                                        break Err(ProxyError::RateLimited {
                                            retry_after_secs: Some(seconds),
                                            body,
                                        });
                                    }
                                }
                                continue;
                            }
                            None => {
                                break Err(ProxyError::RateLimited {
                                    retry_after_secs,
                                    body,
                                });
                            }
                        }
                    }
                    Err(e) => {
                        // Only replayable requests reach this branch. Receiving no
                        // output does not by itself prove a stateful request is safe
                        // to repeat. Once forward returns Ok, no later body retry runs.
                        let next_attempt = same_provider_attempt + 1;
                        let Some(wait_ms) =
                            self.same_provider_retry_wait_ms(&e, provider, next_attempt)
                        else {
                            break Err(e);
                        };
                        same_provider_attempt = next_attempt;
                        if let Some(trace) = trace {
                            trace.step(
                                Phase::Retrying,
                                Reason::TransientBackoff,
                                Some(wait_ms),
                                None,
                            );
                        }
                        log::warn!(
                            "[{app_type_str}] [{}] Provider {} 请求失败，{wait_ms}ms 后重试同一供应商（第 {same_provider_attempt}/{} 次）: {}",
                            log_fwd::PROVIDER_SAME_RETRY,
                            provider.name,
                            self.same_provider_retries,
                            summarize_proxy_error(&e)
                        );
                        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                        continue;
                    }
                }
            };

            match forward_outcome {
                Ok(result) => {
                    // Success clears the last error; live waits belong to their requests.
                    {
                        let mut st = self.status.write().await;
                        st.last_error = None;
                    }
                    // 普通闭合熔断状态异步记录，避免阻塞流式首包返回；
                    // HalfOpen 探测仍同步等待，保证 permit 与熔断状态及时释放。
                    self.record_success_result(&provider.id, app_type_str, &mut permit)
                        .await;

                    // 更新当前应用类型使用的 provider
                    {
                        let mut current_providers = self.current_providers.write().await;
                        current_providers.insert(
                            app_type_str.to_string(),
                            (provider.id.clone(), provider.name.clone()),
                        );
                    }

                    // 更新实际供应商与故障转移状态
                    {
                        let mut status = self.status.write().await;
                        status.last_error = None;
                        let should_switch =
                            self.current_provider_id_at_start.as_str() != provider.id.as_str();
                        if should_switch {
                            status.failover_count += 1;

                            // 异步触发供应商切换（更新 UI/托盘），把实际使用的 provider 同步为真实使用的 provider
                            let fm = self.failover_manager.clone();
                            let ah = self.app_handle.clone();
                            let pid = provider.id.clone();
                            let pname = provider.name.clone();
                            let at = app_type_str.to_string();
                            // last_error 保存着触发切换的上游错误，转成原因标识供前端提示
                            let freason = last_error.as_ref().map(failover_reason_label);

                            tokio::spawn(async move {
                                let _ =
                                    fm.try_switch(ah.as_ref(), &at, &pid, &pname, freason).await;
                            });
                        }
                    }

                    return Ok(result);
                }
                Err(e) => {
                    if replay_policy == ReplayPolicy::Stateful {
                        return Err(self
                            .stop_stateful_recovery(provider, app_type_str, &mut permit, e, trace)
                            .await);
                    }
                    // 检测是否需要触发整流器（仅 Claude/ClaudeAuth 供应商）
                    let provider_type = ProviderType::from_app_type_and_config(app_type, provider);
                    let is_anthropic_provider = matches!(
                        provider_type,
                        Some(ProviderType::Claude | ProviderType::ClaudeAuth)
                    );
                    let mut signature_rectifier_non_retryable_client_error = false;

                    if self.media_retry_should_trigger(
                        adapter.name(),
                        media_rectifier_retried,
                        &provider_body,
                        &e,
                    ) {
                        let mut media_body = provider_body.clone();
                        let replaced_images =
                            super::media_sanitizer::replace_image_blocks_with_marker(
                                &mut media_body,
                            );

                        if replaced_images > 0 {
                            let _ = std::mem::replace(&mut media_rectifier_retried, true);
                            let model = media_body
                                .get("model")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            log::info!(
                                "[{app_type_str}] [Media] Upstream rejected image input; retrying provider={} model={} with {replaced_images} image block(s) replaced by {}",
                                provider.id,
                                model,
                                super::media_sanitizer::UNSUPPORTED_IMAGE_MARKER
                            );

                            if let Some(trace) = trace {
                                trace.step(Phase::Retrying, Reason::RequestCorrection, None, None);
                            }
                            match self
                                .forward(
                                    app_type,
                                    &method,
                                    provider,
                                    endpoint,
                                    &media_body,
                                    &headers,
                                    &extensions,
                                    adapter.as_ref(),
                                    &mut replay_policy,
                                )
                                .await
                            {
                                Ok(result) => {
                                    log::info!(
                                        "[{app_type_str}] [Media] Unsupported-image retry succeeded"
                                    );
                                    self.record_success_result(
                                        &provider.id,
                                        app_type_str,
                                        &mut permit,
                                    )
                                    .await;

                                    {
                                        let mut current_providers =
                                            self.current_providers.write().await;
                                        current_providers.insert(
                                            app_type_str.to_string(),
                                            (provider.id.clone(), provider.name.clone()),
                                        );
                                    }

                                    {
                                        let mut status = self.status.write().await;
                                        status.last_error = None;
                                        let should_switch =
                                            self.current_provider_id_at_start.as_str()
                                                != provider.id.as_str();
                                        if should_switch {
                                            status.failover_count += 1;
                                            let fm = self.failover_manager.clone();
                                            let ah = self.app_handle.clone();
                                            let pid = provider.id.clone();
                                            let pname = provider.name.clone();
                                            let at = app_type_str.to_string();
                                            let freason = Some(failover_reason_label(&e));

                                            tokio::spawn(async move {
                                                let _ = fm
                                                    .try_switch(
                                                        ah.as_ref(),
                                                        &at,
                                                        &pid,
                                                        &pname,
                                                        freason,
                                                    )
                                                    .await;
                                            });
                                        }
                                    }

                                    return Ok(result);
                                }
                                Err(retry_err) => {
                                    if replay_policy == ReplayPolicy::Stateful {
                                        return Err(self
                                            .stop_stateful_recovery(
                                                provider,
                                                app_type_str,
                                                &mut permit,
                                                retry_err,
                                                trace,
                                            )
                                            .await);
                                    }
                                    log::warn!(
                                        "[{app_type_str}] [Media] Unsupported-image retry still failed: {}",
                                        summarize_proxy_error(&retry_err)
                                    );
                                    if let Some(err) = self
                                        .handle_rectifier_retry_failure(
                                            retry_err,
                                            provider,
                                            app_type_str,
                                            &mut permit,
                                            "media 降级",
                                            &mut last_error,
                                            &mut last_provider,
                                        )
                                        .await
                                    {
                                        if let Some(trace) = trace {
                                            trace
                                                .recovery_stopped(RecoveryStopReason::NonRetryable);
                                        }
                                        return Err(err);
                                    }
                                    continue;
                                }
                            }
                        }
                    }

                    if is_anthropic_provider {
                        let error_message = extract_error_message(&e);
                        if should_rectify_thinking_signature(
                            error_message.as_deref(),
                            &self.rectifier_config,
                        ) {
                            // 已经重试过：直接返回错误（不可重试客户端错误）
                            if rectifier_retried {
                                if let Some(trace) = trace {
                                    trace.recovery_stopped(RecoveryStopReason::NonRetryable);
                                }
                                log::warn!("[{app_type_str}] [RECT-005] 整流器已触发过，不再重试");
                                // 释放 HalfOpen permit（不记录熔断器，这是客户端兼容性问题）
                                permit.release();
                                let mut status = self.status.write().await;
                                status.last_error = Some(summarize_proxy_error(&e));
                                return Err(ForwardError {
                                    error: e,
                                    provider: Some(provider.clone()),
                                });
                            }

                            // 首次触发：整流请求体
                            let rectified = rectify_anthropic_request(&mut provider_body);

                            // 整流未生效：继续尝试 budget 整流路径，避免误判后短路
                            if !rectified.applied {
                                log::warn!(
                                    "[{app_type_str}] [RECT-006] thinking 签名整流器触发但无可整流内容，继续检查 budget；若 budget 也未命中则按客户端错误返回"
                                );
                                signature_rectifier_non_retryable_client_error = true;
                            } else {
                                log::info!(
                                    "[{}] [RECT-001] thinking 签名整流器触发, 移除 {} thinking blocks, {} redacted_thinking blocks, {} signature fields",
                                    app_type_str,
                                    rectified.removed_thinking_blocks,
                                    rectified.removed_redacted_thinking_blocks,
                                    rectified.removed_signature_fields
                                );

                                // 标记已重试（当前逻辑下重试后必定 return，保留标记以备将来扩展）
                                let _ = std::mem::replace(&mut rectifier_retried, true);

                                // 使用同一供应商重试（不计入熔断器）
                                if let Some(trace) = trace {
                                    trace.step(
                                        Phase::Retrying,
                                        Reason::RequestCorrection,
                                        None,
                                        None,
                                    );
                                }
                                match self
                                    .forward(
                                        app_type,
                                        &method,
                                        provider,
                                        endpoint,
                                        &provider_body,
                                        &headers,
                                        &extensions,
                                        adapter.as_ref(),
                                        &mut replay_policy,
                                    )
                                    .await
                                {
                                    Ok(result) => {
                                        log::info!("[{app_type_str}] [RECT-002] 整流重试成功");
                                        self.record_success_result(
                                            &provider.id,
                                            app_type_str,
                                            &mut permit,
                                        )
                                        .await;

                                        // 更新当前应用类型使用的 provider
                                        {
                                            let mut current_providers =
                                                self.current_providers.write().await;
                                            current_providers.insert(
                                                app_type_str.to_string(),
                                                (provider.id.clone(), provider.name.clone()),
                                            );
                                        }

                                        // 更新实际供应商与故障转移状态
                                        {
                                            let mut status = self.status.write().await;
                                            status.last_error = None;
                                            let should_switch =
                                                self.current_provider_id_at_start.as_str()
                                                    != provider.id.as_str();
                                            if should_switch {
                                                status.failover_count += 1;

                                                // 异步触发供应商切换（更新 UI/托盘）
                                                let fm = self.failover_manager.clone();
                                                let ah = self.app_handle.clone();
                                                let pid = provider.id.clone();
                                                let pname = provider.name.clone();
                                                let at = app_type_str.to_string();
                                                let freason = Some(failover_reason_label(&e));

                                                tokio::spawn(async move {
                                                    let _ = fm
                                                        .try_switch(
                                                            ah.as_ref(),
                                                            &at,
                                                            &pid,
                                                            &pname,
                                                            freason,
                                                        )
                                                        .await;
                                                });
                                            }
                                        }

                                        return Ok(result);
                                    }
                                    Err(retry_err) => {
                                        log::warn!(
                                            "[{app_type_str}] [RECT-003] 整流重试仍失败: {}",
                                            summarize_proxy_error(&retry_err)
                                        );
                                        if let Some(err) = self
                                            .handle_rectifier_retry_failure(
                                                retry_err,
                                                provider,
                                                app_type_str,
                                                &mut permit,
                                                "整流",
                                                &mut last_error,
                                                &mut last_provider,
                                            )
                                            .await
                                        {
                                            if let Some(trace) = trace {
                                                trace.recovery_stopped(
                                                    RecoveryStopReason::NonRetryable,
                                                );
                                            }
                                            return Err(err);
                                        }
                                        continue;
                                    }
                                }
                            }
                        }
                    }

                    // 检测是否需要触发 budget 整流器（仅 Claude/ClaudeAuth 供应商）
                    if is_anthropic_provider {
                        let error_message = extract_error_message(&e);
                        if should_rectify_thinking_budget(
                            error_message.as_deref(),
                            &self.rectifier_config,
                        ) {
                            // 已经重试过：直接返回错误（不可重试客户端错误）
                            if budget_rectifier_retried {
                                if let Some(trace) = trace {
                                    trace.recovery_stopped(RecoveryStopReason::NonRetryable);
                                }
                                log::warn!(
                                    "[{app_type_str}] [RECT-013] budget 整流器已触发过，不再重试"
                                );
                                permit.release();
                                let mut status = self.status.write().await;
                                status.last_error = Some(summarize_proxy_error(&e));
                                return Err(ForwardError {
                                    error: e,
                                    provider: Some(provider.clone()),
                                });
                            }

                            let budget_rectified = rectify_thinking_budget(&mut provider_body);
                            if !budget_rectified.applied {
                                if let Some(trace) = trace {
                                    trace.recovery_stopped(RecoveryStopReason::NonRetryable);
                                }
                                log::warn!(
                                    "[{app_type_str}] [RECT-014] budget 整流器触发但无可整流内容，不做无意义重试"
                                );
                                permit.release();
                                let mut status = self.status.write().await;
                                status.last_error = Some(summarize_proxy_error(&e));
                                return Err(ForwardError {
                                    error: e,
                                    provider: Some(provider.clone()),
                                });
                            }

                            log::info!(
                                "[{}] [RECT-010] thinking budget 整流器触发, before={:?}, after={:?}",
                                app_type_str,
                                budget_rectified.before,
                                budget_rectified.after
                            );

                            let _ = std::mem::replace(&mut budget_rectifier_retried, true);

                            // 使用同一供应商重试（不计入熔断器）
                            if let Some(trace) = trace {
                                trace.step(Phase::Retrying, Reason::RequestCorrection, None, None);
                            }
                            match self
                                .forward(
                                    app_type,
                                    &method,
                                    provider,
                                    endpoint,
                                    &provider_body,
                                    &headers,
                                    &extensions,
                                    adapter.as_ref(),
                                    &mut replay_policy,
                                )
                                .await
                            {
                                Ok(result) => {
                                    log::info!("[{app_type_str}] [RECT-011] budget 整流重试成功");
                                    self.record_success_result(
                                        &provider.id,
                                        app_type_str,
                                        &mut permit,
                                    )
                                    .await;

                                    {
                                        let mut current_providers =
                                            self.current_providers.write().await;
                                        current_providers.insert(
                                            app_type_str.to_string(),
                                            (provider.id.clone(), provider.name.clone()),
                                        );
                                    }

                                    {
                                        let mut status = self.status.write().await;
                                        status.last_error = None;
                                        let should_switch =
                                            self.current_provider_id_at_start.as_str()
                                                != provider.id.as_str();
                                        if should_switch {
                                            status.failover_count += 1;
                                            let fm = self.failover_manager.clone();
                                            let ah = self.app_handle.clone();
                                            let pid = provider.id.clone();
                                            let pname = provider.name.clone();
                                            let at = app_type_str.to_string();
                                            let freason = Some(failover_reason_label(&e));
                                            tokio::spawn(async move {
                                                let _ = fm
                                                    .try_switch(
                                                        ah.as_ref(),
                                                        &at,
                                                        &pid,
                                                        &pname,
                                                        freason,
                                                    )
                                                    .await;
                                            });
                                        }
                                    }

                                    return Ok(result);
                                }
                                Err(retry_err) => {
                                    log::warn!(
                                        "[{app_type_str}] [RECT-012] budget 整流重试仍失败: {}",
                                        summarize_proxy_error(&retry_err)
                                    );
                                    if let Some(err) = self
                                        .handle_rectifier_retry_failure(
                                            retry_err,
                                            provider,
                                            app_type_str,
                                            &mut permit,
                                            "budget 整流",
                                            &mut last_error,
                                            &mut last_provider,
                                        )
                                        .await
                                    {
                                        if let Some(trace) = trace {
                                            trace
                                                .recovery_stopped(RecoveryStopReason::NonRetryable);
                                        }
                                        return Err(err);
                                    }
                                    continue;
                                }
                            }
                        }
                    }

                    if signature_rectifier_non_retryable_client_error {
                        if let Some(trace) = trace {
                            trace.recovery_stopped(RecoveryStopReason::NonRetryable);
                        }
                        permit.release();
                        let mut status = self.status.write().await;
                        status.last_error = Some(summarize_proxy_error(&e));
                        return Err(ForwardError {
                            error: e,
                            provider: Some(provider.clone()),
                        });
                    }

                    // 先分类错误，决定是否计入 provider 健康度
                    // —— NonRetryable / ClientAbort 是客户端层错误，无论换哪家 provider 都会被拒绝，
                    //    不应污染熔断器和数据库健康度（仅释放本请求的探测名额）。
                    let category = self.categorize_proxy_error(&e, provider);

                    match category {
                        ErrorCategory::Retryable => {
                            self.record_provider_failure(provider, app_type_str, &mut permit, &e)
                                .await;

                            {
                                let mut status = self.status.write().await;
                                status.last_error = Some(format!(
                                    "Provider {} 失败: {}",
                                    provider.name,
                                    summarize_proxy_error(&e)
                                ));
                            }

                            let (log_code, log_message) = build_retryable_failure_log(
                                &provider.name,
                                attempted_providers,
                                providers.len(),
                                &e,
                            );
                            log::warn!("[{app_type_str}] [{log_code}] {log_message}");

                            last_error = Some(e);
                            last_provider = Some(provider.clone());
                            // 继续尝试下一个供应商
                            continue;
                        }
                        ErrorCategory::NonRetryable | ErrorCategory::ClientAbort => {
                            if let Some(trace) = trace {
                                trace.recovery_stopped(
                                    if super::providers::is_codex_official_provider(provider)
                                        || (provider.is_xai_oauth()
                                            && matches!(&e, ProxyError::AuthError(_)))
                                    {
                                        RecoveryStopReason::AccountRoute
                                    } else {
                                        RecoveryStopReason::NonRetryable
                                    },
                                );
                            }
                            // 不可重试：客户端层错误或客户端断连 → 不污染健康度，仅释放 HalfOpen permit
                            permit.release();
                            {
                                let mut status = self.status.write().await;
                                status.last_error = Some(summarize_proxy_error(&e));
                            }
                            return Err(ForwardError {
                                error: e,
                                provider: Some(provider.clone()),
                            });
                        }
                    }
                }
            }
        }

        if let Some(trace) = trace {
            trace.recovery_stopped(if reached_attempt_limit {
                RecoveryStopReason::ProviderAttemptLimit
            } else {
                RecoveryStopReason::NoMoreCandidates
            });
        }

        if attempted_providers == 0 {
            // providers 列表非空，但全部被熔断器拒绝（典型：HalfOpen 探测名额被占用）
            {
                let mut status = self.status.write().await;
                status.last_error = Some("所有供应商暂时不可用（熔断器限制）".to_string());
            }
            return Err(ForwardError {
                error: ProxyError::NoAvailableProvider,
                provider: None,
            });
        }

        // 所有供应商都失败了
        {
            let mut status = self.status.write().await;
            status.last_error = Some("所有供应商都失败".to_string());
        }

        if let Some((log_code, log_message)) =
            build_terminal_failure_log(attempted_providers, providers.len(), last_error.as_ref())
        {
            log::warn!("[{app_type_str}] [{log_code}] {log_message}");
        }

        Err(ForwardError {
            error: last_error.unwrap_or(ProxyError::MaxRetriesExceeded),
            provider: last_provider,
        })
    }

    /// 转发单个请求（使用适配器）
    ///
    /// 成功时返回实际尝试的上游响应与模型（所有映射/改写之后）。
    #[allow(clippy::too_many_arguments)]
    async fn forward(
        &self,
        app_type: &AppType,
        method: &http::Method,
        provider: &Provider,
        endpoint: &str,
        body: &Value,
        headers: &axum::http::HeaderMap,
        extensions: &Extensions,
        adapter: &dyn ProviderAdapter,
        replay_policy: &mut ReplayPolicy,
    ) -> Result<ForwardResult, ProxyError> {
        // Scope overrides to the actual provider, including rectifier retries.
        // Never mutate the request's inherited policy when moving to a fallback.
        let settings = super::request_budget::overrides(provider);
        let recovery = extensions.get::<super::request_budget::RecoveryBudget>();
        let remaining = recovery.and_then(|budget| budget.remaining_ms());
        let scoped = if settings.is_some() || remaining.is_some() {
            let mut scoped = self.clone();
            if let Some(seconds) = settings
                .and_then(|budget| super::request_budget::seconds(budget.first_byte_timeout_secs))
            {
                scoped.streaming_first_byte_timeout = Duration::from_secs(seconds);
            }
            if let Some(seconds) = settings.and_then(|budget| {
                super::request_budget::seconds(budget.non_streaming_timeout_secs)
            }) {
                scoped.non_streaming_timeout = Duration::from_secs(seconds);
            }
            // An active recovery deadline covers full non-streaming delivery
            // and at least one chunk, including unconfigured fallback providers.
            if let Some(remaining) = remaining {
                if scoped.non_streaming_timeout.is_zero() {
                    scoped.non_streaming_timeout = Duration::from_millis(remaining.max(1));
                }
                if scoped.streaming_first_byte_timeout.is_zero() {
                    scoped.streaming_first_byte_timeout = Duration::from_millis(remaining.max(1));
                }
            }
            Some(scoped)
        } else {
            None
        };
        let forwarder = scoped.as_ref().unwrap_or(self);
        let streaming = is_streaming_request(endpoint, body, headers);
        if let Some(trace) = extensions.get::<RequestTrace>() {
            // Record resolved values without altering any execution budget.
            let stage = |value: Duration, explicit: Option<u32>, inherited: Duration| BudgetValue {
                milliseconds: value.as_millis().try_into().unwrap_or(u64::MAX),
                source: if super::request_budget::seconds(explicit).is_some() {
                    BudgetSource::ProviderOverride
                } else if value.is_zero() {
                    BudgetSource::Disabled
                } else if inherited.is_zero() && remaining.is_some() {
                    BudgetSource::RecoveryRemaining
                } else {
                    BudgetSource::Application
                },
            };
            let idle = super::request_budget::streaming(
                provider,
                super::handler_context::StreamingTimeoutConfig {
                    first_byte_timeout: self.streaming_first_byte_timeout.as_secs(),
                    idle_timeout: self.streaming_idle_timeout,
                },
            );
            trace.budget(RequestBudget {
                first_byte: streaming.then(|| {
                    stage(
                        forwarder.streaming_first_byte_timeout,
                        settings.and_then(|value| value.first_byte_timeout_secs),
                        self.streaming_first_byte_timeout,
                    )
                }),
                idle: streaming.then(|| BudgetValue {
                    milliseconds: idle.idle_timeout.saturating_mul(1000),
                    source: if super::request_budget::seconds(
                        settings.and_then(|value| value.idle_timeout_secs),
                    )
                    .is_some()
                    {
                        BudgetSource::ProviderOverride
                    } else if idle.idle_timeout == 0 {
                        BudgetSource::Disabled
                    } else {
                        BudgetSource::Application
                    },
                }),
                non_streaming: (!streaming).then(|| {
                    stage(
                        forwarder.non_streaming_timeout,
                        settings.and_then(|value| value.non_streaming_timeout_secs),
                        self.non_streaming_timeout,
                    )
                }),
                recovery: recovery.and_then(|value| value.diagnostic(provider)),
                provider_attempt_limit: self.max_attempts,
                same_provider_retry_limit: self.same_provider_retries,
                rate_limit_retry_enabled: self.rate_limit_retry_enabled,
                rate_limit_wait_limit_ms: self.rate_limit_max_wait_secs.saturating_mul(1000),
            });
        }
        let explicit_timeout = settings.and_then(|budget| {
            super::request_budget::seconds(if streaming {
                budget.first_byte_timeout_secs
            } else {
                budget.non_streaming_timeout_secs
            })
        });
        let send = forwarder.forward_once(
            app_type,
            method,
            provider,
            endpoint,
            body,
            headers,
            extensions,
            adapter,
            replay_policy,
        );
        let result = if let Some(seconds) = explicit_timeout {
            tokio::time::timeout(Duration::from_secs(seconds), send)
                .await
                .unwrap_or_else(|_| {
                    Err(ProxyError::Timeout(
                        "Provider request budget exceeded".to_string(),
                    ))
                })
        } else {
            send.await
        };
        if let (Err(error), Some(trace)) = (&result, extensions.get::<RequestTrace>()) {
            trace.note_error(error.into());
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn forward_once(
        &self,
        app_type: &AppType,
        method: &http::Method,
        provider: &Provider,
        endpoint: &str,
        body: &Value,
        headers: &axum::http::HeaderMap,
        extensions: &Extensions,
        adapter: &dyn ProviderAdapter,
        replay_policy: &mut ReplayPolicy,
    ) -> Result<ForwardResult, ProxyError> {
        if let Some(budget) = extensions.get::<super::request_budget::RecoveryBudget>() {
            budget.check()?;
        }
        // 使用适配器提取 base_url
        let mut base_url = adapter.extract_base_url(provider)?;

        let is_full_url = provider
            .meta
            .as_ref()
            .and_then(|meta| meta.is_full_url)
            .unwrap_or(false)
            && !provider.is_codex_oauth()
            && !provider.is_xai_oauth();

        // GitHub Copilot API 使用 /chat/completions（无 /v1 前缀）
        let is_copilot = provider
            .meta
            .as_ref()
            .and_then(|m| m.provider_type.as_deref())
            == Some("github_copilot")
            || base_url.contains("githubcopilot.com");

        // Codex upstream conversion mode — computed early because the [1m]-suffix strip
        // below must be skipped on the Anthropic path (the marker has to survive to
        // catalog matching and to the transform's own strip+beta detection).
        let codex_responses_to_chat = matches!(app_type, AppType::Codex | AppType::GrokBuild)
            && super::providers::should_convert_codex_responses_to_chat(provider, endpoint);
        let codex_responses_to_anthropic = matches!(app_type, AppType::Codex | AppType::GrokBuild)
            && super::providers::should_convert_codex_responses_to_anthropic(provider, endpoint);
        let codex_official_auth_passthrough = matches!(app_type, AppType::Codex)
            && super::providers::is_codex_official_provider(provider);

        if codex_official_auth_passthrough {
            let (expected_chatgpt_account_id, managed_session_matches) = match provider
                .meta
                .as_ref()
                .and_then(|meta| meta.managed_account_id_for("codex_oauth"))
            {
                Some(local_account_id) => {
                    let app_handle = self.app_handle.as_ref().ok_or_else(|| {
                        ProxyError::AuthError("Codex OAuth 认证不可用（无 AppHandle）".to_string())
                    })?;
                    let codex_state = app_handle.state::<CodexOAuthState>();
                    let chatgpt_account_id = codex_state
                        .0
                        .chatgpt_account_id_for_account(&local_account_id)
                        .await
                        .map_err(|error| {
                            ProxyError::AuthError(format!("Codex OAuth 账号解析失败: {error}"))
                        })?;
                    let session_matches = match codex_bearer_access_token(headers) {
                        Some(access_token) => {
                            crate::codex_config::codex_live_auth_matches_managed_request(
                                &local_account_id,
                                access_token,
                            )
                            .map_err(|error| {
                                ProxyError::AuthError(format!("Codex OAuth 会话校验失败: {error}"))
                            })?
                        }
                        None => false,
                    };
                    (Some(chatgpt_account_id), Some(session_matches))
                }
                None => (None, None),
            };
            validate_codex_official_authorization(
                headers,
                provider,
                expected_chatgpt_account_id.as_deref(),
                managed_session_matches,
            )?;
        }

        // 应用模型映射（独立于格式转换）
        // Claude Desktop proxy 模式必须先把 Desktop 可见的 claude-* route
        // 映射成真实上游模型名，并且未知 route 要直接报错，不能使用默认模型兜底。
        //
        // model alias 优先级最高：它表达的是「这个逻辑模型在当前渠道叫什么」，
        // 比渠道私有的 model_mapping 更权威。未声明时（NotDeclared）返回 None，
        // 完整回落到下面的既有链路，因此没有 alias 配置的行为完全不变。
        //
        // 注意：`provider` 是本次尝试的渠道（外层 for provider in providers），
        // 所以换渠道重试时会自动用新渠道的物理名 —— 这正是"模型名跟着渠道走"。
        let alias_resolved = body
            .get("model")
            .and_then(Value::as_str)
            .and_then(|requested| self.resolve_alias_model(provider, requested));

        let mapped_body = if matches!(app_type, AppType::ClaudeDesktop) {
            crate::claude_desktop_config::map_proxy_request_model(body.clone(), provider)
                .map_err(|e| ProxyError::InvalidRequest(e.to_string()))?
        } else if let Some(target) = alias_resolved.clone() {
            let mut aliased = body.clone();
            aliased["model"] = Value::String(target);
            aliased
        } else {
            let (mapped_body, _original_model, _mapped_model) =
                super::model_mapper::apply_model_mapping(body.clone(), provider);
            mapped_body
        };

        // Gemini 路径别名：用 endpoint 中的逻辑模型解析该渠道的物理名，重写路径。
        // 使「过滤」与「换名」成对——不同渠道自动使用各自的物理模型名。
        // 仅命中 alias 时重写；未命中保持原 endpoint，行为与引入前一致。
        let gemini_alias_endpoint: Option<String> = if matches!(app_type, AppType::Gemini) {
            crate::proxy::handler_context::extract_gemini_model_from_path(endpoint).and_then(
                |req_model| self.rewrite_gemini_endpoint_for_alias(provider, endpoint, &req_model),
            )
        } else {
            None
        };
        // 后续的 effective_endpoint → url 拼装优先使用重写后的路径。
        let endpoint_for_routing: &str = gemini_alias_endpoint.as_deref().unwrap_or(endpoint);

        // 与 CCH 对齐：请求前不做 thinking 主动改写（仅保留兼容入口）
        let mut mapped_body = normalize_thinking_type(mapped_body);

        // Grok Build exposes a stable client-side model profile in config.toml.
        // Route requests to the provider's real upstream model before applying
        // the optional Responses -> Chat/Anthropic bridge.
        //
        // 但 alias 已命中时必须跳过：`apply_codex_upstream_model` 在请求模型
        // 不属于该渠道 `modelCatalog` 时会**无条件覆写**为 `settings_config.model`，
        // 而 alias 的物理名通常不在 catalog 里 —— 覆写会把刚换好的名字冲掉，
        // 重新出现「选路按逻辑模型过滤、body 却发渠道默认模型」的错位。
        // alias 表达的就是"这个逻辑模型在该渠道叫什么"，比渠道默认模型更权威。
        if matches!(app_type, AppType::GrokBuild) && alias_resolved.is_none() {
            super::providers::apply_codex_upstream_model(provider, &mut mapped_body);
        }

        if is_copilot {
            mapped_body =
                super::providers::copilot_model_map::apply_copilot_model_normalization(mapped_body);
            self.apply_copilot_live_model_resolution(provider, &mut mapped_body)
                .await;
            // Strip the [1M] context marker after Copilot normalization/resolve.
            // A user's mapped value (e.g. "gpt-5.6-sol[1M]") carries [1M] as a
            // Claude Code context-capability declaration that upstream APIs reject
            // as part of the model name. The preceding normalization step already
            // rewrites claude-xxx[1M] into the "-1m" dash form Copilot accepts, and
            // the strip helper only touches the "[1m]" bracket form, so "-1m"
            // variants pass through unchanged.
            mapped_body =
                super::model_mapper::strip_one_m_suffix_for_upstream_from_body(mapped_body);
        } else if !codex_responses_to_anthropic {
            // Skip on the Codex→Anthropic path: stripping [1m] here would break both the
            // model-catalog match (apply_codex_upstream_model) and the transform's own
            // strip+`context-1m` beta detection. The marker is stripped later, on the
            // final anthropic_body.
            mapped_body =
                super::model_mapper::strip_one_m_suffix_for_upstream_from_body(mapped_body);
        }

        // --- Copilot 优化器：分类 + 请求体优化（在格式转换之前执行） ---
        // 注意：确定性 ID 也在此处计算，因为 mapped_body 在格式转换时会被 move
        //
        // 执行顺序（与 copilot-api 对齐）：
        //   1. 先在原始 body 上分类（保留 tool_result 语义，避免误判为 user）
        //   2. 再清洗孤立 tool_result（防止上游 API 报错）
        //   3. 再合并 tool_result + text（减少 premium 计费）
        let copilot_optimization = if is_copilot && self.copilot_optimizer_config.enabled {
            // 1. 在原始 body 上分类 — 必须在清洗/合并之前执行
            //    孤立 tool_result 仍保持 tool_result 类型，分类能正确识别为 agent
            let has_anthropic_beta = headers.contains_key("anthropic-beta");
            let classification = super::copilot_optimizer::classify_request(
                &mapped_body,
                has_anthropic_beta,
                self.copilot_optimizer_config.compact_detection,
                self.copilot_optimizer_config.subagent_detection,
            );

            log::debug!(
                "[Copilot] 优化器分类: initiator={}, is_warmup={}, is_compact={}, is_subagent={}",
                classification.initiator,
                classification.is_warmup,
                classification.is_compact,
                classification.is_subagent
            );

            // 2. 孤立 tool_result 清理 — 分类完成后再清洗
            //    防止上游 API 因不匹配的 tool_result 报错导致重试/重复计费
            mapped_body = super::copilot_optimizer::sanitize_orphan_tool_results(mapped_body);

            // 3. Tool result 合并 — 将 [tool_result, text] 变为 [tool_result(含text)]
            if self.copilot_optimizer_config.tool_result_merging {
                mapped_body = super::copilot_optimizer::merge_tool_results(mapped_body);
            }

            // 3.5. 主动剥离 thinking block — Copilot 走 OpenAI 兼容端点不识别该块
            //      避免上游拒绝后由 rectifier 反应式重试（首次请求已消耗 quota）
            if self.copilot_optimizer_config.strip_thinking {
                mapped_body = super::copilot_optimizer::strip_thinking_blocks(mapped_body);
            }

            // 4. Warmup 小模型降级
            if self.copilot_optimizer_config.warmup_downgrade && classification.is_warmup {
                log::info!(
                    "[Copilot] Warmup 请求降级到模型: {}",
                    self.copilot_optimizer_config.warmup_model
                );
                mapped_body["model"] =
                    serde_json::json!(&self.copilot_optimizer_config.warmup_model);
            }

            // 预计算确定性 Request ID（在 body 被 move 之前）
            // Session 提取优先级（与 session.rs extract_from_metadata 对齐）：
            //   1. metadata.user_id 中的 _session_ 后缀
            //   2. metadata.session_id（直接字段）
            //   3. raw metadata.user_id（整串 fallback）
            //   4. x-session-id header
            let metadata = body.get("metadata");
            let session_id = metadata
                .and_then(|m| m.get("user_id"))
                .and_then(|v| v.as_str())
                .and_then(super::session::parse_session_from_user_id)
                .or_else(|| {
                    metadata
                        .and_then(|m| m.get("session_id"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                })
                .or_else(|| {
                    metadata
                        .and_then(|m| m.get("user_id"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                })
                .or_else(|| {
                    headers
                        .get("x-session-id")
                        .and_then(|v| v.to_str().ok())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                })
                .unwrap_or_default();
            let det_request_id = if self.copilot_optimizer_config.deterministic_request_id {
                Some(super::copilot_optimizer::deterministic_request_id(
                    &mapped_body,
                    &session_id,
                ))
            } else {
                None
            };

            // 从 session ID 派生稳定的 interaction ID（同一主对话共享）
            let interaction_id =
                super::copilot_optimizer::deterministic_interaction_id(&session_id);

            Some((classification, det_request_id, interaction_id))
        } else {
            None
        };

        // GitHub Copilot 动态 endpoint 路由
        // 从 CopilotAuthManager 获取缓存的 API endpoint（支持企业版等非默认 endpoint）
        if is_copilot && !is_full_url {
            if let Some(app_handle) = &self.app_handle {
                let copilot_state = app_handle.state::<CopilotAuthState>();
                let copilot_auth = copilot_state.0.read().await;

                // 从 provider.meta 获取关联的 GitHub 账号 ID
                let account_id = provider
                    .meta
                    .as_ref()
                    .and_then(|m| m.managed_account_id_for("github_copilot"));

                let dynamic_endpoint = match &account_id {
                    Some(id) => copilot_auth.get_api_endpoint(id).await,
                    None => copilot_auth.get_default_api_endpoint().await,
                };

                // 只在动态 endpoint 与当前 base_url 不同时替换
                if dynamic_endpoint != base_url {
                    log::debug!(
                        "[Copilot] 使用动态 API endpoint: {} (原: {})",
                        dynamic_endpoint,
                        base_url
                    );
                    base_url = dynamic_endpoint;
                }
            }
        }
        let resolved_claude_api_format = if adapter.name() == "Claude" {
            Some(
                self.resolve_claude_api_format(provider, &mapped_body, is_copilot)
                    .await,
            )
        } else {
            None
        };
        if adapter.name() == "Claude" {
            if let Some(api_format) = resolved_claude_api_format.as_deref() {
                super::providers::normalize_anthropic_messages_for_provider(
                    &mut mapped_body,
                    provider,
                    api_format,
                );
                self.apply_media_prevention(&mut mapped_body, provider);
            }
        }
        let needs_transform = match resolved_claude_api_format.as_deref() {
            Some(api_format) => super::providers::claude_api_format_needs_transform(api_format),
            None => adapter.needs_transform(provider),
        };
        // Codex → Anthropic: Claude Code emulation is off by default and only
        // enabled when the user explicitly turns it on in the UI, so requests can
        // pass a gateway's "Claude Code only" fingerprint check (User-Agent /
        // anthropic-beta / x-app / system prompt first line). Defaulting to off
        // avoids leaking the Claude Code fingerprint and identity prompt to
        // general-purpose gateways.
        let codex_impersonate_claude_code = codex_responses_to_anthropic
            && provider
                .meta
                .as_ref()
                .and_then(|meta| meta.impersonate_claude_code)
                == Some(true);
        let (effective_endpoint, passthrough_query) = if codex_responses_to_chat {
            rewrite_codex_responses_endpoint_to_chat(endpoint_for_routing)
        } else if codex_responses_to_anthropic {
            rewrite_codex_responses_endpoint_to_anthropic(endpoint_for_routing)
        } else if needs_transform && adapter.name() == "Claude" {
            let api_format = resolved_claude_api_format
                .as_deref()
                .unwrap_or_else(|| super::providers::get_claude_api_format(provider));
            rewrite_claude_transform_endpoint(
                endpoint_for_routing,
                api_format,
                is_copilot,
                &mapped_body,
            )
        } else {
            (
                endpoint_for_routing.to_string(),
                split_endpoint_and_query(endpoint_for_routing)
                    .1
                    .map(ToString::to_string),
            )
        };

        let codex_chat_base_is_full_endpoint =
            codex_responses_to_chat && base_url_is_full_endpoint(&base_url, "/chat/completions");

        // Defensive fallback mirroring `codex_chat_base_is_full_endpoint`: if a user pastes
        // a base URL already ending in the Anthropic `/v1/messages` endpoint but leaves the
        // "full URL" switch off, treat it as a full endpoint so we don't double-append
        // `/v1/messages` (→ `.../v1/messages/v1/messages`, a non-retryable 400). Matches the
        // exact endpoint suffix, so prefixed gateways like `.../api/v1/messages` are covered.
        let codex_anthropic_base_is_full_endpoint =
            codex_responses_to_anthropic && base_url_is_full_endpoint(&base_url, "/v1/messages");

        let is_codex_alpha_search = matches!(app_type, AppType::Codex)
            && split_endpoint_and_query(&effective_endpoint).0 == "/alpha/search";

        let url = if matches!(resolved_claude_api_format.as_deref(), Some("gemini_native")) {
            super::gemini_url::resolve_gemini_native_url(
                &base_url,
                &effective_endpoint,
                is_full_url,
            )
        } else if is_full_url && is_codex_alpha_search {
            rewrite_codex_alpha_search_full_url(&base_url, passthrough_query.as_deref())?
        } else if is_full_url
            || codex_chat_base_is_full_endpoint
            || codex_anthropic_base_is_full_endpoint
        {
            // full-URL 模式下 endpoint 会被丢弃，因此 Gemini 的路径别名要在这里
            // 补一次改写（否则「过滤生效、换名丢失」）。未命中 alias 或 URL 未钉在
            // 本次逻辑模型上时返回 None，走原逻辑，行为与引入前一致。
            let gemini_full_url_alias =
                if matches!(app_type, AppType::Gemini) && gemini_alias_endpoint.is_some() {
                    crate::proxy::handler_context::extract_gemini_model_from_path(endpoint)
                        .and_then(|requested_model| {
                            rewrite_gemini_full_url_for_alias(
                                &base_url,
                                &requested_model,
                                gemini_alias_endpoint.as_deref(),
                            )
                        })
                } else {
                    None
                };
            match gemini_full_url_alias {
                Some(rewritten) => {
                    log::debug!(
                        "[Gemini] full-URL 模式应用路径别名: {} → {}",
                        base_url,
                        rewritten
                    );
                    append_query_to_full_url(&rewritten, passthrough_query.as_deref())
                }
                None => append_query_to_full_url(&base_url, passthrough_query.as_deref()),
            }
        } else {
            adapter.build_url(&base_url, &effective_endpoint)
        };

        // 记录映射后的出站模型名（此时 mapped_body 已完成接管映射 / [1m] 剥离 /
        // Copilot 归一化）。格式转换后若 body 仍带 model 字段会在下方刷新覆盖；
        // gemini_native 等模型在 URL 中的格式则保留此处的转换前真值。
        let mut outbound_model = mapped_body
            .get("model")
            .and_then(|m| m.as_str())
            .filter(|m| !m.is_empty())
            .map(str::to_string);

        // Codex→Anthropic: when the model name carries the [1m] marker, strip the
        // suffix and add the context-1m beta header.
        let mut codex_anthropic_one_m = false;

        // 转换请求体（如果需要）
        let mut request_body = if codex_responses_to_chat {
            let mut mapped_body = mapped_body;
            let explicit_prompt_cache_key = mapped_body
                .get("prompt_cache_key")
                .and_then(|value| value.as_str())
                .map(ToString::to_string);
            let restored = self
                .codex_chat_history
                .enrich_request(&mut mapped_body)
                .await;
            if restored > 0 {
                log::debug!(
                    "[Codex] Restored or enriched {restored} cached function call item(s) for Chat upstream"
                );
            }
            // alias 已命中时跳过渠道模型覆写：它会用 settings_config.model 冲掉
            // alias 换好的物理名（原因同下方 GrokBuild 分支的注释）。
            if alias_resolved.is_none() {
                super::providers::apply_codex_chat_upstream_model(provider, &mut mapped_body);
            }
            let reasoning_config =
                super::providers::resolve_codex_chat_reasoning_config(provider, &mapped_body);
            let mut chat_body = super::providers::transform_codex_chat::responses_to_chat_completions_with_reasoning(
                mapped_body,
                reasoning_config.as_ref(),
            )?;
            super::providers::inject_codex_chat_prompt_cache_key(
                provider,
                &mut chat_body,
                explicit_prompt_cache_key.as_deref(),
                self.session_client_provided
                    .then_some(self.session_id.as_str()),
            );
            chat_body
        } else if codex_responses_to_anthropic {
            let mut mapped_body = mapped_body;
            // alias 已命中时跳过渠道模型覆写（原因同 GrokBuild 分支的注释）。
            if alias_resolved.is_none() {
                super::providers::apply_codex_upstream_model(provider, &mut mapped_body);
            }
            // Per-provider output ceiling override. Codex does not forward its
            // `model_max_output_tokens` in the request body, so honor the value
            // configured on the provider here — it takes precedence over any
            // request-supplied `max_output_tokens` and over the default below.
            // Injecting it into the body (rather than overriding after transform)
            // lets the thinking-budget clamp size its headroom against the real
            // ceiling too. Kept per-provider to avoid a global large default that
            // would 400 on low-output-ceiling gateways.
            if let Some(max_out) = provider
                .meta
                .as_ref()
                .and_then(|meta| meta.max_output_tokens)
                .filter(|v| *v > 0)
            {
                mapped_body["max_output_tokens"] = Value::from(max_out);
            }
            // Anthropic requires max_tokens; fall back to this default only when the
            // Codex request omits max_output_tokens (rare — Codex normally sends it).
            // Kept conservative so a low-output-ceiling model or relay does not hard-400
            // on the fallback (a too-high default 400s and is non-retryable); 8192 is
            // accepted by every current Claude model and virtually all gateways. The
            // transform clamps any thinking budget below this value.
            const DEFAULT_CODEX_ANTHROPIC_MAX_TOKENS: u64 = 8192;
            let mut anthropic_body =
                super::providers::transform_codex_anthropic::responses_request_to_anthropic(
                    mapped_body,
                    DEFAULT_CODEX_ANTHROPIC_MAX_TOKENS,
                )?;
            // Handle the 1M-context marker [1m]: strip the model-name suffix (the
            // gateway doesn't recognize it) and set the flag so the beta header is
            // added. apply_codex_upstream_model may have just written back a model
            // name carrying [1m] from the provider config, so strip it once more on
            // the final body here.
            if let Some(model) = anthropic_body.get("model").and_then(|v| v.as_str()) {
                let stripped = super::model_mapper::strip_one_m_suffix_for_upstream(model);
                if stripped != model {
                    codex_anthropic_one_m = true;
                    anthropic_body["model"] = Value::String(stripped.to_string());
                }
            }
            if codex_impersonate_claude_code {
                prepend_claude_code_system_prompt(&mut anthropic_body);
            }
            // Enable Anthropic prompt caching (no beta header required). Reuse the
            // configured TTL rather than silently forcing 5m on this conversion path.
            // otherwise system/tools/history are re-sent at full price every round,
            // inflating cost and first-token latency. The injector handles the
            // string→array `system` conversion and the new-breakpoint budget.
            super::cache_injector::inject(
                &mut anthropic_body,
                &codex_anthropic_cache_config(&self.optimizer_config),
            );
            anthropic_body
        } else if needs_transform {
            if adapter.name() == "Claude" {
                let api_format = resolved_claude_api_format
                    .as_deref()
                    .unwrap_or_else(|| super::providers::get_claude_api_format(provider));
                super::providers::transform_claude_request_for_api_format(
                    mapped_body,
                    provider,
                    api_format,
                    self.session_client_provided
                        .then_some(self.session_id.as_str()),
                    Some(self.gemini_shadow.as_ref()),
                )?
            } else {
                adapter.transform_request(mapped_body, provider)?
            }
        } else {
            mapped_body
        };

        // Native Responses passthrough to a strict third-party gateway (xAI):
        // flatten Codex's private `namespace`/plugin tool declarations into
        // top-level function tools so the upstream's strict serde parser does
        // not 422 on `unknown variant "namespace"`. The Chat/Anthropic paths
        // above already unwrap namespaces, so this only fires on the native
        // passthrough. The response handler restores the flat names using a map
        // re-derived from the same request tools.
        if matches!(app_type, AppType::Codex | AppType::GrokBuild)
            && !codex_responses_to_chat
            && !codex_responses_to_anthropic
            && super::providers::provider_needs_responses_namespace_flatten(provider)
            && super::providers::transform_codex_responses_namespace::flatten_request_namespaces(
                &mut request_body,
            )?
        {
            log::debug!(
                "[Codex] Flattened namespace tools for native Responses upstream (provider={})",
                provider.id
            );
        }

        // Same native-Responses path: scrub the OpenAI-backend-private fields
        // and tool carriers (`external_web_access`, `prompt_cache_retention`,
        // `additional_tools`, `tool_search`, …) that xAI's strict serde parser
        // rejects with 400/422. Deterministic field removals only, gated on the
        // xAI OAuth path, so the prompt-cache prefix stays stable and no other
        // provider is affected. Runs after the flatten above so lifted
        // `namespace` tools survive the tool-type whitelist.
        if matches!(app_type, AppType::Codex | AppType::GrokBuild)
            && !codex_responses_to_chat
            && !codex_responses_to_anthropic
            && super::providers::provider_needs_responses_namespace_flatten(provider)
            && super::providers::transform_codex_responses_xai_sanitize::sanitize_xai_responses_request(
                &mut request_body,
            )
        {
            log::debug!(
                "[Codex] Sanitized xAI-unsupported Responses fields (provider={})",
                provider.id
            );
        }

        if matches!(app_type, AppType::Codex | AppType::GrokBuild) {
            self.apply_media_prevention(&mut request_body, provider);
        }

        // 过滤私有参数（以 `_` 开头的字段），防止内部信息泄露到上游
        // 默认使用空白名单，过滤所有 _ 前缀字段
        let mut filtered_body = prepare_upstream_request_body(request_body);
        if !is_copilot {
            if let Some(overrides) = provider
                .meta
                .as_ref()
                .and_then(|meta| meta.local_proxy_request_overrides.as_ref())
            {
                if apply_local_proxy_body_overrides(&mut filtered_body, overrides) {
                    filtered_body = prepare_upstream_request_body(filtered_body);
                }
            }
        }
        // Apply after body overrides so the final outgoing native Responses
        // history is repaired, including provider-specific input overrides.
        // Each attempt owns its body: failover never mutates another provider's
        // input or the original client request. No domain-specific allowlist.
        if super::codex_responses_compat::applies_to(
            self.rectifier_config.enabled && self.rectifier_config.codex_responses_compatibility,
            app_type,
            method,
            endpoint,
            provider,
        ) {
            let (cleaned, stats) = super::codex_responses_compat::sanitize(&filtered_body)?;
            if stats.changed() {
                log::info!(
                    "[Codex Responses compatibility] provider={} reasoning_items={} item_ids={} encrypted_fields={} encrypted_blocks={}",
                    provider.id,
                    stats.reasoning_items,
                    stats.item_ids,
                    stats.encrypted_fields,
                    stats.encrypted_blocks
                );
            }
            filtered_body = cleaned;
        }
        // 出站 body 定稿后刷新真值（覆盖 Codex chat 上游模型覆写、转换层模型改写）
        if let Some(m) = filtered_body
            .get("model")
            .and_then(|m| m.as_str())
            .filter(|m| !m.is_empty())
        {
            outbound_model = Some(m.to_string());
        }
        // Gemini 的模型名可能在 URL 路径里（不在 body），故以**最终 URL** 为准刷新。
        // 这是唯一可靠来源：无论走 `endpoint_for_routing` 重写、full-URL 守卫改写，
        // 还是两者都未生效，URL 中的 `models/<id>` 就是上游实际收到的名字。
        if matches!(app_type, AppType::Gemini) {
            if let Some(target) = resolve_gemini_outbound_model(&url) {
                outbound_model = Some(target);
            }
        }
        log_prompt_cache_trace(
            app_type,
            provider,
            &effective_endpoint,
            resolved_claude_api_format.as_deref(),
            &filtered_body,
            self.session_client_provided,
        );
        let request_is_streaming =
            is_streaming_request(&effective_endpoint, &filtered_body, headers);
        let force_identity_encoding = needs_transform
            || codex_responses_to_chat
            || codex_responses_to_anthropic
            || request_is_streaming;

        // Codex OAuth 需要注入的 ChatGPT-Account-Id（在动态 token 获取期间填充）
        let mut codex_oauth_account_id: Option<String> = None;
        let mut should_send_codex_oauth_session_headers = false;

        // 获取认证头（提前准备，用于内联替换），同时保留仅用于日志脱敏的
        // 精确认证材料。实际日志永远不输出这些值。
        let mut log_secrets: Vec<String> = Vec::new();
        let mut auth_headers = if let Some(mut auth) = adapter.extract_auth(provider) {
            // GitHub Copilot 特殊处理：从 CopilotAuthManager 获取真实 token
            if auth.strategy == AuthStrategy::GitHubCopilot {
                if let Some(app_handle) = &self.app_handle {
                    let copilot_state = app_handle.state::<CopilotAuthState>();
                    let copilot_auth: tokio::sync::RwLockReadGuard<'_, CopilotAuthManager> =
                        copilot_state.0.read().await;

                    // 从 provider.meta 获取关联的 GitHub 账号 ID（多账号支持）
                    let account_id = provider
                        .meta
                        .as_ref()
                        .and_then(|m| m.managed_account_id_for("github_copilot"));

                    // 根据账号 ID 获取对应 token（向后兼容：无账号 ID 时使用第一个账号）
                    let token_result = match &account_id {
                        Some(id) => {
                            log::debug!("[Copilot] 使用指定账号 {id} 获取 token");
                            copilot_auth.get_valid_token_for_account(id).await
                        }
                        None => {
                            log::debug!("[Copilot] 使用默认账号获取 token");
                            copilot_auth.get_valid_token().await
                        }
                    };

                    match token_result {
                        Ok(token) => {
                            auth = AuthInfo::new(token, AuthStrategy::GitHubCopilot);
                            log::debug!(
                                "[Copilot] 成功获取 Copilot token (account={})",
                                account_id.as_deref().unwrap_or("default")
                            );
                        }
                        Err(e) => {
                            log::error!(
                                "[Copilot] 获取 Copilot token 失败 (account={}): {e}",
                                account_id.as_deref().unwrap_or("default")
                            );
                            return Err(ProxyError::AuthError(format!(
                                "GitHub Copilot 认证失败: {e}"
                            )));
                        }
                    }
                } else {
                    log::error!("[Copilot] AppHandle 不可用");
                    return Err(ProxyError::AuthError(
                        "GitHub Copilot 认证不可用（无 AppHandle）".to_string(),
                    ));
                }
            }

            // Codex OAuth 特殊处理：从 CodexOAuthManager 获取真实 access_token
            if auth.strategy == AuthStrategy::CodexOAuth {
                if let Some(app_handle) = &self.app_handle {
                    let codex_state = app_handle.state::<CodexOAuthState>();
                    let codex_auth = &codex_state.0;

                    // 从 provider.meta 获取关联的 ChatGPT 账号 ID
                    let account_id = provider
                        .meta
                        .as_ref()
                        .and_then(|m| m.managed_account_id_for("codex_oauth"));

                    let resolved_account_id = match account_id {
                        Some(id) => Some(id),
                        None => codex_auth.default_account_id().await,
                    };

                    let token_result = match &resolved_account_id {
                        Some(id) => {
                            log::debug!("[CodexOAuth] 使用指定账号 {id} 获取 token");
                            codex_auth.get_valid_token_for_account(id).await
                        }
                        None => {
                            return Err(ProxyError::AuthError(
                                "Codex OAuth 认证失败: 无可用的 ChatGPT 账号".to_string(),
                            ));
                        }
                    };

                    match token_result {
                        Ok(token) => {
                            auth = AuthInfo::new(token, AuthStrategy::CodexOAuth);
                            should_send_codex_oauth_session_headers = true;
                            // 本地账号 ID 只用于绑定；请求头必须使用上游 workspace ID。
                            codex_oauth_account_id = match resolved_account_id.as_deref() {
                                Some(id) => Some(
                                    codex_auth
                                        .chatgpt_account_id_for_account(id)
                                        .await
                                        .map_err(|e| {
                                            ProxyError::AuthError(format!(
                                                "Codex OAuth 账号解析失败: {e}"
                                            ))
                                        })?,
                                ),
                                None => None,
                            };
                            log::debug!(
                                "[CodexOAuth] 成功获取 access_token (account={})",
                                codex_oauth_account_id.as_deref().unwrap_or("default")
                            );
                        }
                        Err(e) => {
                            log::error!("[CodexOAuth] 获取 access_token 失败: {e}");
                            return Err(ProxyError::AuthError(format!(
                                "Codex OAuth 认证失败: {e}"
                            )));
                        }
                    }
                } else {
                    log::error!("[CodexOAuth] AppHandle 不可用");
                    return Err(ProxyError::AuthError(
                        "Codex OAuth 认证不可用（无 AppHandle）".to_string(),
                    ));
                }
            }

            // xAI OAuth: resolve a managed account token immediately before
            // sending the request. Invalid refresh credentials are persisted as
            // requiring re-authentication by the manager.
            if auth.strategy == AuthStrategy::XaiOAuth {
                if let Some(app_handle) = &self.app_handle {
                    let xai_state = app_handle.state::<XaiOAuthState>();
                    let xai_auth: tokio::sync::RwLockReadGuard<'_, XaiOAuthManager> =
                        xai_state.0.read().await;
                    let account_id = provider
                        .meta
                        .as_ref()
                        .and_then(|meta| meta.managed_account_id_for("xai_oauth"));
                    let token_result = match &account_id {
                        Some(id) => xai_auth.get_valid_token_for_account(id).await,
                        None => xai_auth.get_valid_token().await,
                    };
                    match token_result {
                        Ok(token) => {
                            auth = AuthInfo::new(token, AuthStrategy::XaiOAuth);
                            log::debug!(
                                "[XaiOAuth] 成功获取 access_token (account={})",
                                account_id.as_deref().unwrap_or("default")
                            );
                        }
                        Err(error) => {
                            log::error!("[XaiOAuth] 获取 access_token 失败: {error}");
                            return Err(ProxyError::AuthError(format!(
                                "xAI OAuth 认证失败: {error}"
                            )));
                        }
                    }
                } else {
                    return Err(ProxyError::AuthError(
                        "xAI OAuth 认证不可用（无 AppHandle）".to_string(),
                    ));
                }
            }

            for secret in std::iter::once(&auth.api_key).chain(auth.access_token.iter()) {
                if !secret.is_empty() && !log_secrets.contains(secret) {
                    log_secrets.push(secret.clone());
                }
            }

            adapter.get_auth_headers(&auth)?
        } else {
            Vec::new()
        };

        let codex_oauth_session_headers =
            if should_send_codex_oauth_session_headers && self.session_client_provided {
                build_codex_oauth_session_headers(&self.session_id)
            } else {
                Vec::new()
            };

        // 自定义 User-Agent：与 stream_check / model_fetch 共用 parse_custom_user_agent，
        // 运行时静默忽略非法值（前端在输入处给非阻断提示，不在保存时阻断）。
        // Copilot 指纹 UA 不可覆盖。
        let custom_user_agent = if is_copilot {
            None
        } else {
            provider
                .meta
                .as_ref()
                .and_then(|meta| meta.custom_user_agent_header().ok().flatten())
        };
        // Codex→Anthropic emulation: when there is no custom UA, override Codex's
        // codex_cli_rs UA with the Claude Code UA.
        let custom_user_agent = if custom_user_agent.is_none() && codex_impersonate_claude_code {
            Some(http::HeaderValue::from_static(CLAUDE_CODE_USER_AGENT))
        } else {
            custom_user_agent
        };

        // --- Copilot 优化器：动态 header 注入 ---
        if let Some((ref classification, ref det_request_id, ref interaction_id)) =
            copilot_optimization
        {
            for (name, value) in auth_headers.iter_mut() {
                match name.as_str() {
                    "x-initiator" if self.copilot_optimizer_config.request_classification => {
                        *value = http::HeaderValue::from_static(classification.initiator);
                    }
                    "x-interaction-type" if classification.is_subagent => {
                        // 子代理请求：conversation-subagent 不计 premium interaction
                        *value = http::HeaderValue::from_static("conversation-subagent");
                    }
                    "x-request-id" | "x-agent-task-id" => {
                        if let Some(ref det_id) = det_request_id {
                            if let Ok(hv) = http::HeaderValue::from_str(det_id) {
                                *value = hv;
                            }
                        }
                    }
                    _ => {}
                }
            }

            // x-interaction-id：仅在有 session 时注入（不在 get_auth_headers 中）
            if let Some(ref iid) = interaction_id {
                if let Ok(hv) = http::HeaderValue::from_str(iid) {
                    auth_headers.push((http::HeaderName::from_static("x-interaction-id"), hv));
                }
            }

            if classification.is_subagent {
                log::info!(
                    "[Copilot] 子代理请求: x-initiator=agent, x-interaction-type=conversation-subagent"
                );
            }
        }

        // Copilot 指纹头名（由 get_auth_headers 注入，需在原始头中去重）
        let copilot_fingerprint_headers: &[&str] = if is_copilot {
            &[
                "user-agent",
                "editor-version",
                "editor-plugin-version",
                "copilot-integration-id",
                "x-github-api-version",
                "openai-intent",
                // 新增 headers
                "x-initiator",
                "x-interaction-type",
                "x-interaction-id",
                "x-vscode-user-agent-library-version",
                "x-request-id",
                "x-agent-task-id",
            ]
        } else {
            &[]
        };

        // 预计算上游 host 值（用于在原位替换 host header）
        let upstream_host = url
            .parse::<http::Uri>()
            .ok()
            .and_then(|u| u.authority().map(|a| a.to_string()));

        let should_send_anthropic_headers = adapter.name() == "Claude"
            && matches!(resolved_claude_api_format.as_deref(), Some("anthropic"));

        // 预计算 anthropic-beta 值（仅 Claude）
        let anthropic_beta_value = if should_send_anthropic_headers {
            const CLAUDE_CODE_BETA: &str = "claude-code-20250219";
            Some(if let Some(beta) = headers.get("anthropic-beta") {
                if let Ok(beta_str) = beta.to_str() {
                    if beta_str.contains(CLAUDE_CODE_BETA) {
                        beta_str.to_string()
                    } else {
                        format!("{CLAUDE_CODE_BETA},{beta_str}")
                    }
                } else {
                    CLAUDE_CODE_BETA.to_string()
                }
            } else {
                CLAUDE_CODE_BETA.to_string()
            })
        } else if codex_impersonate_claude_code || codex_anthropic_one_m {
            // Codex→Anthropic: emulation injects the claude-code marker; a [1m]
            // model injects the context-1m marker.
            let mut betas: Vec<&str> = Vec::new();
            if codex_impersonate_claude_code {
                betas.push("claude-code-20250219");
            }
            if codex_anthropic_one_m {
                betas.push("context-1m-2025-08-07");
            }
            Some(betas.join(","))
        } else {
            None
        };

        // ============================================================
        // 构建有序 HeaderMap — 内联替换，保持客户端原始顺序
        // ============================================================
        let mut ordered_headers = http::HeaderMap::new();
        let mut saw_auth = false;
        let mut saw_accept_encoding = false;
        let mut saw_accept = false;
        let mut saw_user_agent = false;
        let mut saw_anthropic_beta = false;
        let mut saw_anthropic_version = false;

        for (key, value) in headers {
            let key_str = key.as_str();

            // --- host — 原位替换为上游 host（保持客户端原始位置） ---
            if key_str.eq_ignore_ascii_case("host") {
                if let Some(ref host_val) = upstream_host {
                    if let Ok(hv) = http::HeaderValue::from_str(host_val) {
                        ordered_headers.append(key.clone(), hv);
                    }
                }
                continue;
            }

            // --- 连接 / 追踪 / CDN 类 — 无条件跳过 ---
            if matches!(
                key_str,
                "content-length"
                    | "transfer-encoding"
                    | "x-forwarded-host"
                    | "x-forwarded-port"
                    | "x-forwarded-proto"
                    | "forwarded"
                    | "cf-connecting-ip"
                    | "cf-ipcountry"
                    | "cf-ray"
                    | "cf-visitor"
                    | "true-client-ip"
                    | "fastly-client-ip"
                    | "x-azure-clientip"
                    | "x-azure-fdid"
                    | "x-azure-ref"
                    | "akamai-origin-hop"
                    | "x-akamai-config-log-detail"
                    | "x-request-id"
                    | "x-correlation-id"
                    | "x-trace-id"
                    | "x-amzn-trace-id"
                    | "x-b3-traceid"
                    | "x-b3-spanid"
                    | "x-b3-parentspanid"
                    | "x-b3-sampled"
                    | "traceparent"
                    | "tracestate"
            ) {
                continue;
            }

            // --- 认证类 — 用 adapter 提供的认证头替换（在原始位置） ---
            if key_str.eq_ignore_ascii_case("authorization")
                || key_str.eq_ignore_ascii_case("x-api-key")
                || key_str.eq_ignore_ascii_case("x-goog-api-key")
            {
                // Codex official account cards deliberately keep credentials
                // out of provider storage. `requires_openai_auth = true` makes
                // Codex send the active ChatGPT authorization, which must reach
                // the official upstream unchanged. Other credential headers
                // are still discarded.
                if codex_official_auth_passthrough && key_str.eq_ignore_ascii_case("authorization")
                {
                    saw_auth = true;
                    ordered_headers.append(key.clone(), value.clone());
                    continue;
                }
                if !saw_auth {
                    saw_auth = true;
                    for (ah_name, ah_value) in &auth_headers {
                        ordered_headers.append(ah_name.clone(), ah_value.clone());
                    }
                }
                continue;
            }

            // --- x-app — during Codex→Anthropic emulation, `cli` is injected uniformly below ---
            if codex_impersonate_claude_code && key_str.eq_ignore_ascii_case("x-app") {
                continue;
            }

            // --- Codex/OpenAI fingerprint headers — never leak to an Anthropic upstream ---
            // These are client/session identifiers from the incoming Codex request,
            // not Anthropic protocol headers. Forwarding them both leaks identity and
            // can defeat strict gateway fingerprint checks.
            // The full set lives in `is_codex_client_fingerprint_header` so it stays in one
            // place. (HeaderName is lowercased by the http crate, so a direct match is safe.)
            if codex_responses_to_anthropic && is_codex_client_fingerprint_header(key_str) {
                continue;
            }

            // --- accept — force application/json on the Codex→Anthropic path ---
            // The Codex CLI sends `Accept: text/event-stream`, whereas a native
            // Anthropic client sends `application/json` (streaming is driven by
            // the body's stream:true). Strict Anthropic gateways return 406 Not
            // Acceptable for an event-stream Accept, so normalize it here.
            if codex_responses_to_anthropic && key_str.eq_ignore_ascii_case("accept") {
                if !saw_accept {
                    saw_accept = true;
                    ordered_headers.append(
                        http::header::ACCEPT,
                        http::HeaderValue::from_static("application/json"),
                    );
                }
                continue;
            }

            // --- accept-encoding — transform / SSE 路径强制 identity，其余保留原值 ---
            if key_str.eq_ignore_ascii_case("accept-encoding") {
                if !saw_accept_encoding {
                    saw_accept_encoding = true;
                    if force_identity_encoding {
                        ordered_headers.append(
                            http::header::ACCEPT_ENCODING,
                            http::HeaderValue::from_static("identity"),
                        );
                    } else {
                        ordered_headers.append(key.clone(), value.clone());
                    }
                }
                continue;
            }

            // --- user-agent: provider-level override for local proxy routing ---
            if !is_copilot && key_str.eq_ignore_ascii_case("user-agent") {
                if !saw_user_agent {
                    saw_user_agent = true;
                    if let Some(ref ua) = custom_user_agent {
                        ordered_headers.append(http::header::USER_AGENT, ua.clone());
                    } else {
                        ordered_headers.append(key.clone(), value.clone());
                    }
                }
                continue;
            }

            // --- anthropic-beta — 用重建值替换（确保含 claude-code 标记） ---
            if key_str.eq_ignore_ascii_case("anthropic-beta") {
                if !saw_anthropic_beta {
                    saw_anthropic_beta = true;
                    if let Some(ref beta_val) = anthropic_beta_value {
                        if let Ok(hv) = http::HeaderValue::from_str(beta_val) {
                            ordered_headers.append("anthropic-beta", hv);
                        }
                    }
                }
                continue;
            }

            // --- anthropic-version — 透传客户端值 ---
            if key_str.eq_ignore_ascii_case("anthropic-version") {
                if should_send_anthropic_headers {
                    saw_anthropic_version = true;
                    ordered_headers.append(key.clone(), value.clone());
                }
                continue;
            }

            // --- Copilot 指纹头 — 跳过（由 auth_headers 提供） ---
            if copilot_fingerprint_headers
                .iter()
                .any(|h| key_str.eq_ignore_ascii_case(h))
            {
                continue;
            }

            // --- 默认：透传 ---
            ordered_headers.append(key.clone(), value.clone());
        }

        // 如果原始请求中没有认证头，在末尾追加
        if !saw_auth && !auth_headers.is_empty() {
            for (ah_name, ah_value) in &auth_headers {
                ordered_headers.append(ah_name.clone(), ah_value.clone());
            }
        }

        // transform / SSE 路径在缺失时补 identity；普通透传不主动补 accept-encoding
        if !saw_accept_encoding && force_identity_encoding {
            ordered_headers.append(
                http::header::ACCEPT_ENCODING,
                http::HeaderValue::from_static("identity"),
            );
        }

        // On the Codex→Anthropic path, add application/json when Accept is missing (matching a native Anthropic client).
        if codex_responses_to_anthropic && !saw_accept {
            ordered_headers.append(
                http::header::ACCEPT,
                http::HeaderValue::from_static("application/json"),
            );
        }

        // Codex→Anthropic emulation: inject Claude Code's x-app: cli
        if codex_impersonate_claude_code {
            ordered_headers.append("x-app", http::HeaderValue::from_static("cli"));
        }

        if !saw_user_agent {
            if let Some(ref ua) = custom_user_agent {
                ordered_headers.append(http::header::USER_AGENT, ua.clone());
            }
        }

        // 如果原始请求中没有 anthropic-beta 且有值需要添加，追加
        if !saw_anthropic_beta {
            if let Some(ref beta_val) = anthropic_beta_value {
                if let Ok(hv) = http::HeaderValue::from_str(beta_val) {
                    ordered_headers.append("anthropic-beta", hv);
                }
            }
        }

        // anthropic-version: add the default only when it is missing.
        // The Codex→Anthropic path also needs this header. Note this is independent
        // of anthropic-beta: the Claude Code-specific beta is only sent when
        // impersonation is on (handled above); on the plain Codex→Anthropic path
        // (impersonation off) anthropic-version is still required but no beta is sent.
        if (should_send_anthropic_headers || codex_responses_to_anthropic) && !saw_anthropic_version
        {
            ordered_headers.append(
                "anthropic-version",
                http::HeaderValue::from_static(ANTHROPIC_API_VERSION),
            );
        }

        // Codex OAuth 反代尽量对齐官方 Codex CLI 的会话路由信号。
        // 只发送客户端提供的 session_id；生成的 UUID 每次不同，反而会破坏前缀缓存。
        for (name, value) in codex_oauth_session_headers {
            ordered_headers.insert(name, value);
        }

        // 序列化请求体。GET/HEAD 是 idempotent/safe 方法，按 HTTP 语义不应携带 body；
        // 强行附带 JSON body 会让某些上游（如 Google Gemini 的 models.list）拒绝请求。
        let body_bytes = if matches!(method, &http::Method::GET | &http::Method::HEAD) {
            Vec::new()
        } else {
            serde_json::to_vec(&filtered_body).map_err(|e| {
                ProxyError::Internal(format!("Failed to serialize request body: {e}"))
            })?
        };

        // 确保 content-type 存在
        if !ordered_headers.contains_key(http::header::CONTENT_TYPE) {
            ordered_headers.insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/json"),
            );
        }

        apply_local_proxy_header_overrides(
            &mut ordered_headers,
            provider
                .meta
                .as_ref()
                .and_then(|meta| meta.local_proxy_request_overrides.as_ref()),
            is_copilot,
        );

        // 托管 OAuth 的 workspace 由账号绑定决定，覆盖客户端或本地代理配置的旧值。
        if let Some(ref account_id) = codex_oauth_account_id {
            if let Ok(value) = http::HeaderValue::from_str(account_id) {
                ordered_headers.insert("chatgpt-account-id", value);
            }
        }

        reject_proxy_placeholder_for_managed_account_upstream(&url, &ordered_headers)?;

        // 日志目标 URL 的脱敏分两种情形：
        // - 有已知密钥(log_secrets 非空)：记录脱敏后的完整 URL，剥 userinfo/query
        //   并抹掉已知密钥值，保留 host+path 便于诊断 base_url 配错路径导致的 404。
        // - 无已知密钥：凭据可能整个内嵌在 path 里且无从脱敏，只记 origin，
        //   避免默认 Info 级把形如 https://gw/<KEY>/v1 的 path 完整落盘。
        let target_for_log = if log_secrets.is_empty() {
            crate::redact_url_origin_for_log(&url)
        } else {
            crate::redact_url_for_log_with_secrets(&url, &log_secrets)
        };

        // 输出请求信息日志
        let tag = adapter.name();
        let request_model = filtered_body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("<none>");
        log::info!("[{tag}] >>> 请求目标: {target_for_log} (model={request_model})");
        log::debug!(
            "[{tag}] >>> 请求体已准备: bytes={}, hash={} (content omitted)",
            body_bytes.len(),
            short_value_hash(Some(&filtered_body))
        );

        // 确定超时
        let timeout = if self.non_streaming_timeout.is_zero() {
            std::time::Duration::from_secs(600) // 默认 600 秒
        } else {
            self.non_streaming_timeout
        };

        // 获取全局代理 URL
        let (upstream_proxy_url, raw_client_revision) =
            super::http_client::proxy_url_with_revision();

        // SOCKS5 代理不支持 CONNECT 隧道，需要用 reqwest
        let is_socks_proxy = upstream_proxy_url
            .as_deref()
            .map(|u| u.starts_with("socks5"))
            .unwrap_or(false);

        let preserve_exact_header_case = should_preserve_exact_header_case(
            adapter.name(),
            provider,
            resolved_claude_api_format.as_deref(),
            is_copilot,
        );

        // Capture immediately before each wire attempt, including rectifier
        // retries. A newer overlapping 429 must survive this attempt's success.
        let cooldown_epoch = self.router.cooldown_epoch();
        let trace = extensions.get::<RequestTrace>();
        if let Some(budget) = extensions.get::<super::request_budget::RecoveryBudget>() {
            budget.check()?;
            if let Some(trace) = trace {
                trace.recovery_budget(budget.remaining_ms());
            }
        }

        // All request-body transformations, overrides and history repair are complete.
        replay_policy.check_outgoing_body(&filtered_body);
        let observation = extensions.get::<Observation>().filter(|_| {
            !needs_transform
                && !is_copilot
                && !is_full_url
                && !codex_responses_to_chat
                && !codex_responses_to_anthropic
                && !codex_official_auth_passthrough
                // A Codex compaction can also target the ordinary Responses path.
                && !filtered_body["input"].as_array().is_some_and(|items| {
                    items.iter().any(|item| item["type"] == "compaction_trigger")
                })
        });
        // 发送请求
        let mut configuration_proof = None;
        let response = if is_socks_proxy || !preserve_exact_header_case {
            // OpenAI / Copilot / Codex 类后端不依赖原始 header 大小写；走 reqwest
            // 连接池，避免 raw TCP/TLS path 每次请求都重新握手。SOCKS5 也只能走 reqwest。
            log::debug!(
                "[Forwarder] Using pooled reqwest client (preserve_exact_header_case={preserve_exact_header_case}, socks_proxy={is_socks_proxy})"
            );
            let (client, client_revision) = if *replay_policy == ReplayPolicy::Stateful {
                super::http_client::stateful_responses_with_revision()
                    .map_err(ProxyError::ForwardFailed)?
            } else {
                super::http_client::get_with_revision()
            };
            let observation = observation
                .filter(|_| *app_type == AppType::Codex)
                .zip(client_revision);
            let mut request = client.request(method.clone(), &url);
            if request_is_streaming {
                // reqwest 的 timeout 是整请求超时；流式请求交给 response_processor
                // 的首包/静默期超时控制，避免长流被总时长误杀。
                request = request.timeout(std::time::Duration::from_secs(24 * 60 * 60));
            } else if !self.non_streaming_timeout.is_zero() {
                request = request.timeout(self.non_streaming_timeout);
            }
            for (key, value) in &ordered_headers {
                request = request.header(key, value);
            }
            if let Some(trace) = trace {
                trace.send(outbound_model.as_deref());
            }
            let send = async {
                let send = request.body(body_bytes).send();
                if observation.is_some() {
                    super::http_client::observe_redirect(send).await
                } else {
                    (send.await, false)
                }
            };
            let send_result = if request_is_streaming {
                let header_timeout = if self.streaming_first_byte_timeout.is_zero() {
                    timeout
                } else {
                    self.streaming_first_byte_timeout
                };
                tokio::time::timeout(header_timeout, send)
                    .await
                    .map_err(|_| {
                        ProxyError::Timeout(format!(
                            "流式响应首包超时: {}s（上游未返回响应头）",
                            header_timeout.as_secs()
                        ))
                    })?
            } else {
                send.await
            };
            let (send_result, redirected) = send_result;
            let reqwest_resp = send_result.map_err(map_reqwest_send_error)?;
            if let Some((observation, revision)) = observation {
                if reqwest_resp.status() == http::StatusCode::OK
                    && !redirected
                    && url::Url::parse(&url).as_ref() == Ok(reqwest_resp.url())
                {
                    // Prove the wire parameters without reading the database
                    // on the forwarding path. The workbench compares the saved side.
                    configuration_proof = observation.bind_attempt(
                        provider,
                        reqwest_resp.url(),
                        filtered_body.get("model").and_then(Value::as_str),
                        &ordered_headers,
                        revision,
                    );
                }
            }
            ProxyResponse::Reqwest(reqwest_resp)
        } else {
            // HTTP 代理或直连：走 hyper raw write（保持 header 大小写）
            // 如果有 HTTP 代理，hyper_client 会用 CONNECT 隧道穿过代理
            let uri: http::Uri = url.parse().map_err(|e| {
                ProxyError::ForwardFailed(format!("Invalid upstream URL ({target_for_log}): {e}"))
            })?;
            // The direct native Messages path has one destination and does
            // not follow redirects. Its request uses these finalized headers.
            let messages_proof = observation
                .zip(raw_client_revision)
                .filter(|_| {
                    *app_type == AppType::Claude
                        && upstream_proxy_url.is_none()
                        && resolved_claude_api_format.as_deref() == Some("anthropic")
                        && filtered_body["stream"] == true
                })
                .and_then(|(observation, revision)| {
                    let outbound_url = url::Url::parse(&url).ok()?;
                    // URL normalization must not silently change the raw path.
                    let raw_target = uri.path_and_query()?;
                    if outbound_url.path() != raw_target.path()
                        || outbound_url.query() != raw_target.query()
                    {
                        return None;
                    }
                    observation.bind_attempt(
                        provider,
                        &outbound_url,
                        filtered_body.get("model").and_then(Value::as_str),
                        &ordered_headers,
                        revision,
                    )
                });
            if let Some(trace) = trace {
                trace.send(outbound_model.as_deref());
            }
            let response = super::hyper_client::send_request(
                uri,
                &target_for_log,
                method.clone(),
                ordered_headers,
                extensions.clone(),
                body_bytes,
                if request_is_streaming
                    && super::request_budget::seconds(
                        super::request_budget::overrides(provider)
                            .and_then(|budget| budget.first_byte_timeout_secs),
                    )
                    .is_some()
                {
                    self.streaming_first_byte_timeout
                } else {
                    timeout
                },
                upstream_proxy_url.as_deref(),
            )
            .await?;
            configuration_proof = messages_proof;
            response
        };

        // 检查响应状态
        let status = response.status();

        if status.is_success() {
            let mut response = self
                .prepare_success_response_for_failover(response, request_is_streaming)
                .await?;
            if *replay_policy == ReplayPolicy::Replayable {
                response = super::codex_response_guard::inspect(
                    response,
                    self.streaming_first_byte_timeout,
                )
                .await?
            }
            // Streaming requests normally return SSE. If a compatible gateway
            // explicitly returns JSON instead, buffer and validate it inside the retry
            // loop as well so a 2xx Anthropic error envelope can still fail over. Do
            // not buffer unknown content types: some gateways omit the SSE header.
            if codex_responses_to_anthropic && (!request_is_streaming || response.is_json()) {
                response = self
                    .validate_codex_anthropic_success_response(response)
                    .await?;
            } else if matches!(
                resolved_claude_api_format.as_deref(),
                Some("openai_responses")
            ) {
                if !request_is_streaming || response.is_json() {
                    // Claude→Responses gateways can also return a semantic failure in an
                    // HTTP 2xx Response object. Validate buffered/JSON bodies inside the
                    // retry loop so an early failure can still select another provider.
                    response = self.validate_responses_success_response(response).await?;
                } else {
                    // Delay committing the downstream stream until the upstream emits
                    // either productive output or a valid non-failure terminal event.
                    // A response.failed/error before output remains failover-safe.
                    response = self.validate_responses_stream_start(response).await?;
                }
            }
            self.router
                .clear_cooldown_after_success(&provider.id, app_type.as_str(), cooldown_epoch)
                .await;
            Ok(ForwardResult {
                response,
                provider: provider.clone(),
                claude_api_format: resolved_claude_api_format,
                outbound_model,
                connection_guard: None,
                configuration_proof,
            })
        } else {
            let status_code = status.as_u16();
            // 错误响应同样可能被上游压缩（content-encoding）。reqwest 未启用任何
            // 自动解压 feature，这里拿到的是原始字节；不解压的话，压缩过的错误体会
            // 在 from_utf8 处变成非 UTF-8 而被丢弃，隐藏掉上游的限流/鉴权等详情。
            let encoding = get_content_encoding(response.headers());
            // bytes_with_limit 会消费 response；先提取 Retry-After 供 429 决策
            let retry_after_header = if status_code == 429 {
                super::error::retry_after_from_headers(response.headers())
            } else {
                None
            };
            let raw = response.bytes_with_limit(MAX_RESPONSE_BODY_BYTES).await?;
            let decoded = match encoding {
                Some(encoding) => {
                    match decompress_body_with_limit(&encoding, &raw, MAX_RESPONSE_BODY_BYTES) {
                        Ok(Some(decompressed)) => decompressed,
                        // 不支持的编码 / 解压失败 / 解压后超限：退回（已有上限的）
                        // 原始字节，尽量保留可读信息
                        _ => raw.to_vec(),
                    }
                }
                None => raw.to_vec(),
            };
            let body_text = String::from_utf8(decoded).ok();

            if status_code == 403 {
                if let Some(body) = body_text.as_deref() {
                    if super::error::is_billing_exhausted_body(body) {
                        return Err(ProxyError::BillingExhausted(body.to_string()));
                    }
                }
            }

            // 429 限流：携带 Retry-After 供等待重试决策
            if status_code == 429 {
                let parsed = body_text
                    .as_deref()
                    .and_then(|body| serde_json::from_str::<Value>(body).ok());
                let error = parsed.as_ref().and_then(|body| body.get("error"));
                if error.is_some_and(super::error::is_billing_error_object) {
                    return Err(ProxyError::BillingExhausted(
                        "Upstream reports exhausted billing quota".into(),
                    ));
                }
                return Err(ProxyError::RateLimited {
                    retry_after_secs: retry_after_header
                        .or_else(|| error.and_then(super::error::retry_after_from_error)),
                    body: body_text,
                });
            }

            Err(ProxyError::UpstreamError {
                status: status_code,
                body: body_text,
            })
        }
    }

    /// 故障转移开启时，成功不能只看上游响应头。
    ///
    /// - 非流式：先把完整 body 读到内存，读超时/连接中断会回到 retry loop 尝试下一家。
    /// - 流式：至少等首个 chunk 到达，避免上游返回 200 后一直不吐 SSE 时被误记成功。
    async fn prepare_success_response_for_failover(
        &self,
        response: ProxyResponse,
        request_is_streaming: bool,
    ) -> Result<ProxyResponse, ProxyError> {
        if request_is_streaming {
            return self.prime_streaming_response(response).await;
        }

        if self.non_streaming_timeout.is_zero() {
            return Ok(response);
        }

        let status = response.status();
        let headers = response.headers().clone();
        let body_timeout = self.non_streaming_timeout;
        let body = tokio::time::timeout(
            body_timeout,
            response.bytes_with_limit(MAX_RESPONSE_BODY_BYTES),
        )
        .await
        .map_err(|_| {
            ProxyError::Timeout(format!(
                "响应体读取超时: {}s（上游发完响应头后 body 未到达）",
                body_timeout.as_secs()
            ))
        })??;

        Ok(ProxyResponse::buffered(status, headers, body))
    }

    /// Some Anthropic-compatible gateways return an Anthropic error envelope with
    /// HTTP 2xx. Validate it inside the retry loop so the request can fail over to
    /// the next provider; the response transformer runs too late for that.
    async fn validate_codex_anthropic_success_response(
        &self,
        response: ProxyResponse,
    ) -> Result<ProxyResponse, ProxyError> {
        let status = response.status();
        let headers = response.headers().clone();
        let encoding = get_content_encoding(&headers);
        let raw = response.bytes_with_limit(MAX_RESPONSE_BODY_BYTES).await?;
        let decoded = match encoding {
            Some(encoding) => {
                match decompress_body_with_limit(&encoding, &raw, MAX_RESPONSE_BODY_BYTES) {
                    Ok(Some(decompressed)) => decompressed,
                    _ => raw.to_vec(),
                }
            }
            None => raw.to_vec(),
        };

        if let Some(message) = codex_anthropic_error_envelope_message(&decoded) {
            return Err(ProxyError::TransformError(format!(
                "Anthropic upstream returned a 2xx error envelope: {message}"
            )));
        }

        Ok(ProxyResponse::buffered(status, headers, raw))
    }

    async fn validate_responses_success_response(
        &self,
        response: ProxyResponse,
    ) -> Result<ProxyResponse, ProxyError> {
        let status = response.status();
        let headers = response.headers().clone();
        let encoding = get_content_encoding(&headers);
        let raw = response.bytes_with_limit(MAX_RESPONSE_BODY_BYTES).await?;
        let decoded = match encoding {
            Some(encoding) => {
                match decompress_body_with_limit(&encoding, &raw, MAX_RESPONSE_BODY_BYTES) {
                    Ok(Some(decompressed)) => decompressed,
                    _ => raw.to_vec(),
                }
            }
            None => raw.to_vec(),
        };

        if let Some(message) = responses_error_envelope_message(&decoded) {
            return Err(ProxyError::TransformError(format!(
                "Responses upstream returned a 2xx failure: {message}"
            )));
        }

        Ok(ProxyResponse::buffered(status, headers, raw))
    }

    async fn validate_responses_stream_start(
        &self,
        response: ProxyResponse,
    ) -> Result<ProxyResponse, ProxyError> {
        const MAX_PRIME_BYTES: usize = 256 * 1024;

        let status = response.status();
        let headers = response.headers().clone();
        let mut stream = Box::pin(response.bytes_stream());
        let mut replay_chunks: Vec<Bytes> = Vec::new();
        let mut parse_buffer = String::new();
        let mut utf8_remainder = Vec::new();

        loop {
            let next = if self.streaming_first_byte_timeout.is_zero() {
                stream.next().await
            } else {
                tokio::time::timeout(self.streaming_first_byte_timeout, stream.next())
                    .await
                    .map_err(|_| {
                        ProxyError::Timeout(format!(
                            "Responses stream produced no semantic output within {}s",
                            self.streaming_first_byte_timeout.as_secs()
                        ))
                    })?
            };

            let Some(chunk) = next else {
                if let Some(outcome) = inspect_responses_json_document(&parse_buffer) {
                    outcome?;
                    let replay = futures::stream::iter(replay_chunks.into_iter().map(Ok));
                    return Ok(ProxyResponse::streamed(status, headers, replay));
                }
                if !parse_buffer.trim().is_empty() {
                    if let Some(outcome) = inspect_responses_start_event(parse_buffer.trim()) {
                        outcome?;
                        let replay = futures::stream::iter(replay_chunks.into_iter().map(Ok));
                        return Ok(ProxyResponse::streamed(status, headers, replay));
                    }
                }
                return Err(ProxyError::ForwardFailed(
                    "Responses stream ended before producing output or a terminal event"
                        .to_string(),
                ));
            };
            let chunk = chunk.map_err(|error| {
                ProxyError::ForwardFailed(format!(
                    "Failed while validating Responses stream start: {error}"
                ))
            })?;
            crate::proxy::sse::append_utf8_safe(&mut parse_buffer, &mut utf8_remainder, &chunk);
            replay_chunks.push(chunk);

            // Some compatible gateways ignore `stream:true` and return a complete
            // Responses JSON document without a JSON content-type. Recognize that
            // shape before looking for SSE delimiters; pretty-printed JSON may itself
            // contain blank lines and must stay intact.
            if let Some(outcome) = inspect_responses_json_document(&parse_buffer) {
                outcome?;
                let replay = futures::stream::iter(replay_chunks.into_iter().map(Ok)).chain(stream);
                return Ok(ProxyResponse::streamed(status, headers, replay));
            }

            while let Some(block) = crate::proxy::sse::take_sse_block(&mut parse_buffer) {
                if let Some(outcome) = inspect_responses_start_event(&block) {
                    outcome?;
                    let replay =
                        futures::stream::iter(replay_chunks.into_iter().map(Ok)).chain(stream);
                    return Ok(ProxyResponse::streamed(status, headers, replay));
                }
            }

            if replay_chunks.iter().map(Bytes::len).sum::<usize>() >= MAX_PRIME_BYTES {
                log::warn!(
                    "[Claude/Responses] semantic stream priming exceeded {MAX_PRIME_BYTES} bytes; committing buffered stream"
                );
                let replay = futures::stream::iter(replay_chunks.into_iter().map(Ok)).chain(stream);
                return Ok(ProxyResponse::streamed(status, headers, replay));
            }
        }
    }

    async fn prime_streaming_response(
        &self,
        response: ProxyResponse,
    ) -> Result<ProxyResponse, ProxyError> {
        if self.streaming_first_byte_timeout.is_zero() {
            return Ok(response);
        }

        let status = response.status();
        let headers = response.headers().clone();
        let timeout = self.streaming_first_byte_timeout;
        let mut stream = Box::pin(response.bytes_stream());

        let first = tokio::time::timeout(timeout, stream.next())
            .await
            .map_err(|_| {
                ProxyError::Timeout(format!(
                    "流式响应首包超时: {}s（上游已返回响应头但未返回数据）",
                    timeout.as_secs()
                ))
            })?;

        let Some(first) = first else {
            return Err(ProxyError::ForwardFailed(
                "流式响应在首包到达前结束".to_string(),
            ));
        };

        let first =
            first.map_err(|e| ProxyError::ForwardFailed(format!("读取流式响应首包失败: {e}")))?;

        let replay = futures::stream::once(async move { Ok(first) }).chain(stream);
        Ok(ProxyResponse::streamed(status, headers, replay))
    }

    async fn resolve_claude_api_format(
        &self,
        provider: &Provider,
        body: &Value,
        is_copilot: bool,
    ) -> String {
        if !is_copilot {
            return super::providers::get_claude_api_format(provider).to_string();
        }

        let model = body.get("model").and_then(|value| value.as_str());
        if let Some(model_id) = model {
            if self
                .is_copilot_openai_vendor_model(provider, model_id)
                .await
            {
                return "openai_responses".to_string();
            }
        }

        "openai_chat".to_string()
    }

    /// 用 Copilot live `/models` 列表确认 model ID 真实可用，找不到时按 family 降级。
    /// 命中缓存后是同步的；首次请求或 5 min 缓存过期后会触发一次 HTTP。
    async fn apply_copilot_live_model_resolution(
        &self,
        provider: &Provider,
        body: &mut serde_json::Value,
    ) {
        let Some(model_id) = body.get("model").and_then(|v| v.as_str()) else {
            return;
        };
        let model_id = model_id.to_string();

        let Some(app_handle) = &self.app_handle else {
            return;
        };
        let copilot_state = app_handle.state::<CopilotAuthState>();
        let copilot_auth = copilot_state.0.read().await;
        let account_id = provider
            .meta
            .as_ref()
            .and_then(|m| m.managed_account_id_for("github_copilot"));

        let models_result = match account_id.as_deref() {
            Some(id) => copilot_auth.fetch_models_for_account(id).await,
            None => copilot_auth.fetch_models().await,
        };

        let models = match models_result {
            Ok(m) => m,
            Err(err) => {
                log::debug!("[Copilot] live model list unavailable, skip resolution: {err}");
                return;
            }
        };

        if let Some(resolved) =
            super::providers::copilot_model_map::resolve_against_models(&model_id, &models)
        {
            log::info!("[Copilot] live-model resolve: {model_id} → {resolved}");
            body["model"] = serde_json::Value::String(resolved);
        }
    }

    async fn is_copilot_openai_vendor_model(&self, provider: &Provider, model_id: &str) -> bool {
        let Some(app_handle) = &self.app_handle else {
            log::debug!("[Copilot] AppHandle unavailable, fallback to chat/completions");
            return false;
        };

        let copilot_state = app_handle.state::<CopilotAuthState>();
        let copilot_auth = copilot_state.0.read().await;
        let account_id = provider
            .meta
            .as_ref()
            .and_then(|m| m.managed_account_id_for("github_copilot"));

        let vendor_result = match account_id.as_deref() {
            Some(id) => {
                copilot_auth
                    .get_model_vendor_for_account(id, model_id)
                    .await
            }
            None => copilot_auth.get_model_vendor(model_id).await,
        };

        match vendor_result {
            Ok(Some(vendor)) => vendor.eq_ignore_ascii_case("openai"),
            Ok(None) => {
                log::debug!(
                    "[Copilot] Model vendor unavailable for {model_id}, fallback to chat/completions"
                );
                false
            }
            Err(err) => {
                log::warn!(
                    "[Copilot] Failed to resolve model vendor for {model_id}, fallback to chat/completions: {err}"
                );
                false
            }
        }
    }

    /// 429 等待重试的单 Provider 尝试上限。
    ///
    /// 防止上游持续返回小的 Retry-After（如恒为 1s）导致无限等待循环；
    /// 超限后放弃等待，错误走故障转移分类（换下一家 provider）。
    const MAX_RATE_LIMIT_RETRIES: u32 = 10;

    /// 同一 Provider 重试次数上限（与前端 0-10 的输入范围一致）。
    const MAX_SAME_PROVIDER_RETRIES: u32 = 10;

    /// 同一 Provider 重试的单次等待上限（毫秒，与前端 0-60000 的输入范围一致）。
    const MAX_SAME_PROVIDER_RETRY_BACKOFF_MS: u64 = 60_000;

    /// 同一 Provider 重试决策：第 `attempt` 次重试（从 1 起）是否进行、等待多久。
    ///
    /// 三道门同时满足才重试：
    /// 1. `categorize_proxy_error` 判为 Retryable（复用既有分类，不可重试的客户端错误
    ///    照旧直接返回）；
    /// 2. `is_transient_for_same_provider` 认为原样重发同一家有机会成功；
    /// 3. 不是整流器能处理的错误。中转常把 thinking 签名/budget 错误包成 5xx 返回，
    ///    原样重发必然再错，应直接交给循环外的整流逻辑改写请求体后重试。
    ///
    /// 返回 `Some(等待毫秒)` 表示重试，`None` 表示按原逻辑处理该错误（整流、换下一家或返回）。
    fn same_provider_retry_wait_ms(
        &self,
        error: &ProxyError,
        provider: &Provider,
        attempt: u32,
    ) -> Option<u64> {
        if attempt > self.same_provider_retries {
            return None;
        }
        if self.categorize_proxy_error(error, provider) != ErrorCategory::Retryable
            || !is_transient_for_same_provider(error)
        {
            return None;
        }
        let message = extract_error_message(error);
        if should_rectify_thinking_signature(message.as_deref(), &self.rectifier_config)
            || should_rectify_thinking_budget(message.as_deref(), &self.rectifier_config)
        {
            return None;
        }
        Some(same_provider_backoff_ms(
            self.same_provider_retry_backoff_ms,
            self.same_provider_retry_max_backoff_ms,
            attempt,
        ))
    }

    /// 429 等待重试决策：本次限流是否值得等待后重试同一 Provider。
    ///
    /// - 开关关闭 → 不等待
    /// - 尝试次数超过上限 → 不等待（转故障转移）
    /// - Retry-After 明确且 ≤ max_wait → 等待该时长
    /// - Retry-After 缺失/非法 → 指数退避兜底（attempt 从 1 起：1s, 2s, 4s... 封顶 30s）
    /// - Retry-After 超过 max_wait → 不等待（等待太久不如切备用）
    /// - Retry-After 为 0 → 视为缺失，走指数退避（见下方注释）
    ///
    /// 返回 `Some(等待秒数)` 表示可重试，`None` 表示放弃等待、走故障转移。
    fn rate_limit_wait_secs(
        &self,
        retry_after_secs: Option<u64>,
        rate_limit_attempt: u32,
    ) -> Option<u64> {
        if !self.rate_limit_retry_enabled {
            return None;
        }

        // 尝试上限：连续等待超过 MAX_RATE_LIMIT_RETRIES 次后放弃
        if rate_limit_attempt > Self::MAX_RATE_LIMIT_RETRIES {
            return None;
        }

        match retry_after_secs {
            // `Retry-After: 0` 与缺失同义：上游说"立刻可重试"，但立刻重试只会
            // 在同一个限流窗口上再撞一次。若上游持续这么回，10 次尝试会在毫秒级
            // 全部阵亡 —— 等于对已经在限流的上游做了一轮请求轰炸，与"等待重试
            // 是为了尊重限流"的初衷相反。按缺失处理，走指数退避。
            Some(secs) if secs > 0 && secs <= self.rate_limit_max_wait_secs => Some(secs),
            Some(secs) if secs > self.rate_limit_max_wait_secs => None,
            _ => {
                // 无 Retry-After：指数退避 2^(n-1)，封顶 30s
                let backoff = 1u64
                    .checked_shl(rate_limit_attempt.saturating_sub(1).min(5))
                    .unwrap_or(30)
                    .min(30);
                (backoff <= self.rate_limit_max_wait_secs).then_some(backoff)
            }
        }
    }

    fn categorize_proxy_error(&self, error: &ProxyError, provider: &Provider) -> ErrorCategory {
        // Authentication belongs to the Codex client for an official route.
        // Every retry would reuse the selected account's inbound Authorization
        // header against another card, so no official-route error may fail over.
        if super::providers::is_codex_official_provider(provider) {
            return ErrorCategory::NonRetryable;
        }

        // xAI OAuth mirrors the same rule for token acquisition: a local
        // AuthError means the managed account needs re-login. Failing over
        // would silently move the conversation off the selected Grok account
        // and poison the provider's health state for an account-level issue.
        if provider.is_xai_oauth() && matches!(error, ProxyError::AuthError(_)) {
            return ErrorCategory::NonRetryable;
        }

        match error {
            // 网络和上游错误：都应该尝试下一个供应商
            ProxyError::Timeout(_) => ErrorCategory::Retryable,
            ProxyError::ForwardFailed(_) => ErrorCategory::Retryable,
            ProxyError::ProviderUnhealthy(_) => ErrorCategory::Retryable,
            // 上游 HTTP 错误：按状态码分桶。
            //
            // 客户端请求自身有问题的状态码无论换哪个 provider 都会被拒绝，
            // 继续轮询只会放大错误率、污染熔断器健康度、浪费配额：
            //   400 Bad Request / 422 Unprocessable Entity   ← 请求体格式或语义错误
            //   405 Method Not Allowed / 406 Not Acceptable  ← 方法或 Accept 错误
            //   413 Payload Too Large / 414 URI Too Long     ← 客户端构造超限
            //   415 Unsupported Media Type                    ← Content-Type 错误
            //   501 Not Implemented                           ← 上游协议确实不支持
            //
            // 其他 4xx（401/403/404/408/409/429/451 等）和全部 5xx 都保留
            // Retryable —— 换一家 provider 可能持有不同的 key、配额、地域或模型映射。
            ProxyError::BillingExhausted(_) => ErrorCategory::Retryable,
            // 429：等待重试开关关闭或等待超限时，换下一家 provider 可能不受同一限流窗口约束
            ProxyError::RateLimited { .. } => ErrorCategory::Retryable,
            ProxyError::UpstreamError { status, .. } => match *status {
                400 | 405 | 406 | 413 | 414 | 415 | 422 | 501 => ErrorCategory::NonRetryable,
                _ => ErrorCategory::Retryable,
            },
            // Provider 级配置/转换问题：换一个 Provider 可能就能成功
            ProxyError::ConfigError(_) => ErrorCategory::Retryable,
            ProxyError::TransformError(_) => ErrorCategory::Retryable,
            ProxyError::AuthError(_) => ErrorCategory::Retryable,
            ProxyError::StreamIdleTimeout(_) => ErrorCategory::Retryable,
            // 无可用供应商：所有供应商都试过了，无法重试
            ProxyError::NoAvailableProvider => ErrorCategory::NonRetryable,
            // 其他错误（数据库/内部错误等）：不是换供应商能解决的问题
            _ => ErrorCategory::NonRetryable,
        }
    }
}

/// 从 ProxyError 中提取错误消息
fn extract_error_message(error: &ProxyError) -> Option<String> {
    match error {
        ProxyError::UpstreamError { body, .. } => body.clone(),
        _ => Some(summarize_proxy_error(error)),
    }
}

/// 检测 Provider 是否为 Bedrock（通过 CLAUDE_CODE_USE_BEDROCK 环境变量判断）
fn is_bedrock_provider(provider: &Provider) -> bool {
    provider
        .settings_config
        .get("env")
        .and_then(|e| e.get("CLAUDE_CODE_USE_BEDROCK"))
        .and_then(|v| v.as_str())
        .map(|v| v == "1")
        .unwrap_or(false)
}

/// 从触发故障转移的错误中提炼前端通知用的原因标识
fn failover_reason_label(error: &ProxyError) -> &'static str {
    match error {
        ProxyError::BillingExhausted(_) => "billing_exhausted",
        ProxyError::RateLimited { .. } => "rate_limited",
        _ => "provider_failed",
    }
}

/// 429 失败走故障转移时的保守冷却时长（秒）。
///
/// 与等待重试路径不同：这里没有"决定等几秒"、也不会 sleep，冷却只是
/// 给并发请求一个"别再来撞同一个窗口"的提示。取 Retry-After 原值
///（若有且合理），否则给 30s 保守值；0 值已在 `rate_limit_wait_secs`
/// 被视为缺失进入退避，所以这里 0 也按缺失处理。
fn rate_limit_cooling_for_rate_limited(error: &ProxyError) -> u64 {
    match error {
        ProxyError::RateLimited {
            retry_after_secs: Some(secs),
            ..
        } if *secs > 0 => (*secs).min(120),
        _ => 30,
    }
}

/// 同一 Provider 重试的退避时长（毫秒）：第 `attempt` 次（从 1 起）等待
/// `base * 2^(attempt-1)`，不超过 `max`。
///
/// 与 429 的 `rate_limit_wait_secs` 风格一致但独立实现：429 尊重 Retry-After，
/// 这里是纯退避。移位次数夹到 6（最多 64 倍）、乘法饱和，大次数不会溢出。
fn same_provider_backoff_ms(base_ms: u64, max_ms: u64, attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1).min(6);
    base_ms.saturating_mul(1u64 << shift).min(max_ms)
}

/// 原样重发同一家 Provider 是否有机会成功（白名单）。
///
/// `categorize_proxy_error` 的 Retryable 回答的是「换一家可能成功吗」，所以
/// 401/402/403/404 等也算 Retryable（另一家可能持有不同的 key、余额或模型）。对同一家
/// 原样重发，这类确定性失败只会原样复现、白白拖延换家，因此这里只放行瞬时故障：
/// 连接失败，以及上游 408/409/425 与 5xx。
///
/// 明确不放行的：
/// - 超时：这次已经等满了超时时长，同一家再等一轮只会把失败耗时翻倍（故障转移关闭时
///   单次兜底 600s），非流式读 body 超时还会让上游重复生成、重复计费。换家仍照旧；
/// - 429：由 rate_limit_retry_enabled 的等待重试单独管理；
/// - 额度耗尽、认证/配置错误、响应转换失败：同一份凭证、配置和请求体重发结果不变。
///
/// 新增的 ProxyError 变体默认不重试，需要时在这里显式列入。
fn is_transient_for_same_provider(error: &ProxyError) -> bool {
    match error {
        ProxyError::ForwardFailed(_) | ProxyError::ProviderUnhealthy(_) => true,
        ProxyError::UpstreamError { status, .. } => {
            matches!(*status, 408 | 409 | 425 | 500..=599)
        }
        _ => false,
    }
}

/// 从 429 错误中提取上游 Retry-After 原值（供冷却快照展示用）。
fn extract_rate_limited_retry_after(error: &ProxyError) -> Option<u64> {
    match error {
        ProxyError::RateLimited {
            retry_after_secs, ..
        } => *retry_after_secs,
        _ => None,
    }
}

fn build_retryable_failure_log(
    provider_name: &str,
    attempted_providers: usize,
    total_providers: usize,
    error: &ProxyError,
) -> (&'static str, String) {
    let error_summary = summarize_proxy_error(error);

    if total_providers <= 1 {
        (
            log_fwd::SINGLE_PROVIDER_FAILED,
            format!("Provider {provider_name} 请求失败: {error_summary}"),
        )
    } else {
        (
            log_fwd::PROVIDER_FAILED_RETRY,
            format!(
                "Provider {provider_name} 失败，继续尝试下一个 ({attempted_providers}/{total_providers}): {error_summary}"
            ),
        )
    }
}

fn build_terminal_failure_log(
    attempted_providers: usize,
    total_providers: usize,
    last_error: Option<&ProxyError>,
) -> Option<(&'static str, String)> {
    if total_providers <= 1 {
        return None;
    }

    let error_summary = last_error
        .map(summarize_proxy_error)
        .unwrap_or_else(|| "未知错误".to_string());

    Some((
        log_fwd::ALL_PROVIDERS_FAILED,
        format!(
            "已尝试 {attempted_providers}/{total_providers} 个 Provider，均失败。最后错误: {error_summary}"
        ),
    ))
}

fn summarize_proxy_error(error: &ProxyError) -> String {
    DiagnosticError::from(error).to_string()
}

fn split_endpoint_and_query(endpoint: &str) -> (&str, Option<&str>) {
    endpoint
        .split_once('?')
        .map_or((endpoint, None), |(path, query)| (path, Some(query)))
}

fn strip_beta_query(query: Option<&str>) -> Option<String> {
    let filtered = query.map(|query| {
        query
            .split('&')
            .filter(|pair| !pair.is_empty() && !pair.starts_with("beta="))
            .collect::<Vec<_>>()
            .join("&")
    });

    match filtered.as_deref() {
        Some("") | None => None,
        Some(_) => filtered,
    }
}

fn is_claude_messages_path(path: &str) -> bool {
    matches!(path, "/v1/messages" | "/claude/v1/messages")
}

fn rewrite_codex_responses_endpoint_to_chat(endpoint: &str) -> (String, Option<String>) {
    let (_path, query) = split_endpoint_and_query(endpoint);
    let passthrough_query = query.map(ToString::to_string);
    let target_path = "/chat/completions";
    let rewritten = match passthrough_query.as_deref() {
        Some(query) if !query.is_empty() => format!("{target_path}?{query}"),
        _ => target_path.to_string(),
    };

    (rewritten, passthrough_query)
}

/// Claude Code client fingerprint (used for Codex→Anthropic emulation to pass a
/// gateway's "Claude Code only" check).
const CLAUDE_CODE_USER_AGENT: &str = "claude-cli/1.0.119 (external, cli)";
const CLAUDE_CODE_SYSTEM_IDENTITY: &str =
    "You are Claude Code, Anthropic's official CLI for Claude.";

/// The Anthropic Messages API version string sent when the client does not
/// supply its own `anthropic-version`. Pinned by Anthropic's official docs
/// (docs.anthropic.com → API versioning); the contract test in
/// `transform_codex_anthropic` guards it so an accidental edit breaks CI.
pub(crate) const ANTHROPIC_API_VERSION: &str = "2023-06-01";

/// Insert the Claude Code identity as the first line before the `system` field in
/// the Anthropic request body.
///
/// Anthropic subscription/OAuth plans require the first system block to be exactly
/// this identity line. After conversion `system` is a string (from Codex
/// instructions); normalize it into an array here: [identity line, original system...].
fn prepend_claude_code_system_prompt(body: &mut Value) {
    let identity = serde_json::json!({ "type": "text", "text": CLAUDE_CODE_SYSTEM_IDENTITY });
    let mut blocks: Vec<Value> = vec![identity];
    match body.get("system") {
        Some(Value::String(existing)) if !existing.is_empty() => {
            blocks.push(serde_json::json!({ "type": "text", "text": existing }));
        }
        Some(Value::Array(existing)) => {
            // Idempotent: skip re-injection if the first block is already the identity line.
            if existing
                .first()
                .and_then(|b| b.get("text"))
                .and_then(|t| t.as_str())
                == Some(CLAUDE_CODE_SYSTEM_IDENTITY)
            {
                return;
            }
            blocks.extend(existing.iter().cloned());
        }
        _ => {}
    }
    body["system"] = Value::Array(blocks);
}

/// Headers a native Claude Code client never sends but the Codex/OpenAI CLI (and its
/// stainless SDK layer) do. Dropped for every Codex→Anthropic request so the upstream sees a
/// clean Anthropic client fingerprint. Centralized here so the set stays in one place and future
/// additions can't miss a code path. `key_str` is already lowercased by the http crate.
/// Whether `base_url` already ends in `endpoint_suffix` (e.g. `/v1/messages` or
/// `/chat/completions`), ignoring surrounding whitespace, any `?query`/`#fragment`, and a
/// trailing slash. Used to avoid double-appending the endpoint when a user pastes a full
/// URL but leaves the "full URL" switch off (`.../v1/messages` → `.../v1/messages/v1/messages`,
/// a non-retryable 400). `endpoint_suffix` must be lowercase.
fn base_url_is_full_endpoint(base_url: &str, endpoint_suffix: &str) -> bool {
    let trimmed = base_url.trim();
    // Match against the path only: a `?query`/`#fragment` on a full endpoint URL must not
    // hide the suffix (`.../v1/messages?beta=true` still ends in the endpoint).
    let path = match trimmed.split_once(['?', '#']) {
        Some((head, _)) => head,
        None => trimmed,
    };
    path.trim_end_matches('/')
        .to_ascii_lowercase()
        .ends_with(endpoint_suffix)
}

fn is_codex_client_fingerprint_header(key_str: &str) -> bool {
    matches!(
        key_str,
        "originator"
            | "session_id"
            | "session-id"
            | "thread-id"
            | "conversation_id"
            | "chatgpt-account-id"
            | "x-openai-subagent"
            | "x-client-request-id"
            | "openai-beta"
            | "openai-organization"
            | "openai-project"
    ) || key_str.starts_with("x-stainless-")
        || key_str.starts_with("x-codex-")
}

fn codex_anthropic_error_envelope_message(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    if value.get("type").and_then(Value::as_str) != Some("error") && value.get("error").is_none() {
        return None;
    }
    let error = value.get("error").unwrap_or(&value);
    let error_type = error.get("type").and_then(Value::as_str).unwrap_or("error");
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| error.to_string());
    Some(format!("{error_type}: {message}"))
}

fn responses_error_envelope_message(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let status = value.get("status").and_then(Value::as_str);
    let has_error = value.get("error").is_some_and(|error| !error.is_null());
    if !matches!(status, Some("failed" | "cancelled")) && !has_error {
        return None;
    }

    let error = value.get("error").unwrap_or(&value);
    let error_type = error
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| error.get("code").and_then(Value::as_str))
        .unwrap_or_else(|| status.unwrap_or("error"));
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .filter(|message| !message.trim().is_empty())
        .unwrap_or(match status {
            Some("cancelled") => "response generation was cancelled",
            _ => "response generation failed",
        });
    Some(format!("{error_type}: {message}"))
}

/// Prompt caching is part of the Codex→Anthropic protocol bridge rather than an
/// optional Bedrock optimizer. Codex requests do not contain Anthropic
/// `cache_control`, so keep bridge caching on by default while still honoring the
/// dedicated cache-injection switch. Injected breakpoints always use Anthropic's
/// standard 5-minute TTL.
fn codex_anthropic_cache_config(config: &OptimizerConfig) -> OptimizerConfig {
    OptimizerConfig {
        enabled: true,
        thinking_optimizer: false,
        cache_injection: config.cache_injection,
    }
}

/// A streaming request may receive a whole JSON document even when the gateway
/// omits `application/json`. `None` means either "not JSON" or "not complete yet";
/// a parsed document is safe to commit unless it is a semantic failure envelope.
fn inspect_responses_json_document(buffer: &str) -> Option<Result<(), ProxyError>> {
    let trimmed = buffer.trim();
    if !matches!(trimmed.as_bytes().first(), Some(b'{') | Some(b'[')) {
        return None;
    }
    let _: Value = serde_json::from_str(trimmed).ok()?;
    if let Some(message) = responses_error_envelope_message(trimmed.as_bytes()) {
        return Some(Err(ProxyError::TransformError(format!(
            "Responses upstream returned a 2xx failure: {message}"
        ))));
    }
    Some(Ok(()))
}

/// Inspect one complete Responses SSE block while the response is still inside
/// the retry loop. `None` means the event is lifecycle-only and priming should
/// continue; `Some(Ok(()))` means it is safe to commit/replay the stream.
fn inspect_responses_start_event(block: &str) -> Option<Result<(), ProxyError>> {
    let mut named_event = None;
    let mut data_lines = Vec::new();
    for line in block.lines() {
        if let Some(event) = crate::proxy::sse::strip_sse_field(line, "event") {
            named_event = Some(event.trim().to_string());
        } else if let Some(data) = crate::proxy::sse::strip_sse_field(line, "data") {
            data_lines.push(data);
        }
    }
    if data_lines.is_empty() {
        return None;
    }
    let value: Value = match serde_json::from_str(&data_lines.join("\n")) {
        Ok(value) => value,
        Err(_) => return None,
    };
    let event = named_event
        .as_deref()
        .filter(|event| !event.is_empty())
        .or_else(|| value.get("type").and_then(Value::as_str))
        .unwrap_or("");

    let response = value.get("response").unwrap_or(&value);
    if matches!(
        response.get("status").and_then(Value::as_str),
        Some("failed" | "cancelled")
    ) || response.get("error").is_some_and(|error| !error.is_null())
    {
        let error = response.get("error").unwrap_or(response);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| error.as_str())
            .unwrap_or("Responses upstream failed before output");
        let error_type = error
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| error.get("code").and_then(Value::as_str))
            .or_else(|| response.get("status").and_then(Value::as_str))
            .unwrap_or("upstream_error");
        return Some(Err(ProxyError::TransformError(format!(
            "Responses upstream {error_type}: {message}"
        ))));
    }

    match event {
        "response.failed" | "error" => {
            let error = response.get("error").unwrap_or(response);
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| error.as_str())
                .unwrap_or("Responses upstream emitted an error before output");
            let error_type = error
                .get("type")
                .and_then(Value::as_str)
                .or_else(|| error.get("code").and_then(Value::as_str))
                .unwrap_or("upstream_error");
            Some(Err(ProxyError::TransformError(format!(
                "Responses upstream {error_type}: {message}"
            ))))
        }
        "response.created" | "response.in_progress" | "response.queued" => None,
        "" => None,
        // Productive output, incomplete, and completed terminals are all safe to
        // expose. Mid-stream failures after this point are surfaced by the converter
        // but intentionally do not switch providers.
        _ => Some(Ok(())),
    }
}

/// Rewrite Codex's `/responses` (and variants) to Anthropic's `/v1/messages`, preserving the query.
fn rewrite_codex_responses_endpoint_to_anthropic(endpoint: &str) -> (String, Option<String>) {
    let (_path, query) = split_endpoint_and_query(endpoint);
    let passthrough_query = query.map(ToString::to_string);
    let target_path = "/v1/messages";
    let rewritten = match passthrough_query.as_deref() {
        Some(query) if !query.is_empty() => format!("{target_path}?{query}"),
        _ => target_path.to_string(),
    };

    (rewritten, passthrough_query)
}

fn rewrite_claude_transform_endpoint(
    endpoint: &str,
    api_format: &str,
    is_copilot: bool,
    body: &Value,
) -> (String, Option<String>) {
    let (path, query) = split_endpoint_and_query(endpoint);
    let passthrough_query = if is_claude_messages_path(path) {
        strip_beta_query(query)
    } else {
        query.map(ToString::to_string)
    };

    if !is_claude_messages_path(path) {
        return (endpoint.to_string(), passthrough_query);
    }

    if api_format == "gemini_native" {
        let model =
            super::providers::transform_gemini::extract_gemini_model(body).unwrap_or("unknown");
        // Accept both bare ids (`gemini-2.5-pro`) and the resource-name
        // form (`models/gemini-2.5-pro`) that Gemini SDKs emit. See
        // `normalize_gemini_model_id` for rationale.
        let model = super::gemini_url::normalize_gemini_model_id(model);
        let is_stream = body
            .get("stream")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let target_path = if is_stream {
            format!("/v1beta/models/{model}:streamGenerateContent")
        } else {
            format!("/v1beta/models/{model}:generateContent")
        };

        let rewritten_query = merge_query_params(
            passthrough_query.as_deref(),
            if is_stream { Some("alt=sse") } else { None },
        );

        let rewritten = match rewritten_query.as_deref() {
            Some(query) if !query.is_empty() => format!("{target_path}?{query}"),
            _ => target_path,
        };

        return (rewritten, rewritten_query);
    }

    let target_path = if is_copilot && api_format == "openai_responses" {
        "/v1/responses"
    } else if is_copilot {
        "/chat/completions"
    } else if api_format == "openai_responses" {
        "/v1/responses"
    } else {
        "/v1/chat/completions"
    };

    let rewritten = match passthrough_query.as_deref() {
        Some(query) if !query.is_empty() => format!("{target_path}?{query}"),
        _ => target_path.to_string(),
    };

    (rewritten, passthrough_query)
}

fn merge_query_params(base_query: Option<&str>, extra_param: Option<&str>) -> Option<String> {
    let mut params: Vec<String> = base_query
        .into_iter()
        .flat_map(|query| query.split('&'))
        .filter(|pair| !pair.is_empty())
        .filter(|pair| !pair.starts_with("alt="))
        .map(ToString::to_string)
        .collect();

    if let Some(extra_param) = extra_param {
        params.push(extra_param.to_string());
    }

    if params.is_empty() {
        None
    } else {
        Some(params.join("&"))
    }
}

fn append_query_to_full_url(base_url: &str, query: Option<&str>) -> String {
    match query {
        Some(query) if !query.is_empty() => {
            if base_url.contains('?') {
                format!("{base_url}&{query}")
            } else {
                format!("{base_url}?{query}")
            }
        }
        _ => base_url.to_string(),
    }
}

/// 决定 Gemini 的 `outbound_model`（真正发往上游的模型名，用于 usage 归因）。
///
/// **唯一可靠的真值来源就是最终拼装出的 URL**。无论走了哪条分支
/// （`endpoint_for_routing` 重写、full-URL 三重守卫改写、或两者都未生效），
/// URL 里的 `models/<id>` 段就是上游实际收到的模型名。
///
/// 反例（前两版实现）：按「alias 是否命中」或其改写结果推断，在 full-URL
/// 守卫拒绝改写时会声称物理名，而 URL 实际仍是逻辑模型名或被用户钉住的模型——
/// 归因与真实出站请求不一致。
///
/// 返回 `None` 表示 URL 中不存在模型段（如 list 端点 / 无模型段的终点地址），
/// 调用方应保留 body 派生的归因。
fn resolve_gemini_outbound_model(final_url: &str) -> Option<String> {
    crate::proxy::handler_context::extract_gemini_model_from_path(final_url)
}

/// 让 full-URL 模式的 Gemini 渠道也应用路径别名。
///
/// full-URL 模式的语义是"原样使用该 URL"，因此 url 拼装会只保留 `base_url`
/// 而丢弃 `effective_endpoint`；若该渠道同时命中了 alias，重写结果就会被静默
/// 忽略，重新出现「选路按逻辑模型过滤、URL 里却仍是逻辑模型名」的错位
/// （P6 修好了非 full-URL 路径，这一分支当时遗漏）。
///
/// 三重守卫，任一不满足即返回 `None`，保证非 alias 流量行为与引入前完全一致：
/// 1. 本渠道确实命中了 alias（`rewritten_endpoint` 为 `Some`）；
/// 2. 配置的 URL 里确实存在 `models/<id>` 段；
/// 3. 该段的模型名仍是本次请求的逻辑模型 —— 若用户把 URL 钉在另一个模型上，
///    视为有意为之，不擅自改写。
fn rewrite_gemini_full_url_for_alias(
    base_url: &str,
    requested_model: &str,
    rewritten_endpoint: Option<&str>,
) -> Option<String> {
    let physical_model =
        crate::proxy::handler_context::extract_gemini_model_from_path(rewritten_endpoint?)?;
    let configured_model = crate::proxy::handler_context::extract_gemini_model_from_path(base_url)?;
    if configured_model != requested_model {
        return None;
    }
    crate::proxy::handler_context::rewrite_gemini_model_in_path(base_url, &physical_model)
}

/// Derive the standalone Alpha Search endpoint from a Codex provider configured
/// with a complete Responses URL.
///
/// Full-URL mode normally means "use this exact URL". That is correct for the
/// request type it was configured for, but reusing a `/responses` URL for an
/// Alpha Search request silently posts the search payload to the wrong API. Only
/// rewrite URL shapes whose sibling endpoint is unambiguous; opaque full URLs
/// fail closed with a configuration error instead of leaking the search payload
/// to an unrelated route.
fn rewrite_codex_alpha_search_full_url(
    base_url: &str,
    request_query: Option<&str>,
) -> Result<String, ProxyError> {
    let trimmed = base_url.trim();
    let parsed = url::Url::parse(trimmed).map_err(|_| {
        ProxyError::ConfigError(
            "Codex Alpha Search requires a valid full Responses URL".to_string(),
        )
    })?;

    // Fragments are never sent in HTTP requests. Drop one before splitting the
    // query so an accidental fragment cannot move the incoming query behind `#`.
    let without_fragment = trimmed
        .split_once('#')
        .map_or(trimmed, |(head, _fragment)| head);
    let (url_without_query, base_query) = without_fragment
        .split_once('?')
        .map_or((without_fragment, None), |(head, query)| {
            (head, Some(query))
        });
    let url_without_query = url_without_query.trim_end_matches('/');

    let parsed_path = parsed.path().trim_end_matches('/').to_string();
    let suffix = if parsed_path.ends_with("/responses/compact") {
        "/responses/compact"
    } else if parsed_path.ends_with("/responses") {
        "/responses"
    } else {
        return Err(ProxyError::ConfigError(
            "Codex Alpha Search cannot derive /alpha/search from an opaque full URL; use a base URL or a full URL ending in /responses".to_string(),
        ));
    };

    let prefix_len = url_without_query
        .len()
        .checked_sub(suffix.len())
        .ok_or_else(|| ProxyError::ConfigError("Invalid Codex full URL".to_string()))?;
    let mut rewritten = format!("{}/alpha/search", &url_without_query[..prefix_len]);

    let request_query = request_query.filter(|query| !query.is_empty());
    let base_query = base_query.filter(|query| !query.is_empty());
    match (base_query, request_query) {
        (Some(base), Some(request)) => rewritten.push_str(&format!("?{base}&{request}")),
        (Some(base), None) => rewritten.push_str(&format!("?{base}")),
        (None, Some(request)) => rewritten.push_str(&format!("?{request}")),
        (None, None) => {}
    }

    Ok(rewritten)
}

fn build_codex_oauth_session_headers(
    session_id: &str,
) -> Vec<(http::HeaderName, http::HeaderValue)> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return Vec::new();
    }

    let mut headers = Vec::new();
    if let Ok(value) = http::HeaderValue::from_str(session_id) {
        headers.push((http::HeaderName::from_static("session_id"), value.clone()));
        headers.push((http::HeaderName::from_static("x-client-request-id"), value));
    }

    let window_id = format!("{session_id}:0");
    if let Ok(value) = http::HeaderValue::from_str(&window_id) {
        headers.push((http::HeaderName::from_static("x-codex-window-id"), value));
    }

    headers
}

fn reject_proxy_placeholder_for_managed_account_upstream(
    url: &str,
    headers: &http::HeaderMap,
) -> Result<(), ProxyError> {
    if !is_managed_account_upstream_url(url) || !headers_contain_proxy_placeholder(headers) {
        return Ok(());
    }

    Err(ProxyError::AuthError(
        "Managed account proxy auth was not resolved; PROXY_MANAGED must not be sent upstream"
            .to_string(),
    ))
}

fn is_managed_account_upstream_url(url: &str) -> bool {
    let Ok(uri) = url.parse::<http::Uri>() else {
        return false;
    };

    let Some(host) = uri.host().map(str::to_ascii_lowercase) else {
        return false;
    };

    host == "githubcopilot.com"
        || host.ends_with(".githubcopilot.com")
        || (host == "chatgpt.com" && uri.path().starts_with("/backend-api/codex"))
        || (host == "api.x.ai" && uri.path().starts_with("/v1/"))
}

fn headers_contain_proxy_placeholder(headers: &http::HeaderMap) -> bool {
    headers.values().any(|value| {
        value
            .to_str()
            .map(|value| value.contains(PROXY_AUTH_PLACEHOLDER))
            .unwrap_or(false)
    })
}

fn should_preserve_exact_header_case(
    adapter_name: &str,
    provider: &Provider,
    resolved_claude_api_format: Option<&str>,
    is_copilot: bool,
) -> bool {
    if matches!(adapter_name, "Codex" | "Gemini") {
        return false;
    }

    if is_copilot || provider.is_codex_oauth() || provider.is_xai_oauth() {
        return false;
    }

    matches!(resolved_claude_api_format, None | Some("anthropic"))
}

fn is_streaming_request(endpoint: &str, body: &Value, headers: &axum::http::HeaderMap) -> bool {
    if body
        .get("stream")
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
    {
        return true;
    }

    if endpoint.contains("streamGenerateContent") || endpoint.contains("alt=sse") {
        return true;
    }

    headers
        .get(axum::http::header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .map(|accept| accept.contains("text/event-stream"))
        .unwrap_or(false)
}

#[cfg(test)]
fn should_force_identity_encoding(
    endpoint: &str,
    body: &Value,
    headers: &axum::http::HeaderMap,
) -> bool {
    is_streaming_request(endpoint, body, headers)
}

fn map_reqwest_send_error(error: reqwest::Error) -> ProxyError {
    if error.is_timeout() {
        ProxyError::Timeout(format!("上游请求超时: {}", error.without_url()))
    } else if error.is_connect() {
        ProxyError::ForwardFailed(format!("上游连接失败: {}", error.without_url()))
    } else {
        ProxyError::ForwardFailed(format!("上游请求发送失败: {}", error.without_url()))
    }
}

fn apply_local_proxy_body_overrides(
    body: &mut Value,
    overrides: &LocalProxyRequestOverrides,
) -> bool {
    let Some(override_body) = overrides.body.as_ref() else {
        return false;
    };

    if !override_body.is_object() {
        log::warn!("[LocalProxyOverrides] Ignoring body override because it is not an object");
        return false;
    }

    merge_json_override(body, override_body)
}

fn merge_json_override(target: &mut Value, patch: &Value) -> bool {
    merge_json_override_inner(target, patch, true)
}

fn merge_json_override_inner(target: &mut Value, patch: &Value, is_top_level: bool) -> bool {
    match (target, patch) {
        (Value::Object(target_map), Value::Object(patch_map)) => {
            let mut changed = false;
            for (key, patch_value) in patch_map {
                if is_top_level && key == "stream" {
                    log::warn!(
                        "[LocalProxyOverrides] Ignoring body override for protected field: stream"
                    );
                    continue;
                }
                match target_map.get_mut(key) {
                    Some(target_value) => {
                        changed |= merge_json_override_inner(target_value, patch_value, false);
                    }
                    None => {
                        target_map.insert(key.clone(), patch_value.clone());
                        changed = true;
                    }
                }
            }
            changed
        }
        (target_value, patch_value) => {
            if target_value == patch_value {
                false
            } else {
                *target_value = patch_value.clone();
                true
            }
        }
    }
}

fn apply_local_proxy_header_overrides(
    headers: &mut http::HeaderMap,
    overrides: Option<&LocalProxyRequestOverrides>,
    is_copilot: bool,
) {
    if is_copilot {
        return;
    }

    let Some(header_overrides) = overrides.map(|overrides| &overrides.headers) else {
        return;
    };

    for (raw_name, raw_value) in header_overrides {
        let header_name = raw_name.trim().to_ascii_lowercase();
        if header_name.is_empty() {
            log::warn!("[LocalProxyOverrides] Ignoring header override with empty name");
            continue;
        }

        let Ok(name) = http::HeaderName::from_bytes(header_name.as_bytes()) else {
            log::warn!("[LocalProxyOverrides] Ignoring invalid header override name: {raw_name}");
            continue;
        };

        if is_protected_local_proxy_override_header(&name) {
            log::debug!(
                "[LocalProxyOverrides] Ignoring protected header override: {}",
                name.as_str()
            );
            continue;
        }

        let Ok(value) = http::HeaderValue::from_str(raw_value) else {
            log::warn!(
                "[LocalProxyOverrides] Ignoring invalid header override value for {}",
                name.as_str()
            );
            continue;
        };

        headers.insert(name, value);
    }
}

fn is_protected_local_proxy_override_header(name: &http::HeaderName) -> bool {
    matches!(
        name.as_str(),
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "proxy-authorization"
            | "proxy-authenticate"
            | "te"
            | "trailer"
            | "upgrade"
            | "accept-encoding"
            | "content-type"
            | "authorization"
            | "x-api-key"
            | "x-goog-api-key"
            | "chatgpt-account-id"
            | "session_id"
            | "x-client-request-id"
            | "x-codex-window-id"
            | "x-forwarded-host"
            | "x-forwarded-port"
            | "x-forwarded-proto"
            | "forwarded"
            | "cf-connecting-ip"
            | "cf-ipcountry"
            | "cf-ray"
            | "cf-visitor"
            | "true-client-ip"
            | "fastly-client-ip"
            | "x-azure-clientip"
            | "x-azure-fdid"
            | "x-azure-ref"
            | "akamai-origin-hop"
            | "x-akamai-config-log-detail"
            | "x-request-id"
            | "x-correlation-id"
            | "x-trace-id"
            | "x-amzn-trace-id"
            | "x-b3-traceid"
            | "x-b3-spanid"
            | "x-b3-parentspanid"
            | "x-b3-sampled"
            | "traceparent"
            | "tracestate"
    )
}

fn prepare_upstream_request_body(request_body: Value) -> Value {
    canonicalize_value(filter_private_params_with_whitelist(request_body, &[]))
}

fn log_prompt_cache_trace(
    app_type: &AppType,
    provider: &Provider,
    endpoint: &str,
    api_format: Option<&str>,
    body: &Value,
    session_client_provided: bool,
) {
    if !log::log_enabled!(log::Level::Debug) {
        return;
    }

    let prompt_cache_key = body
        .get("prompt_cache_key")
        .and_then(|value| value.as_str())
        .map(|key| format!("present(len={})", key.len()))
        .unwrap_or_else(|| "absent".to_string());
    let store = body
        .get("store")
        .map(value_for_log)
        .unwrap_or_else(|| "absent".to_string());
    let stream = body
        .get("stream")
        .map(value_for_log)
        .unwrap_or_else(|| "absent".to_string());
    let cache_controls = cache_control_summary(body);

    log::debug!(
        "[CacheTrace] app={}, provider={}, endpoint={}, api_format={}, session_client_provided={}, prompt_cache_key={}, store={}, stream={}, instructions_hash={}, system_hash={}, tools_hash={}, input_hash={}, messages_hash={}, include_hash={}, cache_controls={}, body_hash={}",
        app_type.as_str(),
        provider.id,
        // Gemini 的 endpoint 带 ?key=<API_KEY>；脱敏剥掉 query 再落盘。
        crate::redact_url_for_log(endpoint),
        api_format.unwrap_or("native"),
        session_client_provided,
        prompt_cache_key,
        store,
        stream,
        short_value_hash(body.get("instructions")),
        short_value_hash(body.get("system")),
        short_value_hash(body.get("tools")),
        short_value_hash(body.get("input")),
        short_value_hash(body.get("messages")),
        short_value_hash(body.get("include")),
        cache_controls,
        short_value_hash(Some(body)),
    );
}

fn cache_control_summary(value: &Value) -> String {
    fn walk(value: &Value, count: &mut usize, ttls: &mut std::collections::BTreeSet<String>) {
        match value {
            Value::Object(object) => {
                if let Some(cache_control) = object.get("cache_control") {
                    *count += 1;
                    let ttl = cache_control
                        .get("ttl")
                        .and_then(Value::as_str)
                        .unwrap_or("default");
                    ttls.insert(ttl.to_string());
                }
                for child in object.values() {
                    walk(child, count, ttls);
                }
            }
            Value::Array(items) => {
                for child in items {
                    walk(child, count, ttls);
                }
            }
            _ => {}
        }
    }

    let mut count = 0;
    let mut ttls = std::collections::BTreeSet::new();
    walk(value, &mut count, &mut ttls);
    format!(
        "count={count},ttls={}",
        if ttls.is_empty() {
            "none".to_string()
        } else {
            ttls.into_iter().collect::<Vec<_>>().join("|")
        }
    )
}

fn value_for_log(value: &Value) -> String {
    match value {
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => value.clone(),
        Value::Null => "null".to_string(),
        Value::Array(values) => format!("array(len={})", values.len()),
        Value::Object(values) => format!("object(len={})", values.len()),
    }
}

#[cfg(test)]
#[path = "forwarder_budget_tests.rs"]
mod request_budgets;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::provider::LocalProxyRequestOverrides;
    use axum::http::header::{HeaderValue, ACCEPT};
    use axum::http::HeaderMap;
    use bytes::Bytes;
    use http::StatusCode;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn test_provider_with_type(provider_type: Option<&str>) -> Provider {
        Provider {
            id: "provider-1".to_string(),
            name: "Provider 1".to_string(),
            settings_config: json!({}),
            website_url: None,
            category: None,
            created_at: None,
            sort_index: None,
            notes: None,
            meta: provider_type.map(|value| crate::provider::ProviderMeta {
                provider_type: Some(value.to_string()),
                ..Default::default()
            }),
            icon: None,
            icon_color: None,
            in_failover_queue: false,
        }
    }

    pub(super) fn test_forwarder(
        non_streaming_timeout: Duration,
        streaming_first_byte_timeout: Duration,
    ) -> RequestForwarder {
        let db = Arc::new(Database::memory().expect("memory db"));

        RequestForwarder {
            router: Arc::new(ProviderRouter::new(db.clone())),
            status: Arc::new(RwLock::new(ProxyStatus::default())),
            current_providers: Arc::new(RwLock::new(HashMap::new())),
            gemini_shadow: Arc::new(GeminiShadowStore::new()),
            codex_chat_history: Arc::new(CodexChatHistoryStore::default()),
            failover_manager: Arc::new(FailoverSwitchManager::new(db)),
            app_handle: None,
            current_provider_id_at_start: String::new(),
            session_id: String::new(),
            session_client_provided: false,
            rectifier_config: RectifierConfig::default(),
            optimizer_config: OptimizerConfig::default(),
            copilot_optimizer_config: CopilotOptimizerConfig::default(),
            non_streaming_timeout,
            streaming_first_byte_timeout,
            streaming_idle_timeout: 0,
            max_attempts: 1,
            rate_limit_retry_enabled: false,
            rate_limit_max_wait_secs: 120,
            same_provider_retries: 0,
            same_provider_retry_backoff_ms: 0,
            same_provider_retry_max_backoff_ms: 0,
            model_alias_index: None,
            model_alias_app_type: "",
        }
    }

    #[test]
    fn single_provider_retryable_log_uses_single_provider_code() {
        let error = ProxyError::UpstreamError {
            status: 429,
            body: Some(r#"{"error":{"message":"rate limit exceeded"}}"#.to_string()),
        };

        let (code, message) = build_retryable_failure_log("PackyCode-response", 1, 1, &error);

        assert_eq!(code, log_fwd::SINGLE_PROVIDER_FAILED);
        assert!(message.contains("Provider PackyCode-response 请求失败"));
        assert!(message.contains("RateLimited (HTTP 429)"));
        assert!(!message.contains("rate limit exceeded"));
        assert!(!message.contains("切换下一个"));
    }

    #[test]
    fn multi_provider_retryable_log_keeps_failover_wording() {
        let error = ProxyError::Timeout("upstream timed out after 30s".to_string());

        let (code, message) = build_retryable_failure_log("primary", 1, 3, &error);

        assert_eq!(code, log_fwd::PROVIDER_FAILED_RETRY);
        assert!(message.contains("继续尝试下一个 (1/3)"));
        assert!(message.contains("Timeout"));
        assert!(!message.contains("upstream timed out"));
    }

    #[test]
    fn single_provider_has_no_terminal_all_failed_log() {
        assert!(build_terminal_failure_log(1, 1, None).is_none());
    }

    #[test]
    fn multi_provider_terminal_log_contains_last_error_summary() {
        let error = ProxyError::ForwardFailed("connection reset by peer".to_string());

        let (code, message) =
            build_terminal_failure_log(2, 2, Some(&error)).expect("expected terminal log");

        assert_eq!(code, log_fwd::ALL_PROVIDERS_FAILED);
        assert!(message.contains("已尝试 2/2 个 Provider，均失败"));
        assert!(message.contains("Network"));
        assert!(!message.contains("connection reset by peer"));
    }

    #[test]
    fn canonical_json_sorts_object_keys_for_cache_trace_hashes() {
        let left = json!({
            "tools": [
                {
                    "parameters": {
                        "properties": {
                            "b": {"type": "string"},
                            "a": {"type": "number"}
                        },
                        "type": "object"
                    },
                    "name": "lookup"
                }
            ]
        });
        let right = json!({
            "tools": [
                {
                    "name": "lookup",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "a": {"type": "number"},
                            "b": {"type": "string"}
                        }
                    }
                }
            ]
        });

        assert_eq!(
            crate::proxy::json_canonical::canonical_json_string(&left),
            crate::proxy::json_canonical::canonical_json_string(&right)
        );
        assert_eq!(
            short_value_hash(Some(&left)),
            short_value_hash(Some(&right))
        );
    }

    #[test]
    fn prepare_upstream_request_body_filters_private_fields_and_canonicalizes_order() {
        let body = json!({
            "z": 1,
            "_internal": "drop",
            "tools": [
                {
                    "name": "lookup",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "_id": {
                                "_private_note": "drop",
                                "type": "string"
                            },
                            "b": {"type": "number"},
                            "a": {"type": "string"}
                        }
                    }
                }
            ],
            "a": 2
        });

        let prepared = prepare_upstream_request_body(body);

        assert!(prepared.get("_internal").is_none());
        assert!(prepared["tools"][0]["parameters"]["properties"]
            .get("_id")
            .is_some());
        assert!(prepared["tools"][0]["parameters"]["properties"]["_id"]
            .get("_private_note")
            .is_none());
        assert_eq!(
            serde_json::to_string(&prepared).unwrap(),
            r#"{"a":2,"tools":[{"name":"lookup","parameters":{"properties":{"_id":{"type":"string"},"a":{"type":"string"},"b":{"type":"number"}},"type":"object"}}],"z":1}"#
        );
    }

    #[test]
    fn local_proxy_body_overrides_deep_merge_final_body_without_stream() {
        let mut body = json!({
            "model": "before",
            "stream": false,
            "metadata": {
                "keep": true,
                "temperature": 1
            },
            "messages": [{ "role": "user", "content": "hello" }]
        });
        let overrides = LocalProxyRequestOverrides {
            headers: HashMap::new(),
            body: Some(json!({
                "model": "after",
                "stream": true,
                "metadata": {
                    "temperature": 0.2,
                    "top_p": 0.9
                },
                "messages": []
            })),
        };

        assert!(apply_local_proxy_body_overrides(&mut body, &overrides));

        assert_eq!(body["model"], "after");
        assert_eq!(body["stream"], false);
        assert_eq!(body["metadata"]["keep"], true);
        assert_eq!(body["metadata"]["temperature"], 0.2);
        assert_eq!(body["metadata"]["top_p"], 0.9);
        assert_eq!(body["messages"], json!([]));
    }

    #[test]
    fn local_proxy_header_overrides_replace_allowed_headers_only() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::USER_AGENT,
            http::HeaderValue::from_static("original"),
        );
        headers.insert(
            http::header::AUTHORIZATION,
            http::HeaderValue::from_static("Bearer good"),
        );
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );

        let overrides = LocalProxyRequestOverrides {
            headers: HashMap::from([
                ("User-Agent".to_string(), "custom".to_string()),
                ("X-Test".to_string(), "ok".to_string()),
                ("Authorization".to_string(), "Bearer bad".to_string()),
                ("Content-Type".to_string(), "text/plain".to_string()),
                ("X-Bad".to_string(), "bad\nvalue".to_string()),
            ]),
            body: None,
        };

        apply_local_proxy_header_overrides(&mut headers, Some(&overrides), false);

        assert_eq!(
            headers
                .get(http::header::USER_AGENT)
                .and_then(|value| value.to_str().ok()),
            Some("custom")
        );
        assert_eq!(
            headers
                .get(http::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer good")
        );
        assert_eq!(
            headers
                .get(http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(
            headers.get("x-test").and_then(|value| value.to_str().ok()),
            Some("ok")
        );
        assert!(headers.get("x-bad").is_none());
    }

    #[test]
    fn local_proxy_header_overrides_are_skipped_for_copilot() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::USER_AGENT,
            http::HeaderValue::from_static("copilot"),
        );
        let overrides = LocalProxyRequestOverrides {
            headers: HashMap::from([("User-Agent".to_string(), "custom".to_string())]),
            body: None,
        };

        apply_local_proxy_header_overrides(&mut headers, Some(&overrides), true);

        assert_eq!(
            headers
                .get(http::header::USER_AGENT)
                .and_then(|value| value.to_str().ok()),
            Some("copilot")
        );
    }

    #[tokio::test]
    async fn non_streaming_success_is_buffered_before_marking_provider_successful() {
        let forwarder = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
        let response = ProxyResponse::streamed(
            StatusCode::OK,
            HeaderMap::new(),
            futures::stream::once(async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Ok::<Bytes, std::io::Error>(Bytes::from_static(b"{\"ok\":true}"))
            }),
        );

        let prepared = forwarder
            .prepare_success_response_for_failover(response, false)
            .await
            .expect("response should be buffered");

        assert_eq!(
            prepared
                .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
                .await
                .unwrap(),
            Bytes::from_static(b"{\"ok\":true}")
        );
    }

    #[tokio::test]
    async fn non_streaming_body_read_error_is_retryable_before_success_record() {
        let forwarder = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
        let response = ProxyResponse::streamed(
            StatusCode::OK,
            HeaderMap::new(),
            futures::stream::once(async {
                Err::<Bytes, std::io::Error>(std::io::Error::other("body boom"))
            }),
        );

        let err = match forwarder
            .prepare_success_response_for_failover(response, false)
            .await
        {
            Ok(_) => panic!("body read errors should fail the attempt"),
            Err(err) => err,
        };

        assert!(matches!(err, ProxyError::ForwardFailed(_)));
    }

    #[tokio::test]
    async fn streaming_success_primes_first_chunk_and_replays_it() {
        let forwarder = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
        let response = ProxyResponse::streamed(
            StatusCode::OK,
            HeaderMap::new(),
            futures::stream::iter(vec![
                Ok::<Bytes, std::io::Error>(Bytes::from_static(b"first")),
                Ok::<Bytes, std::io::Error>(Bytes::from_static(b"second")),
            ]),
        );

        let prepared = forwarder
            .prepare_success_response_for_failover(response, true)
            .await
            .expect("stream should be primed");

        assert_eq!(
            prepared
                .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
                .await
                .unwrap(),
            Bytes::from_static(b"firstsecond")
        );
    }

    #[tokio::test]
    async fn streaming_first_chunk_error_is_retryable_before_success_record() {
        let forwarder = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
        let response = ProxyResponse::streamed(
            StatusCode::OK,
            HeaderMap::new(),
            futures::stream::once(async {
                Err::<Bytes, std::io::Error>(std::io::Error::other("first chunk boom"))
            }),
        );

        let err = match forwarder
            .prepare_success_response_for_failover(response, true)
            .await
        {
            Ok(_) => panic!("first chunk errors should fail the attempt"),
            Err(err) => err,
        };

        assert!(matches!(err, ProxyError::ForwardFailed(_)));
    }

    #[test]
    fn codex_oauth_session_headers_match_codex_cache_identity() {
        let headers = build_codex_oauth_session_headers("session-123");
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.insert(name, value);
        }

        assert_eq!(
            map.get("session_id"),
            Some(&HeaderValue::from_static("session-123"))
        );
        assert_eq!(
            map.get("x-client-request-id"),
            Some(&HeaderValue::from_static("session-123"))
        );
        assert_eq!(
            map.get("x-codex-window-id"),
            Some(&HeaderValue::from_static("session-123:0"))
        );
    }

    #[test]
    fn managed_account_upstream_rejects_proxy_managed_placeholder_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer PROXY_MANAGED"),
        );

        let err = reject_proxy_placeholder_for_managed_account_upstream(
            "https://api.githubcopilot.com/chat/completions",
            &headers,
        )
        .expect_err("placeholder should be rejected before upstream");

        assert!(matches!(
            err,
            ProxyError::AuthError(message) if message.contains("PROXY_MANAGED")
        ));

        let xai_err = reject_proxy_placeholder_for_managed_account_upstream(
            "https://api.x.ai/v1/responses",
            &headers,
        )
        .expect_err("xAI placeholder should be rejected before upstream");
        assert!(matches!(
            xai_err,
            ProxyError::AuthError(message) if message.contains("PROXY_MANAGED")
        ));
    }

    #[test]
    fn codex_oauth_upstream_rejects_proxy_managed_placeholder_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer PROXY_MANAGED"),
        );

        let err = reject_proxy_placeholder_for_managed_account_upstream(
            "https://chatgpt.com/backend-api/codex/responses",
            &headers,
        )
        .expect_err("placeholder should be rejected before upstream");

        assert!(matches!(
            err,
            ProxyError::AuthError(message) if message.contains("PROXY_MANAGED")
        ));
    }

    #[test]
    fn non_managed_upstream_allows_proxy_managed_placeholder_guard() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer PROXY_MANAGED"),
        );

        reject_proxy_placeholder_for_managed_account_upstream(
            "https://api.example.com/v1/messages",
            &headers,
        )
        .expect("guard is scoped to managed-account upstreams");
    }

    #[test]
    fn exact_header_case_preserved_for_native_claude_only() {
        let provider = test_provider_with_type(None);

        assert!(should_preserve_exact_header_case(
            "Claude",
            &provider,
            Some("anthropic"),
            false
        ));
        assert!(!should_preserve_exact_header_case(
            "Claude",
            &provider,
            Some("openai_responses"),
            false
        ));
        assert!(!should_preserve_exact_header_case(
            "Codex", &provider, None, false
        ));
        assert!(!should_preserve_exact_header_case(
            "Gemini", &provider, None, false
        ));
    }

    #[test]
    fn exact_header_case_skipped_for_codex_oauth_and_copilot() {
        let codex_oauth = test_provider_with_type(Some("codex_oauth"));
        let copilot = test_provider_with_type(Some("github_copilot"));

        assert!(!should_preserve_exact_header_case(
            "Claude",
            &codex_oauth,
            Some("openai_responses"),
            false
        ));
        assert!(!should_preserve_exact_header_case(
            "Claude",
            &copilot,
            Some("openai_chat"),
            true
        ));
    }

    #[test]
    fn rewrite_claude_transform_endpoint_strips_beta_for_chat_completions() {
        let (endpoint, passthrough_query) = rewrite_claude_transform_endpoint(
            "/v1/messages?beta=true&foo=bar",
            "openai_chat",
            false,
            &json!({ "model": "gpt-5.4" }),
        );

        assert_eq!(endpoint, "/v1/chat/completions?foo=bar");
        assert_eq!(passthrough_query.as_deref(), Some("foo=bar"));
    }

    #[test]
    fn rewrite_claude_transform_endpoint_strips_beta_for_responses() {
        let (endpoint, passthrough_query) = rewrite_claude_transform_endpoint(
            "/claude/v1/messages?beta=true&x-id=1",
            "openai_responses",
            false,
            &json!({ "model": "gpt-5.4" }),
        );

        assert_eq!(endpoint, "/v1/responses?x-id=1");
        assert_eq!(passthrough_query.as_deref(), Some("x-id=1"));
    }

    #[test]
    fn rewrite_codex_responses_endpoint_to_chat_preserves_query() {
        let (endpoint, passthrough_query) =
            rewrite_codex_responses_endpoint_to_chat("/v1/responses?foo=bar");

        assert_eq!(endpoint, "/chat/completions?foo=bar");
        assert_eq!(passthrough_query.as_deref(), Some("foo=bar"));
    }

    #[test]
    fn prepend_claude_code_system_prompt_from_string() {
        let mut body = json!({ "system": "You are a Codex agent." });
        prepend_claude_code_system_prompt(&mut body);
        let system = body["system"].as_array().unwrap();
        assert_eq!(system[0]["text"], CLAUDE_CODE_SYSTEM_IDENTITY);
        assert_eq!(system[1]["text"], "You are a Codex agent.");
    }

    #[test]
    fn prepend_claude_code_system_prompt_when_absent() {
        let mut body = json!({});
        prepend_claude_code_system_prompt(&mut body);
        let system = body["system"].as_array().unwrap();
        assert_eq!(system.len(), 1);
        assert_eq!(system[0]["text"], CLAUDE_CODE_SYSTEM_IDENTITY);
    }

    #[test]
    fn prepend_claude_code_system_prompt_is_idempotent() {
        let mut body = json!({ "system": "orig" });
        prepend_claude_code_system_prompt(&mut body);
        prepend_claude_code_system_prompt(&mut body);
        let system = body["system"].as_array().unwrap();
        assert_eq!(system.len(), 2);
        assert_eq!(system[0]["text"], CLAUDE_CODE_SYSTEM_IDENTITY);
        assert_eq!(system[1]["text"], "orig");
    }

    #[test]
    fn rewrite_codex_responses_endpoint_to_anthropic_preserves_query() {
        let (endpoint, passthrough_query) =
            rewrite_codex_responses_endpoint_to_anthropic("/responses?x=1");
        assert_eq!(endpoint, "/v1/messages?x=1");
        assert_eq!(passthrough_query.as_deref(), Some("x=1"));

        let (endpoint, _) = rewrite_codex_responses_endpoint_to_anthropic("/v1/responses");
        assert_eq!(endpoint, "/v1/messages");
    }

    #[test]
    fn codex_anthropic_full_endpoint_guard_avoids_double_messages() {
        // On the Codex→Anthropic path a base URL already ending in `/v1/messages` (switch
        // off) must be treated as a full endpoint by the real `base_url_is_full_endpoint`.

        // Without the guard, build_url would concatenate the pasted endpoint with the
        // rewritten `/v1/messages` target, producing a broken double suffix.
        use super::super::providers::ProviderAdapter;
        let doubled = super::super::providers::CodexAdapter::new()
            .build_url("https://host.example/v1/messages", "/v1/messages");
        assert_eq!(doubled, "https://host.example/v1/messages/v1/messages");

        // With the guard, the pasted URL is used verbatim (plus preserved query). Includes
        // query/fragment/whitespace suffixes, which must not hide the endpoint (fix: a base
        // like `.../v1/messages?beta=true` previously evaded the suffix check).
        for base in [
            "https://host.example/v1/messages",
            "https://host.example/v1/messages/",
            "https://host.example/api/v1/messages", // prefixed gateway
            "https://host.example/v1/messages?beta=true",
            "https://host.example/v1/messages/?beta=true",
            "https://host.example/v1/messages#frag",
            "  https://host.example/v1/messages  ",
        ] {
            assert!(
                base_url_is_full_endpoint(base, "/v1/messages"),
                "expected full-endpoint match: {base:?}"
            );
        }
        assert_eq!(
            append_query_to_full_url("https://host.example/v1/messages", Some("x=1")),
            "https://host.example/v1/messages?x=1"
        );
        // A base URL that already carries its own query is preserved verbatim (no double
        // `/v1/messages`, query kept).
        assert_eq!(
            append_query_to_full_url("https://host.example/v1/messages?beta=true", None),
            "https://host.example/v1/messages?beta=true"
        );

        // A non-endpoint base (origin/prefix) must NOT match, so build_url still appends.
        assert!(!base_url_is_full_endpoint(
            "https://host.example",
            "/v1/messages"
        ));
        assert!(!base_url_is_full_endpoint(
            "https://host.example/v1",
            "/v1/messages"
        ));
        // The shared helper also backs the Chat path's `/chat/completions` guard.
        assert!(base_url_is_full_endpoint(
            "https://host.example/v1/chat/completions?api-version=2024",
            "/chat/completions"
        ));
    }

    #[test]
    fn codex_client_fingerprint_headers_are_dropped_for_anthropic_upstreams() {
        // Codex/OpenAI fingerprints a native Claude Code client never sends → must drop.
        for header in [
            "originator",
            "session_id",
            "session-id",
            "thread-id",
            "conversation_id",
            "chatgpt-account-id",
            "x-openai-subagent",
            "x-client-request-id",
            "x-codex-window-id",
            "openai-beta",
            "openai-organization",
            "openai-project",
            "x-stainless-lang",
            "x-stainless-runtime",
            "x-codex-turn-id",
        ] {
            assert!(
                is_codex_client_fingerprint_header(header),
                "expected {header} to be dropped while impersonating Claude Code"
            );
        }

        // Headers a real Claude Code client sends (or that the forwarder rebuilds) must
        // NOT be caught by the denylist.
        for header in [
            "anthropic-version",
            "anthropic-beta",
            "user-agent",
            "accept",
            "content-type",
            "x-app",
        ] {
            assert!(
                !is_codex_client_fingerprint_header(header),
                "{header} must be preserved while impersonating Claude Code"
            );
        }
    }

    #[test]
    fn codex_anthropic_2xx_error_envelope_is_detected_for_failover() {
        let body = br#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#;
        assert_eq!(
            codex_anthropic_error_envelope_message(body).as_deref(),
            Some("overloaded_error: busy")
        );
        assert!(
            codex_anthropic_error_envelope_message(br#"{"type":"message","content":[]}"#).is_none()
        );
    }

    // Contract: the anthropic-version fallback must match the value documented in
    // Anthropic's official API-versioning docs. Both the Claude transform path and
    // the Codex→Anthropic bridge send this when the client omits the header; a
    // wrong value hard-400s on every Anthropic-compatible gateway.
    #[test]
    fn anthropic_api_version_contract() {
        assert_eq!(super::ANTHROPIC_API_VERSION, "2023-06-01");
    }

    #[test]
    fn responses_2xx_failure_is_detected_for_failover() {
        assert_eq!(
            responses_error_envelope_message(
                br#"{"status":"failed","error":{"type":"server_error","message":"busy"},"output":[]}"#
            )
            .as_deref(),
            Some("server_error: busy")
        );
        assert_eq!(
            responses_error_envelope_message(br#"{"status":"cancelled","output":[]}"#).as_deref(),
            Some("cancelled: response generation was cancelled")
        );
        assert!(responses_error_envelope_message(
            br#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[]}"#
        )
        .is_none());
        assert!(responses_error_envelope_message(
            br#"{"status":"completed","error":null,"output":[]}"#
        )
        .is_none());
    }

    #[test]
    fn responses_stream_start_semantic_failure_is_retryable() {
        let created = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}"
        );
        assert!(inspect_responses_start_event(created).is_none());

        let failed = concat!(
            "event: response.failed\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"type\":\"server_error\",\"message\":\"boom\"}}}"
        );
        assert!(matches!(
            inspect_responses_start_event(failed),
            Some(Err(ProxyError::TransformError(message))) if message.contains("boom")
        ));

        let delta = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}"
        );
        assert!(matches!(inspect_responses_start_event(delta), Some(Ok(()))));
    }

    #[test]
    fn responses_stream_start_accepts_unlabelled_whole_json() {
        assert!(matches!(
            inspect_responses_json_document(
                r#"{
                    "status": "completed",

                    "output": []
                }"#
            ),
            Some(Ok(()))
        ));
        assert!(inspect_responses_json_document(r#"{"status":"completed""#).is_none());

        let failed = inspect_responses_json_document(
            r#"{"status":"failed","error":{"message":"backend unavailable"}}"#,
        );
        assert!(
            matches!(failed, Some(Err(ProxyError::TransformError(message))) if message.contains("backend unavailable"))
        );
    }

    #[test]
    fn codex_anthropic_cache_is_default_on_but_honors_sub_switch() {
        let default = codex_anthropic_cache_config(&OptimizerConfig::default());
        assert!(default.enabled);
        assert!(default.cache_injection);

        let disabled = codex_anthropic_cache_config(&OptimizerConfig {
            cache_injection: false,
            ..OptimizerConfig::default()
        });
        assert!(disabled.enabled);
        assert!(!disabled.cache_injection);
    }

    #[test]
    fn invalid_client_history_is_not_retryable() {
        let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
        let provider = test_provider_with_type(None);
        assert_eq!(
            forwarder.categorize_proxy_error(
                &ProxyError::InvalidRequest("invalid historical tool arguments".to_string()),
                &provider,
            ),
            ErrorCategory::NonRetryable
        );
    }

    #[test]
    fn official_codex_failures_are_not_retryable() {
        let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
        let mut provider = test_provider_with_type(None);
        provider.id = "codex-official".to_string();
        provider.category = Some("official".to_string());

        for error in [
            ProxyError::AuthError("restart Codex".to_string()),
            ProxyError::UpstreamError {
                status: 401,
                body: None,
            },
            ProxyError::UpstreamError {
                status: 403,
                body: None,
            },
            ProxyError::UpstreamError {
                status: 429,
                body: None,
            },
            ProxyError::Timeout("timeout".to_string()),
        ] {
            assert_eq!(
                forwarder.categorize_proxy_error(&error, &provider),
                ErrorCategory::NonRetryable
            );
        }
    }

    #[test]
    fn xai_oauth_token_auth_failures_are_not_retryable() {
        let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
        let provider = test_provider_with_type(Some("xai_oauth"));

        // 本地取 token 失败 = 账号级问题（需重新登录），failover 无济于事
        assert_eq!(
            forwarder.categorize_proxy_error(
                &ProxyError::AuthError("xAI OAuth 认证失败".to_string()),
                &provider,
            ),
            ErrorCategory::NonRetryable
        );
        // 上游 401/403 保持 Retryable：换 provider 可能持有可用的 key
        assert_eq!(
            forwarder.categorize_proxy_error(
                &ProxyError::UpstreamError {
                    status: 401,
                    body: None,
                },
                &provider,
            ),
            ErrorCategory::Retryable
        );
    }

    #[test]
    fn official_codex_rejects_stale_proxy_placeholder_with_restart_hint() {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer PROXY_MANAGED"),
        );
        let mut provider = test_provider_with_type(None);
        provider.id = "codex-official".to_string();
        provider.category = Some("official".to_string());
        let error = validate_codex_official_authorization(&headers, &provider, None, None)
            .expect_err("stale placeholder must be rejected");
        assert!(matches!(error, ProxyError::AuthError(message) if message.contains("重启 Codex")));
    }

    #[test]
    fn managed_codex_official_rejects_a_different_session_account() {
        let mut provider = test_provider_with_type(Some("codex_oauth"));
        provider.category = Some("official".to_string());
        provider.meta.as_mut().expect("provider meta").auth_binding =
            Some(crate::provider::AuthBinding {
                source: crate::provider::AuthBindingSource::ManagedAccount,
                auth_provider: Some("codex_oauth".to_string()),
                account_id: Some("local-account-b".to_string()),
            });

        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer account-a-token"),
        );
        headers.insert(
            "chatgpt-account-id",
            HeaderValue::from_static("workspace-shared"),
        );
        let error = validate_codex_official_authorization(
            &headers,
            &provider,
            Some("workspace-shared"),
            Some(false),
        )
        .expect_err("another user's bearer in the same workspace must be rejected");
        assert!(matches!(error, ProxyError::AuthError(message) if message.contains("重启 Codex")));

        validate_codex_official_authorization(
            &headers,
            &provider,
            Some("workspace-shared"),
            Some(true),
        )
        .expect("the selected account may pass through");
    }

    #[test]
    fn rewrite_codex_responses_compact_endpoint_to_chat_preserves_query() {
        let (endpoint, passthrough_query) =
            rewrite_codex_responses_endpoint_to_chat("/v1/responses/compact?foo=bar");

        assert_eq!(endpoint, "/chat/completions?foo=bar");
        assert_eq!(passthrough_query.as_deref(), Some("foo=bar"));
    }

    #[test]
    fn rewrite_claude_transform_endpoint_uses_copilot_path() {
        let (endpoint, passthrough_query) = rewrite_claude_transform_endpoint(
            "/v1/messages?beta=true&x-id=1",
            "anthropic",
            true,
            &json!({ "model": "claude-sonnet-4-6" }),
        );

        assert_eq!(endpoint, "/chat/completions?x-id=1");
        assert_eq!(passthrough_query.as_deref(), Some("x-id=1"));
    }

    #[test]
    fn rewrite_claude_transform_endpoint_uses_copilot_responses_path() {
        let (endpoint, passthrough_query) = rewrite_claude_transform_endpoint(
            "/v1/messages?beta=true&x-id=1",
            "openai_responses",
            true,
            &json!({ "model": "gpt-5.4" }),
        );

        assert_eq!(endpoint, "/v1/responses?x-id=1");
        assert_eq!(passthrough_query.as_deref(), Some("x-id=1"));
    }

    #[test]
    fn rewrite_claude_transform_endpoint_maps_gemini_generate_content() {
        let (endpoint, passthrough_query) = rewrite_claude_transform_endpoint(
            "/v1/messages?beta=true&x-id=1",
            "gemini_native",
            false,
            &json!({ "model": "gemini-2.5-pro" }),
        );

        assert_eq!(
            endpoint,
            "/v1beta/models/gemini-2.5-pro:generateContent?x-id=1"
        );
        assert_eq!(passthrough_query.as_deref(), Some("x-id=1"));
    }

    /// Regression: body.model arriving as the resource-name form
    /// `models/gemini-2.5-pro` must not produce a doubled
    /// `/v1beta/models/models/...` path.
    #[test]
    fn rewrite_claude_transform_endpoint_strips_gemini_model_resource_prefix() {
        let (endpoint, _) = rewrite_claude_transform_endpoint(
            "/v1/messages",
            "gemini_native",
            false,
            &json!({ "model": "models/gemini-2.5-pro" }),
        );

        assert_eq!(endpoint, "/v1beta/models/gemini-2.5-pro:generateContent");
    }

    #[test]
    fn rewrite_claude_transform_endpoint_maps_gemini_streaming() {
        let (endpoint, passthrough_query) = rewrite_claude_transform_endpoint(
            "/v1/messages?beta=true",
            "gemini_native",
            false,
            &json!({ "model": "gemini-2.5-flash", "stream": true }),
        );

        assert_eq!(
            endpoint,
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
        assert_eq!(passthrough_query.as_deref(), Some("alt=sse"));
    }

    #[test]
    fn append_query_to_full_url_preserves_existing_query_string() {
        let url = append_query_to_full_url("https://relay.example/api?foo=bar", Some("x-id=1"));

        assert_eq!(url, "https://relay.example/api?foo=bar&x-id=1");
    }

    #[test]
    fn alpha_search_rewrites_known_full_responses_urls() {
        let cases = [
            (
                "https://relay.example/v1/responses",
                "https://relay.example/v1/alpha/search?client_version=0.144.6",
            ),
            (
                "https://relay.example/backend-api/codex/responses/compact/",
                "https://relay.example/backend-api/codex/alpha/search?client_version=0.144.6",
            ),
            (
                "https://relay.example/custom/%2F/v1/responses?api-version=2026-07",
                "https://relay.example/custom/%2F/v1/alpha/search?api-version=2026-07&client_version=0.144.6",
            ),
        ];

        for (base_url, expected) in cases {
            assert_eq!(
                rewrite_codex_alpha_search_full_url(base_url, Some("client_version=0.144.6"))
                    .expect("known Responses full URL should be rewritable"),
                expected
            );
        }
    }

    #[test]
    fn alpha_search_rejects_opaque_full_url_instead_of_misrouting_payload() {
        let error = rewrite_codex_alpha_search_full_url(
            "https://relay.example/custom/rpc-endpoint",
            Some("client_version=0.144.6"),
        )
        .expect_err("opaque endpoint must fail closed");

        assert!(matches!(
            error,
            ProxyError::ConfigError(message)
                if message.contains("cannot derive /alpha/search")
        ));
    }

    #[test]
    fn build_gemini_native_url_uses_origin_when_base_ends_with_v1beta() {
        let url = crate::proxy::gemini_url::build_gemini_native_url(
            "https://generativelanguage.googleapis.com/v1beta",
            "/v1beta/models/gemini-2.5-pro:generateContent",
        );

        assert_eq!(
            url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent"
        );
    }

    #[test]
    fn build_gemini_native_url_uses_origin_when_base_already_contains_models_prefix() {
        let url = crate::proxy::gemini_url::build_gemini_native_url(
            "https://generativelanguage.googleapis.com/v1beta/models",
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse",
        );

        assert_eq!(
            url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
    }

    #[test]
    fn resolve_gemini_native_url_keeps_opaque_full_url_as_is() {
        let url = crate::proxy::gemini_url::resolve_gemini_native_url(
            "https://relay.example/custom/generate-content",
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse",
            true,
        );

        assert_eq!(url, "https://relay.example/custom/generate-content?alt=sse");
    }

    #[test]
    fn force_identity_for_stream_flag_requests() {
        let headers = HeaderMap::new();

        assert!(should_force_identity_encoding(
            "/v1/responses",
            &json!({ "stream": true }),
            &headers
        ));
    }

    #[test]
    fn force_identity_for_gemini_stream_endpoints() {
        let headers = HeaderMap::new();

        assert!(should_force_identity_encoding(
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            &json!({ "model": "gemini-2.5-pro" }),
            &headers
        ));
    }

    #[test]
    fn streaming_request_detects_gemini_sse_without_body_stream_flag() {
        let headers = HeaderMap::new();

        assert!(is_streaming_request(
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            &json!({ "model": "gemini-2.5-pro" }),
            &headers
        ));
    }

    #[test]
    fn force_identity_for_sse_accept_header() {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));

        assert!(should_force_identity_encoding(
            "/v1/responses",
            &json!({ "model": "gpt-5" }),
            &headers
        ));
    }

    #[test]
    fn non_streaming_requests_allow_automatic_compression() {
        let headers = HeaderMap::new();

        assert!(!should_force_identity_encoding(
            "/v1/responses",
            &json!({ "model": "gpt-5" }),
            &headers
        ));
    }

    // ==================== Copilot 动态 endpoint 路由相关测试 ====================

    /// 验证 is_copilot 检测逻辑：通过 provider_type 判断
    #[test]
    fn copilot_detection_via_provider_type() {
        use crate::provider::{Provider, ProviderMeta};

        let provider = Provider {
            id: "test".to_string(),
            name: "Test Copilot".to_string(),
            settings_config: serde_json::json!({}),
            website_url: None,
            category: None,
            created_at: None,
            sort_index: None,
            notes: None,
            meta: Some(ProviderMeta {
                provider_type: Some("github_copilot".to_string()),
                ..Default::default()
            }),
            icon: None,
            icon_color: None,
            in_failover_queue: false,
        };

        let is_copilot = provider
            .meta
            .as_ref()
            .and_then(|m| m.provider_type.as_deref())
            == Some("github_copilot");

        assert!(is_copilot, "应该通过 provider_type 检测为 Copilot");
    }

    /// 验证 is_copilot 检测逻辑：通过 base_url 判断
    #[test]
    fn copilot_detection_via_base_url() {
        let base_url = "https://api.githubcopilot.com";
        let is_copilot = base_url.contains("githubcopilot.com");
        assert!(is_copilot, "应该通过 base_url 检测为 Copilot");

        let non_copilot_url = "https://api.anthropic.com";
        let is_not_copilot = non_copilot_url.contains("githubcopilot.com");
        assert!(!is_not_copilot, "非 Copilot URL 不应被检测为 Copilot");
    }

    /// 验证企业版 endpoint（不包含 githubcopilot.com）场景下 is_copilot 仍然正确
    #[test]
    fn copilot_detection_for_enterprise_endpoint() {
        use crate::provider::{Provider, ProviderMeta};

        // 企业版场景：provider_type 是 github_copilot，但 base_url 可能是企业内部域名
        let provider = Provider {
            id: "enterprise".to_string(),
            name: "Enterprise Copilot".to_string(),
            settings_config: serde_json::json!({}),
            website_url: None,
            category: None,
            created_at: None,
            sort_index: None,
            notes: None,
            meta: Some(ProviderMeta {
                provider_type: Some("github_copilot".to_string()),
                ..Default::default()
            }),
            icon: None,
            icon_color: None,
            in_failover_queue: false,
        };

        let enterprise_base_url = "https://copilot-api.corp.example.com";

        // is_copilot 应该通过 provider_type 检测成功，即使 base_url 不包含 githubcopilot.com
        let is_copilot = provider
            .meta
            .as_ref()
            .and_then(|m| m.provider_type.as_deref())
            == Some("github_copilot")
            || enterprise_base_url.contains("githubcopilot.com");

        assert!(
            is_copilot,
            "企业版 Copilot 应该通过 provider_type 被正确检测"
        );
    }

    /// 验证动态 endpoint 替换条件
    #[test]
    fn dynamic_endpoint_replacement_conditions() {
        // 条件：is_copilot && !is_full_url
        let test_cases = [
            (true, false, true, "Copilot + 非 full_url 应该替换"),
            (true, true, false, "Copilot + full_url 不应替换"),
            (false, false, false, "非 Copilot 不应替换"),
            (false, true, false, "非 Copilot + full_url 不应替换"),
        ];

        for (is_copilot, is_full_url, should_replace, desc) in test_cases {
            let will_replace = is_copilot && !is_full_url;
            assert_eq!(will_replace, should_replace, "{desc}");
        }
    }

    // ===== P3: forwarder 层 media 开关回归测试 =====
    // 验证 gate 在 forwarder 这一层的"接线"，而非 media_sanitizer 纯函数本身。

    fn forwarder_with_rectifier(config: RectifierConfig) -> RequestForwarder {
        let mut fwd = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
        fwd.rectifier_config = config;
        fwd
    }

    fn forwarder_with_rate_limit_retry(enabled: bool, max_wait_secs: u64) -> RequestForwarder {
        let mut fwd = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
        fwd.rate_limit_retry_enabled = enabled;
        fwd.rate_limit_max_wait_secs = max_wait_secs;
        fwd
    }

    pub(super) fn codex_api_provider(id: &str, base: &str) -> Provider {
        Provider::with_id(
            id.to_string(),
            id.to_string(),
            json!({"base_url":base,"auth":{"OPENAI_API_KEY":"fake-codex-key"}}),
            None,
        )
    }

    async fn codex_compat_upstream() -> (
        String,
        Arc<tokio::sync::Mutex<Vec<Value>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let app = axum::Router::new().fallback(move |axum::Json(body): axum::Json<Value>| {
            let recorded = recorded.clone();
            async move {
                let contains_ciphertext = body.to_string().contains("opaque-upstream-ciphertext");
                let streaming = body["stream"] == true;
                recorded.lock().await.push(body);
                if contains_ciphertext {
                    (StatusCode::OK, [("content-type","text/event-stream")],
                        "event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"invalid_encrypted_content\",\"message\":\"cannot decrypt history\"}}\n\nevent: response.failed\ndata: {\"type\":\"response.failed\"}\n\n".to_string())
                } else if streaming {
                    (StatusCode::OK, [("content-type","text/event-stream")],
                        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_clean\",\"status\":\"completed\",\"output\":[]}}\n\n".to_string())
                } else {
                    (StatusCode::OK, [("content-type","application/json")],
                        r#"{"id":"resp_clean","object":"response","status":"completed","output":[]}"#.to_string())
                }
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, requests, handle)
    }

    fn encrypted_codex_history() -> Value {
        json!({"model":"example-model","stream":true,"input":[
            {"type":"agent_message","content":[
                {"type":"input_text","text":"keep the handoff"},
                {"type":"encrypted_content","encrypted_content":"opaque-upstream-ciphertext"}
            ]}
        ]})
    }

    pub(super) async fn send_codex(
        fwd: &RequestForwarder,
        body: Value,
        providers: Vec<Provider>,
    ) -> Result<ForwardResult, ForwardError> {
        fwd.forward_with_retry(
            &AppType::Codex,
            http::Method::POST,
            "/responses",
            body,
            HeaderMap::new(),
            Extensions::new(),
            providers,
        )
        .await
    }

    #[tokio::test]
    async fn stateful_codex_http_failure_is_not_replayed_or_failed_over() {
        let hits = Arc::new(AtomicUsize::new(0));
        let observed = hits.clone();
        let app = axum::Router::new().fallback(move || {
            observed.fetch_add(1, Ordering::SeqCst);
            async {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    r#"{"error":{"code":"server_error"}}"#,
                )
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut fwd = test_forwarder(Duration::from_secs(3), Duration::from_secs(3))
            .with_same_provider_retry(2, 1, 1);
        fwd.max_attempts = 2;
        let cases = [
            json!({"background":true}),
            json!({"previous_response_id":"resp_existing"}),
            json!({"conversation":"conv_existing"}),
            json!({"context_management":[{"type":"compaction"}]}),
            json!({"input":[{"type":"item_reference","id":"item_existing"}]}),
            json!({"tools":[{"type":"mcp","server_label":"external"}]}),
            json!({"tools":[{"type":"web_search"}]}),
        ];
        for (index, extra) in cases.iter().enumerate() {
            let mut body = json!({"model":"synthetic","input":"run once"});
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let result = send_codex(
                &fwd,
                body,
                vec![
                    codex_api_provider("a", &base),
                    codex_api_provider("b", &base),
                ],
            )
            .await;
            assert!(matches!(
                result,
                Err(ForwardError {
                    error: ProxyError::UpstreamError { status: 503, .. },
                    ..
                })
            ));
            assert_eq!(
                hits.load(Ordering::SeqCst),
                index + 1,
                "a stateful request was replayed: {extra}"
            );
            // Reset only to exercise each protocol shape with both candidates.
            fwd.router.reset_provider_breaker("a", "codex").await;
        }
        upstream.abort();
        assert!(
            fwd.router
                .get_circuit_breaker_stats("b", "codex")
                .await
                .is_none(),
            "fallback provider was touched"
        );
    }

    #[tokio::test]
    async fn stateful_codex_429_keeps_wait_hint_without_replaying_or_penalizing_health() {
        let hits = Arc::new(AtomicUsize::new(0));
        let observed = hits.clone();
        let app = axum::Router::new().fallback(move || {
            observed.fetch_add(1, Ordering::SeqCst);
            async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("retry-after", "1")],
                    r#"{"error":{"code":"rate_limit_exceeded"}}"#,
                )
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut fwd = test_forwarder(Duration::from_secs(3), Duration::from_secs(3));
        fwd.rate_limit_retry_enabled = true;
        fwd.rate_limit_max_wait_secs = 5;
        fwd.max_attempts = 2;
        let outcome = tokio::time::timeout(
            Duration::from_millis(750),
            send_codex(
                &fwd,
                json!({"model":"synthetic","background":true,"input":"run once"}),
                vec![
                    codex_api_provider("a", &base),
                    codex_api_provider("b", &base),
                ],
            ),
        )
        .await;
        upstream.abort();
        let result = outcome.expect("unsafe retry must not sleep");
        assert!(matches!(
            result,
            Err(ForwardError {
                error: ProxyError::RateLimited {
                    retry_after_secs: Some(1),
                    ..
                },
                ..
            })
        ));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(fwd.status.read().await.rate_limit_wait_count, 0);
        assert!(fwd.status.read().await.rate_limit_waiting.is_none());
        let stats = fwd
            .router
            .get_circuit_breaker_stats("a", "codex")
            .await
            .unwrap();
        assert_eq!(stats.failed_requests, 0);
        assert_eq!(stats.half_open_probes, 0);
        assert!(fwd.router.rate_limit_cooldown_secs("a", "codex").await > 0);
    }

    #[tokio::test]
    async fn stateful_codex_disconnect_does_not_repeat_a_potentially_executed_request() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let observed = hits.clone();
        let upstream = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = vec![0; 4096];
                let _ = socket.read(&mut bytes).await;
                observed.fetch_add(1, Ordering::SeqCst);
                drop(socket);
            }
        });
        let mut fwd = test_forwarder(Duration::from_secs(3), Duration::from_secs(3))
            .with_same_provider_retry(2, 1, 1);
        fwd.max_attempts = 2;
        let result = send_codex(
            &fwd,
            json!({"model":"synthetic","background":true,"input":"run once"}),
            vec![
                codex_api_provider("a", &base),
                codex_api_provider("b", &base),
            ],
        )
        .await;
        upstream.abort();
        assert!(result.is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            fwd.router
                .get_circuit_breaker_stats("a", "codex")
                .await
                .unwrap()
                .failed_requests,
            1
        );
    }

    #[tokio::test]
    async fn earlier_success_cannot_clear_a_newer_concurrent_rate_limit() {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let entered_tx = Arc::new(tokio::sync::Mutex::new(Some(entered_tx)));
        let release = Arc::new(tokio::sync::Notify::new());
        let upstream_release = release.clone();
        let app = axum::Router::new().fallback(move || {
            let entered_tx = entered_tx.clone();
            let release = upstream_release.clone();
            async move {
                if let Some(sender) = entered_tx.lock().await.take() { let _ = sender.send(()); }
                release.notified().await;
                axum::Json(json!({"id":"resp_earlier","object":"response","status":"completed","output":[]}))
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let fwd = Arc::new(test_forwarder(
            Duration::from_secs(3),
            Duration::from_secs(3),
        ));
        let request_fwd = fwd.clone();
        let request = tokio::spawn(async move {
            send_codex(
                &request_fwd,
                json!({"model":"synthetic","input":"earlier"}),
                vec![codex_api_provider("a", &base)],
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(2), entered_rx)
            .await
            .unwrap()
            .unwrap();
        fwd.router
            .note_rate_limited("a", "codex", 30, Some(30))
            .await;
        release.notify_one();
        let result = request.await.unwrap();
        upstream.abort();
        assert!(result.is_ok());
        assert!(
            fwd.router.rate_limit_cooldown_secs("a", "codex").await > 0,
            "a success started before the 429 erased its cooldown"
        );
    }

    #[tokio::test]
    async fn http_quota_exhaustion_skips_wait_and_can_fail_over_once() {
        let hits = Arc::new(AtomicUsize::new(0));
        let observed = hits.clone();
        let app = axum::Router::new().fallback(move || {
            let call = observed.fetch_add(1, Ordering::SeqCst);
            async move {
                if call == 0 {
                    (StatusCode::TOO_MANY_REQUESTS, axum::Json(json!({"error":{"type":"rate_limit_error","code":"insufficient_quota","message":"private billing detail"}})))
                } else {
                    (StatusCode::OK, axum::Json(json!({"id":"resp_fallback","object":"response","status":"completed","output":[]})))
                }
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut fwd = test_forwarder(Duration::from_secs(3), Duration::from_secs(3))
            .with_same_provider_retry(2, 1, 1);
        fwd.rate_limit_retry_enabled = true;
        fwd.rate_limit_max_wait_secs = 5;
        fwd.max_attempts = 2;
        let result = send_codex(
            &fwd,
            json!({"model":"synthetic","input":"hello"}),
            vec![
                codex_api_provider("exhausted", &base),
                codex_api_provider("fallback", &base),
            ],
        )
        .await
        .ok()
        .expect("uses fallback without waiting");
        upstream.abort();
        assert_eq!(result.provider.id, "fallback");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(fwd.status.read().await.rate_limit_wait_count, 0);
        let stats = fwd
            .router
            .get_circuit_breaker_stats("exhausted", "codex")
            .await
            .unwrap();
        assert!(stats.fatal);
        assert_eq!(stats.failed_requests, 1);
        assert_eq!(
            fwd.router
                .rate_limit_cooldown_secs("exhausted", "codex")
                .await,
            0
        );
    }

    #[tokio::test]
    async fn http_rate_limit_hints_respect_body_fallback_header_precedence_and_overflow() {
        for (header_values, error, expected) in [
            (
                vec![],
                json!({"retry_after_seconds":null,"retry_after":"17"}),
                17,
            ),
            (
                vec!["bad", "11", "23"],
                json!({"retry_after_seconds":3}),
                23,
            ),
            (
                vec!["9999999999999999999999999"],
                json!({"retry_after_seconds":1}),
                u64::MAX,
            ),
        ] {
            let hits = Arc::new(AtomicUsize::new(0));
            let observed = hits.clone();
            let app = axum::Router::new().fallback(move || {
                observed.fetch_add(1, Ordering::SeqCst);
                let header_values = header_values.clone();
                let mut error = error.clone();
                error["code"] = json!("rate_limit_exceeded");
                error["message"] = json!("quota exceeded words are not a billing code");
                async move {
                    let mut builder = axum::response::Response::builder()
                        .status(StatusCode::TOO_MANY_REQUESTS)
                        .header("content-type", "application/json");
                    for value in header_values {
                        builder = builder.header("retry-after", value);
                    }
                    builder
                        .body(axum::body::Body::from(json!({"error":error}).to_string()))
                        .unwrap()
                }
            });
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut fwd = test_forwarder(Duration::from_secs(3), Duration::from_secs(3));
            fwd.rate_limit_retry_enabled = true;
            fwd.rate_limit_max_wait_secs = 5;
            let result = send_codex(
                &fwd,
                json!({"model":"synthetic","input":"hello"}),
                vec![codex_api_provider("a", &base)],
            )
            .await;
            upstream.abort();
            assert!(
                matches!(result, Err(ForwardError { error: ProxyError::RateLimited { retry_after_secs: Some(seconds), .. }, .. }) if seconds == expected)
            );
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            assert_eq!(fwd.status.read().await.rate_limit_wait_count, 0);
        }
    }

    #[tokio::test]
    async fn codex_compatibility_recovers_nested_ciphertext_for_unlisted_api_hosts() {
        for streaming in [false, true] {
            let (base, requests, upstream) = codex_compat_upstream().await;
            let original = encrypted_codex_history();
            let mut body = original.clone();
            body["stream"] = json!(streaming);
            let mut fwd = test_forwarder(Duration::from_secs(10), Duration::from_secs(10));
            fwd.rectifier_config.codex_responses_compatibility = true;
            let result = send_codex(
                &fwd,
                body.clone(),
                vec![codex_api_provider("unlisted", &base)],
            )
            .await;
            assert!(
                result.is_ok(),
                "repair should produce a successful Responses request"
            );
            let sent = requests.lock().await;
            assert_eq!(
                sent.len(),
                1,
                "preventive repair should need only one upstream request"
            );
            assert_eq!(
                sent[0]["input"][0]["content"],
                json!([{"type":"input_text","text":"keep the handoff"}])
            );
            assert_eq!(body["input"], original["input"]);
            upstream.abort();
        }
    }

    #[tokio::test]
    async fn codex_compatibility_disabled_and_master_off_preserve_history() {
        for (enabled, compat) in [(true, false), (false, true)] {
            let (base, requests, upstream) = codex_compat_upstream().await;
            let mut fwd = test_forwarder(Duration::from_secs(10), Duration::from_secs(10));
            fwd.rectifier_config.enabled = enabled;
            fwd.rectifier_config.codex_responses_compatibility = compat;
            let body = encrypted_codex_history();
            let result = send_codex(
                &fwd,
                body.clone(),
                vec![codex_api_provider("unlisted", &base)],
            )
            .await;
            // The response guard reports a deterministic gateway error without
            // changing request history or retrying it when cleanup is disabled.
            assert!(matches!(
                result,
                Err(ForwardError {
                    error: ProxyError::UpstreamError { status: 400, .. },
                    ..
                })
            ));
            assert_eq!(requests.lock().await.len(), 1);
            assert_eq!(requests.lock().await[0]["input"], body["input"]);
            upstream.abort();
        }
    }

    #[tokio::test]
    async fn codex_compatibility_rejects_compaction_before_network_or_failover() {
        let (base, requests, upstream) = codex_compat_upstream().await;
        let mut fwd = test_forwarder(Duration::from_secs(10), Duration::from_secs(10));
        fwd.rectifier_config.codex_responses_compatibility = true;
        fwd.max_attempts = 2;
        let body = json!({"model":"example-model","input":[{"type":"compaction","encrypted_content":"private"}]});
        let result = send_codex(
            &fwd,
            body,
            vec![
                codex_api_provider("a", &base),
                codex_api_provider("b", &base),
            ],
        )
        .await;
        assert!(matches!(
            result,
            Err(ForwardError {
                error: ProxyError::InvalidRequest(_),
                ..
            })
        ));
        assert!(requests.lock().await.is_empty());
        upstream.abort();
    }

    #[tokio::test]
    async fn concurrent_rate_limit_retries_use_one_recovery_request_per_provider() {
        let hits = Arc::new(AtomicUsize::new(0));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let first_requests = Arc::new(tokio::sync::Barrier::new(2));
        let recorded = hits.clone();
        let running = in_flight.clone();
        let peak = maximum.clone();
        let app = axum::Router::new().fallback(move || {
            let recorded = recorded.clone();
            let running = running.clone();
            let peak = peak.clone();
            let first_requests = first_requests.clone();
            async move {
                let call = recorded.fetch_add(1, Ordering::SeqCst);
                if call < 2 {
                    first_requests.wait().await;
                    (StatusCode::TOO_MANY_REQUESTS, axum::Json(json!({"error":{"code":"rate_limit_exceeded","retry_after_seconds":1}})))
                } else {
                    let active = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(active, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    (StatusCode::OK, axum::Json(json!({"id":"resp_recovery","object":"response","status":"completed","output":[]})))
                }
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut configured = test_forwarder(Duration::from_secs(4), Duration::from_secs(4));
        configured.rate_limit_retry_enabled = true;
        configured.rate_limit_max_wait_secs = 4;
        let fwd = Arc::new(configured);
        let request = || {
            send_codex(
                &fwd,
                json!({"model":"synthetic","input":"retry"}),
                vec![codex_api_provider("a", &base)],
            )
        };
        let (first, second) = tokio::join!(request(), request());
        upstream.abort();
        assert!(first.is_ok() && second.is_ok());
        assert_eq!(hits.load(Ordering::SeqCst), 4);
        assert_eq!(
            maximum.load(Ordering::SeqCst),
            1,
            "limited requests retried concurrently"
        );
        assert!(fwd.status.read().await.rate_limit_waiting.is_none());
    }

    #[tokio::test]
    async fn rate_limit_retry_respects_a_newer_shared_cooldown_deadline() {
        let hits = Arc::new(AtomicUsize::new(0));
        let retry_at = Arc::new(tokio::sync::Mutex::new(None));
        let recorded = hits.clone();
        let observed_retry = retry_at.clone();
        let app = axum::Router::new().fallback(move || {
            let recorded = recorded.clone();
            let observed_retry = observed_retry.clone();
            async move {
                if recorded.fetch_add(1, Ordering::SeqCst) == 0 {
                    (StatusCode::TOO_MANY_REQUESTS, axum::Json(json!({"error":{"code":"rate_limit_exceeded","retry_after_seconds":1}})))
                } else {
                    *observed_retry.lock().await = Some(std::time::Instant::now());
                    (StatusCode::OK, axum::Json(json!({"id":"resp_shared","object":"response","status":"completed","output":[]})))
                }
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut configured = test_forwarder(Duration::from_secs(4), Duration::from_secs(4));
        configured.rate_limit_retry_enabled = true;
        configured.rate_limit_max_wait_secs = 4;
        let fwd = Arc::new(configured);
        let request_fwd = fwd.clone();
        let request = tokio::spawn(async move {
            send_codex(
                &request_fwd,
                json!({"model":"synthetic","input":"retry"}),
                vec![codex_api_provider("a", &base)],
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while fwd.status.read().await.rate_limit_waiting.is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let earliest = std::time::Instant::now() + Duration::from_secs(2);
        fwd.router.note_rate_limited("a", "codex", 2, Some(2)).await;
        let outcome = request.await.unwrap();
        upstream.abort();
        assert!(outcome.is_ok());
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(
            retry_at.lock().await.unwrap() >= earliest,
            "retry ignored a later concurrent cooldown"
        );
    }

    #[tokio::test]
    async fn cancelled_recovery_owner_frees_the_provider_for_another_request() {
        let fwd = Arc::new(test_forwarder(
            Duration::from_secs(3),
            Duration::from_secs(3),
        ));
        let provider = codex_api_provider("a", "http://127.0.0.1:1");
        let owned_fwd = fwd.clone();
        let owned_provider = provider.clone();
        let owned = tokio::spawn(async move {
            owned_fwd
                .wait_for_rate_limit_recovery(
                    &owned_provider,
                    "codex",
                    2,
                    1,
                    Reason::RetryAfter,
                    None,
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while fwd.status.read().await.rate_limit_waiting.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        owned.abort();
        assert!(owned.await.unwrap_err().is_cancelled());
        assert!(fwd.status.read().await.rate_limit_waiting.is_none());
        let next = tokio::time::timeout(
            Duration::from_secs(1),
            fwd.router.acquire_rate_limit_recovery("a", "codex"),
        )
        .await
        .expect("cancelled recovery owns no future slot");
        drop(next);
    }

    #[tokio::test]
    async fn recovery_queue_timeout_keeps_429_and_cleans_the_wait() {
        let hits = Arc::new(AtomicUsize::new(0));
        let recorded = hits.clone();
        let app = axum::Router::new().fallback(move || {
            recorded.fetch_add(1, Ordering::SeqCst);
            async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("retry-after", "1")],
                    r#"{"error":{"code":"rate_limit_exceeded"}}"#,
                )
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut fwd = test_forwarder(Duration::from_secs(3), Duration::from_secs(3));
        fwd.rate_limit_retry_enabled = true;
        fwd.rate_limit_max_wait_secs = 1;
        let blocker = fwd.router.acquire_rate_limit_recovery("a", "codex").await;
        let result = send_codex(
            &fwd,
            json!({"model":"synthetic","input":"queue"}),
            vec![codex_api_provider("a", &base)],
        )
        .await;
        upstream.abort();
        assert!(matches!(
            result,
            Err(ForwardError {
                error: ProxyError::RateLimited {
                    retry_after_secs: Some(_),
                    ..
                },
                ..
            })
        ));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(fwd.status.read().await.rate_limit_waiting.is_none());
        drop(blocker);
        let next = tokio::time::timeout(
            Duration::from_secs(1),
            fwd.router.acquire_rate_limit_recovery("a", "codex"),
        )
        .await
        .unwrap();
        drop(next);
    }

    #[tokio::test]
    async fn cooldown_beyond_wait_budget_returns_without_resending() {
        let mut fwd = test_forwarder(Duration::from_secs(3), Duration::from_secs(3));
        fwd.rate_limit_max_wait_secs = 1;
        fwd.router
            .note_rate_limited("a", "codex", 30, Some(30))
            .await;
        let provider = codex_api_provider("a", "http://127.0.0.1:1");
        let result = tokio::time::timeout(
            Duration::from_millis(750),
            fwd.wait_for_rate_limit_recovery(&provider, "codex", 1, 1, Reason::RetryAfter, None),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(seconds) if seconds > 20));
        assert!(fwd.status.read().await.rate_limit_waiting.is_none());
    }

    #[tokio::test]
    async fn recovery_permit_releases_after_output_without_waiting_for_stream_end() {
        let hits = Arc::new(tokio::sync::Mutex::new(HashMap::<String, usize>::new()));
        let recorded = hits.clone();
        let app = axum::Router::new().fallback(move |axum::Json(body): axum::Json<Value>| {
            let recorded = recorded.clone();
            async move {
                let input = body["input"].as_str().unwrap().to_string();
                let mut counts = recorded.lock().await;
                let count = counts.entry(input.clone()).or_default();
                *count += 1;
                let limited = *count == 1;
                drop(counts);
                if limited {
                    axum::response::Response::builder().status(StatusCode::TOO_MANY_REQUESTS)
                        .header("retry-after", "1")
                        .body(axum::body::Body::from(r#"{"error":{"code":"rate_limit_exceeded"}}"#)).unwrap()
                } else {
                    let stream = async_stream::stream! {
                        yield Ok::<_, std::io::Error>(Bytes::from_static(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"committed\"}\n\n"));
                        if input == "first" { std::future::pending::<()>().await; }
                    };
                    axum::response::Response::builder().status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from_stream(stream)).unwrap()
                }
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut fwd = test_forwarder(Duration::from_secs(4), Duration::from_secs(4));
        fwd.rate_limit_retry_enabled = true;
        fwd.rate_limit_max_wait_secs = 4;
        let first = send_codex(
            &fwd,
            json!({"model":"synthetic","input":"first","stream":true}),
            vec![codex_api_provider("a", &base)],
        )
        .await
        .ok()
        .expect("productive output commits the first response");
        let second = tokio::time::timeout(
            Duration::from_secs(3),
            send_codex(
                &fwd,
                json!({"model":"synthetic","input":"second","stream":true}),
                vec![codex_api_provider("a", &base)],
            ),
        )
        .await
        .expect("first live stream must not hold the recovery gate");
        assert!(second.is_ok());
        drop(first);
        upstream.abort();
        assert_eq!(hits.lock().await.get("second"), Some(&2));
    }

    #[tokio::test]
    async fn recovery_that_is_limited_again_publishes_the_new_window_before_requeueing() {
        let hits = Arc::new(AtomicUsize::new(0));
        let recovery_at = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let first_requests = Arc::new(tokio::sync::Barrier::new(2));
        let recorded = hits.clone();
        let observed = recovery_at.clone();
        let app = axum::Router::new().fallback(move || {
            let recorded = recorded.clone();
            let observed = observed.clone();
            let first_requests = first_requests.clone();
            async move {
                let call = recorded.fetch_add(1, Ordering::SeqCst);
                if call < 2 {
                    first_requests.wait().await;
                } else {
                    observed.lock().await.push(std::time::Instant::now());
                }
                if call < 3 {
                    (StatusCode::TOO_MANY_REQUESTS, axum::Json(json!({"error":{"code":"rate_limit_exceeded","retry_after_seconds":1}})))
                } else {
                    (StatusCode::OK, axum::Json(json!({"id":"resp_recovered","object":"response","status":"completed","output":[]})))
                }
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut fwd = test_forwarder(Duration::from_secs(4), Duration::from_secs(4));
        fwd.rate_limit_retry_enabled = true;
        fwd.rate_limit_max_wait_secs = 4;
        let request = || {
            send_codex(
                &fwd,
                json!({"model":"synthetic","input":"retry"}),
                vec![codex_api_provider("a", &base)],
            )
        };
        let (first, second) = tokio::join!(request(), request());
        upstream.abort();
        assert!(first.is_ok() && second.is_ok());
        assert_eq!(hits.load(Ordering::SeqCst), 5);
        let times = recovery_at.lock().await;
        assert_eq!(times.len(), 3);
        assert!(
            times[1].duration_since(times[0]) >= Duration::from_secs(1),
            "queued recovery did not honor the renewed limit"
        );
        assert!(fwd.status.read().await.rate_limit_waiting.is_none());
    }

    #[tokio::test]
    async fn codex_429_wait_retries_once_then_succeeds() {
        let hits = Arc::new(AtomicUsize::new(0));
        let recorded = hits.clone();
        let app = axum::Router::new().fallback(move || {
            let recorded = recorded.clone();
            async move {
                if recorded.fetch_add(1, Ordering::SeqCst) == 0 {
                    (StatusCode::TOO_MANY_REQUESTS, [("retry-after","1")], r#"{"error":{"message":"rate limit"}}"#)
                } else {
                    (StatusCode::OK, [("content-type","application/json")], r#"{"id":"resp_retry","object":"response","status":"completed","output":[]}"#)
                }
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut fwd = test_forwarder(Duration::from_secs(10), Duration::from_secs(10));
        fwd.rate_limit_retry_enabled = true;
        fwd.rate_limit_max_wait_secs = 5;
        let result = send_codex(
            &fwd,
            json!({"model":"example-model","input":"hello"}),
            vec![codex_api_provider("rate-limited", &base)],
        )
        .await;
        assert!(result.is_ok());
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        let status = fwd.status.read().await;
        assert_eq!(status.rate_limit_wait_count, 1);
        assert_eq!(status.rate_limit_wait_total_secs, 1);
        upstream.abort();
    }

    async fn spawn_codex_guard_upstream(
        failures: usize,
        code: &str,
        prefix_event: &str,
        format: &str,
    ) -> (
        String,
        Arc<tokio::sync::Mutex<Vec<Value>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let code = code.to_string();
        let prefix_event = prefix_event.to_string();
        let format = format.to_string();
        let app = axum::Router::new().fallback(move |axum::Json(body): axum::Json<Value>| {
            let recorded = recorded.clone();
            let code = code.clone();
            let prefix_event = prefix_event.clone();
            let format = format.clone();
            async move {
                let mut sent = recorded.lock().await;
                let index = sent.len();
                sent.push(body);
                drop(sent);
                let failed = index < failures;
                let response = if failed {
                    json!({"id":"resp_failed","object":"response","status":"failed","output":[],
                        "error":{"type":"server_error","code":code,"message":"private-upstream-value","retry_after_seconds":1}})
                } else {
                    json!({"id":"resp_recovered","object":"response","status":"completed","output":[
                        {"type":"message","id":"msg_recovered","role":"assistant","content":[{"type":"output_text","text":"recovered"}]}]})
                };
                let data = if format.ends_with("json") {
                    response.to_string()
                } else {
                    let event = if failed { "response.failed" } else { "response.completed" };
                    format!(
                        "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_start\",\"status\":\"in_progress\",\"output\":[]}}}}\n\n{prefix_event}event: {event}\ndata: {}\n\n",
                        json!({"type":event,"response":response})
                    )
                };
                let encoding = format.split(':').nth(1);
                let encoded = match encoding {
                    Some("gzip") => {
                        use std::io::Write;
                        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                        encoder.write_all(data.as_bytes()).unwrap();
                        encoder.finish().unwrap()
                    }
                    Some("br") => {
                        use std::io::Write;
                        let mut output = Vec::new();
                        {
                            let mut encoder = brotli::CompressorWriter::new(&mut output, 4096, 5, 22);
                            encoder.write_all(data.as_bytes()).unwrap();
                        }
                        output
                    }
                    Some("zstd") => zstd::stream::encode_all(std::io::Cursor::new(data.as_bytes()), 1).unwrap(),
                    _ => data.into_bytes(),
                };
                let chunks: Vec<_> = encoded.chunks(7).map(|chunk| Ok::<_, std::io::Error>(Bytes::copy_from_slice(chunk))).collect();
                let mut builder = axum::response::Response::builder().status(StatusCode::OK);
                if let Some(encoding) = encoding {
                    builder = builder.header("content-encoding", encoding);
                }
                if !format.starts_with("unlabelled") {
                    builder = builder.header("content-type", if format == "json" {"application/json"} else {"text/event-stream"});
                }
                builder.body(axum::body::Body::from_stream(futures::stream::iter(chunks))).unwrap()
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, requests, handle)
    }

    #[tokio::test]
    async fn codex_stream_rate_limit_obeys_existing_wait_switch_and_discards_failed_prefix() {
        for enabled in [false, true] {
            let (base, requests, upstream) =
                spawn_codex_guard_upstream(1, "rate_limit_exceeded", "", "sse").await;
            let mut fwd = test_forwarder(Duration::ZERO, Duration::ZERO);
            fwd.rate_limit_retry_enabled = enabled;
            fwd.rate_limit_max_wait_secs = 5;
            let body = json!({"model":"test-model","stream":true,"input":"hello"});
            let result = send_codex(&fwd, body.clone(), vec![codex_api_provider("a", &base)]).await;
            if enabled {
                let bytes = result
                    .ok()
                    .expect("429 retry succeeds")
                    .response
                    .bytes_with_limit(1024 * 1024)
                    .await
                    .unwrap();
                assert!(String::from_utf8_lossy(&bytes).contains("resp_recovered"));
                assert!(!String::from_utf8_lossy(&bytes).contains("resp_failed"));
                let sent = requests.lock().await;
                assert_eq!(sent.len(), 2);
                assert_eq!(sent[0], sent[1]);
                let status = fwd.status.read().await;
                assert_eq!(status.rate_limit_waits_for("codex").count, 1);
                assert_eq!(status.rate_limit_waits_for("codex").total_secs, 1);
                // Forwarding alone cannot claim the final client delivery outcome.
                assert_eq!(status.total_requests, 0);
                assert_eq!(status.success_requests, 0);
            } else {
                assert!(matches!(
                    result,
                    Err(ForwardError {
                        error: ProxyError::RateLimited {
                            retry_after_secs: Some(1),
                            ..
                        },
                        ..
                    })
                ));
                assert_eq!(requests.lock().await.len(), 1);
                assert_eq!(fwd.status.read().await.rate_limit_wait_count, 0);
            }
            upstream.abort();
        }
    }

    #[tokio::test]
    async fn codex_stream_service_error_retries_for_sse_and_json_and_respects_budget() {
        for format in ["sse", "json", "unlabelled_sse", "unlabelled_json"] {
            let (base, requests, upstream) =
                spawn_codex_guard_upstream(1, "server_error", "", format).await;
            let fwd =
                test_forwarder(Duration::ZERO, Duration::ZERO).with_same_provider_retry(2, 1, 1);
            let result = send_codex(
                &fwd,
                json!({"model":"test-model","input":"hello","stream":true}),
                vec![codex_api_provider("a", &base)],
            )
            .await;
            let bytes = result
                .ok()
                .expect("early server error retry")
                .response
                .bytes_with_limit(1024 * 1024)
                .await
                .unwrap();
            assert!(String::from_utf8_lossy(&bytes).contains("resp_recovered"));
            assert!(!String::from_utf8_lossy(&bytes).contains("private-upstream-value"));
            assert_eq!(requests.lock().await.len(), 2);
            upstream.abort();
        }
        let (base, requests, upstream) =
            spawn_codex_guard_upstream(usize::MAX, "server_error", "", "sse").await;
        let fwd = test_forwarder(Duration::ZERO, Duration::ZERO).with_same_provider_retry(2, 1, 1);
        let result = send_codex(
            &fwd,
            json!({"model":"test-model","stream":true,"input":"hello"}),
            vec![codex_api_provider("a", &base)],
        )
        .await;
        assert!(matches!(
            result,
            Err(ForwardError {
                error: ProxyError::UpstreamError { status: 502, .. },
                ..
            })
        ));
        assert_eq!(requests.lock().await.len(), 3);
        upstream.abort();
    }

    #[tokio::test]
    async fn compressed_codex_early_errors_retry_but_output_and_tools_never_replay() {
        for format in ["sse:gzip", "sse:br", "sse:zstd"] {
            let (base, requests, upstream) =
                spawn_codex_guard_upstream(1, "rate_limit_exceeded", "", format).await;
            let mut fwd = test_forwarder(Duration::ZERO, Duration::ZERO);
            fwd.rate_limit_retry_enabled = true;
            fwd.rate_limit_max_wait_secs = 5;
            let body = json!({"model":"test-model","input":"hello","stream":true});
            let result = send_codex(&fwd, body.clone(), vec![codex_api_provider("a", &base)])
                .await
                .ok()
                .expect("compressed 429 recovers");
            assert!(!result.response.headers().contains_key("content-encoding"));
            let bytes = result.response.bytes_with_limit(1024 * 1024).await.unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(text.contains("resp_recovered"));
            assert!(!text.contains("response.failed"));
            assert_eq!(
                requests.lock().await.as_slice(),
                &[body.clone(), body.clone()]
            );
            assert!(fwd.status.read().await.rate_limit_waiting.is_none());
            upstream.abort();
            for event in [
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"only-once\"}\n\n",
                "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"call_id\":\"call_once\"}}\n\n",
            ] {
                let (base, requests, upstream) = spawn_codex_guard_upstream(usize::MAX, "rate_limit_exceeded", event, format).await;
                let result = send_codex(&fwd, body.clone(), vec![codex_api_provider("a", &base)]).await.ok().expect("compressed output commits");
                let bytes = result.response.bytes_with_limit(1024 * 1024).await.unwrap();
                let text = String::from_utf8_lossy(&bytes);
                assert_eq!(text.matches(event).count(), 1);
                assert!(text.contains("response.failed"));
                assert_eq!(requests.lock().await.len(), 1);
                upstream.abort();
            }
        }
    }

    #[tokio::test]
    async fn codex_stream_failover_after_same_provider_budget_exposes_only_successful_provider() {
        let (first, first_requests, first_upstream) =
            spawn_codex_guard_upstream(usize::MAX, "server_error", "", "sse").await;
        let (second, second_requests, second_upstream) =
            spawn_codex_guard_upstream(0, "", "", "sse").await;
        let mut fwd =
            test_forwarder(Duration::ZERO, Duration::ZERO).with_same_provider_retry(1, 1, 1);
        fwd.max_attempts = 2;
        fwd.current_provider_id_at_start = "a".into();
        let result = send_codex(
            &fwd,
            json!({"model":"test-model","stream":true,"input":"hello"}),
            vec![
                codex_api_provider("a", &first),
                codex_api_provider("b", &second),
            ],
        )
        .await
        .ok()
        .expect("fallback succeeds");
        assert_eq!(result.provider.id, "b");
        let bytes = result.response.bytes_with_limit(1024 * 1024).await.unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains("resp_recovered"));
        assert!(!String::from_utf8_lossy(&bytes).contains("resp_failed"));
        assert_eq!(first_requests.lock().await.len(), 2);
        assert_eq!(second_requests.lock().await.len(), 1);
        first_upstream.abort();
        second_upstream.abort();
    }

    #[tokio::test]
    async fn codex_stream_output_tool_and_unknown_events_prevent_retry_or_failover() {
        for event in [
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"only-once\"}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"call_id\":\"call_once\"}}\n\n",
            "data: {\"type\":\"response.web_search_call.in_progress\"}\n\n",
            "data: {\"type\":\"unknown.extension\"}\n\n",
        ] {
            let (first, first_requests, first_upstream) = spawn_codex_guard_upstream(usize::MAX, "server_error", event, "sse").await;
            let (second, second_requests, second_upstream) = spawn_codex_guard_upstream(0, "", "", "sse").await;
            let mut fwd = test_forwarder(Duration::ZERO, Duration::ZERO).with_same_provider_retry(2, 1, 1);
            fwd.rate_limit_retry_enabled = true;
            fwd.max_attempts = 2;
            let result = send_codex(&fwd,json!({"model":"test-model","stream":true,"input":"hello"}),vec![codex_api_provider("a",&first),codex_api_provider("b",&second)]).await.ok().expect("output must pass through");
            let bytes = result.response.bytes_with_limit(1024*1024).await.unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert_eq!(text.matches(event).count(), 1);
            assert!(text.contains("response.failed"));
            assert_eq!(first_requests.lock().await.len(), 1);
            assert!(second_requests.lock().await.is_empty());
            first_upstream.abort();
            second_upstream.abort();
        }
    }

    #[tokio::test]
    async fn codex_stream_deterministic_errors_do_not_retry_same_provider() {
        for (code, status) in [
            ("invalid_encrypted_content", 400),
            ("context_length_exceeded", 400),
            ("invalid_api_key", 401),
        ] {
            let (base, requests, upstream) =
                spawn_codex_guard_upstream(usize::MAX, code, "", "sse").await;
            let mut fwd =
                test_forwarder(Duration::ZERO, Duration::ZERO).with_same_provider_retry(2, 1, 1);
            fwd.rate_limit_retry_enabled = true;
            let result = send_codex(
                &fwd,
                json!({"model":"test-model","stream":true,"input":"hello"}),
                vec![codex_api_provider("a", &base)],
            )
            .await;
            let error = result.err().expect("deterministic error");
            assert!(
                matches!(error.error, ProxyError::UpstreamError {status:actual,..} if actual == status)
            );
            assert!(!error.error.to_string().contains("private-upstream-value"));
            assert_eq!(requests.lock().await.len(), 1);
            upstream.abort();
        }
    }

    #[tokio::test]
    async fn codex_stream_opaque_requests_and_unknown_errors_remain_passthrough() {
        for (code, extra) in [
            ("server_error", json!({"previous_response_id":"resp_state"})),
            ("server_error", json!({"background":true})),
            (
                "server_error",
                json!({"tools":[{"type":"mcp","server_label":"external"}]}),
            ),
            ("unknown_error", json!({})),
        ] {
            let (base, requests, upstream) =
                spawn_codex_guard_upstream(usize::MAX, code, "", "sse").await;
            let mut body = json!({"model":"test-model","stream":true,"input":"hello"});
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let fwd =
                test_forwarder(Duration::ZERO, Duration::ZERO).with_same_provider_retry(2, 1, 1);
            let result = send_codex(&fwd, body, vec![codex_api_provider("a", &base)])
                .await
                .ok()
                .expect("opaque passthrough");
            assert!(String::from_utf8_lossy(
                &result.response.bytes_with_limit(1024 * 1024).await.unwrap()
            )
            .contains("resp_failed"));
            assert_eq!(requests.lock().await.len(), 1);
            upstream.abort();
        }
    }

    fn provider_for_alias(id: &str) -> Provider {
        Provider::with_id(id.to_string(), id.to_string(), serde_json::json!({}), None)
    }

    #[test]
    fn alias_resolves_per_channel_so_retry_switches_model_name() {
        let index: super::super::model_alias::ModelAliasIndex = [
            (
                ("sonnet".to_string(), "ch_a".to_string()),
                "claude-sonnet-4-5-20250929".to_string(),
            ),
            (
                ("sonnet".to_string(), "ch_b".to_string()),
                "anthropic/claude-sonnet-4.5".to_string(),
            ),
        ]
        .into_iter()
        .collect();
        let fwd = test_forwarder(Duration::from_secs(1), Duration::from_secs(1))
            .with_model_aliases(index, "claude");

        // 同一个逻辑模型在两个渠道解析出不同物理名 —— 这是跨渠道切换的核心
        assert_eq!(
            fwd.resolve_alias_model(&provider_for_alias("ch_a"), "sonnet"),
            Some("claude-sonnet-4-5-20250929".to_string())
        );
        assert_eq!(
            fwd.resolve_alias_model(&provider_for_alias("ch_b"), "sonnet"),
            Some("anthropic/claude-sonnet-4.5".to_string())
        );
        // 未声明的渠道返回 None，调用方回落到旧映射链路
        assert_eq!(
            fwd.resolve_alias_model(&provider_for_alias("ch_c"), "sonnet"),
            None
        );
        // 未声明的逻辑模型同样回落
        assert_eq!(
            fwd.resolve_alias_model(&provider_for_alias("ch_a"), "opus"),
            None
        );
    }

    #[test]
    fn empty_alias_index_disables_resolution() {
        // 安全阀：空索引等价于未启用，绝不能把模型名改坏
        let fwd = test_forwarder(Duration::from_secs(1), Duration::from_secs(1))
            .with_model_aliases(std::collections::HashMap::new(), "claude");
        assert_eq!(
            fwd.resolve_alias_model(&provider_for_alias("ch_a"), "sonnet"),
            None
        );
    }

    #[test]
    fn rate_limit_wait_disabled_returns_none() {
        let fwd = forwarder_with_rate_limit_retry(false, 120);
        assert_eq!(fwd.rate_limit_wait_secs(Some(30), 1), None);
        assert_eq!(fwd.rate_limit_wait_secs(None, 1), None);
    }

    #[test]
    fn rate_limit_wait_honors_retry_after_within_cap() {
        let fwd = forwarder_with_rate_limit_retry(true, 120);
        assert_eq!(fwd.rate_limit_wait_secs(Some(30), 1), Some(30));
        assert_eq!(fwd.rate_limit_wait_secs(Some(120), 1), Some(120));
    }

    #[test]
    fn rate_limit_wait_rejects_retry_after_beyond_cap() {
        let fwd = forwarder_with_rate_limit_retry(true, 120);
        assert_eq!(fwd.rate_limit_wait_secs(Some(600), 1), None);
        assert_eq!(fwd.rate_limit_wait_secs(Some(121), 1), None);
    }

    /// `Retry-After: 0` 必须走退避，不能立即重试。
    ///
    /// 上游若持续返回 0，立即重试会在毫秒级把 10 次尝试全部打完 —— 对已经在
    /// 限流的上游做了一轮请求轰炸，正好与"等待重试是为了尊重限流"相反。
    #[test]
    fn rate_limit_wait_treats_retry_after_zero_as_missing() {
        let fwd = forwarder_with_rate_limit_retry(true, 120);

        // 0 秒不能原样返回，要退化成指数退避的第 1 档
        assert_eq!(fwd.rate_limit_wait_secs(Some(0), 1), Some(1));
        assert_eq!(fwd.rate_limit_wait_secs(Some(0), 2), Some(2));
        assert_eq!(fwd.rate_limit_wait_secs(Some(0), 3), Some(4));

        // 与"缺失"完全同义
        for attempt in 1..=6 {
            assert_eq!(
                fwd.rate_limit_wait_secs(Some(0), attempt),
                fwd.rate_limit_wait_secs(None, attempt),
                "attempt={attempt} 时 0 与缺失应给出相同退避"
            );
        }
    }

    #[test]
    fn rate_limit_wait_exponential_backoff_without_header() {
        let fwd = forwarder_with_rate_limit_retry(true, 120);
        // 无 Retry-After：1s, 2s, 4s, 8s, 16s, 32s→封顶30s
        assert_eq!(fwd.rate_limit_wait_secs(None, 1), Some(1));
        assert_eq!(fwd.rate_limit_wait_secs(None, 2), Some(2));
        assert_eq!(fwd.rate_limit_wait_secs(None, 3), Some(4));
        assert_eq!(fwd.rate_limit_wait_secs(None, 6), Some(30));
        // attempt 超过 MAX_RATE_LIMIT_RETRIES 后由上限拦截（见 gives_up_after_max_attempts）
        assert_eq!(fwd.rate_limit_wait_secs(None, 99), None);
    }

    #[test]
    fn rate_limit_wait_backoff_respects_cap() {
        // max_wait=3s：前两档退避(1s,2s)可等，第 3 档 4s 超上限放弃
        let fwd = forwarder_with_rate_limit_retry(true, 3);
        assert_eq!(fwd.rate_limit_wait_secs(None, 1), Some(1));
        assert_eq!(fwd.rate_limit_wait_secs(None, 2), Some(2));
        assert_eq!(fwd.rate_limit_wait_secs(None, 3), None);
    }

    #[test]
    fn rate_limit_wait_gives_up_after_max_attempts() {
        // 尝试上限：第 MAX 次仍可等，超过后即使 Retry-After 很小也放弃
        let fwd = forwarder_with_rate_limit_retry(true, 120);
        let max = RequestForwarder::MAX_RATE_LIMIT_RETRIES;
        assert_eq!(fwd.rate_limit_wait_secs(Some(1), max), Some(1));
        assert_eq!(fwd.rate_limit_wait_secs(Some(1), max + 1), None);
        assert_eq!(fwd.rate_limit_wait_secs(None, max + 1), None);
    }

    // ── 同一 Provider 重试 ──────────────────────────────────────────────

    fn forwarder_with_same_provider_retry(retries: u32) -> RequestForwarder {
        // 退避取 1ms，让驱动真实重试循环的测试不必真的等待
        test_forwarder(Duration::from_secs(10), Duration::from_secs(10))
            .with_same_provider_retry(retries, 1, 1)
    }

    fn upstream_error(status: u16) -> ProxyError {
        ProxyError::UpstreamError { status, body: None }
    }

    /// 本地 mock 上游：前 `failures` 次请求返回 503，之后返回 200。
    /// 返回上游地址与命中计数，用来断言实际发出了几次请求。
    pub(super) async fn spawn_flaky_upstream(
        failures: usize,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        // 与 lib.rs 的 setup 一致：hyper 直连路径构建 TLS connector 时依赖进程级
        // CryptoProvider，单测进程里没人装过它。重复安装返回 Err，忽略即可。
        let _ = rustls::crypto::ring::default_provider().install_default();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        // fallback 接住任意路径：只数命中次数，不依赖适配器拼出的具体 URL
        let app = axum::Router::new().fallback(move || {
            let counter = counter.clone();
            async move {
                if counter.fetch_add(1, Ordering::SeqCst) < failures {
                    (StatusCode::SERVICE_UNAVAILABLE, "overloaded")
                } else {
                    (StatusCode::OK, r#"{"type":"message","content":[]}"#)
                }
            }
        });
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind mock upstream");
        let addr = listener.local_addr().expect("mock upstream address");
        let handle = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve mock upstream");
        });
        (format!("http://{addr}"), hits, handle)
    }

    pub(super) fn claude_provider_at(id: &str, base_url: &str) -> Provider {
        Provider::with_id(
            id.to_string(),
            id.to_string(),
            json!({ "env": {
                "ANTHROPIC_BASE_URL": base_url,
                "ANTHROPIC_AUTH_TOKEN": "test-token"
            }}),
            None,
        )
    }

    pub(super) async fn send_messages(
        fwd: &RequestForwarder,
        providers: Vec<Provider>,
    ) -> Result<ForwardResult, ForwardError> {
        fwd.forward_with_retry(
            &AppType::Claude,
            http::Method::POST,
            "/v1/messages",
            json!({ "model": "test-model", "max_tokens": 8, "messages": [] }),
            HeaderMap::new(),
            Extensions::new(),
            providers,
        )
        .await
    }

    #[test]
    fn same_provider_retry_backoff_is_capped() {
        // 默认 1s 起翻倍、8s 封顶：1s, 2s, 4s, 8s, 8s
        let waits: Vec<u64> = (1..=5)
            .map(|attempt| same_provider_backoff_ms(1000, 8000, attempt))
            .collect();
        assert_eq!(waits, vec![1000, 2000, 4000, 8000, 8000]);
        // 基数本身超过上限时取上限
        assert_eq!(same_provider_backoff_ms(5000, 3000, 1), 3000);
        // 移位夹到 64 倍、乘法饱和：极端次数与极端基数都不溢出
        assert_eq!(same_provider_backoff_ms(1, u64::MAX, u32::MAX), 64);
        assert_eq!(same_provider_backoff_ms(u64::MAX, u64::MAX, 7), u64::MAX);
    }

    #[test]
    fn same_provider_retry_skips_non_retryable_error() {
        let fwd = forwarder_with_same_provider_retry(3);
        let provider = test_provider_with_type(None);
        let no_retry = [
            // categorize_proxy_error 判为 NonRetryable 的客户端错误：照旧直接返回
            upstream_error(400),
            upstream_error(405),
            upstream_error(406),
            upstream_error(422),
            // Retryable（可换家）但对同一家是确定性失败：不重试本家，直接换家
            upstream_error(401),
            upstream_error(402), // 余额不足（DeepSeek / OpenRouter 等）
            upstream_error(403),
            upstream_error(404),
            upstream_error(410),
            upstream_error(451),
            ProxyError::AuthError("bad key".to_string()),
            ProxyError::ConfigError("missing base_url".to_string()),
            ProxyError::TransformError("unsupported request shape".to_string()),
            ProxyError::BillingExhausted("quota".to_string()),
            // 超时已经等满一轮，同一家再等只会翻倍失败耗时
            ProxyError::Timeout("upstream timed out".to_string()),
            // 429 由 rate_limit_retry 单独管理，不走同一 Provider 重试
            ProxyError::RateLimited {
                retry_after_secs: None,
                body: None,
            },
        ];
        for error in &no_retry {
            assert_eq!(
                fwd.same_provider_retry_wait_ms(error, &provider, 1),
                None,
                "{error} 不应重试同一 Provider"
            );
        }
    }

    #[test]
    fn same_provider_retry_covers_transient_errors_within_budget() {
        let fwd = forwarder_with_same_provider_retry(2);
        let provider = test_provider_with_type(None);
        let transient = [
            upstream_error(500),
            upstream_error(502),
            upstream_error(503),
            upstream_error(524),
            upstream_error(529),
            upstream_error(408),
            upstream_error(409),
            upstream_error(425),
            ProxyError::ForwardFailed("connection refused".to_string()),
        ];
        for error in &transient {
            assert_eq!(
                fwd.same_provider_retry_wait_ms(error, &provider, 1),
                Some(1)
            );
            assert_eq!(
                fwd.same_provider_retry_wait_ms(error, &provider, 2),
                Some(1)
            );
            // 配额用完后不再重试，交回故障转移逻辑
            assert_eq!(
                fwd.same_provider_retry_wait_ms(error, &provider, 3),
                None,
                "{error} 第 3 次应超出 retries=2 的配额"
            );
        }
    }

    #[test]
    fn same_provider_retry_zero_disables_retry() {
        // 次数为 0（数据库默认值，见 dao 的 round_trip 测试）时与引入前一致：
        // 即使是瞬时故障也不重试同一家
        let fwd = test_forwarder(Duration::from_secs(1), Duration::from_secs(1))
            .with_same_provider_retry(0, 1000, 8000);
        let provider = test_provider_with_type(None);
        assert_eq!(
            fwd.same_provider_retry_wait_ms(&upstream_error(503), &provider, 1),
            None
        );
    }

    #[test]
    fn same_provider_retry_leaves_rectifiable_errors_to_rectifier() {
        // 中转把 thinking 签名错误包成 500：原样重发必然再错，应直接交给整流器
        let error = ProxyError::UpstreamError {
            status: 500,
            body: Some("Invalid 'signature' in 'thinking' block".to_string()),
        };
        let provider = test_provider_with_type(None);

        let fwd = forwarder_with_same_provider_retry(2);
        assert_eq!(fwd.same_provider_retry_wait_ms(&error, &provider, 1), None);

        // 整流器关闭时整流不会发生，这个 500 按普通瞬时故障重试
        let mut fwd = forwarder_with_same_provider_retry(2);
        fwd.rectifier_config.enabled = false;
        assert_eq!(
            fwd.same_provider_retry_wait_ms(&error, &provider, 1),
            Some(1)
        );
    }

    #[test]
    fn same_provider_retry_config_is_clamped() {
        // 数据库里的异常值（如 SQL 导入绕过前端校验）被夹到上限，不会把请求挂住
        let fwd = test_forwarder(Duration::from_secs(1), Duration::from_secs(1))
            .with_same_provider_retry(u32::MAX, u32::MAX, u32::MAX);
        assert_eq!(
            fwd.same_provider_retries,
            RequestForwarder::MAX_SAME_PROVIDER_RETRIES
        );
        assert_eq!(
            fwd.same_provider_retry_backoff_ms,
            RequestForwarder::MAX_SAME_PROVIDER_RETRY_BACKOFF_MS
        );
        assert_eq!(
            fwd.same_provider_retry_max_backoff_ms,
            RequestForwarder::MAX_SAME_PROVIDER_RETRY_BACKOFF_MS
        );
    }

    #[tokio::test]
    async fn same_provider_retry_stops_after_configured_attempts() {
        let (base_url, hits, upstream) = spawn_flaky_upstream(usize::MAX).await;
        let fwd = forwarder_with_same_provider_retry(2);

        let result = send_messages(&fwd, vec![claude_provider_at("only", &base_url)]).await;

        let error = match result {
            Ok(_) => panic!("上游一直 503，请求应失败"),
            Err(error) => error,
        };
        assert!(
            matches!(error.error, ProxyError::UpstreamError { status: 503, .. }),
            "最终错误应是上游 503，实际: {}",
            error.error
        );
        assert_eq!(hits.load(Ordering::SeqCst), 3, "首次 + 2 次重试 = 3 次请求");

        // 内部重试不写熔断器：3 次请求只记 1 次失败（按最终结果记录一次）
        let stats = fwd
            .router
            .get_circuit_breaker_stats("only", "claude")
            .await
            .expect("最终失败应记录熔断结果");
        assert_eq!(stats.failed_requests, 1);
        assert_eq!(stats.consecutive_failures, 1);

        upstream.abort();
    }

    #[tokio::test]
    async fn same_provider_retry_recovers_transient_failure() {
        // 前两次 503、第三次成功：retries=2 时客户端拿到成功响应
        let (base_url, hits, upstream) = spawn_flaky_upstream(2).await;
        let mut fwd = forwarder_with_same_provider_retry(2);
        fwd.current_provider_id_at_start = "only".to_string();

        let result = send_messages(&fwd, vec![claude_provider_at("only", &base_url)]).await;

        match result {
            Ok(forwarded) => {
                assert_eq!(forwarded.provider.id, "only");
                assert_eq!(forwarded.response.status(), StatusCode::OK);
            }
            Err(error) => panic!("第三次应成功，实际失败: {}", error.error),
        }
        assert_eq!(hits.load(Ordering::SeqCst), 3);

        upstream.abort();
    }

    #[tokio::test]
    async fn same_provider_retry_does_not_consume_attempted_providers() {
        let (primary_url, primary_hits, primary) = spawn_flaky_upstream(usize::MAX).await;
        let (backup_url, backup_hits, backup) = spawn_flaky_upstream(0).await;
        // max_attempts=2：最多换两家。若同家重试也计入配额，primary 重试一次就会把
        // 配额用完、backup 永远轮不到；正确行为是 primary 用完 3 次后再换 backup。
        let mut fwd = forwarder_with_same_provider_retry(2);
        fwd.max_attempts = 2;
        // 起始供应商设为最终成功的那家，避免成功后触发 try_switch 改动设置
        fwd.current_provider_id_at_start = "backup".to_string();

        let providers = vec![
            claude_provider_at("primary", &primary_url),
            claude_provider_at("backup", &backup_url),
        ];
        let result = send_messages(&fwd, providers).await;

        match result {
            Ok(forwarded) => assert_eq!(forwarded.provider.id, "backup"),
            Err(error) => panic!("primary 重试用尽后应换到 backup: {}", error.error),
        }
        assert_eq!(primary_hits.load(Ordering::SeqCst), 3);
        assert_eq!(backup_hits.load(Ordering::SeqCst), 1);

        primary.abort();
        backup.abort();
    }

    #[test]
    fn rate_limit_cooling_uses_header_or_falls_back() {
        // 有 Retry-After 时取该值（极大值截断到 120s，避免误登记超长冷却）
        assert_eq!(
            rate_limit_cooling_for_rate_limited(&ProxyError::RateLimited {
                retry_after_secs: Some(20),
                body: None
            }),
            20
        );
        assert_eq!(
            rate_limit_cooling_for_rate_limited(&ProxyError::RateLimited {
                retry_after_secs: Some(999),
                body: None
            }),
            120
        );
        // 无头 / 0（已按缺失处理）/ 非 429 都给保守值
        for error in [
            ProxyError::RateLimited {
                retry_after_secs: None,
                body: None,
            },
            ProxyError::RateLimited {
                retry_after_secs: Some(0),
                body: None,
            },
            ProxyError::ForwardFailed("boom".to_string()),
        ] {
            assert_eq!(rate_limit_cooling_for_rate_limited(&error), 30);
        }
        // 保存原值供快照展示
        assert_eq!(
            extract_rate_limited_retry_after(&ProxyError::RateLimited {
                retry_after_secs: Some(45),
                body: None
            }),
            Some(45)
        );
        assert_eq!(
            extract_rate_limited_retry_after(&ProxyError::ForwardFailed("x".to_string())),
            None
        );
    }

    fn provider_with_settings(settings_config: Value) -> Provider {
        let mut p = test_provider_with_type(Some("anthropic"));
        p.settings_config = settings_config;
        p
    }

    fn body_with_image(model: &str) -> Value {
        json!({
            "model": model,
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "abc" } }
                ]
            }]
        })
    }

    fn body_with_codex_input_image(model: &str) -> Value {
        json!({
            "model": model,
            "input": [{
                "role": "user",
                "content": [
                    { "type": "input_image", "image_url": "data:image/png;base64,abc" }
                ]
            }]
        })
    }

    fn body_with_codex_tool_output_image(stringified: bool) -> Value {
        let output = json!({
            "content": [{
                "type": "input_image",
                "image_url": "data:image/png;base64,TOOL_OUTPUT_SENTINEL"
            }]
        });
        json!({
            "model": "any-model",
            "input": [{
                "type": "function_call_output",
                "call_id": "call_1",
                "output": if stringified {
                    Value::String(output.to_string())
                } else {
                    output
                }
            }]
        })
    }

    fn body_with_stringified_chat_tool_image() -> Value {
        let content = json!({
            "content": [{
                "type": "image",
                "mimeType": "image/png",
                "data": "CHAT_TOOL_SENTINEL"
            }]
        })
        .to_string();
        json!({
            "model": "any-model",
            "messages": [{
                "role": "tool",
                "tool_call_id": "call_1",
                "content": content
            }]
        })
    }

    fn body_with_gemini_image() -> Value {
        json!({
            "contents": [{
                "role": "user",
                "parts": [{
                    "inlineData": {
                        "mimeType": "image/png",
                        "data": "GEMINI_SENTINEL"
                    }
                }]
            }]
        })
    }

    fn image_unsupported_error() -> ProxyError {
        ProxyError::UpstreamError {
            status: 400,
            body: Some(
                r#"{"error":{"message":"This model does not support image input"}}"#.to_string(),
            ),
        }
    }
    #[test]
    fn prevention_replaces_when_all_switches_on_and_model_in_heuristic_list() {
        let fwd = forwarder_with_rectifier(RectifierConfig::default());
        let provider = provider_with_settings(json!({}));
        let mut body = body_with_image("deepseek-v4-pro");

        let replaced = fwd.apply_media_prevention(&mut body, &provider);

        assert_eq!(replaced, 1, "默认全开 + 名单内模型应预替换");
        assert_eq!(body["messages"][0]["content"][0]["type"], "text");
    }

    #[test]
    fn prevention_skipped_when_media_fallback_off() {
        // 关闭 request_media_fallback：即使名单命中也不预替换。
        let fwd = forwarder_with_rectifier(RectifierConfig {
            request_media_fallback: false,
            ..RectifierConfig::default()
        });
        let provider = provider_with_settings(json!({}));
        let mut body = body_with_image("deepseek-v4-pro");

        let replaced = fwd.apply_media_prevention(&mut body, &provider);

        assert_eq!(replaced, 0);
        assert_eq!(body["messages"][0]["content"][0]["type"], "image");
    }

    #[test]
    fn prevention_skipped_when_master_switch_off() {
        let fwd = forwarder_with_rectifier(RectifierConfig {
            enabled: false,
            ..RectifierConfig::default()
        });
        let provider = provider_with_settings(json!({}));
        let mut body = body_with_image("deepseek-v4-pro");

        assert_eq!(fwd.apply_media_prevention(&mut body, &provider), 0);
        assert_eq!(body["messages"][0]["content"][0]["type"], "image");
    }

    #[test]
    fn prevention_heuristic_off_skips_list_but_keeps_explicit_text_only() {
        // 关闭 request_media_heuristic：名单预测失效，但显式声明 text-only 仍预替换。
        let fwd = forwarder_with_rectifier(RectifierConfig {
            request_media_heuristic: false,
            ..RectifierConfig::default()
        });

        // (a) 名单内模型、无显式声明 → 不再预替换
        let bare_provider = provider_with_settings(json!({}));
        let mut list_body = body_with_image("deepseek-v4-pro");
        assert_eq!(
            fwd.apply_media_prevention(&mut list_body, &bare_provider),
            0,
            "heuristic 关闭后名单模型不应被预替换"
        );
        assert_eq!(list_body["messages"][0]["content"][0]["type"], "image");

        // (b) 显式声明 text-only → 仍预替换（声明驱动，不受 heuristic 开关影响）
        let declared_provider = provider_with_settings(json!({
            "models": [ { "id": "some-text-model", "input": ["text"] } ]
        }));
        let mut declared_body = body_with_image("some-text-model");
        assert_eq!(
            fwd.apply_media_prevention(&mut declared_body, &declared_provider),
            1,
            "显式 text-only 即使关闭 heuristic 也应预替换"
        );
        assert_eq!(declared_body["messages"][0]["content"][0]["type"], "text");
    }

    #[test]
    fn reactive_triggers_when_all_switches_on() {
        let fwd = forwarder_with_rectifier(RectifierConfig::default());
        let body = body_with_image("any-model");
        assert!(fwd.media_retry_should_trigger("Claude", false, &body, &image_unsupported_error()));
    }

    #[test]
    fn reactive_triggers_for_codex_image_url_deserialize_errors() {
        let fwd = forwarder_with_rectifier(RectifierConfig::default());
        let body = body_with_codex_input_image("deepseek-v4-flash");
        let error = ProxyError::UpstreamError {
            status: 400,
            body: Some(
                r#"{"error":{"message":"Failed to deserialize the JSON body into the target type: messages[11]: unknown variant image_url, expected text"}}"#
                    .to_string(),
            ),
        };

        assert!(fwd.media_retry_should_trigger("Codex", false, &body, &error));
    }

    #[test]
    fn reactive_triggers_for_structured_and_stringified_codex_tool_images() {
        let fwd = forwarder_with_rectifier(RectifierConfig::default());

        for stringified in [false, true] {
            let body = body_with_codex_tool_output_image(stringified);
            assert!(
                fwd.media_retry_should_trigger("Codex", false, &body, &image_unsupported_error()),
                "tool-output image should trigger retry (stringified={stringified})"
            );
        }
    }

    #[test]
    fn reactive_triggers_for_chat_tool_and_gemini_images() {
        let fwd = forwarder_with_rectifier(RectifierConfig::default());

        assert!(fwd.media_retry_should_trigger(
            "Claude",
            false,
            &body_with_stringified_chat_tool_image(),
            &image_unsupported_error()
        ));
        assert!(fwd.media_retry_should_trigger(
            "Claude",
            false,
            &body_with_gemini_image(),
            &image_unsupported_error()
        ));
    }

    #[test]
    fn reactive_does_not_treat_context_limit_as_image_rejection() {
        let fwd = forwarder_with_rectifier(RectifierConfig::default());
        let body = body_with_codex_tool_output_image(false);
        let context_error = ProxyError::UpstreamError {
            status: 400,
            body: Some(r#"{"error":{"message":"maximum context length exceeded"}}"#.to_string()),
        };

        assert!(!fwd.media_retry_should_trigger("Codex", false, &body, &context_error));
    }

    #[test]
    fn reactive_skipped_when_media_fallback_off() {
        // 关闭 request_media_fallback：上游报图片错误也不触发兜底重试。
        let fwd = forwarder_with_rectifier(RectifierConfig {
            request_media_fallback: false,
            ..RectifierConfig::default()
        });
        let body = body_with_image("any-model");
        assert!(!fwd.media_retry_should_trigger(
            "Claude",
            false,
            &body,
            &image_unsupported_error()
        ));
    }

    #[test]
    fn reactive_skipped_when_master_switch_off() {
        let fwd = forwarder_with_rectifier(RectifierConfig {
            enabled: false,
            ..RectifierConfig::default()
        });
        let body = body_with_image("any-model");
        assert!(!fwd.media_retry_should_trigger(
            "Claude",
            false,
            &body,
            &image_unsupported_error()
        ));
    }

    #[test]
    fn reactive_unaffected_by_heuristic_switch() {
        // 关闭 request_media_heuristic 不影响反应式兜底——它是上游实测错误后的恢复，不是预测。
        let fwd = forwarder_with_rectifier(RectifierConfig {
            request_media_heuristic: false,
            ..RectifierConfig::default()
        });
        let body = body_with_image("any-model");
        assert!(fwd.media_retry_should_trigger("Claude", false, &body, &image_unsupported_error()));
    }

    /// P6 转发层：Gemini 路径别名必须把 endpoint 中的逻辑模型换成该渠道的物理名，
    /// 且保留 `:action` 与 query；这是「过滤与换名成对」中「换名」的一半。
    #[test]
    fn gemini_endpoint_is_rewritten_to_channel_model() {
        let mut fwd = test_forwarder(Duration::from_secs(0), Duration::from_secs(0));
        fwd.model_alias_index = Some(
            [(
                ("gemini-pro".to_string(), "provider-1".to_string()),
                "gemini-2.0-flash".to_string(),
            )]
            .into_iter()
            .collect(),
        );
        fwd.model_alias_app_type = "gemini";
        let provider = test_provider_with_type(None);

        let rewritten = fwd
            .rewrite_gemini_endpoint_for_alias(
                &provider,
                "/v1beta/models/gemini-pro:generateContent?key=abc",
                "gemini-pro",
            )
            .expect("命中的 alias 应重写路径");

        assert_eq!(
            rewritten,
            "/v1beta/models/gemini-2.0-flash:generateContent?key=abc"
        );
    }

    /// 未命中 alias 时必须返回 None，让调用方保留原 endpoint（行为与引入前一致）。
    #[test]
    fn gemini_endpoint_untouched_when_alias_not_declared() {
        let mut fwd = test_forwarder(Duration::from_secs(0), Duration::from_secs(0));
        fwd.model_alias_index = Some(
            [(
                ("gemini-pro".to_string(), "other-provider".to_string()),
                "gemini-2.0-flash".to_string(),
            )]
            .into_iter()
            .collect(),
        );
        fwd.model_alias_app_type = "gemini";
        let provider = test_provider_with_type(None);

        assert_eq!(
            fwd.rewrite_gemini_endpoint_for_alias(
                &provider,
                "/v1beta/models/gemini-pro:generateContent",
                "gemini-pro",
            ),
            None,
            "该渠道未声明此逻辑模型，不应改写路径"
        );
    }

    /// 模型名在 body 的 app（非 Gemini）绝不能走路径重写，否则 base_url 会被拼错。
    #[test]
    fn path_rewrite_is_gemini_only() {
        let mut fwd = test_forwarder(Duration::from_secs(0), Duration::from_secs(0));
        fwd.model_alias_index = Some(
            [(
                ("gemini-pro".to_string(), "provider-1".to_string()),
                "gemini-2.0-flash".to_string(),
            )]
            .into_iter()
            .collect(),
        );
        fwd.model_alias_app_type = "claude";
        let provider = test_provider_with_type(None);

        assert_eq!(
            fwd.rewrite_gemini_endpoint_for_alias(
                &provider,
                "/v1beta/models/gemini-pro:generateContent",
                "gemini-pro",
            ),
            None,
            "模型名在 body 的 app 不应改写路径"
        );
    }

    /// full-URL 模式的 Gemini 渠道：URL 钉在本次逻辑模型上时应换名。
    #[test]
    fn full_url_rewrite_replaces_logical_model() {
        assert_eq!(
            rewrite_gemini_full_url_for_alias(
                "https://relay.example.com/v1beta/models/gemini-pro:generateContent?key=k",
                "gemini-pro",
                Some("/v1beta/models/gemini-2.0-flash:generateContent"),
            )
            .as_deref(),
            Some("https://relay.example.com/v1beta/models/gemini-2.0-flash:generateContent?key=k"),
            "应把 URL 中的逻辑模型换成该渠道物理名，并保留 query"
        );
    }

    /// 未命中 alias（调用方传 None）时必须原样返回 None，让上层走原逻辑。
    #[test]
    fn full_url_rewrite_skips_when_alias_not_hit() {
        assert_eq!(
            rewrite_gemini_full_url_for_alias(
                "https://relay.example.com/v1beta/models/gemini-pro:generateContent",
                "gemini-pro",
                None,
            ),
            None,
            "未命中 alias 不得改写 full-URL"
        );
    }

    /// URL 没钉在本次逻辑模型上（用户有意指向其它模型）时不得改写。
    #[test]
    fn full_url_rewrite_skips_other_model_in_url() {
        assert_eq!(
            rewrite_gemini_full_url_for_alias(
                "https://relay.example.com/v1beta/models/pinned-other-model:generateContent",
                "gemini-pro",
                Some("/v1beta/models/gemini-2.0-flash:generateContent"),
            ),
            None,
            "URL 指向别的模型时视为用户有意为之，不擅自改写"
        );
    }

    /// URL 中不含 models 段（用户给的是终点地址）时不得改写。
    #[test]
    fn full_url_rewrite_skips_url_without_model_segment() {
        assert_eq!(
            rewrite_gemini_full_url_for_alias(
                "https://relay.example.com/custom/endpoint",
                "gemini-pro",
                Some("/v1beta/models/gemini-2.0-flash:generateContent"),
            ),
            None,
            "URL 无 models/<id> 段时不猜测、不拼接"
        );
    }

    /// 非 full-URL 分支：URL 由 `endpoint_for_routing` 重写，取其中的模型名。
    #[test]
    fn outbound_model_reads_the_rewritten_path() {
        assert_eq!(
            resolve_gemini_outbound_model(
                "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.0-flash:generateContent"
            )
            .as_deref(),
            Some("gemini-2.0-flash"),
        );
    }

    /// full-URL 守卫拒绝改写时，最终 URL 仍是逻辑模型名 —— 归因必须照实记录，
    /// 不能按「alias 是否命中」推断成物理名。
    #[test]
    fn outbound_model_reports_the_logical_name_when_rewrite_declined() {
        assert_eq!(
            resolve_gemini_outbound_model(
                "https://relay.example.com/v1beta/models/gemini-pro:generateContent"
            )
            .as_deref(),
            Some("gemini-pro"),
            "URL 未被改写，归因就必须是 URL 里的名字"
        );
    }

    /// 用户把 URL 钉在其它模型上时，归因同样以 URL 为准。
    #[test]
    fn outbound_model_reports_a_pinned_model_from_the_url() {
        assert_eq!(
            resolve_gemini_outbound_model(
                "https://relay.example.com/v1beta/models/pinned-other-model:generateContent"
            )
            .as_deref(),
            Some("pinned-other-model")
        );
    }

    /// URL 中无模型段（list 端点等）时返回 None，调用方保留 body 派生的归因。
    #[test]
    fn outbound_model_is_none_without_a_model_segment() {
        assert_eq!(
            resolve_gemini_outbound_model(
                "https://generativelanguage.googleapis.com/v1beta/models"
            ),
            None
        );
        assert_eq!(
            resolve_gemini_outbound_model("https://relay.example.com/custom/endpoint"),
            None
        );
    }
}
