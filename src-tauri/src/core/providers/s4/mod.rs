//! Read-only billing and allowance adapters. The registry uses disabled
//! instances without a transport until each live-account gate is cleared.

pub(crate) mod copilot;
pub(crate) mod ollama;
pub(crate) mod qoder;
pub(crate) mod subscriptions;

#[cfg(test)]
pub(crate) mod tests;

use super::{
    s3a::{empty_snapshot, http::Http, period_window, subscription_config},
    s3b::{access_failure, display_label, field, window_snapshot, Amount},
    *,
};
use anyhow::{anyhow, bail, Result};
use chrono::DateTime;
use serde_json::Value;

fn transport(http: Option<&Http>) -> Result<&Http> {
    http.ok_or_else(|| anyhow!("此用量来源尚未开放，需完成真实账号验证"))
}

fn required(key: &'static str, label: &'static str, secret: bool) -> AuthField {
    AuthField {
        key,
        label,
        placeholder: "",
        secret,
        required: true,
        options: None,
    }
}

fn instant(value: &Value) -> Option<i64> {
    let time = DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()?
        .timestamp();
    (time > 0).then_some(time)
}

fn detail(
    label: impl Into<String>,
    amount: Amount,
    expires_at: Option<i64>,
) -> Option<CreditAmount> {
    Some(CreditAmount {
        label: label.into(),
        amount: Some(amount.exact()?),
        expires_at,
    })
}

fn measured_windows(
    provider: &dyn Provider,
    windows: Vec<QuotaWindow>,
    exact: bool,
) -> ProviderSnapshot {
    let percent = windows
        .iter()
        .filter_map(|window| window.used)
        .max_by(f64::total_cmp);
    let mut snapshot = window_snapshot(provider, windows, percent);
    if percent.is_some() && exact {
        snapshot.fidelity = Fidelity::Exact;
    }
    if percent == Some(100.0) {
        snapshot.status = HealthStatus::Exhausted;
    }
    snapshot
}

fn validate_window_snapshot(snapshot: ProviderSnapshot) -> Result<()> {
    if snapshot.windows.iter().any(|window| window.used.is_some()) {
        return Ok(());
    }
    bail!(
        "{}",
        snapshot
            .last_error
            .as_deref()
            .unwrap_or("未返回可验证的套餐额度")
    );
}

fn exact_usd(mut card: presentation::AccountCardModel) -> presentation::AccountCardModel {
    if card.primary.exact_decimal.is_some() {
        card.primary.unit = Some(QuotaUnit::Currency("USD".into()));
    }
    for item in &mut card.items {
        if let presentation::CardItem::Balance {
            unit,
            exact_decimal: Some(_),
            ..
        } = item
        {
            *unit = QuotaUnit::Currency("USD".into());
        }
    }
    card
}
