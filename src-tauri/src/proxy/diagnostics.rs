//! Bounded request lifecycles for desktop IPC. The registry never owns request
//! or response content, credentials, session identifiers, or error messages.

mod response;
pub(crate) use response::ExpectedCandidates;

use super::ProxyError;
use crate::services::provider::codex_proxy_evidence::ConfigurationProof;
use axum::extract::Request;
use axum::response::Response;
use serde::Serialize;
use std::{
    collections::{hash_map::RandomState, HashMap, VecDeque},
    future::Future,
    hash::BuildHasher,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::Duration,
};
use tokio::time::Instant;

const MAX_ACTIVE: usize = 128;
const MAX_RECENT: usize = 64;
const MAX_STEPS: usize = 48;
const RETENTION: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Phase {
    Sending,
    CoolingDown,
    RecoveryQueued,
    Retrying,
    FailingOver,
    Streaming,
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
    Unconfirmed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Reason {
    RetryAfter,
    RateLimitBackoff,
    SharedCooldown,
    RecoveryPermit,
    RateLimitRecovery,
    TransientBackoff,
    RequestCorrection,
    ProxyStopped,
    ClientDisconnected,
    UpstreamCancelled,
    ObservationLimit,
    UnsupportedResponse,
}

/// The protocol delivered to the client, selected by its handler rather than
/// inferred from an application name that may serve several different APIs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResponseProtocol {
    Messages,
    Chat,
    Responses,
    Gemini,
    Http,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ErrorClass {
    RateLimited,
    Billing,
    Authentication,
    Permission,
    InvalidRequest,
    NoProvider,
    Network,
    Timeout,
    RecoveryBudget,
    Upstream,
    ResponseTooLarge,
    ResponseInterrupted,
    Incomplete,
    RecoveryWaitLimit,
    Internal,
}

/// Only resolved local policy values and finite provenance labels cross IPC.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum BudgetSource {
    ProviderOverride,
    Application,
    Disabled,
    RecoveryRemaining,
    CarriedRecovery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BudgetValue {
    pub(crate) milliseconds: u64,
    pub(crate) source: BudgetSource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RequestBudget {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) first_byte: Option<BudgetValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) idle: Option<BudgetValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) non_streaming: Option<BudgetValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) recovery: Option<BudgetValue>,
    pub(crate) provider_attempt_limit: usize,
    pub(crate) same_provider_retry_limit: u32,
    pub(crate) rate_limit_retry_enabled: bool,
    pub(crate) rate_limit_wait_limit_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum RecoveryStopReason {
    StatefulRequest,
    ResponseCommitted,
    NonRetryable,
    AccountRoute,
    RecoveryBudgetExhausted,
    ProviderAttemptLimit,
    NoMoreCandidates,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiagnosticError {
    class: ErrorClass,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_status: Option<u16>,
}

impl DiagnosticError {
    pub(crate) const fn new(class: ErrorClass) -> Self {
        Self {
            class,
            http_status: None,
        }
    }

    pub(crate) const fn http(status: u16) -> Self {
        let class = match status {
            401 => ErrorClass::Authentication,
            403 => ErrorClass::Permission,
            408 | 504 => ErrorClass::Timeout,
            413 => ErrorClass::ResponseTooLarge,
            429 => ErrorClass::RateLimited,
            400..=499 => ErrorClass::InvalidRequest,
            _ => ErrorClass::Upstream,
        };
        Self {
            class,
            http_status: Some(status),
        }
    }

    fn phase(self) -> Phase {
        if matches!(self.class, ErrorClass::Timeout | ErrorClass::RecoveryBudget) {
            Phase::TimedOut
        } else {
            Phase::Failed
        }
    }
}

impl From<&ProxyError> for DiagnosticError {
    fn from(error: &ProxyError) -> Self {
        use ProxyError::*;
        Self::new(match error {
            UpstreamError { status, .. } => return Self::http(*status),
            RateLimited { .. } => return Self::http(429),
            BillingExhausted(_) => ErrorClass::Billing,
            Timeout(_) | StreamIdleTimeout(_) => ErrorClass::Timeout,
            RecoveryBudgetExceeded => ErrorClass::RecoveryBudget,
            AuthError(_) => ErrorClass::Authentication,
            ForwardFailed(_) => ErrorClass::Network,
            NoAvailableProvider
            | AllProvidersCircuitOpen
            | NoProvidersConfigured
            | MaxRetriesExceeded
            | ProviderUnhealthy(_) => ErrorClass::NoProvider,
            InvalidRequest(_) | ConfigError(_) => ErrorClass::InvalidRequest,
            ResponseBodyTooLarge(_) => ErrorClass::ResponseTooLarge,
            _ => ErrorClass::Internal,
        })
    }
}

impl std::fmt::Display for DiagnosticError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.class)?;
        if let Some(status) = self.http_status {
            write!(f, " (HTTP {status})")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Step {
    phase: Phase,
    attempt: u32,
    offset_ms: u64,
    elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<Reason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    planned_wait_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wait_limit_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recovery_budget_remaining_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    budget: Option<RequestBudget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recovery_stop_reason: Option<RecoveryStopReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<DiagnosticError>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Summary {
    id: String,
    app_type: String,
    started_at_ms: i64,
    elapsed_ms: u64,
    attempts: u32,
    current: Step,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Detail {
    #[serde(flatten)]
    summary: Summary,
    steps: Vec<Step>,
    omitted_steps: u64,
}

impl Detail {
    pub(crate) fn app_type(&self) -> &str {
        &self.summary.app_type
    }

    pub(crate) fn contains_provider(&self, reference: &str) -> bool {
        self.steps
            .iter()
            .any(|step| step.provider_ref.as_deref() == Some(reference))
    }
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    active: Vec<Summary>,
    recent: Vec<Summary>,
    untracked_active: usize,
}

struct Record {
    id: String,
    app_type: String,
    started: Instant,
    started_at_ms: i64,
    attempts: u32,
    steps: VecDeque<Step>,
    omitted_steps: u64,
    ended: Option<Instant>,
    proxy_completion: Option<(ConfigurationProof, ProxyCompletion)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ResponsesTransport {
    Json,
    Sse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProxyCompletion {
    pub completed_at: i64,
    pub transport: ResponsesTransport,
}

fn ms(duration: Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

fn fingerprint(namespace: &str, app: &str, value: &str) -> u64 {
    // Keyed for this process. Arbitrary identifiers can contain secrets, even
    // if they look like valid provider IDs or model names.
    static KEY: OnceLock<RandomState> = OnceLock::new();
    KEY.get_or_init(RandomState::new)
        .hash_one((namespace, app, value))
}

pub(crate) fn provider_ref(app: &str, id: &str) -> String {
    format!("p-{:016x}", fingerprint("provider", app, id))
}

fn model_ref(app: &str, model: &str) -> String {
    match model {
        // Exact public identifiers only. User-defined aliases and arbitrary
        // upstream model names must never be serialized as text.
        "gpt-5"
        | "gpt-5-mini"
        | "gpt-5.1"
        | "gpt-5.1-codex"
        | "gpt-5.2"
        | "gpt-5.2-codex"
        | "gpt-5.3-codex"
        | "gpt-5.4"
        | "gpt-5.4-mini"
        | "gpt-5.5"
        | "claude-opus-4-6"
        | "claude-sonnet-4-6"
        | "claude-haiku-4-5"
        | "gemini-2.5-pro"
        | "gemini-2.5-flash"
        | "gemini-3-pro-preview"
        | "gemini-3-flash-preview" => model.to_owned(),
        _ => format!("m-{:016x}", fingerprint("model", app, model)),
    }
}

impl Record {
    fn current(&mut self) -> &mut Step {
        self.steps.back_mut().expect("request has an initial step")
    }

    fn advance(&mut self, phase: Phase, reason: Option<Reason>) -> &mut Step {
        let offset = ms(self.started.elapsed());
        let current = self.current();
        current.elapsed_ms = offset.saturating_sub(current.offset_ms);
        let provider_ref = current.provider_ref.clone();
        let model = current.model.clone();
        let recovery_budget_remaining_ms = current.recovery_budget_remaining_ms;
        let budget = current.budget;
        let recovery_stop_reason = current.recovery_stop_reason;
        if self.steps.len() >= MAX_STEPS {
            // Keep the start and the latest steps, including the outcome.
            self.steps.remove(1);
            self.omitted_steps += 1;
        }
        self.steps.push_back(Step {
            phase,
            attempt: self.attempts,
            offset_ms: offset,
            elapsed_ms: 0,
            provider_ref,
            model,
            reason,
            planned_wait_ms: None,
            wait_limit_ms: None,
            recovery_budget_remaining_ms,
            budget,
            recovery_stop_reason,
            error: None,
        });
        self.current()
    }

    fn summary(&self) -> Summary {
        let elapsed_ms = ms(self.ended.unwrap_or_else(Instant::now) - self.started);
        let mut current = self.steps.back().expect("initial step").clone();
        if self.ended.is_none() {
            current.elapsed_ms = elapsed_ms.saturating_sub(current.offset_ms);
        }
        Summary {
            id: self.id.clone(),
            app_type: self.app_type.clone(),
            started_at_ms: self.started_at_ms,
            elapsed_ms,
            attempts: self.attempts,
            current,
        }
    }

    fn detail(&self) -> Detail {
        let summary = self.summary();
        let mut steps: Vec<_> = self.steps.iter().cloned().collect();
        if let Some(last) = steps.last_mut() {
            *last = summary.current.clone();
        }
        Detail {
            summary,
            steps,
            omitted_steps: self.omitted_steps,
        }
    }
}

#[derive(Default)]
struct Registry {
    accepting: bool,
    generation: u64,
    totals: CompletionTotals,
    active: HashMap<String, Record>,
    recent: VecDeque<Record>,
    untracked_active: usize,
}

/// Fixed-size aggregates also cover requests omitted from the bounded timeline.
#[derive(Default)]
struct CompletionTotals {
    total: u64,
    pending: u64,
    succeeded: u64,
    failed: u64,
    timed_out: u64,
    cancelled: u64,
    unconfirmed: u64,
    last_request_at: Option<String>,
}

impl CompletionTotals {
    fn finish(&mut self, outcome: Outcome) {
        self.pending = self.pending.saturating_sub(1);
        let count = match outcome {
            Outcome::Success | Outcome::ResponsesCompleted(_) => &mut self.succeeded,
            Outcome::Error(error) if error.phase() == Phase::TimedOut => &mut self.timed_out,
            Outcome::Error(_) => &mut self.failed,
            Outcome::Cancelled(_) => &mut self.cancelled,
            Outcome::Unconfirmed(_) => &mut self.unconfirmed,
        };
        *count = count.saturating_add(1);
    }
}

impl Registry {
    fn prune(&mut self) {
        self.prune_at(Instant::now());
    }

    fn prune_at(&mut self, now: Instant) {
        self.recent.retain(|row| {
            row.ended
                .is_some_and(|ended| now.duration_since(ended) < RETENTION)
        });
    }

    fn archive(&mut self, mut record: Record, outcome: Outcome) {
        let (phase, reason, error) = match outcome {
            Outcome::Success | Outcome::ResponsesCompleted(_) => (Phase::Succeeded, None, None),
            Outcome::Error(error) => (error.phase(), None, Some(error)),
            Outcome::Cancelled(reason) => (Phase::Cancelled, Some(reason), None),
            Outcome::Unconfirmed(reason) => (Phase::Unconfirmed, Some(reason), None),
        };
        let terminal = record.advance(phase, reason);
        terminal.error = error;
        if matches!(
            outcome,
            Outcome::Success | Outcome::ResponsesCompleted(_) | Outcome::Cancelled(_)
        ) {
            terminal.recovery_stop_reason = None;
        }
        record.ended = Some(Instant::now());
        if self.recent.len() == MAX_RECENT {
            self.recent.pop_back();
        }
        self.recent.push_front(record);
    }
}

#[derive(Default)]
pub(crate) struct Diagnostics {
    registry: Mutex<Registry>,
    reaper: OnceLock<tokio::task::AbortHandle>,
}

impl Diagnostics {
    fn lock(&self) -> MutexGuard<'_, Registry> {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn start(self: &Arc<Self>) {
        self.lock().accepting = true;
        self.reaper.get_or_init(|| {
            let store = Arc::downgrade(self);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    let Some(store) = store.upgrade() else { break };
                    store.lock().prune();
                }
            })
            .abort_handle()
        });
    }

    pub(crate) fn stop(&self) {
        let mut registry = self.lock();
        registry.accepting = false;
        registry.generation = registry.generation.wrapping_add(1);
        registry.totals.cancelled = registry
            .totals
            .cancelled
            .saturating_add(registry.totals.pending);
        registry.totals.pending = 0;
        registry.untracked_active = 0;
        let mut active: Vec<_> = registry
            .active
            .drain()
            .map(|(_, request)| request)
            .collect();
        active.sort_unstable_by_key(|request| request.started);
        for record in active {
            registry.archive(record, Outcome::Cancelled(Reason::ProxyStopped));
        }
        for record in &mut registry.recent {
            record.proxy_completion = None;
        }
        registry.prune();
    }

    fn begin(self: &Arc<Self>, app_type: &str) -> Option<RequestGuard> {
        let mut registry = self.lock();
        if !registry.accepting {
            return None;
        }
        registry.prune();
        registry.totals.total = registry.totals.total.saturating_add(1);
        registry.totals.pending = registry.totals.pending.saturating_add(1);
        registry.totals.last_request_at = Some(chrono::Utc::now().to_rfc3339());
        let trace = if registry.active.len() < MAX_ACTIVE {
            let id = uuid::Uuid::new_v4().simple().to_string();
            let started = Instant::now();
            let record = Record {
                id: id.clone(),
                app_type: app_type.to_owned(),
                started,
                started_at_ms: chrono::Utc::now().timestamp_millis(),
                attempts: 0,
                steps: VecDeque::from([Step {
                    phase: Phase::Sending,
                    attempt: 0,
                    offset_ms: 0,
                    elapsed_ms: 0,
                    provider_ref: None,
                    model: None,
                    reason: None,
                    planned_wait_ms: None,
                    wait_limit_ms: None,
                    recovery_budget_remaining_ms: None,
                    budget: None,
                    recovery_stop_reason: None,
                    error: None,
                }]),
                omitted_steps: 0,
                ended: None,
                proxy_completion: None,
            };
            registry.active.insert(id.clone(), record);
            Some(RequestTrace {
                store: self.clone(),
                id,
            })
        } else {
            registry.untracked_active = registry.untracked_active.saturating_add(1);
            None
        };
        Some(RequestGuard {
            store: self.clone(),
            trace,
            armed: true,
            generation: registry.generation,
            configuration_proof: None,
        })
    }

    pub(crate) fn apply_status(&self, status: &mut super::types::ProxyStatus) {
        let registry = self.lock();
        let totals = &registry.totals;
        status.total_requests = totals.total;
        status.pending_requests = totals.pending;
        status.success_requests = totals.succeeded;
        status.failed_requests = totals.failed;
        status.timed_out_requests = totals.timed_out;
        status.cancelled_requests = totals.cancelled;
        status.unconfirmed_requests = totals.unconfirmed;
        status.last_request_at.clone_from(&totals.last_request_at);
        let confirmed = totals
            .succeeded
            .saturating_add(totals.failed)
            .saturating_add(totals.timed_out);
        status.success_rate = if confirmed == 0 {
            0.0
        } else {
            (totals.succeeded as f64 / confirmed as f64 * 100.0) as f32
        };
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        let mut registry = self.lock();
        registry.prune();
        let mut active: Vec<_> = registry.active.values().map(Record::summary).collect();
        active.sort_unstable_by(|a, b| b.started_at_ms.cmp(&a.started_at_ms).then(a.id.cmp(&b.id)));
        Snapshot {
            active,
            recent: registry.recent.iter().map(Record::summary).collect(),
            untracked_active: registry.untracked_active,
        }
    }

    pub(crate) fn detail(&self, id: &str) -> Option<Detail> {
        let mut registry = self.lock();
        registry.prune();
        registry
            .active
            .get(id)
            .or_else(|| registry.recent.iter().find(|record| record.id == id))
            .map(Record::detail)
    }

    pub(crate) fn proxy_completion(&self, proof: &ConfigurationProof) -> Option<ProxyCompletion> {
        let mut registry = self.lock();
        registry.prune();
        registry.recent.iter().find_map(|record| {
            let (observed, completion) = record.proxy_completion.as_ref()?;
            (observed == proof).then_some(*completion)
        })
    }
}

impl Drop for Diagnostics {
    fn drop(&mut self) {
        if let Some(reaper) = self.reaper.get() {
            reaper.abort();
        }
    }
}

#[derive(Clone)]
pub(crate) struct RequestTrace {
    store: Arc<Diagnostics>,
    id: String,
}

impl RequestTrace {
    fn update(&self, edit: impl FnOnce(&mut Record)) {
        if let Some(record) = self.store.lock().active.get_mut(&self.id) {
            edit(record);
        }
    }

    pub(crate) fn provider(&self, id: &str, failover: bool) {
        self.update(|record| {
            let reference = provider_ref(&record.app_type, id);
            let phase = if failover {
                Phase::FailingOver
            } else {
                Phase::Sending
            };
            let current = if failover {
                record.advance(phase, None)
            } else {
                record.current()
            };
            current.provider_ref = Some(reference);
            current.model = None;
            current.recovery_budget_remaining_ms = None;
            current.budget = None;
            current.recovery_stop_reason = None;
        });
    }

    pub(crate) fn send(&self, model: Option<&str>) {
        self.update(|record| {
            let model = model
                .filter(|model| !model.is_empty() && *model != "unknown")
                .map(|model| model_ref(&record.app_type, model));
            let (phase, reason, followed_wait) = {
                let current = record.current();
                (
                    current.phase,
                    current.reason,
                    current.planned_wait_ms.is_some(),
                )
            };
            record.attempts = record.attempts.saturating_add(1);
            let attempt = record.attempts;
            let current = if followed_wait {
                record.advance(phase, reason)
            } else {
                record.current()
            };
            current.attempt = attempt;
            current.model = model;
            current.recovery_stop_reason = None;
        });
    }

    pub(crate) fn step(
        &self,
        phase: Phase,
        reason: Reason,
        planned_wait_ms: Option<u64>,
        wait_limit_ms: Option<u64>,
    ) {
        self.update(|record| {
            let step = record.advance(phase, Some(reason));
            step.planned_wait_ms = planned_wait_ms;
            step.wait_limit_ms = wait_limit_ms;
        });
    }

    pub(crate) fn note_error(&self, error: DiagnosticError) {
        self.update(|record| record.current().error = Some(error));
    }

    pub(crate) fn recovery_budget(&self, remaining_ms: Option<u64>) {
        self.update(|record| record.current().recovery_budget_remaining_ms = remaining_ms);
    }

    pub(crate) fn budget(&self, budget: RequestBudget) {
        self.update(|record| record.current().budget = Some(budget));
    }

    pub(crate) fn recovery_stopped(&self, reason: RecoveryStopReason) {
        self.update(|record| record.current().recovery_stop_reason = Some(reason));
    }

    fn streaming(&self) {
        self.update(|record| {
            record.advance(Phase::Streaming, None);
        });
    }
}

#[derive(Clone, Copy)]
enum Outcome {
    Success,
    ResponsesCompleted(ResponsesTransport),
    Error(DiagnosticError),
    Cancelled(Reason),
    Unconfirmed(Reason),
}

struct RequestGuard {
    store: Arc<Diagnostics>,
    trace: Option<RequestTrace>,
    armed: bool,
    generation: u64,
    configuration_proof: Option<ConfigurationProof>,
}

impl RequestGuard {
    fn finish(&mut self, outcome: Outcome) {
        if !std::mem::replace(&mut self.armed, false) {
            return;
        }
        let mut registry = self.store.lock();
        if self.generation != registry.generation {
            return;
        }
        registry.totals.finish(outcome);
        if let Some(trace) = self.trace.take() {
            if let Some(mut record) = registry.active.remove(&trace.id) {
                if let (Outcome::ResponsesCompleted(transport), Some(proof)) =
                    (outcome, self.configuration_proof.take())
                {
                    record.proxy_completion = Some((
                        proof,
                        ProxyCompletion {
                            completed_at: chrono::Utc::now().timestamp_millis(),
                            transport,
                        },
                    ));
                }
                registry.archive(record, outcome);
                registry.prune();
            }
        } else {
            registry.untracked_active = registry.untracked_active.saturating_sub(1);
        }
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.finish(Outcome::Cancelled(Reason::ClientDisconnected));
    }
}

/// Own the diagnostics lease through request parsing, routing and delivery.
/// Only the desktop command surfaces the record. Nothing is added to HTTP.
pub(crate) async fn track<F>(
    store: Arc<Diagnostics>,
    app_type: &str,
    protocol: ResponseProtocol,
    mut request: Request,
    handle: impl FnOnce(Request) -> F,
) -> Result<Response, ProxyError>
where
    F: Future<Output = Result<Response, ProxyError>>,
{
    let Some(mut guard) = store.begin(app_type) else {
        return handle(request).await;
    };
    if let Some(trace) = &guard.trace {
        request.extensions_mut().insert(trace.clone());
    }
    let head = request.method() == http::Method::HEAD;
    match handle(request).await {
        Ok(response) => Ok(response::observe(response, guard, head, protocol)),
        Err(error) => {
            guard.finish(Outcome::Error((&error).into()));
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn completion_totals_cover_capacity_overflow_and_retire_stopped_guards() {
        let store = Arc::new(Diagnostics::default());
        store.start();
        let mut requests: Vec<_> = (0..MAX_ACTIVE + 5)
            .map(|_| store.begin("codex").unwrap())
            .collect();
        assert_eq!(store.snapshot().untracked_active, 5);
        requests[MAX_ACTIVE].finish(Outcome::Success);
        requests[MAX_ACTIVE + 1]
            .finish(Outcome::Error(DiagnosticError::new(ErrorClass::Incomplete)));
        requests[MAX_ACTIVE + 2].finish(Outcome::Error(DiagnosticError::new(ErrorClass::Timeout)));
        requests[MAX_ACTIVE + 3].finish(Outcome::Cancelled(Reason::ClientDisconnected));
        requests[MAX_ACTIVE + 4].finish(Outcome::Unconfirmed(Reason::ObservationLimit));
        let mut status = super::super::types::ProxyStatus::default();
        store.apply_status(&mut status);
        assert_eq!(status.total_requests, (MAX_ACTIVE + 5) as u64);
        assert_eq!(status.pending_requests, MAX_ACTIVE as u64);
        assert_eq!(
            (
                status.success_requests,
                status.failed_requests,
                status.timed_out_requests,
                status.cancelled_requests,
                status.unconfirmed_requests
            ),
            (1, 1, 1, 1, 1)
        );
        assert!((status.success_rate - 100.0 / 3.0).abs() < 0.001);
        store.stop();
        store.start();
        let mut current = store.begin("claude").unwrap();
        // A delayed old Drop cannot decrement the new untracked/pending state.
        drop(requests);
        store.apply_status(&mut status);
        assert_eq!(status.pending_requests, 1);
        assert_eq!(status.cancelled_requests, (MAX_ACTIVE + 1) as u64);
        current.finish(Outcome::Success);
        current.finish(Outcome::Error(DiagnosticError::new(ErrorClass::Internal)));
        store.apply_status(&mut status);
        assert_eq!(status.success_requests, 2);
        assert_eq!(status.failed_requests, 1);
        assert_eq!(status.pending_requests, 0);
        assert_eq!(
            status.total_requests,
            status.success_requests
                + status.failed_requests
                + status.timed_out_requests
                + status.cancelled_requests
                + status.unconfirmed_requests
        );
    }

    #[tokio::test]
    async fn recovery_budget_diagnostic_is_bounded_numeric_metadata_with_timeout_terminal() {
        let store = Arc::new(Diagnostics::default());
        store.start();
        let mut request = store.begin("codex").unwrap();
        let trace = request.trace.as_ref().unwrap();
        let id = trace.id.clone();
        trace.provider("synthetic-private-provider", false);
        trace.recovery_budget(Some(1234));
        trace.send(Some("synthetic-private-model"));
        trace.step(Phase::CoolingDown, Reason::RetryAfter, Some(3000), None);
        trace.recovery_budget(Some(0));
        request.finish(Outcome::Error((&ProxyError::RecoveryBudgetExceeded).into()));
        let row = store.detail(&id).unwrap();
        assert_eq!(row.summary.current.phase, Phase::TimedOut);
        assert_eq!(
            row.summary.current.error.unwrap().class,
            ErrorClass::RecoveryBudget
        );
        let text = serde_json::to_string(&row).unwrap();
        assert!(text.contains("recoveryBudgetRemainingMs"));
        assert!(!text.contains("synthetic-private"));
    }

    #[tokio::test]
    async fn budget_facts_follow_steps_but_provider_and_new_send_clear_stale_stop_reasons() {
        let store = Arc::new(Diagnostics::default());
        store.start();
        let mut request = store.begin("codex").unwrap();
        let trace = request.trace.as_ref().unwrap();
        let id = trace.id.clone();
        let budget = RequestBudget {
            first_byte: None,
            idle: None,
            non_streaming: Some(BudgetValue {
                milliseconds: 0,
                source: BudgetSource::Disabled,
            }),
            recovery: None,
            provider_attempt_limit: 2,
            same_provider_retry_limit: 1,
            rate_limit_retry_enabled: true,
            rate_limit_wait_limit_ms: 5000,
        };
        trace.provider("fake-private-key", false);
        trace.budget(budget);
        trace.send(Some("private-prompt"));
        trace.recovery_stopped(RecoveryStopReason::NonRetryable);
        trace.step(Phase::Retrying, Reason::TransientBackoff, Some(1), None);
        trace.send(Some("private-prompt"));
        let row = store.detail(&id).unwrap();
        assert_eq!(row.summary.current.budget, Some(budget));
        assert_eq!(row.summary.current.recovery_stop_reason, None);
        trace.recovery_stopped(RecoveryStopReason::NonRetryable);
        trace.provider("fake-fallback-key", true);
        let row = store.detail(&id).unwrap();
        assert_eq!(row.summary.current.budget, None);
        assert_eq!(row.summary.current.recovery_stop_reason, None);
        trace.budget(budget);
        trace.send(None);
        trace.recovery_stopped(RecoveryStopReason::NoMoreCandidates);
        request.finish(Outcome::Error(DiagnosticError::http(503)));
        let row = store.detail(&id).unwrap();
        assert_eq!(row.summary.current.budget, Some(budget));
        assert_eq!(
            row.summary.current.recovery_stop_reason,
            Some(RecoveryStopReason::NoMoreCandidates)
        );
        let encoded = serde_json::to_string(&row).unwrap();
        assert!(!encoded.contains("fake-private"));
        assert!(!encoded.contains("fake-fallback"));
        assert!(!encoded.contains("private-prompt"));
    }

    #[tokio::test]
    async fn history_expiration_and_capacity_never_evict_other_live_requests() {
        let store = Arc::new(Diagnostics::default());
        store.start();
        let mut live: Vec<_> = (0..MAX_ACTIVE)
            .map(|_| store.begin("codex").unwrap())
            .collect();
        let kept = live[0].trace.as_ref().unwrap().id.clone();
        let overflow = store.begin("claude").unwrap();
        let before = store.snapshot();
        assert_eq!(before.active.len(), MAX_ACTIVE);
        assert_eq!(before.untracked_active, 1);
        drop(overflow);
        assert_eq!(store.snapshot().untracked_active, 0);

        let discarded = live[1].trace.as_ref().unwrap().id.clone();
        for request in live.drain(1..) {
            drop(request);
        }
        assert_eq!(store.snapshot().recent.len(), MAX_RECENT);
        assert!(store.detail(&discarded).is_none());
        assert!(store.detail(&kept).is_some());

        let expired = {
            let mut registry = store.lock();
            let ended = Instant::now();
            let id = {
                let record = registry.recent.front_mut().unwrap();
                record.ended = Some(ended);
                record.id.clone()
            };
            registry.prune_at(ended + RETENTION + Duration::from_secs(1));
            id
        };
        assert!(store
            .lock()
            .recent
            .iter()
            .all(|record| record.id != expired));

        store.stop();
        assert!(store.snapshot().active.is_empty());
        drop(live);
        let stopped = store.detail(&kept).unwrap();
        assert_eq!(stopped.summary.current.phase, Phase::Cancelled);
        assert_eq!(stopped.summary.current.reason, Some(Reason::ProxyStopped));
        assert!(store.begin("codex").is_none());
    }

    #[tokio::test]
    async fn timelines_only_retain_bounded_steps_and_safe_fields() {
        let store = Arc::new(Diagnostics::default());
        store.start();
        let mut request = store.begin("codex").unwrap();
        let trace = request.trace.as_ref().unwrap();
        let id = trace.id.clone();
        for _ in 0..MAX_STEPS + 5 {
            trace.provider("fake-key-in-provider-id", false);
            trace.send(Some("private-model-value"));
            trace.step(Phase::Retrying, Reason::TransientBackoff, Some(20), None);
        }
        request.finish(Outcome::Error(
            (&ProxyError::UpstreamError {
                status: 503,
                body: Some("private upstream error and session text".into()),
            })
                .into(),
        ));
        let row = store.detail(&id).unwrap();
        assert_eq!(row.steps.len(), MAX_STEPS);
        assert!(row.omitted_steps > 0);
        assert_eq!(row.steps[0].phase, Phase::Sending);
        assert_eq!(row.summary.current.phase, Phase::Failed);
        assert_eq!(row.summary.current.error, Some(DiagnosticError::http(503)));
        let json = serde_json::to_string(&row).unwrap();
        for private in [
            "fake-key-in-provider-id",
            "private-model-value",
            "private upstream error",
        ] {
            assert!(!json.contains(private));
        }
    }
}
