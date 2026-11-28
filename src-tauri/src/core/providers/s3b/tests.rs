//! Loopback tests and documented synthetic cases. No existing user data or CLI.

use super::{antigravity::Antigravity, cursor::Cursor, kiro::Kiro, *};
use crate::{
    commands::{account_cards_from_snapshots, save_validated_key},
    core::{
        providers::s3a::tests::{fixture, get, Reply},
        scheduler, store,
    },
    s1_synthetic_tests::Isolation,
};
use serde_json::json;
use std::collections::HashMap;

const CURSOR_PERSONAL: &str = "POST /aiserver.v1.DashboardService/GetCurrentPeriodUsage HTTP/1.1";
const CURSOR_TEAM: &str = "POST /teams/spend HTTP/1.1";
const CURSOR_BIND: &str = "GET /teams/model-access/configuration HTTP/1.1";
const BASIC: &str = "Basic c3ludGhldGljLXRlYW06";
const BEARER: &str = "Bearer synthetic-access";
const MEMBER: &str = "user_synthetic_member";
const US_PROFILE: &str = "arn:aws:codewhisperer:us-east-1:123456789012:profile/synthetic-us";
const EU_PROFILE: &str = "arn:aws:codewhisperer:eu-central-1:123456789012:profile/synthetic-eu";
const US_USAGE: &str = "POST /?origin=AI_EDITOR&isEmailRequired=true&profileArn=arn%3Aaws%3Acodewhisperer%3Aus-east-1%3A123456789012%3Aprofile%2Fsynthetic-us HTTP/1.1";
const EU_USAGE: &str = "POST /?origin=AI_EDITOR&isEmailRequired=true&profileArn=arn%3Aaws%3Acodewhisperer%3Aeu-central-1%3A123456789012%3Aprofile%2Fsynthetic-eu HTTP/1.1";
const GOOGLE_ID: &str = "GET /v1/userinfo HTTP/1.1";
const GOOGLE_QUOTA: &str = "POST /v1internal:retrieveUserQuotaSummary HTTP/1.1";

fn credential(data: Value) -> Credential {
    Credential { data }
}

fn post(
    path: &'static str,
    auth: &'static str,
    marker: &'static str,
    status: u16,
    body: Value,
) -> Reply {
    let mut expected = get(path, auth, status, body);
    expected.form_marker = Some(marker);
    expected
}

fn personal_credential(scope: &str) -> Credential {
    credential(
        json!({"subject":"synthetic-subject","access_token":"synthetic-access",
        "billing_scope":scope}),
    )
}

fn team_fields() -> HashMap<String, String> {
    [
        ("team_key", "synthetic-team"),
        ("team_id", "42"),
        ("member_id", MEMBER),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .collect()
}

fn member_spend() -> Value {
    json!({"userId":MEMBER,"spendCents":2450.125487,"overallSpendCents":3200.750456,
        "effectivePerUserLimitDollars":50,"name":"synthetic-private-name"})
}

fn spending(entries: Value, pages: usize) -> Value {
    json!({"teamMemberSpend":entries,"totalPages":pages,"subscriptionCycleStart":1_900_000_000_000_i64})
}

fn team_identity(id: u64) -> Reply {
    get(
        CURSOR_BIND,
        BASIC,
        200,
        json!({"teamId":id,"state":"unrestricted"}),
    )
}

#[tokio::test]
async fn cursor_personal_month_uses_only_verified_legacy_pool_and_safe_fallbacks() {
    let replies = [
        (
            json!({"totalPercentUsed":35,"limit":100,"includedSpend":35,
            "autoPercentUsed":97,"apiPercentUsed":90}),
            Some(65.0),
            3,
        ),
        (
            json!({"limit":200,"remaining":150,"totalSpend":199}),
            Some(75.0),
            1,
        ),
        (
            json!({"limit":100,"remaining":101,"autoPercentUsed":25,"totalSpend":100}),
            None,
            2,
        ),
        (
            json!({"limit":0,"includedSpend":0,"totalPercentUsed":"100.0000000000000001"}),
            None,
            1,
        ),
        (
            json!({"limit":100,"includedSpend":0,"totalSpend":80}),
            Some(100.0),
            1,
        ),
    ];
    let (http, server) = fixture(
        replies
            .iter()
            .map(|(plan, _, _)| {
                post(
                    CURSOR_PERSONAL,
                    BEARER,
                    "{}",
                    200,
                    json!({"billingCycleEnd":1_900_000_000_000_i64,"planUsage":plan}),
                )
            })
            .collect(),
    )
    .await;
    let provider = Cursor {
        http: Some(http),
        team: false,
    };
    assert!(provider
        .fetch(&personal_credential("unified_weekly"))
        .await
        .is_err());
    for (_, remaining, rows) in replies {
        let snap = provider
            .fetch(&personal_credential("verified_legacy_personal"))
            .await
            .unwrap();
        assert_eq!(snap.windows[0].period, WindowPeriod::Month);
        assert_eq!(snap.windows[0].reset_at, Some(1_900_000_000));
        let card = provider.present(&snap);
        assert_eq!(card.primary.value, remaining);
        assert_eq!(card.items.len(), rows);
    }
    server.await.unwrap();
}

#[tokio::test]
async fn cursor_team_common_form_validates_both_bindings_and_reads_the_encrypted_slot() {
    let isolation = Isolation::new().await;
    let (http, server) = fixture(vec![
        team_identity(42),
        post(
            CURSOR_TEAM,
            BASIC,
            "\"page\":1",
            200,
            spending(json!([]), 2),
        ),
        post(
            CURSOR_TEAM,
            BASIC,
            "\"page\":2",
            200,
            spending(json!([member_spend()]), 2),
        ),
        team_identity(42),
        post(
            CURSOR_TEAM,
            BASIC,
            "\"page\":1",
            200,
            spending(json!([member_spend()]), 1),
        ),
    ])
    .await;
    let provider = Cursor {
        http: Some(http),
        team: true,
    };
    let AuthSpec::ApiKey { fields, .. } = provider.auth_spec() else {
        panic!("expected common form")
    };
    assert_eq!(
        fields.iter().map(|f| (f.key, f.secret)).collect::<Vec<_>>(),
        [("team_id", false), ("member_id", false), ("team_key", true)]
    );
    let id = save_validated_key(&provider, team_fields()).await.unwrap();
    let json = std::fs::read_to_string(isolation.path.path().join("credentials.json")).unwrap();
    assert!(!json.contains("synthetic-team") && !json.contains(MEMBER));
    let cache = scheduler::new_snapshots();
    scheduler::fetch_one(&cache, &provider, &id, None).await;
    let snapshot = cache.read().unwrap()[&id].as_ref().clone();
    let card = account_cards_from_snapshots(&[snapshot]).pop().unwrap();
    assert_eq!(card.primary.unit, Some(QuotaUnit::Currency("USD".into())));
    assert_eq!(
        String::from(card.primary.exact_decimal.unwrap()),
        "32.00750456"
    );
    assert!(card.primary.health_used_percent.is_none());
    let [presentation::CardItem::Balance {
        unit,
        exact_decimal,
        ..
    }, ..] = card.items.as_slice()
    else {
        panic!("expected standard spending details");
    };
    assert_eq!(*unit, QuotaUnit::Currency("USD".into()));
    assert_eq!(String::from(exact_decimal.clone().unwrap()), "24.50125487");
    scheduler::delete_account(&cache, &id).unwrap();
    assert!(store::configured_accounts().is_empty());
    assert!(cache.read().unwrap().is_empty());
    server.await.unwrap();
}

#[tokio::test]
async fn cursor_team_rejects_wrong_team_member_duplicate_cycle_and_key_errors() {
    let _isolation = Isolation::new().await;
    let mut changed = spending(json!([member_spend()]), 2);
    changed["subscriptionCycleStart"] = json!(1_900_003_000_000_i64);
    for scenario in [
        vec![team_identity(43)],
        vec![
            team_identity(42),
            get(CURSOR_TEAM, BASIC, 200, spending(json!([]), 1)),
        ],
        vec![
            team_identity(42),
            get(
                CURSOR_TEAM,
                BASIC,
                200,
                spending(json!([member_spend(), member_spend()]), 1),
            ),
        ],
        vec![
            team_identity(42),
            get(CURSOR_TEAM, BASIC, 200, spending(json!([]), 2)),
            get(CURSOR_TEAM, BASIC, 200, changed),
        ],
        vec![get(
            CURSOR_BIND,
            BASIC,
            401,
            json!({"message":"synthetic-sensitive-marker"}),
        )],
        vec![get(
            CURSOR_BIND,
            BASIC,
            403,
            json!({"message":"synthetic-sensitive-marker"}),
        )],
        vec![
            team_identity(42),
            get(
                CURSOR_TEAM,
                BASIC,
                429,
                json!({"message":"synthetic-sensitive-marker"}),
            ),
        ],
    ] {
        let (http, server) = fixture(scenario).await;
        let provider = Cursor {
            http: Some(http),
            team: true,
        };
        let error = save_validated_key(&provider, team_fields())
            .await
            .unwrap_err()
            .to_string();
        assert!(!error.contains("synthetic-sensitive-marker"));
        assert!(store::configured_accounts().is_empty());
        server.await.unwrap();
    }
}

fn kiro_credential(method: &str, profile: &str, issuer_region: &str) -> Credential {
    credential(
        json!({"access_token":"synthetic-access","account_id":"synthetic-account",
        "profile_arn":profile,"auth_method":method,"issuer_region":issuer_region}),
    )
}

fn kiro_payload(profile: &str, used: Value, limit: Value, overage: &str) -> Value {
    json!({"userInfo":{"userId":"synthetic-account","email":"synthetic-private@example.test"},"profileArn":profile,
    "subscriptionInfo":{"subscriptionTitle":"Kiro Pro"},"nextDateReset":1_900_000_000,
    "overageConfiguration":{"overageStatus":overage},"usageBreakdownList":[
      {"resourceType":"CREDIT","currentUsage":80,"usageLimit":90},
      {"resourceType":"AGENTIC_REQUEST","currentUsageWithPrecision":used,"usageLimitWithPrecision":limit,
       "freeTrialInfo":{"currentUsageWithPrecision":2.25,"usageLimitWithPrecision":5.0}}
    ]})
}

#[tokio::test]
async fn kiro_routes_by_profile_and_keeps_exact_monthly_and_trial_pools_separate() {
    let (http, server) = fixture(vec![
        post(
            US_USAGE,
            BEARER,
            US_PROFILE,
            200,
            kiro_payload(US_PROFILE, json!(1.125), json!(10.5), "DISABLED"),
        ),
        post(
            EU_USAGE,
            BEARER,
            EU_PROFILE,
            200,
            kiro_payload(EU_PROFILE, json!(12), json!(10), "ENABLED"),
        ),
        post(
            EU_USAGE,
            BEARER,
            EU_PROFILE,
            200,
            kiro_payload(EU_PROFILE, json!(10), json!(10), "DISABLED"),
        ),
    ])
    .await;
    let provider = Kiro { http: Some(http) };
    for (method, profile, remaining, status) in [
        ("social", US_PROFILE, "9.375", HealthStatus::Ok),
        ("iam_identity_center", EU_PROFILE, "0", HealthStatus::Ok),
        (
            "iam_identity_center",
            EU_PROFILE,
            "0",
            HealthStatus::Exhausted,
        ),
    ] {
        let credential = kiro_credential(method, profile, "us-east-1");
        let snap = provider.fetch(&credential).await.unwrap();
        let card = provider.present(&snap);
        assert_eq!(card.status, status);
        assert_eq!(snap.windows[0].reset_at, Some(1_900_000_000));
        assert_eq!(snap.windows[1].label, "独立试用池");
        assert_eq!(card.primary.unit, Some(QuotaUnit::Credits));
        assert_eq!(
            String::from(card.primary.exact_decimal.clone().unwrap()),
            remaining
        );
        assert_eq!(card.plan.as_ref().unwrap().tier, Some(2));
        assert!(!serde_json::to_string(&card)
            .unwrap()
            .contains("synthetic-private"));
        assert!(provider.refresh(&credential).await.unwrap().is_none());
    }
    server.await.unwrap();
}

#[tokio::test]
async fn kiro_rejects_profile_identity_and_scope_mismatch_and_preserves_known_reset() {
    let mut wrong_user = kiro_payload(US_PROFILE, json!(2), json!(10), "DISABLED");
    wrong_user["userInfo"] = json!({"email":"synthetic-private@example.test"});
    let mut duplicate = kiro_payload(US_PROFILE, json!(2), json!(10), "DISABLED");
    let copy = duplicate["usageBreakdownList"][1].clone();
    duplicate["usageBreakdownList"]
        .as_array_mut()
        .unwrap()
        .push(copy);
    let (http, server) = fixture(vec![
        get(
            US_USAGE,
            BEARER,
            200,
            kiro_payload(EU_PROFILE, json!(2), json!(10), "DISABLED"),
        ),
        get(US_USAGE, BEARER, 200, wrong_user),
        get(US_USAGE, BEARER, 200, duplicate),
        get(
            US_USAGE,
            BEARER,
            200,
            kiro_payload(US_PROFILE, json!(null), json!(10), "DISABLED"),
        ),
        get(
            US_USAGE,
            BEARER,
            401,
            json!({"message":"synthetic-sensitive-marker"}),
        ),
    ])
    .await;
    let provider = Kiro { http: Some(http) };
    for c in [
        kiro_credential("social", EU_PROFILE, "eu-central-1"),
        kiro_credential("iam_identity_center", EU_PROFILE, "ap-south-1"),
        kiro_credential(
            "social",
            "arn:aws:codewhisperer:us-east-1:638616132270:profile/AAAACCCCXXXX",
            "us-east-1",
        ),
        kiro_credential(
            "iam_identity_center",
            "arn:aws:codewhisperer:evil.test:123456789012:profile/wrong",
            "us-east-1",
        ),
    ] {
        assert!(provider.fetch(&c).await.is_err());
    }
    let c = kiro_credential("social", US_PROFILE, "us-east-1");
    for _ in 0..3 {
        assert!(provider.fetch(&c).await.is_err());
    }
    let partial = provider.fetch(&c).await.unwrap();
    assert_eq!(partial.windows[0].reset_at, Some(1_900_000_000));
    assert!(partial.windows[0].used.is_none());
    assert!(provider.present(&partial).primary.value.is_none());
    let auth = provider.fetch(&c).await.unwrap();
    assert_eq!(auth.status, HealthStatus::AuthExpired);
    server.await.unwrap();
}

fn gravity_binding() -> Credential {
    credential(
        json!({"access_token":"synthetic-access","subject":"synthetic-google-id",
        "verified_project_id":"synthetic-project","verified_plan":"Google AI Pro"}),
    )
}

fn google_identity(subject: &str) -> Reply {
    get(GOOGLE_ID, BEARER, 200, json!({"sub":subject}))
}

fn gravity_buckets() -> Value {
    json!({"project":"synthetic-project","groups":[
        {"displayName":"Gemini 较长模型配额分组名称用于合成检验","buckets":[
            {"bucketId":"gem-short","window":"5h","remaining":{"remainingFraction":0.75},"resetTime":"2030-03-17T20:00:00Z"},
            {"bucketId":"gem-week","window":"weekly","remaining":{"remainingFraction":"1.00000000000000001"},"resetTime":"2030-03-19T20:00:00Z"}
        ]},
        {"displayName":"Claude 与其他第三方模型","buckets":[
            {"bucketId":"claude","window":"weekly","remainingFraction":0,"resetTime":null},
            {"bucketId":"other","displayName":"单独配额桶","remainingPercentage":75,"resetTime":"2030-03-18T20:00:00Z"}
        ]}
    ]})
}

#[tokio::test]
async fn antigravity_google_subject_and_project_keep_model_buckets_separate() {
    let (http, server) = fixture(vec![
        google_identity("synthetic-google-id"),
        post(
            GOOGLE_QUOTA,
            BEARER,
            "\"project\":\"synthetic-project\"",
            200,
            gravity_buckets(),
        ),
    ])
    .await;
    let provider = Antigravity { http: Some(http) };
    let c = gravity_binding();
    let snap = provider.fetch(&c).await.unwrap();
    let card = provider.present(&snap);
    assert_eq!(snap.windows.len(), 4);
    assert_eq!(snap.windows[0].used, Some(25.0));
    assert_eq!(snap.windows[0].period, WindowPeriod::Custom(18_000));
    assert_eq!(snap.windows[1].period, WindowPeriod::Custom(604_800));
    assert!(snap.windows[1].reset_at.is_some() && snap.windows[1].used.is_none());
    assert_eq!(snap.windows[2].used, Some(100.0));
    assert!(snap.windows[2].reset_at.is_none());
    assert!(snap.windows[3].reset_at.is_some() && snap.windows[3].used.is_none());
    assert!(card.primary.value.is_none());
    assert_eq!(card.plan.unwrap().tier, Some(2));
    assert!(provider.refresh(&c).await.unwrap().is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn antigravity_mismatch_duplicate_and_denied_request_never_fallback() {
    let mut moved = gravity_buckets();
    moved["project"] = json!("another-project");
    let mut duplicate = gravity_buckets();
    duplicate["groups"][1]["buckets"][0]["bucketId"] = json!("gem-short");
    let c = gravity_binding();
    let (http, server) = fixture(vec![
        google_identity("wrong-subject"),
        google_identity("synthetic-google-id"),
        get(GOOGLE_QUOTA, BEARER, 200, moved),
        google_identity("synthetic-google-id"),
        get(GOOGLE_QUOTA, BEARER, 200, duplicate),
        google_identity("synthetic-google-id"),
        get(
            GOOGLE_QUOTA,
            BEARER,
            403,
            json!({"message":"synthetic-sensitive-marker"}),
        ),
    ])
    .await;
    let provider = Antigravity { http: Some(http) };
    let mut invalid = c.clone();
    invalid.data["verified_project_id"] = json!("untrusted.example/.");
    assert!(provider.fetch(&invalid).await.is_err());
    for _ in 0..3 {
        assert!(provider.fetch(&c).await.is_err());
    }
    let denied = provider.fetch(&c).await.unwrap();
    assert_eq!(denied.status, HealthStatus::PermissionDenied);
    assert!(!denied
        .last_error
        .unwrap()
        .contains("synthetic-sensitive-marker"));
    server.await.unwrap();
}

#[tokio::test]
async fn four_production_entries_hide_and_cannot_save_or_import() {
    let _isolation = Isolation::new().await;
    let hidden = [
        "cursor_subscription",
        "cursor_team",
        "kiro_subscription",
        "antigravity",
    ];
    assert!(!addable_registry().iter().any(|p| hidden.contains(&p.id())));
    let targets = registry()
        .into_iter()
        .filter(|p| hidden.contains(&p.id()))
        .collect::<Vec<_>>();
    assert_eq!(targets.len(), 4);
    for provider in targets {
        assert!(save_validated_key(provider.as_ref(), team_fields())
            .await
            .is_err());
        assert!(provider.browser_login().is_none() && !provider.supports_local_import());
    }
    assert!(store::configured_accounts().is_empty());
}

pub(crate) fn cards() -> Result<Vec<ProviderSnapshot>> {
    let source = gravity_binding();
    let mut buckets = gravity_buckets();
    buckets["groups"][0]["buckets"][1]["displayName"] = json!("Pro");
    buckets["groups"][0]["buckets"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "bucketId":"flash-week","displayName":"Flash","window":"weekly",
            "remaining":{"remainingPercentage":0.25},"resetTime":"2030-03-19T20:00:00Z"
        }));
    let mut gravity =
        Antigravity::default().snapshot(&buckets, "synthetic-project", &source.data)?;
    gravity.account_id = "antigravity:synthetic-tm-s3b".into();
    let mut kiro = Kiro::default().snapshot(
        &kiro_payload(US_PROFILE, json!(1.125), json!(10.5), "DISABLED"),
        US_PROFILE,
        "synthetic-account",
    )?;
    kiro.account_id = "kiro_subscription:synthetic-tm-s3b".into();
    let mut partial = Kiro::default().snapshot(
        &kiro_payload(US_PROFILE, json!(2.5), Value::Null, "DISABLED"),
        US_PROFILE,
        "synthetic-account",
    )?;
    partial.account_id = "kiro_subscription:synthetic-tm-s3b-partial".into();
    let mut secondary = Cursor::default()
        .personal(&json!({"planUsage":{"apiPercentUsed":100},"billingCycleEnd":1_900_000_000}));
    secondary.account_id = "cursor_subscription:synthetic-tm-s3b-secondary".into();
    secondary.account_label = Some("合成次级计量".into());
    Ok(vec![gravity, kiro, partial, secondary])
}

#[tokio::test]
async fn c01_cursor_legacy_aliases_require_consistent_same_pool_inputs() {
    let plans = [
        (json!({"percentUsed":25}), Some(75.0)),
        (json!({"limitCents":200,"remainingCents":150}), Some(75.0)),
        (json!({"totalLimitCents":200,"usedCents":50}), Some(75.0)),
        (
            json!({"totalPercentUsed":25, "percentUsed":"2.5e1", "limit":200,
                "totalLimitCents":"2e2","includedSpend":50,"remainingCents":150}),
            Some(75.0),
        ),
        (json!({"totalPercentUsed":25,"percentUsed":24}), None),
        (json!({"limit":200,"limitCents":201,"usedCents":50}), None),
        (
            json!({"totalLimitCents":200,"usedCents":50,"remainingCents":151}),
            None,
        ),
        (
            json!({"totalPercentUsed":25,"limit":200,"usedCents":51}),
            None,
        ),
        (
            json!({"limitCents":200,"usedCents":50,"includedSpend":"malformed"}),
            None,
        ),
        (
            json!({"limitCents":200,"totalSpend":50,"spendCents":50,"spendingCap":500}),
            None,
        ),
    ];
    let replies = plans
        .iter()
        .map(|(plan, _)| {
            post(
                CURSOR_PERSONAL,
                BEARER,
                "{}",
                200,
                json!({
                    "planUsage":plan, "billingCycleEnd":1_900_000_000_000_i64
                }),
            )
        })
        .collect();
    let (http, server) = fixture(replies).await;
    let provider = Cursor {
        http: Some(http),
        team: false,
    };
    assert!(provider
        .fetch(&personal_credential("unified_weekly"))
        .await
        .is_err());
    for (_, expected) in plans {
        let snapshot = provider
            .fetch(&personal_credential("verified_legacy_personal"))
            .await
            .unwrap();
        assert_eq!(provider.present(&snapshot).primary.value, expected);
        assert_eq!(snapshot.windows[0].reset_at, Some(1_900_000_000));
    }
    server.await.unwrap();
}

#[tokio::test]
async fn c02_cursor_explicit_zero_limits_are_independent_from_spend_and_override() {
    let rows = [
        (
            json!({"overallSpendCents":125,"effectivePerUserLimitDollars":0,"monthlyLimitDollars":0}),
            (true, true),
        ),
        (
            json!({"overallSpendCents":125,"effectivePerUserLimitDollars":0,"monthlyLimitDollars":null}),
            (true, false),
        ),
        (
            json!({"overallSpendCents":125,"monthlyLimitDollars":0}),
            (false, true),
        ),
        (
            json!({"overallSpendCents":125,"hardLimitOverrideDollars":0}),
            (false, false),
        ),
        (json!({"monthlyLimitDollars":0}), (false, true)),
    ];
    let mut replies = Vec::new();
    for (row, _) in &rows {
        let mut row = row.clone();
        row["userId"] = json!(MEMBER);
        replies.push(team_identity(42));
        replies.push(post(
            CURSOR_TEAM,
            BASIC,
            "\"page\":1",
            200,
            spending(json!([row]), 1),
        ));
    }
    let (http, server) = fixture(replies).await;
    let provider = Cursor {
        http: Some(http),
        team: true,
    };
    for (row, (effective, monthly)) in rows {
        let snapshot = provider
            .fetch(&credential(json!(team_fields())))
            .await
            .unwrap();
        let card = serde_json::to_value(provider.present(&snapshot)).unwrap();
        let items = card["items"].as_array().unwrap();
        let includes_zero = |label: &str| {
            items.iter().any(|item| {
                item["label"] == label
                    && item["exact_decimal"] == "0"
                    && item["unit"] == json!({"Currency":"USD"})
            })
        };
        assert_eq!(includes_zero("成员支出限额"), effective);
        assert_eq!(includes_zero("成员月度配置限额"), monthly);
        assert_eq!(
            card["primary"]["exact_decimal"].as_str(),
            row["overallSpendCents"].is_number().then_some("1.25")
        );
    }
    server.await.unwrap();
}

#[test]
fn a01_antigravity_fraction_aliases_preserve_reset_and_reject_conflicts() {
    let provider = Antigravity::default();
    let input = [
        (
            json!({"remaining":{"remainingPercentage":0.25}}),
            Some(75.0),
        ),
        (json!({"remainingPercentage":0.75}), Some(25.0)),
        (json!({"remainingPercentage":75}), None),
        (
            json!({"remaining":{"remainingFraction":0.25},"remainingPercentage":0.75}),
            None,
        ),
        (
            json!({"remaining":{"remainingFraction":0.25,"remainingPercentage":0.75}}),
            None,
        ),
        (
            json!({"remaining":{"remainingFraction":0.25},"remainingPercentage":"2.5e-1"}),
            Some(75.0),
        ),
        (json!({"remainingFraction":0}), Some(100.0)),
        (json!({"remainingPercentage":1}), Some(0.0)),
        (json!({"remainingPercentage":"1.00000000000000001"}), None),
        (json!({"remainingPercentage":"-1e-30"}), None),
    ];
    let buckets = input
        .iter()
        .map(|(bucket, _)| bucket.clone())
        .enumerate()
        .map(|(index, mut bucket)| {
            bucket["bucketId"] = json!(format!("synthetic-bucket-{index}"));
            bucket["resetTime"] = json!(1_900_000_000 + index);
            bucket
        })
        .collect::<Vec<_>>();
    let response = json!({"groups":[{"displayName":"Gemini","buckets":buckets}]});
    let snapshot = provider
        .snapshot(&response, "synthetic-project", &gravity_binding().data)
        .unwrap();
    assert_eq!(snapshot.windows.len(), input.len());
    for (index, (window, (_, expected))) in snapshot.windows.iter().zip(input).enumerate() {
        assert_eq!(window.used, expected);
        assert_eq!(window.reset_at, Some(1_900_000_000 + index as i64));
    }
}

#[test]
fn a02_antigravity_same_period_buckets_have_safe_distinct_display_names() {
    let provider = Antigravity::default();
    let response = json!({"groups":[{"displayName":"Gemini","buckets":[
        {"bucketId":"opaque-pro","displayName":"Pro","window":"weekly","remainingFraction":0.25},
        {"bucketId":"opaque-flash","displayName":"Flash","window":"weekly","remainingFraction":0.9},
        {"bucketId":"opaque-unnamed1","window":"weekly","remainingFraction":0.8},
        {"bucketId":"opaque-unnamed2","displayName":"\u{202e}unsafe","window":"weekly","remainingFraction":0.6}
    ]}]});
    let snapshot = provider
        .snapshot(&response, "synthetic-project", &gravity_binding().data)
        .unwrap();
    let labels: Vec<_> = snapshot
        .windows
        .iter()
        .map(|window| window.label.as_str())
        .collect();
    assert_eq!(
        labels,
        [
            "Pro · 每周 · Gemini",
            "Flash · 每周 · Gemini",
            "Gemini · 每周",
            "桶 2 · Gemini · 每周"
        ]
    );
    assert!(!serde_json::to_string(&provider.present(&snapshot))
        .unwrap()
        .contains("opaque-"));
}

#[tokio::test]
async fn n01_equivalent_wire_numbers_remain_exact_across_all_three_adapters() {
    let raw_amounts = ["0.000001", "1e-6", "0.0000010000000000000000000", "10e-7"];
    let mut replies = Vec::new();
    for raw in raw_amounts {
        let amount: Value = serde_json::from_str(raw).unwrap();
        replies.push(team_identity(42));
        replies.push(get(
            CURSOR_TEAM,
            BASIC,
            200,
            spending(json!([{"userId":MEMBER,"overallSpendCents":amount}]), 1),
        ));
    }
    let (http, server) = fixture(replies).await;
    let provider = Cursor {
        http: Some(http),
        team: true,
    };
    let kiro = Kiro::default();
    let gravity = Antigravity::default();
    for raw in raw_amounts {
        let snapshot = provider
            .fetch(&credential(json!(team_fields())))
            .await
            .unwrap();
        assert_eq!(
            String::from(provider.present(&snapshot).primary.exact_decimal.unwrap()),
            "0.00000001"
        );
        let amount: Value = serde_json::from_str(raw).unwrap();
        let response = kiro_payload(US_PROFILE, amount.clone(), json!(10), "DISABLED");
        let snapshot = kiro
            .snapshot(&response, US_PROFILE, "synthetic-account")
            .unwrap();
        let card = kiro.present(&snapshot);
        assert_eq!(
            String::from(card.primary.exact_decimal.unwrap()),
            "9.999999"
        );
        let response = json!({"groups":[{"displayName":"Gemini","buckets":[
            {"bucketId":"exact-fraction","remainingFraction":amount}
        ]}]});
        let snapshot = gravity
            .snapshot(&response, "synthetic-project", &gravity_binding().data)
            .unwrap();
        assert_eq!(snapshot.windows[0].used, Some(99.9999));
    }
    server.await.unwrap();
    for invalid in [
        "-1e-99", "1e999", "1e22", "1e-39", "NaN", "0.1.2", " 1", "01",
    ] {
        assert!(Amount::read(&json!(invalid)).is_none(), "{invalid}");
    }
    assert!(Amount::read(&json!("1e-17"))
        .unwrap()
        .dollars_from_cents()
        .is_none());
    assert_eq!(
        Amount::read(&json!("1e-18")).unwrap().in_range(100),
        Some(1e-18)
    );
    assert_eq!(
        Amount::read(&json!("100000000000000000000"))
            .and_then(|amount| amount.exact())
            .map(String::from)
            .as_deref(),
        Some("100000000000000000000")
    );
}

#[test]
fn k01_kiro_projects_legal_double_seconds_and_preserves_millisecond_epochs() {
    let provider = Kiro::default();
    for (raw, expected) in [
        ("1900000000.0", Some(1_900_000_000)),
        ("1900000000.875", Some(1_900_000_000)),
        ("1.900000001999e9", Some(1_900_000_001)),
        ("1900000000", Some(1_900_000_000)),
        ("1900000000999", Some(1_900_000_000)),
        ("1900000000999.0", Some(1_900_000_000)),
        ("9999999999.999", Some(9_999_999_999)),
        ("999999999.99", None),
        ("10000000000.0", None),
        ("253402300800000", None),
        ("-1e-100", None),
        ("\"NaN\"", None),
    ] {
        let mut response = kiro_payload(US_PROFILE, json!(2.5), json!(10), "DISABLED");
        response["nextDateReset"] = serde_json::from_str(raw).unwrap();
        let snapshot = provider
            .snapshot(&response, US_PROFILE, "synthetic-account")
            .unwrap();
        assert_eq!(snapshot.windows[0].reset_at, expected, "{raw}");
    }
}

#[test]
fn k02_kiro_preserves_known_plan_amounts_and_independent_trial_without_main_remaining() {
    let provider = Kiro::default();
    for (used, limit, label, amount) in [
        (json!(2.5), Value::Null, "本期已用", "2.5"),
        (Value::Null, json!(10), "服务端额度上限", "10"),
        (json!(2.5), json!(0), "服务端额度上限", "0"),
    ] {
        let response = kiro_payload(US_PROFILE, used, limit, "DISABLED");
        let snapshot = provider
            .snapshot(&response, US_PROFILE, "synthetic-account")
            .unwrap();
        let card = serde_json::to_value(provider.present(&snapshot)).unwrap();
        assert_eq!(card["status"], "Unknown");
        assert!(card["primary"]["exact_decimal"].is_null() && card["primary"]["value"].is_null());
        let rows = card["items"].as_array().unwrap();
        assert!(rows
            .iter()
            .any(|item| item["label"] == label && item["exact_decimal"] == amount));
        assert!(rows.iter().any(|item| item["label"] == "独立试用池剩余"
            && item["exact_decimal"] == "2.75"
            && item.get("expires_at").is_none()));
        assert_eq!(snapshot.windows[0].reset_at, Some(1_900_000_000));
        assert_eq!(snapshot.windows[1].used, Some(45.0));
    }
}

#[tokio::test]
async fn h01_secondary_models_do_not_assign_primary_health() {
    let (http, server) = fixture(vec![
        get(
            CURSOR_PERSONAL,
            BEARER,
            200,
            json!({"planUsage":{"apiPercentUsed":100},"billingCycleEnd":1_900_000_000}),
        ),
        get(
            CURSOR_PERSONAL,
            BEARER,
            200,
            json!({"planUsage":{"apiPercentUsed":100,"percentUsed":25}}),
        ),
    ])
    .await;
    let provider = Cursor {
        http: Some(http),
        team: false,
    };
    let c = personal_credential("verified_legacy_personal");
    let unknown = provider.present(&provider.fetch(&c).await.unwrap());
    assert_eq!(unknown.status, HealthStatus::Unknown);
    assert!(unknown.primary.value.is_none() && unknown.primary.health_used_percent.is_none());
    let known = provider.present(&provider.fetch(&c).await.unwrap());
    assert_eq!(known.status, HealthStatus::Ok);
    assert_eq!(known.primary.value, Some(75.0));
    assert_eq!(known.primary.health_used_percent, Some(25.0));
    server.await.unwrap();
    let gravity = Antigravity::default();
    let snapshot = gravity
        .snapshot(
            &gravity_buckets(),
            "synthetic-project",
            &gravity_binding().data,
        )
        .unwrap();
    let card = gravity.present(&snapshot);
    assert_eq!(card.status, HealthStatus::Unknown);
    assert!(card.primary.value.is_none() && card.primary.health_used_percent.is_none());
}

#[test]
fn n01_displayable_kiro_numbers_survive_the_checked_coefficient_boundary() {
    let provider = Kiro::default();
    for (raw, exact) in [
        (
            "340282366920938463463.374607431768211455",
            Some("340282366920938463463.374607431768211455"),
        ),
        (
            "340282366920938463463.374607431768211456",
            Some("340282366920938463463.374607431768211456"),
        ),
        (
            "340282366920938463463374607431768211456e-18",
            Some("340282366920938463463.374607431768211456"),
        ),
        (
            "999999999999999999999.999999999999999999",
            Some("999999999999999999999.999999999999999999"),
        ),
        ("1000000000000000000000", None),
        ("999999999999999999999.9999999999999999999", None),
        ("-340282366920938463463.374607431768211456", None),
    ] {
        let used: Value = serde_json::from_str(raw).unwrap();
        let response = kiro_payload(US_PROFILE, used, Value::Null, "DISABLED");
        let snapshot = provider
            .snapshot(&response, US_PROFILE, "synthetic-account")
            .unwrap();
        let card = serde_json::to_value(provider.present(&snapshot)).unwrap();
        let displayed = card["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["label"] == "本期已用")
            .and_then(|row| row["exact_decimal"].as_str());
        assert_eq!(displayed, exact, "{raw}");
        assert!(card["primary"]["exact_decimal"].is_null());
        assert_eq!(snapshot.windows[0].reset_at, Some(1_900_000_000));
    }
}

#[test]
fn n01_unrepresentable_derivation_leaves_exact_kiro_inputs_and_trial_visible() {
    let used = serde_json::from_str("340282366920938463463.374607431768211456").unwrap();
    let limit = serde_json::from_str("999999999999999999999.999999999999999999").unwrap();
    let response = kiro_payload(US_PROFILE, used, limit, "DISABLED");
    let provider = Kiro::default();
    let snapshot = provider
        .snapshot(&response, US_PROFILE, "synthetic-account")
        .unwrap();
    let card = serde_json::to_value(provider.present(&snapshot)).unwrap();
    let items = card["items"].as_array().unwrap();
    for (label, amount) in [
        ("本期已用", "340282366920938463463.374607431768211456"),
        ("服务端额度上限", "999999999999999999999.999999999999999999"),
        ("独立试用池剩余", "2.75"),
    ] {
        assert!(items
            .iter()
            .any(|row| row["label"] == label && row["exact_decimal"] == amount));
    }
    assert!(snapshot.windows[0].used.is_none());
    assert!(card["primary"]["exact_decimal"].is_null());
    assert_eq!(card["status"], "Unknown");
}
