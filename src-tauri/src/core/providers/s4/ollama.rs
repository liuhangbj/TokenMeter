use super::*;
use chrono::Utc;

const BALANCE: CredentialReadScope = CredentialReadScope {
    endpoint: "https://ollama.com/api/balance",
    resource: "cloud_balance",
};

#[derive(Default)]
pub(crate) struct Ollama {
    pub(super) http: Option<Http>,
}

fn legacy_window(row: &Value, period: WindowPeriod, label: &str) -> Option<QuotaWindow> {
    let cap = Amount::read(&Value::from(100))?;
    let used = Amount::read(&row["remaining_percent"])
        .and_then(|remaining| cap.difference(&remaining))
        .and_then(|used| used.in_range(100));
    period_window(period, label, used, instant(&row["resets_at"]))
}

impl Ollama {
    pub(super) fn read_balance(&self, value: &Value) -> Result<ProviderSnapshot> {
        self.read_balance_at(value, Utc::now())
    }

    pub(super) fn read_balance_at(
        &self,
        value: &Value,
        now: DateTime<Utc>,
    ) -> Result<ProviderSnapshot> {
        if !value.is_object() {
            bail!("Ollama Cloud 余额响应格式无效");
        }
        let included = &value["included"];
        let purchased = Amount::read(&value["purchased"]["balance_usd"])
            .and_then(|amount| detail("另购剩余用量积分", amount, None));

        let monthly = included.get("balance_usd").is_some()
            || included.get("allowance_usd").is_some()
            || included.get("period").is_some();
        let legacy = included.get("session").is_some() || included.get("weekly").is_some();
        let mut primary = None;
        let mut details = Vec::new();
        let windows = match (monthly, legacy) {
            (false, true) => [
                legacy_window(&included["session"], WindowPeriod::Hours5, "旧套餐 5 小时"),
                legacy_window(&included["weekly"], WindowPeriod::Week, "旧套餐每周"),
            ]
            .into_iter()
            .flatten()
            .collect(),
            (true, false) => {
                let cap = Amount::read(&included["allowance_usd"]);
                let balance = Amount::read(&included["balance_usd"]);
                let period = &included["period"];
                let parse =
                    |field: &str| DateTime::parse_from_rfc3339(period[field].as_str()?).ok();
                let period = parse("from").zip(parse("until"));
                let range = match period {
                    Some((start, end)) if start < end && now < start => Some("未来账期观测"),
                    Some((start, end)) if start < end && now >= end => Some("历史账期观测"),
                    Some((start, end)) if start <= now && now < end => None,
                    _ => Some("账期未核实"),
                };
                if let Some(label) = range {
                    details.extend(balance.and_then(|amount| {
                        detail(format!("{label} · 套餐剩余用量积分"), amount, None)
                    }));
                    details.extend(cap.and_then(|amount| {
                        detail(format!("{label} · 套餐用量积分上限"), amount, None)
                    }));
                }
                let ratio = match (cap, balance) {
                    (Some(cap), Some(balance)) => cap.difference(&balance).and_then(|consumed| {
                        cap.remaining_and_used_percent(&consumed)
                            .map(|(_, percent)| percent)
                    }),
                    _ => None,
                };
                let contradictory = cap
                    .zip(balance)
                    .is_some_and(|(cap, balance)| cap.compare(&balance).is_lt());
                if range.is_none() && !contradictory {
                    primary =
                        balance.and_then(|amount| detail("本期套餐剩余用量积分", amount, None));
                    details.extend(
                        cap.and_then(|amount| detail("本期套餐用量积分上限", amount, None)),
                    );
                }
                if range.is_none() {
                    let end = period.map(|(_, end)| end.timestamp());
                    period_window(WindowPeriod::Month, "本期套餐用量积分", ratio, end)
                        .into_iter()
                        .collect()
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        };
        let mut snapshot = measured_windows(self, windows, true);
        if snapshot.status == HealthStatus::Exhausted {
            // Included credits running out cannot establish the account as a
            // whole is exhausted. Paid credits can be available separately.
            snapshot.status = HealthStatus::Unknown;
        }
        details.extend(purchased);
        if primary.is_some() || !details.is_empty() {
            snapshot.fidelity = Fidelity::Exact;
            snapshot.credits = Some(CreditBalance { primary, details });
        }
        Ok(snapshot)
    }
}

#[async_trait]
impl Provider for Ollama {
    fn id(&self) -> &'static str {
        "ollama_cloud"
    }
    fn display_name(&self) -> &'static str {
        "Ollama Cloud"
    }
    fn brand(&self) -> Brand {
        Brand::Ollama
    }
    fn billing_mode(&self) -> BillingMode {
        BillingMode::Subscription
    }
    fn detail_url(&self) -> Option<&'static str> {
        Some("https://ollama.com/settings")
    }
    fn enabled(&self) -> bool {
        false
    }
    fn credential_read_scope(&self) -> Option<CredentialReadScope> {
        Some(BALANCE)
    }
    fn auth_spec(&self) -> AuthSpec {
        AuthSpec::ApiKey {
            fields: vec![required("read_key", "已有 Ollama Cloud API Key", true)],
            hint: "验证此凭证能否查询额度。凭证查询范围 · 账号和共享池未核实。",
        }
    }
    fn card_config(&self) -> presentation::CardConfig {
        let mut config = subscription_config(self);
        config.primary_window = presentation::PrimaryWindowSelection::MostUsed;
        config.query_scope = Some(presentation::QueryScope::Credential);
        config
    }
    fn present(&self, snapshot: &ProviderSnapshot) -> presentation::AccountCardModel {
        let mut card = exact_usd(presentation::present(
            snapshot,
            self.brand(),
            self.card_config(),
            None,
        ));
        if card.primary.exact_decimal.is_some() {
            card.primary.health_used_percent = snapshot
                .windows
                .iter()
                .find(|window| window.period == WindowPeriod::Month)
                .and_then(|window| window.used);
        }
        card
    }
    async fn validate_key(&self, credential: &Credential) -> Result<()> {
        let snapshot = self.fetch(credential).await?;
        if snapshot.credits.is_some() {
            return Ok(());
        }
        validate_window_snapshot(snapshot)
    }
    async fn fetch(&self, credential: &Credential) -> Result<ProviderSnapshot> {
        let http = transport(self.http.as_ref())?;
        let key = BALANCE.key(credential)?;
        let response = http
            .json(http.client.get(BALANCE.endpoint).bearer_auth(key))
            .await?;
        if let Some(failure) = access_failure(self, response.status) {
            return Ok(failure);
        }
        self.read_balance(&response.success()?)
    }
}
