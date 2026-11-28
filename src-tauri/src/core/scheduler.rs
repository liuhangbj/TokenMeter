//! 调度器 —— 零数据库版 + 智能刷新（Core 层，不依赖 Tauri）。
//!
//! 用户 2026-08-02 决定：砍掉日/周/月消耗统计，不落 SQLite；抓取结果只进内存缓存。
//! 刷新逻辑（同日定）：
//!   - 点开面板 → 立即刷新一次（前端 command 触发 `ctl.trigger_refresh()`）
//!   - 否则按设置的后台间隔刷新（`ctl.interval_tx` 广播，改设置即时生效）
//!
//! 用 `tokio::select!` 同时等待「间隔到点」与「立即刷新」两个信号。
//! 仅对已配置凭证的 provider 抓取；无凭证的跳过。
//!
//! 2026-08-02 修订：各 provider 并发抓取（独立 task，互不阻塞）；单个 provider
//! 失败时保留缓存旧数据并标记 NetworkError + last_error，UI 显示"数据已过期"，
//! 而不是静默展示越来越旧的数据。
//!
//! 平台解耦：抓取完成通过 `notify` 回调通知平台层（由 platform/main 注入
//! "snapshots-updated" 事件），Core 不感知 Tauri。

use crate::core::providers::{self, Credential, HealthStatus, ProviderSnapshot};
use crate::core::scheduler_ctl::SchedulerCtl;
use crate::core::store;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// 内存态最新快照表：account_id → 最近一次抓取结果。仅存活于进程内，不写文件。
pub type Snapshots = Arc<RwLock<HashMap<String, Arc<ProviderSnapshot>>>>;

pub fn new_snapshots() -> Snapshots {
    Arc::new(RwLock::new(HashMap::new()))
}

/// 从凭证中提取不泄露秘密的账号识别。平台响应没有昵称时，仍可区分不同 API Key / 账号。
fn account_label_from_credential(cred: &Credential) -> Option<String> {
    let data = &cred.data;
    string_field(data, "account_label")
        .map(str::to_string)
        .or_else(|| string_field(data, "account_id").map(str::to_string))
        .or_else(|| string_field(data, "access_key").map(|id| format!("Access Key {id}")))
        .or_else(|| string_field(data, "secret_id").map(|id| format!("SecretId {id}")))
        .or_else(|| string_field(data, "api_key").map(|key| compact_identifier("API Key", key, 4)))
}

fn string_field<'a>(data: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    data.get(key)
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
}

fn compact_identifier(kind: &str, value: &str, suffix_len: usize) -> String {
    let suffix: String = value
        .chars()
        .rev()
        .take(suffix_len)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{kind} · …{suffix}")
}

const IDENTITY_REFRESH_RETRY_SECS: i64 = 24 * 60 * 60;

fn needs_identity_refresh(provider_id: &str, cred: &Credential, now: i64) -> bool {
    if provider_id != "codex" {
        return false;
    }
    let data = &cred.data;
    let has_identity =
        string_field(data, "id_token").is_some() || string_field(data, "account_label").is_some();
    let has_refresh_token = string_field(data, "refresh_token").is_some();
    let last_attempt = data
        .get("identity_refresh_attempted_at")
        .and_then(|value| value.as_i64())
        .unwrap_or(0);
    !has_identity
        && has_refresh_token
        && now.saturating_sub(last_attempt) >= IDENTITY_REFRESH_RETRY_SECS
}

fn mark_identity_refresh_attempt(cred: &mut Credential, now: i64) {
    if let Some(data) = cred.data.as_object_mut() {
        data.insert(
            "identity_refresh_attempted_at".to_string(),
            serde_json::json!(now),
        );
    }
}

/// Insert a snapshot under the account's current version.
pub(crate) fn publish_snapshot(
    cache: &Snapshots,
    account_id: &str,
    mut snapshot: ProviderSnapshot,
) {
    snapshot.account_id = account_id.to_owned();
    cache
        .write()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(account_id.to_owned(), Arc::new(snapshot));
}

/// Runs under the store's revision guard. The cache comparison also protects a
/// newer publication of the same revision while an earlier read was in flight.
fn publish_refresh_failure(
    cache: &Snapshots,
    account_id: &str,
    observed: Option<&Arc<ProviderSnapshot>>,
    mut failure: ProviderSnapshot,
) {
    let mut map = cache.write().unwrap_or_else(|poison| poison.into_inner());
    match (map.get_mut(account_id), observed) {
        (None, None) => {
            failure.account_id = account_id.to_owned();
            map.insert(account_id.to_owned(), Arc::new(failure));
        }
        (Some(current), Some(previous)) if Arc::ptr_eq(current, previous) => {
            if failure.status == HealthStatus::NetworkError {
                let current = Arc::make_mut(current);
                current.status = failure.status;
                current.last_error = failure.last_error;
            } else {
                failure.account_id = account_id.to_owned();
                *current = Arc::new(failure);
            }
        }
        _ => {}
    }
}

/// Storage errors may prevent checking the encrypted slot revision. Mark only the
/// exact cache publication observed before the operation. A reauthorization,
/// newer publication or deletion wins even when the store is unreadable.
fn mark_stale(
    cache: &Snapshots,
    account_id: &str,
    observed: &Arc<ProviderSnapshot>,
    error: String,
) {
    let mut map = cache.write().unwrap_or_else(|poison| poison.into_inner());
    if let Some(current) = map
        .get_mut(account_id)
        .filter(|current| Arc::ptr_eq(current, observed))
    {
        let current = Arc::make_mut(current);
        current.status = HealthStatus::NetworkError;
        current.last_error = Some(error);
    }
}

#[derive(Clone, Copy)]
enum StoreFailure {
    Read,
    Write,
}

impl StoreFailure {
    fn message(self) -> &'static str {
        match self {
            Self::Read => "无法读取账户凭证，请稍后重试",
            Self::Write => "无法保存更新后的账户凭证，请稍后重试",
        }
    }
}

/// Provider errors are not trusted text. Preserve useful protocol categories
/// without including URLs, response bodies or arbitrary error messages.
fn safe_request_error(action: &str, error: &anyhow::Error) -> String {
    if let Some(error) = error.downcast_ref::<reqwest::Error>() {
        if let Some(status) = error.status() {
            return format!("{action}失败（HTTP {}）", status.as_u16());
        }
        if error.is_timeout() {
            return format!("{action}超时");
        }
        if error.is_connect() {
            return format!("{action}连接失败");
        }
    }
    format!("{action}失败，请稍后重试")
}

pub(crate) fn delete_account(cache: &Snapshots, account_id: &str) -> anyhow::Result<()> {
    store::delete_and_then(account_id, || {
        cache
            .write()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(account_id);
    })
}

/// Refresh follows a single encrypted slot revision. Deletion and reauthorization
/// can win at any await point without stale credential writes or card resurrection.
pub(crate) async fn fetch_one(
    cache: &Snapshots,
    provider: &dyn providers::Provider,
    account_id: &str,
    observed: Option<Arc<ProviderSnapshot>>,
) {
    if let Err(failure) = refresh_account(cache, provider, account_id, observed.as_ref()).await {
        let message = failure.message();
        log::warn!("{} ({account_id}) {message}", provider.id());
        if let Some(observed) = observed.as_ref() {
            mark_stale(cache, account_id, observed, message.into());
        }
    }
}

async fn refresh_account(
    cache: &Snapshots,
    p: &dyn providers::Provider,
    account_id: &str,
    observed: Option<&Arc<ProviderSnapshot>>,
) -> Result<(), StoreFailure> {
    let Some(mut current) = store::load_versioned(account_id).map_err(|_| StoreFailure::Read)?
    else {
        return Ok(());
    };
    let now = chrono::Utc::now().timestamp();
    if needs_identity_refresh(p.id(), &current.credential, now) {
        let mut updated = match p.refresh(&current.credential).await {
            Ok(Some(updated)) => updated,
            Ok(None) => current.credential,
            Err(error) => {
                let message = safe_request_error("身份补全", &error);
                log::warn!("{} ({account_id}) {message}", p.id());
                current.credential
            }
        };
        mark_identity_refresh_attempt(&mut updated, now);
        let Some(revision) = store::save_if_current(account_id, current.revision, &updated)
            .map_err(|_| StoreFailure::Write)?
        else {
            return Ok(());
        };
        current = store::VersionedCredential {
            credential: updated,
            revision,
        };
    }

    let mut result = p.fetch(&current.credential).await;
    if let Ok(snapshot) = &mut result {
        if snapshot.status == HealthStatus::AuthExpired {
            match p.refresh(&current.credential).await {
                Ok(Some(updated)) => {
                    let Some(revision) =
                        store::save_if_current(account_id, current.revision, &updated)
                            .map_err(|_| StoreFailure::Write)?
                    else {
                        return Ok(());
                    };
                    result = p.fetch(&updated).await;
                    current = store::VersionedCredential {
                        credential: updated,
                        revision,
                    };
                }
                Ok(None) => {}
                Err(error) => {
                    let message = safe_request_error("续期", &error);
                    log::warn!("{} ({account_id}) {message}", p.id());
                    snapshot.last_error = Some(message);
                }
            }
        }
    }
    store::with_current(account_id, current.revision, || match result {
        Ok(mut snapshot) => {
            if snapshot.account_label.is_none() && p.browser_login().is_none() {
                snapshot.account_label = account_label_from_credential(&current.credential);
            }
            if matches!(
                snapshot.status,
                HealthStatus::AuthExpired
                    | HealthStatus::PermissionDenied
                    | HealthStatus::NetworkError
            ) {
                publish_refresh_failure(cache, account_id, observed, snapshot);
            } else {
                publish_snapshot(cache, account_id, snapshot);
            }
        }
        Err(error) => {
            let message = safe_request_error("额度刷新", &error);
            log::warn!("{} ({account_id}) {message}", p.id());
            publish_refresh_failure(
                cache,
                account_id,
                observed,
                ProviderSnapshot {
                    account_id: String::new(),
                    account_label: None,
                    provider_id: p.id().into(),
                    display_name: p.display_name().into(),
                    plan_name: None,
                    billing: p.billing_mode(),
                    balance: None,
                    credits: None,
                    windows: Vec::new(),
                    fidelity: providers::Fidelity::Partial,
                    status: HealthStatus::NetworkError,
                    fetched_at: 0,
                    last_error: Some(message),
                },
            );
        }
    })
    .map_err(|_| StoreFailure::Read)?;
    Ok(())
}

/// One iteration of the scheduler, also used by the isolated integration harness.
pub(crate) async fn refresh_once(cache: &Snapshots) {
    let mut observed = cache
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    let accounts = match store::configured_accounts_strict(|id| observed.contains_key(id)) {
        Ok(accounts) => accounts,
        Err(_) => {
            let message = StoreFailure::Read.message();
            log::warn!("{message}");
            for (account_id, previous) in observed {
                mark_stale(cache, &account_id, &previous, message.into());
            }
            return;
        }
    };
    let providers = providers::registry();
    let mut set = tokio::task::JoinSet::new();
    for account in accounts {
        let Some(provider) = providers
            .iter()
            .find(|p| p.id() == account.provider_id)
            .cloned()
        else {
            log::warn!("{}: 未知 provider，跳过抓取", account.account_id);
            continue;
        };
        let cache = cache.clone();
        let previous = observed.remove(&account.account_id);
        set.spawn(async move {
            fetch_one(&cache, provider.as_ref(), &account.account_id, previous).await;
        });
    }
    while let Some(result) = set.join_next().await {
        if result.is_err() {
            log::error!("账户刷新任务未正常结束");
        }
    }
}

/// 启动调度循环：先抓一次，然后按间隔 / 立即刷新信号持续工作。
pub async fn run(cache: Snapshots, ctl: SchedulerCtl, notify: impl Fn() + Send + Sync + 'static) {
    let mut interval_rx = ctl.interval_tx.subscribe();
    let notify_ref: &(dyn Fn() + Send + Sync) = &notify;

    // 启动即先抓一次，避免首屏空等一个周期
    refresh_once(&cache).await;
    notify_ref();

    loop {
        let interval_secs = *interval_rx.borrow();
        let sleep = tokio::time::sleep(Duration::from_secs(interval_secs.max(30)));
        tokio::pin!(sleep);

        tokio::select! {
            // 后台间隔到点
            _ = &mut sleep => {
                refresh_once(&cache).await;
                notify_ref();
            }
            // 面板触发立即刷新
            _ = ctl.refresh_now.notified() => {
                log::info!("面板触发立即刷新");
                refresh_once(&cache).await;
                notify_ref();
            }
            // 间隔被修改：立即采用新值进入下一轮（不强制抓取）
            _ = interval_rx.changed() => {
                log::info!("刷新间隔已更新为 {} 秒", *interval_rx.borrow());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credential(data: serde_json::Value) -> Credential {
        Credential { data }
    }

    #[test]
    fn codex_identity_refresh_is_one_time_with_daily_retry() {
        let now = 2 * IDENTITY_REFRESH_RETRY_SECS;
        let old = credential(serde_json::json!({
            "refresh_token": "refresh",
            "account_id": "acct_123"
        }));
        assert!(needs_identity_refresh("codex", &old, now));
        assert!(!needs_identity_refresh("kimi_code", &old, now));

        let mut attempted = old.clone();
        mark_identity_refresh_attempt(&mut attempted, now);
        assert!(!needs_identity_refresh("codex", &attempted, now + 60));
        assert!(needs_identity_refresh(
            "codex",
            &attempted,
            now + IDENTITY_REFRESH_RETRY_SECS
        ));

        let enriched = credential(serde_json::json!({
            "refresh_token": "refresh",
            "account_label": "Ada"
        }));
        assert!(!needs_identity_refresh("codex", &enriched, now));
    }
}
