use super::*;
use crate::core::{
    browser_auth::BrowserLogin,
    store,
    workbuddy::{
        auth,
        credits::{Credits, Expiry, Group, Scope},
        read_credits, QueryError, Readout, Region, WorkBuddyCredential,
    },
};
use anyhow::{anyhow, Result};
use chrono::Utc;

pub struct WorkBuddyProvider {
    region: Region,
}

impl WorkBuddyProvider {
    pub(crate) fn new(region: Region) -> Self {
        Self { region }
    }

    fn empty(&self, status: HealthStatus, last_error: Option<String>) -> ProviderSnapshot {
        ProviderSnapshot {
            account_id: String::new(),
            account_label: None,
            provider_id: self.id().into(),
            display_name: self.display_name().into(),
            plan_name: None,
            billing: self.billing_mode(),
            balance: None,
            credits: None,
            windows: vec![],
            fidelity: Fidelity::Partial,
            status,
            fetched_at: Utc::now().timestamp(),
            last_error,
        }
    }

    fn snapshot(&self, readout: Readout) -> Result<ProviderSnapshot> {
        let detail_error = match &readout.expiry {
            Expiry::Unavailable(error) => Some(format!("积分到期明细暂不可用：{error}")),
            _ => None,
        };
        let mut snapshot = self.empty(
            if readout.available == Credits::default() {
                HealthStatus::Exhausted
            } else if detail_error.is_some() {
                HealthStatus::Degraded
            } else {
                HealthStatus::Ok
            },
            detail_error,
        );
        let mut details = Vec::new();
        if let Some(amounts) = readout.packages {
            let (total_label, used_label) = match readout.scope {
                Scope::Personal => ("资源包周期总积分", "资源包本期已用"),
                Scope::TeamMember => ("团队成员额度上限", "团队成员已用"),
            };
            for (label, value) in [
                (total_label, amounts.total),
                (used_label, amounts.used),
                ("冻结积分", amounts.frozen),
            ] {
                if let Some(value) = value {
                    details.push(metric(label, value, None)?);
                }
            }
        }
        if let Some(groups) = readout.groups {
            for (kind, amounts) in groups {
                let label = match kind {
                    Group::PlanBase => "套餐基础剩余",
                    Group::PlanBonus => "套餐赠送剩余",
                    Group::Addon => "加量包剩余",
                    Group::Benefit => "活动权益剩余",
                    Group::Other => "其他积分剩余",
                };
                details.push(metric(label, amounts.remaining, None)?);
            }
        }
        if let Expiry::Earliest {
            at_unix_seconds,
            credits,
        } = readout.expiry
        {
            details.push(metric("最近到期积分", credits, Some(at_unix_seconds))?);
        }
        let label = match readout.scope {
            Scope::Personal => "可用积分",
            Scope::TeamMember => "团队成员可用积分",
        };
        snapshot.account_label = Some(
            match readout.scope {
                Scope::Personal => "个人账户",
                Scope::TeamMember => "团队账户",
            }
            .into(),
        );
        snapshot.credits = Some(CreditBalance {
            primary: Some(metric(label, readout.available, None)?),
            details,
        });
        if snapshot.last_error.is_none() {
            snapshot.fidelity = Fidelity::Estimated;
        }
        Ok(snapshot)
    }
}

fn metric(label: &str, amount: Credits, expires_at: Option<i64>) -> Result<CreditAmount> {
    Ok(CreditAmount {
        label: label.into(),
        amount: Some(ExactDecimal::try_from(amount.to_string()).map_err(|e| anyhow!("{e}"))?),
        expires_at,
    })
}

fn decode(credential: &Credential) -> Result<WorkBuddyCredential> {
    serde_json::from_value(credential.data.clone())
        .map_err(|_| anyhow!("WorkBuddy 凭证格式不受支持"))
}

#[async_trait]
impl BrowserLogin for WorkBuddyProvider {
    async fn begin(&self) -> Result<(reqwest::Url, String)> {
        Ok(auth::begin(self.region).await?)
    }

    async fn exchange(&self, state: &str) -> Result<Credential> {
        let credential = auth::authorize(self.region, state).await?;
        Ok(Credential {
            data: serde_json::to_value(credential)?,
        })
    }

    fn same_account(&self, left: &Credential, right: &Credential) -> Result<bool> {
        Ok(decode(left)?.same_account(&decode(right)?))
    }
}

#[async_trait]
impl Provider for WorkBuddyProvider {
    fn id(&self) -> &'static str {
        match self.region {
            Region::China => "workbuddy_cn",
            Region::International => "workbuddy_intl",
        }
    }

    fn display_name(&self) -> &'static str {
        match self.region {
            Region::China => "WorkBuddy 国内个人",
            Region::International => "WorkBuddy 国际",
        }
    }

    fn brand(&self) -> Brand {
        Brand::WorkBuddy
    }
    fn billing_mode(&self) -> BillingMode {
        BillingMode::Subscription
    }
    fn add_description(&self) -> &'static str {
        "可用积分与资源包"
    }

    fn detail_url(&self) -> Option<&'static str> {
        match self.region {
            Region::China => Some("https://www.workbuddy.cn"),
            Region::International => Some("https://www.workbuddy.ai"),
        }
    }

    fn auth_spec(&self) -> AuthSpec {
        AuthSpec::BrowserPoll {
            hint: match self.region {
                Region::China => {
                    "请在系统默认浏览器完成国内个人账户授权。重新授权时请使用同一账户。"
                }
                Region::International => {
                    "请在该地区的官方登录页面完成授权。若要重新授权，请使用原账号与团队。"
                }
            },
        }
    }

    fn browser_login(&self) -> Option<&dyn BrowserLogin> {
        Some(self)
    }

    fn enabled(&self) -> bool {
        #[cfg(all(feature = "workbuddy-desktop-qa", not(test)))]
        return self.region == Region::China && crate::core::desktop_qa::data_dir().is_ok();

        #[cfg(not(all(feature = "workbuddy-desktop-qa", not(test))))]
        return self.region.requests_enabled();
    }

    fn present(&self, snapshot: &ProviderSnapshot) -> presentation::AccountCardModel {
        let mut card = presentation::present(snapshot, self.brand(), self.card_config(), None);
        card.can_reauthorize = self.enabled();
        if let Some((_, slot)) = snapshot.account_id.split_once('#') {
            let suffix: String = slot
                .chars()
                .rev()
                .take(4)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let label = card.account_label.as_deref().unwrap_or("账户");
            card.account_label = Some(format!("{label} · {suffix}"));
        }
        if snapshot.credits.is_none() {
            card.primary.label = "可用积分".into();
            card.primary.unit = Some(QuotaUnit::Credits);
        }
        card
    }

    async fn fetch(&self, credential: &Credential) -> Result<ProviderSnapshot> {
        if !self.enabled() {
            return Ok(self.empty(HealthStatus::Degraded, Some("真实服务验收尚未开放".into())));
        }
        match read_credits(self.region, &decode(credential)?).await {
            Ok(readout) => self.snapshot(readout),
            Err(QueryError::Unauthorized) => Ok(self.empty(
                HealthStatus::AuthExpired,
                Some(QueryError::Unauthorized.to_string()),
            )),
            Err(error) => Ok(self.empty(
                if matches!(
                    error,
                    QueryError::UnsupportedTeam
                        | QueryError::Forbidden
                        | QueryError::InvalidResponse
                        | QueryError::InvalidIdentity
                ) {
                    HealthStatus::Degraded
                } else {
                    HealthStatus::NetworkError
                },
                Some(error.to_string()),
            )),
        }
    }

    async fn refresh(&self, credential: &Credential) -> Result<Option<Credential>> {
        if !self.enabled() {
            return Ok(None);
        }
        let credential_data = decode(credential)?;
        #[cfg(all(feature = "workbuddy-desktop-qa", not(test)))]
        crate::core::desktop_qa::claim_renewal()?;
        let refreshed = credential_data.refresh(self.region).await?;
        let mut result = credential.clone();
        store::merge_fields(&mut result.data, &serde_json::to_value(refreshed)?);
        Ok(Some(result))
    }
}
