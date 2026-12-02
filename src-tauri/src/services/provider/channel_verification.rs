//! Explicit, single-send upstream generation checks for a saved shared channel.
//! No client files, account credentials, prompt history or response bodies are
//! read or retained. Evidence is bounded, process-local and tied to a keyed
//! snapshot of the effective saved configuration, never to provider ID alone.
use super::shared_channel::{child, codex_document, codex_provider_id};
use super::{live, AppType, ProviderService};
use crate::database::Database;
use crate::error::AppError;
use crate::provider::{Provider, UniversalProvider};
use crate::proxy::providers::{
    get_claude_api_format, AuthStrategy, ClaudeAdapter, CodexAdapter, ProviderAdapter,
};
use crate::store::AppState;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const PROMPT: &str = "Reply with exactly YUNSWITCH_OK.";
const MAX_OUTPUT_TOKENS: u32 = 64;
const TIMEOUT_SECS: u64 = 30;
const MAX_BODY: usize = 64 * 1024;
const PREVIEW_TTL: Duration = Duration::from_secs(5 * 60);
const EVIDENCE_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_RECORDS: usize = 64;
const MAX_RUNNING: usize = 4;

mod stream;
use stream::read_stream;
pub(crate) mod proxy_evidence;

#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum VerificationMode {
    #[default]
    Text,
    Stream,
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamObservation {
    pub first_text_ms: Option<u64>,
    pub terminal: Option<&'static str>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerationPlan {
    pub id: String,
    pub app: String,
    pub protocol: &'static str,
    pub model: String,
    pub origin: String,
    pub prompt: &'static str,
    pub max_output_tokens: u32,
    pub timeout_seconds: u64,
    pub expires_at: i64,
    pub mode: VerificationMode,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationResult {
    pub id: String,
    pub app: String,
    pub protocol: &'static str,
    pub model: String,
    pub started_at: i64,
    pub finished_at: i64,
    pub elapsed_ms: u64,
    pub outcome: &'static str,
    pub http_status: Option<u16>,
    pub mode: VerificationMode,
    pub stream: Option<StreamObservation>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationEvidence {
    pub state: &'static str,
    pub available: bool,
    pub reason: Option<&'static str>,
    pub result: Option<VerificationResult>,
    pub progress: Option<StreamObservation>,
}

struct Prepared {
    channel_id: String,
    fingerprint: String,
    plan: GenerationPlan,
    expires: Instant,
}
struct Running {
    channel_id: String,
    app: String,
    cancellation: CancellationToken,
    mode: VerificationMode,
    observation: Arc<Mutex<StreamObservation>>,
    fingerprint: String,
}
struct Finished {
    channel_id: String,
    app: String,
    fingerprint: String,
    valid: bool,
    completed: Instant,
    result: VerificationResult,
}
#[derive(Default)]
struct Records {
    prepared: HashMap<String, Prepared>,
    running: HashMap<String, Running>,
    finished: VecDeque<Finished>,
}

#[derive(Default)]
pub struct ChannelVerificationStore(Mutex<Records>);

fn error(code: &'static str) -> AppError {
    AppError::Message(format!("channel_verification.{code}"))
}

struct Target {
    app: AppType,
    protocol: &'static str,
    model: String,
    url: url::Url,
    headers: reqwest::header::HeaderMap,
    outbound_proxy: Option<String>,
    fingerprint: String,
    revision: u64,
}

struct SavedTarget {
    provider: Provider,
    protocol: &'static str,
    model: String,
    url: url::Url,
    headers: reqwest::header::HeaderMap,
}

/// Pure saved-config resolution: no live reads, network, account refresh or
/// settings repair. Unsupported auth/configuration remains explicitly unknown.
fn target(state: &AppState, id: &str, app: &str) -> Result<Target, AppError> {
    let revision = state.db.verification_revision();
    let app_type = match app {
        "claude" => AppType::Claude,
        "codex" => AppType::Codex,
        _ => return Err(error("unsupported")),
    };
    let channel =
        ProviderService::get_universal(state, id)?.ok_or_else(|| error("configuration"))?;
    let generated = child(&channel, &app_type).ok_or_else(|| error("configuration"))?;
    let original = state
        .db
        .get_provider_by_id(&generated.id, app)?
        .ok_or_else(|| error("configuration"))?;
    let SavedTarget {
        provider,
        protocol,
        model,
        url,
        mut headers,
    } = saved_target(&state.db, &channel, &original, &app_type)?;
    headers.insert(
        "accept",
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    headers.insert(
        "accept-encoding",
        reqwest::header::HeaderValue::from_static("identity"),
    );
    headers.insert(
        "connection",
        reqwest::header::HeaderValue::from_static("close"),
    );
    if app == "claude" {
        headers.insert(
            "anthropic-version",
            reqwest::header::HeaderValue::from_static("2023-06-01"),
        );
    }
    let outbound_proxy = crate::proxy::http_client::get_current_proxy_url();
    let listener_port = state.db.verification_listener_port()?;
    if own_listener_port(&url, outbound_proxy.as_deref(), listener_port) {
        return Err(error("unsupported"));
    }
    let fingerprint = super::linking::channel_snapshot_proof(json!({
        "purpose":"minimal-generation-v1", "channel": id, "app": app,
        "providerId":provider.id, "settings":provider.settings_config,
        "meta":provider.meta, "protocol":protocol, "model":model,
        "url":url.as_str(), "outboundProxy":outbound_proxy, "revision":revision, "listenerPort":listener_port,
    }))?;
    if state.db.verification_revision() != revision {
        return Err(error("previewAgain"));
    }
    Ok(Target {
        app: app_type,
        protocol,
        model,
        url,
        headers,
        outbound_proxy,
        fingerprint,
        revision,
    })
}

fn saved_target(
    db: &Database,
    channel: &UniversalProvider,
    original: &Provider,
    app_type: &AppType,
) -> Result<SavedTarget, AppError> {
    let app = app_type.as_str();
    if original
        .meta
        .as_ref()
        .and_then(|m| m.shared_channel_id.as_deref())
        .is_some_and(|owner| owner != channel.id)
        || original.uses_managed_account_auth()
        || original.category.as_deref() == Some("official")
    {
        return Err(error("unsupported"));
    }
    let mut provider = original.clone();
    provider.settings_config =
        live::build_effective_settings_for_channel(db, app_type, original, Some(channel))?;
    if !super::linking::has_unambiguous_saved_connection(&provider, app_type) {
        return Err(error("unsupported"));
    }
    let adapter: Box<dyn ProviderAdapter> = if app == "claude" {
        Box::new(ClaudeAdapter::new())
    } else {
        Box::new(CodexAdapter::new())
    };
    let (protocol, base, model) = if app == "claude" {
        if get_claude_api_format(&provider) != "anthropic" {
            return Err(error("unsupported"));
        }
        (
            "anthropic",
            adapter
                .extract_base_url(&provider)
                .map_err(|_| error("configuration"))?,
            provider
                .settings_config
                .pointer("/env/ANTHROPIC_MODEL")
                .and_then(Value::as_str)
                .map(str::to_string),
        )
    } else {
        let doc = codex_document(&provider).map_err(|_| error("configuration"))?;
        let table = doc
            .get("model_providers")
            .and_then(|p| p.get(codex_provider_id(&doc)))
            .ok_or_else(|| error("configuration"))?;
        if provider
            .meta
            .as_ref()
            .and_then(|m| m.api_format.as_deref())
            .is_some_and(|f| f != "openai_responses")
            || table
                .get("wire_api")
                .and_then(toml_edit::Item::as_str)
                .is_some_and(|f| f != "responses")
            || [
                "env_key",
                "auth",
                "aws",
                "experimental_bearer_token",
                "http_headers",
                "env_http_headers",
            ]
            .iter()
            .any(|key| table.get(key).is_some())
        {
            return Err(error("unsupported"));
        }
        (
            "openai_responses",
            table
                .get("base_url")
                .and_then(toml_edit::Item::as_str)
                .ok_or_else(|| error("configuration"))?
                .to_string(),
            doc.get("model")
                .and_then(toml_edit::Item::as_str)
                .map(str::to_string),
        )
    };
    let model = model
        .filter(|m| !m.trim().is_empty() && m.len() <= 256 && !m.chars().any(char::is_control))
        .ok_or_else(|| error("configuration"))?;
    let base_url = url::Url::parse(&base).map_err(|_| error("configuration"))?;
    if !matches!(base_url.scheme(), "http" | "https")
        || base_url.host_str().is_none()
        || !base_url.username().is_empty()
        || base_url.password().is_some()
        || base_url.fragment().is_some()
        || provider
            .meta
            .as_ref()
            .is_some_and(|m| m.is_full_url == Some(true))
    {
        return Err(error("unsupported"));
    }
    // The existing adapters define endpoint composition. Keep private query
    // parameters separate from path joining, without exposing them in the plan.
    let mut clean_base = base_url.clone();
    clean_base.set_query(None);
    let endpoint = if app == "claude" {
        "/v1/messages"
    } else {
        "/responses"
    };
    let mut url = url::Url::parse(&adapter.build_url(clean_base.as_str(), endpoint))
        .map_err(|_| error("configuration"))?;
    url.set_query(base_url.query());
    let auth = adapter
        .extract_auth(&provider)
        .ok_or_else(|| error("configuration"))?;
    if !matches!(
        auth.strategy,
        AuthStrategy::Anthropic | AuthStrategy::ClaudeAuth | AuthStrategy::Bearer
    ) {
        return Err(error("unsupported"));
    }
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in adapter
        .get_auth_headers(&auth)
        .map_err(|_| error("configuration"))?
    {
        headers.insert(name, value);
    }
    Ok(SavedTarget {
        provider,
        protocol,
        model,
        url,
        headers,
    })
}

fn prune(records: &mut Records) {
    prune_at(records, Instant::now());
}

fn prune_at(records: &mut Records, now: Instant) {
    records.prepared.retain(|_, record| record.expires > now);
    while records.finished.front().is_some_and(|r| {
        now.duration_since(r.completed) > EVIDENCE_TTL || records.finished.len() > MAX_RECORDS
    }) {
        records.finished.pop_front();
    }
}

impl ChannelVerificationStore {
    pub(super) fn evidence(
        &self,
        id: &str,
        app: &str,
        fingerprint: Result<&str, &AppError>,
        mode: VerificationMode,
    ) -> VerificationEvidence {
        let Ok(mut records) = self.0.lock() else {
            return VerificationEvidence {
                state: "unknown",
                available: false,
                reason: Some("unavailable"),
                result: None,
                progress: None,
            };
        };
        prune(&mut records);
        let available = fingerprint.is_ok();
        if let Some(record) = records
            .running
            .values()
            .find(|r| r.channel_id == id && r.app == app && r.mode == mode)
        {
            let valid = fingerprint.is_ok_and(|value| value == record.fingerprint);
            return VerificationEvidence {
                state: "running",
                available,
                reason: if valid {
                    None
                } else {
                    Some("configurationChanged")
                },
                result: None,
                progress: if valid && mode == VerificationMode::Stream {
                    record.observation.lock().ok().map(|value| value.clone())
                } else {
                    None
                },
            };
        }
        if let Some(record) = records
            .finished
            .iter_mut()
            .rev()
            .find(|r| r.channel_id == id && r.app == app && r.result.mode == mode)
        {
            record.valid &= fingerprint.is_ok_and(|value| value == record.fingerprint);
            return VerificationEvidence {
                state: if record.valid { "current" } else { "stale" },
                available,
                reason: if record.valid {
                    None
                } else {
                    Some("configurationChanged")
                },
                result: Some(record.result.clone()),
                progress: None,
            };
        }
        VerificationEvidence {
            state: "unknown",
            available,
            reason: if available { None } else { Some("unsupported") },
            result: None,
            progress: None,
        }
    }
}

pub(super) fn evidence(state: &AppState, id: &str, app: &str) -> VerificationEvidence {
    mode_evidence(state, id, app, VerificationMode::Text)
}

pub(super) fn stream_evidence(state: &AppState, id: &str, app: &str) -> VerificationEvidence {
    mode_evidence(state, id, app, VerificationMode::Stream)
}

fn mode_evidence(
    state: &AppState,
    id: &str,
    app: &str,
    mode: VerificationMode,
) -> VerificationEvidence {
    let resolved = if mode == VerificationMode::Stream && app != "codex" {
        Err(error("unsupported"))
    } else {
        target(state, id, app)
    };
    state.channel_verifications.evidence(
        id,
        app,
        resolved.as_ref().map(|target| target.fingerprint.as_str()),
        mode,
    )
}

impl ProviderService {
    pub fn preview_channel_generation(
        state: &AppState,
        id: &str,
        app: &str,
    ) -> Result<GenerationPlan, AppError> {
        Self::preview_channel_verification(state, id, app, VerificationMode::Text)
    }

    pub fn preview_channel_verification(
        state: &AppState,
        id: &str,
        app: &str,
        mode: VerificationMode,
    ) -> Result<GenerationPlan, AppError> {
        if mode == VerificationMode::Stream && app != "codex" {
            return Err(error("unsupported"));
        }
        let _lock = futures::executor::block_on(state.proxy_service.lock_switch_for_app(app));
        let target = target(state, id, app)?;
        let plan = GenerationPlan {
            id: uuid::Uuid::new_v4().to_string(),
            app: app.into(),
            protocol: target.protocol,
            model: target.model,
            origin: target.url.origin().ascii_serialization(),
            prompt: PROMPT,
            max_output_tokens: MAX_OUTPUT_TOKENS,
            timeout_seconds: TIMEOUT_SECS,
            expires_at: chrono::Utc::now().timestamp_millis() + PREVIEW_TTL.as_millis() as i64,
            mode,
        };
        let mut records = state
            .channel_verifications
            .0
            .lock()
            .map_err(|_| error("unavailable"))?;
        prune(&mut records);
        if records.prepared.len() >= MAX_RECORDS
            || records.running.len() >= MAX_RUNNING
            || records
                .running
                .values()
                .any(|r| r.channel_id == id && r.app == app)
        {
            return Err(error("busy"));
        }
        records.prepared.insert(
            plan.id.clone(),
            Prepared {
                channel_id: id.into(),
                fingerprint: target.fingerprint,
                plan: plan.clone(),
                expires: Instant::now() + PREVIEW_TTL,
            },
        );
        Ok(plan)
    }

    pub fn cancel_channel_generation(state: &AppState, id: &str) -> Result<(), AppError> {
        let mut records = state
            .channel_verifications
            .0
            .lock()
            .map_err(|_| error("unavailable"))?;
        records.prepared.remove(id);
        if let Some(record) = records.running.get(id) {
            record.cancellation.cancel();
        }
        Ok(())
    }

    pub async fn run_channel_generation(
        state: &AppState,
        id: &str,
    ) -> Result<VerificationResult, AppError> {
        // Claim the one-use confirmation before resolving secrets. A duplicate
        // invoke, even after a lost reply, cannot submit the same test again.
        let cancellation = CancellationToken::new();
        let observation = Arc::new(Mutex::new(StreamObservation::default()));
        let prepared = {
            let mut records = state
                .channel_verifications
                .0
                .lock()
                .map_err(|_| error("unavailable"))?;
            prune(&mut records);
            let prepared = records
                .prepared
                .remove(id)
                .ok_or_else(|| error("previewAgain"))?;
            if records.running.len() >= MAX_RUNNING
                || records
                    .running
                    .values()
                    .any(|r| r.channel_id == prepared.channel_id && r.app == prepared.plan.app)
            {
                return Err(error("busy"));
            }
            records.running.insert(
                id.into(),
                Running {
                    channel_id: prepared.channel_id.clone(),
                    app: prepared.plan.app.clone(),
                    cancellation: cancellation.clone(),
                    mode: prepared.plan.mode,
                    observation: observation.clone(),
                    fingerprint: prepared.fingerprint.clone(),
                },
            );
            prepared
        };
        let target = match target(state, &prepared.channel_id, &prepared.plan.app) {
            Ok(target) if prepared.fingerprint == target.fingerprint => target,
            _ => {
                if let Ok(mut records) = state.channel_verifications.0.lock() {
                    records.running.remove(id);
                }
                return Err(error("previewAgain"));
            }
        };
        let started_at = chrono::Utc::now().timestamp_millis();
        let started = Instant::now();
        let (outcome, http_status) = await_check(
            &cancellation,
            Duration::from_secs(TIMEOUT_SECS),
            send_once(state, &target, prepared.plan.mode, &observation, started),
        )
        .await;
        let result = VerificationResult {
            id: id.into(),
            app: prepared.plan.app.clone(),
            protocol: target.protocol,
            model: target.model.clone(),
            started_at,
            finished_at: chrono::Utc::now().timestamp_millis(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            outcome,
            http_status,
            mode: prepared.plan.mode,
            stream: if prepared.plan.mode == VerificationMode::Stream {
                observation.lock().ok().map(|value| value.clone())
            } else {
                None
            },
        };
        let current = self::target(state, &prepared.channel_id, &prepared.plan.app);
        let valid = current
            .as_ref()
            .is_ok_and(|current| current.fingerprint == target.fingerprint);
        let mut records = state
            .channel_verifications
            .0
            .lock()
            .map_err(|_| error("unavailable"))?;
        records.running.remove(id);
        records.finished.retain(|r| {
            r.channel_id != prepared.channel_id
                || r.app != prepared.plan.app
                || r.result.mode != prepared.plan.mode
        });
        records.finished.push_back(Finished {
            channel_id: prepared.channel_id,
            app: prepared.plan.app,
            fingerprint: target.fingerprint,
            valid,
            completed: Instant::now(),
            result: result.clone(),
        });
        prune(&mut records);
        Ok(result)
    }
}

async fn await_check(
    cancellation: &CancellationToken,
    timeout: Duration,
    send: impl std::future::Future<Output = (&'static str, Option<u16>)>,
) -> (&'static str, Option<u16>) {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => ("cancelled", None),
        result = tokio::time::timeout(timeout, send) => result.unwrap_or(("timeout", None)),
    }
}

async fn send_once(
    state: &AppState,
    target: &Target,
    mode: VerificationMode,
    observation: &Mutex<StreamObservation>,
    started: Instant,
) -> (&'static str, Option<u16>) {
    let active = state.proxy_service.get_status().await;
    let Ok(active) = active else {
        return ("configurationChanged", None);
    };
    if own_listener_port(
        &target.url,
        target.outbound_proxy.as_deref(),
        if active.running {
            Some(active.port)
        } else {
            state.db.verification_listener_port().ok().flatten()
        },
    ) {
        return ("configurationChanged", None);
    }
    let Ok(client) =
        crate::proxy::http_client::single_send_client(target.outbound_proxy.as_deref())
    else {
        return ("transport", None);
    };
    let body = if target.app == AppType::Claude {
        json!({"model":target.model, "messages":[{"role":"user","content":PROMPT}],"max_tokens":MAX_OUTPUT_TOKENS,"stream":false})
    } else {
        json!({"model":target.model,"input":[{"role":"user","content":[{"type":"input_text","text":PROMPT}]}],"max_output_tokens":MAX_OUTPUT_TOKENS,"stream":mode == VerificationMode::Stream,"store":false})
    };
    if state.db.verification_revision() != target.revision
        || crate::proxy::http_client::get_current_proxy_url() != target.outbound_proxy
    {
        return ("configurationChanged", None);
    }
    let mut headers = target.headers.clone();
    if mode == VerificationMode::Stream {
        headers.insert(
            "accept",
            reqwest::header::HeaderValue::from_static("text/event-stream"),
        );
    }
    let response = client
        .post(target.url.clone())
        .headers(headers)
        .json(&body)
        .send()
        .await;
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            return (
                if error.is_timeout() {
                    "timeout"
                } else {
                    "transport"
                },
                None,
            )
        }
    };
    let status = response.status().as_u16();
    if !response.status().is_success() {
        return (
            match status {
                300..=399 => "redirect",
                401 | 403 => "authentication",
                429 => "rateLimited",
                _ => "httpError",
            },
            Some(status),
        );
    }
    if response
        .headers()
        .get("content-encoding")
        .is_some_and(|h| h.as_bytes() != b"identity")
    {
        return ("unconfirmed", Some(status));
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_BODY as u64)
    {
        return ("tooLarge", Some(status));
    }
    if mode == VerificationMode::Stream {
        if !response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"))
            })
        {
            return ("unconfirmed", Some(status));
        }
        return (
            read_stream(response, observation, started).await,
            Some(status),
        );
    }
    let mut buffer = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            return ("transport", Some(status));
        };
        if buffer.len().saturating_add(chunk.len()) > MAX_BODY {
            return ("tooLarge", Some(status));
        }
        buffer.extend_from_slice(&chunk);
    }
    let Ok(value) = serde_json::from_slice::<Value>(&buffer) else {
        return ("unconfirmed", Some(status));
    };
    (classify_response(target.app.as_str(), &value), Some(status))
}

fn own_listener_port(url: &url::Url, proxy: Option<&str>, port: Option<u16>) -> bool {
    // Conservatively reserve YunSwitch's listener port for every hostname,
    // covering loopback aliases, wildcard listeners and DNS pointing to this PC.
    port.is_some_and(|port| {
        port != 0
            && (url.port_or_known_default() == Some(port)
                || proxy
                    .and_then(|p| url::Url::parse(p).ok())
                    .is_some_and(|p| p.port_or_known_default() == Some(port)))
    })
}

fn classify_response(app: &str, value: &Value) -> &'static str {
    if value.get("error").is_some_and(|e| !e.is_null()) {
        return "upstreamError";
    }
    let complete = if app == "claude" {
        value["type"] == "message"
            && value["role"] == "assistant"
            && value["stop_reason"] == "end_turn"
            && value["content"].as_array().is_some_and(|items| {
                !items.is_empty()
                    && items.iter().all(|v| {
                        v["type"] == "text"
                            && v["text"].as_str().is_some_and(|s| !s.trim().is_empty())
                    })
            })
    } else {
        value["object"] == "response"
            && value["status"] == "completed"
            && value["incomplete_details"].is_null()
            && value["output"].as_array().is_some_and(|items| {
                items.iter().all(|item| {
                    (item["type"] == "message" || item["type"] == "reasoning")
                        && (item.get("status").is_none() || item["status"] == "completed")
                }) && items.iter().any(|item| {
                    item["type"] == "message"
                        && item["role"] == "assistant"
                        && (item.get("status").is_none() || item["status"] == "completed")
                        && item["content"].as_array().is_some_and(|parts| {
                            !parts.is_empty()
                                && parts.iter().all(|p| {
                                    p["type"] == "output_text"
                                        && p["text"].as_str().is_some_and(|s| !s.trim().is_empty())
                                })
                        })
                })
            })
    };
    if complete {
        "succeeded"
    } else {
        "unconfirmed"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{
        ClaudeModelConfig, CodexModelConfig, SharedChannelConnection, UniversalProvider,
    };
    use serial_test::serial;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    fn channel(base: &str) -> UniversalProvider {
        let mut channel = UniversalProvider::new(
            "generation-test".into(),
            "Synthetic generation channel".into(),
            "custom".into(),
            base.into(),
            "fake-generation-key".into(),
        );
        channel.apps.claude = true;
        channel.apps.codex = true;
        channel.models.claude = Some(ClaudeModelConfig {
            model: Some("synthetic-claude".into()),
            ..Default::default()
        });
        channel.models.codex = Some(CodexModelConfig {
            model: Some("synthetic-codex".into()),
            reasoning_effort: None,
        });
        channel
    }
    fn isolated(test: impl FnOnce(&AppState)) {
        super::super::tests::with_test_home(|state, _| {
            crate::settings::reload_settings().unwrap();
            test(state);
        });
    }
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Runtime::new().unwrap()
    }
    fn response(app: &str) -> Value {
        if app == "claude" {
            json!({"type":"message","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"YUNSWITCH_OK synthetic-private-output"}]})
        } else {
            json!({"object":"response","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"YUNSWITCH_OK synthetic-private-output"}]}]})
        }
    }
    fn seed(state: &AppState, channel: &UniversalProvider) {
        ProviderService::save_shared_channel(state, channel.clone()).unwrap();
    }
    async fn upstream(
        status: u16,
        value: String,
        delay: Duration,
        redirect: bool,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let count = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let base = format!("http://{address}");
        let hits = count.clone();
        let location = format!("{base}/redirected");
        let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let hits = hits.clone();
            let value = value.clone();
            let location = location.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                assert_eq!(request.method(), "POST");
                assert!(request.headers().get("cookie").is_none());
                let bytes = axum::body::to_bytes(request.into_body(), MAX_BODY)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body["stream"], false);
                assert!(body.get("tools").is_none());
                assert!(body.get("previous_response_id").is_none());
                assert!(body.to_string().contains(PROMPT));
                tokio::time::sleep(delay).await;
                let mut builder = axum::http::Response::builder()
                    .status(status)
                    .header("content-type", "application/json");
                if redirect {
                    builder = builder.header("location", location);
                }
                builder.body(axum::body::Body::from(value)).unwrap()
            }
        });
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, count, task)
    }

    #[test]
    #[serial]
    fn generation_preview_and_cancel_are_read_only_and_never_connect() {
        isolated(|state| {
            let channel = channel("http://127.0.0.1:1?token=fake-private-query");
            seed(state, &channel);
            let revision = state.db.verification_revision();
            let plan =
                ProviderService::preview_channel_generation(state, &channel.id, "claude").unwrap();
            assert_eq!(plan.prompt, PROMPT);
            assert_eq!(plan.origin, "http://127.0.0.1:1");
            assert_eq!(plan.max_output_tokens, 64);
            assert!(!serde_json::to_string(&plan).unwrap().contains("fake-"));
            ProviderService::cancel_channel_generation(state, &plan.id).unwrap();
            assert!(runtime()
                .block_on(ProviderService::run_channel_generation(state, &plan.id))
                .is_err());
            assert_eq!(state.db.verification_revision(), revision);
            assert!(state.db.get_current_provider("claude").unwrap().is_none());
            assert!(!crate::config::get_claude_settings_path().exists());
        });
    }

    #[test]
    #[serial]
    fn generation_success_is_one_send_scoped_redacted_and_configuration_bound() {
        isolated(|state| {
            runtime().block_on(async {
                let (base, hits, server) =
                    upstream(200, response("codex").to_string(), Duration::ZERO, false).await;
                let mut channel = channel(&base);
                seed(state, &channel);
                let plan = ProviderService::preview_channel_generation(state, &channel.id, "codex")
                    .unwrap();
                let result = ProviderService::run_channel_generation(state, &plan.id)
                    .await
                    .unwrap();
                assert_eq!(result.outcome, "succeeded");
                assert_eq!(hits.load(Ordering::SeqCst), 1);
                assert!(ProviderService::run_channel_generation(state, &plan.id)
                    .await
                    .is_err());
                let observed = evidence(state, &channel.id, "codex");
                assert_eq!(observed.state, "current");
                assert!(!serde_json::to_string(&observed)
                    .unwrap()
                    .contains("private-output"));
                assert_eq!(observed.result.unwrap().model, "synthetic-codex");
                channel.api_key = "fake-rotated-key".into();
                seed(state, &channel);
                assert_eq!(evidence(state, &channel.id, "codex").state, "stale");
                channel.api_key = "fake-generation-key".into();
                seed(state, &channel);
                assert_eq!(evidence(state, &channel.id, "codex").state, "stale");
                server.abort();
            })
        });
    }

    #[test]
    #[serial]
    fn generation_rejects_expired_changed_and_duplicate_confirmation_without_extra_sends() {
        isolated(|state| {
            runtime().block_on(async {
                let (base, hits, server) =
                    upstream(200, response("claude").to_string(), Duration::ZERO, false).await;
                let mut channel = channel(&base);
                seed(state, &channel);
                let expired =
                    ProviderService::preview_channel_generation(state, &channel.id, "claude")
                        .unwrap();
                state
                    .channel_verifications
                    .0
                    .lock()
                    .unwrap()
                    .prepared
                    .get_mut(&expired.id)
                    .unwrap()
                    .expires = Instant::now() - Duration::from_secs(1);
                assert!(ProviderService::run_channel_generation(state, &expired.id)
                    .await
                    .is_err());
                let changed =
                    ProviderService::preview_channel_generation(state, &channel.id, "claude")
                        .unwrap();
                channel.models.claude.as_mut().unwrap().model = Some("changed-model".into());
                seed(state, &channel);
                assert!(ProviderService::run_channel_generation(state, &changed.id)
                    .await
                    .is_err());
                assert_eq!(hits.load(Ordering::SeqCst), 0);
                let fresh =
                    ProviderService::preview_channel_generation(state, &channel.id, "claude")
                        .unwrap();
                let (a, b) = tokio::join!(
                    ProviderService::run_channel_generation(state, &fresh.id),
                    ProviderService::run_channel_generation(state, &fresh.id)
                );
                assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
                assert_eq!(hits.load(Ordering::SeqCst), 1);
                server.abort();
            })
        });
    }

    #[test]
    #[serial]
    fn generation_cancellation_releases_single_flight_without_automatic_replay() {
        isolated(|state| {
            runtime().block_on(async {
                let (base, hits, server) = upstream(
                    200,
                    response("claude").to_string(),
                    Duration::from_secs(30),
                    false,
                )
                .await;
                let channel = channel(&base);
                seed(state, &channel);
                let plan =
                    ProviderService::preview_channel_generation(state, &channel.id, "claude")
                        .unwrap();
                let second =
                    ProviderService::preview_channel_generation(state, &channel.id, "claude")
                        .unwrap();
                let cancel = async {
                    while hits.load(Ordering::SeqCst) == 0 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    assert!(ProviderService::run_channel_generation(state, &second.id)
                        .await
                        .is_err());
                    ProviderService::cancel_channel_generation(state, &plan.id).unwrap();
                };
                let (result, ()) = tokio::join!(
                    ProviderService::run_channel_generation(state, &plan.id),
                    cancel
                );
                assert_eq!(result.unwrap().outcome, "cancelled");
                assert_eq!(hits.load(Ordering::SeqCst), 1);
                assert!(state
                    .channel_verifications
                    .0
                    .lock()
                    .unwrap()
                    .running
                    .is_empty());
                assert!(
                    ProviderService::preview_channel_generation(state, &channel.id, "claude")
                        .is_ok()
                );
                server.abort();
            })
        });
    }

    #[test]
    #[serial]
    fn generation_does_not_follow_redirects_retry_errors_or_accept_oversized_body() {
        isolated(|state| {
            runtime().block_on(async {
                for (status, body, redirect, expected) in [
                    (307, "private-upstream-error".into(), true, "redirect"),
                    (429, "private-upstream-error".into(), false, "rateLimited"),
                    (
                        401,
                        "private-upstream-error".into(),
                        false,
                        "authentication",
                    ),
                    (503, "private-upstream-error".into(), false, "httpError"),
                    (200, "x".repeat(MAX_BODY + 1), false, "tooLarge"),
                    (
                        200,
                        json!({"error":{"message":"private-upstream-error"}}).to_string(),
                        false,
                        "upstreamError",
                    ),
                ] {
                    let (base, hits, server) =
                        upstream(status, body, Duration::ZERO, redirect).await;
                    let channel = channel(&base);
                    seed(state, &channel);
                    let plan =
                        ProviderService::preview_channel_generation(state, &channel.id, "claude")
                            .unwrap();
                    let result = ProviderService::run_channel_generation(state, &plan.id)
                        .await
                        .unwrap();
                    assert_eq!(result.outcome, expected);
                    assert_eq!(hits.load(Ordering::SeqCst), 1);
                    assert!(!serde_json::to_string(&result)
                        .unwrap()
                        .contains("private-upstream-error"));
                    server.abort();
                }
            })
        });
    }

    #[test]
    #[serial]
    fn generation_plan_uses_saved_independent_models_and_rejects_cross_protocol() {
        isolated(|state| {
            let mut channel = channel("http://127.0.0.1:18888/prefix?private=fake-value");
            seed(state, &channel);
            let mut provider = state
                .db
                .get_provider_by_id(&channel.child_id("codex"), "codex")
                .unwrap()
                .unwrap();
            let mut doc = codex_document(&provider).unwrap();
            doc["model"] = toml_edit::value("independent-codex-model");
            doc["sandbox_mode"] = toml_edit::value("workspace-write");
            provider.settings_config["config"] = doc.to_string().into();
            state.db.save_provider("codex", &provider).unwrap();
            let target = target(state, &channel.id, "codex").unwrap();
            assert_eq!(target.model, "independent-codex-model");
            assert_eq!(target.url.path(), "/prefix/responses");
            assert_eq!(target.url.query(), Some("private=fake-value"));
            channel.connections.codex = Some(SharedChannelConnection {
                api_format: Some("openai_chat".into()),
                ..Default::default()
            });
            seed(state, &channel);
            assert!(
                ProviderService::preview_channel_generation(state, &channel.id, "codex").is_err()
            );
            assert!(!evidence(state, &channel.id, "codex").available);
        });
    }

    #[test]
    fn generation_completion_requires_text_and_known_terminal() {
        assert_eq!(
            classify_response("claude", &response("claude")),
            "succeeded"
        );
        assert_eq!(classify_response("codex", &response("codex")), "succeeded");
        let mut incomplete = response("codex");
        incomplete["status"] = "incomplete".into();
        assert_eq!(classify_response("codex", &incomplete), "unconfirmed");
        let mut no_text = response("claude");
        no_text["content"] = json!([]);
        assert_eq!(classify_response("claude", &no_text), "unconfirmed");
        let mut max_tokens = response("claude");
        max_tokens["stop_reason"] = "max_tokens".into();
        assert_eq!(classify_response("claude", &max_tokens), "unconfirmed");
        let mut contradictory = response("codex");
        contradictory["output"][0]["status"] = "incomplete".into();
        assert_eq!(classify_response("codex", &contradictory), "unconfirmed");
        let mut mixed = response("codex");
        mixed["output"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"reasoning","status":"incomplete"}));
        assert_eq!(classify_response("codex", &mixed), "unconfirmed");
    }

    #[test]
    fn generation_registry_has_bounded_memory_and_expiry() {
        let mut records = Records::default();
        let now = Instant::now();
        for n in 0..MAX_RECORDS + 10 {
            records.finished.push_back(Finished {
                channel_id: format!("channel-{n}"),
                app: "claude".into(),
                fingerprint: "keyed-digest".into(),
                valid: true,
                completed: now,
                result: VerificationResult {
                    id: n.to_string(),
                    app: "claude".into(),
                    protocol: "anthropic",
                    model: "synthetic".into(),
                    started_at: 0,
                    finished_at: 0,
                    elapsed_ms: 1,
                    outcome: "succeeded",
                    http_status: Some(200),
                    mode: VerificationMode::Text,
                    stream: None,
                },
            });
        }
        prune_at(&mut records, now);
        assert_eq!(records.finished.len(), MAX_RECORDS);
        prune_at(&mut records, now + EVIDENCE_TTL);
        assert_eq!(records.finished.len(), MAX_RECORDS);
        prune_at(&mut records, now + EVIDENCE_TTL + Duration::from_secs(1));
        assert!(records.finished.is_empty());
    }

    #[test]
    fn generation_rejects_own_listener_and_outbound_proxy_ports() {
        let url = url::Url::parse("http://localhost:15731/v1").unwrap();
        assert!(own_listener_port(&url, None, Some(15731)));
        let remote = url::Url::parse("https://synthetic.example/v1").unwrap();
        assert!(own_listener_port(
            &remote,
            Some("http://127.0.0.1:15731"),
            Some(15731)
        ));
        assert!(!own_listener_port(&remote, None, Some(15731)));
    }

    #[test]
    #[serial]
    fn generation_sql_import_invalidates_confirmation_even_for_identical_data() {
        isolated(|state| {
            let channel = channel("http://127.0.0.1:18888");
            seed(state, &channel);
            let plan =
                ProviderService::preview_channel_generation(state, &channel.id, "codex").unwrap();
            let sql = state.db.export_sql_string().unwrap();
            let revision = state.db.verification_revision();
            state.db.import_sql_string(&sql).unwrap();
            assert!(state.db.verification_revision() > revision);
            assert!(runtime()
                .block_on(ProviderService::run_channel_generation(state, &plan.id))
                .is_err());
        });
    }

    fn stream_frame(value: Value) -> String {
        format!(
            "event: {}\r\ndata: {value}\r\n\r\n",
            value["type"].as_str().unwrap()
        )
    }
    fn stream_prefix() -> String {
        [
            json!({"type":"response.created","response":{"id":"synthetic-stream","object":"response","status":"in_progress"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"synthetic-text","type":"message","role":"assistant"}}),
            json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":"synthetic-text","delta":"synthetic-private-流式"}),
        ].into_iter().map(stream_frame).collect()
    }
    fn stream_terminal() -> String {
        let mut completed = response("codex");
        completed["id"] = "synthetic-stream".into();
        completed["output"][0]["id"] = "synthetic-text".into();
        stream_frame(json!({"type":"response.completed","response":completed}))
    }
    async fn stream_upstream(
        scenario: &'static str,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let router=axum::Router::new().fallback(move |request: axum::extract::Request| {
            let count=count.clone();async move {
                count.fetch_add(1,Ordering::SeqCst);
                let body:Value=serde_json::from_slice(&axum::body::to_bytes(request.into_body(),MAX_BODY).await.unwrap()).unwrap();
                assert_eq!(body["stream"],true);assert_eq!(body["store"],false);assert_eq!(body["max_output_tokens"],64);
                assert!(body.get("tools").is_none());assert!(body.get("previous_response_id").is_none());
                assert!(body.to_string().contains(PROMPT));
                let stream=async_stream::stream! {
                    yield Ok::<_,std::io::Error>(axum::body::Bytes::from(stream_prefix()));
                    match scenario {
                        "success"=> {yield Ok(axum::body::Bytes::from(stream_terminal()));std::future::pending::<()>().await;}
                        "wait"=>std::future::pending::<()>().await,
                        "large"=>yield Ok(axum::body::Bytes::from(vec![b'x';MAX_BODY+1])),
                        "error"=>yield Ok(axum::body::Bytes::from(stream_frame(json!({"type":"error","message":"synthetic-private-error"})))),
                        _=>{}
                    }
                };
                axum::http::Response::builder().header("content-type","text/event-stream; charset=utf-8").body(axum::body::Body::from_stream(stream)).unwrap()
            }
        });
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (format!("http://{address}"), hits, task)
    }

    #[test]
    #[serial]
    fn stream_single_send_confirmation_scope_cancellation_and_config_invalidation() {
        isolated(|state| {
            runtime().block_on(async {
                let (base, hits, server) = stream_upstream("wait").await;
                let mut channel = channel(&base);
                seed(state, &channel);
                assert!(ProviderService::preview_channel_verification(
                    state,
                    &channel.id,
                    "claude",
                    VerificationMode::Stream
                )
                .is_err());
                let cancelled = ProviderService::preview_channel_verification(
                    state,
                    &channel.id,
                    "codex",
                    VerificationMode::Stream,
                )
                .unwrap();
                assert!(matches!(cancelled.mode, VerificationMode::Stream));
                ProviderService::cancel_channel_generation(state, &cancelled.id).unwrap();
                assert!(
                    ProviderService::run_channel_generation(state, &cancelled.id)
                        .await
                        .is_err()
                );
                assert_eq!(hits.load(Ordering::SeqCst), 0);
                let stale = ProviderService::preview_channel_verification(
                    state,
                    &channel.id,
                    "codex",
                    VerificationMode::Stream,
                )
                .unwrap();
                channel.api_key = "fake-rotated-stream-key".into();
                seed(state, &channel);
                assert!(ProviderService::run_channel_generation(state, &stale.id)
                    .await
                    .is_err());
                assert_eq!(hits.load(Ordering::SeqCst), 0);
                let plan = ProviderService::preview_channel_verification(
                    state,
                    &channel.id,
                    "codex",
                    VerificationMode::Stream,
                )
                .unwrap();
                let run = ProviderService::run_channel_generation(state, &plan.id);
                tokio::pin!(run);
                let cancel = async {
                    tokio::time::timeout(Duration::from_secs(4), async {
                        loop {
                            let observed = stream_evidence(state, &channel.id, "codex");
                            if observed
                                .progress
                                .as_ref()
                                .is_some_and(|p| p.first_text_ms.is_some())
                            {
                                break;
                            }
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                    assert!(ProviderService::run_channel_generation(state, &plan.id)
                        .await
                        .is_err());
                    assert_eq!(evidence(state, &channel.id, "codex").state, "unknown");
                    channel.models.codex.as_mut().unwrap().model =
                        Some("changed-while-running".into());
                    seed(state, &channel);
                    let changed = stream_evidence(state, &channel.id, "codex");
                    assert_eq!(changed.reason, Some("configurationChanged"));
                    assert!(changed.progress.is_none());
                    ProviderService::cancel_channel_generation(state, &plan.id).unwrap();
                };
                let (result, ()) = tokio::join!(run, cancel);
                let result = result.unwrap();
                assert_eq!(result.outcome, "cancelled");
                assert!(result.stream.unwrap().first_text_ms.is_some());
                assert_eq!(hits.load(Ordering::SeqCst), 1);
                assert_eq!(stream_evidence(state, &channel.id, "codex").state, "stale");
                channel.models.codex.as_mut().unwrap().model = Some("changed-stream-model".into());
                seed(state, &channel);
                assert_eq!(stream_evidence(state, &channel.id, "codex").state, "stale");
                server.abort();
            })
        });
    }

    #[test]
    #[serial]
    fn stream_total_timeout_preserves_first_text_without_replay() {
        isolated(|state| {
            runtime().block_on(async {
                let (base, hits, server) = stream_upstream("wait").await;
                let channel = channel(&base);
                seed(state, &channel);
                let resolved = target(state, &channel.id, "codex").unwrap();
                let progress = Mutex::new(StreamObservation::default());
                let cancelled = CancellationToken::new();
                let (outcome, _) = await_check(
                    &cancelled,
                    Duration::from_secs(2),
                    send_once(
                        state,
                        &resolved,
                        VerificationMode::Stream,
                        &progress,
                        Instant::now(),
                    ),
                )
                .await;
                assert_eq!(outcome, "timeout");
                assert!(progress.lock().unwrap().first_text_ms.is_some());
                assert_eq!(progress.lock().unwrap().terminal, None);
                assert_eq!(hits.load(Ordering::SeqCst), 1);
                server.abort();
            })
        });
    }

    #[test]
    #[serial]
    fn stream_terminal_stops_without_eof_but_partial_errors_and_oversize_never_succeed() {
        isolated(|state| {
            runtime().block_on(async {
                for (scenario, expected) in [
                    ("success", "succeeded"),
                    ("eof", "unconfirmed"),
                    ("error", "upstreamError"),
                    ("large", "tooLarge"),
                ] {
                    let (base, hits, server) = stream_upstream(scenario).await;
                    let channel = channel(&base);
                    seed(state, &channel);
                    let plan = ProviderService::preview_channel_verification(
                        state,
                        &channel.id,
                        "codex",
                        VerificationMode::Stream,
                    )
                    .unwrap();
                    let result = tokio::time::timeout(
                        Duration::from_secs(4),
                        ProviderService::run_channel_generation(state, &plan.id),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                    assert_eq!(result.outcome, expected, "{scenario}");
                    assert_eq!(hits.load(Ordering::SeqCst), 1);
                    assert!(!serde_json::to_string(&result)
                        .unwrap()
                        .contains("synthetic-private"));
                    if scenario != "large" {
                        assert!(result.stream.unwrap().first_text_ms.is_some());
                    }
                    server.abort();
                }
            })
        });
    }
}
