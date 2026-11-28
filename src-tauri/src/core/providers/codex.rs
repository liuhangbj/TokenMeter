//! OpenAI Codex（ChatGPT 订阅侧，OAuth，里程碑 M3）
//!
//! ✅ 2026-08-02 真实账号实测确认（本机 ~/.codex/auth.json 打 wham/usage，HTTP 200）：
//! - 认证：`Authorization: Bearer <access_token>` + `ChatGPT-Account-Id: <account_id>` 头
//! - 端点：`GET https://chatgpt.com/backend-api/wham/usage`
//! - 返回（全部实测字段）：
//!   - `plan_type` 套餐名（实测 "plus"）
//!   - `rate_limit.primary_window` 主窗口（used_percent 整数 + limit_window_seconds + reset_at）
//!   - `rate_limit.secondary_window` 次窗口 —— 可为 null（单窗口账号）
//!   - `additional_rate_limits` 独立模型/功能额度桶（官方公开 schema；合成 fixture 回归）
//!   - `credits.balance` 字符串（实测 "0"），`has_credits`/`unlimited` 布尔
//!   - `spend_control` / `rate_limit_upsell`（升级 CTA）/ `rate_limit_reset_credits`
//! - 窗口语义：limit_window_seconds=18000 → 5h；=604800 → 7d。used_percent 为整数百分比。
//! - ⚠️ credits.balance 是字符串，需 trim + parse
//!
//! 本机凭证探测：`$CODEX_HOME/auth.json` / `~/.config/codex/auth.json` / `~/.codex/auth.json`。

use super::*;
use crate::core::oauth_codex;
use crate::core::providers::Brand;
use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs;
use std::path::PathBuf;

const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const ORIGINATOR: &str = "codex_cli_rs";
const SOURCE_AUTH_PATH: &str = "source_auth_path";

#[derive(Serialize)]
struct RefreshRequest<'a> {
    client_id: &'static str,
    grant_type: &'static str,
    refresh_token: &'a str,
}

fn refresh_request(refresh_token: &str) -> RefreshRequest<'_> {
    RefreshRequest {
        client_id: CLIENT_ID,
        grant_type: "refresh_token",
        refresh_token,
    }
}

pub struct CodexProvider;

impl CodexProvider {
    pub fn new() -> Self {
        Self
    }

    fn candidate_paths() -> Vec<PathBuf> {
        let home = crate::core::providers::home_dir();
        let codex_home = std::env::var("CODEX_HOME").map(PathBuf::from).ok();
        let mut v = vec![];
        if let Some(c) = codex_home {
            v.push(c.join("auth.json"));
        }
        v.push(home.join(".config/codex/auth.json"));
        v.push(home.join(".codex/auth.json"));
        v
    }
}

fn credential_string<'a>(credential: &'a Credential, key: &str) -> Option<&'a str> {
    credential
        .data
        .get(key)
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
}

pub(crate) fn refreshed_credential(
    previous: &Credential,
    response: &serde_json::Value,
) -> anyhow::Result<Option<Credential>> {
    let Some(access_token) = response
        .get("access_token")
        .and_then(|value| value.as_str())
        .filter(|token| !token.is_empty())
    else {
        return Ok(None);
    };
    let mut updated = previous.clone();
    let data = updated
        .data
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("Codex 凭证格式无效"))?;
    data.insert("access_token".into(), json!(access_token));
    for key in ["refresh_token", "id_token"] {
        match response.get(key) {
            None => {}
            Some(serde_json::Value::String(value)) if !value.is_empty() => {
                data.insert(key.into(), json!(value));
            }
            Some(serde_json::Value::Null | serde_json::Value::String(_)) => {
                data.remove(key);
            }
            Some(_) => anyhow::bail!("Codex 续期响应的 {key} 格式无效"),
        }
    }
    if let Some(value) = response.get("id_token") {
        let previous_id = credential_string(previous, "account_id")
            .map(str::to_owned)
            .or_else(|| {
                let identity =
                    oauth_codex::extract_identity(credential_string(previous, "id_token")?)?;
                (!identity.account_id.is_empty()).then_some(identity.account_id)
            });
        let replacement = value
            .as_str()
            .filter(|token| !token.is_empty())
            .map(|token| {
                oauth_codex::extract_identity(token)
                    .ok_or_else(|| anyhow::anyhow!("Codex 续期身份格式无效"))
            })
            .transpose()?;
        if let Some(identity) = replacement {
            if !identity.account_id.is_empty() {
                if previous_id
                    .as_deref()
                    .is_some_and(|id| id != identity.account_id)
                {
                    anyhow::bail!("Codex 续期后的账户与原账户不匹配");
                }
                data.insert("account_id".into(), json!(identity.account_id));
            }
            if let Some(label) = identity.account_label {
                data.insert("account_label".into(), json!(label));
            }
        } else {
            data.remove("account_label");
        }
    }
    Ok(Some(updated))
}

fn cli_account_id(auth: &serde_json::Value) -> Option<String> {
    let tokens = auth.get("tokens")?;
    tokens
        .get("account_id")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            tokens
                .get("id_token")
                .and_then(|value| value.as_str())
                .and_then(oauth_codex::extract_identity)
                .map(|identity| identity.account_id)
                .filter(|value| !value.is_empty())
        })
}

/// 将轮换后的 token 合并回 Codex CLI 的 auth.json，同时保留 auth_mode、
/// OPENAI_API_KEY 等未知字段。若 CLI 已切换到另一个账号则拒绝覆盖。
fn merge_refreshed_tokens_into_cli_auth(
    auth: &mut serde_json::Value,
    previous: &Credential,
    refreshed: &Credential,
) -> anyhow::Result<bool> {
    let previous_account_id = credential_string(previous, "account_id");
    let current_account_id = cli_account_id(auth);
    if let (Some(previous_id), Some(current_id)) =
        (previous_account_id, current_account_id.as_deref())
    {
        if previous_id != current_id {
            return Ok(false);
        }
    }

    let tokens = auth
        .get_mut("tokens")
        .and_then(|value| value.as_object_mut())
        .ok_or_else(|| anyhow::anyhow!("Codex CLI auth.json 缺少 tokens 对象"))?;
    for key in ["access_token", "refresh_token", "id_token", "account_id"] {
        if let Some(value) = credential_string(refreshed, key) {
            tokens.insert(
                key.to_string(),
                serde_json::Value::String(value.to_string()),
            );
        }
    }
    auth["last_refresh"] =
        serde_json::Value::String(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true));
    Ok(true)
}

fn sync_refreshed_cli_auth(previous: &Credential, refreshed: &Credential) -> anyhow::Result<bool> {
    let Some(source) = credential_string(previous, SOURCE_AUTH_PATH).map(PathBuf::from) else {
        return Ok(false);
    };
    if !CodexProvider::candidate_paths()
        .iter()
        .any(|candidate| candidate == &source)
    {
        anyhow::bail!("拒绝写入非 Codex CLI 凭证路径");
    }
    let contents = fs::read_to_string(&source)?;
    let mut auth: serde_json::Value = serde_json::from_str(&contents)?;
    if !merge_refreshed_tokens_into_cli_auth(&mut auth, previous, refreshed)? {
        log::info!("Codex CLI 已切换账号，跳过同步轮换后的 token");
        return Ok(false);
    }
    let data = serde_json::to_string_pretty(&auth)?;
    crate::core::store::write_private(&source, data.as_bytes())?;
    Ok(true)
}

// ---------- wham/usage 响应结构 ----------

#[derive(Debug, Deserialize)]
struct WhamResp {
    #[serde(default)]
    plan_type: Option<String>,
    #[serde(default)]
    rate_limit: Option<RateLimit>,
    #[serde(default)]
    credits: Option<Credits>,
    #[serde(default)]
    additional_rate_limits: Option<Vec<AdditionalRateLimit>>,
}

#[derive(Debug, Deserialize)]
struct RateLimit {
    #[serde(default)]
    primary_window: Option<WindowInfo>,
    #[serde(default)]
    secondary_window: Option<WindowInfo>,
}

#[derive(Debug, Deserialize)]
struct AdditionalRateLimit {
    #[serde(default)]
    limit_name: String,
    #[serde(default)]
    metered_feature: String,
    #[serde(default)]
    rate_limit: Option<RateLimit>,
}

#[derive(Debug, Deserialize)]
struct WindowInfo {
    #[serde(default)]
    used_percent: Option<f64>,
    #[serde(default)]
    limit_window_seconds: Option<i64>,
    #[serde(default)]
    reset_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct Credits {
    #[serde(default)]
    has_credits: Option<bool>,
    #[serde(default)]
    unlimited: Option<bool>,
    #[serde(default)]
    balance: Option<LegacyNumber>,
}

fn credit_balance(credits: Option<&Credits>) -> Option<Balance> {
    let credits = credits?;
    let unlimited = credits.unlimited.unwrap_or(false);
    let balance = credits.balance?.value();

    // 显式的零余额仍可见，即使 wham/usage 返回 has_credits=false。
    Some(Balance {
        total: balance,
        granted: None,
        topped_up: Some(balance),
        currency: "USD".to_string(),
        available: unlimited || balance > 0.0,
    })
}

fn account_label_from_credential(cred: &Credential) -> Option<String> {
    let account_id = cred
        .data
        .get("account_id")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty());

    let token_label = cred
        .data
        .get("id_token")
        .and_then(|value| value.as_str())
        .and_then(oauth_codex::extract_identity)
        .and_then(|identity| identity.account_label);
    if token_label.is_some() {
        return token_label;
    }

    // 兼容旧版已保存凭证：旧凭证没有 id_token/account_label。若它与本机
    // Codex CLI 当前账号相同，可从 CLI 的 id_token 补回用户名或邮箱。
    if let Some(account_id) = account_id {
        for path in CodexProvider::candidate_paths() {
            let Ok(source) = fs::read_to_string(path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&source) else {
                continue;
            };
            let Some(identity) = value
                .get("tokens")
                .and_then(|tokens| tokens.get("id_token"))
                .and_then(|token| token.as_str())
                .and_then(oauth_codex::extract_identity)
            else {
                continue;
            };
            if identity.account_id == account_id && identity.account_label.is_some() {
                return identity.account_label;
            }
        }
    }

    cred.data
        .get("account_label")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| account_id.map(str::to_string))
}

fn near(value: i64, expected: i64, tolerance: i64) -> bool {
    (value - expected).abs() <= tolerance
}

fn duration_label(secs: i64) -> String {
    if near(secs, 5 * 3600, 10 * 60) {
        "5 小时".to_string()
    } else if near(secs, 7 * 86_400, 3600) {
        "7 天".to_string()
    } else if secs % 86_400 == 0 {
        format!("{} 天", secs / 86_400)
    } else if secs % 3600 == 0 {
        format!("{} 小时", secs / 3600)
    } else if secs % 60 == 0 {
        format!("{} 分钟", secs / 60)
    } else {
        format!("{secs} 秒")
    }
}

/// 由 limit_window_seconds 推断普通 Codex 主额度窗口的周期与中文标签。
fn window_meta(secs: i64) -> (WindowPeriod, String) {
    if near(secs, 5 * 3600, 10 * 60) {
        (WindowPeriod::Hours5, "5 小时".to_string())
    } else if near(secs, 86_400, 10 * 60) {
        (WindowPeriod::Day, "当天".to_string())
    } else if near(secs, 7 * 86_400, 3600) {
        (WindowPeriod::Week, "本周".to_string())
    } else if near(secs, 30 * 86_400, 6 * 3600) {
        (WindowPeriod::Month, "本月".to_string())
    } else {
        (WindowPeriod::Custom(secs), duration_label(secs))
    }
}

fn to_window(w: &WindowInfo) -> Option<QuotaWindow> {
    let secs = w.limit_window_seconds?;
    if secs <= 0 {
        return None;
    }
    let (period, label) = window_meta(secs);
    let pct = w
        .used_percent
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 100.0));
    Some(QuotaWindow {
        period,
        label,
        used: pct,
        used_raw: None,
        limit: Some(100.0),
        remaining: pct.map(|p| (100.0 - p).max(0.0)),
        unit: QuotaUnit::Percent,
        reset_at: w.reset_at,
    })
}

fn additional_limit_label(limit: &AdditionalRateLimit) -> Option<&str> {
    let name = limit.limit_name.trim();
    if !name.is_empty() {
        return Some(name);
    }
    let feature = limit.metered_feature.trim();
    (!feature.is_empty()).then_some(feature)
}

fn to_additional_window(limit_name: &str, w: &WindowInfo) -> Option<QuotaWindow> {
    let secs = w.limit_window_seconds?;
    if secs <= 0 {
        return None;
    }
    let pct = w
        .used_percent
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 100.0));
    Some(QuotaWindow {
        // additional_rate_limits 是独立额度桶。保留真实秒数和重置时间，但不让
        // 独立模型/功能额度替换普通 Codex 主余量。
        period: WindowPeriod::Custom(secs),
        label: format!("{limit_name} · {}", duration_label(secs)),
        used: pct,
        used_raw: None,
        limit: Some(100.0),
        remaining: pct.map(|value| (100.0 - value).max(0.0)),
        unit: QuotaUnit::Percent,
        reset_at: w.reset_at,
    })
}

fn snapshot_from_wham(
    body: WhamResp,
    account_label: Option<String>,
    fetched_at: i64,
) -> ProviderSnapshot {
    let plan_name = body.plan_type.as_deref().map(display_plan_name);
    let mut windows = Vec::new();
    if let Some(rate_limit) = &body.rate_limit {
        windows.extend(rate_limit.primary_window.as_ref().and_then(to_window));
        windows.extend(rate_limit.secondary_window.as_ref().and_then(to_window));
    }
    let ordinary_window_count = windows.len();

    for additional in body.additional_rate_limits.as_deref().unwrap_or_default() {
        let Some(limit_name) = additional_limit_label(additional) else {
            continue;
        };
        let Some(rate_limit) = &additional.rate_limit else {
            continue;
        };
        windows.extend(
            rate_limit
                .primary_window
                .as_ref()
                .and_then(|window| to_additional_window(limit_name, window)),
        );
        windows.extend(
            rate_limit
                .secondary_window
                .as_ref()
                .and_then(|window| to_additional_window(limit_name, window)),
        );
    }

    let has_standard_main_window = windows[..ordinary_window_count]
        .iter()
        .any(|window| !matches!(window.period, WindowPeriod::Custom(_)) && window.used.is_some());
    let (fidelity, status, last_error) = if has_standard_main_window {
        (Fidelity::Exact, HealthStatus::Ok, None)
    } else {
        (
            Fidelity::Partial,
            HealthStatus::Degraded,
            Some("Codex 未提供可识别的主额度窗口".to_string()),
        )
    };

    ProviderSnapshot {
        account_id: String::new(),
        account_label,
        provider_id: "codex".to_string(),
        display_name: "OpenAI Codex".to_string(),
        plan_name,
        billing: BillingMode::Subscription,
        balance: credit_balance(body.credits.as_ref()),
        credits: None,
        windows,
        fidelity,
        status,
        fetched_at,
        last_error,
    }
}

#[async_trait]
impl Provider for CodexProvider {
    fn id(&self) -> &'static str {
        "codex"
    }
    fn display_name(&self) -> &'static str {
        "OpenAI Codex"
    }
    fn brand(&self) -> Brand {
        Brand::OpenAI
    }
    fn billing_mode(&self) -> BillingMode {
        BillingMode::Subscription
    }
    fn add_product_name(&self) -> &'static str {
        "Codex 套餐"
    }
    fn add_description(&self) -> &'static str {
        "ChatGPT 套餐额度"
    }
    fn detail_url(&self) -> Option<&'static str> {
        Some("https://chatgpt.com/codex/settings/usage")
    }
    fn card_config(&self) -> presentation::CardConfig {
        let mut config = presentation::CardConfig::for_billing(self.billing_mode());
        config.detail_url = self.detail_url();
        config.balance_role = presentation::BalanceRole::Supplemental {
            label: "Credit 余额",
        };
        config.primary_window = presentation::PrimaryWindowSelection::HighestNonCustom;
        config
    }
    fn plan_tier(&self, plan_name: &str) -> Option<u8> {
        let name = plan_name
            .replace(['_', '-'], " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        if name.contains("free") {
            Some(0)
        } else if name.contains("go") {
            Some(1)
        } else if matches!(
            name.as_str(),
            "pro" | "pro 20x" | "pro 200" | "promax" | "pro max" | "pro 500"
        ) {
            Some(5)
        } else if matches!(name.as_str(), "prolite" | "pro lite" | "pro 5x" | "pro 100")
            || name.contains("business premium")
        {
            Some(4)
        } else if name.contains("plus") || name.contains("business") || name.contains("team") {
            Some(2)
        } else {
            None
        }
    }
    fn auth_spec(&self) -> AuthSpec {
        AuthSpec::OAuth {
            // 新版设备码授权页（旧 authorize 页已废弃）
            authorize_url: "https://auth.openai.com/codex/device",
            token_url: TOKEN_URL,
            client_id: CLIENT_ID,
            scopes: &["codex"],
            pkce: true,
        }
    }

    async fn detect_local(&self) -> Option<Credential> {
        for p in Self::candidate_paths() {
            if let Ok(s) = fs::read_to_string(&p) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
                    let tokens = v.get("tokens")?;
                    let access = tokens.get("access_token")?.as_str()?;
                    let identity = tokens
                        .get("id_token")
                        .and_then(|token| token.as_str())
                        .and_then(oauth_codex::extract_identity)
                        .unwrap_or_default();
                    let account_id = tokens
                        .get("account_id")
                        .and_then(|value| value.as_str())
                        .filter(|value| !value.is_empty())
                        .unwrap_or(&identity.account_id);
                    return Some(Credential {
                        data: json!({
                            "access_token": access,
                            "id_token": tokens.get("id_token").and_then(|x| x.as_str()).unwrap_or(""),
                            "account_id": account_id,
                            "refresh_token": tokens.get("refresh_token").and_then(|x| x.as_str()).unwrap_or(""),
                            "account_label": identity.account_label,
                            (SOURCE_AUTH_PATH): p.to_string_lossy(),
                        }),
                    });
                }
            }
        }
        None
    }

    /// 到期前刷新（refresh_token grant）。
    async fn refresh(&self, cred: &Credential) -> anyhow::Result<Option<Credential>> {
        let rt = cred
            .data
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let Some(rt) = rt else {
            return Ok(None);
        };
        let client = super::http_client();
        let resp = client
            .post(TOKEN_URL)
            .header("Content-Type", "application/json")
            .header("originator", ORIGINATOR)
            .json(&refresh_request(rt))
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(anyhow::anyhow!("Codex 凭证续期失败 HTTP {status}"));
        }
        let response = resp.json::<serde_json::Value>().await?;
        let Some(refreshed) = refreshed_credential(cred, &response)? else {
            return Ok(None);
        };
        if sync_refreshed_cli_auth(cred, &refreshed).is_err() {
            // The TokenMeter slot still needs the rotated tokens.
            log::warn!("同步 Codex CLI 轮换凭证失败");
        }
        Ok(Some(refreshed))
    }

    async fn fetch(&self, cred: &Credential) -> anyhow::Result<ProviderSnapshot> {
        let access = cred
            .data
            .get("access_token")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("缺少 access_token"))?;
        let account_id = cred
            .data
            .get("account_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        let client = super::http_client();
        let resp = client
            .get(USAGE_URL)
            .bearer_auth(access)
            .header("ChatGPT-Account-Id", account_id)
            .header("Accept", "application/json")
            .send()
            .await?;

        if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 {
            return Ok(ProviderSnapshot {
                account_id: String::new(),
                account_label: None,
                provider_id: self.id().to_string(),
                display_name: self.display_name().to_string(),
                plan_name: None,
                billing: BillingMode::Subscription,
                balance: None,
                credits: None,
                windows: vec![],
                fidelity: Fidelity::Exact,
                status: HealthStatus::AuthExpired,
                fetched_at: Utc::now().timestamp(),
                last_error: None,
            });
        }

        let body = resp.error_for_status()?.json::<WhamResp>().await?;
        Ok(snapshot_from_wham(
            body,
            account_label_from_credential(cred),
            Utc::now().timestamp(),
        ))
    }
}

fn display_plan_name(plan_type: &str) -> String {
    let normalized = plan_type
        .replace(['_', '-'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();

    match normalized.as_str() {
        // 官方 Codex schema 的机器值为 prolite / pro / promax；营销名称为
        // Pro 100 / Pro 200 / Pro 500。旧 5x/20x 字符串只保留为历史兼容。
        "prolite" | "pro lite" | "pro 5x" | "pro 100" => "Pro 100".to_string(),
        "pro" | "pro 20x" | "pro 200" => "Pro 200".to_string(),
        "promax" | "pro max" | "pro 500" => "Pro 500".to_string(),
        _ => normalized
            .split_whitespace()
            .map(|word| {
                let mut chars = word.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        credit_balance, display_plan_name, merge_refreshed_tokens_into_cli_auth, refresh_request,
        snapshot_from_wham, CodexProvider, WhamResp, CLIENT_ID,
    };
    use crate::core::providers::presentation::CardItem;
    use crate::core::providers::{Credential, HealthStatus, Provider, QuotaUnit};

    fn whole_card(plan_type: &str, used_percent: serde_json::Value) -> super::ProviderSnapshot {
        let body: WhamResp = serde_json::from_value(serde_json::json!({
            "plan_type": plan_type,
            "rate_limit": {
                "primary_window": {
                    "used_percent": 10,
                    "limit_window_seconds": 18000,
                    "reset_at": 1790000000
                },
                "secondary_window": {
                    "used_percent": used_percent,
                    "limit_window_seconds": 604800,
                    "reset_at": 1790500000
                }
            }
        }))
        .unwrap();
        snapshot_from_wham(body, Some("fixture@example.com".into()), 42)
    }

    #[test]
    fn maps_current_codex_pro_machine_values_and_legacy_aliases() {
        assert_eq!(display_plan_name("prolite"), "Pro 100");
        assert_eq!(display_plan_name("pro"), "Pro 200");
        assert_eq!(display_plan_name("promax"), "Pro 500");
        assert_eq!(display_plan_name("pro_5x"), "Pro 100");
        assert_eq!(display_plan_name("pro-20x"), "Pro 200");
        let provider = CodexProvider::new();
        assert_eq!(provider.plan_tier("Pro 100"), Some(4));
        assert_eq!(provider.plan_tier("Pro 200"), Some(5));
        assert_eq!(provider.plan_tier("Pro 500"), Some(5));
        assert_eq!(provider.plan_tier("Pro 5X"), Some(4));
        assert_eq!(provider.plan_tier("Pro 20X"), Some(5));
        assert_eq!(provider.plan_tier("Business Standard"), Some(2));
        assert_eq!(provider.plan_tier("Business Premium"), Some(4));
        assert_eq!(provider.plan_tier("Enterprise Contract"), None);
    }

    #[test]
    fn current_pro_machine_values_produce_expected_whole_cards() {
        let provider = CodexProvider::new();
        for (raw, name, tier) in [
            ("prolite", "Pro 100", 4),
            ("pro", "Pro 200", 5),
            ("promax", "Pro 500", 5),
        ] {
            let snapshot = whole_card(raw, serde_json::json!(40));
            let card = provider.present(&snapshot);
            assert_eq!(card.plan.as_ref().unwrap().name, name);
            assert_eq!(card.plan.as_ref().unwrap().tier, Some(tier));
            assert_eq!(card.primary.label, "本周余量");
            assert_eq!(card.primary.value, Some(60.0));
            assert_eq!(card.primary.health_used_percent, Some(40.0));
            assert_eq!(card.status, HealthStatus::Ok);
        }
    }

    #[test]
    fn promax_fixture_preserves_additional_limits_without_replacing_main_quota() {
        let body: WhamResp = serde_json::from_str(include_str!(
            "fixtures/codex-promax-official-schema-synthetic.json"
        ))
        .unwrap();
        let snapshot = snapshot_from_wham(body, Some("fixture@example.com".into()), 42);
        let card = CodexProvider::new().present(&snapshot);

        assert_eq!(card.plan.as_ref().unwrap().name, "Pro 500");
        assert_eq!(card.plan.as_ref().unwrap().tier, Some(5));
        assert_eq!(card.primary.label, "本周余量");
        assert_eq!(card.primary.value, Some(60.0));
        assert_eq!(card.primary.health_used_percent, Some(40.0));
        assert_eq!(card.status, HealthStatus::Ok);
        assert_eq!(card.items.len(), 5);
        assert!(card.items.iter().any(|item| matches!(
            item,
            CardItem::Quota { label, used_percent: Some(80.0), .. }
                if label == "codex_other · 1 天"
        )));
        assert!(card.items.iter().any(|item| matches!(
            item,
            CardItem::Balance { label, value: Some(25.5), unit: QuotaUnit::Currency(currency), .. }
                if label == "Credit 余额" && currency == "USD"
        )));
    }

    #[test]
    fn zero_values_remain_visible_and_unknown_or_invalid_fields_degrade() {
        let zero_body: WhamResp = serde_json::from_value(serde_json::json!({
            "plan_type": "pro",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 0,
                    "limit_window_seconds": 18000
                }
            },
            "credits": { "has_credits": false, "balance": 0 }
        }))
        .unwrap();
        let zero_card = CodexProvider::new().present(&snapshot_from_wham(zero_body, None, 1));
        assert_eq!(zero_card.primary.value, Some(100.0));
        assert_eq!(zero_card.primary.health_used_percent, Some(0.0));
        assert!(zero_card.items.iter().any(|item| matches!(
            item,
            CardItem::Balance {
                value: Some(0.0),
                ..
            }
        )));

        let invalid_body: WhamResp = serde_json::from_value(serde_json::json!({
            "plan_type": "future_enterprise",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 25,
                    "limit_window_seconds": 0
                },
                "secondary_window": {
                    "limit_window_seconds": 604800
                }
            },
            "credits": { "has_credits": true }
        }))
        .unwrap();
        let invalid_snapshot = snapshot_from_wham(invalid_body, None, 2);
        let invalid_card = CodexProvider::new().present(&invalid_snapshot);
        assert_eq!(
            invalid_card.plan.as_ref().unwrap().name,
            "Future Enterprise"
        );
        assert_eq!(invalid_card.plan.as_ref().unwrap().tier, None);
        assert_eq!(invalid_card.status, HealthStatus::Degraded);
        assert_eq!(invalid_card.primary.value, None);
        assert!(!invalid_card.items.iter().any(|item| matches!(
            item,
            CardItem::Balance { label, .. } if label == "Credit 余额"
        )));
    }

    #[test]
    fn direct_wire_codex_balance_keeps_decimal_string_integer_and_zero() {
        for (input, expected) in [
            (r#"25.5"#, 25.5),
            (r#""25.5""#, 25.5),
            ("25", 25.0),
            (r#"" 0 ""#, 0.0),
            ("0", 0.0),
        ] {
            let wire = format!(
                r#"{{"plan_type":"plus","rate_limit":{{"primary_window":{{"used_percent":3.5,"limit_window_seconds":18000}}}},"credits":{{"has_credits":false,"unlimited":false,"balance":{input}}}}}"#
            );
            let body: WhamResp = serde_json::from_slice(wire.as_bytes()).unwrap();
            let balance = credit_balance(body.credits.as_ref()).unwrap();
            assert_eq!(balance.total, expected, "{input}");
            assert_eq!(balance.available, expected > 0.0, "{input}");
            let primary = body.rate_limit.unwrap().primary_window.unwrap();
            assert_eq!(primary.used_percent, Some(3.5));
            assert_eq!(primary.limit_window_seconds, Some(18_000));
        }
    }

    #[test]
    fn direct_wire_codex_missing_balance_stays_unknown() {
        for wire in [
            r#"{"credits":{"has_credits":false}}"#,
            r#"{"credits":{"unlimited":true,"balance":null}}"#,
            r#"{"credits":null}"#,
        ] {
            let body: WhamResp = serde_json::from_slice(wire.as_bytes()).unwrap();
            assert!(credit_balance(body.credits.as_ref()).is_none());
        }
    }

    #[test]
    fn direct_wire_codex_rejects_bad_balance_types_and_unrepresentable_values() {
        for input in [
            "true",
            "[]",
            r#"{"$serde_json::private::Number":"25.5"}"#,
            r#""not a balance""#,
            r#""NaN""#,
            r#"" 1e999 ""#,
            "1e999",
            "-1e-999",
        ] {
            let wire = format!(r#"{{"credits":{{"balance":{input}}}}}"#);
            assert!(
                serde_json::from_slice::<WhamResp>(wire.as_bytes()).is_err(),
                "{input}"
            );
        }
    }

    #[test]
    fn refreshed_tokens_merge_into_same_cli_account_without_losing_other_fields() {
        let mut auth = serde_json::json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": null,
            "tokens": {
                "access_token": "old-access",
                "refresh_token": "old-refresh",
                "id_token": "old-id",
                "account_id": "acct_1"
            },
            "future_field": { "keep": true }
        });
        let previous = Credential {
            data: serde_json::json!({ "account_id": "acct_1" }),
        };
        let refreshed = Credential {
            data: serde_json::json!({
                "access_token": "new-access",
                "refresh_token": "new-refresh",
                "id_token": "new-id",
                "account_id": "acct_1"
            }),
        };

        assert!(merge_refreshed_tokens_into_cli_auth(&mut auth, &previous, &refreshed).unwrap());
        assert_eq!(auth["tokens"]["access_token"], "new-access");
        assert_eq!(auth["tokens"]["refresh_token"], "new-refresh");
        assert_eq!(auth["future_field"]["keep"], true);
        assert!(auth["last_refresh"].as_str().is_some());
    }

    #[test]
    fn refreshed_tokens_do_not_overwrite_cli_after_account_switch() {
        let mut auth = serde_json::json!({
            "tokens": { "account_id": "acct_new" },
            "future_field": "unchanged"
        });
        let previous = Credential {
            data: serde_json::json!({ "account_id": "acct_old" }),
        };
        let refreshed = Credential {
            data: serde_json::json!({ "access_token": "new-access" }),
        };

        assert!(!merge_refreshed_tokens_into_cli_auth(&mut auth, &previous, &refreshed).unwrap());
        assert_eq!(auth["future_field"], "unchanged");
        assert!(auth.get("last_refresh").is_none());
    }

    #[test]
    fn refresh_request_matches_current_codex_json_protocol() {
        assert_eq!(
            serde_json::to_value(refresh_request("refresh-1")).unwrap(),
            serde_json::json!({
                "client_id": CLIENT_ID,
                "grant_type": "refresh_token",
                "refresh_token": "refresh-1"
            })
        );
    }
}
