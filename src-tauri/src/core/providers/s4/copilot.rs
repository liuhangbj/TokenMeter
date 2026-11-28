use super::*;
use chrono::{Datelike, Utc};
use reqwest::RequestBuilder;

const ROOT: &str = "https://api.github.com";

#[derive(Default)]
pub(crate) struct Copilot {
    pub(super) http: Option<Http>,
}

fn github_request(request: RequestBuilder, token: &str) -> RequestBuilder {
    request
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "TokenMeter")
        .header("X-GitHub-Api-Version", "2026-03-10")
}

fn login_segment(value: &Value) -> Option<&str> {
    let login = value.as_str()?;
    ((1..=39).contains(&login.len())
        && login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && login.as_bytes()[0].is_ascii_alphanumeric())
    .then_some(login)
}

fn is_copilot_product(value: &Value) -> bool {
    matches!(value.as_str(), Some("Copilot" | "Copilot AI Credits"))
}

impl Copilot {
    pub(super) fn read_report(
        &self,
        payload: &Value,
        login: &str,
        year: i32,
        month: u32,
    ) -> Result<ProviderSnapshot> {
        if !payload["user"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(login))
            || !payload["organization"].is_null()
        {
            bail!("Copilot 报表的个人账单账户不匹配");
        }
        let period = &payload["timePeriod"];
        if period["year"].as_i64() != Some(year.into())
            || period["month"].as_u64() != Some(month.into())
            || period.get("day").is_some_and(|day| !day.is_null())
        {
            bail!("Copilot 报表的账期不匹配");
        }
        let product_filter = !payload["product"].is_null();
        if !payload["model"].is_null()
            || (product_filter && !is_copilot_product(&payload["product"]))
        {
            bail!("Copilot 报表的筛选范围与请求不匹配");
        }
        let rows = payload["usageItems"]
            .as_array()
            .ok_or_else(|| anyhow!("Copilot 个人用量报表格式无效"))?;
        let mut recognized = Vec::new();
        let mut incomplete = false;
        for (index, row) in rows.iter().enumerate() {
            if product_filter && row["product"] != payload["product"] {
                bail!("Copilot 报表明细与产品范围不匹配");
            }
            if !is_copilot_product(&row["product"])
                || row["unitType"].as_str() != Some("ai-credits")
            {
                incomplete = true;
                continue;
            }
            let Some(quantity) =
                Amount::read(&row["grossQuantity"]).filter(|amount| amount.exact().is_some())
            else {
                incomplete = true;
                continue;
            };
            recognized.push((index + 1, quantity));
        }
        let total = recognized.first().and_then(|&(_, first)| {
            recognized[1..]
                .iter()
                .try_fold(first, |total, (_, quantity)| total.checked_add(quantity))
        });
        let total_unknown = total.is_none() && !recognized.is_empty();
        let mut snapshot = empty_snapshot(self);
        snapshot.account_label = Some("GitHub 个人账单".into());
        snapshot.status = HealthStatus::Unknown;
        snapshot.fidelity = if incomplete || total_unknown {
            Fidelity::Partial
        } else {
            Fidelity::Exact
        };
        let details = if total_unknown {
            recognized
                .iter()
                .filter_map(|(index, quantity)| {
                    detail(
                        format!("本月 AI 用量明细 {index} · 总量未知"),
                        *quantity,
                        None,
                    )
                })
                .collect()
        } else {
            let label = if incomplete || product_filter {
                "个人账单已识别的本月 AI 用量"
            } else {
                "个人账单本月 AI 用量"
            };
            total
                .and_then(|amount| detail(label, amount, None))
                .into_iter()
                .collect()
        };
        snapshot.credits = Some(CreditBalance {
            primary: None,
            details,
        });
        Ok(snapshot)
    }
}

#[async_trait]
impl Provider for Copilot {
    fn id(&self) -> &'static str {
        "github_copilot_billing"
    }
    fn display_name(&self) -> &'static str {
        "GitHub Copilot 个人账单"
    }
    fn brand(&self) -> Brand {
        Brand::GitHubCopilot
    }
    fn billing_mode(&self) -> BillingMode {
        BillingMode::Subscription
    }
    fn detail_url(&self) -> Option<&'static str> {
        Some("https://github.com/settings/billing/usage")
    }
    fn enabled(&self) -> bool {
        false
    }
    fn auth_spec(&self) -> AuthSpec {
        AuthSpec::ApiKey {
            fields: vec![
                required("github_user_id", "GitHub 数字用户 ID", false),
                required("read_key", "已有细粒度个人访问令牌", true),
            ],
            hint: "GitHub.com 个人账单需要 Plan（只读）权限。",
        }
    }
    async fn validate_key(&self, credential: &Credential) -> Result<()> {
        let snapshot = self.fetch(credential).await?;
        if snapshot.credits.is_some() {
            return Ok(());
        }
        bail!(
            "{}",
            snapshot
                .last_error
                .as_deref()
                .unwrap_or("未验证 Copilot 个人账单权限")
        );
    }
    async fn fetch(&self, credential: &Credential) -> Result<ProviderSnapshot> {
        let http = transport(self.http.as_ref())?;
        let token = field(&credential.data, "read_key", 4096)?;
        if !token.starts_with("github_pat_") {
            bail!("需要 GitHub 细粒度个人访问令牌");
        }
        let user_id = field(&credential.data, "github_user_id", 20)?
            .parse::<u64>()
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| anyhow!("GitHub 用户 ID 格式无效"))?;
        let response = http
            .json(github_request(
                http.client.get(format!("{ROOT}/user")),
                token,
            ))
            .await?;
        if let Some(failure) = access_failure(self, response.status) {
            return Ok(failure);
        }
        let identity = response.success()?;
        let login = login_segment(&identity["login"])
            .filter(|_| identity["id"].as_u64() == Some(user_id))
            .ok_or_else(|| anyhow!("GitHub 令牌与所选用户不匹配"))?;
        let now = Utc::now();
        let response = http
            .json(github_request(
                http.client
                    .get(format!(
                        "{ROOT}/users/{login}/settings/billing/ai_credit/usage"
                    ))
                    .query(&[("year", now.year()), ("month", now.month() as i32)]),
                token,
            ))
            .await?;
        if let Some(failure) = access_failure(self, response.status) {
            return Ok(failure);
        }
        self.read_report(&response.success()?, login, now.year(), now.month())
    }
}
