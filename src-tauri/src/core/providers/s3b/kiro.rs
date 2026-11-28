use super::*;
use crate::core::providers::s3a::http::Http;
use serde_json::json;

#[derive(Default)]
pub(crate) struct Kiro {
    pub(super) http: Option<Http>,
}

// The reference CLI sometimes falls back to a public service profile for
// Builder ID. It is not the user's profile and cannot bind a TokenMeter slot.
const SERVICE_PROFILE: &str = "arn:aws:codewhisperer:us-east-1:638616132270:profile/AAAACCCCXXXX";

fn region(arn: &str) -> Option<&'static str> {
    let fields: Vec<&str> = arn.split(':').collect();
    let ["arn", "aws", "codewhisperer", region, account, profile] = fields.as_slice() else {
        return None;
    };
    if arn == SERVICE_PROFILE || account.len() != 12 || !account.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let id = profile.strip_prefix("profile/")?;
    if !(1..=96).contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    match *region {
        "us-east-1" => Some("us-east-1"),
        "eu-central-1" => Some("eu-central-1"),
        _ => None,
    }
}

fn credit(row: &Value, exact: &str, fallback: &str) -> Option<Amount> {
    // If the precise field is present but malformed, the rounded field is
    // not evidence that the inconsistent response is valid.
    Amount::read(row.get(exact).unwrap_or(&row[fallback]))
}

fn epoch_reset(value: &Value) -> Option<i64> {
    if let Some((seconds, fraction, _)) = Amount::read(value).and_then(|amount| amount.parts()) {
        if (1_000_000_000..10_000_000_000).contains(&seconds) {
            // AWS JSON represents this timestamp in seconds as a double.
            // Project to whole seconds only after the exact magnitude check.
            return i64::try_from(seconds).ok();
        }
        if fraction == 0 && (1_000_000_000_000..=253_402_300_799_999).contains(&seconds) {
            return i64::try_from(seconds / 1000).ok();
        }
    }
    reset_time(value)
}

fn pool_amounts(row: &Value) -> (Option<Amount>, Option<Amount>) {
    (
        credit(row, "currentUsageWithPrecision", "currentUsage"),
        credit(row, "usageLimitWithPrecision", "usageLimit"),
    )
}

fn measured_pool(used: Option<Amount>, limit: Option<Amount>) -> Option<(Amount, f64)> {
    limit?.remaining_and_used_percent(&used?)
}

impl Kiro {
    pub(super) fn snapshot(
        &self,
        response: &Value,
        profile: &str,
        account: &str,
    ) -> Result<ProviderSnapshot> {
        if response["userInfo"]["userId"].as_str() != Some(account)
            || response
                .get("profileArn")
                .is_some_and(|value| value.as_str() != Some(profile))
        {
            bail!("Kiro 返回的账户或订阅资料与所选范围不匹配");
        }
        let rows = response["usageBreakdownList"]
            .as_array()
            .ok_or_else(|| anyhow!("Kiro 未返回额度清单"))?;
        let mut selected = None;
        for unit in ["AGENTIC_REQUEST", "CREDIT"] {
            let mut candidates = rows
                .iter()
                .filter(|row| row["resourceType"].as_str() == Some(unit));
            selected = candidates.next();
            if candidates.next().is_some() {
                bail!("Kiro 返回重复的套餐额度池");
            }
            if selected.is_some() {
                break;
            }
        }
        let selected = selected.ok_or_else(|| anyhow!("Kiro 返回未知的额度单位"))?;
        let (used, limit) = pool_amounts(selected);
        let primary = measured_pool(used, limit);
        let (trial_used, trial_limit) = pool_amounts(&selected["freeTrialInfo"]);
        let trial = measured_pool(trial_used, trial_limit);
        let detail = |label: &str, amount: Amount| {
            Some(CreditAmount {
                label: label.into(),
                amount: Some(amount.exact()?),
                expires_at: None,
            })
        };
        let reset = epoch_reset(&response["nextDateReset"]);
        let main_percent = primary.map(|(_, percent)| percent);
        let mut windows = Vec::new();
        windows.extend(period_window(
            WindowPeriod::Month,
            "Kiro 本期额度",
            main_percent,
            reset,
        ));
        windows.extend(trial.and_then(|(_, percent)| {
            period_window(WindowPeriod::Custom(0), "独立试用池", Some(percent), None)
        }));
        let mut snapshot = window_snapshot(self, windows, main_percent);
        let details: Vec<_> = [
            used.and_then(|amount| detail("本期已用", amount)),
            limit.and_then(|amount| detail("服务端额度上限", amount)),
            trial.and_then(|(amount, _)| detail("独立试用池剩余", amount)),
        ]
        .into_iter()
        .flatten()
        .collect();
        let primary = primary.and_then(|(amount, _)| detail("服务端额度池剩余", amount));
        if primary.is_some() || !details.is_empty() {
            snapshot.credits = Some(CreditBalance { primary, details });
        }
        if main_percent.is_some_and(|percent| percent >= 100.0)
            && response["overageConfiguration"]["overageStatus"].as_str() == Some("DISABLED")
        {
            snapshot.status = HealthStatus::Exhausted;
        }
        // Only confirmed names become plan badges; missing labels stay unknown.
        snapshot.plan_name = match response["subscriptionInfo"]["subscriptionTitle"].as_str() {
            Some("Kiro Free") => Some("Free".into()),
            Some("Kiro Pro") => Some("Pro".into()),
            Some("Kiro Pro+") => Some("Pro+".into()),
            Some("Kiro Pro Max") => Some("Pro Max".into()),
            Some("Kiro Power") => Some("Power".into()),
            _ => None,
        };
        Ok(snapshot)
    }
}

#[async_trait]
impl Provider for Kiro {
    fn id(&self) -> &'static str {
        "kiro_subscription"
    }
    fn display_name(&self) -> &'static str {
        "Kiro"
    }
    fn brand(&self) -> Brand {
        Brand::Kiro
    }
    fn billing_mode(&self) -> BillingMode {
        BillingMode::Subscription
    }
    fn detail_url(&self) -> Option<&'static str> {
        Some("https://kiro.dev/docs/billing/")
    }
    fn enabled(&self) -> bool {
        false
    }
    fn card_config(&self) -> presentation::CardConfig {
        let mut config = subscription_config(self);
        config.primary_window = presentation::PrimaryWindowSelection::HighestNonCustom;
        config
    }
    fn auth_spec(&self) -> AuthSpec {
        AuthSpec::ApiKey {
            fields: Vec::new(),
            hint: "Kiro 账户授权入口尚未开放。",
        }
    }
    fn plan_tier(&self, name: &str) -> Option<u8> {
        match name {
            "Free" => Some(0),
            "Pro" => Some(2),
            "Pro+" => Some(4),
            "Pro Max" | "Power" => Some(5),
            _ => None,
        }
    }

    async fn fetch(&self, credential: &Credential) -> Result<ProviderSnapshot> {
        let http = self
            .http
            .as_ref()
            .ok_or_else(|| anyhow!("Kiro 额度入口尚未开放"))?;
        let data = &credential.data;
        let profile = field(data, "profile_arn", 256)?;
        let bearer = field(data, "access_token", 32768)?;
        let account = field(data, "account_id", 256)?;
        let api_region =
            region(profile).ok_or_else(|| anyhow!("Kiro 订阅使用了未验证的 profile 区域"))?;
        match data["auth_method"].as_str() {
            Some("social") if api_region == "us-east-1" => {}
            Some("iam_identity_center")
                if matches!(
                    data["issuer_region"].as_str(),
                    Some("us-east-1" | "eu-central-1")
                ) => {}
            _ => bail!("Kiro 登录方式和订阅所在区域不匹配"),
        }
        // Region follows the bound service profile, never an SSO-region fallback.
        let host = match api_region {
            "us-east-1" => "https://management.us-east-1.kiro.dev/",
            "eu-central-1" => "https://management.eu-central-1.kiro.dev/",
            _ => bail!("Kiro 订阅区域尚未开放"),
        };
        let response = http
            .json(
                http.client
                    .post(host)
                    .bearer_auth(bearer)
                    .header("x-amz-target", "AmazonCodeWhispererService.GetUsageLimits")
                    .header("x-amzn-codewhisperer-optout", "true")
                    .query(&[
                        ("origin", "AI_EDITOR"),
                        ("isEmailRequired", "true"),
                        ("profileArn", profile),
                    ])
                    .header("content-type", "application/x-amz-json-1.0")
                    .json(
                        &json!({"origin":"AI_EDITOR","isEmailRequired":true,"profileArn":profile}),
                    ),
            )
            .await?;
        if let Some(failure) = access_failure(self, response.status) {
            return Ok(failure);
        }
        self.snapshot(&response.success()?, profile, account)
    }
}
