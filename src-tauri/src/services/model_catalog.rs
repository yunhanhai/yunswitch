//! 动态模型目录服务（对标 Magpie 的 Real model lists + models.dev）
//!
//! 职责：
//! - 厂商 `GET /v1/models` 拉取（走 `services::model_fetch` 的 URL 候选与 header 策略）
//! - `models.dev` 兜底补充（复用 `services::model_pricing` 的同步状态与本地缓存）
//! - 统一缓存：应用配置目录下的 `model-catalog.json`（TTL 6h）
//! - 合并策略：厂商列表为准，`models.dev` 补充缺失项；去重与排序由本模块负责
//! - 后台刷新：过期后下一次读取触发后台任务，失败不阻塞调用方
//!
//! 设计约束：
//! - 复用 `model_pricing` 的本地数据
//! - 缓存命中走内存 + 文件，避免每次打开 Provider 详情都打网络
//! - 过期目录先返回，并在后台单飞刷新；失败保留可用目录并退避

use crate::config::{atomic_write, get_app_config_dir};
use crate::error::AppError;
use crate::services::model_fetch::{model_api_key_header, FetchedModel};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

const MODEL_CATALOG_FILE_NAME: &str = "model-catalog.json";
const MODEL_CATALOG_TTL_SECS: u64 = 6 * 60 * 60; // 6 小时
const MODEL_CATALOG_VERSION: u32 = 2;
const MODEL_CATALOG_RETRY_SECS: u64 = 60;
const MODEL_CATALOG_RETENTION_SECS: u64 = 30 * 24 * 60 * 60;
const MODEL_CATALOG_MAX_SNAPSHOTS: usize = 256;

fn is_false(value: &bool) -> bool {
    !value
}

static MODEL_CATALOG: LazyLock<Mutex<CatalogState>> =
    LazyLock::new(|| Mutex::new(CatalogState::default()));

/// 动态模型目录项（统一视图）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CatalogModel {
    pub id: String,
    pub display_name: String,
    pub source: CatalogSource,
    pub owned_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum CatalogSource {
    Vendor,
    ModelsDev,
    Both,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalogSnapshot {
    pub version: u32,
    pub fetched_at_secs: u64,
    pub provider_key: String,
    pub models: Vec<CatalogModel>,
    pub vendor_error: Option<String>,
    #[serde(default)]
    pub last_attempt_at_secs: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub refreshing: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelCatalogFile {
    version: u32,
    snapshots: HashMap<String, ModelCatalogSnapshot>,
}

impl Default for ModelCatalogFile {
    fn default() -> Self {
        Self {
            version: MODEL_CATALOG_VERSION,
            snapshots: HashMap::new(),
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

fn is_expired(snapshot: &ModelCatalogSnapshot, now: u64) -> bool {
    snapshot.vendor_error.is_some()
        || now.saturating_sub(snapshot.fetched_at_secs) >= MODEL_CATALOG_TTL_SECS
}

fn cache_is_in_retry_backoff(snapshot: &ModelCatalogSnapshot, now: u64) -> bool {
    let attempted_recently = snapshot.last_attempt_at_secs > 0
        && now.saturating_sub(snapshot.last_attempt_at_secs) < MODEL_CATALOG_RETRY_SECS;
    attempted_recently
        && (snapshot.vendor_error.is_some()
            || snapshot.last_attempt_at_secs > snapshot.fetched_at_secs)
}

pub(crate) fn provider_key(params: &FetchCatalogParams) -> String {
    // Cache identity follows the complete model-list request, but persistent
    // cache files contain only a digest. Never persist URLs, API keys, custom
    // header values, or endpoint query strings as a cache key.
    let headers = params.request_headers.as_ref();
    let api_key = if params.api_key.is_empty() {
        None
    } else {
        Some(Sha256::digest(params.api_key.as_bytes()).to_vec())
    };
    let api_format = params.api_format.as_deref();
    let normalized_format = api_format.map(|value| value.trim().to_ascii_lowercase());
    let identity = serde_json::to_vec(&(
        params.base_url.trim().trim_end_matches('/'),
        params.is_full_url,
        params.models_url_override.as_deref().map(str::trim),
        normalized_format.as_deref(),
        api_key,
        params.custom_user_agent.as_deref().map(str::trim),
        headers,
    ))
    .expect("model catalog cache identity is serializable");
    let mut digest = Sha256::new();
    if !params.api_key.is_empty()
        && model_api_key_header(normalized_format.as_deref()) != reqwest::header::AUTHORIZATION
    {
        // The old key combined exact and normalized-only protocol names that
        // send different auth headers. Rebuild only those ambiguous entries.
        digest.update(b"model-catalog-api-key-header\0");
        digest.update(model_api_key_header(api_format).as_str());
        digest.update([0]);
    }
    digest.update(identity);
    format!("v{MODEL_CATALOG_VERSION}-{:x}", digest.finalize())
}

fn prune_snapshots(snapshots: &mut HashMap<String, ModelCatalogSnapshot>, now: u64) {
    snapshots.retain(|_, snapshot| {
        now.saturating_sub(snapshot.last_attempt_at_secs.max(snapshot.fetched_at_secs))
            < MODEL_CATALOG_RETENTION_SECS
    });
    if snapshots.len() > MODEL_CATALOG_MAX_SNAPSHOTS {
        let mut oldest: Vec<_> = snapshots
            .iter()
            .map(|(key, snapshot)| {
                (
                    key.clone(),
                    snapshot.last_attempt_at_secs.max(snapshot.fetched_at_secs),
                )
            })
            .collect();
        oldest.sort_unstable_by(|(left_key, left_time), (right_key, right_time)| {
            left_time
                .cmp(right_time)
                .then_with(|| left_key.cmp(right_key))
        });
        for (key, _) in oldest
            .into_iter()
            .take(snapshots.len().saturating_sub(MODEL_CATALOG_MAX_SNAPSHOTS))
        {
            snapshots.remove(&key);
        }
    }
}

/// 合并厂商列表与 `models.dev` 补充列表。
///
/// - 厂商列表为准：同 `id` 的模型优先标记为 `Both`（两端都有）
/// - `models.dev` 仅补充厂商未覆盖的项
pub fn merge_catalog_models(
    vendor: Vec<FetchedModel>,
    models_dev: Vec<CatalogModel>,
) -> Vec<CatalogModel> {
    let mut by_id: BTreeMap<String, CatalogModel> = BTreeMap::new();

    for model in models_dev {
        by_id.insert(
            model.id.clone(),
            CatalogModel {
                source: CatalogSource::ModelsDev,
                ..model
            },
        );
    }

    for fetched in vendor {
        let entry = by_id
            .entry(fetched.id.clone())
            .or_insert_with(|| CatalogModel {
                id: fetched.id.clone(),
                display_name: fetched.id.clone(),
                source: CatalogSource::Vendor,
                owned_by: fetched.owned_by.clone(),
            });
        // 厂商覆盖：来源升级为 Both，owned_by 以厂商为准
        entry.source = match entry.source {
            CatalogSource::ModelsDev => CatalogSource::Both,
            _ => CatalogSource::Vendor,
        };
        if fetched.owned_by.is_some() {
            entry.owned_by = fetched.owned_by;
        }
        if entry.display_name.is_empty() {
            entry.display_name = entry.id.clone();
        }
    }

    let mut models: Vec<CatalogModel> = by_id.into_values().collect();
    // 已按 BTreeMap 排序，无需二次排序
    let _ = &mut models;
    models
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CatalogFileStamp {
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(windows)]
    identity: (u64, [u8; 16]),
    #[cfg(windows)]
    changed: i64,
}

impl CatalogFileStamp {
    fn read(file: &File) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        let meta = file.metadata().ok()?;
        Some(Self {
            size: meta.len(),
            modified: meta.modified().ok()?,
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino()),
            #[cfg(unix)]
            changed: (meta.ctime(), meta.ctime_nsec()),
            #[cfg(windows)]
            identity: crate::config::windows_file_identity(file)?,
            #[cfg(windows)]
            changed: windows_change_time(file)?,
        })
    }
}

#[cfg(windows)]
fn windows_change_time(file: &File) -> Option<i64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO,
    };

    let mut info = FILE_BASIC_INFO::default();
    // SAFETY: the file handle and the writable buffer stay live for this call.
    let succeeded = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            std::ptr::addr_of_mut!(info).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    } != 0;
    (succeeded && info.ChangeTime != 0).then_some(info.ChangeTime)
}

#[derive(Default)]
struct CatalogFileCache {
    path: PathBuf,
    stamp: Option<CatalogFileStamp>,
    file: ModelCatalogFile,
}

impl CatalogFileCache {
    fn load(&mut self, path: &Path) -> Result<(), AppError> {
        let mut disk = match File::open(path) {
            Ok(disk) => disk,
            Err(error) => {
                *self = Self::default();
                return if error.kind() == ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(AppError::io(path, error))
                };
            }
        };
        let stamp = CatalogFileStamp::read(&disk);
        if self.path == path && stamp.is_some() && self.stamp == stamp {
            return Ok(());
        }

        *self = Self::default();
        let mut content = String::new();
        disk.read_to_string(&mut content)
            .map_err(|error| AppError::io(path, error))?;
        let file: ModelCatalogFile =
            serde_json::from_str(&content).map_err(|error| AppError::json(path, error))?;
        if file.version > MODEL_CATALOG_VERSION {
            return Err(AppError::Config(format!(
                "model-catalog.json version {} is newer than supported version {}",
                file.version, MODEL_CATALOG_VERSION
            )));
        }
        if file.version < MODEL_CATALOG_VERSION {
            // Version 1 used raw endpoints and omitted the auth identity.
            drop(disk);
            return self.save(path);
        }

        self.file = file;
        if self
            .file
            .snapshots
            .values()
            .any(|snapshot| snapshot.refreshing)
        {
            for snapshot in self.file.snapshots.values_mut() {
                snapshot.refreshing = false;
            }
            drop(disk);
            return self.save(path);
        }

        self.path = path.to_owned();
        // Unavailable metadata and concurrent writes both require another read.
        self.stamp = stamp.filter(|stamp| CatalogFileStamp::read(&disk).as_ref() == Some(stamp));
        Ok(())
    }

    fn save(&mut self, path: &Path) -> Result<(), AppError> {
        // The next read obtains contents and metadata from the same handle.
        // That also covers a failed write or a replacement by another process.
        self.stamp = None;
        let mut data = serde_json::to_vec_pretty(&self.file)
            .map_err(|error| AppError::Config(format!("序列化模型目录缓存失败: {error}")))?;
        data.push(b'\n');
        atomic_write(path, &data)
    }

    fn store(&mut self, path: &Path, mut snapshot: ModelCatalogSnapshot) -> Result<(), AppError> {
        snapshot.refreshing = false;
        self.file
            .snapshots
            .insert(snapshot.provider_key.clone(), snapshot);
        prune_snapshots(&mut self.file.snapshots, now_secs());
        self.save(path)
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CatalogTarget {
    path: PathBuf,
    key: String,
}

impl CatalogTarget {
    fn current(key: String) -> Self {
        Self {
            path: get_app_config_dir().join(MODEL_CATALOG_FILE_NAME),
            key,
        }
    }
}

#[derive(Default)]
struct CatalogState {
    disk: CatalogFileCache,
    refreshes: HashMap<CatalogTarget, watch::Receiver<bool>>,
}

enum CatalogRequest {
    Ready(ModelCatalogSnapshot),
    Refresh {
        lease: RefreshLease,
        background: Option<ModelCatalogSnapshot>,
    },
    Wait(watch::Receiver<bool>),
}

impl CatalogState {
    fn read(&mut self, target: &CatalogTarget) -> Result<Option<ModelCatalogSnapshot>, AppError> {
        self.disk.load(&target.path)?;
        Ok(self.disk.file.snapshots.get(&target.key).cloned())
    }

    fn status(&mut self, target: &CatalogTarget) -> Result<Option<ModelCatalogSnapshot>, AppError> {
        Ok(self.read(target)?.map(|mut snapshot| {
            snapshot.refreshing = self.refreshes.contains_key(target);
            note_interrupted_refresh(&mut snapshot);
            snapshot
        }))
    }

    fn request(
        &mut self,
        target: &CatalogTarget,
        force_refresh: bool,
        now: u64,
    ) -> Result<CatalogRequest, AppError> {
        // Look up the snapshot and reserve the refresh under the same lock.
        // A request cannot start from a snapshot another caller just replaced.
        self.disk.load(&target.path)?;
        let cached = self
            .disk
            .file
            .snapshots
            .get(&target.key)
            .filter(|_| !force_refresh)
            .cloned();
        if let Some(pending) = self.refreshes.get(target) {
            if let Some(mut snapshot) = cached {
                snapshot.refreshing = true;
                return Ok(CatalogRequest::Ready(snapshot));
            }
            return Ok(CatalogRequest::Wait(pending.clone()));
        }

        let mut background = None;
        if let Some(mut snapshot) = cached {
            if !is_expired(&snapshot, now) {
                return Ok(CatalogRequest::Ready(snapshot));
            }
            if cache_is_in_retry_backoff(&snapshot, now) {
                note_interrupted_refresh(&mut snapshot);
                return Ok(CatalogRequest::Ready(snapshot));
            }
            snapshot.last_attempt_at_secs = now;
            // Record the attempt before starting background work so the
            // backoff also applies if the process exits during that work.
            if self.disk.store(&target.path, snapshot.clone()).is_err() {
                log::debug!("Could not record model catalog refresh start");
                snapshot.vendor_error = Some("Could not update model catalog cache".into());
                return Ok(CatalogRequest::Ready(snapshot));
            }
            snapshot.refreshing = true;
            background = Some(snapshot);
        }

        let (completion, pending) = watch::channel(false);
        self.refreshes.insert(target.clone(), pending);
        Ok(CatalogRequest::Refresh {
            lease: RefreshLease {
                target: target.clone(),
                completion,
            },
            background,
        })
    }
}

fn catalog_state() -> Result<MutexGuard<'static, CatalogState>, AppError> {
    MODEL_CATALOG
        .lock()
        .map_err(|error| AppError::Config(format!("模型目录文件锁失败: {error}")))
}

struct RefreshLease {
    target: CatalogTarget,
    completion: watch::Sender<bool>,
}

impl RefreshLease {
    fn save_result(
        self,
        models_dev: Vec<CatalogModel>,
        vendor_result: Result<Vec<FetchedModel>, String>,
    ) -> Result<ModelCatalogSnapshot, AppError> {
        let mut state = catalog_state()?;
        state.disk.load(&self.target.path)?;
        let stale = state
            .disk
            .file
            .snapshots
            .get(&self.target.key)
            .filter(|_| vendor_result.is_err())
            .cloned();
        let snapshot = build_snapshot(
            &self.target.key,
            now_secs(),
            models_dev,
            vendor_result,
            stale,
        );
        state.disk.store(&self.target.path, snapshot.clone())?;
        self.completion.send_replace(true);
        Ok(snapshot)
    }
}

impl Drop for RefreshLease {
    fn drop(&mut self) {
        if let Ok(mut state) = catalog_state() {
            state.refreshes.remove(&self.target);
        }
        // Dropping the sender wakes waiters when a refresh exits without saving.
    }
}

fn note_interrupted_refresh(snapshot: &mut ModelCatalogSnapshot) {
    if !snapshot.refreshing
        && snapshot.vendor_error.is_none()
        && snapshot.last_attempt_at_secs > snapshot.fetched_at_secs
    {
        snapshot.vendor_error = Some("The previous model catalog refresh did not complete".into());
    }
}

/// 从本地定价/models.dev 配置中提取兜底模型列表。
///
/// 当前 `model_pricing` 表的 `model_id` 即为兜底来源；未来可替换为 models.dev 的完整 API 拉取。
/// 直接用 `db.conn` 查询，避免依赖不存在的 `get_all_model_pricing` 封装。
pub fn load_models_dev_fallback(
    db: &crate::database::Database,
) -> Result<Vec<CatalogModel>, AppError> {
    let conn = db
        .conn
        .lock()
        .map_err(|e| AppError::Database(format!("模型定价读取锁失败: {e}")))?;
    let mut stmt = conn
        .prepare("SELECT model_id, display_name FROM model_pricing ORDER BY model_id")
        .map_err(|e| AppError::Database(format!("读取模型定价失败: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| AppError::Database(format!("读取模型定价失败: {e}")))?;
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for row in rows {
        let (model_id, display_name) =
            row.map_err(|e| AppError::Database(format!("读取模型定价失败: {e}")))?;
        if seen.insert(model_id.clone()) {
            models.push(CatalogModel {
                id: model_id,
                display_name,
                source: CatalogSource::ModelsDev,
                owned_by: None,
            });
        }
    }
    Ok(models)
}

pub(crate) fn cached_catalog_status(
    provider_key: &str,
) -> Result<Option<ModelCatalogSnapshot>, AppError> {
    let target = CatalogTarget::current(provider_key.to_owned());
    catalog_state()?.status(&target)
}

#[derive(Debug, Clone)]
pub struct FetchCatalogParams {
    pub base_url: String,
    pub api_key: String,
    pub is_full_url: bool,
    pub models_url_override: Option<String>,
    pub custom_user_agent: Option<String>,
    pub api_format: Option<String>,
    pub request_headers: Option<BTreeMap<String, String>>,
}

fn build_snapshot(
    key: &str,
    fetched_at_secs: u64,
    models_dev: Vec<CatalogModel>,
    vendor_result: Result<Vec<FetchedModel>, String>,
    stale: Option<ModelCatalogSnapshot>,
) -> ModelCatalogSnapshot {
    match vendor_result {
        Ok(vendor) => ModelCatalogSnapshot {
            version: MODEL_CATALOG_VERSION,
            fetched_at_secs,
            provider_key: key.to_owned(),
            models: merge_catalog_models(vendor, models_dev),
            vendor_error: None,
            last_attempt_at_secs: fetched_at_secs,
            refreshing: false,
        },
        Err(error) => {
            if let Some(mut stale) = stale {
                // Like Magpie's catalog sync, a failed refresh does not
                // replace known-good model data with an incomplete fallback.
                stale.vendor_error = Some(error);
                stale.last_attempt_at_secs = fetched_at_secs;
                stale.refreshing = false;
                return stale;
            }
            ModelCatalogSnapshot {
                version: MODEL_CATALOG_VERSION,
                fetched_at_secs,
                provider_key: key.to_owned(),
                models: merge_catalog_models(Vec::new(), models_dev),
                vendor_error: Some(error),
                last_attempt_at_secs: fetched_at_secs,
                refreshing: false,
            }
        }
    }
}

async fn refresh_catalog(
    db: &crate::database::Database,
    params: &FetchCatalogParams,
    lease: RefreshLease,
) -> Result<ModelCatalogSnapshot, AppError> {
    let models_dev = load_models_dev_fallback(db).unwrap_or_default();
    let user_agent = crate::provider::parse_custom_user_agent(params.custom_user_agent.as_deref())
        .ok()
        .flatten();
    let vendor_result = crate::services::model_fetch::fetch_models(
        &params.base_url,
        &params.api_key,
        params.is_full_url,
        params.models_url_override.as_deref(),
        user_agent,
        params.api_format.as_deref(),
        params.request_headers.as_ref(),
    )
    .await;
    lease.save_result(models_dev, vendor_result)
}

async fn wait_for_refresh(
    target: &CatalogTarget,
    mut pending: watch::Receiver<bool>,
    timeout: Duration,
) -> Result<ModelCatalogSnapshot, AppError> {
    let incomplete = || AppError::Config("模型目录刷新尚未完成，请稍后重试".to_string());
    tokio::time::timeout(timeout, pending.wait_for(|complete| *complete))
        .await
        .map_err(|_| AppError::Config("等待现有模型目录刷新超时".to_string()))?
        .map_err(|_| incomplete())?;
    catalog_state()?.read(target)?.ok_or_else(incomplete)
}

pub async fn fetch_catalog_for_provider(
    db: std::sync::Arc<crate::database::Database>,
    params: FetchCatalogParams,
    force_refresh: bool,
) -> Result<ModelCatalogSnapshot, AppError> {
    let target = CatalogTarget::current(provider_key(&params));
    let request = catalog_state()?.request(&target, force_refresh, now_secs())?;
    match request {
        CatalogRequest::Ready(snapshot) => Ok(snapshot),
        CatalogRequest::Wait(pending) => {
            wait_for_refresh(&target, pending, Duration::from_secs(30)).await
        }
        CatalogRequest::Refresh {
            lease,
            background: Some(snapshot),
        } => {
            tokio::spawn(async move {
                if refresh_catalog(&db, &params, lease).await.is_err() {
                    log::debug!("Background model catalog refresh could not update the cache");
                }
            });
            Ok(snapshot)
        }
        CatalogRequest::Refresh {
            lease,
            background: None,
        } => refresh_catalog(&db, &params, lease).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn target_in(directory: &Path) -> CatalogTarget {
        CatalogTarget {
            path: directory.join(MODEL_CATALOG_FILE_NAME),
            key: provider_key(&cache_params()),
        }
    }

    fn vendor_models(id: &str) -> Vec<FetchedModel> {
        vec![FetchedModel {
            id: id.into(),
            owned_by: None,
        }]
    }

    fn seed(target: &CatalogTarget, fetched_at_secs: u64, id: &str) {
        let snapshot = build_snapshot(
            &target.key,
            fetched_at_secs,
            Vec::new(),
            Ok(vendor_models(id)),
            None,
        );
        CatalogFileCache::default()
            .store(&target.path, snapshot)
            .unwrap();
    }

    fn cache_params() -> FetchCatalogParams {
        FetchCatalogParams {
            base_url: "https://private-gateway.example/v1?access_token=private-url-token".into(),
            api_key: "private-api-key".into(),
            is_full_url: false,
            models_url_override: Some(
                "https://private-gateway.example/private/models?key=private-endpoint-token".into(),
            ),
            custom_user_agent: Some("private-user-agent".into()),
            api_format: Some("openai".into()),
            request_headers: Some(BTreeMap::from([(
                "X-Private-Route".into(),
                "private-header-value".into(),
            )])),
        }
    }

    #[test]
    fn catalog_cache_key_tracks_request_identity_without_persisting_secrets() {
        let params = cache_params();
        let key = provider_key(&params);
        assert_eq!(key.len(), 67);
        for secret in [
            "private-gateway",
            "private-url-token",
            "private-api-key",
            "private-endpoint-token",
            "private-user-agent",
            "private-header-value",
        ] {
            assert!(!key.contains(secret));
        }

        let mut changed = params.clone();
        changed.models_url_override = Some("https://private-gateway.example/other/models".into());
        assert_ne!(key, provider_key(&changed));
        changed = params.clone();
        changed.api_key.push_str("-rotated");
        assert_ne!(key, provider_key(&changed));
        changed = params.clone();
        changed.is_full_url = true;
        assert_ne!(key, provider_key(&changed));
        changed = params.clone();
        changed
            .request_headers
            .as_mut()
            .unwrap()
            .insert("X-Private-Route".into(), "another-route".into());
        assert_ne!(key, provider_key(&changed));
    }

    #[test]
    fn catalog_key_keeps_safe_v2_entries_and_separates_ambiguous_auth() {
        let mut params = cache_params();
        let old_key = |params: &FetchCatalogParams| {
            let identity = serde_json::to_vec(&(
                params.base_url.as_str(),
                params.is_full_url,
                params.models_url_override.as_deref(),
                params
                    .api_format
                    .as_deref()
                    .map(|value| value.trim().to_ascii_lowercase()),
                (!params.api_key.is_empty())
                    .then(|| Sha256::digest(params.api_key.as_bytes()).to_vec()),
                params.custom_user_agent.as_deref(),
                params.request_headers.as_ref(),
            ))
            .unwrap();
            format!("v2-{:x}", Sha256::digest(identity))
        };

        assert_eq!(provider_key(&params), old_key(&params));
        for protocol in ["anthropic-messages", "google-generative-ai"] {
            params.api_format = Some(protocol.into());
            let direct = provider_key(&params);
            let ambiguous = old_key(&params);
            assert_ne!(direct, ambiguous);
            params.api_format = Some(format!(" {} ", protocol.to_ascii_uppercase()));
            assert_eq!(old_key(&params), ambiguous);
            assert_ne!(provider_key(&params), ambiguous);
            assert_ne!(provider_key(&params), direct);
        }
        params.api_key.clear();
        assert_eq!(provider_key(&params), old_key(&params));
    }

    #[test]
    fn catalog_cache_sees_replaced_file_with_same_length_and_modified_time() {
        let dir = tempfile::tempdir().unwrap();
        let target = target_in(dir.path());
        let now = now_secs();
        seed(&target, now, "model-first");
        let mut state = CatalogState::default();
        assert_eq!(
            state.read(&target).unwrap().unwrap().models[0].id,
            "model-first"
        );

        let replacement = CatalogTarget {
            path: dir.path().join("replacement.json"),
            key: target.key.clone(),
        };
        seed(&replacement, now, "model-later");
        let metadata = fs::metadata(&target.path).unwrap();
        let replacement_file = fs::OpenOptions::new()
            .write(true)
            .open(&replacement.path)
            .unwrap();
        assert_eq!(metadata.len(), replacement_file.metadata().unwrap().len());
        replacement_file
            .set_times(fs::FileTimes::new().set_modified(metadata.modified().unwrap()))
            .unwrap();
        drop(replacement_file);
        fs::rename(&replacement.path, &target.path).unwrap();
        assert_eq!(
            fs::metadata(&target.path).unwrap().modified().unwrap(),
            metadata.modified().unwrap()
        );
        assert_eq!(
            state.read(&target).unwrap().unwrap().models[0].id,
            "model-later"
        );
    }

    #[test]
    fn catalog_cache_recovers_after_corruption_deletion_and_failed_write() {
        let dir = tempfile::tempdir().unwrap();
        let target = target_in(dir.path());
        let now = now_secs();
        seed(&target, now, "model-original");
        let mut state = CatalogState::default();
        let mut snapshot = state.read(&target).unwrap().unwrap();
        let original = fs::read(&target.path).unwrap();

        fs::write(&target.path, b"{").unwrap();
        assert!(matches!(state.read(&target), Err(AppError::Json { .. })));
        fs::remove_file(&target.path).unwrap();
        assert!(state.read(&target).unwrap().is_none());
        fs::write(&target.path, &original).unwrap();
        assert_eq!(
            state.read(&target).unwrap().unwrap().models,
            snapshot.models
        );

        fs::remove_file(&target.path).unwrap();
        fs::create_dir(&target.path).unwrap();
        snapshot.models[0].id = "model-not-written".into();
        assert!(state.disk.store(&target.path, snapshot).is_err());
        fs::remove_dir(&target.path).unwrap();
        fs::write(&target.path, original).unwrap();
        assert_eq!(
            state.read(&target).unwrap().unwrap().models[0].id,
            "model-original"
        );
    }

    #[test]
    fn failed_refresh_retains_successful_models_and_retries_after_backoff() {
        let stale = ModelCatalogSnapshot {
            version: MODEL_CATALOG_VERSION,
            fetched_at_secs: 10,
            provider_key: "synthetic-cache-hash".into(),
            models: vec![CatalogModel {
                id: "private-account/model".into(),
                display_name: "Private model".into(),
                source: CatalogSource::Vendor,
                owned_by: Some("private-account".into()),
            }],
            vendor_error: None,
            last_attempt_at_secs: 10,
            refreshing: false,
        };
        let fallback = CatalogModel {
            id: "generic-fallback".into(),
            display_name: "Generic fallback".into(),
            source: CatalogSource::ModelsDev,
            owned_by: None,
        };
        let failed = build_snapshot(
            "synthetic-cache-hash",
            20,
            vec![fallback],
            Err("synthetic offline".into()),
            Some(stale.clone()),
        );
        assert_eq!(failed.models, stale.models);
        assert_eq!(failed.fetched_at_secs, stale.fetched_at_secs);
        assert_eq!(failed.last_attempt_at_secs, 20);
        assert_eq!(failed.vendor_error.as_deref(), Some("synthetic offline"));
        assert!(is_expired(&failed, 20));
        assert!(cache_is_in_retry_backoff(
            &failed,
            20 + MODEL_CATALOG_RETRY_SECS - 1
        ));
        assert!(!cache_is_in_retry_backoff(
            &failed,
            20 + MODEL_CATALOG_RETRY_SECS
        ));
    }

    #[test]
    fn interrupted_refresh_uses_bounded_retry_backoff() {
        let stale = ModelCatalogSnapshot {
            version: MODEL_CATALOG_VERSION,
            fetched_at_secs: 10,
            provider_key: "synthetic-cache-hash".into(),
            models: Vec::new(),
            vendor_error: None,
            last_attempt_at_secs: 20,
            refreshing: false,
        };

        assert!(cache_is_in_retry_backoff(&stale, 20));
        assert!(cache_is_in_retry_backoff(
            &stale,
            20 + MODEL_CATALOG_RETRY_SECS - 1
        ));
        assert!(!cache_is_in_retry_backoff(
            &stale,
            20 + MODEL_CATALOG_RETRY_SECS
        ));
    }

    #[test]
    fn initial_failure_keeps_fallback_models() {
        let fallback = CatalogModel {
            id: "known-model".into(),
            display_name: "Known model".into(),
            source: CatalogSource::ModelsDev,
            owned_by: None,
        };
        let failed = build_snapshot(
            "synthetic-cache-hash",
            20,
            vec![fallback.clone()],
            Err("synthetic offline".into()),
            None,
        );
        assert_eq!(failed.models, vec![fallback]);
        assert_eq!(failed.vendor_error.as_deref(), Some("synthetic offline"));
    }

    #[test]
    fn model_catalog_cache_prunes_expired_and_caps_endpoint_history() {
        let make_snapshot = |key: String, fetched_at_secs: u64| ModelCatalogSnapshot {
            version: MODEL_CATALOG_VERSION,
            fetched_at_secs,
            provider_key: key,
            models: Vec::new(),
            vendor_error: None,
            last_attempt_at_secs: fetched_at_secs,
            refreshing: false,
        };
        let now = 10_000_000;
        let mut snapshots = HashMap::from([(
            "expired".to_string(),
            make_snapshot("expired".into(), now - MODEL_CATALOG_RETENTION_SECS),
        )]);
        for index in 0..MODEL_CATALOG_MAX_SNAPSHOTS + 4 {
            snapshots.insert(
                format!("endpoint-{index:03}"),
                make_snapshot(
                    format!("endpoint-{index:03}"),
                    now + (MODEL_CATALOG_MAX_SNAPSHOTS + 4 - index) as u64,
                ),
            );
        }
        prune_snapshots(&mut snapshots, now + 10_000);
        assert_eq!(snapshots.len(), MODEL_CATALOG_MAX_SNAPSHOTS);
        assert!(!snapshots.contains_key("expired"));
        assert!(snapshots.contains_key("endpoint-000"));
        assert!(!snapshots.contains_key("endpoint-259"));
    }

    #[test]
    fn snapshots_do_not_persist_refresh_state_or_unhashed_provider_identity() {
        let snapshot = ModelCatalogSnapshot {
            version: MODEL_CATALOG_VERSION,
            fetched_at_secs: 10,
            provider_key: provider_key(&cache_params()),
            models: Vec::new(),
            vendor_error: None,
            last_attempt_at_secs: 11,
            refreshing: true,
        };
        let disk = {
            let mut disk = snapshot.clone();
            disk.refreshing = false;
            serde_json::to_string(&disk).unwrap()
        };
        let ipc = serde_json::to_string(&snapshot).unwrap();
        assert!(!disk.contains("refreshing"));
        assert!(ipc.contains(r#""refreshing":true"#));
        for secret in [
            "private-gateway",
            "private-url-token",
            "private-api-key",
            "private-endpoint-token",
            "private-user-agent",
            "private-header-value",
        ] {
            assert!(!disk.contains(secret));
            assert!(!ipc.contains(secret));
        }
    }

    #[tokio::test]
    async fn refresh_shares_result_and_respects_the_original_cache_directory() {
        let old_dir = tempfile::tempdir().unwrap();
        let new_dir = tempfile::tempdir().unwrap();
        let old_target = target_in(old_dir.path());
        let new_target = target_in(new_dir.path());
        let now = now_secs();
        seed(&old_target, now - MODEL_CATALOG_TTL_SECS, "old-directory");
        seed(&new_target, now, "new-directory");

        let (lease, pending) = {
            let mut state = catalog_state().unwrap();
            let CatalogRequest::Refresh {
                lease,
                background: Some(stale),
            } = state.request(&old_target, false, now).unwrap()
            else {
                panic!("stale entry should start a background refresh");
            };
            assert!(stale.refreshing);
            let CatalogRequest::Ready(during_refresh) =
                state.request(&old_target, false, now).unwrap()
            else {
                panic!("the second automatic load should share the background refresh");
            };
            assert!(during_refresh.refreshing);
            let CatalogRequest::Wait(pending) = state.request(&old_target, true, now).unwrap()
            else {
                panic!("manual refresh should wait for the same request");
            };
            assert!(!state.status(&new_target).unwrap().unwrap().refreshing);
            (lease, pending)
        };
        let fresh = lease
            .save_result(Vec::new(), Ok(vendor_models("updated-old")))
            .unwrap();
        let joined = wait_for_refresh(&old_target, pending, Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(joined.models, fresh.models);

        let mut state = catalog_state().unwrap();
        let CatalogRequest::Ready(current) = state.request(&old_target, false, now_secs()).unwrap()
        else {
            panic!("the next automatic load should see the completed result");
        };
        assert_eq!(current.models[0].id, "updated-old");
        assert_eq!(
            state.read(&new_target).unwrap().unwrap().models[0].id,
            "new-directory"
        );
    }

    #[tokio::test]
    async fn waiting_refresh_reports_abandonment_and_permits_retry() {
        let dir = tempfile::tempdir().unwrap();
        let target = target_in(dir.path());
        let now = now_secs();
        seed(&target, now - MODEL_CATALOG_TTL_SECS, "model-retained");
        let (lease, pending) = {
            let mut state = catalog_state().unwrap();
            let CatalogRequest::Refresh { lease, .. } = state.request(&target, false, now).unwrap()
            else {
                panic!("stale entry should start a refresh");
            };
            let CatalogRequest::Wait(pending) = state.request(&target, true, now).unwrap() else {
                panic!("a second refresh should wait for the first");
            };
            (lease, pending)
        };
        assert!(
            wait_for_refresh(&target, pending.clone(), Duration::from_millis(5))
                .await
                .unwrap_err()
                .to_string()
                .contains("超时")
        );
        drop(lease);
        assert!(wait_for_refresh(&target, pending, Duration::from_secs(1))
            .await
            .unwrap_err()
            .to_string()
            .contains("尚未完成"));

        let mut state = catalog_state().unwrap();
        let saved = state.status(&target).unwrap().unwrap();
        assert_eq!(saved.models[0].id, "model-retained");
        assert!(!saved.refreshing);
        assert!(saved.vendor_error.is_some());
        let CatalogRequest::Ready(_) = state.request(&target, false, now).unwrap() else {
            panic!("automatic loads should observe the interruption backoff");
        };
        let CatalogRequest::Refresh {
            lease,
            background: None,
        } = state.request(&target, true, now).unwrap()
        else {
            panic!("manual retry should take a new lease during backoff");
        };
        drop(state);
        drop(lease);
    }

    #[test]
    fn merge_prefers_vendor_and_marks_both() {
        let vendor = vec![FetchedModel {
            id: "gpt-4o".to_string(),
            owned_by: Some("openai".to_string()),
        }];
        let dev = vec![CatalogModel {
            id: "gpt-4o".to_string(),
            display_name: "GPT-4o".to_string(),
            source: CatalogSource::ModelsDev,
            owned_by: None,
        }];
        let merged = merge_catalog_models(vendor, dev);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].source, CatalogSource::Both);
        assert_eq!(merged[0].owned_by.as_deref(), Some("openai"));
    }

    #[test]
    fn merge_supplements_missing_models() {
        let vendor = vec![FetchedModel {
            id: "a".to_string(),
            owned_by: None,
        }];
        let dev = vec![
            CatalogModel {
                id: "a".to_string(),
                display_name: "A".to_string(),
                source: CatalogSource::ModelsDev,
                owned_by: None,
            },
            CatalogModel {
                id: "b".to_string(),
                display_name: "B".to_string(),
                source: CatalogSource::ModelsDev,
                owned_by: None,
            },
        ];
        let merged = merge_catalog_models(vendor, dev);
        assert_eq!(merged.len(), 2);
        assert!(merged
            .iter()
            .any(|m| m.id == "b" && m.source == CatalogSource::ModelsDev));
    }

    #[test]
    fn merge_result_is_sorted() {
        let vendor = vec![
            FetchedModel {
                id: "z".to_string(),
                owned_by: None,
            },
            FetchedModel {
                id: "a".to_string(),
                owned_by: None,
            },
        ];
        let merged = merge_catalog_models(vendor, vec![]);
        assert_eq!(merged[0].id, "a");
        assert_eq!(merged[1].id, "z");
    }
}
