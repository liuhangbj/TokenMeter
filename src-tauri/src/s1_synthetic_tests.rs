//! Test-only browser bridge, exercising the real Core and serializable card mapping.
//! Never invokes Tauri, the native browser, real services, or the normal data directory.

use crate::{
    commands::{account_cards_from_snapshots, list_addable_providers},
    core::{
        browser_auth::{BrowserAuth, FormAttempt, Proof},
        providers::{
            self, bailian, AuthSpec, BillingMode, Brand, Credential, Fidelity, HealthStatus,
            Provider, ProviderSnapshot,
        },
        scheduler::{self, Snapshots},
        settings::{self, Appearance, Theme},
        store,
        workbuddy::synthetic,
    },
};
use anyhow::{bail, Context, Result};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use std::{io::BufRead, path::Path, sync::Arc};
use tokio::sync::{Mutex, Notify};

#[derive(Deserialize)]
struct WireCall {
    id: u32,
    command: String,
    args: Value,
}

fn arg<T: DeserializeOwned>(value: &Value, key: &str) -> Result<T> {
    serde_json::from_value(value.get(key).cloned().unwrap_or(Value::Null))
        .context("invalid synthetic IPC argument")
}

#[derive(Default)]
struct Sandbox {
    auth: BrowserAuth,
    cache: Snapshots,
    quota_fixtures: std::sync::Mutex<Vec<ProviderSnapshot>>,
}

impl Sandbox {
    async fn call(&self, command: &str, args: &Value) -> Result<Value> {
        match command {
            "browser_auth_prepare" => {
                let id = arg::<String>(args, "providerId")?;
                Ok(json!(self.auth.prepare(
                    &id,
                    &arg(args, "form")?,
                    arg(args, "accountId")?
                )?))
            }
            "browser_auth_begin" => Ok(json!(self.auth.begin(&arg(args, "proof")?).await?)),
            "browser_auth_finish" => Ok(json!(
                self.auth.finish(&arg(args, "proof")?, &self.cache).await?
            )),
            "browser_auth_cancel" => {
                self.auth.cancel(&arg(args, "form")?)?;
                Ok(Value::Null)
            }
            "open_external" => {
                let raw: String = arg(args, "url")?;
                let url = reqwest::Url::parse(&raw)?;
                if url.scheme() != "https"
                    || !matches!(
                        url.host_str(),
                        Some("www.workbuddy.cn" | "www.workbuddy.ai")
                    )
                    || url.path() != "/synthetic/authorize"
                {
                    bail!("only a synthetic browser destination may be acknowledged");
                }
                Ok(Value::Null)
            }
            "has_configured_providers" => Ok(json!(!store::configured_accounts().is_empty())),
            "get_account_cards" => {
                let mut snapshots: Vec<_> = self
                    .cache
                    .read()
                    .unwrap()
                    .values()
                    .map(|snapshot| snapshot.as_ref().clone())
                    .collect();
                snapshots.extend(self.quota_fixtures.lock().unwrap().iter().cloned());
                Ok(json!(account_cards_from_snapshots(&snapshots)))
            }
            "list_addable_providers" => Ok(json!(list_addable_providers())),
            "on_panel_open" => {
                scheduler::refresh_once(&self.cache).await;
                Ok(Value::Null)
            }
            "remove_provider" => {
                let id: String = arg(args, "accountId")?;
                scheduler::delete_account(&self.cache, &id)?;
                let mut config = settings::load_strict()?;
                settings::remove_account_references(&mut config, &id);
                settings::save(&config)?;
                Ok(Value::Null)
            }
            "get_settings" => Ok(json!(settings::load_strict()?)),
            "set_account_nickname" => {
                let mut config = settings::load_strict()?;
                config
                    .account_nicknames
                    .insert(arg(args, "accountId")?, arg(args, "nickname")?);
                settings::save(&config)?;
                Ok(json!(config))
            }
            "set_card_order" => {
                let mut config = settings::load_strict()?;
                config.card_order = arg(args, "cardOrder")?;
                settings::save(&config)?;
                Ok(json!(config))
            }
            "synthetic_scenario" => {
                synthetic::configure(arg(args, "account")?, arg(args, "fault")?);
                Ok(Value::Null)
            }
            "synthetic_bailian_quotas" => {
                let case = arg::<String>(args, "case")?;
                *self.quota_fixtures.lock().unwrap() = bailian::synthetic::cards(&case)?;
                Ok(Value::Null)
            }
            "synthetic_s3a_cards" => {
                *self.quota_fixtures.lock().unwrap() = providers::s3a::tests::cards()?;
                Ok(Value::Null)
            }
            "synthetic_s3b_cards" => {
                *self.quota_fixtures.lock().unwrap() = crate::core::providers::s3b::tests::cards()?;
                Ok(Value::Null)
            }
            "synthetic_s4_cards" => {
                let cards = providers::s4::tests::cards().await?;
                *self.quota_fixtures.lock().unwrap() = cards;
                Ok(Value::Null)
            }
            "synthetic_refresh_count" => Ok(json!(synthetic::refresh_count())),
            "synthetic_theme" => {
                let mut config = settings::load_strict()?;
                config.theme = arg::<Theme>(args, "theme")?;
                config.appearance = arg::<Appearance>(args, "appearance")?;
                settings::save(&config)?;
                Ok(Value::Null)
            }
            _ => bail!("unmapped synthetic IPC command"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "interactive synthetic bridge; run with scripts/test-workbuddy-s1.mjs"]
async fn browser_bridge() {
    // The Node runner creates this private marked directory with mkdtemp.
    let path = std::env::var("TOKENMETER_S1_TEST_DIR").expect("expected explicit synthetic path");
    let dir = Path::new(&path);
    let resolved = dir.canonicalize().expect("synthetic directory must exist");
    let temp = std::env::temp_dir().canonicalize().expect("temp directory");
    assert!(resolved.starts_with(temp));
    assert!(dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("tokenmeter-s1-synthetic-")));
    assert_eq!(
        std::env::var("TOKENMETER_DATA_DIR").as_deref(),
        Ok(path.as_str())
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("synthetic-marker")).unwrap(),
        "synthetic-workbuddy-s1"
    );
    let service = Arc::new(Sandbox::default());
    let mut tasks = tokio::task::JoinSet::new();
    for line in std::io::stdin().lock().lines() {
        let call: WireCall = serde_json::from_str(&line.unwrap()).expect("test IPC shape");
        let service = service.clone();
        tasks.spawn(async move {
            let response = match service.call(&call.command, &call.args).await {
                Ok(value) => json!({"id":call.id, "value":value}),
                Err(error) => json!({"id":call.id, "error":error.to_string()}),
            };
            println!("S1IPC {response}");
        });
    }
    while let Some(done) = tasks.join_next().await {
        done.unwrap();
    }
}

static TEST_STORE: Mutex<()> = Mutex::const_new(());

pub(crate) struct Isolation {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    pub(crate) path: tempfile::TempDir,
    previous: Option<std::ffi::OsString>,
}

impl Isolation {
    pub(crate) async fn new() -> Self {
        let lock = TEST_STORE.lock().await;
        let path = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("TOKENMETER_DATA_DIR");
        std::env::set_var("TOKENMETER_DATA_DIR", path.path());
        Self {
            _lock: lock,
            path,
            previous,
        }
    }
}

impl Drop for Isolation {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var("TOKENMETER_DATA_DIR", value),
            None => std::env::remove_var("TOKENMETER_DATA_DIR"),
        }
    }
}

#[tokio::test]
async fn domestic_workbuddy_private_browser_and_persisted_personal_lifecycle() {
    let isolation = Isolation::new().await;
    let service = Sandbox::default();
    let provider_id = "workbuddy_cn";
    let proof = |generation, account| {
        let form = FormAttempt {
            form_id: "domestic-private-browser-fixture".into(),
            generation,
        };
        Proof {
            ticket: service.auth.prepare(provider_id, &form, account).unwrap(),
            form,
        }
    };
    let dispatch = || async {
        Ok(|url: reqwest::Url| async move {
            assert_eq!(url.as_str(), "https://www.workbuddy.cn/synthetic/authorize");
            Ok(())
        })
    };
    synthetic::configure(0, 0);
    let blocked = proof(1, None);
    assert!(service
        .auth
        .begin_with(&blocked, || async {
            Ok(|_: reqwest::Url| async {
                Err::<(), _>(anyhow::anyhow!("synthetic browser rejection"))
            })
        })
        .await
        .is_err());
    assert!(service.auth.finish(&blocked, &service.cache).await.is_err());
    assert!(isolation.path.path().read_dir().unwrap().next().is_none());

    let first = proof(2, None);
    service.auth.begin_with(&first, dispatch).await.unwrap();
    let account = service.auth.finish(&first, &service.cache).await.unwrap();
    let saved = store::load_versioned(&account).unwrap().unwrap();
    let card = service.call("get_account_cards", &json!({})).await.unwrap();
    let visible = card.to_string();
    assert!(visible.contains("9007199254740993.123456789012345678"));
    assert!(!visible.contains(synthetic::synthetic_identity_for_test()));

    let wrong_account = proof(3, Some(account.clone()));
    synthetic::configure(1, 0);
    service
        .auth
        .begin_with(&wrong_account, dispatch)
        .await
        .unwrap();
    let before = synthetic::billing_count();
    let error = service
        .auth
        .finish(&wrong_account, &service.cache)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("原来"));
    assert_eq!(synthetic::billing_count(), before);
    assert!(store::load_versioned(&account).unwrap().unwrap().revision == saved.revision);

    synthetic::configure(0, 2);
    let before = synthetic::refresh_count();
    let restored = scheduler::new_snapshots();
    scheduler::refresh_once(&restored).await;
    assert_eq!(synthetic::refresh_count() - before, 1);
    let updated = store::load_versioned(&account).unwrap().unwrap();
    assert!(updated.revision != saved.revision);
    assert!(restored.read().unwrap()[&account].credits.is_some());
    let ciphertext =
        std::fs::read_to_string(isolation.path.path().join("credentials.json")).unwrap();
    assert!(!ciphertext.contains("synthetic"));
}

#[tokio::test]
async fn domestic_workbuddy_rejects_team_or_unproved_scope_before_billing_and_refresh() {
    let isolation = Isolation::new().await;
    let service = Sandbox::default();
    let provider_id = "workbuddy_cn";
    for (attempt, account, fault) in [(1, 2, 0), (2, 0, 7), (3, 0, 8)] {
        synthetic::configure(account, fault);
        let before = synthetic::billing_count();
        assert!(workbuddy_fixture_login(&service, provider_id, attempt)
            .await
            .is_err());
        assert_eq!(synthetic::billing_count(), before);
        assert!(isolation.path.path().read_dir().unwrap().next().is_none());
    }

    synthetic::configure(0, 0);
    let account = workbuddy_fixture_login(&service, provider_id, 4)
        .await
        .unwrap();
    let personal = store::load_versioned(&account).unwrap().unwrap().credential;
    let provider = providers::addable_registry()
        .into_iter()
        .find(|provider| provider.id() == provider_id)
        .unwrap();
    for (field, value) in [
        ("enterprise", json!("synthetic-team")),
        ("region", json!("international")),
    ] {
        let mut incompatible = personal.clone();
        incompatible.data["identity"][field] = value;
        let (billing, refresh) = (synthetic::billing_count(), synthetic::refresh_count());
        let card = provider.fetch(&incompatible).await.unwrap();
        assert!(card.credits.is_none());
        assert_eq!(card.status, HealthStatus::Degraded);
        assert!(provider.refresh(&incompatible).await.is_err());
        assert_eq!(billing, synthetic::billing_count());
        assert_eq!(refresh, synthetic::refresh_count());
    }
}

#[tokio::test]
async fn synthetic_workbuddy_core_lifecycle_and_stale_writes() {
    let fixture = Isolation::new().await;
    let dir = &fixture.path;
    // Unrelated future configuration fields survive saving a known setting
    // and remain outside the serializable frontend Settings model.
    let settings_file = dir.path().join("settings.json");
    store::write_private(
        &settings_file,
        br#"{
        "launch_at_login":false,
        "refresh_interval_secs":300,
        "future_settings":{"schema":7},
        "floating_orb":{"future_orb_field":true}
    }"#,
    )
    .unwrap();
    let mut config = settings::load_strict().unwrap();
    config.card_order.push("old-synthetic-account".into());
    settings::save(&config).unwrap();
    let persisted: Value = serde_json::from_slice(&std::fs::read(&settings_file).unwrap()).unwrap();
    assert_eq!(persisted["future_settings"]["schema"], 7);
    assert_eq!(persisted["floating_orb"]["future_orb_field"], true);
    assert!(serde_json::to_value(config)
        .unwrap()
        .get("future_settings")
        .is_none());
    let service = Sandbox::default();
    let auth = &service.auth;
    let cn = "workbuddy_cn";
    let intl = "workbuddy_intl";
    let form = |generation| FormAttempt {
        form_id: "synthetic-form-generation".into(),
        generation,
    };
    let prepare = |provider, generation, account| {
        let form = form(generation);
        let ticket = auth.prepare(provider, &form, account).unwrap();
        Proof { form, ticket }
    };
    synthetic::configure(0, 0);
    assert!(auth.prepare("codex", &form(1), None).is_err());
    auth.cancel(&form(2)).unwrap();
    assert!(auth.prepare(cn, &form(2), None).is_err());
    assert_eq!(store::configured_accounts().len(), 0);
    let cancelled = prepare(cn, 3, None);
    auth.begin(&cancelled).await.unwrap();
    synthetic::configure(0, 1);
    let cache = &service.cache;
    let (cancelled_result, _) = tokio::join!(auth.finish(&cancelled, cache), async {
        tokio::task::yield_now().await;
        auth.cancel(&form(3)).unwrap();
    });
    assert!(cancelled_result.is_err());
    assert!(store::configured_accounts().is_empty());
    synthetic::configure(0, 0);
    let china = prepare(cn, 4, None);
    assert!(auth
        .begin(&china)
        .await
        .unwrap()
        .starts_with("https://www.workbuddy.cn"));
    let china_id = auth.finish(&china, cache).await.unwrap();
    assert!(auth.finish(&china, cache).await.is_err());
    let intl_attempt = prepare(intl, 5, None);
    let forged_proof = Proof {
        form: china.form.clone(),
        ticket: intl_attempt.ticket.clone(),
    };
    assert!(auth.begin(&forged_proof).await.is_err());
    assert!(auth
        .begin(&intl_attempt)
        .await
        .unwrap()
        .starts_with("https://www.workbuddy.ai"));
    let intl_id = auth.finish(&intl_attempt, cache).await.unwrap();
    assert_ne!(intl_id, china_id);
    let duplicate = prepare(cn, 6, None);
    auth.begin(&duplicate).await.unwrap();
    assert!(auth
        .finish(&duplicate, cache)
        .await
        .unwrap_err()
        .to_string()
        .contains("已添加"));
    let mut record = store::load_versioned(&china_id).unwrap().unwrap();
    record.credential.data["identity"]["future_marker"] = json!("synthetic-extension");
    record.credential.data["future_field"] = json!({"version":7});
    assert!(
        store::save_if_current(&china_id, record.revision, &record.credential)
            .unwrap()
            .is_some()
    );
    let snapshot = store::load_versioned(&china_id).unwrap().unwrap();
    let wrong = prepare(cn, 7, Some(china_id.clone()));
    synthetic::configure(1, 0);
    auth.begin(&wrong).await.unwrap();
    assert!(auth
        .finish(&wrong, cache)
        .await
        .unwrap_err()
        .to_string()
        .contains("原来"));
    synthetic::configure(0, 0);
    let replaced = prepare(cn, 8, Some(china_id.clone()));
    auth.begin(&replaced).await.unwrap();
    assert_eq!(auth.finish(&replaced, cache).await.unwrap(), china_id);
    assert!(
        store::save_if_current(&china_id, snapshot.revision, &snapshot.credential)
            .unwrap()
            .is_none()
    );
    assert!(
        !store::with_current(&china_id, snapshot.revision, || panic!("stale publish")).unwrap()
    );
    synthetic::configure(2, 0);
    let team = prepare(intl, 9, None);
    auth.begin(&team).await.unwrap();
    let team_id = auth.finish(&team, cache).await.unwrap();
    assert_ne!(team_id, intl_id);
    assert_eq!(store::configured_accounts().len(), 3);
    let cards = service.call("get_account_cards", &json!({})).await.unwrap();
    assert!(cards
        .to_string()
        .contains("9007199254740993.123456789012345678"));
    assert!(cards.to_string().contains("团队成员可用积分"));
    assert!(!cards
        .to_string()
        .contains(synthetic::synthetic_identity_for_test()));
    let old_count = synthetic::refresh_count();
    synthetic::configure(0, 2);
    scheduler::refresh_once(cache).await;
    assert_eq!(synthetic::refresh_count() - old_count, 3);
    let restarted = scheduler::new_snapshots();
    scheduler::refresh_once(&restarted).await;
    assert_eq!(restarted.read().unwrap().len(), 3);
    let snapshot = store::load_versioned(&china_id).unwrap().unwrap();
    assert_eq!(
        snapshot.credential.data["identity"]["future_marker"],
        "synthetic-extension"
    );
    assert_eq!(snapshot.credential.data["future_field"]["version"], 7);
    let deleted = prepare(cn, 10, Some(china_id.clone()));
    auth.begin(&deleted).await.unwrap();
    scheduler::delete_account(cache, &china_id).unwrap();
    synthetic::configure(0, 0);
    assert!(auth.finish(&deleted, cache).await.is_err());
    assert!(
        store::save_if_current(&china_id, snapshot.revision, &snapshot.credential)
            .unwrap()
            .is_none()
    );
    assert!(
        !store::with_current(&china_id, snapshot.revision, || panic!("deleted publish")).unwrap()
    );
    assert!(!cache.read().unwrap().contains_key(&china_id));
    let disk = std::fs::read_to_string(dir.path().join("credentials.json")).unwrap();
    assert!(!disk.contains("synthetic"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in ["credentials.json", "credentials.key"] {
            assert_eq!(
                std::fs::metadata(dir.path().join(file))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }
    let provider = providers::registry()
        .into_iter()
        .find(|p| p.id() == cn)
        .unwrap();
    assert!(matches!(provider.auth_spec(), AuthSpec::BrowserPoll { .. }));
}

const FAKE_SENSITIVE: &str = "fixture-secret-do-not-export";
static LOGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

struct CapturedLog;
static CAPTURED_LOG: CapturedLog = CapturedLog;

impl log::Log for CapturedLog {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.target().ends_with("core::scheduler")
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            LOGS.lock().unwrap().push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

#[derive(Default)]
struct CodexFixture {
    response: Option<Value>,
    pause: Option<(Notify, Notify)>,
}

fn codex_snapshot(status: HealthStatus, fetched_at: i64) -> ProviderSnapshot {
    ProviderSnapshot {
        account_id: String::new(),
        account_label: None,
        provider_id: "codex".into(),
        display_name: "Codex".into(),
        plan_name: None,
        billing: BillingMode::Subscription,
        balance: None,
        credits: None,
        windows: vec![],
        fidelity: Fidelity::Exact,
        status,
        fetched_at,
        last_error: None,
    }
}

#[async_trait::async_trait]
impl Provider for CodexFixture {
    fn id(&self) -> &'static str {
        "codex"
    }
    fn display_name(&self) -> &'static str {
        "Codex"
    }
    fn brand(&self) -> Brand {
        Brand::OpenAI
    }
    fn billing_mode(&self) -> BillingMode {
        BillingMode::Subscription
    }
    fn auth_spec(&self) -> AuthSpec {
        unreachable!("fixture invokes quota scheduler directly")
    }

    async fn refresh(&self, credential: &Credential) -> Result<Option<Credential>> {
        if let Some((started, resume)) = self.pause.as_ref() {
            started.notify_one();
            resume.notified().await;
        }
        let response = self
            .response
            .as_ref()
            .with_context(|| format!("upstream fixture {FAKE_SENSITIVE}"))?;
        providers::codex::refreshed_credential(credential, response)
    }

    async fn fetch(&self, credential: &Credential) -> Result<ProviderSnapshot> {
        match credential.data["access_token"].as_str() {
            Some("expired-fixture") => Ok(codex_snapshot(HealthStatus::AuthExpired, 2)),
            Some("fetch-error-fixture") => bail!("quota response fixture {FAKE_SENSITIVE}"),
            _ => Ok(codex_snapshot(HealthStatus::Ok, 3)),
        }
    }
}

#[tokio::test]
async fn wb_t01_refresh_and_quota_logs_and_cards_exclude_unsanitized_errors() {
    let _isolation = Isolation::new().await;
    log::set_logger(&CAPTURED_LOG).unwrap();
    log::set_max_level(log::LevelFilter::Warn);
    let cache = scheduler::new_snapshots();
    let provider = CodexFixture::default();
    for (access, status, phase) in [
        ("expired-fixture", HealthStatus::AuthExpired, "续期失败"),
        (
            "fetch-error-fixture",
            HealthStatus::NetworkError,
            "额度刷新失败",
        ),
    ] {
        let account = store::create_credential("codex", &Credential {
            data: json!({"access_token": access, "refresh_token": "fixture", "account_label": "known"}),
        }).unwrap();
        scheduler::publish_snapshot(&cache, &account, codex_snapshot(HealthStatus::Ok, 1));
        let previous = cache.read().unwrap().get(&account).cloned();
        scheduler::fetch_one(&cache, &provider, &account, previous).await;
        let visible = cache.read().unwrap()[&account].clone();
        assert_eq!(visible.status, status);
        assert!(visible.last_error.as_ref().unwrap().contains(phase));
        let card = account_cards_from_snapshots(&[visible.as_ref().clone()]);
        assert!(!serde_json::to_string(&card)
            .unwrap()
            .contains(FAKE_SENSITIVE));
    }
    let logs = LOGS.lock().unwrap().join("\n");
    assert!(logs.contains("续期失败") && logs.contains("额度刷新失败"));
    assert!(!logs.contains(FAKE_SENSITIVE));
}

async fn workbuddy_fixture_login(
    service: &Sandbox,
    provider: &str,
    attempt: u32,
) -> Result<String> {
    let form = FormAttempt {
        form_id: "synthetic-workbuddy-scope-fixture".into(),
        generation: attempt,
    };
    let proof = Proof {
        ticket: service.auth.prepare(provider, &form, None)?,
        form,
    };
    service.auth.begin(&proof).await?;
    service.auth.finish(&proof, &service.cache).await
}

#[tokio::test]
async fn wb_t02_scope_checked_before_billing_on_add_and_refresh() {
    let _isolation = Isolation::new().await;
    let service = Sandbox::default();
    let mut attempt = 0;
    for (provider_id, faults) in [
        ("workbuddy_cn", &[7, 8][..]),
        ("workbuddy_intl", &[7, 8, 9][..]),
    ] {
        let provider = providers::registry()
            .into_iter()
            .find(|p| p.id() == provider_id)
            .unwrap();
        for &fault in faults {
            attempt += 1;
            synthetic::configure(0, fault);
            let before = synthetic::billing_count();
            assert!(workbuddy_fixture_login(&service, provider_id, attempt)
                .await
                .is_err());
            assert_eq!(synthetic::billing_count(), before);
        }
        attempt += 1;
        synthetic::configure(
            0,
            if provider_id == "workbuddy_intl" {
                10
            } else {
                0
            },
        );
        let personal = workbuddy_fixture_login(&service, provider_id, attempt)
            .await
            .unwrap();
        let credential = store::load_versioned(&personal)
            .unwrap()
            .unwrap()
            .credential;
        assert!(provider.refresh(&credential).await.unwrap().is_some());
        for &fault in faults {
            synthetic::configure(0, fault);
            let before = synthetic::billing_count();
            assert!(provider.refresh(&credential).await.is_err());
            assert_eq!(synthetic::billing_count(), before);
        }
    }

    synthetic::configure(2, 10);
    let team = workbuddy_fixture_login(&service, "workbuddy_intl", attempt + 1)
        .await
        .unwrap();
    let provider = providers::registry()
        .into_iter()
        .find(|p| p.id() == "workbuddy_intl")
        .unwrap();
    let credential = store::load_versioned(&team).unwrap().unwrap().credential;
    assert!(provider.refresh(&credential).await.unwrap().is_some());
    for fault in [8, 9] {
        synthetic::configure(2, fault);
        assert!(provider.refresh(&credential).await.is_err());
    }
    assert_eq!(store::configured_accounts().len(), 3);
    assert_eq!(
        service.cache.read().unwrap()[&team]
            .credits
            .as_ref()
            .unwrap()
            .primary
            .as_ref()
            .unwrap()
            .label,
        "团队成员可用积分"
    );
}

#[tokio::test]
async fn wb_t03_unreadable_slot_is_visible_other_slots_refresh_and_recovery_clears_it() {
    let isolation = Isolation::new().await;
    let service = Sandbox::default();
    synthetic::configure(0, 0);
    let china = workbuddy_fixture_login(&service, "workbuddy_cn", 1)
        .await
        .unwrap();
    let intl = workbuddy_fixture_login(&service, "workbuddy_intl", 2)
        .await
        .unwrap();
    let previous = service.cache.read().unwrap()[&china].clone();
    let path = isolation.path.path().join("credentials.json");
    let original = std::fs::read(&path).unwrap();
    let mut unreadable: Value = serde_json::from_slice(&original).unwrap();
    unreadable[&china] = json!("synthetic-unreadable-slot");
    store::write_private(&path, &serde_json::to_vec(&unreadable).unwrap()).unwrap();

    synthetic::configure(0, 2);
    scheduler::refresh_once(&service.cache).await;
    let store_failure = service.cache.read().unwrap()[&china].clone();
    assert_eq!(store_failure.status, HealthStatus::NetworkError);
    assert_eq!(store_failure.fetched_at, previous.fetched_at);
    assert_eq!(
        store_failure.last_error.as_deref(),
        Some("无法读取账户凭证，请稍后重试")
    );
    assert_eq!(
        service.cache.read().unwrap()[&intl].status,
        HealthStatus::Ok
    );
    let sibling = store::load_versioned(&intl).unwrap().unwrap();
    assert!(sibling.credential.data["access_token"]
        .as_str()
        .unwrap()
        .ends_with(".rotated"));
    // Repair only the corrupted slot and keep the other slot's successful update.
    let mut restored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let original: Value = serde_json::from_slice(&original).unwrap();
    restored[&china] = original[&china].clone();
    store::write_private(&path, &serde_json::to_vec(&restored).unwrap()).unwrap();
    scheduler::refresh_once(&service.cache).await;
    let recovered = service.cache.read().unwrap()[&china].clone();
    assert_eq!(recovered.status, HealthStatus::Ok);
    assert_eq!(recovered.last_error, None);

    // An unreadable store manifest cannot make previously cached data look fresh.
    store::write_private(&path, b"synthetic-invalid-store").unwrap();
    scheduler::refresh_once(&service.cache).await;
    assert!(service
        .cache
        .read()
        .unwrap()
        .values()
        .all(|card| card.status == HealthStatus::NetworkError));
}

#[tokio::test]
async fn wb_t03_write_failure_marks_only_observed_snapshot_and_cannot_revive_deleted_slot() {
    let isolation = Isolation::new().await;
    let path = isolation.path.path().join("credentials.json");
    let cache = scheduler::new_snapshots();
    for change in ["no change", "reauthorize", "delete"] {
        let old = Credential {
            data: json!({"access_token":"expired-fixture","account_label":"old-fixture"}),
        };
        let account = store::create_credential("codex", &old).unwrap();
        scheduler::publish_snapshot(&cache, &account, codex_snapshot(HealthStatus::Ok, 1));
        let old_snapshot = cache.read().unwrap()[&account].clone();
        let provider = CodexFixture {
            response: Some(json!({"access_token":"fresh-fixture"})),
            pause: Some((Notify::new(), Notify::new())),
        };
        let (started, resume) = provider.pause.as_ref().unwrap();
        let (_, backup) = tokio::join!(
            scheduler::fetch_one(&cache, &provider, &account, Some(old_snapshot)),
            async {
                started.notified().await;
                match change {
                    "reauthorize" => {
                        let current = store::load_versioned(&account).unwrap().unwrap();
                        let new = Credential {
                            data: json!({"access_token":"reauthorized-fixture"}),
                        };
                        store::save_browser_credential(
                            "codex",
                            Some((&account, current.revision)),
                            &new,
                            |_, _| Ok(true),
                            |id| {
                                scheduler::publish_snapshot(
                                    &cache,
                                    id,
                                    codex_snapshot(HealthStatus::Ok, 10),
                                )
                            },
                        )
                        .unwrap();
                    }
                    "delete" => scheduler::delete_account(&cache, &account).unwrap(),
                    _ => {}
                }
                // Fail during the persistence phase, after the provider read.
                let backup = std::fs::read(&path).unwrap();
                store::write_private(&path, b"synthetic-store-write-phase-failure").unwrap();
                resume.notify_one();
                backup
            },
        );
        store::write_private(&path, &backup).unwrap();
        let current = cache.read().unwrap().get(&account).cloned();
        match change {
            "no change" => {
                let stale = current.unwrap();
                assert_eq!(stale.status, HealthStatus::NetworkError);
                assert_eq!(stale.fetched_at, 1);
                assert_eq!(
                    stale.last_error.as_deref(),
                    Some("无法保存更新后的账户凭证，请稍后重试")
                );
                scheduler::fetch_one(
                    &cache,
                    &CodexFixture {
                        response: Some(json!({"access_token":"recovered-fixture"})),
                        pause: None,
                    },
                    &account,
                    Some(stale),
                )
                .await;
                assert_eq!(cache.read().unwrap()[&account].status, HealthStatus::Ok);
            }
            "reauthorize" => {
                assert_eq!(current.as_ref().unwrap().status, HealthStatus::Ok);
                assert_eq!(current.unwrap().fetched_at, 10);
                assert_eq!(
                    store::load_versioned(&account)
                        .unwrap()
                        .unwrap()
                        .credential
                        .data["access_token"],
                    "reauthorized-fixture"
                );
            }
            _ => assert!(current.is_none() && store::load_versioned(&account).unwrap().is_none()),
        }
    }
}

fn codex_fixture_id(account: &str) -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let data = json!({"chatgpt_account_id": account, "preferred_username":"合成账号"});
    format!(
        "synthetic.{}.fixture",
        URL_SAFE_NO_PAD.encode(data.to_string())
    )
}

#[tokio::test]
async fn wb_t04_codex_two_refresh_paths_preserve_extensions_in_encrypted_slot() {
    let _isolation = Isolation::new().await;
    let cache = scheduler::new_snapshots();
    for (access, has_identity) in [("live-fixture", false), ("expired-fixture", true)] {
        let mut old = Credential {
            data: json!({
                "access_token": access, "account_id":"fixture-codex", "refresh_token":"old-fixture",
                "future": {"typed":[1,{"untouched":true}]},
            }),
        };
        if has_identity {
            old.data["id_token"] = json!(codex_fixture_id("fixture-codex"));
            old.data["account_label"] = json!("旧合成账号");
        }
        let account = store::create_credential("codex", &old).unwrap();
        let prior = store::load_versioned(&account).unwrap().unwrap();
        let response = if has_identity {
            json!({"access_token":"new-fixture","id_token":null})
        } else {
            json!({"access_token":"new-fixture","refresh_token":"rotated-fixture",
                "id_token":codex_fixture_id("fixture-codex")})
        };
        let provider = CodexFixture {
            response: Some(response),
            pause: None,
        };
        scheduler::fetch_one(&cache, &provider, &account, None).await;
        let new = store::load_versioned(&account).unwrap().unwrap().credential;
        assert_eq!(new.data["future"], old.data["future"]);
        assert_eq!(new.data["access_token"], "new-fixture");
        if has_identity {
            assert!(new.data.get("id_token").is_none());
            assert!(new.data.get("account_label").is_none());
            assert_eq!(new.data["refresh_token"], "old-fixture");
        } else {
            assert_eq!(new.data["account_label"], "合成账号");
            assert_eq!(new.data["refresh_token"], "rotated-fixture");
        }
        assert!(
            store::save_if_current(&account, prior.revision, &prior.credential)
                .unwrap()
                .is_none()
        );
        assert!(providers::codex::refreshed_credential(
            &new,
            &json!({
                "access_token":"other-fixture", "id_token":codex_fixture_id("different-fixture")
            })
        )
        .is_err());
        let persisted = store::load_versioned(&account).unwrap().unwrap();
        assert_eq!(persisted.credential.data, new.data);
    }
}

#[tokio::test]
async fn wb_t03_present_malformed_slot_is_stale_and_unknown_extensions_survive() {
    let isolation = Isolation::new().await;
    let service = Sandbox::default();
    synthetic::configure(0, 0);
    let broken = workbuddy_fixture_login(&service, "workbuddy_cn", 1)
        .await
        .unwrap();
    let sibling = workbuddy_fixture_login(&service, "workbuddy_intl", 2)
        .await
        .unwrap();
    let path = isolation.path.path().join("credentials.json");
    let original: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let unknown = "workbuddy_cn#future-top-level-extension";
    let extension = json!({"schema": 7, "metadata": [null, {"preserve": true}]});

    for malformed in [Value::Null, json!({"not_ciphertext": "synthetic-marker"})] {
        let previous = service.cache.read().unwrap()[&broken].clone();
        let mut damaged = original.clone();
        damaged[&broken] = malformed.clone();
        damaged[unknown] = extension.clone();
        damaged["another_extension"] = Value::Null;
        store::write_private(&path, &serde_json::to_vec(&damaged).unwrap()).unwrap();

        synthetic::configure(0, 2);
        scheduler::refresh_once(&service.cache).await;
        let stale = service.cache.read().unwrap()[&broken].clone();
        assert_eq!(stale.status, HealthStatus::NetworkError, "slot {malformed}");
        assert_eq!(stale.fetched_at, previous.fetched_at);
        assert_eq!(
            stale.last_error.as_deref(),
            Some("无法读取账户凭证，请稍后重试")
        );
        assert_eq!(
            serde_json::to_value(&stale.credits).unwrap(),
            serde_json::to_value(&previous.credits).unwrap()
        );
        assert_eq!(
            service.cache.read().unwrap()[&sibling].status,
            HealthStatus::Ok
        );
        assert_eq!(service.cache.read().unwrap().len(), 2);
        let mut repaired: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_ne!(
            repaired[&sibling], original[&sibling],
            "valid sibling renewed"
        );
        assert_eq!(repaired[&broken], malformed);
        assert_eq!(repaired[unknown], extension);
        assert_eq!(repaired.get("another_extension"), Some(&Value::Null));
        assert!(store::configured_accounts()
            .iter()
            .all(|account| account.account_id == sibling));

        repaired[&broken] = original[&broken].clone();
        store::write_private(&path, &serde_json::to_vec(&repaired).unwrap()).unwrap();
        synthetic::configure(0, 0);
        scheduler::refresh_once(&service.cache).await;
        let recovered = service.cache.read().unwrap()[&broken].clone();
        assert_eq!(recovered.status, HealthStatus::Ok);
        assert_eq!(recovered.last_error, None);
    }
}

#[tokio::test]
async fn wb_t03_malformed_slot_error_loses_to_deletion_reauthorization_and_new_publication() {
    let isolation = Isolation::new().await;
    let path = isolation.path.path().join("credentials.json");
    let cache = scheduler::new_snapshots();
    let provider = CodexFixture::default();
    let credential = Credential {
        data: json!({"access_token":"fixture-current","account_label":"合成账号"}),
    };

    // Hold the cache publication from the beginning of each refresh and drive
    // the same fetch_one path after the interleaving. No timing or sleeps.
    for action in ["delete", "reauthorize", "publish"] {
        let account = store::create_credential("codex", &credential).unwrap();
        scheduler::publish_snapshot(&cache, &account, codex_snapshot(HealthStatus::Ok, 1));
        let observed = cache.read().unwrap()[&account].clone();
        let expected = store::load_versioned(&account).unwrap().unwrap().revision;
        if action == "reauthorize" {
            let next = Credential {
                data: json!({"access_token":"fixture-reauthorized"}),
            };
            store::save_browser_credential(
                "codex",
                Some((&account, expected)),
                &next,
                |_, _| Ok(true),
                |id| scheduler::publish_snapshot(&cache, id, codex_snapshot(HealthStatus::Ok, 2)),
            )
            .unwrap();
        }
        if action == "publish" {
            scheduler::publish_snapshot(&cache, &account, codex_snapshot(HealthStatus::Ok, 3));
        }

        let mut store_file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        store_file[&account] = Value::Null;
        store::write_private(&path, &serde_json::to_vec(&store_file).unwrap()).unwrap();
        let accounts = store::configured_accounts_strict(|id| id == account).unwrap();
        assert!(accounts.iter().any(|entry| entry.account_id == account));
        assert!(store::load_versioned(&account).is_err());

        if action == "delete" {
            scheduler::delete_account(&cache, &account).unwrap();
            assert!(store::load_versioned(&account).unwrap().is_none());
        }
        let latest = cache.read().unwrap().get(&account).cloned();
        scheduler::fetch_one(&cache, &provider, &account, Some(observed)).await;
        let after = cache.read().unwrap().get(&account).cloned();
        if let Some(latest) = latest {
            let after = after.unwrap();
            assert!(Arc::ptr_eq(&latest, &after), "{action}");
            assert_eq!(after.status, HealthStatus::Ok);
            assert_eq!(after.last_error, None);
        } else {
            assert!(after.is_none());
        }
    }
}

#[cfg(feature = "workbuddy-desktop-qa-synthetic")]
#[tokio::test]
async fn desktop_qa_private_dispatch_card_refresh_and_cold_restore() {
    let fixture = Isolation::new().await;
    synthetic::configure(0, 0);
    let service = Sandbox::default();
    let auth = &service.auth;
    let prepare = |generation| {
        let form = FormAttempt {
            form_id: "synthetic-qa-private-dispatch".into(),
            generation,
        };
        let ticket = auth.prepare("workbuddy_cn", &form, None).unwrap();
        Proof { form, ticket }
    };

    let rejected = prepare(1);
    let answer = auth
        .begin_with(&rejected, || async {
            Ok(|_| async { bail!("synthetic opener rejected") })
        })
        .await;
    assert!(Result::<()>::is_err(&answer));
    assert!(auth.finish(&rejected, &service.cache).await.is_err());

    let cancelled = prepare(2);
    let (answer, _) = tokio::join!(
        auth.begin_with(&cancelled, || async {
            Ok(|_| std::future::pending::<Result<()>>())
        }),
        async {
            tokio::task::yield_now().await;
            auth.cancel(&cancelled.form).unwrap();
        }
    );
    assert!(answer.is_err());
    assert!(store::configured_accounts().is_empty());

    let accepted = prepare(3);
    let opener = crate::platform::desktop_qa::BrowserOpener::prepare()
        .await
        .unwrap();
    let reply = auth
        .begin_with(&accepted, || async { Ok(|url| opener.dispatch(url)) })
        .await
        .map(|()| String::new())
        .unwrap();
    assert!(reply.is_empty());
    let id = auth.finish(&accepted, &service.cache).await.unwrap();
    assert_eq!(store::configured_accounts().len(), 1);
    let cards = service.call("get_account_cards", &json!({})).await.unwrap();
    assert_eq!(
        cards[0]["primary"]["exact_decimal"],
        "9007199254740993.123456789012345678"
    );
    assert!(!cards.to_string().contains("synthetic-subject"));

    let billing = synthetic::billing_count();
    service.call("on_panel_open", &json!({})).await.unwrap();
    assert_eq!(synthetic::billing_count(), billing + 1);

    let cold = Sandbox::default();
    assert!(cold.cache.read().unwrap().is_empty());
    cold.call("on_panel_open", &json!({})).await.unwrap();
    let cards = cold.call("get_account_cards", &json!({})).await.unwrap();
    assert_eq!(cards[0]["account_id"], id);
    assert_eq!(
        cards[0]["primary"]["exact_decimal"],
        "9007199254740993.123456789012345678"
    );

    let ciphertext = std::fs::read_to_string(fixture.path.path().join("credentials.json")).unwrap();
    assert!(!ciphertext.contains("synthetic"));
    assert!(!ciphertext.contains("access_token"));
    assert_eq!(
        std::fs::metadata(fixture.path.path().join("credentials.key"))
            .unwrap()
            .len(),
        32
    );

    synthetic::configure(1, 0);
    let sibling = prepare(4);
    let opener = crate::platform::desktop_qa::BrowserOpener::prepare()
        .await
        .unwrap();
    auth.begin_with(&sibling, || async { Ok(|url| opener.dispatch(url)) })
        .await
        .unwrap();
    let sibling_id = auth.finish(&sibling, &cold.cache).await.unwrap();
    assert_ne!(id, sibling_id);
    assert_eq!(store::configured_accounts().len(), 2);
    assert_eq!(
        cold.call("get_account_cards", &json!({}))
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    synthetic::configure(0, 0);
}
