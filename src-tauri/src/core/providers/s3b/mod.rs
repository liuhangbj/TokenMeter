//! Gated S3b readers. Requests can be exercised with explicit loopback transports;
//! no registered instance opens a network connection or reads local credentials.

pub(crate) mod antigravity;
pub(crate) mod cursor;
pub(crate) mod kiro;
#[cfg(test)]
pub(crate) mod tests;

use super::s3a::{empty_snapshot, opaque, period_window, reset_time, subscription_config};
use super::*;
use anyhow::{anyhow, bail, Result};
use reqwest::StatusCode;
use serde_json::Value;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Amount {
    // The integer and fractional digit groups are independently bounded.
    // Their canonical decimal can fit the card even when the combined
    // coefficient is too wide for checked arithmetic.
    whole: u128,
    fraction: u128,
    scale: u32,
}

impl Amount {
    pub(super) fn read(value: &Value) -> Option<Self> {
        let text = match value {
            Value::Number(number) => number.as_str(),
            Value::String(text) => text,
            _ => return None,
        };
        // Normalize the wire spelling before applying the numeric and display
        // bounds. Neither trailing zeros nor valid exponents change the amount.
        if text.len() > 256 {
            return None;
        }
        let (mantissa, exponent) = match text.split_once(['e', 'E']) {
            Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
            None => (text, 0),
        };
        if !(-256..=256).contains(&exponent) {
            return None;
        }
        let (whole, frac) = match mantissa.split_once('.') {
            Some((whole, frac)) if !frac.is_empty() => (whole, frac),
            Some(_) => return None,
            None => (mantissa, ""),
        };
        if whole.is_empty()
            || (whole.len() > 1 && whole.starts_with('0'))
            || !whole
                .bytes()
                .chain(frac.bytes())
                .all(|digit| digit.is_ascii_digit())
        {
            return None;
        }
        let digits = format!("{whole}{frac}");
        let significant = digits.trim_start_matches('0');
        if significant.is_empty() {
            return Some(Self {
                whole: 0,
                fraction: 0,
                scale: 0,
            });
        }
        let compact = significant.trim_end_matches('0');
        let scale = frac.len() as i32 - exponent - (significant.len() - compact.len()) as i32;
        if scale > 38 || compact.len() as i32 - scale > 21 {
            return None;
        }
        if scale <= 0 {
            let whole = compact
                .parse::<u128>()
                .ok()?
                .checked_mul(10_u128.checked_pow(scale.unsigned_abs())?)?;
            return Some(Self {
                whole,
                fraction: 0,
                scale: 0,
            });
        }
        let (whole, fraction) = compact.split_at(compact.len().saturating_sub(scale as usize));
        Some(Self {
            whole: if whole.is_empty() {
                0
            } else {
                whole.parse().ok()?
            },
            fraction: fraction.parse().ok()?,
            scale: scale as u32,
        })
    }

    /// Multiple wire names for one quantity must agree as exact decimals.
    fn agreed<'a>(values: impl IntoIterator<Item = &'a Value>) -> Result<Option<Self>, ()> {
        let mut matched = None;
        for value in values.into_iter().filter(|value| !value.is_null()) {
            let amount = Self::read(value).ok_or(())?;
            if matched
                .replace(amount)
                .is_some_and(|previous| previous != amount)
            {
                return Err(());
            }
        }
        Ok(matched)
    }

    pub(super) fn exact(&self) -> Option<ExactDecimal> {
        let value = if self.scale == 0 {
            self.whole.to_string()
        } else {
            format!(
                "{}.{:0width$}",
                self.whole,
                self.fraction,
                width = self.scale as usize
            )
        };
        ExactDecimal::try_from(value).ok()
    }

    fn dollars_from_cents(self) -> Option<ExactDecimal> {
        if self.scale > 16 {
            return None;
        }
        // Shifting the decimal point does not require a combined coefficient.
        let fraction = (self.whole % 100) * 10_u128.pow(self.scale) + self.fraction;
        Self {
            whole: self.whole / 100,
            fraction,
            scale: self.scale + 2,
        }
        .exact()
    }

    fn at_scale(&self, scale: u32) -> Option<u128> {
        let whole = self.whole.checked_mul(10_u128.checked_pow(scale)?)?;
        let fraction = self
            .fraction
            .checked_mul(10_u128.checked_pow(scale.checked_sub(self.scale)?)?)?;
        whole.checked_add(fraction)
    }

    fn aligned(&self, other: &Self) -> Option<(u128, u128, u32)> {
        let scale = self.scale.max(other.scale);
        Some((self.at_scale(scale)?, other.at_scale(scale)?, scale))
    }

    fn normalized(mut coefficient: u128, mut scale: u32) -> Option<Self> {
        while scale > 0 && coefficient.is_multiple_of(10) {
            coefficient /= 10;
            scale -= 1;
        }
        let base = 10_u128.checked_pow(scale)?;
        Some(Self {
            whole: coefficient / base,
            fraction: coefficient % base,
            scale,
        })
    }

    pub(super) fn checked_add(&self, other: &Self) -> Option<Self> {
        let mut scale = self.scale.max(other.scale);
        let base = 10_u128.checked_pow(scale)?;
        let mut fraction = (self.fraction * 10_u128.pow(scale - self.scale))
            .checked_add(other.fraction * 10_u128.pow(scale - other.scale))?;
        let whole = self
            .whole
            .checked_add(other.whole)?
            .checked_add(fraction / base)?;
        fraction %= base;
        while scale > 0 && fraction.is_multiple_of(10) {
            fraction /= 10;
            scale -= 1;
        }
        (whole < 10_u128.pow(21) && scale <= 18).then_some(Self {
            whole,
            fraction,
            scale,
        })
    }

    pub(super) fn compare(&self, other: &Self) -> std::cmp::Ordering {
        self.whole.cmp(&other.whole).then_with(|| {
            // Alignment stays below 10^38 for each fractional limb.
            let scale = self.scale.max(other.scale);
            let left = self.fraction * 10_u128.pow(scale - self.scale);
            let right = other.fraction * 10_u128.pow(scale - other.scale);
            left.cmp(&right)
        })
    }

    pub(super) fn whole_in_range(&self, max: u128) -> Option<f64> {
        let (whole, fraction, _) = self.parts()?;
        (fraction == 0 && whole <= max).then_some(whole as f64)
    }

    pub(super) fn floor_in_range(&self, bounds: std::ops::RangeInclusive<u128>) -> Option<u128> {
        (bounds.contains(&self.whole) && (self.whole < *bounds.end() || self.fraction == 0))
            .then_some(self.whole)
    }

    pub(super) fn difference(&self, other: &Self) -> Option<Self> {
        let (left, right, scale) = self.aligned(other)?;
        Self::normalized(left.checked_sub(right)?, scale)
    }

    pub(super) fn remaining_and_used_percent(&self, used: &Self) -> Option<(Self, f64)> {
        let (cap, used, scale) = self.aligned(used)?;
        let remaining = Self::normalized(cap.saturating_sub(used), scale)?;
        Some((remaining, used_percent(used, cap)?))
    }

    fn used_percent_matches(&self, used: &Self, percent: &Self) -> Option<bool> {
        let (cap, used, _) = self.aligned(used)?;
        let used = used.min(cap);
        if cap == 0 {
            return None;
        }
        if used == 0 {
            return Some(percent.whole == 0 && percent.fraction == 0);
        }
        let denominator = 10_u128.checked_pow(percent.scale + 2)?;
        Some(reduced(used, cap) == reduced(percent.at_scale(percent.scale)?, denominator))
    }

    fn parts(&self) -> Option<(u128, u128, u128)> {
        let base = 10_u128.checked_pow(self.scale)?;
        Some((self.whole, self.fraction, base))
    }

    pub(super) fn in_range(&self, max: u128) -> Option<f64> {
        let (whole, fraction, base) = self.parts()?;
        if whole >= max {
            return (whole == max && fraction == 0).then_some(max as f64);
        }
        Some((self.at_scale(self.scale)? as f64 / base as f64).min((max as f64).next_down()))
    }

    fn fraction_used_percent(&self) -> Option<f64> {
        let base = 10_u128.checked_pow(self.scale)?;
        used_percent(base.checked_sub(self.at_scale(self.scale)?)?, base)
    }
}

fn used_percent(used: u128, cap: u128) -> Option<f64> {
    if cap == 0 {
        return None;
    }
    if used >= cap {
        return Some(100.0);
    }
    Some((used as f64 / cap as f64 * 100.0).min(100.0_f64.next_down()))
}

fn reduced(numerator: u128, denominator: u128) -> (u128, u128) {
    let (mut a, mut b) = (numerator, denominator);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    (numerator / a, denominator / a)
}

pub(super) fn field<'a>(value: &'a Value, key: &str, max: usize) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| opaque(text, max))
        .ok_or_else(|| anyhow!("缺少可验证的账户绑定字段"))
}

pub(super) fn display_label(value: &Value, limit: usize) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| {
        !s.is_empty()
            && s.chars().count() <= limit
            && !s.chars().any(|c| {
                c.is_control()
                    || matches!(c,
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
    })
}

pub(super) fn access_failure(
    provider: &dyn Provider,
    status: StatusCode,
) -> Option<ProviderSnapshot> {
    let (health, message) = match status {
        StatusCode::UNAUTHORIZED => (HealthStatus::AuthExpired, "额度读取凭证已失效（HTTP 401）"),
        StatusCode::FORBIDDEN => (
            HealthStatus::PermissionDenied,
            "额度读取权限不足（HTTP 403）",
        ),
        _ => return None,
    };
    let mut snapshot = empty_snapshot(provider);
    snapshot.status = health;
    snapshot.fetched_at = 0;
    snapshot.last_error = Some(message.into());
    Some(snapshot)
}

pub(super) fn window_snapshot(
    provider: &dyn Provider,
    windows: Vec<QuotaWindow>,
    primary_percent: Option<f64>,
) -> ProviderSnapshot {
    let mut snapshot = empty_snapshot(provider);
    // Independent model or trial buckets can be measured without establishing
    // the health of the primary pool.
    snapshot.status = if primary_percent.is_some() {
        HealthStatus::Ok
    } else {
        HealthStatus::Unknown
    };
    if windows.iter().any(|window| window.used.is_some()) {
        snapshot.fidelity = Fidelity::Estimated;
    }
    snapshot.windows = windows;
    snapshot
}
