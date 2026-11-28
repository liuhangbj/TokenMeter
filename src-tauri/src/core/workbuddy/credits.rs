use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::{fmt, time::Duration};

use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use reqwest::header::HeaderMap;
use serde_json::{json, Value};

use super::{envelope, request, request_bytes, Endpoint, QueryError, Region, WorkBuddyCredential};

const MAX_SUMMARY_ROWS: usize = 512;
const PAGE_SIZE: usize = 200;
const MAX_PAGES: usize = 10;
const SCALE: u32 = 18;
const FACTOR: u128 = 10_u128.pow(SCALE);

/// Exact non-negative credits in units of 10^-18. Out-of-range values are rejected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Credits(u128);

impl Credits {
    fn parse(value: &Value) -> Option<Self> {
        let text = match value {
            Value::Number(number) => number.as_str(),
            Value::String(text) => text.as_str(),
            _ => return None,
        };
        if text.len() > 96 {
            return None;
        }
        let (mantissa, exponent) = match text.split_once(['e', 'E']) {
            Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
            None => (text, 0),
        };
        let (whole, fraction) = match mantissa.split_once('.') {
            Some((whole, fraction)) if !fraction.is_empty() => (whole, fraction),
            Some(_) => return None,
            None => (mantissa, ""),
        };
        if whole.is_empty()
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let digits = format!("{whole}{fraction}");
        let unscaled = digits.trim_end_matches('0');
        if unscaled.is_empty() {
            return Some(Self(0));
        }
        let factor = i32::try_from(SCALE)
            .ok()?
            .checked_add(exponent)?
            .checked_sub(i32::try_from(fraction.len()).ok()?)?
            .checked_add(i32::try_from(digits.len() - unscaled.len()).ok()?)?;
        let multiplier = 10_u128.checked_pow(u32::try_from(factor).ok()?)?;
        Some(Self(
            unscaled.parse::<u128>().ok()?.checked_mul(multiplier)?,
        ))
    }

    fn checked_add(self, rhs: Self) -> Option<Self> {
        self.0.checked_add(rhs.0).map(Self)
    }

    fn remaining(self, used: Self, frozen: Self) -> Self {
        Self(self.0.saturating_sub(used.0).saturating_sub(frozen.0))
    }
}

impl fmt::Display for Credits {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let whole = self.0 / FACTOR;
        let fraction = self.0 % FACTOR;
        if fraction == 0 {
            return write!(out, "{whole}");
        }
        let fraction = format!("{fraction:018}");
        write!(out, "{whole}.{}", fraction.trim_end_matches('0'))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Amounts {
    pub remaining: Credits,
    pub total: Option<Credits>,
    pub used: Option<Credits>,
    pub frozen: Option<Credits>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Group {
    PlanBase,
    PlanBonus,
    Addon,
    Benefit,
    Other,
}

impl Group {
    fn from_wire(value: &Value) -> Self {
        match value.as_str() {
            Some("plan_base") => Self::PlanBase,
            Some("plan_bonus") => Self::PlanBonus,
            Some("addon") => Self::Addon,
            Some("benefit") => Self::Benefit,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    Personal,
    TeamMember,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Expiry {
    NotQueried,
    NoPositiveExpiringCredits,
    Earliest {
        at_unix_seconds: i64,
        credits: Credits,
    },
    Unavailable(QueryError),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Readout {
    pub scope: Scope,
    pub available: Credits,
    pub source: BalanceSource,
    pub packages: Option<Amounts>,
    pub groups: Option<BTreeMap<Group, Amounts>>,
    pub expiry: Expiry,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BalanceSource {
    ReportedTotalCredits,
    PackageSum,
    TeamMemberLimit,
}

fn field(row: &Value, key: &str) -> Result<Option<Credits>, QueryError> {
    match row.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => Credits::parse(value)
            .map(Some)
            .ok_or(QueryError::InvalidResponse),
    }
}

fn package(row: &Value) -> Result<Amounts, QueryError> {
    if !row.is_object() {
        return Err(QueryError::InvalidResponse);
    }
    let total = field(row, "CycleTotalCapacity")?;
    let used = field(row, "CycleUsedCapacity")?;
    let frozen = field(row, "CycleFrozenCapacity")?;
    let remaining = match field(row, "CycleRemainCapacity")? {
        Some(amount) => amount,
        None => match (total, used, frozen) {
            (Some(total), Some(used), Some(frozen)) => total.remaining(used, frozen),
            _ => return Err(QueryError::InvalidResponse),
        },
    };
    Ok(Amounts {
        remaining,
        total,
        used,
        frozen,
    })
}

fn sum_known(left: Option<Credits>, right: Option<Credits>) -> Result<Option<Credits>, QueryError> {
    match (left, right) {
        (Some(left), Some(right)) => Ok(Some(add(left, right)?)),
        _ => Ok(None),
    }
}

fn add(left: Credits, right: Credits) -> Result<Credits, QueryError> {
    left.checked_add(right).ok_or(QueryError::InvalidResponse)
}

impl Amounts {
    fn include(&mut self, row: Self) -> Result<(), QueryError> {
        *self = Self {
            remaining: add(self.remaining, row.remaining)?,
            total: sum_known(self.total, row.total)?,
            used: sum_known(self.used, row.used)?,
            frozen: sum_known(self.frozen, row.frozen)?,
        };
        Ok(())
    }
}

fn package_rows(data: &Value) -> Result<&[Value], QueryError> {
    data.get("Packages")
        .and_then(Value::as_array)
        .filter(|rows| !rows.is_empty() && rows.len() <= MAX_SUMMARY_ROWS)
        .map(Vec::as_slice)
        .ok_or(QueryError::InvalidResponse)
}

fn package_totals(data: &Value) -> Result<Amounts, QueryError> {
    let mut seen = HashSet::new();
    sum_packages(package_rows(data)?.iter().map(|row| {
        seen.insert(row.to_string())
            .then_some(row)
            .ok_or(QueryError::InvalidResponse)
    }))
}

fn sum_packages<'a>(
    rows: impl Iterator<Item = Result<&'a Value, QueryError>>,
) -> Result<Amounts, QueryError> {
    let mut totals = None::<Amounts>;
    for row in rows {
        let amount = package(row?)?;
        match &mut totals {
            Some(totals) => totals.include(amount)?,
            None => totals = Some(amount),
        }
    }
    totals.ok_or(QueryError::InvalidResponse)
}

fn credit_groups(data: &Value, available: Credits) -> Result<BTreeMap<Group, Amounts>, QueryError> {
    let mut groups = BTreeMap::<Group, Amounts>::new();
    let rows = data
        .get("CreditGroups")
        .and_then(Value::as_array)
        .filter(|rows| rows.len() <= 16)
        .ok_or(QueryError::InvalidResponse)?;
    let mut remaining = Credits::default();
    for row in rows {
        let kind = Group::from_wire(row.get("Kind").ok_or(QueryError::InvalidResponse)?);
        let amounts = package(row)?;
        remaining = add(remaining, amounts.remaining)?;
        if remaining > available || groups.insert(kind, amounts).is_some() {
            // The upstream describes group totals. Duplicate/disagreeing categories are ambiguous.
            return Err(QueryError::InvalidResponse);
        }
    }
    Ok(groups)
}

fn personal(data: &Value) -> Result<Readout, QueryError> {
    let reported = field(data, "TotalCredits")?;
    personal_with_totals(data, reported, package_totals(data))
}

fn personal_with_totals(
    data: &Value,
    reported: Option<Credits>,
    totals: Result<Amounts, QueryError>,
) -> Result<Readout, QueryError> {
    let (available, source, packages) = match reported {
        Some(available) => (
            available,
            BalanceSource::ReportedTotalCredits,
            totals.ok().filter(|totals| totals.remaining == available),
        ),
        None => {
            let totals = totals?;
            (totals.remaining, BalanceSource::PackageSum, Some(totals))
        }
    };
    Ok(Readout {
        scope: Scope::Personal,
        available,
        source,
        packages,
        groups: credit_groups(data, available).ok(),
        expiry: Expiry::NotQueried,
    })
}

fn team(data: &Value) -> Result<Readout, QueryError> {
    let total = field(data, "limitNum")?.ok_or(QueryError::InvalidResponse)?;
    let used = field(data, "credit")?.ok_or(QueryError::InvalidResponse)?;
    let available = total.remaining(used, Credits::default());
    Ok(Readout {
        scope: Scope::TeamMember,
        available,
        source: BalanceSource::TeamMemberLimit,
        packages: Some(Amounts {
            remaining: available,
            total: Some(total),
            used: Some(used),
            frozen: None,
        }),
        groups: None,
        expiry: Expiry::NotQueried,
    })
}

fn package_codes(summary: &Value) -> Result<BTreeSet<&str>, QueryError> {
    let rows = summary
        .get("Packages")
        .and_then(Value::as_array)
        .filter(|rows| !rows.is_empty() && rows.len() <= MAX_SUMMARY_ROWS)
        .ok_or(QueryError::InvalidResponse)?;
    rows.iter()
        .map(|row| {
            row.get("PackageCode")
                .and_then(Value::as_str)
                .filter(|code| {
                    (1..=128).contains(&code.len())
                        && code
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                })
                .ok_or(QueryError::InvalidResponse)
        })
        .collect()
}

fn billing_timezone() -> FixedOffset {
    // OpenCodex's package windows use the billing day at UTC+08:00.
    FixedOffset::east_opt(8 * 3600).expect("valid billing timezone")
}

fn expiry_time(row: &Value) -> Result<Option<i64>, QueryError> {
    if let Some(value) = row.get("DeductionEndTime").filter(|value| !value.is_null()) {
        let millis = value
            .as_i64()
            .or_else(|| value.as_str()?.parse::<i64>().ok())
            .filter(|millis| (1_000_000_000_000..=253_402_300_799_999).contains(millis));
        if let Some(millis) = millis {
            return Ok(Some(millis / 1000));
        }
        if !matches!(value.as_i64(), Some(0)) && value.as_str() != Some("0") {
            return Err(QueryError::InvalidResponse);
        }
    }
    let Some(value) = row.get("ExpiredTime").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let value = value.as_str().ok_or(QueryError::InvalidResponse)?;
    if value.is_empty() {
        return Ok(None);
    }
    let date = DateTime::parse_from_rfc3339(value)
        .ok()
        .or_else(|| {
            let date = NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S").ok()?;
            billing_timezone().from_local_datetime(&date).single()
        })
        .ok_or(QueryError::InvalidResponse)?;
    Ok(Some(date.timestamp()))
}

fn earliest(
    rows: Vec<Value>,
    codes: &BTreeSet<&str>,
    now: i64,
    available: Credits,
) -> Result<Expiry, QueryError> {
    let mut seen = HashSet::new();
    let mut expiry = Expiry::NoPositiveExpiringCredits;
    for row in rows {
        let code = row
            .get("PackageCode")
            .and_then(Value::as_str)
            .ok_or(QueryError::InvalidResponse)?;
        if !codes.contains(code) {
            continue;
        }
        match row.get("CapacityType") {
            Some(value) if value.as_u64() == Some(4) || value.as_str() == Some("4") => continue,
            Some(value)
                if value.as_u64().is_some()
                    || value
                        .as_str()
                        .is_some_and(|kind| kind.parse::<u64>().is_ok()) => {}
            _ => return Err(QueryError::InvalidResponse),
        }
        if !seen.insert(row.to_string()) {
            // No verified instance identifier in the reference. Do not sum duplicate evidence.
            return Err(QueryError::InvalidResponse);
        }
        let remaining = match field(&row, "CycleCapacityRemainPrecise")? {
            Some(exact) => exact,
            None => field(&row, "CycleCapacityRemain")?.ok_or(QueryError::InvalidResponse)?,
        };
        if remaining.0 == 0 {
            continue;
        }
        let at = expiry_time(&row)?.ok_or(QueryError::InvalidResponse)?;
        if at <= now {
            continue;
        }
        let amount = match expiry {
            Expiry::Earliest {
                at_unix_seconds, ..
            } if at > at_unix_seconds => continue,
            Expiry::Earliest {
                at_unix_seconds,
                credits,
            } if at == at_unix_seconds => add(credits, remaining)?,
            _ => remaining,
        };
        if amount > available {
            return Err(QueryError::InvalidResponse);
        }
        expiry = Expiry::Earliest {
            at_unix_seconds: at,
            credits: amount,
        };
    }
    Ok(expiry)
}

#[derive(Default)]
struct Pages {
    expected_total: Option<usize>,
    rows: Vec<Value>,
}

impl Pages {
    fn include(&mut self, data: &Value) -> Result<bool, QueryError> {
        let batch = data
            .get("Accounts")
            .and_then(Value::as_array)
            .filter(|rows| rows.len() <= PAGE_SIZE)
            .ok_or(QueryError::InvalidResponse)?;
        let total = match data.get("TotalCount") {
            None | Some(Value::Null) => None,
            Some(value) => {
                let parsed = value
                    .as_u64()
                    .or_else(|| value.as_str()?.parse::<u64>().ok())
                    .and_then(|count| usize::try_from(count).ok())
                    .filter(|count| *count <= PAGE_SIZE * MAX_PAGES)
                    .ok_or(QueryError::InvalidResponse)?;
                Some(parsed)
            }
        };
        if let Some(total) = total {
            if self.expected_total.is_some_and(|old| old != total) {
                return Err(QueryError::InvalidResponse);
            }
            self.expected_total = Some(total);
        }
        self.rows.extend(batch.iter().cloned());
        match self.expected_total {
            Some(total)
                if self.rows.len() > total
                    || (batch.len() < PAGE_SIZE && self.rows.len() < total) =>
            {
                Err(QueryError::InvalidResponse)
            }
            Some(total) => Ok(self.rows.len() == total),
            None => Ok(batch.len() < PAGE_SIZE),
        }
    }
}

async fn detail_pages(
    endpoint: Endpoint,
    headers: HeaderMap,
    codes: &BTreeSet<&str>,
    day: &str,
) -> Result<Vec<Value>, QueryError> {
    let mut pages = Pages::default();
    for page in 1..=MAX_PAGES {
        let mut body =
            json!({"PageNumber":page,"PageSize":PAGE_SIZE,"Status":[0,3],"PackageCodes":codes});
        if endpoint == Endpoint::Paid {
            body["NeedRenewInfo"] = json!(true);
        } else {
            body["SlicePeriodStartTime"] = json!(format!("{day} 00:00:00"));
            body["SlicePeriodEndTime"] = json!(format!("{day} 23:59:59"));
        }
        let data = request(
            Region::International,
            endpoint,
            headers.clone(),
            None,
            Some(body),
        )
        .await?;
        if pages.include(&data)? {
            return Ok(pages.rows);
        }
    }
    Err(QueryError::InvalidResponse)
}

async fn international_expiry(
    summary: &Value,
    headers: HeaderMap,
    now: DateTime<Utc>,
    available: Credits,
) -> Result<Expiry, QueryError> {
    let codes = package_codes(summary)?;
    let day = now
        .with_timezone(&billing_timezone())
        .format("%Y-%m-%d")
        .to_string();
    let (paid, free) = tokio::try_join!(
        detail_pages(Endpoint::Paid, headers.clone(), &codes, &day),
        detail_pages(Endpoint::Free, headers, &codes, &day),
    )?;
    earliest(
        paid.into_iter().chain(free).collect(),
        &codes,
        now.timestamp(),
        available,
    )
}

#[cfg(feature = "workbuddy-desktop-qa")]
#[path = "qa_sample.rs"]
pub(crate) mod qa_sample;

#[cfg(all(feature = "workbuddy-desktop-qa", test))]
pub(crate) fn qa_readout_for_test(wire: &[u8]) -> Result<Readout, QueryError> {
    personal(&envelope(wire)?)
}

pub(super) async fn read(
    region: Region,
    credential: &WorkBuddyCredential,
) -> Result<Readout, QueryError> {
    let headers = credential.billing_headers(region)?;
    if credential.is_team() {
        let data = request(region, Endpoint::Team, headers, None, Some(json!({}))).await?;
        return team(&data);
    }
    let wire = request_bytes(
        region,
        Endpoint::Summary,
        headers.clone(),
        None,
        Some(json!({})),
    )
    .await?;
    let summary = envelope(&wire)?;
    let mut readout = personal(&summary)?;
    #[cfg(all(feature = "workbuddy-desktop-qa", not(test)))]
    if region == Region::China {
        crate::core::desktop_qa::capture_personal_summary(&wire, &readout);
    }
    if region == Region::International && readout.available.0 > 0 {
        readout.expiry = tokio::time::timeout(
            Duration::from_secs(12),
            international_expiry(&summary, headers, Utc::now(), readout.available),
        )
        .await
        .unwrap_or(Err(QueryError::Timeout))
        .unwrap_or_else(Expiry::Unavailable);
    }
    Ok(readout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn amount(text: &str) -> Credits {
        Credits::parse(&json!(text)).unwrap()
    }

    fn synthetic_personal() -> Value {
        super::super::envelope(include_bytes!("fixtures/personal-summary.synthetic.json")).unwrap()
    }

    #[test]
    fn precision_is_preserved_from_json_lexeme_and_quoted_values() {
        let raw: Value = serde_json::from_str("9007199254740993.123456789012345678").unwrap();
        assert_eq!(
            Credits::parse(&raw).unwrap().to_string(),
            "9007199254740993.123456789012345678"
        );
        assert_eq!(amount("2.5e-3").to_string(), "0.0025");
        assert_eq!(
            add(amount("0.1"), amount("0.2")).unwrap().to_string(),
            "0.3"
        );
        for rejected in ["-1", "NaN", "4E200", "1e-19", " 2", "1."] {
            assert_eq!(Credits::parse(&json!(rejected)), None);
        }
    }

    #[test]
    fn authority_wins_and_groups_never_inflate_balance() {
        let mut data = synthetic_personal();
        let balance = personal(&data).unwrap();
        assert_eq!(balance.available, amount("90.3"));
        assert_eq!(balance.source, BalanceSource::ReportedTotalCredits);
        assert_eq!(balance.packages.unwrap().frozen, Some(amount("4.5")));
        assert_eq!(
            balance.groups.unwrap()[&Group::PlanBonus].remaining,
            amount("10.1")
        );
        data["TotalCredits"] = json!("80.3");
        let balance = personal(&data).unwrap();
        assert_eq!(balance.available, amount("80.3"));
        assert!(balance.packages.is_none());
    }

    #[test]
    fn zero_is_only_used_when_known_and_bad_details_preserve_authority() {
        assert_eq!(
            personal(&json!({"Packages": []})),
            Err(QueryError::InvalidResponse)
        );
        assert_eq!(
            personal(&json!({"TotalCredits": 0, "Packages": []}))
                .unwrap()
                .available,
            amount("0")
        );
        assert!(
            personal(&json!({"TotalCredits": "bad", "Packages":[{"CycleRemainCapacity":0}]}))
                .is_err()
        );
        let balance =
            personal(&json!({"TotalCredits":"1.25","Packages":[{}],"CreditGroups":[{}]})).unwrap();
        assert_eq!(balance.available, amount("1.25"));
        assert!(balance.packages.is_none());
        assert!(balance.groups.is_none());
    }

    #[test]
    fn totals_use_explicit_remaining_or_complete_frozen_aware_operands() {
        let readout = personal(&json!({"Packages":[
            {"CycleTotalCapacity":20,"CycleUsedCapacity":7,"CycleFrozenCapacity":"3.2"},
            {"CycleRemainCapacity":"0.2"}
        ]}))
        .unwrap();
        assert_eq!(readout.available, amount("10"));
        assert_eq!(readout.source, BalanceSource::PackageSum);
        assert_eq!(readout.packages.unwrap().frozen, None);
        assert!(
            personal(&json!({"Packages":[{"CycleTotalCapacity":10,"CycleUsedCapacity":0}]}))
                .is_err()
        );
        assert!(personal(
            &json!({"Packages":[{"CycleRemainCapacity":1},{"CycleRemainCapacity":1}]})
        )
        .is_err());
        assert!(personal(&json!({"Packages":[
            {"CycleRemainCapacity":"200000000000000000000"},
            {"CycleRemainCapacity":"200000000000000000001"}
        ]}))
        .is_err());
    }

    #[test]
    fn team_member_uses_team_cap_only_without_personal_or_grant_fields() {
        let balance =
            team(&json!({"limitNum":"200.1","credit":"30.2","TotalCredits":10000})).unwrap();
        assert_eq!(balance.available, amount("169.9"));
        assert_eq!(balance.scope, Scope::TeamMember);
        assert_eq!(balance.packages.unwrap().frozen, None);
        assert!(team(&json!({"credit":0})).is_err());
    }

    #[test]
    fn expiry_uses_precise_zero_skips_expired_and_keeps_expiry_separate_from_reset() {
        let codes = BTreeSet::from(["a", "b", "c", "d"]);
        let date = "2030-01-01 08:00:00";
        let now = 1_800_000_000;
        let rows = vec![
            json!({"PackageCode":"a","CapacityType":"1","ExpiredTime":date,"CycleCapacityRemainPrecise":"1.03"}),
            json!({"PackageCode":"b","CapacityType":1,"ExpiredTime":"2030-01-01T00:00:00Z","CycleCapacityRemain":"2.1"}),
            json!({"PackageCode":"c","CapacityType":1,"ExpiredTime":"2028-01-01T00:00:00Z","CycleCapacityRemain":80,"CycleCapacityRemainPrecise":0}),
            json!({"PackageCode":"d","CapacityType":4,"ExpiredTime":date,"CycleCapacityRemain":30}),
            json!({"PackageCode":"b","CapacityType":1,"ExpiredTime":"2020-01-01T00:00:00Z","CycleCapacityRemain":1}),
        ];
        let result = earliest(rows, &codes, now, amount("100")).unwrap();
        assert_eq!(
            result,
            Expiry::Earliest {
                at_unix_seconds: 1_893_456_000,
                credits: amount("3.13")
            }
        );
        let missing_expiry = json!({"PackageCode":"a","CapacityType":1,"CycleEndTime":"2028-01-01 08:00:00","CycleCapacityRemain":1});
        assert!(earliest(vec![missing_expiry], &codes, now, amount("100")).is_err());
    }

    #[test]
    fn ambiguous_expiry_duplicates_and_inconsistent_pagination_are_rejected() {
        let row = json!({"PackageCode":"a","CapacityType":1,"DeductionEndTime":1893456000000_i64,"CycleCapacityRemain":3});
        assert!(earliest(
            vec![row.clone(), row],
            &BTreeSet::from(["a"]),
            1_800_000_000,
            amount("100")
        )
        .is_err());
        let mut pages = Pages::default();
        assert!(!pages
            .include(&json!({"Accounts":vec![json!({}); 200], "TotalCount":201}))
            .unwrap());
        assert!(pages
            .include(&json!({"Accounts":[{}], "TotalCount":"201"}))
            .unwrap());
        assert!(Pages::default()
            .include(&json!({"Accounts":[{}],"TotalCount":2}))
            .is_err());
        assert!(Pages::default().include(&json!({"Accounts":[]})).unwrap());
        assert!(Pages::default()
            .include(&json!({"Accounts":[{}],"TotalCount":"malformed"}))
            .is_err());
    }
}
