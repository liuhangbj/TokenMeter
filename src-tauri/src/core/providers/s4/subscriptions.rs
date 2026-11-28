use super::*;
use crate::core::providers::s3a::reset_time;
use reqwest::StatusCode;

const GO_USAGE: CredentialReadScope = CredentialReadScope {
    endpoint: "https://opencode.ai/inference/go/v1/usage",
    resource: "go_subscription_usage",
};
const CLINE_IDENTITY: &str = "https://api.cline.bot/api/v1/users/me";
const CLINE_USAGE: &str = "https://api.cline.bot/api/v1/users/me/plan/usage-limits";

fn cline_reset_time(value: &Value) -> Option<i64> {
    if let Some(time) = reset_time(value) {
        return Some(time);
    }
    let amount = match value {
        Value::String(text) => {
            let text = text.trim();
            let unsigned = text.strip_prefix('+').unwrap_or(text);
            if unsigned.len() > 256 || unsigned.contains(['e', 'E']) {
                return None;
            }
            Amount::read(&Value::String(unsigned.trim_start_matches('0').into()))
        }
        Value::Number(_) => Amount::read(value),
        _ => None,
    }?;
    // Check the original magnitude against the existing epoch bounds before
    // projecting either unit to the card's whole seconds.
    let seconds = amount
        .floor_in_range(1_000_000_000..=9_999_999_999)
        .or_else(|| {
            amount
                .floor_in_range(1_000_000_000_000..=253_402_300_799_999)
                .map(|milliseconds| milliseconds / 1_000)
        })?;
    i64::try_from(seconds).ok()
}

#[derive(Clone, Copy)]
pub(super) enum Plan {
    Cline,
    Go,
}

pub(crate) struct Subscription {
    pub(super) http: Option<Http>,
    pub(super) plan: Plan,
}

impl Subscription {
    pub(crate) fn cline() -> Self {
        Self {
            http: None,
            plan: Plan::Cline,
        }
    }
    pub(crate) fn go() -> Self {
        Self {
            http: None,
            plan: Plan::Go,
        }
    }

    pub(super) fn read_go(&self, payload: &Value) -> ProviderSnapshot {
        let windows = [
            (WindowPeriod::Hours5, "5 小时", "rolling"),
            (WindowPeriod::Week, "每周", "weekly"),
            (WindowPeriod::Month, "每月", "monthly"),
        ]
        .into_iter()
        .filter_map(|(period, label, key)| {
            let meter = &payload["usage"][key];
            let percent =
                Amount::read(&meter["percent"]).and_then(|amount| amount.whole_in_range(100));
            let confirmed = match (meter["status"].as_str(), percent) {
                (Some("ok"), Some(value)) if value < 100.0 => Some(value),
                (Some("rate-limited"), Some(100.0)) => Some(100.0),
                _ => None,
            };
            period_window(period, label, confirmed, instant(&meter["resetsAt"]))
        })
        .collect();
        measured_windows(self, windows, true)
    }

    pub(super) fn read_cline(&self, payload: &Value) -> Result<ProviderSnapshot> {
        let data = match payload.get("data") {
            Some(Value::Null) => return Ok(measured_windows(self, vec![], false)),
            Some(data) if data.is_object() => data,
            Some(_) => bail!("ClinePass 套餐响应格式无效"),
            None => payload,
        };
        let Some(limits) = data["limits"].as_array() else {
            return Ok(measured_windows(self, vec![], false));
        };
        if limits.len() > 16 {
            bail!("ClinePass 返回的额度窗口过多");
        }
        let mut windows = Vec::new();
        for (period, label, key) in [
            (WindowPeriod::Hours5, "5 小时", "five_hour"),
            (WindowPeriod::Week, "每周", "weekly"),
            (WindowPeriod::Month, "每月", "monthly"),
        ] {
            let matches = limits
                .iter()
                .filter(|row| row["type"].as_str() == Some(key));
            let percent = matches
                .clone()
                .map(|row| Amount::read(&row["percentUsed"]))
                .reduce(|left, right| if left == right { left } else { None })
                .flatten()
                .and_then(|amount| amount.in_range(100));
            let reset = matches
                .filter_map(|row| cline_reset_time(&row["resetsAt"]))
                .map(Some)
                .reduce(|left, right| if left == right { left } else { None })
                .flatten();
            windows.extend(period_window(period, label, percent, reset));
        }
        Ok(measured_windows(self, windows, false))
    }
}

#[async_trait]
impl Provider for Subscription {
    fn id(&self) -> &'static str {
        match self.plan {
            Plan::Cline => "cline_pass",
            Plan::Go => "opencode_go",
        }
    }
    fn display_name(&self) -> &'static str {
        match self.plan {
            Plan::Cline => "ClinePass",
            Plan::Go => "OpenCode Go",
        }
    }
    fn brand(&self) -> Brand {
        match self.plan {
            Plan::Cline => Brand::Cline,
            Plan::Go => Brand::OpenCode,
        }
    }
    fn billing_mode(&self) -> BillingMode {
        BillingMode::Subscription
    }
    fn detail_url(&self) -> Option<&'static str> {
        Some(match self.plan {
            Plan::Cline => "https://app.cline.bot/dashboard/subscription",
            Plan::Go => "https://opencode.ai/docs/console/go/#usage-limits",
        })
    }
    fn enabled(&self) -> bool {
        false
    }
    fn credential_read_scope(&self) -> Option<CredentialReadScope> {
        matches!(self.plan, Plan::Go).then_some(GO_USAGE)
    }
    fn auth_spec(&self) -> AuthSpec {
        let mut fields = vec![required("read_key", "已有 API Key", true)];
        if matches!(self.plan, Plan::Cline) {
            fields.push(required("user_id", "Cline 账号 ID", false));
        }
        AuthSpec::ApiKey {
            fields,
            hint: match self.plan {
                Plan::Go => "验证此凭证能否查询额度。凭证查询范围 · 账号和共享池未核实。",
                Plan::Cline => "使用已存在的服务凭证。此入口仍待真实账号验证。",
            },
        }
    }
    fn card_config(&self) -> presentation::CardConfig {
        let mut config = subscription_config(self);
        config.primary_window = presentation::PrimaryWindowSelection::MostUsed;
        config.query_scope = self
            .credential_read_scope()
            .map(|_| presentation::QueryScope::Credential);
        config
    }
    async fn validate_key(&self, credential: &Credential) -> Result<()> {
        validate_window_snapshot(self.fetch(credential).await?)
    }
    async fn fetch(&self, credential: &Credential) -> Result<ProviderSnapshot> {
        let http = transport(self.http.as_ref())?;
        let (key, endpoint) = match self.plan {
            Plan::Go => (GO_USAGE.key(credential)?, GO_USAGE.endpoint),
            Plan::Cline => {
                let key = field(&credential.data, "read_key", 4096)?;
                let expected = field(&credential.data, "user_id", 128)?;
                if key.contains(':') {
                    bail!("ClinePass 此入口仅接受 API Key");
                }
                let identity = http
                    .json(http.client.get(CLINE_IDENTITY).bearer_auth(key))
                    .await?;
                if let Some(failure) = access_failure(self, identity.status) {
                    return Ok(failure);
                }
                let identity = identity.success()?;
                if identity["data"]["id"].as_str() != Some(expected) {
                    bail!("ClinePass 返回的账号与所选账号不匹配");
                }
                (key, CLINE_USAGE)
            }
        };
        let reply = http
            .json(http.client.get(endpoint).bearer_auth(key))
            .await?;
        if let Some(failure) = access_failure(self, reply.status) {
            return Ok(failure);
        }
        if matches!(self.plan, Plan::Cline) && reply.status == StatusCode::NOT_FOUND {
            return Ok(measured_windows(self, vec![], false));
        }
        let payload = reply.success()?;
        match self.plan {
            Plan::Cline => self.read_cline(&payload),
            Plan::Go => Ok(self.read_go(&payload)),
        }
    }
}
