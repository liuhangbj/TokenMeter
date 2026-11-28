//! Synthetic WorkBuddy responses compiled only into the Rust test executable.
//! The real request is inspected but never sent. All identities and tokens below are fixture values.

use super::{http_error, Endpoint, QueryError, Region};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::{header::AUTHORIZATION, Request, StatusCode};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

static ACCOUNT: AtomicU8 = AtomicU8::new(0);
static FAULT: AtomicU8 = AtomicU8::new(0);
static BILLING_COUNT: AtomicUsize = AtomicUsize::new(0);
static REFRESH_COUNT: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn configure(account: u8, fault: u8) {
    ACCOUNT.store(account, Ordering::SeqCst);
    FAULT.store(fault, Ordering::SeqCst);
}

pub(crate) fn refresh_count() -> usize {
    REFRESH_COUNT.load(Ordering::SeqCst)
}

pub(crate) fn billing_count() -> usize {
    BILLING_COUNT.load(Ordering::SeqCst)
}

pub(crate) fn synthetic_identity_for_test() -> &'static str {
    "synthetic-subject-default"
}

fn profile(account: u8) -> Value {
    let uid = match account {
        1 => "synthetic-subject-other",
        _ => synthetic_identity_for_test(),
    };
    if account == 2 {
        json!({"uid":uid,"enterpriseId":"synthetic-tenant","type":"team"})
    } else {
        json!({"uid":uid,"type":"personal"})
    }
}

fn token(account: u8, rotated: bool, region: Region) -> Value {
    let payload = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&json!({
            "sub": profile(account)["uid"],
            "exp": 4102444800_i64,
            "synthetic_account": account,
        }))
        .expect("synthetic JSON"),
    );
    let generation = if rotated { "rotated" } else { "initial" };
    let mut result = json!({
        "accessToken":format!("synthetic.{payload}.{generation}"),
        "refreshToken":format!("synthetic-refresh-{}-{account}", region.platform()),
        "domain":region.domain(),
    });
    if account == 2 {
        result["enterpriseId"] = json!("synthetic-tenant");
    }
    result
}

fn identity(request: &Request) -> Result<(u8, bool), QueryError> {
    let header = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .ok_or(QueryError::Unauthorized)?;
    let rest = header
        .strip_prefix("Bearer synthetic.")
        .ok_or(QueryError::Unauthorized)?;
    let (payload, generation) = rest.split_once('.').ok_or(QueryError::Unauthorized)?;
    let decoded = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| QueryError::Unauthorized)?;
    let data: Value = serde_json::from_slice(&decoded).map_err(|_| QueryError::Unauthorized)?;
    let account = data
        .get("synthetic_account")
        .and_then(Value::as_u64)
        .and_then(|value| u8::try_from(value).ok())
        .ok_or(QueryError::Unauthorized)?;
    Ok((account, generation == "rotated"))
}

pub(super) async fn reply(
    region: Region,
    endpoint: Endpoint,
    request: Request,
) -> Result<Vec<u8>, QueryError> {
    if request.url().scheme() != "https" || request.url().host_str() != Some(region.domain()) {
        return Err(QueryError::InvalidIdentity);
    }
    let headers = request.headers();
    let fault = FAULT.load(Ordering::SeqCst);
    let data = match endpoint {
        Endpoint::AuthState => json!({
            "state":format!("synthetic-state-{}", ACCOUNT.load(Ordering::SeqCst)),
            "authUrl": format!("{}/synthetic/authorize", region.origin()),
        }),
        Endpoint::AuthToken => {
            if fault == 1 {
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
            let (_, state) = request
                .url()
                .query_pairs()
                .find(|(key, _)| key == "state")
                .ok_or(QueryError::InvalidIdentity)?;
            let account = state
                .strip_prefix("synthetic-state-")
                .and_then(|value| value.parse().ok())
                .ok_or(QueryError::InvalidIdentity)?;
            token(account, false, region)
        }
        Endpoint::Refresh => {
            let value = headers
                .get("x-refresh-token")
                .and_then(|value| value.to_str().ok())
                .ok_or(QueryError::Unauthorized)?;
            let prefix = format!("synthetic-refresh-{}-", region.platform());
            let account = value
                .strip_prefix(&prefix)
                .and_then(|value| value.parse().ok())
                .ok_or(QueryError::InvalidIdentity)?;
            REFRESH_COUNT.fetch_add(1, Ordering::SeqCst);
            token(account, true, region)
        }
        _ => {
            let (account, rotated) = identity(&request)?;
            if headers
                .get("x-domain")
                .and_then(|value| value.to_str().ok())
                != Some(region.domain())
            {
                return Err(QueryError::InvalidIdentity);
            }
            match endpoint {
                Endpoint::LoginAccount | Endpoint::Account => {
                    let mut profile = profile(account);
                    if fault == 7 {
                        profile.as_object_mut().unwrap().remove("type");
                    } else if fault == 8 {
                        profile["type"] = json!(42);
                    }
                    profile
                }
                Endpoint::Accounts => {
                    let mut entry = profile(account);
                    if fault == 7 {
                        entry.as_object_mut().unwrap().remove("type");
                    } else if fault == 8 {
                        entry["type"] = json!(42);
                    }
                    match fault {
                        9 => json!({"accounts":[entry,entry]}),
                        10 => json!({"accounts":[profile(0),profile(2)]}),
                        _ => json!({"accounts":[entry]}),
                    }
                }
                Endpoint::Summary | Endpoint::Team => {
                    BILLING_COUNT.fetch_add(1, Ordering::SeqCst);
                    match fault {
                        2 if !rotated => http_error(StatusCode::UNAUTHORIZED)?,
                        3 => http_error(StatusCode::TOO_MANY_REQUESTS)?,
                        4 => http_error(StatusCode::FORBIDDEN)?,
                        5 => http_error(StatusCode::REQUEST_TIMEOUT)?,
                        6 => http_error(StatusCode::INTERNAL_SERVER_ERROR)?,
                        _ => {}
                    }
                    if endpoint == Endpoint::Team {
                        if headers
                            .get("x-tenant-id")
                            .and_then(|value| value.to_str().ok())
                            != Some("synthetic-tenant")
                        {
                            return Err(QueryError::InvalidIdentity);
                        }
                        json!({"limitNum":"2000.10","credit":"19.01"})
                    } else {
                        if headers.contains_key("x-tenant-id") {
                            return Err(QueryError::InvalidIdentity);
                        }
                        json!({
                            "TotalCredits": if rotated { "1.000000000000000001" } else { "9007199254740993.123456789012345678" },
                            "Packages":[{"PackageCode":"synthetic-base","CycleRemainCapacity":"9007199254740993.123456789012345678","CycleFrozenCapacity":"0.125"}],
                            "CreditGroups":[{"Kind":"plan_bonus","CycleRemainCapacity":"0.125"}],
                        })
                    }
                }
                Endpoint::Paid => {
                    json!({"TotalCount":1,"Accounts":[{"PackageCode":"synthetic-base","CapacityType":1,"DeductionEndTime":4102444800000_i64,"CycleCapacityRemainPrecise":"0.25"}]})
                }
                Endpoint::Free => json!({"TotalCount":0,"Accounts":[]}),
                _ => return Err(QueryError::InvalidResponse),
            }
        }
    };
    Ok(serde_json::to_vec(&json!({"code":0,"data":data})).expect("synthetic JSON"))
}
