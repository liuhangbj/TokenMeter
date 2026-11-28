//! Synthetic quota responses based on published schemas. No simulated auth.
use super::*;
use reqwest::StatusCode;
use serde_json::json;

pub(crate) fn cards(case: &str) -> Result<Vec<ProviderSnapshot>> {
    let ms = Utc::now().timestamp_millis();
    let month_reset = ms + 29 * 86_400_000;
    let mut coding = json!({
        "codingPlanInstanceInfos": [{
            "status": "VALID",
            "instanceType": "pro",
            "codingPlanQuotaInfo": {
                "per5HourUsedQuota": 0,
                "per5HourTotalQuota": 100,
                "per5HourQuotaNextRefreshTime": ms + 14_400_000,
                "perWeekUsedQuota": 60,
                "perWeekTotalQuota": 200,
                "perWeekQuotaNextRefreshTime": ms + 518_400_000,
                "perBillMonthUsedQuota": 7_654_321_098_765_u64,
                "perBillMonthTotalQuota": 8_000_000_000_000_u64,
                "perBillMonthQuotaNextRefreshTime": month_reset
            }
        }]
    });
    if case == "unknown" {
        let quota = coding["codingPlanInstanceInfos"][0]["codingPlanQuotaInfo"]
            .as_object_mut()
            .unwrap();
        quota.remove("perWeekTotalQuota");
        quota.remove("perBillMonthUsedQuota");
    }
    let token = match case {
        "measured" => json!({
            "per5HourPercentage": 0,
            "per5HourResetTime": ms + 18_000_000,
            "per1WeekPercentage": 0.75,
            "per1WeekResetTime": ms + 604_800_000,
            "per1MonthPercentage": 0.25,
            "per1MonthResetTime": month_reset
        }),
        "unknown" => json!({"hasQuotaData": false, "per1MonthResetTime": month_reset}),
        _ => bail!("unknown synthetic quota fixture"),
    };
    let mut snapshots = Vec::new();
    for (scope, payload) in [
        (Scope::CodingChina, &coding),
        (Scope::CodingInternational, &coding),
        (Scope::TokenPersonalChina, &token),
    ] {
        let wrapped = json!({"data":{"DataV2":{"data":{"data":payload}}}});
        let payload = gateway::response(StatusCode::OK, wrapped.to_string().as_bytes())?;
        let provider = BailianProvider(scope);
        let mut snapshot = provider.snapshot(payload.as_ref())?;
        snapshot.account_id = format!("{}:synthetic-quota-fixture", provider.id());
        snapshot.account_label = Some("合成额度样本".into());
        snapshots.push(snapshot);
    }
    Ok(snapshots)
}

#[test]
fn coding_quota_and_card_share_the_billing_month_value() {
    let snapshots = cards("measured").unwrap();
    let coding = &snapshots[0];
    let card = BailianProvider(Scope::CodingChina).present(coding);
    assert_eq!(coding.windows.len(), 3);
    assert_eq!(coding.windows[0].used, Some(0.0));
    assert_eq!(coding.windows[0].unit, QuotaUnit::Requests);
    assert_eq!(coding.windows[0].period, WindowPeriod::Hours5);
    assert!(coding.windows[0].reset_at < coding.windows[1].reset_at);
    assert!(coding.windows[1].reset_at < coding.windows[2].reset_at);
    assert_eq!(card.primary.label, "账单月余量");
    assert_eq!(card.primary.health_used_percent, coding.windows[2].used);
    let plan = card.plan.unwrap();
    assert_eq!(plan.name, "Pro");
    assert_eq!(plan.tier, Some(3));
}

#[test]
fn normalized_cli_coding_output_requires_authoritative_operands() {
    let bytes = br#"{
        "instanceType":"lite",
        "per5Hour":{"usedQuota":0,"totalQuota":100,"percentage":0,"resetTime":1800000000123},
        "perWeek":{"percentage":0.5,"resetTime":1801000000999},
        "perBillMonth":{"usedQuota":2,"totalQuota":8,"percentage":0.25,"resetTime":1803000000001}
    }"#;
    let payload = gateway::response(StatusCode::OK, bytes).unwrap().unwrap();
    let provider = BailianProvider(Scope::CodingChina);
    let snapshot = provider.snapshot(Some(&payload)).unwrap();
    assert_eq!(snapshot.plan_name.as_deref(), Some("Lite"));
    assert_eq!(snapshot.windows.len(), 3);
    assert_eq!(snapshot.windows[0].used_raw, Some(0.0));
    assert_eq!(snapshot.windows[1].used, None);
    assert_eq!(snapshot.windows[1].reset_at, Some(1_801_000_000));
    assert_eq!(snapshot.windows[2].reset_at, Some(1_803_000_000));
    assert_eq!(provider.present(&snapshot).primary.value, Some(75.0));
}

#[test]
fn coding_keeps_partial_quota_rows_without_calculating_from_zero_cap() {
    let payload = json!({"codingPlanInstanceInfos":[
        {"status":"EXPIRED", "instanceType":"lite", "codingPlanQuotaInfo":{"perBillMonthUsedQuota":0,"perBillMonthTotalQuota":100}},
        {"status":"VALID", "instanceType":"new-tier", "codingPlanQuotaInfo":{
            "per5HourUsedQuota": 0, "per5HourTotalQuota": 0,
            "perWeekUsedQuota": "0", "perWeekTotalQuota": 300,
            "perBillMonthUsedQuota": 8, "perBillMonthTotalQuota": 4,
            "perBillMonthQuotaNextRefreshTime": 1_800_000_000
        }}
    ]});
    let snapshot = BailianProvider(Scope::CodingChina)
        .snapshot(Some(&payload))
        .unwrap();
    assert!(snapshot.plan_name.is_none());
    assert_eq!(snapshot.fidelity, Fidelity::Partial);
    assert_eq!(snapshot.status, HealthStatus::Exhausted);
    assert_eq!(snapshot.windows.len(), 3);
    assert_eq!(snapshot.windows[0].used_raw, Some(0.0));
    assert_eq!(snapshot.windows[0].limit, Some(0.0));
    assert_eq!(snapshot.windows[0].used, None);
    assert_eq!(snapshot.windows[1].limit, Some(300.0));
    assert_eq!(snapshot.windows[1].used_raw, None);
    assert_eq!(snapshot.windows[2].remaining, Some(0.0));
    assert_eq!(snapshot.windows[2].reset_at, None);
}

#[test]
fn token_quota_keeps_order_and_individual_service_resets() {
    let payload = json!({
        "per5HourPercentage":0,
        "per5HourResetTime": 1_800_000_000_123_i64,
        "per2DayPercentage":0.1,
        "per1WeekPercentage":0.75,
        "per1WeekResetTime": 1_801_000_000_999_i64,
        "per1MonthPercentage":0.125,
        "per1MonthResetTime": 1_803_000_000_001_i64,
        "per2MonthPercentage": 1.4,
        "per2MonthResetTime": 1_807_000_000_001_i64,
        "per03MonthPercentage":0.3,
        "per4MonthPercentage":"0"
    });
    let provider = BailianProvider(Scope::TokenPersonalChina);
    let snapshot = provider.snapshot(Some(&payload)).unwrap();
    let card = provider.present(&snapshot);
    assert_eq!(snapshot.fidelity, Fidelity::Partial);
    assert_eq!(card.primary.label, "每周余量");
    assert_eq!(card.primary.value, Some(25.0));
    let rows: Vec<_> = snapshot
        .windows
        .iter()
        .map(|window| {
            assert_eq!(window.unit, QuotaUnit::Percent);
            assert!(window.used_raw.is_none());
            (window.period, window.used, window.reset_at)
        })
        .collect();
    assert_eq!(
        rows,
        [
            (WindowPeriod::Hours5, Some(0.0), Some(1_800_000_000)),
            (WindowPeriod::Custom(172_800), Some(10.0), None),
            (WindowPeriod::Week, Some(75.0), Some(1_801_000_000)),
            (WindowPeriod::Month, Some(12.5), Some(1_803_000_000)),
            (WindowPeriod::Custom(5_184_000), None, Some(1_807_000_000)),
        ]
    );
}

#[test]
fn unknown_missing_and_malformed_never_display_zero_or_full() {
    let token = BailianProvider(Scope::TokenPersonalChina);
    for payload in [
        json!({"hasQuotaData":false,"per1MonthPercentage":0}),
        json!({"per5HourPercentage":-0.1,"per1WeekPercentage":"0","per1MonthPercentage":1.1}),
        json!({}),
    ] {
        let snapshot = token.snapshot(Some(&payload)).unwrap();
        let card = token.present(&snapshot);
        assert_eq!(snapshot.status, HealthStatus::Degraded);
        assert!(snapshot.windows.is_empty());
        assert_eq!(card.primary.value, None);
        assert_eq!(card.primary.health_used_percent, None);
    }
    assert!(token
        .snapshot(Some(&json!({"hasQuotaData":"false"})))
        .is_err());
    let coding = BailianProvider(Scope::CodingChina);
    assert!(coding
        .snapshot(Some(&json!({"codingPlanInstanceInfos":{}})))
        .is_err());
    assert_eq!(
        coding
            .snapshot(Some(&json!({"codingPlanInstanceInfos":[]})))
            .unwrap()
            .status,
        HealthStatus::Degraded
    );
    assert_eq!(
        token.snapshot(None).unwrap().status,
        HealthStatus::AuthExpired
    );
}

#[test]
fn bailian_known_partial_windows_render_and_never_mask_a_reliable_primary() {
    let coding = BailianProvider(Scope::CodingChina);
    let coding_payload = json!({
        "per5Hour": {"usedQuota": 0, "totalQuota": 100},
        "perWeek": {"usedQuota": 50, "resetTime": 1_900_000_000_000_i64},
        "perBillMonth": {"totalQuota": 500, "resetTime": 1_901_000_000_000_i64},
    });
    let snapshot = coding.snapshot(Some(&coding_payload)).unwrap();
    let card = coding.present(&snapshot);
    assert_eq!(card.primary.label, "5 小时余量");
    assert_eq!(card.primary.value, Some(100.0));
    let rows = serde_json::to_value(card.items).unwrap();
    assert_eq!(rows[1]["kind"], "quota");
    assert_eq!(rows[1]["used"].as_f64(), Some(50.0));
    assert!(rows[1]["limit"].is_null());
    assert!(rows[1]["used_percent"].is_null());
    assert_eq!(rows[2]["kind"], "quota");
    assert!(rows[2]["used"].is_null());
    assert_eq!(rows[2]["limit"].as_f64(), Some(500.0));
    assert_eq!(rows[2]["reset_at"], 1_901_000_000);

    let token = BailianProvider(Scope::TokenPersonalChina);
    for (flag, primary) in [(true, Some(75.0)), (false, None)] {
        let payload = json!({
            "hasQuotaData": flag,
            "per1WeekResetTime":1_900_000_000_000_i64,
            "per1MonthPercentage":0.25,
        });
        let snapshot = token.snapshot(Some(&payload)).unwrap();
        let card = token.present(&snapshot);
        assert_eq!(card.primary.value, primary);
        if !flag {
            assert_eq!(card.status, HealthStatus::Degraded);
            assert_eq!(card.items.len(), 1);
        } else {
            assert_eq!(card.primary.label, "订阅月余量");
            assert_eq!(card.items.len(), 2);
        }
        let rows = serde_json::to_value(card.items).unwrap();
        assert_eq!(rows[0]["kind"], "quota");
        assert!(rows[0]["used_percent"].is_null());
        assert!(rows[0]["used"].is_null());
        assert!(rows[0]["limit"].is_null());
        assert_eq!(rows[0]["reset_at"], 1_900_000_000);
    }
}

#[tokio::test]
async fn no_bailian_auth_or_legacy_tencent_subscription_can_be_added() {
    let addable = addable_registry();
    for id in [
        "bailian_coding_plan_cn",
        "bailian_coding_plan_intl",
        "bailian_token_plan_personal_cn",
        "tencent_token_plan",
    ] {
        assert!(!addable.iter().any(|provider| provider.id() == id));
    }
    for scope in [
        Scope::CodingChina,
        Scope::CodingInternational,
        Scope::TokenPersonalChina,
    ] {
        let provider = BailianProvider(scope);
        assert!(provider.browser_login().is_none());
        assert!(!provider.supports_local_import());
        let credential = Credential {
            data: json!({"console_access_token":"synthetic-should-not-be-used"}),
        };
        assert!(provider.fetch(&credential).await.is_err());
    }
}
