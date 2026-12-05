use super::*;
use crate::app_config::AppType;
use crate::provider::{
    ClaudeModelConfig, CodexModelConfig, LocalProxyRequestOverrides, UniversalProvider,
};
use crate::proxy::diagnostics::{CompletionTransport, ProxyCompletion};
use crate::services::provider::proxy_evidence;
use axum::{body::Body, http::StatusCode, response::IntoResponse, Json};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::Notify;
use tower::Service;

const KEY: &str = "fake-proxy-evidence-key";
const MODEL: &str = "synthetic-codex-evidence";
const CLAUDE_MODEL: &str = "synthetic-claude-evidence";
const RESPONSE_ID: &str = "private-synthetic-response-id";
const PREFIX: &str =
    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"synthetic private text\"}\n\n";

fn completed() -> Value {
    json!({"id": RESPONSE_ID, "object": "response", "status": "completed", "output": []})
}

fn frame(kind: &str, response: Value) -> String {
    format!(
        "event: {kind}\ndata: {}\n\n",
        json!({"type": kind, "response": response})
    )
}

fn sse(body: impl Into<Body>) -> axum::response::Response {
    ([("content-type", "text/event-stream")], body.into()).into_response()
}

struct Fixture {
    proxy: ProxyServer,
    db: Arc<Database>,
    base: String,
    channel: UniversalProvider,
    backup: UniversalProvider,
    client: reqwest::Client,
    upstream: JoinHandle<()>,
}

impl Fixture {
    async fn start(router: Router, failover: bool) -> Self {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let upstream = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let db = Arc::new(Database::memory().unwrap());
        let mut channel = UniversalProvider::new(
            "synthetic-evidence".into(),
            "Synthetic evidence".into(),
            "custom".into(),
            format!("{upstream}/primary/v1"),
            KEY.into(),
        );
        channel.apps.codex = true;
        channel.models.codex = Some(CodexModelConfig {
            model: Some(MODEL.into()),
            ..Default::default()
        });
        channel.apps.claude = true;
        channel.models.claude = Some(ClaudeModelConfig {
            model: Some(CLAUDE_MODEL.into()),
            ..Default::default()
        });
        let mut backup = channel.clone();
        backup.id = "synthetic-evidence-backup".into();
        backup.base_url = format!("{upstream}/backup/v1");
        backup.api_key = "fake-backup-key".into();
        backup
            .child_ids
            .insert("codex".into(), "synthetic-adopted-codex".into());
        for (index, channel) in [&channel, &backup].into_iter().enumerate() {
            let mut provider = channel.to_codex_provider().unwrap();
            provider.sort_index = Some(index);
            db.save_shared_channel_children(
                channel,
                &[
                    ("codex".into(), provider.clone()),
                    ("claude".into(), channel.to_claude_provider().unwrap()),
                ],
                &[],
            )
            .unwrap();
            if failover {
                db.add_to_failover_queue("codex", &provider.id).unwrap();
            }
        }
        db.set_current_provider("codex", &channel.child_id("codex"))
            .unwrap();
        db.set_current_provider("claude", &channel.child_id("claude"))
            .unwrap();
        let mut config = db.get_proxy_config_for_app("codex").await.unwrap();
        config.auto_failover_enabled = failover;
        config.max_retries = 1;
        config.same_provider_retries = 0;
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
        let info = proxy.start().await.unwrap();
        Self {
            proxy,
            db,
            base: format!("http://127.0.0.1:{}", info.port),
            channel,
            backup,
            client: reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            upstream: task,
        }
    }

    fn post(&self, path: &str, model: &str, input: &str, stream: bool) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}{path}", self.base))
            .bearer_auth("fake-client-key")
            .json(&json!({"model": model, "input": input, "stream": stream, "store": false}))
    }

    fn evidence(&self, channel: &UniversalProvider) -> Option<ProxyCompletion> {
        self.evidence_for(channel, AppType::Codex)
    }

    fn evidence_for(&self, channel: &UniversalProvider, app: AppType) -> Option<ProxyCompletion> {
        let saved = self
            .db
            .get_provider_by_id(&channel.child_id(app.as_str()), app.as_str())
            .unwrap()?;
        let proof = proxy_evidence::current(
            &self.db,
            channel,
            &saved,
            &app,
            self.db.channel_config_revision(),
        )?;
        self.proxy.diagnostics().proxy_completion(&proof)
    }

    fn rotate(&mut self, key: &str) {
        self.channel.api_key = key.into();
        self.db
            .save_shared_channel_children(
                &self.channel,
                &[
                    ("codex".into(), self.channel.to_codex_provider().unwrap()),
                    ("claude".into(), self.channel.to_claude_provider().unwrap()),
                ],
                &[],
            )
            .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.upstream.abort();
    }
}

#[tokio::test]
async fn claude_proxy_evidence_requires_a_native_text_terminal_and_current_wire_settings() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let router = Router::new().fallback(
        |headers: http::HeaderMap, uri: http::Uri, Json(body): Json<Value>| async move {
            if uri.path() == "/primary/v1/responses" {
                return Json(completed()).into_response();
            }
            assert_eq!(uri.path(), "/primary/v1/messages");
            assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
            let mut events = vec![
                json!({"type":"message_start","message":{
                    "id":RESPONSE_ID,"type":"message","role":"assistant","model":CLAUDE_MODEL,
                    "content":[],"stop_reason":null
                }}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"synthetic private text"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
                json!({"type":"message_stop"}),
            ];
            match body["messages"][0]["content"].as_str().unwrap() {
                "private incomplete prompt" => {
                    events.pop();
                }
                "private contradictory prompt" => {
                    events[5]["delta"] = json!({"stop_reason":"max_tokens"});
                }
                "private mismatched block" => {
                    events[3]["index"] = json!(1);
                }
                _ => {}
            }
            let stream = events
                .iter()
                .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
                .collect::<String>();
            sse(stream)
        },
    );
    let mut fixture = Fixture::start(router, false).await;

    let claude_evidence =
        |fixture: &Fixture| fixture.evidence_for(&fixture.channel, AppType::Claude);
    for (path, model, input, alternative_auth) in [
        (
            "/v1/messages?beta=true",
            CLAUDE_MODEL,
            "private incomplete prompt",
            false,
        ),
        (
            "/v1/messages?beta=true",
            CLAUDE_MODEL,
            "private contradictory prompt",
            false,
        ),
        (
            "/v1/messages?beta=true",
            CLAUDE_MODEL,
            "private mismatched block",
            false,
        ),
        (
            "/v1/messages?beta=true&route=synthetic",
            CLAUDE_MODEL,
            "normal",
            false,
        ),
        ("/v1/messages?beta=true", CLAUDE_MODEL, "normal", true),
    ] {
        let mut request = fixture
            .client
            .post(format!("{}{path}", fixture.base))
            .header("x-api-key", "fake-client-key")
            .json(
                &json!({"model":model,"stream":true,"messages":[{"role":"user","content":input}]}),
            );
        if alternative_auth {
            request = request.header("api-key", "fake-alternative-key");
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert!(response
            .text()
            .await
            .unwrap()
            .contains("synthetic private text"));
        assert!(
            claude_evidence(&fixture).is_none(),
            "{path}, {input}, alternative auth {alternative_auth}"
        );
    }
    let post_messages = |fixture: &Fixture| {
        fixture
            .client
            .post(format!("{}/v1/messages?beta=true", fixture.base))
            .bearer_auth("fake-client-key")
            .json(&json!({"model":CLAUDE_MODEL,"stream":true,"messages":[{"role":"user","content":"normal"}]}))
    };
    let provider = fixture
        .db
        .get_provider_by_id(&fixture.channel.child_id("claude"), "claude")
        .unwrap()
        .unwrap();
    let mut overridden = provider.clone();
    overridden
        .meta
        .as_mut()
        .unwrap()
        .local_proxy_request_overrides = Some(LocalProxyRequestOverrides {
        body: Some(json!({"model":"unmatched-model"})),
        ..Default::default()
    });
    fixture.db.save_provider("claude", &overridden).unwrap();
    let response = post_messages(&fixture).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.text().await.unwrap().contains("message_stop"));
    assert!(
        claude_evidence(&fixture).is_none(),
        "final wire model differs"
    );
    fixture.db.save_provider("claude", &provider).unwrap();

    let after = chrono::Utc::now().timestamp_millis();
    let stream = post_messages(&fixture)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(stream.contains("message_stop"));
    let completed = claude_evidence(&fixture).unwrap();
    assert_eq!(completed.transport, CompletionTransport::MessagesSse);
    assert!(completed.completed_at >= after);
    assert!(fixture.evidence(&fixture.channel).is_none());
    fixture
        .post("/v1/responses", MODEL, "normal", false)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(
        fixture.evidence(&fixture.channel).unwrap().transport,
        CompletionTransport::Json
    );
    assert_eq!(claude_evidence(&fixture), Some(completed));
    let diagnostics = serde_json::to_string(&fixture.proxy.diagnostics().snapshot()).unwrap();
    for synthetic_private in [
        KEY,
        RESPONSE_ID,
        CLAUDE_MODEL,
        "private incomplete prompt",
        "synthetic private text",
    ] {
        assert!(!diagnostics.contains(synthetic_private));
    }
    fixture.rotate("fake-rotated-key");
    fixture.rotate(KEY);
    assert!(claude_evidence(&fixture).is_none());
    assert!(fixture.evidence(&fixture.channel).is_none());
    post_messages(&fixture)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert!(claude_evidence(&fixture).is_some());
    fixture.proxy.stop().await.unwrap();
    fixture.proxy.start().await.unwrap();
    assert!(claude_evidence(&fixture).is_none());
    fixture.proxy.stop().await.unwrap();
}

#[tokio::test]
async fn local_proxy_evidence_binds_final_fallback_and_survives_pointer_update() {
    let router = Router::new().fallback(|request: axum::extract::Request| async move {
        if request.uri().path().starts_with("/primary/") {
            assert_eq!(request.headers()["authorization"], format!("Bearer {KEY}"));
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "private synthetic upstream error",
            )
                .into_response();
        }
        assert_eq!(request.uri().path(), "/backup/v1/responses");
        assert_eq!(request.headers()["authorization"], "Bearer fake-backup-key");
        let body = request.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap()["model"],
            MODEL
        );
        Json(completed()).into_response()
    });
    let fixture = Fixture::start(router, true).await;
    let before = chrono::Utc::now().timestamp_millis();
    let response = fixture
        .post("/v1/responses", MODEL, "private synthetic input", false)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await.unwrap(), completed());
    assert!(fixture.evidence(&fixture.channel).is_none());
    let evidence = fixture.evidence(&fixture.backup).unwrap();
    assert_eq!(evidence.transport, CompletionTransport::Json);
    assert!(evidence.completed_at >= before);
    let previous_consent = fixture.db.verification_revision();
    fixture
        .db
        .set_current_provider("codex", &fixture.backup.child_id("codex"))
        .unwrap();
    assert!(fixture.db.verification_revision() > previous_consent);
    assert_eq!(fixture.evidence(&fixture.backup), Some(evidence));

    let diagnostics = serde_json::to_value(fixture.proxy.diagnostics().snapshot()).unwrap();
    assert_eq!(diagnostics["recent"][0]["attempts"], 2);
    let id = diagnostics["recent"][0]["id"].as_str().unwrap();
    let detail = serde_json::to_value(fixture.proxy.diagnostics().detail(id)).unwrap();
    let serialized = format!(
        "{diagnostics} {detail} {}",
        serde_json::to_value(evidence).unwrap()
    );
    for value in [
        KEY,
        "fake-backup-key",
        "fake-client-key",
        RESPONSE_ID,
        "private synthetic",
        MODEL,
        "configProof",
        "fingerprint",
    ] {
        assert!(!serialized.contains(value));
    }
    fixture.proxy.stop().await.unwrap();
    fixture.proxy.start().await.unwrap();
    assert!(fixture.evidence(&fixture.backup).is_none());
    fixture.proxy.stop().await.unwrap();
}

#[tokio::test]
async fn local_proxy_evidence_requires_a_matching_native_wire_request() {
    let router = Router::new().fallback(|| async { Json(completed()) });
    let fixture = Fixture::start(router, false).await;
    for (path, model, input, extra_auth) in [
        ("/v1/responses", "different-model", "wrong model", None),
        ("/v1/responses", MODEL, "ambiguous auth", Some("cookie")),
        ("/v1/responses", MODEL, "gateway API key", Some("api-key")),
        (
            "/v1/responses",
            MODEL,
            "project override",
            Some("openai-project"),
        ),
        ("/v1/responses?other=synthetic", MODEL, "wrong query", None),
        ("/v1/responses/compact", MODEL, "compact", None),
    ] {
        let mut request = fixture.post(path, model, input, false);
        if let Some(name) = extra_auth {
            request = request.header(name, "fake-additional-auth");
        }
        assert_eq!(
            request.send().await.unwrap().json::<Value>().await.unwrap(),
            completed(),
            "{input}"
        );
        assert!(fixture.evidence(&fixture.channel).is_none(), "{input}");
    }
    let response = fixture
        .proxy
        .build_router()
        .call(
            http::Request::post("/v1/responses")
                .header("x-forwarded-for", "127.0.0.1")
                .body(Body::from(
                    json!({"model": MODEL, "input": "unverified peer"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body().collect().await.unwrap();
    assert!(fixture.evidence(&fixture.channel).is_none());

    let mut replaced = fixture
        .db
        .get_provider_by_id(&fixture.channel.child_id("codex"), "codex")
        .unwrap()
        .unwrap();
    replaced.settings_config["auth"]["OPENAI_API_KEY"] = json!("fake-unmatched-key");
    fixture.db.save_provider("codex", &replaced).unwrap();
    fixture
        .post("/v1/responses", MODEL, "wrong saved key", false)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert!(fixture.evidence(&fixture.channel).is_none());
    fixture.proxy.stop().await.unwrap();
}

#[tokio::test]
async fn local_proxy_evidence_skips_compaction_trigger_and_records_continuation() {
    let checkpoint = json!({
        "type": "compaction",
        "encrypted_content": "synthetic-opaque-checkpoint",
    });
    let router = Router::new().fallback({
        let checkpoint = checkpoint.clone();
        move |request: axum::extract::Request| async move {
            assert_eq!(request.uri().path(), "/primary/v1/responses");
            let bytes = request.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            let item = &body["input"][0];
            let mut response = completed();
            if item["type"] == "compaction_trigger" {
                response["output"] = json!([checkpoint]);
            } else {
                assert_eq!(item, &checkpoint);
                response["output"] = json!([{
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": "Synthetic continuation"}],
                }]);
            }
            sse(frame("response.completed", response))
        }
    });
    let fixture = Fixture::start(router, false).await;
    let send = |item: Value| {
        fixture
            .post("/v1/responses", MODEL, "", true)
            .json(&json!({"model": MODEL, "input": [item], "stream": true, "store": false}))
            .send()
    };

    let trigger = json!({"type": "compaction_trigger"});
    let response = send(trigger.clone()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response
        .text()
        .await
        .unwrap()
        .contains("synthetic-opaque-checkpoint"));
    assert!(fixture.evidence(&fixture.channel).is_none());

    let provider = fixture
        .db
        .get_provider_by_id(&fixture.channel.child_id("codex"), "codex")
        .unwrap()
        .unwrap();
    let mut overridden = provider.clone();
    overridden
        .meta
        .get_or_insert_with(Default::default)
        .local_proxy_request_overrides = Some(LocalProxyRequestOverrides {
        body: Some(json!({"input": [trigger]})),
        ..Default::default()
    });
    fixture.db.save_provider("codex", &overridden).unwrap();
    let response = send(checkpoint.clone()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response
        .text()
        .await
        .unwrap()
        .contains("\"type\":\"compaction\""));
    assert!(fixture.evidence(&fixture.channel).is_none());
    fixture.db.save_provider("codex", &provider).unwrap();

    let response = send(checkpoint).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response
        .text()
        .await
        .unwrap()
        .contains("Synthetic continuation"));
    assert_eq!(
        fixture.evidence(&fixture.channel).unwrap().transport,
        CompletionTransport::Sse,
    );
    let diagnostics = serde_json::to_value(fixture.proxy.diagnostics().snapshot()).unwrap();
    assert_eq!(diagnostics["recent"].as_array().unwrap().len(), 3);
    for row in diagnostics["recent"].as_array().unwrap() {
        assert_eq!(row["attempts"], 1);
        assert_eq!(row["current"]["phase"], "succeeded");
    }
    assert!(!diagnostics
        .to_string()
        .contains("synthetic-opaque-checkpoint"));
    fixture.proxy.stop().await.unwrap();
}

#[tokio::test]
async fn local_proxy_evidence_requires_correlated_terminal_and_current_configuration() {
    let release = Arc::new(Notify::new());
    let router = Router::new().fallback({
        let release = release.clone();
        move |Json(request): Json<Value>| {
            let release = release.clone();
            async move {
                let terminal = frame("response.completed", completed());
                match request["input"].as_str().unwrap() {
                    "partial" => sse(PREFIX),
                    "failed" => sse(frame("response.failed", json!({"status":"failed"}))),
                    "wrong status" => sse(frame("response.completed", json!({"id": RESPONSE_ID, "object":"response", "status":"in_progress", "output": []}))),
                    "wrong identity" => sse(format!("{}{terminal}", frame("response.created", json!({"id":"other-private-id","status":"in_progress"})))),
                    "bad output" => sse(frame("response.completed", json!({"id": RESPONSE_ID, "object":"response", "status":"completed", "output": [{"status":"incomplete"}]}))),
                    "invalid json completion" => Json(json!({"status":"completed"})).into_response(),
                    "no content" => StatusCode::NO_CONTENT.into_response(),
                    "created terminal status" => sse(format!("{}{terminal}", frame("response.created", completed()))),
                    "unfinished item" => sse(format!("data: {{\"type\":\"response.output_item.done\",\"item\":{{\"status\":\"incomplete\"}}}}\n\n{terminal}")),
                    "incomplete progress" => sse(format!("{}{terminal}", frame("response.in_progress", json!({
                        "id": RESPONSE_ID, "object": "response", "status": "in_progress",
                        "incomplete_details": {"reason": "max_output_tokens"},
                    })))),
                    "conflicting terminal" => sse(format!("data: {}\n\n", json!({
                        "type": "response.completed", "status": "failed", "response": completed(),
                    }))),
                    "wait" => sse(Body::from_stream(async_stream::stream! {
                        yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(PREFIX.as_bytes()));
                        release.notified().await;
                        yield Ok(bytes::Bytes::from(terminal));
                    })),
                    "cancel" => sse(Body::from_stream(async_stream::stream! {
                        yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(PREFIX.as_bytes()));
                        std::future::pending::<()>().await;
                    })),
                    "success" => sse(terminal),
                    _ => unreachable!(),
                }
            }
        }
    });
    let mut fixture = Fixture::start(router, false).await;
    for input in [
        "partial",
        "failed",
        "wrong status",
        "wrong identity",
        "bad output",
        "created terminal status",
        "unfinished item",
        "incomplete progress",
        "conflicting terminal",
        "invalid json completion",
        "no content",
    ] {
        fixture
            .post("/v1/responses", MODEL, input, true)
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert!(fixture.evidence(&fixture.channel).is_none(), "{input}");
    }
    let mut cancelled = fixture
        .post("/v1/responses", MODEL, "cancel", true)
        .send()
        .await
        .unwrap();
    assert!(cancelled.chunk().await.unwrap().is_some());
    drop(cancelled);
    assert!(fixture.evidence(&fixture.channel).is_none());

    let mut in_flight = fixture
        .post("/v1/responses", MODEL, "wait", true)
        .send()
        .await
        .unwrap();
    assert!(in_flight.chunk().await.unwrap().is_some());
    assert!(fixture.evidence(&fixture.channel).is_none());
    fixture.rotate("fake-rotated-key");
    fixture.rotate(KEY);
    release.notify_one();
    assert!(in_flight
        .text()
        .await
        .unwrap()
        .contains("response.completed"));
    assert!(fixture.evidence(&fixture.channel).is_none());

    fixture
        .post("/v1/responses", MODEL, "success", true)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(
        fixture.evidence(&fixture.channel).unwrap().transport,
        CompletionTransport::Sse
    );
    fixture.rotate("fake-rotated-key");
    fixture.rotate(KEY);
    assert!(fixture.evidence(&fixture.channel).is_none());
    fixture.proxy.stop().await.unwrap();
}
