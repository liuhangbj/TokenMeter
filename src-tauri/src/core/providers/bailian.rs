//! Bailian subscription quotas, based on the official CLI console usage commands.
//! Authentication is gated pending vendor identity and renewal evidence.
//! Tests exercise synthetic quota responses only.

mod gateway;
#[cfg(test)]
pub(crate) mod synthetic;
mod usage;

use super::{presentation::PrimaryWindowSelection, *};
use anyhow::{bail, Result};
use chrono::Utc;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Scope {
    CodingChina,
    CodingInternational,
    TokenPersonalChina,
}

pub(crate) struct BailianProvider(pub(crate) Scope);

impl Scope {
    fn token_plan(self) -> bool {
        self == Self::TokenPersonalChina
    }
}

impl BailianProvider {
    fn snapshot(&self, payload: Option<&Value>) -> Result<ProviderSnapshot> {
        let (plan_name, windows, partial) = match payload {
            Some(payload) if self.0.token_plan() => usage::token(payload)?,
            Some(payload) => usage::coding(payload)?,
            None => (None, Vec::new(), true),
        };
        let primary = if self.0.token_plan() {
            windows
                .iter()
                .filter_map(|window| window.used)
                .max_by(f64::total_cmp)
        } else {
            windows.iter().rev().find_map(|window| window.used)
        };
        let (status, last_error) = match (payload, primary) {
            (None, _) => (
                HealthStatus::AuthExpired,
                Some("百炼控制台会话已过期，请重新授权".into()),
            ),
            (Some(_), None) => (
                HealthStatus::Degraded,
                Some("百炼未返回可验证的套餐额度".into()),
            ),
            (_, Some(percent)) if percent >= 100.0 => (HealthStatus::Exhausted, None),
            _ => (HealthStatus::Ok, None),
        };
        Ok(ProviderSnapshot {
            account_id: String::new(),
            account_label: None,
            provider_id: self.id().into(),
            display_name: self.display_name().into(),
            plan_name,
            billing: self.billing_mode(),
            balance: None,
            credits: None,
            windows,
            fidelity: if partial {
                Fidelity::Partial
            } else {
                Fidelity::Exact
            },
            status,
            fetched_at: Utc::now().timestamp(),
            last_error,
        })
    }
}

#[async_trait]
impl Provider for BailianProvider {
    fn id(&self) -> &'static str {
        match self.0 {
            Scope::CodingChina => "bailian_coding_plan_cn",
            Scope::CodingInternational => "bailian_coding_plan_intl",
            Scope::TokenPersonalChina => "bailian_token_plan_personal_cn",
        }
    }

    fn display_name(&self) -> &'static str {
        match self.0 {
            Scope::CodingChina => "百炼 Coding Plan（中国站）",
            Scope::CodingInternational => "百炼 Coding Plan（国际站）",
            Scope::TokenPersonalChina => "百炼 Token Plan（中国站个人版）",
        }
    }

    fn brand(&self) -> Brand {
        Brand::Bailian
    }
    fn billing_mode(&self) -> BillingMode {
        BillingMode::Subscription
    }

    fn detail_url(&self) -> Option<&'static str> {
        Some(match self.0 {
            Scope::CodingChina => "https://bailian.console.aliyun.com",
            Scope::CodingInternational => "https://modelstudio.console.alibabacloud.com",
            Scope::TokenPersonalChina => "https://bailian.console.aliyun.com",
        })
    }

    fn card_config(&self) -> presentation::CardConfig {
        let mut config = presentation::CardConfig::for_billing(self.billing_mode());
        config.detail_url = self.detail_url();
        config.show_partial_quota_windows = true;
        if self.0.token_plan() {
            config.primary_window = PrimaryWindowSelection::MostUsed;
        }
        config
    }

    fn plan_tier(&self, name: &str) -> Option<u8> {
        match (self.0, name) {
            (Scope::CodingChina | Scope::CodingInternational, "Lite") => Some(1),
            (Scope::CodingChina | Scope::CodingInternational, "Pro") => Some(3),
            _ => None,
        }
    }

    fn auth_spec(&self) -> AuthSpec {
        AuthSpec::ApiKey {
            fields: Vec::new(),
            hint: "百炼控制台额度查询暂未开放。",
        }
    }

    fn enabled(&self) -> bool {
        false
    }

    async fn fetch(&self, _credential: &Credential) -> Result<ProviderSnapshot> {
        bail!("百炼额度入口尚未完成真实控制台认证验收");
    }
}
