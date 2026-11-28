use super::{empty_snapshot, http::Http, opaque, period_window, reset_time, subscription_config};
use crate::core::providers::*;
use anyhow::{anyhow, bail, Result};
use chrono::Utc;
use reqwest::StatusCode;
use serde_json::{json, Value};

const BILLING: &str = "https://cli-chat-proxy.grok.com/v1/billing";
const TOKEN: &str = "https://auth.x.ai/oauth2/token";
const USERINFO: &str = "https://auth.x.ai/oauth2/userinfo";

#[derive(Default)]
pub(crate) struct Grok {
    pub(super) http: Option<Http>,
}

#[derive(Deserialize)]
struct Session<'a> {
    subject: &'a str,
    access_token: &'a str,
    refresh_token: &'a str,
    // A future approved device adapter stores its own xAI OAuth registration.
    // There is no default or first-party registration in this adapter.
    client_id: &'a str,
    expires_at: i64,
}

impl<'a> Session<'a> {
    fn read(credential: &'a Credential) -> Result<Self> {
        let session: Self =
            Self::deserialize(&credential.data).map_err(|_| anyhow!("Grok 授权字段无效"))?;
        if !opaque(session.subject, 256)
            || !opaque(session.client_id, 256)
            || !opaque(session.access_token, 32_768)
            || !opaque(session.refresh_token, 32_768)
        {
            bail!("Grok 授权字段无效");
        }
        Ok(session)
    }
}

fn precise_percent(value: &Value) -> Option<f64> {
    let text = match value {
        Value::Number(number) => number.as_str(),
        Value::String(text) => text,
        _ => return None,
    };
    // Check the decimal magnitude before converting to a display value. A float
    // alone cannot distinguish slightly over 100 or a negative that underflows.
    if text.len() > 256 {
        return None;
    }
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i64>().ok()?),
        None => (text, 0),
    };
    let (whole, fraction) = match mantissa.split_once('.') {
        Some((whole, fraction)) if !fraction.is_empty() => (whole, fraction),
        Some(_) => return None,
        None => (mantissa, ""),
    };
    if whole.is_empty() || (whole.len() > 1 && whole.starts_with('0')) {
        return None;
    }
    let digits: Vec<_> = whole.bytes().chain(fraction.bytes()).collect();
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let Some(significant) = digits.iter().position(|digit| *digit != b'0') else {
        return Some(0.0);
    };
    let decimal_position = exponent.saturating_add(whole.len() as i64 - significant as i64);
    if decimal_position > 3 {
        return None;
    }
    if decimal_position == 3 {
        return (digits[significant] == b'1'
            && digits[significant + 1..].iter().all(|digit| *digit == b'0'))
        .then_some(100.0);
    }
    let display: f64 = text.parse().ok()?;
    Some(display.clamp(0.0_f64.next_up(), 100.0_f64.next_down()))
}

fn weekly(config: &Value) -> Option<Option<QuotaWindow>> {
    let period = &config["currentPeriod"];
    if period["type"].as_str() != Some("USAGE_PERIOD_TYPE_WEEKLY") {
        return None;
    }
    Some(period_window(
        WindowPeriod::Week,
        "Grok 周额度",
        precise_percent(&config["creditUsagePercent"]),
        reset_time(&period["end"]),
    ))
}

fn cents(value: &Value) -> Option<u64> {
    match value.get("val")? {
        Value::Number(number) => number.as_u64(),
        Value::String(text)
            if text.len() <= 20 && text.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            text.parse().ok()
        }
        _ => None,
    }
}

fn legacy_month(config: &Value) -> Option<QuotaWindow> {
    // Only the legacy endpoint's pair is a monthly dollar allowance.
    // A cap by itself may be an Additional Usage setting.
    let used = cents(&config["used"])?;
    let limit = cents(&config["monthlyLimit"]).filter(|cents| *cents != 0)?;
    let percent = if used >= limit {
        100.0
    } else {
        (used as f64 / limit as f64 * 100.0).min(100.0_f64.next_down())
    };
    period_window(
        WindowPeriod::Month,
        "旧版月度美元额度",
        Some(percent),
        reset_time(&config["billingPeriodEnd"]),
    )
}

impl Grok {
    fn http(&self) -> Result<&Http> {
        self.http
            .as_ref()
            .ok_or_else(|| anyhow!("Grok 订阅入口尚未开放"))
    }

    fn expired(&self) -> ProviderSnapshot {
        let mut snapshot = empty_snapshot(self);
        snapshot.status = HealthStatus::AuthExpired;
        snapshot.last_error = Some("Grok 授权已过期，请重新授权".into());
        snapshot
    }

    async fn verify_subject(&self, access: &str, expected: &str) -> Result<bool> {
        let http = self.http()?;
        let reply = http
            .json(http.client.get(USERINFO).bearer_auth(access))
            .await?;
        if reply.status == StatusCode::UNAUTHORIZED {
            return Ok(false);
        }
        if reply.success()?.get("sub").and_then(Value::as_str) != Some(expected) {
            bail!("Grok 授权账户发生变化");
        }
        Ok(true)
    }

    async fn read(&self, credential: &Credential) -> Result<ProviderSnapshot> {
        let http = self.http()?;
        let session = Session::read(credential)?;
        if session.expires_at <= Utc::now().timestamp() + 120
            || !self
                .verify_subject(session.access_token, session.subject)
                .await?
        {
            return Ok(self.expired());
        }
        let response = http
            .json(
                http.client
                    .get(BILLING)
                    .query(&[("format", "credits")])
                    .bearer_auth(session.access_token)
                    .header("x-xai-token-auth", "xai-grok-cli")
                    .header("x-authenticateresponse", "authenticate-response")
                    .header("x-grok-client-version", "1.0.46")
                    .header("x-userid", session.subject),
            )
            .await?;
        if response.status == StatusCode::UNAUTHORIZED {
            return Ok(self.expired());
        }
        let current = if response.status == StatusCode::NOT_FOUND {
            None
        } else {
            weekly(&response.success()?["config"])
        };
        let window = match current {
            Some(window) => window,
            None => {
                let response = http
                    .json(http.client.get(BILLING).bearer_auth(session.access_token))
                    .await?;
                if response.status == StatusCode::UNAUTHORIZED {
                    return Ok(self.expired());
                }
                legacy_month(&response.success()?["config"])
            }
        };
        let mut snapshot = empty_snapshot(self);
        let percent = window.as_ref().and_then(|window| window.used);
        snapshot.windows.extend(window);
        match percent {
            Some(percent) => {
                snapshot.fidelity = Fidelity::Estimated;
                snapshot.status = if percent >= 100.0 {
                    HealthStatus::Exhausted
                } else {
                    HealthStatus::Ok
                };
            }
            None => snapshot.last_error = Some("Grok 未返回可验证的用量比例".into()),
        }
        Ok(snapshot)
    }

    async fn renew(&self, credential: &Credential) -> Result<Credential> {
        let http = self.http()?;
        let session = Session::read(credential)?;
        let payload = http
            .json(http.client.post(TOKEN).form(&[
                ("grant_type", "refresh_token"),
                ("client_id", session.client_id),
                ("refresh_token", session.refresh_token),
            ]))
            .await?
            .success()?;
        let token_type = payload.get("token_type").and_then(Value::as_str);
        if !token_type.is_some_and(|value| value.eq_ignore_ascii_case("Bearer")) {
            bail!("Grok 续期令牌类型无效");
        }
        let access = payload["access_token"]
            .as_str()
            .filter(|value| opaque(value, 32_768))
            .ok_or_else(|| anyhow!("Grok 续期响应缺少有效令牌"))?;
        let refresh = match payload.get("refresh_token") {
            None => session.refresh_token,
            Some(value) => value
                .as_str()
                .filter(|value| opaque(value, 32_768))
                .ok_or_else(|| anyhow!("Grok 续期响应的轮换令牌无效"))?,
        };
        let ttl = payload["expires_in"]
            .as_i64()
            .filter(|value| (1..=2_678_400).contains(value))
            .ok_or_else(|| anyhow!("Grok 续期响应的有效期无效"))?;
        if !self.verify_subject(access, session.subject).await? {
            bail!("Grok 续期后的授权未通过身份校验");
        }
        let mut updated = credential.clone();
        updated.data["access_token"] = json!(access);
        updated.data["refresh_token"] = json!(refresh);
        updated.data["expires_at"] = json!(Utc::now().timestamp() + ttl);
        Ok(updated)
    }
}

#[async_trait]
impl Provider for Grok {
    fn id(&self) -> &'static str {
        "grok_subscription"
    }
    fn display_name(&self) -> &'static str {
        "Grok 订阅"
    }
    fn brand(&self) -> Brand {
        Brand::Xai
    }
    fn billing_mode(&self) -> BillingMode {
        BillingMode::Subscription
    }
    fn detail_url(&self) -> Option<&'static str> {
        Some("https://grok.com/dashboard")
    }
    fn card_config(&self) -> presentation::CardConfig {
        subscription_config(self)
    }
    fn enabled(&self) -> bool {
        false
    }
    fn auth_spec(&self) -> AuthSpec {
        AuthSpec::ApiKey {
            fields: Vec::new(),
            hint: "Grok 订阅授权入口尚未开放。",
        }
    }
    async fn fetch(&self, credential: &Credential) -> Result<ProviderSnapshot> {
        self.read(credential).await
    }
    async fn refresh(&self, credential: &Credential) -> Result<Option<Credential>> {
        self.renew(credential).await.map(Some)
    }
}
