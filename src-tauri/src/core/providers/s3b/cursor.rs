use super::*;
use crate::core::providers::s3a::http::Http;
use serde_json::json;
use std::time::Duration;

const PERSONAL_USAGE: &str =
    "https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage";
const TEAM_SPEND: &str = "https://api.cursor.com/teams/spend";
const TEAM_SCOPE: &str = "https://api.cursor.com/teams/model-access/configuration";
const SPEND_PAGE_SIZE: usize = 25;
const MAX_SPEND_PAGES: usize = 4;

#[derive(Default)]
pub(crate) struct Cursor {
    pub(super) http: Option<Http>,
    pub(super) team: bool,
}

fn legacy_percent(plan: &Value) -> Option<f64> {
    let read = |fields: &[&str]| Amount::agreed(fields.iter().filter_map(|field| plan.get(field)));
    let reported = read(&["totalPercentUsed", "percentUsed"]).ok()?;
    let limit = read(&["limit", "limitCents", "totalLimitCents"]).ok()?;
    let remaining = read(&["remaining", "remainingCents"]).ok()?;
    let consumed = read(&["includedSpend", "usedCents", "used"]).ok()?;
    let explicit = match reported {
        Some(amount) => Some(amount.in_range(100)?),
        None => None,
    };
    let Some(limit) = limit else {
        return explicit;
    };
    let remaining_used = match remaining {
        Some(amount) => Some(limit.difference(&amount)?),
        None => None,
    };
    let Some(used) = consumed.or(remaining_used) else {
        return explicit;
    };
    let Some((calculated_remaining, calculated_percent)) = limit.remaining_and_used_percent(&used)
    else {
        return explicit;
    };
    if remaining.is_some_and(|remaining| remaining != calculated_remaining) {
        return None;
    }
    if let Some(reported) = reported {
        return limit
            .used_percent_matches(&used, &reported)?
            .then_some(explicit?);
    }
    Some(calculated_percent)
}

impl Cursor {
    pub(crate) fn team() -> Self {
        Self {
            team: true,
            ..Self::default()
        }
    }

    pub(super) fn personal(&self, payload: &Value) -> ProviderSnapshot {
        let plan = &payload["planUsage"];
        let reset = reset_time(&payload["billingCycleEnd"])
            .or_else(|| reset_time(&plan["billingCycleEnd"]))
            .or_else(|| reset_time(&payload["periodEnd"]));
        // Only aliases of the legacy included pool participate; total spend
        // and additional usage settings do not describe its allowance.
        let percent = legacy_percent(plan);
        let mut windows = Vec::new();
        windows.extend(period_window(
            WindowPeriod::Month,
            "旧版月度含额",
            percent,
            reset,
        ));
        for (key, label) in [
            ("autoPercentUsed", "旧版第一方模型计量"),
            ("apiPercentUsed", "旧版 API 计量"),
        ] {
            let percent = Amount::read(&plan[key]).and_then(|value| value.in_range(100));
            if percent.is_some() {
                windows.extend(period_window(
                    WindowPeriod::Custom(0),
                    label,
                    percent,
                    reset,
                ));
            }
        }
        window_snapshot(self, windows, percent)
    }

    async fn team_read(&self, http: &Http, account: &Value) -> Result<ProviderSnapshot> {
        let key = field(account, "team_key", 4096)?;
        if key.contains(':') {
            bail!("Cursor Team Key 格式无效");
        }
        let team_id = field(account, "team_id", 20)?
            .parse::<u64>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| anyhow!("Cursor Team ID 必须为正整数"))?;
        let member = field(account, "member_id", 128)?;
        if !member.starts_with("user_") {
            bail!("Cursor 成员 ID 格式无效");
        }
        // The endpoint explicitly returns the team implied by the Basic key.
        // It is a preview read requiring models:read, never a policy change.
        let identity = http
            .json(http.client.get(TEAM_SCOPE).basic_auth(key, Some("")))
            .await?;
        if let Some(failure) = access_failure(self, identity.status) {
            return Ok(failure);
        }
        if identity.success()?["teamId"].as_u64() != Some(team_id) {
            bail!("Cursor Team Key 与所选团队不匹配");
        }
        let mut cycle_start = None;
        for page in 1..=MAX_SPEND_PAGES {
            let response = http
                .json(
                    http.client
                        .post(TEAM_SPEND)
                        .basic_auth(key, Some(""))
                        .json(&json!({"page": page, "pageSize": SPEND_PAGE_SIZE})),
                )
                .await?;
            if let Some(failure) = access_failure(self, response.status) {
                return Ok(failure);
            }
            let payload = response.success()?;
            let start = reset_time(&payload["subscriptionCycleStart"])
                .ok_or_else(|| anyhow!("Cursor 未返回当前账单周期"))?;
            if cycle_start
                .replace(start)
                .is_some_and(|previous| previous != start)
            {
                bail!("Cursor 分页期间账单周期发生变化");
            }
            let entries = payload["teamMemberSpend"]
                .as_array()
                .filter(|rows| rows.len() <= SPEND_PAGE_SIZE)
                .ok_or_else(|| anyhow!("Cursor 未返回有效的团队成员支出清单"))?;
            let mut rows = entries
                .iter()
                .filter(|row| row["userId"].as_str() == Some(member));
            if let Some(row) = rows.next() {
                if rows.next().is_some() {
                    bail!("Cursor 返回重复的成员支出记录");
                }
                return self.member_spend(row, team_id);
            }
            let pages = payload["totalPages"]
                .as_u64()
                .ok_or_else(|| anyhow!("Cursor 未返回可验证的分页范围"))?;
            if pages <= page as u64 {
                break;
            }
        }
        bail!("在本次有界账单查询中未找到所选成员")
    }

    fn member_spend(&self, row: &Value, team_id: u64) -> Result<ProviderSnapshot> {
        let overall = Amount::read(&row["overallSpendCents"]).and_then(Amount::dollars_from_cents);
        let extra = Amount::read(&row["spendCents"]).and_then(Amount::dollars_from_cents);
        let limit =
            Amount::read(&row["effectivePerUserLimitDollars"]).and_then(|amount| amount.exact());
        let monthly_limit =
            Amount::read(&row["monthlyLimitDollars"]).and_then(|amount| amount.exact());
        let money = |name: &str, amount: ExactDecimal| CreditAmount {
            label: name.into(),
            amount: Some(amount),
            expires_at: None,
        };
        let mut details = Vec::new();
        let primary = match (overall, extra) {
            (Some(total), extra) => {
                details.extend(extra.map(|amount| money("团队账单 · 本期额外支出", amount)));
                Some(money("团队账单 · 本期总支出", total))
            }
            (None, Some(extra)) => Some(money("团队账单 · 本期额外支出", extra)),
            (None, None) => None,
        };
        details.extend(limit.map(|amount| money("成员支出限额", amount)));
        details.extend(monthly_limit.map(|amount| money("成员月度配置限额", amount)));
        if primary.is_none() && details.is_empty() {
            bail!("Cursor 未返回可验证的成员支出或限额");
        }
        let mut snapshot = empty_snapshot(self);
        snapshot.account_label = Some(format!("团队 {team_id} · 成员账单"));
        snapshot.status = if primary.is_some() {
            HealthStatus::Ok
        } else {
            HealthStatus::Unknown
        };
        snapshot.credits = Some(CreditBalance { primary, details });
        snapshot.fidelity = Fidelity::Exact;
        Ok(snapshot)
    }
}

#[async_trait]
impl Provider for Cursor {
    fn id(&self) -> &'static str {
        if self.team {
            "cursor_team"
        } else {
            "cursor_subscription"
        }
    }
    fn display_name(&self) -> &'static str {
        if self.team {
            "Cursor 团队账单"
        } else {
            "Cursor 订阅"
        }
    }
    fn brand(&self) -> Brand {
        Brand::Cursor
    }
    fn billing_mode(&self) -> BillingMode {
        BillingMode::Subscription
    }
    fn detail_url(&self) -> Option<&'static str> {
        Some("https://cursor.com/dashboard")
    }
    fn enabled(&self) -> bool {
        false
    }
    fn auth_spec(&self) -> AuthSpec {
        let field = |key, label, secret| AuthField {
            key,
            label,
            placeholder: "",
            secret,
            required: true,
            options: None,
        };
        AuthSpec::ApiKey {
            fields: if self.team {
                vec![
                    field("team_id", "Team ID", false),
                    field("member_id", "成员 ID", false),
                    field("team_key", "Team API Key", true),
                ]
            } else {
                Vec::new()
            },
            hint: if self.team {
                "需要所选团队现有的只读账单及团队身份权限。"
            } else {
                "Cursor 个人账户授权入口尚未开放。"
            },
        }
    }
    fn card_config(&self) -> presentation::CardConfig {
        let mut config = subscription_config(self);
        config.primary_window = presentation::PrimaryWindowSelection::HighestNonCustom;
        config
    }

    fn present(&self, snapshot: &ProviderSnapshot) -> presentation::AccountCardModel {
        let mut card = presentation::present(snapshot, self.brand(), self.card_config(), None);
        if self.team {
            if card.primary.exact_decimal.is_some() {
                card.primary.unit = Some(QuotaUnit::Currency("USD".into()));
            }
            for item in &mut card.items {
                if let presentation::CardItem::Balance {
                    unit,
                    exact_decimal: Some(_),
                    ..
                } = item
                {
                    *unit = QuotaUnit::Currency("USD".into());
                }
            }
        }
        card
    }

    async fn validate_key(&self, credential: &Credential) -> Result<()> {
        if !self.team {
            bail!("Cursor 个人授权入口尚未开放");
        }
        let verified = self.fetch(credential).await?;
        if verified.status == HealthStatus::Ok {
            return Ok(());
        }
        bail!(
            "{}",
            verified
                .last_error
                .as_deref()
                .unwrap_or("Cursor 团队凭证未通过验证")
        );
    }

    async fn fetch(&self, credential: &Credential) -> Result<ProviderSnapshot> {
        let http = self
            .http
            .as_ref()
            .ok_or_else(|| anyhow!("Cursor 额度入口尚未开放"))?;
        let account = &credential.data;
        if self.team {
            return tokio::time::timeout(Duration::from_secs(16), self.team_read(http, account))
                .await
                .map_err(|_| anyhow!("Cursor 团队账单查询超时"))?;
        }
        let bearer = field(account, "access_token", 32768)?;
        field(account, "subject", 256)?;
        if account["billing_scope"].as_str() != Some("verified_legacy_personal") {
            bail!("Cursor 个人账户的额度周期尚无法验证");
        }
        let response = http
            .json(
                http.client
                    .post(PERSONAL_USAGE)
                    .bearer_auth(bearer)
                    .header("Connect-Protocol-Version", "1")
                    .json(&json!({})),
            )
            .await?;
        if let Some(failure) = access_failure(self, response.status) {
            return Ok(failure);
        }
        Ok(self.personal(&response.success()?))
    }
}
