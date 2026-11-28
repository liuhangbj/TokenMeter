//! Regression cases using only in-memory payloads and loopback transport.
use super::{
    copilot::Copilot,
    ollama::Ollama,
    qoder::Qoder,
    subscriptions::{Plan, Subscription},
    *,
};
use crate::{
    commands::{account_cards_from_snapshots, save_validated_key},
    core::{
        providers::s3a::tests::{fixture, get, serve_fixture},
        scheduler, store,
    },
    s1_synthetic_tests::Isolation,
};
use chrono::{Datelike, Utc};
use serde_json::json;
use std::collections::HashMap;

const KEY: &str = "synthetic-s4-read";
const BEARER: &str = "Bearer synthetic-s4-read";
const GH_BEARER: &str = "Bearer github_pat_synthetic-s4";
const GO: &str = "GET /inference/go/v1/usage HTTP/1.1";
const CLINE_ID: &str = "GET /api/v1/users/me HTTP/1.1";
const CLINE_PLAN: &str = "GET /api/v1/users/me/plan/usage-limits HTTP/1.1";
const OLLAMA: &str = "GET /api/balance HTTP/1.1";
const QODER_SHARED: &str =
    "GET /v1/organizations/org_synthetic/resource-packages?maxResults=20 HTTP/1.1";
const QODER_SHARED_PAGE: &str = "GET /v1/organizations/org_synthetic/resource-packages?maxResults=20&nextToken=a%2Bb%2F%3D HTTP/1.1";
const QODER_SERVICE: &str =
    "GET /v1/organizations/org_synthetic/service-accounts/resource-packages?maxResults=20 HTTP/1.1";
const GH_ID: &str = "GET /user HTTP/1.1";
const RESET: &str = "2099-11-30T00:00:00Z";

fn cred(data: Value) -> Credential {
    Credential { data }
}

fn fields(data: Value) -> HashMap<String, String> {
    serde_json::from_value(data).unwrap()
}

fn scoped_cred(provider: &dyn Provider) -> Credential {
    provider
        .credential_read_scope()
        .unwrap()
        .prepare(&fields(json!({"read_key":KEY})))
        .unwrap()
}

fn go_good() -> Value {
    json!({"usage":{
        "rolling":{"status":"ok","percent":30,"resetsAt":RESET},
        "weekly":{"status":"rate-limited","percent":100,"resetsAt":RESET},
        "monthly":{"status":"ok","percent":50,"resetsAt":RESET}
    }})
}

fn cline_good() -> Value {
    json!({"data":{"limits":[
        {"type":"five_hour","percentUsed":0},
        {"type":"weekly","percentUsed":13.125,"resetsAt":RESET},
        {"type":"monthly","percentUsed":null,"resetsAt":RESET}
    ]}})
}

fn qoder_cred(scope: &str) -> Credential {
    cred(json!({"organization_id":"org_synthetic","organization_key":KEY,"package_scope":scope}))
}

fn shared_page(id: &str, amount: Value, next: Option<&str>) -> Value {
    json!({"organizationId":"org_synthetic","nextToken":next,"resourcePackages":[{
        "id":id,"name":"合成的团队积分资源包","unit":"credits","remainingValue":amount,
        "status":"suspended","expiresAt":RESET
    }]})
}

fn period() -> (i32, u32) {
    let now = Utc::now();
    (now.year(), now.month())
}

fn github_report_path() -> &'static str {
    static PATH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let (year,month)=period();
        format!("GET /users/synthetic-user/settings/billing/ai_credit/usage?year={year}&month={month} HTTP/1.1")
    })
}

fn github_report(year: i32, month: u32) -> Value {
    json!({"user":"Synthetic-User","timePeriod":{"year":year,"month":month},"usageItems":[
        {"product":"Copilot AI Credits","unitType":"ai-credits","grossQuantity":"100.125","netQuantity":20},
        {"product":"Copilot","unitType":"ai-credits","grossQuantity":"1.25e-1"}
    ]})
}

#[tokio::test]
async fn go_uses_the_documented_read_route_and_retains_three_distinct_windows() {
    let (http, server) = fixture(vec![get(GO, BEARER, 200, go_good())]).await;
    let provider = Subscription {
        http: Some(http),
        plan: Plan::Go,
    };
    let snapshot = provider.fetch(&scoped_cred(&provider)).await.unwrap();
    assert_eq!(
        snapshot
            .windows
            .iter()
            .map(|window| window.used)
            .collect::<Vec<_>>(),
        [Some(30.0), Some(100.0), Some(50.0)]
    );
    for window in &snapshot.windows {
        assert_eq!(window.reset_at, instant(&json!(RESET)));
    }
    let card = provider.present(&snapshot);
    assert_eq!(card.status, HealthStatus::Exhausted);
    assert_eq!(card.primary.value, Some(0.0));
    assert_eq!(snapshot.fidelity, Fidelity::Exact);
    server.await.unwrap();
}

#[test]
fn go_preserves_reset_without_correcting_invalid_or_conflicting_meter_values() {
    let provider = Subscription::go();
    let payload = json!({"usage":{
        "rolling":{"status":"ok","percent":"100.0000000000000001","resetsAt":RESET},
        "weekly":{"status":"rate-limited","percent":30,"resetsAt":RESET},
        "monthly":{"status":"ok","percent":0.5}
    },"balance":1000});
    let snapshot = provider.read_go(&payload);
    assert_eq!(snapshot.windows.len(), 2);
    assert!(snapshot
        .windows
        .iter()
        .all(|window| window.used.is_none() && window.reset_at.is_some()));
    assert_eq!(provider.present(&snapshot).primary.value, None);
    assert_eq!(snapshot.status, HealthStatus::Unknown);
}

#[tokio::test]
async fn cline_matches_identity_before_allowance_and_distinguishes_absence() {
    let (http, server) = fixture(vec![
        get(CLINE_ID, BEARER, 200, json!({"data":{"id":"other-user"}})),
        get(
            CLINE_ID,
            BEARER,
            200,
            json!({"data":{"id":"expected-user"}}),
        ),
        get(CLINE_PLAN, BEARER, 200, cline_good()),
        get(
            CLINE_ID,
            BEARER,
            200,
            json!({"data":{"id":"expected-user"}}),
        ),
        get(
            CLINE_PLAN,
            BEARER,
            404,
            json!({"error":"synthetic-raw-marker"}),
        ),
    ])
    .await;
    let provider = Subscription {
        http: Some(http),
        plan: Plan::Cline,
    };
    let binding = cred(json!({"read_key":KEY,"user_id":"expected-user"}));
    assert!(provider.fetch(&binding).await.is_err());
    let snapshot = provider.fetch(&binding).await.unwrap();
    assert_eq!(snapshot.windows[0].used, Some(0.0));
    assert_eq!(snapshot.windows[2].used, None);
    assert_eq!(snapshot.windows[2].reset_at, instant(&json!(RESET)));
    assert_eq!(provider.present(&snapshot).primary.value, Some(86.875));
    let no_plan = provider.fetch(&binding).await.unwrap();
    assert_eq!(no_plan.status, HealthStatus::Unknown);
    assert!(validate_window_snapshot(no_plan).is_err());
    server.await.unwrap();
}

#[test]
fn cline_rejects_duplicate_or_out_of_domain_measurements() {
    let provider = Subscription::cline();
    let snapshot = provider
        .read_cline(&json!({"limits":[
            {"type":"five_hour","percentUsed":10},
            {"type":"five_hour","percentUsed":99},
            {"type":"weekly","percentUsed":"1e1","resetsAt":RESET},
            {"type":"monthly","percentUsed":"-1e-20","resetsAt":RESET}
        ]}))
        .unwrap();
    assert_eq!(snapshot.windows.len(), 2);
    assert_eq!(snapshot.windows[0].used, Some(10.0));
    assert_eq!(snapshot.windows[1].used, None);
    assert_eq!(snapshot.windows[1].reset_at, instant(&json!(RESET)));
}

#[test]
fn cline_preserves_independent_consensus_and_reads_its_baseline_epoch_forms() {
    let provider = Subscription::cline();
    let snapshot = provider
        .read_cline(&json!({"limits":[
            {"type":"five_hour","percentUsed":15,"resetsAt":1900000000000_i64},
            {"type":"five_hour","percentUsed":"1.5e1","resetsAt":"1900000000"},
            {"type":"weekly","percentUsed":20,"resetsAt":RESET},
            {"type":"weekly","percentUsed":70,"resetsAt":RESET},
            {"type":"monthly","percentUsed":15,"resetsAt":"1900000000"}
        ]}))
        .unwrap();
    let data: Vec<_> = snapshot
        .windows
        .iter()
        .map(|row| (row.used, row.reset_at))
        .collect();
    assert_eq!(
        data,
        [
            (Some(15.0), Some(1900000000)),
            (None, instant(&json!(RESET))),
            (Some(15.0), Some(1900000000)),
        ]
    );
    let conflict = provider
        .read_cline(&json!({"limits":[
            {"type":"weekly","percentUsed":20,"resetsAt":"1900000000"},
            {"type":"weekly","percentUsed":20,"resetsAt":RESET}
        ]}))
        .unwrap();
    assert_eq!(conflict.windows[0].used, Some(20.0));
    assert_eq!(conflict.windows[0].reset_at, None);
}

#[test]
fn cline_keeps_fractional_epoch_resets_without_rounding_across_bounds() {
    let provider = Subscription::cline();
    for (wire, expected) in [
        ("1900000000.875", Some(1_900_000_000)),
        (r#""1900000000.875""#, Some(1_900_000_000)),
        ("1900000000875.0", Some(1_900_000_000)),
        (r#""1900000000875.0""#, Some(1_900_000_000)),
        ("1.900000000875e9", Some(1_900_000_000)),
        (r#"" +001900000000.875 ""#, Some(1_900_000_000)),
        ("1900000000.999999999999", Some(1_900_000_000)),
        ("253402300799999.0", Some(253_402_300_799)),
        ("253402300799999.000000001", None),
        ("999999999.999999999999", None),
        ("9999999999.0001", None),
        ("999999999999.999", None),
        ("-1900000000.875", None),
        (r#""1900000000.8.75""#, None),
        ("0", None),
    ] {
        let time: Value = serde_json::from_str(wire).unwrap();
        let snapshot = provider
            .read_cline(&json!({"limits":[{"type":"weekly","percentUsed":13,"resetsAt":time}]}))
            .unwrap();
        assert_eq!(snapshot.windows[0].reset_at, expected, "{wire}");
        assert_eq!(snapshot.windows[0].used, Some(13.0), "{wire}");
    }
    let go = Subscription::go().read_go(&json!({"usage":{
        "weekly":{"status":"ok","percent":13,"resetsAt":"1900000000.875"}
    }}));
    assert_eq!(go.windows[0].reset_at, None);
}

#[tokio::test]
async fn qoder_shared_pages_keep_exact_nominal_amount_and_expiry_separate() {
    let large = "340282366920938463463.374607431768211456";
    let (http, server) = fixture(vec![
        get(
            QODER_SHARED,
            BEARER,
            200,
            shared_page("package-a", json!(large), Some("a+b/=")),
        ),
        get(
            QODER_SHARED_PAGE,
            BEARER,
            200,
            shared_page("package-b", Value::Null, None),
        ),
    ])
    .await;
    let provider = Qoder { http: Some(http) };
    let snapshot = provider
        .fetch(&qoder_cred("organization_shared"))
        .await
        .unwrap();
    let common = provider.present(&snapshot);
    assert_eq!(common.status, HealthStatus::Unknown);
    assert!(common.primary.value.is_none() && common.primary.exact_decimal.is_none());
    let items = serde_json::to_value(common.items).unwrap();
    assert_eq!(items[0]["exact_decimal"], large);
    assert!(items[0]["label"].as_str().unwrap().contains("已暂停"));
    assert_eq!(items[0]["expires_at"], instant(&json!(RESET)).unwrap());
    assert!(items[1]["exact_decimal"].is_null());
    assert_eq!(items[1]["expires_at"], instant(&json!(RESET)).unwrap());
    server.await.unwrap();
}

#[tokio::test]
async fn qoder_service_scope_does_not_aggregate_or_report_invalid_duplicate_pages() {
    let service = json!({"resourcePackages":[
        {"id":"service-a","quotaKey":"big_model_credits","targetId":"","unit":"credits","remainingValue":50},
        {"id":"service-b","quotaKey":"big_model_credits","targetId":"opaque-member","unit":"credits","remainingValue":0}
    ]});
    let (http, server) = fixture(vec![
        get(QODER_SERVICE, BEARER, 200, service),
        get(
            QODER_SHARED,
            BEARER,
            200,
            shared_page("same", json!(5), Some("a+b/=")),
        ),
        get(
            QODER_SHARED_PAGE,
            BEARER,
            200,
            shared_page("same", json!(1), None),
        ),
        get(
            QODER_SHARED,
            BEARER,
            200,
            json!({"organizationId":"different","resourcePackages":[]}),
        ),
    ])
    .await;
    let provider = Qoder { http: Some(http) };
    assert!(provider.fetch(&cred(json!({"organization_id":"../org","organization_key":KEY,"package_scope":"organization_shared"}))).await.is_err());
    let snapshot = provider
        .fetch(&qoder_cred("service_accounts"))
        .await
        .unwrap();
    let card = provider.present(&snapshot);
    assert!(card.primary.exact_decimal.is_none());
    let rendered = serde_json::to_string(&card).unwrap();
    assert!(rendered.contains("服务账号共享包") && rendered.contains("绑定的服务账号专用包"));
    assert!(!rendered.contains("opaque-member"));
    for _ in 0..2 {
        assert!(provider
            .fetch(&qoder_cred("organization_shared"))
            .await
            .is_err());
    }
    server.await.unwrap();
}

#[tokio::test]
async fn qoder_preserves_service_names_and_disambiguates_only_when_needed() {
    let named = |id, name, target| {
        json!({
            "id":id,"name":name,"targetId":target,"quotaKey":"big_model_credits",
            "status":"active","unit":"credits","remainingValue":50,"expiresAt":RESET
        })
    };
    let (http, server) = fixture(vec![get(
        QODER_SERVICE,
        BEARER,
        200,
        json!({
            "resourcePackages":[
                named("first","Batch Team","opaque-target-a"),
                named("second","Index Team","opaque-target-b"),
                named("third","Same",""),
                named("fourth","Same",""),
                named("fifth","opaque-target-c","opaque-target-c"),
                named("sixth","Unsafe\u{202e}name","")
            ]
        }),
    )])
    .await;
    let provider = Qoder { http: Some(http) };
    let snapshot = provider
        .fetch(&qoder_cred("service_accounts"))
        .await
        .unwrap();
    let rows = serde_json::to_value(provider.present(&snapshot).items).unwrap();
    let labels: Vec<_> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["label"].as_str().unwrap())
        .collect();
    assert_eq!(
        labels[0],
        "Batch Team · 绑定的服务账号专用包 · 有效状态 · 名义剩余"
    );
    assert_eq!(
        labels[1],
        "Index Team · 绑定的服务账号专用包 · 有效状态 · 名义剩余"
    );
    assert!(labels[2].contains("Same · 服务账号共享包"));
    assert_ne!(labels[2], labels[3]);
    assert!(labels[4].starts_with("绑定的服务账号专用包"));
    assert!(!labels
        .iter()
        .any(|label| label.contains("opaque-target") || label.contains("Unsafe")));
    server.await.unwrap();
}

#[tokio::test]
async fn qoder_omits_display_names_containing_the_bound_target_id() {
    let rows = [
        ("synthetic-member-44", "synthetic-member-44 Build"),
        ("synthetic-member-44", "Build team (synthetic-member-44)"),
        ("synthetic-member-44", "Build synthetic-member-44"),
        ("synthetic-member-44", "Release team"),
        ("another-synthetic-member", "Release team"),
        ("", "Shared services"),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (target, name))| {
        json!({
            "id":format!("synthetic-pkg-{index}"),"name":name,"targetId":target,
            "quotaKey":"big_model_credits","unit":"credits","remainingValue":9,"expiresAt":RESET
        })
    })
    .collect::<Vec<_>>();
    let (http, server) = fixture(vec![get(
        QODER_SERVICE,
        BEARER,
        200,
        json!({"resourcePackages":rows}),
    )])
    .await;
    let provider = Qoder { http: Some(http) };
    let snapshot = provider
        .fetch(&qoder_cred("service_accounts"))
        .await
        .unwrap();
    let items = serde_json::to_value(provider.present(&snapshot).items).unwrap();
    for index in 0..3 {
        let label = items[index]["label"].as_str().unwrap();
        assert!(label.starts_with(&format!("绑定的服务账号专用包 · {} · ", index + 1)));
        assert_eq!(items[index]["exact_decimal"], "9");
        assert_eq!(items[index]["expires_at"].as_i64(), instant(&json!(RESET)));
    }
    assert!(!items.to_string().contains("synthetic-member-44"));
    assert!(items[3]["label"]
        .as_str()
        .unwrap()
        .starts_with("Release team · "));
    assert!(items[4]["label"]
        .as_str()
        .unwrap()
        .starts_with("Release team · "));
    assert_ne!(items[3]["label"], items[4]["label"]);
    assert!(items[5]["label"]
        .as_str()
        .unwrap()
        .starts_with("Shared services · 服务账号共享包"));
    server.await.unwrap();
}

fn ollama_month() -> Value {
    json!({"included":{"balance_usd":"12.34567890123456789","allowance_usd":1000,
        "period":{"from":"2020-11-01T00:00:00Z","until":RESET}},
        "purchased":{"balance_usd":2}})
}

#[tokio::test]
async fn ollama_reads_only_balance_and_keeps_paid_credit_out_of_the_included_pool() {
    let (http, server) = fixture(vec![get(OLLAMA, BEARER, 200, ollama_month())]).await;
    let provider = Ollama { http: Some(http) };
    let snapshot = provider.fetch(&scoped_cred(&provider)).await.unwrap();
    let card = provider.present(&snapshot);
    assert_eq!(card.primary.unit, Some(QuotaUnit::Currency("USD".into())));
    assert_eq!(
        String::from(card.primary.exact_decimal.unwrap()),
        "12.34567890123456789"
    );
    assert_eq!(snapshot.windows[0].reset_at, instant(&json!(RESET)));
    let items = serde_json::to_value(card.items).unwrap();
    assert!(items
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["label"] == "另购剩余用量积分"
            && row["unit"] == json!({"Currency":"USD"})
            && row["exact_decimal"] == "2"));
    server.await.unwrap();
}

#[test]
fn ollama_legacy_and_reports_do_not_fabricate_new_plan_units_or_health() {
    let provider = Ollama::default();
    let old = provider
        .read_balance(&json!({"included":{
        "weekly":{"remaining_percent":0,"resets_at":RESET},
        "session":{"remaining_percent":80}
    },"purchased":{"balance_usd":1}}))
        .unwrap();
    assert_eq!(old.windows[0].used, Some(20.0));
    assert_eq!(old.windows[1].used, Some(100.0));
    assert_eq!(old.status, HealthStatus::Unknown);
    let raw = provider
        .read_balance(&json!({"limits":{"weekly":{"usage":1}},"series":[{"request_count":40}]}))
        .unwrap();
    assert!(raw.windows.is_empty() && raw.credits.is_none());
    let conflict = provider
        .read_balance(&json!({"included":{"balance_usd":51,"allowance_usd":50,
                "period":{"from":"2020-11-01T00:00:00Z","until":RESET}}}))
        .unwrap();
    assert!(conflict.credits.is_none() && conflict.windows[0].used.is_none());
    assert_eq!(conflict.windows[0].reset_at, instant(&json!(RESET)));
}

#[test]
fn ollama_preserves_raw_amounts_when_checked_arithmetic_exceeds_its_range() {
    let provider = Ollama::default();
    let balance = "340282366920938463463.374607431768211456";
    let cap = "999999999999999999999.999999999999999999";
    let snapshot = provider
        .read_balance(&json!({"included":{
            "balance_usd":balance,"allowance_usd":cap,
            "period":{"from":"2020-11-01T00:00:00Z","until":RESET}
        }}))
        .unwrap();
    assert_eq!(snapshot.windows[0].used, None);
    assert_eq!(snapshot.windows[0].reset_at, instant(&json!(RESET)));
    assert_eq!(snapshot.status, HealthStatus::Unknown);
    let card = provider.present(&snapshot);
    assert_eq!(String::from(card.primary.exact_decimal.unwrap()), balance);
    let items = serde_json::to_value(card.items).unwrap();
    assert!(items.as_array().unwrap().iter().any(|row| {
        row["label"] == "本期套餐用量积分上限" && row["exact_decimal"] == cap
    }));
}

#[test]
fn ollama_checks_a_half_open_period_and_keeps_independent_credit() {
    let provider = Ollama::default();
    let now = "2026-11-27T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
    let until = "2026-11-28T00:00:00Z";
    for (start, end, current) in [
        ("2026-11-27T08:00:00+08:00", until, true),
        ("2026-11-26T00:00:00Z", "2026-11-27T00:00:00Z", false),
        ("2026-11-27T00:00:00.001Z", until, false),
        (until, "2026-11-26T00:00:00Z", false),
        ("2001-01-01T00:00:00Z", "2001-02-01T00:00:00Z", false),
        ("2099-01-01T00:00:00Z", "2099-02-01T00:00:00Z", false),
        ("unparseable", until, false),
    ] {
        let payload = json!({"included":{"balance_usd":1,"allowance_usd":100,
            "period":{"from":start,"until":end}},"purchased":{"balance_usd":50}});
        let snapshot = provider.read_balance_at(&payload, now).unwrap();
        let card = provider.present(&snapshot);
        let primary = card.primary.exact_decimal.map(String::from);
        assert_eq!(primary.as_deref(), current.then_some("1"));
        assert_eq!(card.primary.health_used_percent, current.then_some(99.0));
        assert_eq!(
            card.status,
            if current {
                HealthStatus::Ok
            } else {
                HealthStatus::Unknown
            }
        );
        assert_eq!(snapshot.windows.len(), usize::from(current));
        let rows = serde_json::to_value(card.items).unwrap();
        assert!(rows.as_array().unwrap().iter().any(|row| {
            row["label"] == "另购剩余用量积分" && row["exact_decimal"] == "50"
        }));
    }
}

#[tokio::test]
async fn copilot_binds_numeric_identity_and_displays_only_personal_billing_usage() {
    let (year, month) = period();
    let (http, server) = fixture(vec![
        get(
            GH_ID,
            GH_BEARER,
            200,
            json!({"id":124,"login":"synthetic-user"}),
        ),
        get(
            GH_ID,
            GH_BEARER,
            200,
            json!({"id":123,"login":"synthetic-user"}),
        ),
        get(
            github_report_path(),
            GH_BEARER,
            200,
            github_report(year, month),
        ),
    ])
    .await;
    let provider = Copilot { http: Some(http) };
    let credential = cred(json!({"read_key":"github_pat_synthetic-s4","github_user_id":"123"}));
    assert!(provider.fetch(&credential).await.is_err());
    let snapshot = provider.fetch(&credential).await.unwrap();
    let card = provider.present(&snapshot);
    assert_eq!(snapshot.status, HealthStatus::Unknown);
    assert!(card.primary.value.is_none() && card.primary.exact_decimal.is_none());
    assert!(snapshot.windows.is_empty());
    let lines = serde_json::to_value(card.items).unwrap();
    assert_eq!(lines[0]["label"], "个人账单本月 AI 用量");
    assert_eq!(lines[0]["exact_decimal"], "100.25");
    server.await.unwrap();
}

#[test]
fn copilot_report_does_not_mix_month_user_or_org() {
    let provider = Copilot::default();
    let report = github_report(2026, 11);
    assert!(provider
        .read_report(&report, "another-user", 2026, 11)
        .is_err());
    assert!(provider
        .read_report(&report, "synthetic-user", 2026, 10)
        .is_err());
    let mut report = report;
    report["organization"] = json!("synthetic-team");
    assert!(provider
        .read_report(&report, "synthetic-user", 2026, 11)
        .is_err());
    report.as_object_mut().unwrap().remove("organization");
    report["usageItems"] = json!([]);
    let snapshot = provider
        .read_report(&report, "synthetic-user", 2026, 11)
        .unwrap();
    assert!(provider.present(&snapshot).items.is_empty());
}

#[test]
fn copilot_checks_top_level_report_filters() {
    let provider = Copilot::default();
    let complete = github_report(2026, 11);
    for (field, value) in [
        ("model", json!("ModelOne")),
        ("product", json!("Actions")),
        ("model", json!(123)),
    ] {
        let mut report = complete.clone();
        report[field] = value;
        assert!(provider
            .read_report(&report, "synthetic-user", 2026, 11)
            .is_err());
    }
    let mut report = complete;
    report["product"] = json!("Copilot");
    assert!(provider
        .read_report(&report, "synthetic-user", 2026, 11)
        .is_err());
    report["usageItems"][0]["product"] = json!("Copilot");
    let snapshot = provider
        .read_report(&report, "synthetic-user", 2026, 11)
        .unwrap();
    let items = serde_json::to_value(provider.present(&snapshot).items).unwrap();
    assert_eq!(items[0]["label"], "个人账单已识别的本月 AI 用量");
    report["usageItems"][1]["product"] = json!("Actions");
    assert!(provider
        .read_report(&report, "synthetic-user", 2026, 11)
        .is_err());
}

#[test]
fn copilot_totals_exactly_across_u128_and_preserves_rows_for_true_overflow() {
    let provider = Copilot::default();
    let mut report = github_report(2026, 11);
    report["usageItems"][0]["grossQuantity"] = json!("340282366920938463463.374607431768211456");
    report["usageItems"][1]["grossQuantity"] = json!("1e-18");
    let read = |payload: &Value| {
        let snapshot = provider
            .read_report(payload, "synthetic-user", 2026, 11)
            .unwrap();
        assert_eq!(snapshot.status, HealthStatus::Unknown);
        assert!(snapshot.last_error.is_none());
        serde_json::to_value(provider.present(&snapshot).items).unwrap()
    };
    assert_eq!(
        read(&report)[0]["exact_decimal"],
        "340282366920938463463.374607431768211457"
    );
    report["usageItems"][0]["grossQuantity"] = json!("999999999999999999999.999999999999999998");
    assert_eq!(
        read(&report)[0]["exact_decimal"],
        "999999999999999999999.999999999999999999"
    );
    report["usageItems"][0]["grossQuantity"] = json!("999999999999999999999.999999999999999999");
    let rows = read(&report);
    assert_eq!(
        rows[0]["exact_decimal"],
        "999999999999999999999.999999999999999999"
    );
    assert_eq!(rows[1]["exact_decimal"], "0.000000000000000001");
    assert!(rows
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["label"].as_str().unwrap().contains("总量未知")));
}

#[tokio::test]
async fn standard_store_and_scheduler_handle_validated_save_cold_errors_recovery_and_deletion() {
    let isolation = Isolation::new().await;
    let (http, server) = fixture(vec![
        get(GO, BEARER, 401, json!({"error":"synthetic-raw-marker"})),
        get(GO, BEARER, 403, json!({"error":"synthetic-raw-marker"})),
        get(GO, BEARER, 200, go_good()),
        get(GO, BEARER, 429, json!({"error":"synthetic-raw-marker"})),
        get(GO, BEARER, 200, go_good()),
    ])
    .await;
    let provider = Subscription {
        http: Some(http),
        plan: Plan::Go,
    };
    for _ in 0..2 {
        let error = save_validated_key(&provider, fields(json!({"read_key":KEY})))
            .await
            .unwrap_err();
        assert!(!error.contains("synthetic-raw-marker"));
        assert!(store::configured_accounts().is_empty());
    }
    let id = save_validated_key(&provider, fields(json!({"read_key":KEY})))
        .await
        .unwrap();
    let disk = std::fs::read_to_string(isolation.path.path().join("credentials.json")).unwrap();
    assert!(!disk.contains(KEY));
    let cache = scheduler::new_snapshots();
    scheduler::fetch_one(&cache, &provider, &id, None).await;
    let stale = cache.read().unwrap()[&id].clone();
    assert_eq!(stale.status, HealthStatus::NetworkError);
    let cold = &account_cards_from_snapshots(&[stale.as_ref().clone()])[0];
    assert_eq!(cold.query_scope, Some(presentation::QueryScope::Credential));
    assert!(cold.account_label.is_none() && cold.primary.value.is_none());
    assert!(!stale
        .last_error
        .as_deref()
        .unwrap()
        .contains("synthetic-raw-marker"));
    scheduler::fetch_one(&cache, &provider, &id, Some(stale)).await;
    let snapshot = cache.read().unwrap()[&id].as_ref().clone();
    assert_eq!(
        account_cards_from_snapshots(&[snapshot])[0].primary.value,
        Some(0.0)
    );
    scheduler::delete_account(&cache, &id).unwrap();
    scheduler::fetch_one(&cache, &provider, &id, None).await;
    assert!(cache.read().unwrap().is_empty());
    server.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_normalized_key_saves_once_and_other_keys_do_not_merge() {
    let isolation = Isolation::new().await;
    let (http, server) = fixture(vec![
        get(GO, BEARER, 200, go_good()),
        get(GO, BEARER, 200, go_good()),
        get(GO, "Bearer second-synthetic-key", 200, go_good()),
    ])
    .await;
    let provider = Arc::new(Subscription {
        http: Some(http),
        plan: Plan::Go,
    });
    let mut saves = Vec::new();
    for key in [KEY.to_string(), format!(" {KEY}\t")] {
        let provider = provider.clone();
        saves.push(tokio::spawn(async move {
            save_validated_key(provider.as_ref(), fields(json!({"read_key":key}))).await
        }));
    }
    let results = [
        saves.remove(0).await.unwrap(),
        saves.remove(0).await.unwrap(),
    ];
    let first = results
        .iter()
        .find_map(|value| value.as_ref().ok())
        .unwrap();
    assert_eq!(results.iter().filter(|value| value.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .find_map(|value| value.as_ref().err())
            .unwrap(),
        "此范围的查询凭证已添加"
    );
    let second = save_validated_key(
        provider.as_ref(),
        fields(json!({"read_key":"second-synthetic-key"})),
    )
    .await
    .unwrap();
    assert_ne!(first, &second);
    assert_eq!(store::configured_accounts().len(), 2);
    let raw = std::fs::read_to_string(isolation.path.path().join("credentials.json")).unwrap();
    for secret in [KEY, "second-synthetic-key", "go_subscription_usage"] {
        assert!(!raw.contains(secret));
    }
    for id in [first, &second] {
        assert_eq!(id.strip_prefix("opencode_go#").unwrap().len(), 22);
        let credential = store::load_versioned(id).unwrap().unwrap().credential;
        assert_eq!(credential.data.as_object().unwrap().len(), 2);
    }
    server.await.unwrap();
}

#[tokio::test]
async fn deleting_and_recreating_key_scope_drops_a_late_result_without_reusing_the_slot() {
    let _isolation = Isolation::new().await;
    let (entered, started) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    let (http, server) =
        serve_fixture(vec![get(GO, BEARER, 200, go_good())], Some((entered, wait))).await;
    let provider = Subscription {
        http: Some(http),
        plan: Plan::Go,
    };
    let scope = provider.credential_read_scope().unwrap();
    let credential = scoped_cred(&provider);
    let old = store::create_scoped_credential(provider.id(), scope, &credential).unwrap();
    let cache = scheduler::new_snapshots();
    let (_, new) = tokio::join!(scheduler::fetch_one(&cache, &provider, &old, None), async {
        started.await.unwrap();
        scheduler::delete_account(&cache, &old).unwrap();
        let new = store::create_scoped_credential(provider.id(), scope, &credential).unwrap();
        assert_ne!(old, new);
        let mut fresh = provider.read_go(&go_good());
        fresh.fetched_at = 23;
        scheduler::publish_snapshot(&cache, &new, fresh);
        resume.send(()).unwrap();
        new
    });
    let snapshots = cache.read().unwrap();
    assert!(snapshots.get(&old).is_none());
    assert_eq!(snapshots[&new].fetched_at, 23);
    drop(snapshots);
    server.await.unwrap();
}

#[tokio::test]
async fn scope_rejects_injected_fields_and_credentials_bound_to_another_resource() {
    let (http, server) = fixture(vec![]).await;
    let go = Subscription {
        http: Some(http),
        plan: Plan::Go,
    };
    for input in [
        json!({"read_key":KEY,"origin":"https://example.invalid"}),
        json!({"read_key":KEY,"region":"cn"}),
        json!({"read_key":"key\r\nHeader:value"}),
    ] {
        assert!(save_validated_key(&go, fields(input)).await.is_err());
    }
    assert!(go.fetch(&scoped_cred(&Ollama::default())).await.is_err());
    assert!(go.fetch(&cred(json!({"read_key":KEY}))).await.is_err());
    let cline = Subscription::cline();
    let card = cline.present(&cline.read_cline(&cline_good()).unwrap());
    assert!(serde_json::to_value(card)
        .unwrap()
        .get("query_scope")
        .is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn registry_never_enables_s4_import_or_http_in_production() {
    let _isolation = Isolation::new().await;
    let names = [
        "opencode_go",
        "cline_pass",
        "ollama_cloud",
        "qoder_organization",
        "github_copilot_billing",
    ];
    for id in names {
        assert!(!addable_registry().iter().any(|p| p.id() == id));
        let provider = registry().into_iter().find(|p| p.id() == id).unwrap();
        assert!(provider.detect_local().await.is_none() && provider.browser_login().is_none());
        assert!(
            save_validated_key(provider.as_ref(), fields(json!({"read_key":KEY})))
                .await
                .is_err()
        );
    }
    assert!(store::configured_accounts().is_empty());
}

pub(crate) async fn cards() -> Result<Vec<ProviderSnapshot>> {
    let (http, server) = fixture(vec![get(
        QODER_SHARED,
        BEARER,
        200,
        shared_page(
            "synthetic-package",
            json!("340282366920938463463.374607431768211456"),
            None,
        ),
    )])
    .await;
    let qoder = Qoder { http: Some(http) }
        .fetch(&qoder_cred("organization_shared"))
        .await?;
    server.await?;
    let (year, month) = period();
    let copilot = Copilot::default().read_report(
        &github_report(year, month),
        "synthetic-user",
        year,
        month,
    )?;
    let mut cards = vec![
        qoder,
        Subscription::go().read_go(&go_good()),
        Subscription::cline().read_cline(&cline_good())?,
        Ollama::default().read_balance(&ollama_month())?,
        copilot,
    ];
    for snapshot in &mut cards {
        snapshot.account_id = format!("{}:synthetic-tm-s4", snapshot.provider_id);
    }
    let mut denied = access_failure(&Ollama::default(), reqwest::StatusCode::FORBIDDEN).unwrap();
    denied.account_id = "ollama_cloud:synthetic-tm-s4-denied".into();
    cards.push(denied);
    let mut old = Ollama::default().read_balance(&json!({
        "included":{
            "session":{"remaining_percent":0,"resets_at":RESET},
            "weekly":{"remaining_percent":80,"resets_at":RESET}
        },
        "purchased":{"balance_usd":50}
    }))?;
    old.account_id = "ollama_cloud:synthetic-tm-s4-legacy".into();
    cards.push(old);
    let mut extreme = Ollama::default().read_balance(&json!({
        "included":{
            "balance_usd":"999999999999999999999.999999999999999999",
            "period":{"from":"2020-11-01T00:00:00Z","until":RESET}
        }
    }))?;
    extreme.account_id = "ollama_cloud:synthetic-tm-s4-extreme".into();
    cards.push(extreme);
    Ok(cards)
}
