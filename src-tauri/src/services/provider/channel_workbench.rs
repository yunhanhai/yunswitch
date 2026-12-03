//! Channel editing reuses the existing master, child merge and projection.
//! Preview/status responses contain only explicitly selected, safe fields.
use super::shared_channel::{
    apps, child, codex_document, codex_provider_id, merge_child, validate,
};
use super::{
    channel_sync_undo, codex_proxy_evidence, live, AppType, ProviderService,
    SharedChannelSaveResult,
};
use crate::error::AppError;
use crate::provider::{Provider, UniversalProvider};
use crate::proxy::diagnostics::ProxyCompletion;
use crate::store::AppState;
use serde::Serialize;
use serde_json::{json, Value};

const TTL_MS: i64 = 5 * 60 * 1000;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelChangePreview {
    pub token: String,
    pub expires_at: i64,
    pub apps: Vec<ChannelAppPreview>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelAppPreview {
    app: String,
    action: &'static str,
    current: bool,
    before: Option<Value>,
    after: Option<Value>,
    credential_changed: bool,
    connection_changed: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelStatus {
    pub observed_at: i64,
    pub proxy_running: bool,
    pub apps: Vec<ChannelAppStatus>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelAppStatus {
    app: String,
    provider_id: String,
    saved: bool,
    current: bool,
    sync: &'static str,
    takeover: Option<bool>,
    evidence: ProxyEvidence,
    generation: super::VerificationEvidence,
    stream_generation: super::VerificationEvidence,
    #[serde(skip_serializing_if = "Option::is_none")]
    sync_undo: Option<channel_sync_undo::ChannelSyncUndoStatus>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
enum ProxyEvidence {
    Unknown,
    Completed(ProxyCompletion),
}

fn safe_error() -> AppError {
    AppError::Message("channel_workbench.preview_again".into())
}

pub(super) fn current_readonly(
    state: &AppState,
    app: &AppType,
) -> Result<Option<String>, AppError> {
    if let Some(local) = crate::settings::get_current_provider(app) {
        if state.db.get_provider_by_id(&local, app.as_str())?.is_some() {
            return Ok(Some(local));
        }
    }
    state.db.get_current_provider(app.as_str())
}

fn safe_url(value: &str) -> String {
    url::Url::parse(value)
        .map(|mut url| {
            if url.query().is_some() {
                url.set_query(Some("[REDACTED]"));
            }
            url.set_fragment(None);
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.to_string()
        })
        .unwrap_or_default()
}

// Never serialize arbitrary advanced settings, headers, notes or auth objects.
fn summary(app: &AppType, provider: &Provider) -> Result<Value, AppError> {
    if *app == AppType::Codex {
        let doc = codex_document(provider)?;
        let table = doc
            .get("model_providers")
            .and_then(|p| p.get(codex_provider_id(&doc)));
        Ok(json!({
            "baseUrl": safe_url(table.and_then(|p| p.get("base_url")).and_then(toml_edit::Item::as_str).unwrap_or_default()),
            "protocol": provider.meta.as_ref().and_then(|m| m.api_format.as_deref()).unwrap_or("openai_responses"),
            "model": doc.get("model").and_then(toml_edit::Item::as_str),
            "reasoningEffort": doc.get("model_reasoning_effort").and_then(toml_edit::Item::as_str)
        }))
    } else {
        let env = &provider.settings_config["env"];
        let mut fields = serde_json::Map::new();
        for key in [
            "ANTHROPIC_MODEL",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "GEMINI_MODEL",
        ] {
            if let Some(value) = env.get(key).and_then(Value::as_str) {
                fields.insert(key.into(), Value::String(value.into()));
            }
        }
        let url_key = if *app == AppType::Claude {
            "ANTHROPIC_BASE_URL"
        } else {
            "GOOGLE_GEMINI_BASE_URL"
        };
        Ok(
            json!({"baseUrl": safe_url(env[url_key].as_str().unwrap_or_default()),
            "protocol": provider.meta.as_ref().and_then(|m| m.api_format.as_deref()), "models": fields}),
        )
    }
}

fn credential(app: &AppType, provider: &Provider) -> Value {
    if *app == AppType::Codex {
        provider.settings_config["auth"]["OPENAI_API_KEY"].clone()
    } else {
        let env = &provider.settings_config["env"];
        json!([
            env.get("ANTHROPIC_AUTH_TOKEN"),
            env.get("ANTHROPIC_API_KEY"),
            env.get("GEMINI_API_KEY")
        ])
    }
}

fn proof(
    state: &AppState,
    draft: &UniversalProvider,
    expires: i64,
    snapshot: &Value,
) -> Result<String, AppError> {
    let mut sources = Vec::new();
    for app in apps() {
        sources.push(json!({
            "app": app.as_str(),
            "current": current_readonly(state, &app)?,
            "live": if current_readonly(state, &app)?.as_deref() == Some(&draft.child_id(app.as_str())) { Some(live::read_live_settings(app.clone()).ok()) } else { None },
        }));
    }
    super::linking::channel_snapshot_proof(
        json!({"purpose":"channel-change", "draft":draft, "snapshot":snapshot, "sources":sources, "expires":expires}),
    )
}

fn preview_locked(
    state: &AppState,
    mut draft: UniversalProvider,
) -> Result<ChannelChangePreview, AppError> {
    validate(&draft)?;
    ProviderService::hydrate_legacy_connections(&state.db, &mut draft)?;
    let snapshot = state.db.channel_edit_snapshot(&draft)?;
    let previous = ProviderService::get_universal(state, &draft.id)?;
    if previous
        .as_ref()
        .map(|p| &p.child_ids)
        .cloned()
        .unwrap_or_default()
        != draft.child_ids
    {
        return Err(safe_error());
    }
    let mut previews = Vec::new();
    for app in apps() {
        let old = state
            .db
            .get_provider_by_id(&draft.child_id(app.as_str()), app.as_str())?;
        let generated = child(&draft, &app);
        if generated.is_none() && previous.as_ref().and_then(|p| child(p, &app)).is_none() {
            continue;
        }
        let after = generated
            .map(|generated| {
                merge_child(
                    &app,
                    generated,
                    previous.as_ref().and_then(|p| child(p, &app)),
                    old.clone(),
                )
            })
            .transpose()?;
        if let Some(after) = &after {
            ProviderService::validate_provider_settings(&app, after)?;
        }
        previews.push(ChannelAppPreview {
            app: app.as_str().into(),
            action: if after.is_none() {
                if draft.has_adopted_child(app.as_str()) {
                    "unlink"
                } else {
                    "remove"
                }
            } else if old.is_none() {
                "create"
            } else {
                "update"
            },
            current: current_readonly(state, &app)?.as_deref()
                == Some(&draft.child_id(app.as_str())),
            before: old.as_ref().map(|p| summary(&app, p)).transpose()?,
            after: after
                .as_ref()
                .map(|p| {
                    let mut effective = p.clone();
                    effective.settings_config = live::build_effective_settings_for_channel(
                        &state.db,
                        &app,
                        p,
                        Some(&draft),
                    )?;
                    summary(&app, &effective)
                })
                .transpose()?,
            credential_changed: after.as_ref().is_some_and(|p| {
                old.as_ref()
                    .is_none_or(|old| credential(&app, old) != credential(&app, p))
            }),
            connection_changed: after.as_ref().is_some_and(|p| {
                old.as_ref()
                    .is_none_or(|old| !connection_matches(&app, p, &old.settings_config))
            }),
        });
    }
    let expires_at = chrono::Utc::now().timestamp_millis() + TTL_MS;
    if snapshot != state.db.channel_edit_snapshot(&draft)? {
        return Err(safe_error());
    }
    Ok(ChannelChangePreview {
        token: format!(
            "{expires_at}.{}",
            proof(state, &draft, expires_at, &snapshot)?
        ),
        expires_at,
        apps: previews,
    })
}

// Compare only channel-owned connection/model fields. Unknown extra fields are
// preserved by existing sync paths; this is not a whole-file equality claim.
fn connection_matches(app: &AppType, expected: &Provider, actual: &Value) -> bool {
    let mut actual_provider = expected.clone();
    actual_provider.settings_config = actual.clone();
    if *app == AppType::Codex {
        // Direct Codex writes preserve official auth.json and carry the API key
        // in the selected TOML table. Normalize only the in-memory comparison.
        if crate::codex_config::restore_codex_provider_token_for_backfill(
            &mut actual_provider.settings_config,
            &expected.settings_config,
        )
        .is_err()
        {
            return false;
        }
    }
    match (summary(app, expected), summary(app, &actual_provider)) {
        (Ok(a), Ok(b)) => {
            a == b && credential(app, expected) == credential(app, &actual_provider) && {
                if *app == AppType::Codex {
                    let connection = |p: &Provider| {
                        codex_document(p).ok().and_then(|d| {
                            d.get("model_providers")
                                .and_then(|ps| ps.get(codex_provider_id(&d)))
                                .map(|p| {
                                    [
                                        "base_url",
                                        "wire_api",
                                        "env_key",
                                        "auth",
                                        "aws",
                                        "http_headers",
                                        "env_http_headers",
                                    ]
                                    .map(|field| {
                                        p.get(field).map(|item| item.to_string().trim().to_string())
                                    })
                                })
                        })
                    };
                    connection(expected) == connection(&actual_provider)
                } else {
                    let field = if *app == AppType::Claude {
                        "ANTHROPIC_BASE_URL"
                    } else {
                        "GOOGLE_GEMINI_BASE_URL"
                    };
                    expected.settings_config["env"].get(field) == actual["env"].get(field)
                }
            }
        }
        _ => false,
    }
}

fn codex_live_has_scoped_credential(actual: &Value) -> bool {
    let Some(text) = actual.get("config").and_then(Value::as_str) else {
        return false;
    };
    let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
        return false;
    };
    let Some(id) = doc.get("model_provider").and_then(toml_edit::Item::as_str) else {
        return false;
    };
    if !crate::codex_config::is_custom_codex_model_provider_id(id) {
        return false;
    }
    doc.get("model_providers")
        .and_then(|providers| providers.get(id))
        .is_some_and(|table| {
            table
                .get("experimental_bearer_token")
                .and_then(toml_edit::Item::as_str)
                .is_some_and(|key| !key.trim().is_empty())
                && ["env_key", "auth", "aws"]
                    .iter()
                    .all(|key| table.get(key).is_none())
        })
}

impl ProviderService {
    pub fn preview_channel_change(
        state: &AppState,
        provider: UniversalProvider,
    ) -> Result<ChannelChangePreview, AppError> {
        let _claude =
            futures::executor::block_on(state.proxy_service.lock_switch_for_app("claude"));
        let _codex = futures::executor::block_on(state.proxy_service.lock_switch_for_app("codex"));
        let _gemini =
            futures::executor::block_on(state.proxy_service.lock_switch_for_app("gemini"));
        preview_locked(state, provider).map_err(|_| safe_error())
    }

    pub fn apply_channel_change(
        state: &AppState,
        mut provider: UniversalProvider,
        token: String,
    ) -> Result<SharedChannelSaveResult, AppError> {
        let _claude =
            futures::executor::block_on(state.proxy_service.lock_switch_for_app("claude"));
        let _codex = futures::executor::block_on(state.proxy_service.lock_switch_for_app("codex"));
        let _gemini =
            futures::executor::block_on(state.proxy_service.lock_switch_for_app("gemini"));
        validate(&provider).map_err(|_| safe_error())?;
        Self::hydrate_legacy_connections(&state.db, &mut provider).map_err(|_| safe_error())?;
        let (expiry, signature) = token
            .split_once('.')
            .filter(|_| token.len() <= 100)
            .ok_or_else(safe_error)?;
        let expires: i64 = expiry.parse().map_err(|_| safe_error())?;
        let now = chrono::Utc::now().timestamp_millis();
        let snapshot = state.db.channel_edit_snapshot(&provider)?;
        if expires < now
            || expires > now + TTL_MS
            || proof(state, &provider, expires, &snapshot).map_err(|_| safe_error())? != signature
        {
            return Err(safe_error());
        }
        Self::save_shared_channel_checked(state, provider, Some(&snapshot))
            .map_err(|_| safe_error())
    }

    /// Retry the latest stored child only, without reapplying any old draft or
    /// writing the other client's files, channel, models or routing preferences.
    pub fn retry_channel_client(
        state: &AppState,
        id: &str,
        app: &str,
    ) -> Result<SharedChannelSaveResult, AppError> {
        if !["claude", "codex", "gemini"].contains(&app) {
            return Err(safe_error());
        }
        let _lock = futures::executor::block_on(state.proxy_service.lock_switch_for_app(app));
        let channel = Self::get_universal(state, id)?.ok_or_else(safe_error)?;
        let app_type: AppType = app.parse()?;
        child(&channel, &app_type).ok_or_else(safe_error)?;
        let provider = state
            .db
            .get_provider_by_id(&channel.child_id(app), app)?
            .ok_or_else(safe_error)?;
        Self::project_shared_children(state, id, vec![(app.into(), provider)])
    }

    pub fn channel_status(state: &AppState, id: &str) -> Result<ChannelStatus, AppError> {
        let _claude =
            futures::executor::block_on(state.proxy_service.lock_switch_for_app("claude"));
        let _codex = futures::executor::block_on(state.proxy_service.lock_switch_for_app("codex"));
        let _gemini =
            futures::executor::block_on(state.proxy_service.lock_switch_for_app("gemini"));
        let revision = state.db.channel_config_revision();
        let client_revision = crate::proxy::http_client::configuration_revision();
        let channel = Self::get_universal(state, id)?.ok_or_else(safe_error)?;
        let mut statuses = Vec::new();
        let mut proof = None;
        for app in apps() {
            if child(&channel, &app).is_none() {
                continue;
            }
            let id = channel.child_id(app.as_str());
            let provider = state.db.get_provider_by_id(&id, app.as_str())?;
            let current = current_readonly(state, &app)?.as_deref() == Some(&id);
            let actual = live::read_live_settings(app.clone()).ok();
            let takeover = actual.as_ref().map(|_| {
                state
                    .proxy_service
                    .detect_takeover_in_live_config_for_app(&app)
            });
            let sync = if !current {
                "notCurrent"
            } else if let (Some(provider), Some(actual)) = (provider.as_ref(), actual.as_ref()) {
                let mut expected = provider.clone();
                expected.settings_config = live::build_effective_settings_for_channel(
                    &state.db,
                    &app,
                    provider,
                    Some(&channel),
                )?;
                if takeover == Some(true) {
                    let backup =
                        futures::executor::block_on(state.db.get_live_backup(app.as_str()))?;
                    if backup
                        .and_then(|b| serde_json::from_str::<Value>(&b.original_config).ok())
                        .is_some_and(|b| connection_matches(&app, &expected, &b))
                    {
                        "restoreReady"
                    } else {
                        "unknown"
                    }
                } else if (app != AppType::Codex || codex_live_has_scoped_credential(actual))
                    && connection_matches(&app, &expected, actual)
                {
                    "matched"
                } else {
                    "drifted"
                }
            } else {
                "unknown"
            };
            if app == AppType::Codex {
                proof = provider.as_ref().and_then(|provider| {
                    codex_proxy_evidence::current(&state.db, &channel, provider, revision)
                });
            }
            let sync_undo = (current && provider.is_some() && takeover == Some(false))
                .then(|| channel_sync_undo::status(state, &app, &channel.id, &id))
                .flatten();
            statuses.push(ChannelAppStatus {
                app: app.as_str().into(),
                provider_id: id,
                saved: provider.is_some(),
                current,
                sync,
                takeover,
                evidence: ProxyEvidence::Unknown,
                generation: super::channel_verification::evidence(state, &channel.id, app.as_str()),
                stream_generation: super::channel_verification::stream_evidence(
                    state,
                    &channel.id,
                    app.as_str(),
                ),
                sync_undo,
            });
        }
        let (proxy_running, completion) =
            futures::executor::block_on(state.proxy_service.channel_proxy_status(proof.as_ref()));
        if state.db.channel_config_revision() == revision
            && crate::proxy::http_client::configuration_revision() == client_revision
        {
            if let Some((completion, status)) =
                completion.zip(statuses.iter_mut().find(|status| status.app == "codex"))
            {
                status.evidence = ProxyEvidence::Completed(completion);
            }
        }
        Ok(ChannelStatus {
            observed_at: chrono::Utc::now().timestamp_millis(),
            proxy_running,
            apps: statuses,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    fn channel() -> UniversalProvider {
        let mut channel = UniversalProvider::new(
            "workbench-test".into(),
            "Synthetic channel".into(),
            "custom".into(),
            "http://127.0.0.1:18888?token=fake-query-secret".into(),
            "fake-channel-key".into(),
        );
        channel.apps.claude = true;
        channel.apps.codex = true;
        channel
    }
    fn isolated(test: impl FnOnce(&AppState)) {
        super::super::tests::with_test_home(|state, _| {
            crate::settings::reload_settings().unwrap();
            test(state);
        });
    }
    fn select(state: &AppState, channel: &UniversalProvider, app: &str) {
        state
            .db
            .set_current_provider(app, &channel.child_id(app))
            .unwrap();
    }

    #[test]
    #[serial]
    fn channel_workbench_preview_is_redacted_read_only_and_apply_preserves_selection() {
        isolated(|state| {
            let draft = channel();
            let preview = ProviderService::preview_channel_change(state, draft.clone()).unwrap();
            let text = serde_json::to_string(&preview).unwrap();
            assert!(!text.contains("fake-channel-key"));
            assert!(!text.contains("fake-query-secret"));
            assert!(state.db.get_all_universal_providers().unwrap().is_empty());
            assert!(!crate::config::get_claude_settings_path().exists());
            assert!(preview
                .apps
                .iter()
                .all(|p| p.action == "create" && !p.current));
            let result =
                ProviderService::apply_channel_change(state, draft.clone(), preview.token.clone())
                    .unwrap();
            assert!(result.failed_apps.is_empty());
            for app in ["claude", "codex"] {
                assert!(state.db.get_current_provider(app).unwrap().is_none());
            }
            assert!(!futures::executor::block_on(
                state.proxy_service.is_running()
            ));
            assert!(
                ProviderService::apply_channel_change(state, draft.clone(), preview.token).is_err()
            );
            let status = ProviderService::channel_status(state, &draft.id).unwrap();
            assert!(status.apps.iter().all(|app| app.saved
                && app.sync == "notCurrent"
                && app.evidence == ProxyEvidence::Unknown));
        });
    }

    #[test]
    #[serial]
    fn channel_workbench_preview_shows_merged_model_and_keeps_advanced_fields() {
        isolated(|state| {
            let mut draft = channel();
            ProviderService::save_shared_channel(state, draft.clone()).unwrap();
            let mut codex = state
                .db
                .get_provider_by_id(&draft.child_id("codex"), "codex")
                .unwrap()
                .unwrap();
            let mut doc = codex_document(&codex).unwrap();
            doc["model"] = toml_edit::value("independent-model");
            doc["sandbox_mode"] = toml_edit::value("workspace-write");
            doc["mcp_servers"]["synthetic"]["command"] =
                toml_edit::value("private-command-not-in-preview");
            codex.settings_config["config"] = Value::String(doc.to_string());
            codex.notes = Some("private-note-not-in-preview".into());
            state.db.save_provider("codex", &codex).unwrap();
            draft.api_key = "fake-rotated-key".into();
            let preview = ProviderService::preview_channel_change(state, draft.clone()).unwrap();
            let app = preview.apps.iter().find(|p| p.app == "codex").unwrap();
            assert_eq!(app.after.as_ref().unwrap()["model"], "independent-model");
            assert!(app.credential_changed);
            let text = serde_json::to_string(&preview).unwrap();
            assert!(!text.contains("private-"));
            ProviderService::apply_channel_change(state, draft.clone(), preview.token).unwrap();
            let saved = state
                .db
                .get_provider_by_id(&draft.child_id("codex"), "codex")
                .unwrap()
                .unwrap();
            assert_eq!(
                codex_document(&saved).unwrap()["sandbox_mode"].as_str(),
                Some("workspace-write")
            );
            assert_eq!(saved.notes, codex.notes);
        });
    }

    #[test]
    #[serial]
    fn channel_workbench_rejects_changed_draft_child_current_common_and_live() {
        isolated(|state| {
            let mut draft = channel();
            ProviderService::save_shared_channel(state, draft.clone()).unwrap();
            draft.api_key = "fake-new-key".into();
            let preview = ProviderService::preview_channel_change(state, draft.clone()).unwrap();
            let mut changed = draft.clone();
            changed.name = "changed after preview".into();
            assert!(
                ProviderService::apply_channel_change(state, changed, preview.token.clone())
                    .is_err()
            );
            select(state, &draft, "claude");
            assert!(
                ProviderService::apply_channel_change(state, draft.clone(), preview.token).is_err()
            );
            let preview = ProviderService::preview_channel_change(state, draft.clone()).unwrap();
            state
                .db
                .set_config_snippet("claude", Some("{\"env\":{\"CUSTOM\":\"changed\"}}".into()))
                .unwrap();
            assert!(
                ProviderService::apply_channel_change(state, draft.clone(), preview.token).is_err()
            );
            let preview = ProviderService::preview_channel_change(state, draft.clone()).unwrap();
            let mut codex = state
                .db
                .get_provider_by_id(&draft.child_id("codex"), "codex")
                .unwrap()
                .unwrap();
            codex.notes = Some("concurrent edit".into());
            state.db.save_provider("codex", &codex).unwrap();
            assert!(
                ProviderService::apply_channel_change(state, draft.clone(), preview.token).is_err()
            );
            let preview = ProviderService::preview_channel_change(state, draft.clone()).unwrap();
            crate::config::write_json_file(
                &crate::config::get_claude_settings_path(),
                &json!({"env":{"ANTHROPIC_MODEL":"external-edit"}}),
            )
            .unwrap();
            assert!(
                ProviderService::apply_channel_change(state, draft.clone(), preview.token).is_err()
            );
            assert_eq!(
                state
                    .db
                    .get_universal_provider(&draft.id)
                    .unwrap()
                    .unwrap()
                    .api_key,
                "fake-channel-key"
            );
        });
    }

    #[test]
    #[serial]
    fn channel_workbench_partial_failure_and_retry_touch_only_selected_client() {
        isolated(|state| {
            let mut draft = channel();
            ProviderService::save_shared_channel(state, draft.clone()).unwrap();
            for app in ["claude", "codex"] {
                select(state, &draft, app);
            }
            std::fs::create_dir_all(crate::config::get_claude_settings_path()).unwrap();
            draft.api_key = "fake-rotated-key".into();
            let preview = ProviderService::preview_channel_change(state, draft.clone()).unwrap();
            let result =
                ProviderService::apply_channel_change(state, draft.clone(), preview.token).unwrap();
            assert_eq!(result.failed_apps, ["claude"]);
            assert_eq!(result.synced_apps, ["codex"]);
            let status = ProviderService::channel_status(state, &draft.id).unwrap();
            assert_eq!(
                status.apps.iter().find(|a| a.app == "claude").unwrap().sync,
                "unknown"
            );
            assert_eq!(
                status.apps.iter().find(|a| a.app == "codex").unwrap().sync,
                "matched"
            );
            let config_path = crate::codex_config::get_codex_config_path();
            let changed =
                std::fs::read_to_string(&config_path).unwrap() + "\n# synthetic external change\n";
            std::fs::write(&config_path, &changed).unwrap();
            std::fs::remove_dir(crate::config::get_claude_settings_path()).unwrap();
            let retried =
                ProviderService::retry_channel_client(state, &draft.id, "claude").unwrap();
            assert!(retried.failed_apps.is_empty());
            assert_eq!(std::fs::read_to_string(config_path).unwrap(), changed);
            let status = ProviderService::channel_status(state, &draft.id).unwrap();
            assert_eq!(
                status.apps.iter().find(|a| a.app == "claude").unwrap().sync,
                "matched"
            );
        });
    }

    #[test]
    #[serial]
    fn channel_workbench_tracks_drift_and_takeover_restore_without_success_claims() {
        isolated(|state| {
            let draft = channel();
            ProviderService::save_shared_channel(state, draft.clone()).unwrap();
            select(state, &draft, "claude");
            ProviderService::retry_channel_client(state, &draft.id, "claude").unwrap();
            let path = crate::config::get_claude_settings_path();
            let mut actual: Value = crate::config::read_json_file(&path).unwrap();
            actual["env"]["ANTHROPIC_BASE_URL"] =
                "http://127.0.0.1:18888?token=different-secret".into();
            crate::config::write_json_file(&path, &actual).unwrap();
            let status = ProviderService::channel_status(state, &draft.id).unwrap();
            assert_eq!(status.apps[0].sync, "drifted");
            assert_eq!(status.apps[0].evidence, ProxyEvidence::Unknown);
            let child = state
                .db
                .get_provider_by_id(&draft.child_id("claude"), "claude")
                .unwrap()
                .unwrap();
            futures::executor::block_on(
                state
                    .db
                    .save_live_backup("claude", &child.settings_config.to_string()),
            )
            .unwrap();
            crate::config::write_json_file(&path, &json!({"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:15731", "ANTHROPIC_AUTH_TOKEN":"PROXY_MANAGED"}})).unwrap();
            let status = ProviderService::channel_status(state, &draft.id).unwrap();
            assert!(!status.proxy_running);
            assert_eq!(status.apps[0].takeover, Some(true));
            assert_eq!(status.apps[0].sync, "restoreReady");
            assert_eq!(status.apps[0].evidence, ProxyEvidence::Unknown);
            assert!(!serde_json::to_string(&status).unwrap().contains("fake-"));
        });
    }

    #[test]
    #[serial]
    fn channel_workbench_expired_proof_and_transaction_failure_leave_data_unchanged() {
        isolated(|state| {
            let mut draft = channel();
            let preview = ProviderService::preview_channel_change(state, draft.clone()).unwrap();
            assert!(ProviderService::apply_channel_change(
                state,
                draft.clone(),
                format!("0.{}", preview.token.split_once('.').unwrap().1)
            )
            .is_err());
            assert!(state.db.get_all_universal_providers().unwrap().is_empty());
            ProviderService::save_shared_channel(state, draft.clone()).unwrap();
            draft.api_key = "fake-new-key".into();
            let preview = ProviderService::preview_channel_change(state, draft.clone()).unwrap();
            state.db.conn.lock().unwrap().execute_batch("CREATE TRIGGER fail_workbench BEFORE UPDATE ON providers WHEN NEW.app_type = 'codex' BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END;").unwrap();
            assert!(
                ProviderService::apply_channel_change(state, draft.clone(), preview.token).is_err()
            );
            assert_eq!(
                state
                    .db
                    .get_universal_provider(&draft.id)
                    .unwrap()
                    .unwrap()
                    .api_key,
                "fake-channel-key"
            );
        });
    }

    #[test]
    #[serial]
    fn channel_workbench_preview_does_not_repair_stale_selection_or_missing_proxy_rows() {
        isolated(|state| {
            let draft = channel();
            crate::settings::set_current_provider(&AppType::Claude, Some("missing-local-provider"))
                .unwrap();
            state
                .db
                .conn
                .lock()
                .unwrap()
                .execute("DELETE FROM proxy_config WHERE app_type = 'claude'", [])
                .unwrap();
            let before = state.db.channel_edit_snapshot(&draft).unwrap();
            ProviderService::preview_channel_change(state, draft.clone()).unwrap();
            assert_eq!(state.db.channel_edit_snapshot(&draft).unwrap(), before);
            assert_eq!(
                crate::settings::get_current_provider(&AppType::Claude).as_deref(),
                Some("missing-local-provider")
            );
        });
    }

    #[test]
    #[serial]
    fn channel_workbench_preview_uses_effective_common_model_without_reverting_new_channel_key() {
        isolated(|state| {
            let mut draft = channel();
            ProviderService::save_shared_channel(state, draft.clone()).unwrap();
            let mut provider = state
                .db
                .get_provider_by_id(&draft.child_id("claude"), "claude")
                .unwrap()
                .unwrap();
            provider
                .meta
                .get_or_insert_with(Default::default)
                .common_config_enabled = Some(true);
            provider.settings_config["env"]["ANTHROPIC_MODEL"] = "stored-model".into();
            state.db.save_provider("claude", &provider).unwrap();
            state.db.set_config_snippet("claude", Some(json!({"env":{"ANTHROPIC_MODEL":"common-model", "ANTHROPIC_AUTH_TOKEN":"fake-common-override"}}).to_string())).unwrap();
            select(state, &draft, "claude");
            draft.api_key = "fake-new-key".into();
            let preview = ProviderService::preview_channel_change(state, draft.clone()).unwrap();
            let planned_model =
                preview.apps[0].after.as_ref().unwrap()["models"]["ANTHROPIC_MODEL"].clone();
            ProviderService::apply_channel_change(state, draft, preview.token).unwrap();
            let actual: Value =
                crate::config::read_json_file(&crate::config::get_claude_settings_path()).unwrap();
            assert_eq!(actual["env"]["ANTHROPIC_MODEL"], planned_model);
            assert_eq!(actual["env"]["ANTHROPIC_AUTH_TOKEN"], "fake-new-key");
        });
    }

    #[test]
    #[serial]
    fn channel_workbench_transaction_rejects_auxiliary_write_after_snapshot_check() {
        isolated(|state| {
            let draft = channel();
            ProviderService::save_shared_channel(state, draft.clone()).unwrap();
            let snapshot = state.db.channel_edit_snapshot(&draft).unwrap();
            let mut child = state
                .db
                .get_provider_by_id(&draft.child_id("codex"), "codex")
                .unwrap()
                .unwrap();
            let old = child.clone();
            child.sort_index = Some(42);
            state.db.save_provider("codex", &child).unwrap();
            assert!(state
                .db
                .save_shared_channel_children_checked(
                    &draft,
                    &[("codex".into(), old)],
                    &[],
                    Some((&draft, &snapshot))
                )
                .is_err());
            assert_eq!(
                state
                    .db
                    .get_provider_by_id(&draft.child_id("codex"), "codex")
                    .unwrap()
                    .unwrap()
                    .sort_index,
                Some(42)
            );
        });
    }

    #[test]
    fn channel_workbench_codex_live_rejects_ineffective_top_level_or_auth_json_key() {
        let provider = channel().to_codex_provider().unwrap();
        let mut actual = provider.settings_config.clone();
        assert!(!codex_live_has_scoped_credential(&actual));
        let original = actual["config"].as_str().unwrap().to_string();
        actual["config"] = Value::String(format!(
            "experimental_bearer_token = 'fake-channel-key'\n{original}"
        ));
        assert!(!codex_live_has_scoped_credential(&actual));
        actual["config"] =
            crate::codex_config::prepare_codex_provider_live_config(&actual["auth"], &original)
                .unwrap()
                .into();
        assert!(codex_live_has_scoped_credential(&actual));
    }
}
