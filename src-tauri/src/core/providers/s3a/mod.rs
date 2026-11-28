//! S3a read-only adapters. The provider registry keeps all three production
//! entry points closed pending independent review and authorized samples.

pub(crate) mod grok;
pub(super) mod http;
pub(crate) mod muse;
#[cfg(test)]
pub(crate) mod tests;
pub(crate) mod xai_api;

use super::*;
use chrono::{DateTime, Utc};

fn time_ms(value: &serde_json::Value) -> Option<i64> {
    let ms = value.as_i64()?;
    (1_000_000_000_000..=253_402_300_799_999)
        .contains(&ms)
        .then_some(ms / 1000)
}

pub(super) fn reset_time(value: &serde_json::Value) -> Option<i64> {
    let epoch = match value.as_str() {
        Some(text) => match text.parse::<i64>() {
            Ok(epoch) => epoch,
            Err(_) => {
                return DateTime::parse_from_rfc3339(text)
                    .ok()
                    .map(|time| time.timestamp())
                    .filter(|seconds| *seconds > 0)
            }
        },
        None => value.as_i64()?,
    };
    if (1_000_000_000..=9_999_999_999).contains(&epoch) {
        Some(epoch)
    } else {
        time_ms(&serde_json::Value::from(epoch))
    }
}

pub(super) fn period_window(
    period: WindowPeriod,
    label: &str,
    used: Option<f64>,
    reset_at: Option<i64>,
) -> Option<QuotaWindow> {
    (used.is_some() || reset_at.is_some()).then(|| QuotaWindow {
        period,
        label: label.into(),
        used,
        used_raw: None,
        limit: used.map(|_| 100.0),
        remaining: None,
        unit: QuotaUnit::Percent,
        reset_at,
    })
}

pub(super) fn empty_snapshot(provider: &dyn Provider) -> ProviderSnapshot {
    ProviderSnapshot {
        account_id: String::new(),
        account_label: None,
        provider_id: provider.id().into(),
        display_name: provider.display_name().into(),
        plan_name: None,
        billing: provider.billing_mode(),
        balance: None,
        credits: None,
        windows: Vec::new(),
        fidelity: Fidelity::Partial,
        status: HealthStatus::Degraded,
        fetched_at: Utc::now().timestamp(),
        last_error: None,
    }
}

pub(super) fn subscription_config(provider: &dyn Provider) -> presentation::CardConfig {
    let mut config = presentation::CardConfig::for_billing(BillingMode::Subscription);
    config.detail_url = provider.detail_url();
    config.show_partial_quota_windows = true;
    config
}

pub(super) fn opaque(value: &str, limit: usize) -> bool {
    !value.is_empty() && value.len() <= limit && value.bytes().all(|b| b.is_ascii_graphic())
}
