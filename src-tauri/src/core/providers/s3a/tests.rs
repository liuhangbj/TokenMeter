//! Synthetic, loopback-only tests. No vendor runtime, credential or stdout is used.

use super::{
    grok::Grok,
    http::Http,
    muse,
    xai_api::{prepaid_credit, XaiApi},
    *,
};
use crate::{
    commands::{account_cards_from_snapshots, save_validated_key},
    core::{scheduler, store},
    s1_synthetic_tests::Isolation,
};
use serde_json::{json, Value};
use std::{collections::HashMap, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::JoinHandle,
};

const TEAM: &str = "65c1e471-205f-4566-9c5a-07198bcdf4ce";
const OTHER: &str = "11c1e471-205f-4566-9c5a-07198bcdaaaa";
const BALANCE: &str =
    "GET /v1/billing/teams/65c1e471-205f-4566-9c5a-07198bcdf4ce/prepaid/balance HTTP/1.1";
const TTL: Duration = Duration::from_secs(3);

pub(in crate::core::providers) struct Reply {
    request: &'static str,
    authorization: Option<&'static str>,
    pub(in crate::core::providers) form_marker: Option<&'static str>,
    status: u16,
    body: Value,
}

pub(in crate::core::providers) fn get(
    path: &'static str,
    authorization: &'static str,
    status: u16,
    body: Value,
) -> Reply {
    Reply {
        request: path,
        authorization: Some(authorization),
        form_marker: None,
        status,
        body,
    }
}

pub(in crate::core::providers) async fn fixture(replies: Vec<Reply>) -> (Http, JoinHandle<()>) {
    serve_fixture(replies, None).await
}

pub(in crate::core::providers) type Hold = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

pub(in crate::core::providers) async fn serve_fixture(
    replies: Vec<Reply>,
    mut hold_first: Option<Hold>,
) -> (Http, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let http = Http::fixture(listener.local_addr().unwrap(), TTL);
    let task = tokio::spawn(async move {
        for expected in replies {
            let (socket, _) = tokio::time::timeout(TTL, listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut request = BufReader::new(socket);
            let mut first = String::new();
            request.read_line(&mut first).await.unwrap();
            assert_eq!(first.trim_end(), expected.request);
            let mut auth = None;
            let mut bytes = 0;
            loop {
                let mut line = String::new();
                request.read_line(&mut line).await.unwrap();
                assert!(!line.is_empty());
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                if let Some((key, value)) = line.split_once(": ") {
                    match key.to_ascii_lowercase().as_str() {
                        "authorization" => auth = Some(value.to_owned()),
                        "content-length" => bytes = value.parse().unwrap(),
                        "x-userid" => assert_eq!(value, "synthetic-subject"),
                        _ => {}
                    }
                }
            }
            if let Some(secret) = expected.authorization {
                assert_eq!(auth.as_deref(), Some(secret));
            }
            if let Some(expected_form) = expected.form_marker {
                let mut data = vec![0; bytes];
                request.read_exact(&mut data).await.unwrap();
                assert!(std::str::from_utf8(&data).unwrap().contains(expected_form));
            }
            if let Some((entered, resume)) = hold_first.take() {
                entered.send(()).unwrap();
                resume.await.unwrap();
            }
            let body = expected.body.to_string();
            let response = format!("HTTP/1.1 {} Fixture\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", expected.status, body.len());
            request
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(70), listener.accept())
                .await
                .is_err()
        );
    });
    (http, task)
}

fn validation(team: &str) -> Value {
    json!({"scope":"SCOPE_TEAM","scopeId":team,"teamId":team,"apiKeyId":"synthetic-management-key-id"})
}

fn fields() -> HashMap<String, String> {
    HashMap::from([
        ("team_id".into(), TEAM.to_owned()),
        ("management_key".into(), "synthetic-management-key".into()),
    ])
}

#[tokio::test]
async fn management_key_is_verified_before_saving_and_refreshing_the_encrypted_slot() {
    let isolation = Isolation::new().await;
    let auth = "Bearer synthetic-management-key";
    let balance = json!({"changes":[{"teamId":TEAM,"amount":{"val":"-1000"}}],
        "total":{"val":"-9223372036854775808"}});
    let (http, server) = fixture(vec![
        get(
            "GET /auth/management-keys/validation HTTP/1.1",
            auth,
            200,
            validation(TEAM),
        ),
        get(BALANCE, auth, 200, balance),
        get(
            "GET /auth/management-keys/validation HTTP/1.1",
            auth,
            200,
            validation(TEAM),
        ),
        get(BALANCE, auth, 200, json!({"total":{"val":"0"}})),
    ])
    .await;
    let provider = XaiApi { http: Some(http) };
    match provider.auth_spec() {
        AuthSpec::ApiKey { fields, .. } => {
            assert_eq!(
                fields
                    .iter()
                    .map(|field| (field.key, field.secret))
                    .collect::<Vec<_>>(),
                [("team_id", false), ("management_key", true)]
            );
        }
        _ => panic!("expected existing multi-field key form"),
    }
    let account = save_validated_key(&provider, fields()).await.unwrap();
    let raw = std::fs::read_to_string(isolation.path.path().join("credentials.json")).unwrap();
    assert!(!raw.contains("synthetic-management-key") && !raw.contains(TEAM));
    let cache = scheduler::new_snapshots();
    scheduler::fetch_one(&cache, &provider, &account, None).await;
    let snap = cache.read().unwrap()[&account].as_ref().clone();
    let card = &account_cards_from_snapshots(&[snap])[0];
    assert_eq!(card.primary.unit, Some(QuotaUnit::Currency("USD".into())));
    assert_eq!(
        String::from(card.primary.exact_decimal.clone().unwrap()),
        "0.00"
    );
    assert_eq!(card.status, HealthStatus::Ok);
    assert!(!serde_json::to_string(card).unwrap().contains(TEAM));
    server.await.unwrap();
    scheduler::delete_account(&cache, &account).unwrap();
    assert!(store::load_versioned(&account).unwrap().is_none());
}

#[tokio::test]
async fn wrong_team_or_key_never_reaches_balance_or_writes_store() {
    let _isolation = Isolation::new().await;
    for (status, body) in [
        (200, validation(OTHER)),
        (401, json!({"error":"fixture-sensitive"})),
        (403, json!({"error":"fixture-sensitive"})),
        (429, json!({"error":"fixture-sensitive"})),
    ] {
        let (http, server) = fixture(vec![get(
            "GET /auth/management-keys/validation HTTP/1.1",
            "Bearer synthetic-management-key",
            status,
            body,
        )])
        .await;
        let error = save_validated_key(&XaiApi { http: Some(http) }, fields())
            .await
            .unwrap_err();
        assert!(!error.contains("fixture-sensitive"));
        assert!(store::configured_accounts().is_empty());
        server.await.unwrap();
    }
    let (http, server) = fixture(Vec::new()).await;
    let mut bad = fields();
    bad.insert("team_id".into(), "outside/..".into());
    assert!(save_validated_key(&XaiApi { http: Some(http) }, bad)
        .await
        .is_err());
    server.await.unwrap();
}

#[test]
fn management_amounts_use_ledgers_signed_cents_and_display_exact_decimals() {
    for (value, exact) in [
        (json!("-1000"), "10.00"),
        (json!("-1"), "0.01"),
        (json!(0), "0.00"),
        (json!("-9223372036854775808"), "92233720368547758.08"),
    ] {
        assert_eq!(
            String::from(prepaid_credit(&json!({"total":{"val":value}}), TEAM).unwrap()),
            exact
        );
    }
    for payload in [
        json!({}),
        json!({"total":{"val":"1000"}}),
        json!({"total":{"val":"-0.01"}}),
        json!({"total":{"val":"-9223372036854775809"}}),
        json!({"total":{"val":"-1000"},"changes":[{"teamId":OTHER}]}),
    ] {
        assert!(prepaid_credit(&payload, TEAM).is_err(), "{payload}");
    }
}

fn grok_credential(expires_at: i64) -> Credential {
    Credential {
        data: json!({
            "subject":"synthetic-subject","access_token":"synthetic-grok-access",
            "refresh_token":"synthetic-grok-refresh","client_id":"synthetic-client",
            "expires_at":expires_at,"future":{"version":3},
        }),
    }
}

fn grok_identity() -> Reply {
    get(
        "GET /oauth2/userinfo HTTP/1.1",
        "Bearer synthetic-grok-access",
        200,
        json!({"sub":"synthetic-subject"}),
    )
}

#[tokio::test]
async fn grok_weekly_unknown_never_becomes_zero_or_triggers_legacy_and_forbidden_stops() {
    let credential = grok_credential(Utc::now().timestamp() + 3600);
    for status in [200, 403] {
        let (http, server) = fixture(vec![grok_identity(), get(
            "GET /v1/billing?format=credits HTTP/1.1", "Bearer synthetic-grok-access", status,
            json!({"config":{"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY","end":"1900000000000"}}}),
        )]).await;
        let provider = Grok { http: Some(http) };
        if status == 200 {
            let snap = provider.fetch(&credential).await.unwrap();
            assert_eq!(snap.windows[0].period, WindowPeriod::Week);
            assert_eq!(snap.windows[0].used, None);
            assert_eq!(snap.windows[0].reset_at, Some(1_900_000_000));
            assert_eq!(provider.present(&snap).primary.value, None);
        } else {
            assert!(provider
                .fetch(&credential)
                .await
                .unwrap_err()
                .to_string()
                .contains("403"));
        }
        server.await.unwrap();
    }
}

#[tokio::test]
async fn grok_measured_week_is_distinct_from_legacy_month_and_extra_usage() {
    let credential = grok_credential(Utc::now().timestamp() + 3600);
    let (http, server) = fixture(vec![
        grok_identity(),
        get("GET /v1/billing?format=credits HTTP/1.1", "Bearer synthetic-grok-access", 200,
            json!({"config":{"creditUsagePercent":35,"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY"},"monthlyLimit":{"val":50}}})),
        grok_identity(),
        get("GET /v1/billing?format=credits HTTP/1.1", "Bearer synthetic-grok-access", 404, json!({})),
        get("GET /v1/billing HTTP/1.1", "Bearer synthetic-grok-access", 200,
            json!({"config":{"monthlyLimit":{"val":"500"},"used":{"val":125},"spendingCap":{"val":"8000"}}})),
    ]).await;
    let provider = Grok { http: Some(http) };
    let week = provider.fetch(&credential).await.unwrap();
    assert_eq!(week.windows[0].period, WindowPeriod::Week);
    assert_eq!(week.windows[0].used, Some(35.0));
    let month = provider.fetch(&credential).await.unwrap();
    assert_eq!(month.windows[0].period, WindowPeriod::Month);
    assert_eq!(month.windows[0].used, Some(25.0));
    assert_eq!(month.windows.len(), 1);
    server.await.unwrap();
}

#[tokio::test]
async fn grok_refresh_rotates_only_after_verified_subject_and_keeps_extensions() {
    for same in [true, false] {
        let (http, server) = fixture(vec![
            Reply { request:"POST /oauth2/token HTTP/1.1", authorization:None,
                form_marker:Some("grant_type=refresh_token&client_id=synthetic-client&refresh_token=synthetic-grok-refresh"),
                status:200, body:json!({"token_type":"Bearer","access_token":"synthetic-new",
                    "refresh_token":"synthetic-rotated","expires_in":3600}) },
            get("GET /oauth2/userinfo HTTP/1.1", "Bearer synthetic-new", 200,
                json!({"sub":if same {"synthetic-subject"} else {"synthetic-other"}})),
        ]).await;
        let provider = Grok { http: Some(http) };
        let old = grok_credential(1);
        assert_eq!(
            provider.fetch(&old).await.unwrap().status,
            HealthStatus::AuthExpired
        );
        let refreshed = provider.refresh(&old).await;
        if same {
            let next = refreshed.unwrap().unwrap();
            assert_eq!(next.data["refresh_token"], "synthetic-rotated");
            assert_eq!(next.data["subject"], old.data["subject"]);
            assert_eq!(next.data["future"], old.data["future"]);
        } else {
            assert!(refreshed.is_err());
        }
        server.await.unwrap();
    }
}

async fn muse_fixture(wire: tokio::io::DuplexStream, result: Value, fingerprint: &str) {
    let (input, mut output) = tokio::io::split(wire);
    let mut input = BufReader::new(input).lines();
    let initialize: Value =
        serde_json::from_str(&input.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(initialize["method"], "initialize");
    let frame = json!({"jsonrpc":"2.0","id":1,"result":{
        "schema":{"fingerprint":fingerprint,"version":1},
        "serverInfo":{"version":muse::HOST_VERSION},
        "experimentalApi":false,
    }});
    output
        .write_all(format!("{frame}\n").as_bytes())
        .await
        .unwrap();
    if fingerprint != muse::SCHEMA {
        assert!(input.next_line().await.unwrap().is_none());
        return;
    }
    for method in ["initialized", "usage/read"] {
        let request: Value =
            serde_json::from_str(&input.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(request["method"], method);
        assert!(request.get("params").is_none());
    }
    let ask = json!({"jsonrpc":"2.0","id":2,"result":result});
    output
        .write_all(format!("{ask}\n").as_bytes())
        .await
        .unwrap();
    assert!(input.next_line().await.unwrap().is_none());
}

#[tokio::test]
async fn muse_protocol_is_read_only_and_keeps_last_seen_time() {
    let now = 1_900_010_000;
    let fixture = json!({"usage":{"observedAtMs":1_900_000_000_123_i64,
        "tier":"opaque-tier","window":{"usedPercent":0,"resetsAtMs":1_900_020_000_000_i64,"windowDurationMins":600},
        "weekly":{"usedPercent":40,"resetsAtMs":1_900_600_000_000_i64}}});
    for (schema, result) in [
        (muse::SCHEMA, fixture),
        (muse::SCHEMA, json!({})),
        ("wrong-schema", json!({})),
    ] {
        let (client, server) = tokio::io::duplex(4096);
        let (output, input) = tokio::io::split(client);
        let has_data = result.get("usage").is_some();
        let fixture = tokio::spawn(muse_fixture(server, result, schema));
        let got = muse::read_usage(&muse::Muse, BufReader::new(output), input, now, TTL).await;
        if has_data {
            let snapshot = got.unwrap().unwrap();
            assert_eq!(snapshot.fetched_at, 1_900_000_000);
            assert_eq!(snapshot.status, HealthStatus::Degraded);
            assert_eq!(snapshot.windows[0].period, WindowPeriod::Custom(36_000));
            assert_eq!(snapshot.windows[0].used, Some(0.0));
            assert_eq!(snapshot.windows[1].period, WindowPeriod::Week);
            assert_eq!(muse::Muse.present(&snapshot).primary.value, Some(60.0));
        } else if schema == muse::SCHEMA {
            assert!(got.unwrap().is_none());
        } else {
            assert!(got.is_err());
        }
        fixture.await.unwrap();
    }
}

#[tokio::test]
async fn muse_bounds_deadline_and_drops_channel_on_cancel() {
    let (client, _unresponsive_host) = tokio::io::duplex(4096);
    let (output, input) = tokio::io::split(client);
    let err = muse::read_usage(
        &muse::Muse,
        BufReader::new(output),
        input,
        1_900_010_000,
        Duration::from_millis(20),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("超时"));

    let (client, server) = tokio::io::duplex(4096);
    let (output, input) = tokio::io::split(client);
    let task = tokio::spawn(muse::read_usage(
        &muse::Muse,
        BufReader::new(output),
        input,
        1_900_010_000,
        TTL,
    ));
    let mut host = BufReader::new(server).lines();
    assert!(host
        .next_line()
        .await
        .unwrap()
        .unwrap()
        .contains("initialize"));
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(host.next_line().await.unwrap().is_none());
}

#[tokio::test]
async fn production_registry_rejects_s3a_entries_and_storage() {
    let _isolation = Isolation::new().await;
    let hidden = ["xai_api", "grok_subscription", "muse_code"];
    assert!(addable_registry().iter().all(|p| !hidden.contains(&p.id())));
    for provider in registry().into_iter().filter(|p| hidden.contains(&p.id())) {
        assert!(save_validated_key(provider.as_ref(), fields())
            .await
            .is_err());
        assert!(!provider.supports_local_import());
        assert!(provider.browser_login().is_none());
    }
    assert!(store::configured_accounts().is_empty());
}

pub(crate) fn cards() -> anyhow::Result<Vec<ProviderSnapshot>> {
    let now = Utc::now().timestamp();
    let mut api = XaiApi::default().snapshot(
        TEAM,
        prepaid_credit(&json!({"total":{"val":"-9223372036854775808"}}), TEAM)?,
    );
    api.account_id = "xai_api:synthetic-fixture".into();
    api.account_label = Some("合成团队余额".into());

    let mut cached = muse::Muse.cached(&json!({"usage":{
        "observedAtMs": (now - 3600) * 1000,
        "tier": "synthetic-opaque-tier",
        "window": {"usedPercent": 20, "windowDurationMins": 10081, "resetsAtMs": (now + 3600) * 1000},
        "weekly": {"usedPercent": 125, "resetsAtMs": (now + 360_000) * 1000}
    }}), now)?.unwrap();
    cached.account_id = "muse_code:synthetic-fixture".into();
    let mut rejected = empty_snapshot(&XaiApi::default());
    rejected.account_id = "xai_api:synthetic-permission".into();
    rejected.status = HealthStatus::PermissionDenied;
    rejected.fetched_at = 0;
    rejected.last_error = Some("合成权限拒绝".into());

    let mut expired = empty_snapshot(&XaiApi::default());
    expired.account_id = "xai_api:synthetic-expired".into();
    expired.status = HealthStatus::AuthExpired;
    expired.fetched_at = 0;
    expired.last_error = Some("合成凭证失效".into());
    Ok(vec![api, cached, rejected, expired])
}

#[tokio::test]
async fn grok_userinfo_mismatch_cannot_read_another_subjects_billing() {
    let (http, server) = fixture(vec![get(
        "GET /oauth2/userinfo HTTP/1.1",
        "Bearer synthetic-grok-access",
        200,
        json!({"sub":"synthetic-other"}),
    )])
    .await;
    let provider = Grok { http: Some(http) };
    assert!(provider
        .fetch(&grok_credential(Utc::now().timestamp() + 3600))
        .await
        .is_err());
    server.await.unwrap();
}

#[tokio::test]
async fn transport_refuses_redirect_without_forwarding_the_key() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let redirected = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let location = redirected.local_addr().unwrap();
    let http = Http::fixture(listener.local_addr().unwrap(), TTL);
    let rejected = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        loop {
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            if line == "\r\n" {
                break;
            }
        }
        socket
            .get_mut()
            .write_all(
                format!(
            "HTTP/1.1 302 Found\r\nContent-Length: 0\r\nLocation: http://{location}/wrong\r\n\r\n"
        )
                .as_bytes(),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_millis(150), redirected.accept())
            .await
            .is_err()
    });
    let error = save_validated_key(&XaiApi { http: Some(http) }, fields())
        .await
        .unwrap_err();
    assert!(error.contains("302"));
    assert!(rejected.await.unwrap());
}

#[tokio::test]
async fn grok_weekly_number_formats_obey_the_decimal_domain() {
    let credential = grok_credential(Utc::now().timestamp() + 3600);
    let values = [
        ("35", Some(35.0)),
        ("3.5e1", Some(35.0)),
        ("35.0000000000000000000", Some(35.0)),
        ("0E+75", Some(0.0)),
        ("1e2", Some(100.0)),
        ("100.0000000000000000001", None),
        ("99.9999999999999999999", Some(100.0_f64.next_down())),
        ("-1e-999", None),
        ("1e-999", Some(0.0_f64.next_up())),
        ("1e999", None),
        ("null", None),
        ("\"NaN\"", None),
        ("\"35e+\"", None),
    ];
    let mut replies = Vec::new();
    for (raw, _) in values {
        replies.push(grok_identity());
        replies.push(get(
            "GET /v1/billing?format=credits HTTP/1.1",
            "Bearer synthetic-grok-access",
            200,
            json!({"config":{"creditUsagePercent":serde_json::from_str::<Value>(raw).unwrap(),
                "currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY","end":"1900000000000"}}}),
        ));
    }
    let (http, server) = fixture(replies).await;
    let provider = Grok { http: Some(http) };
    for (raw, expected) in values {
        let snapshot = provider.fetch(&credential).await.unwrap();
        assert_eq!(snapshot.windows[0].used, expected, "{raw}");
        assert_eq!(snapshot.windows[0].reset_at, Some(1_900_000_000), "{raw}");
    }
    server.await.unwrap();
}

#[test]
fn muse_overage_and_long_duration_keep_measured_usage_reset_and_observation() {
    for (short, week, duration, short_period, main) in [
        (
            20,
            125,
            10_081_u64,
            WindowPeriod::Custom(604_860),
            "每周余量",
        ),
        (105, 20, 300, WindowPeriod::Hours5, "5 小时余量"),
        (
            125,
            0,
            u64::MAX,
            WindowPeriod::Custom(0),
            "18446744073709551615 分钟余量",
        ),
    ] {
        let observed = 1_900_000_000_123_i64;
        let snapshot = muse::Muse.cached(&json!({"usage":{"observedAtMs":observed,
            "window":{"usedPercent":short,"windowDurationMins":duration,"resetsAtMs":1_900_040_000_000_i64},
            "weekly":{"usedPercent":week,"resetsAtMs":1_900_600_000_000_i64}}}),
            1_900_010_000).unwrap().unwrap();
        assert_eq!(snapshot.windows[0].period, short_period);
        assert_eq!(snapshot.windows[0].used, Some(f64::from(short)));
        assert_eq!(snapshot.windows[0].reset_at, Some(1_900_040_000));
        assert_eq!(snapshot.windows[1].used, Some(f64::from(week)));
        let card = muse::Muse.present(&snapshot);
        assert_eq!(card.fetched_at, 1_900_000_000);
        assert_eq!(card.primary.label, main);
        assert_eq!(card.primary.value, Some(0.0));
        assert_eq!(card.status, HealthStatus::Exhausted);
        assert_eq!(card.items.len(), 2);
    }
}

fn management_validation(status: u16) -> Reply {
    get(
        "GET /auth/management-keys/validation HTTP/1.1",
        "Bearer synthetic-management-key",
        status,
        if status == 200 {
            validation(TEAM)
        } else {
            json!({"message":"synthetic-sensitive-marker"})
        },
    )
}

fn management_balance(status: u16) -> Reply {
    get(
        BALANCE,
        "Bearer synthetic-management-key",
        status,
        if status == 200 {
            json!({"total":{"val":-1000}})
        } else {
            json!({"message":"synthetic-sensitive-marker"})
        },
    )
}

fn observed_card(cache: &scheduler::Snapshots, id: &str) -> presentation::AccountCardModel {
    let snapshot = cache.read().unwrap()[id].as_ref().clone();
    account_cards_from_snapshots(&[snapshot]).pop().unwrap()
}

#[tokio::test]
async fn management_first_refresh_and_cold_start_publish_visible_errors_then_recover() {
    let _isolation = Isolation::new().await;
    let (http, server) = fixture(vec![
        management_validation(200),
        management_balance(200),
        management_validation(200),
        management_balance(403),
        management_validation(403),
        management_validation(200),
        management_balance(200),
        management_validation(401),
    ])
    .await;
    let provider = XaiApi { http: Some(http) };
    let account = save_validated_key(&provider, fields()).await.unwrap();
    let saved = store::load_versioned(&account).unwrap().unwrap().revision;
    let initial_cache = scheduler::new_snapshots();
    let cold_cache = scheduler::new_snapshots();
    for cache in [&initial_cache, &cold_cache] {
        scheduler::fetch_one(cache, &provider, &account, None).await;
        let card = observed_card(cache, &account);
        assert_eq!(card.status, HealthStatus::PermissionDenied);
        assert_eq!(card.fetched_at, 0);
        let message = card.last_error.unwrap();
        assert!(message.contains("403") && !message.contains("synthetic-sensitive-marker"));
        assert!(card.primary.exact_decimal.is_none());
    }
    let previous = cold_cache.read().unwrap().get(&account).cloned();
    scheduler::fetch_one(&cold_cache, &provider, &account, previous).await;
    let recovered = observed_card(&cold_cache, &account);
    assert_eq!(recovered.status, HealthStatus::Ok);
    assert_eq!(
        String::from(recovered.primary.exact_decimal.unwrap()),
        "10.00"
    );
    let previous = cold_cache.read().unwrap().get(&account).cloned();
    scheduler::fetch_one(&cold_cache, &provider, &account, previous).await;
    let expired = observed_card(&cold_cache, &account);
    assert_eq!(expired.status, HealthStatus::AuthExpired);
    let message = expired.last_error.unwrap();
    assert!(message.contains("401") && message.contains("更换"));
    assert!(!message.contains("synthetic-sensitive-marker"));
    assert!(expired.primary.exact_decimal.is_none());
    assert!(store::load_versioned(&account).unwrap().unwrap().revision == saved);
    server.await.unwrap();

    // No listener remains at the test origin. An existing valid slot still
    // gets a visible, sanitized cold network failure without an observation.
    let absent_cache = scheduler::new_snapshots();
    scheduler::fetch_one(&absent_cache, &provider, "absent-slot", None).await;
    assert!(absent_cache.read().unwrap().is_empty());
    let offline_cache = scheduler::new_snapshots();
    scheduler::fetch_one(&offline_cache, &provider, &account, None).await;
    let offline = observed_card(&offline_cache, &account);
    assert_eq!(offline.status, HealthStatus::NetworkError);
    assert_eq!(offline.fetched_at, 0);
    assert_eq!(
        offline.last_error.as_deref(),
        Some("额度刷新失败，请稍后重试")
    );
}

#[tokio::test]
async fn management_delayed_failure_loses_to_deletion_replacement_and_new_publication() {
    let _isolation = Isolation::new().await;
    let credential = Credential {
        data: json!(fields()),
    };
    for action in ["delete", "replace", "publish"] {
        let account = store::create_credential("xai_api", &credential).unwrap();
        let revision = store::load_versioned(&account).unwrap().unwrap().revision;
        let cache = scheduler::new_snapshots();
        let (entered, ready) = tokio::sync::oneshot::channel();
        let (resume, hold) = tokio::sync::oneshot::channel();
        let (http, server) =
            serve_fixture(vec![management_validation(403)], Some((entered, hold))).await;
        let provider = XaiApi { http: Some(http) };
        let race = async {
            ready.await.unwrap();
            match action {
                "delete" => scheduler::delete_account(&cache, &account).unwrap(),
                "replace" => {
                    let mut replacement = credential.clone();
                    replacement.data["management_key"] = json!("synthetic-replacement-key");
                    assert!(store::save_if_current(&account, revision, &replacement)
                        .unwrap()
                        .is_some());
                }
                "publish" => {
                    assert!(store::with_current(&account, revision, || {
                        scheduler::publish_snapshot(
                            &cache,
                            &account,
                            provider.snapshot(
                                TEAM,
                                ExactDecimal::try_from("17.00".to_owned()).unwrap(),
                            ),
                        );
                    })
                    .unwrap());
                }
                _ => unreachable!(),
            }
            resume.send(()).unwrap();
        };
        tokio::join!(
            scheduler::fetch_one(&cache, &provider, &account, None),
            race
        );
        if action == "publish" {
            let newer = observed_card(&cache, &account);
            assert_eq!(newer.status, HealthStatus::Ok);
            assert_eq!(String::from(newer.primary.exact_decimal.unwrap()), "17.00");
        } else {
            assert!(!cache.read().unwrap().contains_key(&account));
        }
        server.await.unwrap();
    }
}
