use super::*;
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

const ROOT: &str = "https://api.qoder.com/v1/organizations";
const PAGE_SIZE: usize = 20;
const MAX_PAGES: usize = 8;

#[derive(Default)]
pub(crate) struct Qoder {
    pub(super) http: Option<Http>,
}

#[derive(Clone, Copy)]
enum Scope {
    Shared,
    Service,
}

impl Scope {
    fn read(data: &Value) -> Result<Self> {
        match data["package_scope"].as_str() {
            Some("organization_shared") => Ok(Self::Shared),
            Some("service_accounts") => Ok(Self::Service),
            _ => bail!("请选择 Qoder 组织资源包的范围"),
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::Shared => "resource-packages",
            Self::Service => "service-accounts/resource-packages",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Shared => "组织共享包",
            Self::Service => "服务账号专用包",
        }
    }

    fn package_kind(self, row: &Value) -> &'static str {
        match self {
            Self::Shared => "组织共享包",
            Self::Service if row["targetId"].as_str() == Some("") => "服务账号共享包",
            Self::Service if row["targetId"].is_string() => "绑定的服务账号专用包",
            Self::Service => "服务账号专用包",
        }
    }
}

struct Package<'a> {
    name: Option<&'a str>,
    kind: &'static str,
    status: &'static str,
    expires_at: Option<i64>,
    remaining: Option<ExactDecimal>,
    used: Option<Amount>,
    limit: Option<Amount>,
}

fn package_status(row: &Value, expires_at: Option<i64>) -> &'static str {
    match row["status"].as_str() {
        Some("active")
            if expires_at.is_some_and(|expiry| expiry <= chrono::Utc::now().timestamp()) =>
        {
            "已过期"
        }
        Some("active") => "有效状态",
        Some("exhausted") => "已用尽",
        Some("expired") => "已过期",
        Some("suspended") => "已暂停",
        Some("refunded") => "已退款",
        _ => "状态未知",
    }
}

fn package_details(scope: Scope, rows: &[Value]) -> Vec<CreditAmount> {
    let mut counts = HashMap::new();
    let packages: Vec<_> = rows
        .iter()
        .map(|row| {
            let name = display_label(&row["name"], 40).filter(|name| {
                row["targetId"]
                    .as_str()
                    .is_none_or(|target| target.is_empty() || !name.contains(target))
            });
            if let Some(name) = name {
                *counts.entry(name).or_insert(0_usize) += 1;
            }
            let expires_at = instant(&row["expiresAt"]);
            Package {
                name,
                kind: scope.package_kind(row),
                status: package_status(row, expires_at),
                expires_at,
                remaining: Amount::read(&row["remainingValue"]).and_then(|amount| amount.exact()),
                used: Amount::read(&row["usedValue"]),
                limit: Amount::read(&row["limitValue"]),
            }
        })
        .collect();
    let mut details = Vec::new();
    for (index, package) in packages.into_iter().enumerate() {
        let name = match package.name {
            Some(name) if counts[name] == 1 => format!("{name} · {}", package.kind),
            Some(name) => format!("{name} · {} · {}", package.kind, index + 1),
            None => format!("{} · {}", package.kind, index + 1),
        };
        if package.remaining.is_none() {
            for (label, amount) in [("累计用量", package.used), ("资源包上限", package.limit)]
            {
                details.extend(
                    amount.and_then(|amount| detail(format!("{name} · {label}"), amount, None)),
                );
            }
        }
        details.push(CreditAmount {
            label: format!("{name} · {} · 名义剩余", package.status),
            amount: package.remaining,
            expires_at: package.expires_at,
        });
    }
    details
}

impl Qoder {
    async fn read_packages(&self, credential: &Credential) -> Result<ProviderSnapshot> {
        let http = transport(self.http.as_ref())?;
        let key = field(&credential.data, "organization_key", 4096)?;
        let org = field(&credential.data, "organization_id", 128)?;
        if !org
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        {
            bail!("Qoder 组织 ID 格式无效");
        }
        let scope = Scope::read(&credential.data)?;
        let url = format!("{ROOT}/{org}/{}", scope.path());
        let mut packages = HashSet::new();
        let mut cursors = HashSet::new();
        let mut cursor: Option<String> = None;
        let mut observed = Vec::new();
        let mut incomplete = false;
        for _ in 0..MAX_PAGES {
            let mut request = http
                .client
                .get(&url)
                .bearer_auth(key)
                .query(&[("maxResults", PAGE_SIZE)]);
            if let Some(cursor) = &cursor {
                request = request.query(&[("nextToken", cursor)]);
            }
            let response = http.json(request).await?;
            if let Some(failure) = access_failure(self, response.status) {
                return Ok(failure);
            }
            let body = response.success()?;
            // The service verifies the key against the organization in the URL.
            if body
                .get("organizationId")
                .is_some_and(|value| value.as_str() != Some(org))
            {
                bail!("Qoder 响应的组织范围不匹配");
            }
            let rows = body["resourcePackages"]
                .as_array()
                .filter(|rows| rows.len() <= PAGE_SIZE)
                .ok_or_else(|| anyhow!("Qoder 资源包分页格式无效"))?;
            for row in rows {
                let id = field(row, "id", 128)?;
                if !packages.insert(id.to_owned()) {
                    bail!("Qoder 分页包含重复资源包");
                }
                let valid_scope = match scope {
                    Scope::Service => row["quotaKey"].as_str() == Some("big_model_credits"),
                    Scope::Shared => row.get("targetId").is_none() && row.get("quotaKey").is_none(),
                };
                if !valid_scope || row["unit"].as_str() != Some("credits") {
                    incomplete = true;
                    continue;
                }
                observed.push(row.clone());
            }
            cursor = match body.get("nextToken") {
                None | Some(Value::Null) => None,
                Some(Value::String(token)) if token.is_empty() => None,
                Some(Value::String(token))
                    if token.len() <= 4096
                        && token.bytes().all(|b| b.is_ascii_graphic())
                        && cursors.insert(token.clone()) =>
                {
                    Some(token.clone())
                }
                _ => bail!("Qoder 下一页游标无效或重复"),
            };
            if cursor.is_none() {
                let mut snapshot = empty_snapshot(self);
                snapshot.account_label = Some(scope.label().into());
                snapshot.status = HealthStatus::Unknown;
                let details = package_details(scope, &observed);
                snapshot.fidelity =
                    if incomplete || details.iter().any(|detail| detail.amount.is_none()) {
                        Fidelity::Partial
                    } else {
                        Fidelity::Exact
                    };
                snapshot.credits = Some(CreditBalance {
                    primary: None,
                    details,
                });
                return Ok(snapshot);
            }
        }
        bail!("Qoder 资源包查询超过安全分页范围")
    }
}

#[async_trait]
impl Provider for Qoder {
    fn id(&self) -> &'static str {
        "qoder_organization"
    }
    fn display_name(&self) -> &'static str {
        "Qoder 组织资源包"
    }
    fn brand(&self) -> Brand {
        Brand::Qoder
    }
    fn billing_mode(&self) -> BillingMode {
        BillingMode::Subscription
    }
    fn detail_url(&self) -> Option<&'static str> {
        Some("https://docs.qoder.com/account/teams/openapi/usage")
    }
    fn enabled(&self) -> bool {
        false
    }
    fn auth_spec(&self) -> AuthSpec {
        let mut scope = required("package_scope", "资源包范围", false);
        scope.options = Some(vec![
            ("organization_shared", "组织共享包"),
            ("service_accounts", "服务账号专用包"),
        ]);
        AuthSpec::ApiKey {
            fields: vec![
                required("organization_id", "国际站组织 ID", false),
                required("organization_key", "已有组织 API Key", true),
                scope,
            ],
            hint: "仅适用于国际站组织。组织共享包与服务账号专用包分别查询。",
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
                .unwrap_or("未验证 Qoder 组织权限")
        );
    }
    async fn fetch(&self, credential: &Credential) -> Result<ProviderSnapshot> {
        tokio::time::timeout(Duration::from_secs(22), self.read_packages(credential))
            .await
            .map_err(|_| anyhow!("Qoder 组织资源包查询超时"))?
    }
}
