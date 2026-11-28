use super::*;
use crate::core::providers::s3a::http::Http;
use serde_json::json;
use std::collections::HashSet;

const USERINFO: &str = "https://openidconnect.googleapis.com/v1/userinfo";
const QUOTA: &str = "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary";

#[derive(Default)]
pub(crate) struct Antigravity {
    pub(super) http: Option<Http>,
}

fn project_id(project: &str) -> bool {
    (6..=30).contains(&project.len())
        && project
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_lowercase)
        && project
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        && project
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn period_label(bucket: &Value) -> Option<(&'static str, i64)> {
    let window = bucket["window"].as_str()?.to_ascii_lowercase();
    match window.as_str() {
        "5h" | "five_hour" | "five_hours" => Some(("5 小时", 18_000)),
        "weekly" | "week" => Some(("每周", 604_800)),
        _ => None,
    }
}

fn bucket_used(bucket: &Value) -> Option<f64> {
    let amounts = [&bucket["remaining"], bucket]
        .into_iter()
        .flat_map(|object| {
            ["remainingFraction", "remainingPercentage"]
                .into_iter()
                .filter_map(|field| object.get(field))
        });
    Amount::agreed(amounts).ok()??.fraction_used_percent()
}

fn bucket_label(group: &str, bucket: &Value, labels: &mut HashSet<String>) -> (String, i64) {
    let (period, length) = period_label(bucket).unwrap_or(("未知周期", 0));
    let display =
        display_label(&bucket["displayName"], 40).filter(|name| *name != group && *name != period);
    let title = match (display, length) {
        (Some(name), 0) => format!("{name} · {group}"),
        (Some(name), _) => format!("{name} · {period} · {group}"),
        (None, _) => format!("{group} · {period}"),
    };
    // Keep distinct buckets even if the service supplies the same human name.
    // The occurrence number keeps opaque bucket IDs out of the UI.
    let mut label = title.clone();
    let mut occurrence = 2;
    while !labels.insert(label.clone()) {
        label = format!("桶 {occurrence} · {title}");
        occurrence += 1;
    }
    (label, length)
}

impl Antigravity {
    pub(super) fn snapshot(
        &self,
        response: &Value,
        project: &str,
        credential: &Value,
    ) -> Result<ProviderSnapshot> {
        if response
            .get("project")
            .is_some_and(|result| result.as_str() != Some(project))
        {
            bail!("Antigravity 返回的配额未绑定所选项目");
        }
        let mut windows = Vec::new();
        let mut identities = HashSet::new();
        let mut labels = HashSet::new();
        if let Some(groups) = response["groups"].as_array() {
            if groups.len() > 32 {
                bail!("Antigravity 返回的配额组过多");
            }
            for group in groups {
                let Some(group_name) = display_label(&group["displayName"], 54) else {
                    continue;
                };
                let Some(buckets) = group["buckets"].as_array() else {
                    continue;
                };
                if identities.len() + buckets.len() > 128 {
                    bail!("Antigravity 返回的配额桶过多");
                }
                for bucket in buckets {
                    let bucket_id = field(bucket, "bucketId", 96)?;
                    if !identities.insert(bucket_id) {
                        bail!("Antigravity 返回重复的配额桶");
                    }
                    let (label, length) = bucket_label(group_name, bucket, &mut labels);
                    let used = bucket_used(bucket);
                    windows.extend(period_window(
                        WindowPeriod::Custom(length),
                        &label,
                        used,
                        reset_time(&bucket["resetTime"]),
                    ));
                }
            }
        }
        let mut snapshot = window_snapshot(self, windows, None);
        // The group windows represent different pools. A plan badge can be
        // supplied by a previously verified binding, never inferred from quota.
        snapshot.plan_name = match credential["verified_plan"].as_str() {
            Some("Google AI Pro") => Some("Google AI Pro".into()),
            Some("Google AI Ultra") => Some("Google AI Ultra".into()),
            Some("Gemini Enterprise") => Some("Gemini Enterprise".into()),
            _ => None,
        };
        Ok(snapshot)
    }
}

#[async_trait]
impl Provider for Antigravity {
    fn id(&self) -> &'static str {
        "antigravity"
    }
    fn display_name(&self) -> &'static str {
        "Antigravity"
    }
    fn brand(&self) -> Brand {
        Brand::Antigravity
    }
    fn billing_mode(&self) -> BillingMode {
        BillingMode::Subscription
    }
    fn detail_url(&self) -> Option<&'static str> {
        Some("https://antigravity.google/docs/plans")
    }
    fn enabled(&self) -> bool {
        false
    }
    fn auth_spec(&self) -> AuthSpec {
        AuthSpec::ApiKey {
            fields: Vec::new(),
            hint: "Antigravity 项目授权入口尚未开放。",
        }
    }
    fn card_config(&self) -> presentation::CardConfig {
        let mut config = subscription_config(self);
        config.primary_window = presentation::PrimaryWindowSelection::HighestNonCustom;
        config
    }
    fn plan_tier(&self, name: &str) -> Option<u8> {
        match name {
            "Google AI Pro" => Some(2),
            "Google AI Ultra" => Some(5),
            _ => None,
        }
    }

    async fn fetch(&self, credential: &Credential) -> Result<ProviderSnapshot> {
        let http = self
            .http
            .as_ref()
            .ok_or_else(|| anyhow!("Antigravity 额度入口尚未开放"))?;
        let binding = &credential.data;
        let token = field(binding, "access_token", 32768)?;
        let subject = field(binding, "subject", 256)?;
        let project = field(binding, "verified_project_id", 30)?;
        if !project_id(project) {
            bail!("Antigravity 项目 ID 格式无效");
        }
        let profile = http
            .json(http.client.get(USERINFO).bearer_auth(token))
            .await?;
        if let Some(failure) = access_failure(self, profile.status) {
            return Ok(failure);
        }
        if profile.success()?.get("sub").and_then(Value::as_str) != Some(subject) {
            bail!("Antigravity 账户与已绑定的 Google 身份不匹配");
        }
        let response = http
            .json(
                http.client
                    .post(QUOTA)
                    .bearer_auth(token)
                    .json(&json!({"project":project})),
            )
            .await?;
        if let Some(failure) = access_failure(self, response.status) {
            return Ok(failure);
        }
        self.snapshot(&response.success()?, project, binding)
    }
}
