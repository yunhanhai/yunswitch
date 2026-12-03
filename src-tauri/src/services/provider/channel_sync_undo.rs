//! A session-local restore point for model-only writes to one direct client.
use super::channel_workbench::current_readonly;
use super::shared_channel::child;
use super::{AppType, ProviderService};
use crate::config::{atomic_write_guarded, atomic_write_private, get_app_config_dir};
use crate::error::AppError;
use crate::provider::Provider;
use crate::services::ProxyService;
use crate::store::AppState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::Read;
use std::path::PathBuf;
use std::sync::Mutex;
use toml_edit::DocumentMut;
use uuid::Uuid;

const PREVIEW_TTL_MS: i64 = 5 * 60 * 1000;
const MAX_CONFIG_BYTES: u64 = 2 * 1024 * 1024;
const CLAUDE_FIELDS: &[&str] = &[
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
];
const CODEX_FIELDS: &[&str] = &["model", "model_reasoning_effort"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ChannelSyncUndoError {
    Unavailable,
    Conflict,
    Expired,
    WriteFailed,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct ModelChange {
    field: &'static str,
    current: Option<String>,
    restore: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelSyncUndoPreview {
    token: String,
    expires_at: i64,
    synced_at: i64,
    changes: Vec<ModelChange>,
}

#[derive(Serialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(super) enum ChannelSyncUndoStatus {
    Available { synced_at: i64 },
    Conflict,
    Restored { restored_at: i64 },
}

#[derive(Clone, PartialEq, Eq)]
struct FileVersion {
    path: PathBuf,
    digest: [u8; 32],
}

#[derive(Clone)]
struct RestoreTarget {
    channel_id: String,
    provider_id: String,
    saved_proof: String,
    file: FileVersion,
}

#[derive(Clone)]
struct RestorePoint {
    target: RestoreTarget,
    nonce: Uuid,
    synced_at: i64,
    changes: Vec<ModelChange>,
}

enum LatestSync {
    Available(RestorePoint),
    Restored {
        target: RestoreTarget,
        restored_at: i64,
    },
}

#[derive(Default)]
pub struct ChannelSyncUndoStore(Mutex<HashMap<AppType, LatestSync>>);

// Keep only the restored model fingerprints on disk. Normal switch backfill
// can then preserve the saved models after a restart while keeping external
// changes to other fields. The restore point itself is never persisted.
#[derive(Serialize, Deserialize)]
struct BackfillGuard {
    channel_id: String,
    provider_id: String,
    file: PathBuf,
    fields: BTreeMap<String, [u8; 32]>,
}

// Full file contents are transient. The store retains a digest and the model
// fields only. In particular, it never snapshots Codex auth.json.
struct ModelFile {
    version: FileVersion,
    contents: Vec<u8>,
}

fn backfill_guard_path(app: &AppType) -> PathBuf {
    get_app_config_dir().join(format!("channel-model-undo-{}.json", app.as_str()))
}

fn model_fingerprint(value: Option<&str>) -> [u8; 32] {
    let mut hash = Sha256::new();
    if let Some(value) = value {
        hash.update([1]);
        hash.update(value.as_bytes());
    }
    hash.finalize().into()
}

fn selected_file(app: &AppType) -> Option<PathBuf> {
    match app {
        AppType::Claude => Some(crate::config::get_claude_settings_path()),
        AppType::Codex => Some(crate::codex_config::get_codex_config_path()),
        _ => None,
    }
}

fn model_fields(app: &AppType) -> &'static [&'static str] {
    match app {
        AppType::Claude => CLAUDE_FIELDS,
        AppType::Codex => CODEX_FIELDS,
        _ => &[],
    }
}

impl ModelFile {
    fn read(app: &AppType) -> Option<Self> {
        let selected = selected_file(app)?;
        if !fs::symlink_metadata(&selected).ok()?.is_file() {
            return None;
        }
        let path = fs::canonicalize(selected).ok()?;
        let file = File::open(&path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut contents = Vec::new();
        file.take(MAX_CONFIG_BYTES + 1)
            .read_to_end(&mut contents)
            .ok()?;
        if contents.len() as u64 > MAX_CONFIG_BYTES {
            return None;
        }
        Some(Self {
            version: FileVersion {
                path,
                digest: Sha256::digest(&contents).into(),
            },
            contents,
        })
    }

    fn split_models(self, app: &AppType) -> Option<ModelSnapshot> {
        let text = std::str::from_utf8(&self.contents).ok()?;
        let live = match app {
            AppType::Claude => serde_json::from_str(text).ok()?,
            AppType::Codex => json!({ "config": text }),
            _ => return None,
        };
        if ProxyService::live_has_proxy_placeholder_for_app(app, &live) {
            return None;
        }
        let credentials = match app {
            AppType::Claude => ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]
                .into_iter()
                .filter_map(|key| live["env"][key].as_str().map(str::to_owned))
                .collect::<Vec<_>>(),
            AppType::Codex => crate::codex_config::extract_codex_experimental_bearer_token(text)
                .into_iter()
                .collect(),
            _ => return None,
        };
        let (models, non_model) = split_models(app, live)?;
        if models
            .iter()
            .filter_map(|(_, value)| value.as_deref())
            .any(|value| {
                credentials
                    .iter()
                    .any(|key| !key.is_empty() && value.trim() == key.trim())
            })
        {
            return None;
        }
        Some(ModelSnapshot {
            version: self.version,
            models,
            other_digest: super::linking::channel_snapshot_proof(non_model).ok()?,
            codex_auth_present: *app == AppType::Codex && codex_auth_exists()?,
        })
    }
}

type ModelValues = Vec<(&'static str, Option<String>)>;

fn split_models(app: &AppType, mut settings: Value) -> Option<(ModelValues, Value)> {
    if *app == AppType::Codex {
        let (models, table) = take_codex_models(settings["config"].as_str()?)?;
        // Catalogs can resolve or restrict the model independently.
        if table.contains_key("model_catalog_json") {
            return None;
        }
        return Some((models, Value::String(toml::to_string(&table).ok()?)));
    }
    let models = take_claude_models(&mut settings)?;
    Some((models, settings))
}

fn take_codex_models(text: &str) -> Option<(ModelValues, toml::Table)> {
    let mut table = text.parse::<toml::Table>().ok()?;
    let models = CODEX_FIELDS
        .iter()
        .map(|&field| {
            let value = table.remove(field);
            model_value(value.as_ref().map(toml::Value::as_str)).map(|value| (field, value))
        })
        .collect::<Option<_>>()?;
    Some((models, table))
}

fn model_value(value: Option<Option<&str>>) -> Option<Option<String>> {
    match value {
        None => Some(None),
        Some(Some(value)) if value.len() <= 256 && !value.chars().any(char::is_control) => {
            Some(Some(value.to_owned()))
        }
        _ => None,
    }
}

fn take_claude_models(document: &mut Value) -> Option<ModelValues> {
    let fields = document.get_mut("env")?.as_object_mut()?;
    CLAUDE_FIELDS
        .iter()
        .map(|&field| {
            let value = fields.remove(field);
            model_value(value.as_ref().map(Value::as_str)).map(|value| (field, value))
        })
        .collect()
}

fn codex_auth_exists() -> Option<bool> {
    match fs::symlink_metadata(crate::codex_config::get_codex_auth_path()) {
        Ok(_) => Some(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

pub(super) struct ModelSnapshot {
    version: FileVersion,
    models: ModelValues,
    other_digest: String,
    codex_auth_present: bool,
}

fn direct_backup_absent(state: &AppState, app: &AppType) -> bool {
    matches!(state.db.has_live_backup_for_app(app.as_str()), Ok(false))
}

/// Called under the same client lock as shared projection, before any live write.
pub(super) fn begin_projection(
    state: &AppState,
    app: &AppType,
    provider: &Provider,
) -> Option<ModelSnapshot> {
    if !model_fields(app).is_empty()
        && direct_backup_absent(state, app)
        && provider.category.as_deref() != Some("official")
        && !provider.uses_managed_account_auth()
    {
        return ModelFile::read(app)?.split_models(app);
    }
    None
}

pub(super) fn finish_projection(
    state: &AppState,
    app: &AppType,
    channel_id: &str,
    provider: &Provider,
    before: ModelSnapshot,
) {
    let Some(after) = ModelFile::read(app).and_then(|file| file.split_models(app)) else {
        return;
    };
    if before.version.path != after.version.path
        || before.other_digest != after.other_digest
        || before.codex_auth_present != after.codex_auth_present
    {
        return;
    }
    let Some((saved_proof, expected_models)) = saved_models(state, app, provider) else {
        return;
    };
    if expected_models != after.models {
        return;
    }
    let changes: Vec<_> = before
        .models
        .into_iter()
        .zip(after.models)
        .filter(|((_, previous), (_, current))| previous != current)
        .map(|((field, restore), (_, current))| ModelChange {
            field,
            current,
            restore,
        })
        .collect();
    if changes.is_empty() {
        return;
    }
    if let Ok(mut records) = state.channel_sync_undo.0.lock() {
        records.insert(
            app.clone(),
            LatestSync::Available(RestorePoint {
                target: RestoreTarget {
                    channel_id: channel_id.into(),
                    provider_id: provider.id.clone(),
                    saved_proof,
                    file: after.version,
                },
                nonce: Uuid::new_v4(),
                synced_at: chrono::Utc::now().timestamp_millis(),
                changes,
            }),
        );
    }
}

fn saved_models(
    state: &AppState,
    app: &AppType,
    provider: &Provider,
) -> Option<(String, ModelValues)> {
    let settings =
        super::live::build_effective_settings_with_common_config(&state.db, app, provider).ok()?;
    let proof = super::linking::channel_snapshot_proof(json!({
        "settings": &settings,
        "protocol": provider.meta.as_ref().and_then(|meta| meta.api_format.as_deref()),
        "preserveOfficialAuth": *app == AppType::Codex
            && crate::settings::preserve_codex_official_auth_on_switch(),
    }))
    .ok()?;
    let (models, _) = split_models(app, settings)?;
    Some((proof, models))
}

fn saved_matches(state: &AppState, app: &AppType, target: &RestoreTarget) -> bool {
    state
        .db
        .get_provider_by_id(&target.provider_id, app.as_str())
        .ok()
        .flatten()
        .filter(|provider| provider_belongs_to_channel(app, provider, &target.channel_id))
        .and_then(|provider| saved_models(state, app, &provider))
        .is_some_and(|(proof, _)| proof == target.saved_proof)
}

fn provider_belongs_to_channel(app: &AppType, provider: &Provider, channel_id: &str) -> bool {
    match provider
        .meta
        .as_ref()
        .and_then(|meta| meta.shared_channel_id.as_deref())
    {
        Some(owner) => owner == channel_id,
        None => provider.id == format!("universal-{}-{channel_id}", app.as_str()),
    }
}

pub(super) fn status(
    state: &AppState,
    app: &AppType,
    channel_id: &str,
    provider_id: &str,
) -> Option<ChannelSyncUndoStatus> {
    let records = state.channel_sync_undo.0.lock().ok()?;
    let (target, matched_status) = match records.get(app)? {
        LatestSync::Available(point) => (
            &point.target,
            ChannelSyncUndoStatus::Available {
                synced_at: point.synced_at,
            },
        ),
        LatestSync::Restored {
            target,
            restored_at,
        } => (
            target,
            ChannelSyncUndoStatus::Restored {
                restored_at: *restored_at,
            },
        ),
    };
    if target.channel_id != channel_id || target.provider_id != provider_id {
        return None;
    }
    if !direct_backup_absent(state, app)
        || !saved_matches(state, app, target)
        || ModelFile::read(app).is_none_or(|file| file.version != target.file)
    {
        return matches!(matched_status, ChannelSyncUndoStatus::Available { .. })
            .then_some(ChannelSyncUndoStatus::Conflict);
    }
    Some(matched_status)
}

fn target_app(app: &str) -> Result<AppType, ChannelSyncUndoError> {
    match app {
        "claude" => Ok(AppType::Claude),
        "codex" => Ok(AppType::Codex),
        _ => Err(ChannelSyncUndoError::Unavailable),
    }
}

fn available_point(
    state: &AppState,
    app: &AppType,
    channel_id: &str,
) -> Result<RestorePoint, ChannelSyncUndoError> {
    let records = state
        .channel_sync_undo
        .0
        .lock()
        .map_err(|_| ChannelSyncUndoError::Unavailable)?;
    match records.get(app) {
        Some(LatestSync::Available(point)) if point.target.channel_id == channel_id => {
            Ok(point.clone())
        }
        _ => Err(ChannelSyncUndoError::Unavailable),
    }
}

fn checked_file(
    state: &AppState,
    app: &AppType,
    target: &RestoreTarget,
) -> Result<ModelFile, ChannelSyncUndoError> {
    let conflict = ChannelSyncUndoError::Conflict;
    let channel = state
        .db
        .get_universal_provider(&target.channel_id)
        .map_err(|_| conflict)?
        .ok_or(conflict)?;
    if child(&channel, app).is_none_or(|provider| provider.id != target.provider_id)
        || current_readonly(state, app)
            .map_err(|_| conflict)?
            .as_deref()
            != Some(&target.provider_id)
        || !direct_backup_absent(state, app)
        || !saved_matches(state, app, target)
    {
        return Err(conflict);
    }
    let file = ModelFile::read(app).ok_or(conflict)?;
    if file.version != target.file {
        return Err(conflict);
    }
    Ok(file)
}

/// Keep still-restored fields out of ordinary backfill. A later external edit
/// to a different field, including another model, follows the normal path.
pub(super) fn live_settings_for_backfill(
    state: &AppState,
    app: &AppType,
    provider: &Provider,
    live: Value,
) -> Value {
    guarded_backfill(state, app, provider, &live).unwrap_or(live)
}

fn guarded_backfill(
    state: &AppState,
    app: &AppType,
    provider: &Provider,
    live: &Value,
) -> Option<Value> {
    let guard = read_backfill_guard(app)?;
    if guard.provider_id != provider.id
        || !provider_belongs_to_channel(app, provider, &guard.channel_id)
        || state
            .db
            .get_universal_provider(&guard.channel_id)
            .ok()
            .flatten()
            .and_then(|channel| child(&channel, app))
            .is_none_or(|child| child.id != provider.id)
        || fs::canonicalize(selected_file(app)?).ok()? != guard.file
    {
        return None;
    }
    let mut adjusted = live.clone();
    let mut effective =
        super::live::build_effective_settings_with_common_config(&state.db, app, provider).ok()?;
    let (observed, saved) = if *app == AppType::Claude {
        (
            take_claude_models(&mut live.clone())?,
            take_claude_models(&mut effective)?,
        )
    } else {
        (
            take_codex_models(live["config"].as_str()?)?.0,
            take_codex_models(effective["config"].as_str()?)?.0,
        )
    };
    let changes: Vec<_> = observed
        .into_iter()
        .zip(saved)
        .filter(|((field, current), (_, saved))| {
            current != saved
                && guard.fields.get(*field) == Some(&model_fingerprint(current.as_deref()))
        })
        .map(|((field, current), (_, restore))| ModelChange {
            field,
            current,
            restore,
        })
        .collect();
    if changes.is_empty() {
        return None;
    }
    if *app == AppType::Claude {
        patch_json_models(&mut adjusted, &changes)?;
    } else {
        let contents = live["config"].as_str()?;
        adjusted["config"] = Value::String(patch_toml_models(contents, &changes)?);
    }
    Some(adjusted)
}

fn read_backfill_guard(app: &AppType) -> Option<BackfillGuard> {
    selected_file(app)?;
    let file = File::open(backfill_guard_path(app)).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    serde_json::from_reader(file.take(16 * 1024)).ok()
}

pub(super) fn clear_after_live_write(state: &AppState, app: &AppType) {
    if model_fields(app).is_empty() {
        return;
    }
    if let Ok(mut records) = state.channel_sync_undo.0.lock() {
        records.remove(app);
    }
    let _ = fs::remove_file(backfill_guard_path(app));
}

pub(super) fn discard_binding(state: &AppState, app: &AppType, channel_id: &str) {
    if model_fields(app).is_empty() {
        return;
    }
    if let Ok(mut records) = state.channel_sync_undo.0.lock() {
        let record = records.get(app);
        let owns_record = match record {
            Some(LatestSync::Available(point)) => point.target.channel_id == channel_id,
            Some(LatestSync::Restored { target, .. }) => target.channel_id == channel_id,
            None => false,
        };
        if owns_record {
            records.remove(app);
        }
    }
    if read_backfill_guard(app).is_some_and(|guard| guard.channel_id == channel_id) {
        let _ = fs::remove_file(backfill_guard_path(app));
    }
}

fn preview_proof(
    point: &RestorePoint,
    app: &AppType,
    expires_at: i64,
) -> Result<String, ChannelSyncUndoError> {
    super::linking::channel_snapshot_proof(json!({
        "purpose": "channel-model-sync-undo",
        "point": point.nonce.to_string(),
        "app": app.as_str(),
        "expires": expires_at,
    }))
    .map_err(|_| ChannelSyncUndoError::Unavailable)
}

fn patch_json_models(config: &mut Value, changes: &[ModelChange]) -> Option<()> {
    let fields = config.get_mut("env")?.as_object_mut()?;
    for change in changes {
        if let Some(value) = &change.restore {
            fields.insert(change.field.into(), Value::String(value.clone()));
        } else {
            fields.remove(change.field);
        }
    }
    Some(())
}

fn patch_toml_models(config: &str, changes: &[ModelChange]) -> Option<String> {
    let mut config: DocumentMut = config.parse().ok()?;
    for change in changes {
        if let Some(value) = &change.restore {
            // Editing the existing value in place also keeps its comments.
            let mut replacement = toml_edit::Value::from(value.clone());
            if let Some(field) = config.get(change.field).and_then(toml_edit::Item::as_value) {
                *replacement.decor_mut() = field.decor().clone();
            }
            config[change.field] = toml_edit::Item::Value(replacement);
        } else {
            config.remove(change.field);
        }
    }
    Some(config.to_string())
}

fn restore_models(app: &AppType, contents: &[u8], changes: &[ModelChange]) -> Option<Vec<u8>> {
    if *app == AppType::Claude {
        let mut config = serde_json::from_slice(contents).ok()?;
        patch_json_models(&mut config, changes)?;
        serde_json::to_vec_pretty(&config).ok()
    } else {
        Some(patch_toml_models(std::str::from_utf8(contents).ok()?, changes)?.into_bytes())
    }
}

fn guard_bytes(point: &RestorePoint) -> Result<Vec<u8>, ChannelSyncUndoError> {
    serde_json::to_vec(&BackfillGuard {
        channel_id: point.target.channel_id.clone(),
        provider_id: point.target.provider_id.clone(),
        file: point.target.file.path.clone(),
        fields: point
            .changes
            .iter()
            .map(|change| {
                (
                    change.field.into(),
                    model_fingerprint(change.restore.as_deref()),
                )
            })
            .collect(),
    })
    .map_err(|_| ChannelSyncUndoError::WriteFailed)
}

impl ProviderService {
    pub fn preview_channel_sync_undo(
        state: &AppState,
        channel_id: &str,
        app: &str,
    ) -> Result<ChannelSyncUndoPreview, ChannelSyncUndoError> {
        let app = target_app(app)?;
        let _lock =
            futures::executor::block_on(state.proxy_service.lock_switch_for_app(app.as_str()));
        let point = available_point(state, &app, channel_id)?;
        checked_file(state, &app, &point.target)?;
        let expires_at = chrono::Utc::now().timestamp_millis() + PREVIEW_TTL_MS;
        Ok(ChannelSyncUndoPreview {
            token: format!("{expires_at}.{}", preview_proof(&point, &app, expires_at)?),
            expires_at,
            synced_at: point.synced_at,
            changes: point.changes,
        })
    }

    pub fn undo_channel_sync(
        state: &AppState,
        channel_id: &str,
        app: &str,
        token: &str,
    ) -> Result<(), ChannelSyncUndoError> {
        let app = target_app(app)?;
        let _lock =
            futures::executor::block_on(state.proxy_service.lock_switch_for_app(app.as_str()));
        let point = available_point(state, &app, channel_id)?;
        let (expiry, proof) = token
            .split_once('.')
            .filter(|_| token.len() <= 100)
            .ok_or(ChannelSyncUndoError::Expired)?;
        let expires_at: i64 = expiry.parse().map_err(|_| ChannelSyncUndoError::Expired)?;
        let now = chrono::Utc::now().timestamp_millis();
        if expires_at <= now
            || expires_at > now + PREVIEW_TTL_MS
            || proof != preview_proof(&point, &app, expires_at)?
        {
            return Err(ChannelSyncUndoError::Expired);
        }
        let file = checked_file(state, &app, &point.target)?;
        let output = restore_models(&app, &file.contents, &point.changes)
            .ok_or(ChannelSyncUndoError::Conflict)?;
        let marker = backfill_guard_path(&app);
        // Stage this before the live write so a process exit immediately after
        // replacement cannot turn a live-only restore into a saved edit.
        atomic_write_private(&marker, &guard_bytes(&point)?)
            .map_err(|_| ChannelSyncUndoError::WriteFailed)?;
        let result = atomic_write_guarded(&point.target.file.path, &output, || {
            checked_file(state, &app, &point.target)
                .map(|_| ())
                .map_err(|_| AppError::Conflict("client file changed".into()))
        });
        if let Err(error) = result {
            let _ = fs::remove_file(&marker);
            return Err(match error {
                AppError::Conflict(_) => ChannelSyncUndoError::Conflict,
                _ => ChannelSyncUndoError::WriteFailed,
            });
        }
        let mut restored = point.target;
        restored.file.digest = Sha256::digest(&output).into();
        if let Ok(mut records) = state.channel_sync_undo.0.lock() {
            records.insert(
                app,
                LatestSync::Restored {
                    target: restored,
                    restored_at: chrono::Utc::now().timestamp_millis(),
                },
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::linking::{LinkKeySource, SharedChannelLinkRequest};
    use super::*;
    use crate::provider::{ClaudeModelConfig, CodexModelConfig, UniversalProvider};
    use serial_test::serial;

    fn isolated(test: impl FnOnce(&AppState, UniversalProvider)) {
        super::super::tests::with_test_home(|state, _| {
            crate::settings::reload_settings().unwrap();
            let mut channel = UniversalProvider::new(
                "undo-channel".into(),
                "Synthetic channel".into(),
                "custom".into(),
                "http://127.0.0.1:18888".into(),
                "fake-channel-secret".into(),
            );
            channel.apps.claude = true;
            channel.apps.codex = true;
            ProviderService::save_shared_channel(state, channel.clone()).unwrap();
            for app in [AppType::Claude, AppType::Codex] {
                ProviderService::switch(state, app.clone(), &channel.child_id(app.as_str()))
                    .unwrap();
            }
            test(state, channel);
        });
    }

    fn model_change(mut channel: UniversalProvider) -> UniversalProvider {
        channel.models.claude = Some(ClaudeModelConfig {
            model: Some("synthetic-claude-next".into()),
            ..Default::default()
        });
        channel.models.codex = Some(CodexModelConfig {
            model: Some("synthetic-codex-next".into()),
            reasoning_effort: Some("low".into()),
        });
        channel
    }

    fn apply(state: &AppState, updated: UniversalProvider) {
        let review = ProviderService::preview_channel_change(state, updated.clone()).unwrap();
        let result = ProviderService::apply_channel_change(state, updated, review.token).unwrap();
        assert!(result.failed_apps.is_empty());
    }

    fn undo_status(state: &AppState, channel: &UniversalProvider, app: &str) -> Value {
        let value =
            serde_json::to_value(ProviderService::channel_status(state, &channel.id).unwrap())
                .unwrap();
        value["apps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["app"] == app)
            .unwrap()
            .clone()
    }

    #[test]
    #[serial]
    fn undo_previews_models_and_restores_only_the_confirmed_client() {
        isolated(|state, channel| {
            let before_claude = ModelFile::read(&AppType::Claude).unwrap().contents;
            let before_codex = ModelFile::read(&AppType::Codex).unwrap().contents;
            apply(state, model_change(channel.clone()));
            let claude = ModelFile::read(&AppType::Claude).unwrap().contents;
            let codex = ModelFile::read(&AppType::Codex).unwrap().contents;
            let claude_review =
                ProviderService::preview_channel_sync_undo(state, &channel.id, "claude").unwrap();
            let codex_review =
                ProviderService::preview_channel_sync_undo(state, &channel.id, "codex").unwrap();
            assert_ne!(claude_review.token, codex_review.token);
            assert!(claude_review.changes.iter().any(|change| {
                change.field == "ANTHROPIC_MODEL"
                    && change.current.as_deref() == Some("synthetic-claude-next")
            }));
            assert!(codex_review.changes.iter().any(|change| {
                change.field == "model_reasoning_effort"
                    && change.current.as_deref() == Some("low")
                    && change.restore.as_deref() == Some("high")
            }));
            for preview in [&claude_review, &codex_review] {
                let text = serde_json::to_string(preview).unwrap();
                assert!(!text.contains("fake-channel-secret"));
                assert!(!text.contains("127.0.0.1"));
            }
            // Closing preview is read-only. A token cannot target the other client.
            assert!(!backfill_guard_path(&AppType::Claude).exists());
            assert_eq!(
                ProviderService::undo_channel_sync(
                    state,
                    &channel.id,
                    "codex",
                    &claude_review.token
                ),
                Err(ChannelSyncUndoError::Expired)
            );
            assert_eq!(ModelFile::read(&AppType::Claude).unwrap().contents, claude);
            assert_eq!(ModelFile::read(&AppType::Codex).unwrap().contents, codex);

            ProviderService::undo_channel_sync(state, &channel.id, "claude", &claude_review.token)
                .unwrap();
            let status = undo_status(state, &channel, "claude");
            assert_eq!(status["syncUndo"]["state"], "restored");
            assert_eq!(status["sync"], "drifted");
            assert_eq!(status["evidence"]["state"], "unknown");
            assert_eq!(
                ModelFile::read(&AppType::Claude).unwrap().contents,
                before_claude
            );
            assert_eq!(ModelFile::read(&AppType::Codex).unwrap().contents, codex);
            assert_eq!(
                undo_status(state, &channel, "codex")["syncUndo"]["state"],
                "available"
            );
            assert_eq!(
                ProviderService::undo_channel_sync(
                    state,
                    &channel.id,
                    "claude",
                    &claude_review.token
                ),
                Err(ChannelSyncUndoError::Unavailable)
            );

            // The Codex restore neither reads nor rewrites an unrelated auth file.
            let auth_path = crate::codex_config::get_codex_auth_path();
            fs::write(&auth_path, br#"{"sentinel":"fake-auth-kept"}"#).unwrap();
            ProviderService::undo_channel_sync(state, &channel.id, "codex", &codex_review.token)
                .unwrap();
            assert_eq!(
                ModelFile::read(&AppType::Codex).unwrap().contents,
                before_codex
            );
            assert_eq!(
                fs::read(auth_path).unwrap(),
                br#"{"sentinel":"fake-auth-kept"}"#
            );
            let saved = state
                .db
                .get_universal_provider(&channel.id)
                .unwrap()
                .unwrap();
            assert_eq!(
                saved.models.codex.unwrap().model.as_deref(),
                Some("synthetic-codex-next")
            );
        });
    }

    #[test]
    #[serial]
    fn undo_rejects_expired_file_and_saved_configuration_conflicts() {
        isolated(|state, channel| {
            apply(state, model_change(channel.clone()));
            let preview =
                ProviderService::preview_channel_sync_undo(state, &channel.id, "codex").unwrap();
            let point = available_point(state, &AppType::Codex, &channel.id).unwrap();
            let old = chrono::Utc::now().timestamp_millis() - 1;
            let expired = format!(
                "{old}.{}",
                preview_proof(&point, &AppType::Codex, old).unwrap()
            );
            assert_eq!(
                ProviderService::undo_channel_sync(state, &channel.id, "codex", &expired),
                Err(ChannelSyncUndoError::Expired)
            );
            let file = selected_file(&AppType::Codex).unwrap();
            let mut external = fs::read(&file).unwrap();
            external.extend_from_slice(b"\n# edit after preview\n");
            fs::write(&file, &external).unwrap();
            assert_eq!(
                ProviderService::undo_channel_sync(state, &channel.id, "codex", &preview.token),
                Err(ChannelSyncUndoError::Conflict)
            );
            assert_eq!(fs::read(file).unwrap(), external);
            assert_eq!(
                undo_status(state, &channel, "codex")["syncUndo"]["state"],
                "conflict"
            );
            assert!(!backfill_guard_path(&AppType::Codex).exists());

            let preview =
                ProviderService::preview_channel_sync_undo(state, &channel.id, "claude").unwrap();
            let mut stored = state
                .db
                .get_universal_provider(&channel.id)
                .unwrap()
                .unwrap();
            stored.base_url = "http://127.0.0.1:18889".into();
            state.db.save_universal_provider(&stored).unwrap();
            assert_eq!(
                ProviderService::undo_channel_sync(state, &channel.id, "claude", &preview.token),
                Err(ChannelSyncUndoError::Conflict)
            );
        });
    }

    #[test]
    #[serial]
    fn a_failed_resync_keeps_the_previous_available_point_if_the_file_matches_again() {
        isolated(|state, channel| {
            apply(state, model_change(channel.clone()));
            let preview =
                ProviderService::preview_channel_sync_undo(state, &channel.id, "claude").unwrap();
            let file = selected_file(&AppType::Claude).unwrap();
            let backup = file.with_file_name("synthetic-backup.json");
            fs::rename(&file, &backup).unwrap();
            fs::create_dir(&file).unwrap();
            let resync =
                ProviderService::retry_channel_client(state, &channel.id, "claude").unwrap();
            assert_eq!(resync.failed_apps, ["claude"]);
            fs::remove_dir(&file).unwrap();
            fs::rename(&backup, &file).unwrap();
            assert_eq!(
                undo_status(state, &channel, "claude")["syncUndo"]["state"],
                "available"
            );
            ProviderService::undo_channel_sync(state, &channel.id, "claude", &preview.token)
                .unwrap();
        });
    }

    #[test]
    #[serial]
    fn restart_and_switch_preserve_saved_models_and_unrelated_live_edits() {
        isolated(|state, channel| {
            apply(state, model_change(channel.clone()));
            let preview =
                ProviderService::preview_channel_sync_undo(state, &channel.id, "codex").unwrap();
            ProviderService::undo_channel_sync(state, &channel.id, "codex", &preview.token)
                .unwrap();
            let marker = backfill_guard_path(&AppType::Codex);
            let contents = fs::read_to_string(&marker).unwrap();
            assert!(!contents.contains("fake-channel-secret"));
            assert!(!contents.contains("gpt-4o"));
            let fresh_state = AppState::new(state.db.clone());
            assert!(
                ProviderService::preview_channel_sync_undo(&fresh_state, &channel.id, "codex")
                    .is_err()
            );

            let path = selected_file(&AppType::Codex).unwrap();
            let mut document: DocumentMut = fs::read_to_string(&path).unwrap().parse().unwrap();
            document["approval_policy"] = toml_edit::value("never");
            document["model_reasoning_effort"] = toml_edit::value("medium");
            fs::write(&path, document.to_string()).unwrap();
            let mut other = channel.to_codex_provider().unwrap();
            other.id = "unlinked-provider".into();
            other.meta.as_mut().unwrap().shared_channel_id = None;
            fresh_state.db.save_provider("codex", &other).unwrap();
            ProviderService::switch(&fresh_state, AppType::Codex, &other.id).unwrap();
            let child_id = channel.child_id("codex");
            let stored = fresh_state
                .db
                .get_provider_by_id(&child_id, "codex")
                .unwrap()
                .unwrap();
            let config = super::super::shared_channel::codex_document(&stored).unwrap();
            assert_eq!(config["model"].as_str(), Some("synthetic-codex-next"));
            assert_eq!(config["model_reasoning_effort"].as_str(), Some("medium"));
            assert_eq!(config["approval_policy"].as_str(), Some("never"));
            assert!(!marker.exists());
            ProviderService::switch(&fresh_state, AppType::Codex, &child_id).unwrap();
            let live = fs::read_to_string(&path).unwrap();
            assert!(live.contains("synthetic-codex-next"));
        });
    }

    #[test]
    #[serial]
    fn deleting_an_adopted_channel_returns_backfill_to_the_independent_provider() {
        isolated(|state, channel| {
            let mut claude = channel.to_claude_provider().unwrap();
            let mut codex = channel.to_codex_provider().unwrap();
            for (app, provider) in [("claude", &mut claude), ("codex", &mut codex)] {
                provider.id = format!("independent-{app}");
                provider.meta.as_mut().unwrap().shared_channel_id = None;
                state.db.save_provider(app, provider).unwrap();
            }
            ProviderService::switch(state, AppType::Codex, &codex.id).unwrap();
            let request = SharedChannelLinkRequest {
                channel_id: "adopted".into(),
                name: "Adopted synthetic channel".into(),
                claude_provider_id: claude.id,
                codex_provider_id: codex.id.clone(),
                key_source: LinkKeySource::Codex,
            };
            let preview =
                ProviderService::preview_shared_channel_link(state, request.clone()).unwrap();
            ProviderService::link_existing_shared_channel(state, request, preview.token).unwrap();
            let adopted = ProviderService::get_universal(state, "adopted")
                .unwrap()
                .unwrap();
            apply(state, model_change(adopted.clone()));
            let preview =
                ProviderService::preview_channel_sync_undo(state, &adopted.id, "codex").unwrap();
            ProviderService::undo_channel_sync(state, &adopted.id, "codex", &preview.token)
                .unwrap();
            assert!(backfill_guard_path(&AppType::Codex).exists());
            assert!(ProviderService::delete_universal(state, &adopted.id).unwrap());
            assert!(!backfill_guard_path(&AppType::Codex).exists());
            ProviderService::switch(state, AppType::Codex, &channel.child_id("codex")).unwrap();
            let independent = state
                .db
                .get_provider_by_id(&codex.id, "codex")
                .unwrap()
                .unwrap();
            let config = super::super::shared_channel::codex_document(&independent).unwrap();
            assert_eq!(config["model"].as_str(), Some("gpt-4o"));
        });
    }

    #[test]
    #[serial]
    fn credential_change_and_takeover_do_not_create_restore_points() {
        isolated(|state, channel| {
            let mut update = model_change(channel.clone());
            update.api_key = "fake-rotated-channel-secret".into();
            apply(state, update.clone());
            for app in ["claude", "codex"] {
                assert!(undo_status(state, &channel, app)["syncUndo"].is_null());
            }
            futures::executor::block_on(
                state.db.save_live_backup(
                    "claude",
                    &update
                        .to_claude_provider()
                        .unwrap()
                        .settings_config
                        .to_string(),
                ),
            )
            .unwrap();
            let path = selected_file(&AppType::Claude).unwrap();
            crate::config::write_json_file(&path, &json!({
                "env": { "ANTHROPIC_BASE_URL": "http://127.0.0.1:15731", "ANTHROPIC_AUTH_TOKEN": "PROXY_MANAGED" }
            })).unwrap();
            update.models.claude.as_mut().unwrap().model = Some("other-claude".into());
            apply(state, update);
            assert!(undo_status(state, &channel, "claude")["syncUndo"].is_null());
        });
    }
}
