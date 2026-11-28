//! Mapping from the CLI's console quota payload to standard subscription windows.

use super::*;
use anyhow::anyhow;
use chrono::DateTime;
use std::{cmp::Ordering, collections::BTreeMap};

type Parsed = (Option<String>, Vec<QuotaWindow>, bool);

fn reset_time(value: &Value) -> Option<i64> {
    // The CLI formats these directly as JS dates, i.e. Unix milliseconds.
    let millis = value.as_i64()?;
    if millis < 1_000_000_000_000 {
        return None;
    }
    let timestamp = DateTime::from_timestamp_millis(millis)?;
    (millis <= 253_402_300_799_999).then_some(timestamp.timestamp())
}

// Digits with no leading/trailing zeroes, times 10^scale. The JSON parser
// retains the original Number lexeme (serde_json arbitrary_precision).
struct Decimal {
    digits: String,
    scale: i32,
}

fn nonnegative_decimal(input: &str) -> Option<Decimal> {
    if input.len() > 128 || input.starts_with('-') {
        return None;
    }
    let (mantissa, exponent) = match input.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (input, 0),
    };
    let (integer, fractional) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{integer}{fractional}");
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return Some(Decimal {
            digits: "0".into(),
            scale: 0,
        });
    }
    let digits = significant.trim_end_matches('0');
    let trailing_zeroes = (significant.len() - digits.len()) as i32;
    let scale = exponent
        .checked_sub(fractional.len() as i32)?
        .checked_add(trailing_zeroes)?;
    Some(Decimal {
        digits: digits.into(),
        scale,
    })
}

fn request_count(value: &Value) -> Option<u64> {
    let Decimal { digits, scale } = nonnegative_decimal(value.as_number()?.as_str())?;
    let count = digits
        .parse::<u64>()
        .ok()?
        .checked_mul(10_u64.checked_pow(scale.try_into().ok()?)?)?;
    (count <= 9_007_199_254_740_991).then_some(count)
}

fn usage_percentage(value: &Value) -> Option<f64> {
    let number = value.as_number()?;
    let Decimal { digits, scale } = nonnegative_decimal(number.as_str())?;
    if digits == "0" {
        return Some(0.0);
    }
    match (i64::from(scale) + digits.len() as i64).cmp(&1) {
        Ordering::Greater => None,
        Ordering::Equal => (digits == "1").then_some(100.0),
        Ordering::Less => {
            // Conversion of a valid interior value may round to an endpoint.
            // Keep it interior so rounding cannot claim measured zero or exhaustion.
            match number.as_f64()? * 100.0 {
                0.0 => Some(f64::from_bits(1)),
                100.0 => Some(f64::from_bits(100.0_f64.to_bits() - 1)),
                percent => Some(percent),
            }
        }
    }
}

pub(super) fn coding(payload: &Value) -> Result<Parsed> {
    // For the direct gateway, select the CLI's first VALID instance.
    // The normalized CLI JSON exposes the same operands in named windows.
    let (plan, quota, normalized) = match payload.get("codingPlanInstanceInfos") {
        Some(instances) => {
            let instances = instances
                .as_array()
                .ok_or_else(|| anyhow!("百炼 Coding Plan 实例格式无效"))?;
            let Some(active) = instances
                .iter()
                .find(|instance| instance["status"] == "VALID")
            else {
                return Ok((None, Vec::new(), true));
            };
            (
                &active["instanceType"],
                &active["codingPlanQuotaInfo"],
                false,
            )
        }
        None => (&payload["instanceType"], payload, true),
    };
    let plan = match plan.as_str() {
        Some(name) if name.eq_ignore_ascii_case("lite") => Some("Lite".into()),
        Some(name) if name.eq_ignore_ascii_case("pro") => Some("Pro".into()),
        _ => None,
    };
    let mut windows = Vec::new();
    for (prefix, period, label) in [
        ("per5Hour", WindowPeriod::Hours5, "5 小时"),
        ("perWeek", WindowPeriod::Week, "每周"),
        ("perBillMonth", WindowPeriod::Month, "账单月"),
    ] {
        let (used, total, reset) = if normalized {
            let window = &quota[prefix];
            (
                &window["usedQuota"],
                &window["totalQuota"],
                &window["resetTime"],
            )
        } else {
            (
                &quota[format!("{prefix}UsedQuota")],
                &quota[format!("{prefix}TotalQuota")],
                &quota[format!("{prefix}QuotaNextRefreshTime")],
            )
        };
        let used = request_count(used);
        let limit = request_count(total);
        let reset_at = reset_time(reset);
        if used.is_none() && limit.is_none() && reset_at.is_none() {
            continue;
        }
        let counts = used.zip(limit.filter(|total| *total > 0));
        windows.push(QuotaWindow {
            period,
            label: label.into(),
            used: counts.map(|(used, limit)| (used as f64 / limit as f64 * 100.0).min(100.0)),
            used_raw: used.map(|count| count as f64),
            limit: limit.map(|count| count as f64),
            remaining: counts.map(|(used, limit)| limit.saturating_sub(used) as f64),
            unit: QuotaUnit::Requests,
            reset_at,
        });
    }
    let partial = windows.len() < 3
        || windows
            .iter()
            .any(|window| window.used.is_none() || window.reset_at.is_none());
    Ok((plan, windows, partial))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Unit {
    Hour,
    Day,
    Week,
    Month,
}

#[derive(Default)]
struct Meter {
    used: Option<f64>,
    reset_at: Option<i64>,
}

fn token_field(field: &str) -> Option<(u32, Unit, bool)> {
    let field = field.strip_prefix("per")?;
    let (period, is_usage) = if let Some(prefix) = field.strip_suffix("Percentage") {
        (prefix, true)
    } else {
        (field.strip_suffix("ResetTime")?, false)
    };
    let (digits, unit) = period.split_at(period.find(|ch: char| !ch.is_ascii_digit())?);
    if digits.starts_with('0') {
        return None;
    }
    let count: u32 = digits.parse().ok()?;
    if !(1..=999).contains(&count) {
        return None;
    }
    let unit = match unit {
        "Hour" => Unit::Hour,
        "Day" => Unit::Day,
        "Week" => Unit::Week,
        "Month" => Unit::Month,
        _ => return None,
    };
    Some((count, unit, is_usage))
}

pub(super) fn token(payload: &Value) -> Result<Parsed> {
    let has_quota_data = match payload.get("hasQuotaData") {
        Some(Value::Bool(value)) => *value,
        None => true,
        Some(_) => bail!("百炼 Token Plan 额度标记格式无效"),
    };
    let mut meters = BTreeMap::<_, Meter>::new();
    for (field, value) in payload
        .as_object()
        .ok_or_else(|| anyhow!("百炼 Token Plan 额度格式无效"))?
    {
        let Some((count, unit, is_usage)) = token_field(field) else {
            continue;
        };
        let meter = meters.entry((count, unit)).or_default();
        if is_usage {
            if has_quota_data {
                meter.used = usage_percentage(value);
            }
        } else {
            meter.reset_at = reset_time(value);
        }
    }
    let partial = meters.is_empty()
        || meters
            .values()
            .any(|meter| meter.used.is_none() || meter.reset_at.is_none());
    let mut windows = Vec::new();
    for ((count, unit), meter) in meters {
        if meter.used.is_none() && meter.reset_at.is_none() {
            continue;
        }
        let (name, hours) = match unit {
            Unit::Hour => ("小时", 1),
            Unit::Day => ("天", 24),
            Unit::Week => ("周", 24 * 7),
            Unit::Month => ("月", 24 * 30),
        };
        // Nominal duration is for ordering only; no calendar reset is inferred.
        let hours = i64::from(count) * hours;
        let (period, label) = match (count, unit) {
            (5, Unit::Hour) => (WindowPeriod::Hours5, "5 小时".into()),
            (1, Unit::Day) => (WindowPeriod::Day, "每日".into()),
            (1, Unit::Week) => (WindowPeriod::Week, "每周".into()),
            (1, Unit::Month) => (WindowPeriod::Month, "订阅月".into()),
            _ => (
                WindowPeriod::Custom(hours * 3600),
                format!("{count} {name}"),
            ),
        };
        windows.push((
            hours,
            QuotaWindow {
                period,
                label,
                used: meter.used,
                used_raw: None,
                limit: meter.used.map(|_| 100.0),
                remaining: None,
                unit: QuotaUnit::Percent,
                reset_at: meter.reset_at,
            },
        ));
    }
    windows.sort_by_key(|(hours, _)| *hours);
    Ok((
        None,
        windows.into_iter().map(|(_, window)| window).collect(),
        partial,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coding_count_uses_exact_integer_bounds_before_float_conversion() {
        for (lexical, expected) in [
            ("0", Some(0)),
            ("0e-999", Some(0)),
            ("1.0", Some(1)),
            ("10e-1", Some(1)),
            ("1e3", Some(1000)),
            ("9007199254740991", Some(9_007_199_254_740_991)),
            ("9.007199254740991e15", Some(9_007_199_254_740_991)),
            ("9007199254740992", None),
            ("9007199254740990.5", None),
            ("9.0071992547409905e15", None),
            ("-1e-999", None),
            ("1e-999", None),
            ("1e999", None),
        ] {
            let number: Value = serde_json::from_str(lexical).unwrap();
            assert_eq!(request_count(&number), expected, "{lexical}");
        }
    }

    #[test]
    fn token_ratio_checks_exact_domain_and_preserves_real_endpoints() {
        for (lexical, expected) in [
            ("0", Some(0.0)),
            ("0.0", Some(0.0)),
            ("1", Some(100.0)),
            ("1.00000000000000000", Some(100.0)),
            ("10e-1", Some(100.0)),
            ("1e+0", Some(100.0)),
            ("2.5E-1", Some(25.0)),
            ("1.00000000000000001", None),
            ("100000000000000001e-17", None),
            ("-1e-999", None),
            ("-0.1", None),
            ("1e999", None),
        ] {
            let number: Value = serde_json::from_str(lexical).unwrap();
            assert_eq!(usage_percentage(&number), expected, "{lexical}");
        }
        for lexical in ["0.99999999999999999", "1e-999"] {
            let number: Value = serde_json::from_str(lexical).unwrap();
            let usage = usage_percentage(&number).unwrap();
            assert!(usage > 0.0 && usage < 100.0, "{lexical}: {usage}");
        }
    }
}
