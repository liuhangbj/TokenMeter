//! OpenAI Platform（API 按量侧，官方路径）
//!
//! 认证：Admin API Key（`sk-admin-…`，需组织 Owner 权限）
//! 端点：
//!   - `/v1/organization/costs`（按时间桶聚合花费，USD）
//!   - `/v1/organization/usage/completions`（token 数）
//!
//! 说明：消耗由官方时间桶聚合返回（非本地差分）。用户 2026-08-02 决定不展示
//! 日/周/月消耗统计，故仅取最近周期聚合值实时显示。

use super::*;
use crate::core::providers::Brand;
use async_trait::async_trait;
use chrono::{Datelike, Duration as ChronoDuration, Utc};
use serde::de::{value::MapAccessDeserializer, MapAccess, Visitor};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::{fmt, marker::PhantomData};

pub struct OpenAiPlatformProvider;

impl OpenAiPlatformProvider {
    pub fn new() -> Self {
        Self
    }
}

// The report, each time bucket and each result require named JSON fields.
// Keep the derived field decoder so additional API fields remain compatible.
struct NamedCostObject<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for NamedCostObject<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = NamedCostObject<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a cost object with named fields")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(NamedCostObject)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(PhantomData))
    }
}

type CostsResp = NamedCostObject<CostReport>;

#[derive(Deserialize)]
struct CostReport {
    data: Vec<NamedCostObject<CostBucket>>,
}

#[derive(Deserialize)]
struct CostBucket {
    start_time: i64,
    #[serde(default, deserialize_with = "present_cost_results")]
    results: Option<Vec<NamedCostObject<CostResult>>>,
    /// 兼容早期扁平响应；当前官方响应将金额放在 results[] 中。
    #[serde(default)]
    amount: Option<CostAmount>,
}

#[derive(Deserialize)]
struct CostResult {
    amount: CostAmount,
}

#[derive(Deserialize)]
struct NamedCostAmount {
    value: Box<RawValue>,
    #[allow(dead_code)]
    currency: Option<String>,
}

struct CostAmount(f64);

impl<'de> Deserialize<'de> for CostAmount {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        let number = if raw.get().starts_with('{') {
            let named: NamedCostAmount = serde_json::from_str(raw.get())
                .map_err(|_| serde::de::Error::custom("expected a named cost amount"))?;
            legacy_finite_number(named.value.get())
        } else {
            legacy_finite_number(raw.get())
        };
        number
            .map(Self)
            .ok_or_else(|| serde::de::Error::custom("expected a finite cost amount"))
    }
}

fn present_cost_results<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<NamedCostObject<CostResult>>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Vec::deserialize(deserializer).map(Some)
}

impl CostBucket {
    fn amount(&self) -> anyhow::Result<f64> {
        anyhow::ensure!(
            self.results.is_some() || self.amount.is_some(),
            "cost bucket has no amount or results"
        );
        let reported = self
            .results
            .iter()
            .flatten()
            .map(|result| result.0.amount.0)
            .sum::<f64>();
        anyhow::ensure!(reported.is_finite(), "cost bucket amount is out of range");
        Ok(reported.max(self.amount.as_ref().map_or(0.0, |amount| amount.0)))
    }
}

#[async_trait]
impl Provider for OpenAiPlatformProvider {
    fn id(&self) -> &'static str {
        "openai_platform"
    }
    fn display_name(&self) -> &'static str {
        "OpenAI Platform"
    }
    fn brand(&self) -> Brand {
        Brand::OpenAI
    }
    fn billing_mode(&self) -> BillingMode {
        BillingMode::PayAsYouGo
    }
    fn add_product_name(&self) -> &'static str {
        "OpenAI API"
    }
    fn add_description(&self) -> &'static str {
        "按量余额与用量"
    }
    fn detail_url(&self) -> Option<&'static str> {
        Some("https://platform.openai.com/usage")
    }
    fn auth_spec(&self) -> AuthSpec {
        AuthSpec::ApiKey {
            fields: vec![AuthField {
                key: "api_key",
                label: "Admin API Key",
                placeholder: "sk-admin-...",
                secret: true,
                required: true,
                options: None,
            }],
            hint:
                "需组织 Owner 权限创建的 Admin Key（sk-admin- 前缀），权限极大，仅存系统 Keychain。",
        }
    }
    async fn fetch(&self, cred: &Credential) -> anyhow::Result<ProviderSnapshot> {
        let api_key = cred
            .data
            .get("api_key")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("缺少 api_key"))?;

        let now = Utc::now();
        // 日历口径：今日 0 点 / 本周一 0 点 / 本月 1 号 0 点（UTC，与 costs 接口桶对齐）。
        // 之前用滚动 7/30 天但标成"本周/本月"，口径是错的。
        let today = now.date_naive();
        let start_day = today.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp();
        let days_from_monday = today.weekday().num_days_from_monday() as i64;
        let start_week = (today - ChronoDuration::days(days_from_monday))
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp();
        let start_month = today
            .with_day(1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp();
        // 查询起点取三者最早（通常就是月初），31 个日桶足够覆盖本月+本周+今日。
        let start_query = start_month.min(start_week).min(start_day);

        let client = super::http_client();
        let resp = client
            .get("https://api.openai.com/v1/organization/costs")
            .query(&[
                ("start_time", start_query.to_string()),
                ("bucket_width", "1d".to_string()),
                ("limit", "31".to_string()),
            ])
            .bearer_auth(api_key)
            .send()
            .await?
            .error_for_status()?
            .json::<CostsResp>()
            .await?;

        let now_ts = now.timestamp();
        let mut day = 0.0;
        let mut week = 0.0;
        let mut month = 0.0;
        for NamedCostObject(b) in &resp.0.data {
            let amount = b.amount()?;
            if b.start_time >= start_day {
                day += amount;
            }
            if b.start_time >= start_week {
                week += amount;
            }
            if b.start_time >= start_month {
                month += amount;
            }
        }
        anyhow::ensure!(
            day.is_finite() && week.is_finite() && month.is_finite(),
            "cost period amount is out of range"
        );

        let windows = vec![
            QuotaWindow {
                period: WindowPeriod::Day,
                label: "今日花费".into(),
                used: None,
                used_raw: Some(day),
                limit: None,
                remaining: None,
                unit: QuotaUnit::Currency("USD".into()),
                reset_at: None,
            },
            QuotaWindow {
                period: WindowPeriod::Week,
                label: "本周花费".into(),
                used: None,
                used_raw: Some(week),
                limit: None,
                remaining: None,
                unit: QuotaUnit::Currency("USD".into()),
                reset_at: None,
            },
            QuotaWindow {
                period: WindowPeriod::Month,
                label: "本月花费".into(),
                used: None,
                used_raw: Some(month),
                limit: None,
                remaining: None,
                unit: QuotaUnit::Currency("USD".into()),
                reset_at: None,
            },
        ];

        Ok(ProviderSnapshot {
            account_id: String::new(),
            account_label: None,
            provider_id: self.id().to_string(),
            display_name: self.display_name().to_string(),
            plan_name: None,
            billing: BillingMode::PayAsYouGo,
            balance: None,
            credits: None,
            windows,
            fidelity: Fidelity::Exact,
            status: HealthStatus::Ok,
            fetched_at: now_ts,
            last_error: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::CostsResp;

    #[test]
    fn direct_wire_openai_accepts_nested_decimal_integer_and_zero() {
        for (input, expected) in [
            (r#"{"value":0.123,"currency":"usd"}"#, 0.123),
            (r#"{"value":1,"currency":"usd"}"#, 1.0),
            (r#"{"value":0}"#, 0.0),
            (r#"{"value":123e-3,"currency":null}"#, 0.123),
        ] {
            let wire =
                format!(r#"{{"data":[{{"start_time":1,"results":[{{"amount":{input}}}]}}]}}"#);
            let costs: CostsResp = serde_json::from_slice(wire.as_bytes()).unwrap();
            assert_eq!(costs.0.data[0].0.amount().unwrap(), expected, "{input}");
        }
    }

    #[test]
    fn direct_wire_openai_accepts_legacy_flattened_decimal_and_preserves_precedence() {
        let body: CostsResp = serde_json::from_slice(
            br#"{"data":[{"start_time":1,"amount":0.123},{"start_time":2,"amount":2},
                {"start_time":3,"amount":0},{"start_time":4,"results":[]},
                {"start_time":5,"amount":0.2,"results":[{"amount":{"value":0.125}},{"amount":{"value":0.125}}]},
                {"start_time":6,"amount":0.5,"bucket_extension":true,
                    "results":[{"amount":{"value":0.25},"result_extension":0.25}]}],
                "report_extension":{}}"#,
        )
        .unwrap();
        let actual = body
            .0
            .data
            .iter()
            .map(|bucket| bucket.0.amount().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(actual, [0.123, 2.0, 0.0, 0.0, 0.25, 0.5]);
    }

    #[test]
    fn direct_wire_openai_rejects_invalid_amount_types_in_both_locations() {
        for input in [
            "true",
            r#""0.123""#,
            r#"[0.123,"usd"]"#,
            "{}",
            r#"{"currency":"usd"}"#,
            r#"{"value":null}"#,
            r#"{"value":"0.123"}"#,
            r#"{"value":0.123,"currency":7}"#,
            r#"{"$serde_json::private::Number":"0.123"}"#,
            r#"{"value":{"$serde_json::private::Number":"0.123"}}"#,
            r#"{"value":1e999}"#,
            "1e999",
            "1e-999",
        ] {
            let nested =
                format!(r#"{{"data":[{{"start_time":1,"results":[{{"amount":{input}}}]}}]}}"#);
            let legacy = format!(r#"{{"data":[{{"start_time":1,"amount":{input}}}]}}"#);
            for wire in [nested, legacy] {
                assert!(
                    serde_json::from_slice::<CostsResp>(wire.as_bytes()).is_err(),
                    "{input}"
                );
            }
        }
    }

    #[test]
    fn direct_wire_openai_missing_amount_and_sum_overflow_are_not_zero() {
        for wire in [
            r#"{"data":[{"start_time":1,"results":[{}]}]}"#,
            r#"{"data":[{"start_time":1,"results":[{"amount":null}]}]}"#,
            r#"{"data":[{"start_time":1,"results":null}]}"#,
        ] {
            assert!(serde_json::from_slice::<CostsResp>(wire.as_bytes()).is_err());
        }
        for wire in [
            r#"{"data":[{"start_time":1}]}"#,
            r#"{"data":[{"start_time":1,"amount":null}]}"#,
            r#"{"data":[{"start_time":1,"results":[{"amount":{"value":1e308}},{"amount":{"value":1e308}}]}]}"#,
        ] {
            let costs: CostsResp = serde_json::from_slice(wire.as_bytes()).unwrap();
            assert!(costs.0.data[0].0.amount().is_err());
        }
    }

    #[test]
    fn direct_wire_openai_requires_named_report_buckets_and_results() {
        for wire in [
            r#"[[{"start_time":1,"amount":0.123}]]"#,
            r#"{"data":[[1,[{"amount":{"value":0.123}}]]]}"#,
            r#"{"data":[{"start_time":1,"results":[[0.123]]}]}"#,
        ] {
            assert!(
                serde_json::from_slice::<CostsResp>(wire.as_bytes()).is_err(),
                "{wire}"
            );
        }
    }
}
