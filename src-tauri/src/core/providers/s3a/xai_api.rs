use super::{
    empty_snapshot,
    http::{Http, Readout},
    opaque,
};
use crate::core::providers::*;
use anyhow::{anyhow, bail, Result};
use reqwest::StatusCode;
use serde_json::Value;

const MANAGEMENT: &str = "https://management-api.x.ai";
const VALIDATION: &str = "/auth/management-keys/validation";

#[derive(Default)]
pub(crate) struct XaiApi {
    // Default registry instances have no transport. Only explicit offline
    // fixtures can use this adapter until the production acceptance gate.
    pub(super) http: Option<Http>,
}

fn team_id(team: &str) -> bool {
    team.len() == 36
        && team.bytes().enumerate().all(|(offset, byte)| {
            if matches!(offset, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn validated_team(value: &Value, expected: &str) -> bool {
    value.get("scope").and_then(Value::as_str) == Some("SCOPE_TEAM")
        && value.get("scopeId").and_then(Value::as_str) == Some(expected)
        && value
            .get("apiKeyId")
            .and_then(Value::as_str)
            .is_some_and(|key_id| opaque(key_id, 128))
        && match value.get("teamId") {
            None | Some(Value::Null) => true,
            Some(team) => team.as_str() == Some(expected),
        }
}

pub(super) fn prepaid_credit(value: &Value, team: &str) -> Result<ExactDecimal> {
    if let Some(changes) = value.get("changes") {
        let changes = changes
            .as_array()
            .ok_or_else(|| anyhow!("xAI 余额记录格式无效"))?;
        if changes
            .iter()
            .any(|change| change.get("teamId").and_then(Value::as_str) != Some(team))
        {
            bail!("xAI 余额记录与已验证团队不匹配");
        }
    }
    let value = &value["total"]["val"];
    let cents = match value {
        Value::String(text) if text.len() <= 20 => text.parse::<i64>().ok(),
        Value::Number(number) => number.as_i64(),
        _ => None,
    }
    .ok_or_else(|| anyhow!("xAI 未返回有效的美元分余额"))?;
    // The documented PURCHASE example records $10 of prepaid credit as
    // -1000 cents. Positive totals have no demonstrated available-credit meaning.
    if cents > 0 {
        bail!("xAI 返回的余额方向尚无法验证");
    }
    let cents = cents.unsigned_abs();
    ExactDecimal::try_from(format!("{}.{:02}", cents / 100, cents % 100))
        .map_err(|_| anyhow!("xAI 余额金额格式无效"))
}

fn authorized_reply(reply: Readout) -> Result<Value> {
    match reply.status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            // A static, typed access rejection, never the service's error body.
            Err(anyhow::Error::new(ManagementAccess(reply.status)))
        }
        _ => reply.success(),
    }
}

#[derive(Debug)]
struct ManagementAccess(StatusCode);

impl std::fmt::Display for ManagementAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            StatusCode::UNAUTHORIZED => {
                f.write_str("xAI Management Key 已失效，请更换（HTTP 401）")
            }
            _ => f.write_str("xAI Management Key 缺少读取权限（HTTP 403）"),
        }
    }
}

impl std::error::Error for ManagementAccess {}

impl XaiApi {
    async fn query(&self, credential: &Credential) -> Result<ProviderSnapshot> {
        let http = self
            .http
            .as_ref()
            .ok_or_else(|| anyhow!("xAI 管理余额入口尚未开放"))?;
        let secret = credential
            .data
            .get("management_key")
            .and_then(Value::as_str)
            .filter(|key| opaque(key, 4096))
            .ok_or_else(|| anyhow!("需要 xAI Management Key"))?;
        let team = credential
            .data
            .get("team_id")
            .and_then(Value::as_str)
            .filter(|team| team_id(team))
            .ok_or_else(|| anyhow!("xAI Team ID 必须为 UUID"))?
            .to_ascii_lowercase();
        let validation = authorized_reply(
            http.json(
                http.client
                    .get(format!("{MANAGEMENT}{VALIDATION}"))
                    .bearer_auth(secret),
            )
            .await?,
        )?;
        if !validated_team(&validation, &team) {
            bail!("xAI Management Key 未绑定所选团队");
        }
        let path = format!("/v1/billing/teams/{team}/prepaid/balance");
        let balance = authorized_reply(
            http.json(
                http.client
                    .get(format!("{MANAGEMENT}{path}"))
                    .bearer_auth(secret),
            )
            .await?,
        )?;
        Ok(self.snapshot(&team, prepaid_credit(&balance, &team)?))
    }

    pub(super) fn snapshot(&self, team: &str, amount: ExactDecimal) -> ProviderSnapshot {
        let mut snapshot = empty_snapshot(self);
        snapshot.account_label = Some(format!("团队 · …{}", &team[team.len() - 8..]));
        snapshot.credits = Some(CreditBalance {
            primary: Some(CreditAmount {
                label: "API 预付余额".into(),
                amount: Some(amount),
                expires_at: None,
            }),
            details: Vec::new(),
        });
        snapshot.fidelity = Fidelity::Exact;
        snapshot.status = HealthStatus::Ok;
        snapshot
    }
}

#[async_trait]
impl Provider for XaiApi {
    fn id(&self) -> &'static str {
        "xai_api"
    }
    fn display_name(&self) -> &'static str {
        "xAI API"
    }
    fn brand(&self) -> Brand {
        Brand::Xai
    }
    fn billing_mode(&self) -> BillingMode {
        BillingMode::PayAsYouGo
    }
    fn add_description(&self) -> &'static str {
        "团队 API 预付余额"
    }
    fn detail_url(&self) -> Option<&'static str> {
        Some("https://console.x.ai")
    }
    fn enabled(&self) -> bool {
        false
    }

    fn auth_spec(&self) -> AuthSpec {
        AuthSpec::ApiKey {
            fields: vec![
                AuthField {
                    key: "team_id",
                    label: "Team ID",
                    placeholder: "团队 UUID",
                    secret: false,
                    required: true,
                    options: None,
                },
                AuthField {
                    key: "management_key",
                    label: "Management Key",
                    placeholder: "",
                    secret: true,
                    required: true,
                    options: None,
                },
            ],
            hint: "请使用所选团队具有余额读取权限的 Management Key。",
        }
    }

    fn present(&self, snapshot: &ProviderSnapshot) -> presentation::AccountCardModel {
        let mut card = presentation::present(snapshot, self.brand(), self.card_config(), None);
        // The prepaid credit uses the existing exact-decimal wire field.
        if card.primary.exact_decimal.is_some() {
            card.primary.unit = Some(QuotaUnit::Currency("USD".into()));
        }
        card
    }

    async fn validate_key(&self, credential: &Credential) -> Result<()> {
        self.query(credential).await.map(drop)
    }

    async fn fetch(&self, credential: &Credential) -> Result<ProviderSnapshot> {
        match self.query(credential).await {
            Err(error) if error.is::<ManagementAccess>() => {
                let access = error.downcast::<ManagementAccess>()?;
                let mut snapshot = empty_snapshot(self);
                snapshot.status = if access.0 == StatusCode::UNAUTHORIZED {
                    HealthStatus::AuthExpired
                } else {
                    HealthStatus::PermissionDenied
                };
                snapshot.fetched_at = 0;
                snapshot.last_error = Some(access.to_string());
                Ok(snapshot)
            }
            result => result,
        }
    }
}
