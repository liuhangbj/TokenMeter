//! WorkBuddy desktop authorization and read-only credits queries.
//!
//! Adapted from @bitkyc08/opencodex 2.100.10 and stravia-vendor-workbuddy.
//! See THIRD-PARTY-LICENSES.txt for attribution.

pub(super) mod auth;
pub(super) mod credits;
#[cfg(any(test, feature = "workbuddy-desktop-qa-synthetic"))]
pub(crate) mod synthetic;

use std::{sync::OnceLock, time::Duration};

use reqwest::{header::HeaderMap, Client, Request, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(super) use auth::WorkBuddyCredential;
pub(super) use credits::Readout;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Region {
    China,
    International,
}

impl Region {
    pub(crate) fn requests_enabled(self) -> bool {
        self == Self::China || cfg!(all(test, not(feature = "workbuddy-cn-personal-qa")))
    }

    fn origin(self) -> &'static str {
        match self {
            Self::China => "https://www.workbuddy.cn",
            Self::International => "https://www.workbuddy.ai",
        }
    }

    fn domain(self) -> &'static str {
        match self {
            Self::China => "www.workbuddy.cn",
            Self::International => "www.workbuddy.ai",
        }
    }

    fn platform(self) -> &'static str {
        match self {
            Self::China => "workbuddy",
            Self::International => "workbuddy-ai",
        }
    }

    fn version(self) -> &'static str {
        match self {
            Self::China => "5.9.3",
            Self::International => "5.5.6",
        }
    }

    fn language(self) -> &'static str {
        match self {
            Self::China => "zh",
            Self::International => "en",
        }
    }

    fn allows_browser_host(self, host: &str) -> bool {
        match self {
            Self::China => matches!(
                host,
                "www.workbuddy.cn"
                    | "www.codebuddy.cn"
                    | "login.codebuddy.cn"
                    | "copilot.tencent.com"
            ),
            Self::International => matches!(host, "www.workbuddy.ai" | "www.codebuddy.ai"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QueryError {
    Unauthorized,
    Forbidden,
    RateLimited,
    Timeout,
    Unavailable,
    Redirect,
    Http(u16),
    Business(i64),
    InvalidResponse,
    InvalidIdentity,
    UnsupportedTeam,
}

impl std::fmt::Display for QueryError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized => out.write_str("WorkBuddy 授权已失效"),
            Self::Forbidden => out.write_str("WorkBuddy 拒绝访问此账户或团队"),
            Self::RateLimited => out.write_str("WorkBuddy 请求受限，请稍后再试"),
            Self::Timeout => out.write_str("WorkBuddy 请求超时"),
            Self::Unavailable => out.write_str("暂时无法连接 WorkBuddy"),
            Self::Redirect => out.write_str("WorkBuddy 请求返回意外重定向"),
            Self::Http(status) => write!(out, "WorkBuddy 请求失败（HTTP {status}）"),
            Self::Business(code) => write!(out, "WorkBuddy 拒绝请求（业务码 {code}）"),
            Self::InvalidResponse => out.write_str("WorkBuddy 返回的数据无法验证"),
            Self::InvalidIdentity => out.write_str("WorkBuddy 账户、团队或地区身份不匹配"),
            Self::UnsupportedTeam => out.write_str("暂无此地区的团队积分查询依据"),
        }
    }
}

impl std::error::Error for QueryError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Endpoint {
    AuthState,
    AuthToken,
    LoginAccount,
    Refresh,
    Account,
    Accounts,
    Summary,
    Paid,
    Free,
    Team,
}

impl Endpoint {
    fn path(self) -> &'static str {
        match self {
            Self::AuthState => "/v2/plugin/auth/state",
            Self::AuthToken => "/v2/plugin/auth/token",
            Self::LoginAccount => "/v2/plugin/login/account",
            Self::Refresh => "/v2/plugin/auth/token/refresh",
            Self::Account => "/v2/plugin/account",
            Self::Accounts => "/v2/plugin/accounts",
            Self::Summary => "/billing/meter/get-user-resource-summary",
            Self::Paid => "/billing/meter/get-user-resource-paid-packages",
            Self::Free => "/billing/meter/get-user-resource-free-packages",
            Self::Team => "/billing/meter/get-enterprise-user-usage",
        }
    }
}

fn build_request(
    client: &Client,
    region: Region,
    endpoint: Endpoint,
    headers: HeaderMap,
    state: Option<&str>,
    body: Option<Value>,
) -> Result<Request, QueryError> {
    if !region.requests_enabled() {
        return Err(QueryError::InvalidIdentity);
    }
    if region == Region::China {
        if endpoint == Endpoint::Team
            || headers.contains_key("x-enterprise-id")
            || headers.contains_key("x-tenant-id")
        {
            return Err(QueryError::UnsupportedTeam);
        }
        if !matches!(
            endpoint,
            Endpoint::AuthState
                | Endpoint::AuthToken
                | Endpoint::Refresh
                | Endpoint::Account
                | Endpoint::Summary
        ) {
            return Err(QueryError::InvalidIdentity);
        }
    } else if endpoint == Endpoint::Account {
        return Err(QueryError::InvalidIdentity);
    }
    let mut url = Url::parse(&format!("{}{}", region.origin(), endpoint.path()))
        .map_err(|_| QueryError::Unavailable)?;
    match endpoint {
        Endpoint::AuthState => {
            url.query_pairs_mut()
                .append_pair("platform", region.platform());
        }
        Endpoint::AuthToken | Endpoint::LoginAccount => {
            url.query_pairs_mut()
                .append_pair("state", state.ok_or(QueryError::InvalidIdentity)?);
        }
        _ => {}
    }
    let post = matches!(
        endpoint,
        Endpoint::AuthState
            | Endpoint::Refresh
            | Endpoint::Summary
            | Endpoint::Paid
            | Endpoint::Free
            | Endpoint::Team
    );
    let request = if post {
        client.post(url)
    } else {
        client.get(url)
    };
    let request = request
        .headers(headers)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("User-Agent", format!("WorkBuddy/{}", region.version()))
        .header("Accept-Language", region.language());
    let request = match body {
        Some(body) if post => request.json(&body),
        Some(_) => return Err(QueryError::InvalidIdentity),
        None => request,
    };
    request.build().map_err(|_| QueryError::InvalidIdentity)
}

fn client() -> Result<&'static Client, QueryError> {
    static CLIENT: OnceLock<Result<Client, QueryError>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .no_proxy()
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(6))
                .timeout(Duration::from_secs(15))
                .build()
                .map_err(|_| QueryError::Unavailable)
        })
        .as_ref()
        .map_err(|error| *error)
}

fn http_error(status: StatusCode) -> Result<(), QueryError> {
    if status.is_success() {
        return Ok(());
    }
    Err(match status {
        StatusCode::UNAUTHORIZED => QueryError::Unauthorized,
        StatusCode::FORBIDDEN => QueryError::Forbidden,
        StatusCode::TOO_MANY_REQUESTS => QueryError::RateLimited,
        StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => QueryError::Timeout,
        status if status.is_redirection() => QueryError::Redirect,
        status => QueryError::Http(status.as_u16()),
    })
}

fn envelope(bytes: &[u8]) -> Result<Value, QueryError> {
    let payload: Value = serde_json::from_slice(bytes).map_err(|_| QueryError::InvalidResponse)?;
    let code = payload
        .get("code")
        .and_then(|code| {
            code.as_i64().or_else(|| {
                let code = code.as_str()?;
                (code.len() <= 18 && code.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| code.parse().ok())
                    .flatten()
            })
        })
        .ok_or(QueryError::InvalidResponse)?;
    if code != 0 {
        return Err(QueryError::Business(code));
    }
    payload
        .get("data")
        .filter(|data| data.is_object())
        .cloned()
        .ok_or(QueryError::InvalidResponse)
}

fn transport_error(error: reqwest::Error) -> QueryError {
    if error.is_timeout() {
        QueryError::Timeout
    } else {
        QueryError::Unavailable
    }
}

async fn request(
    region: Region,
    endpoint: Endpoint,
    headers: HeaderMap,
    state: Option<&str>,
    body: Option<Value>,
) -> Result<Value, QueryError> {
    envelope(&request_bytes(region, endpoint, headers, state, body).await?)
}

async fn request_bytes(
    region: Region,
    endpoint: Endpoint,
    headers: HeaderMap,
    state: Option<&str>,
    body: Option<Value>,
) -> Result<Vec<u8>, QueryError> {
    let client = client()?;
    let request = build_request(client, region, endpoint, headers, state, body)?;
    #[cfg(any(test, feature = "workbuddy-desktop-qa-synthetic"))]
    {
        synthetic::reply(region, endpoint, request).await
    }
    #[cfg(not(any(test, feature = "workbuddy-desktop-qa-synthetic")))]
    {
        const MAX_BODY: usize = 2 * 1024 * 1024;
        let mut response = client.execute(request).await.map_err(transport_error)?;
        http_error(response.status())?;
        if response
            .content_length()
            .is_some_and(|length| length > MAX_BODY as u64)
        {
            return Err(QueryError::InvalidResponse);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
            if chunk.len() > MAX_BODY - bytes.len() {
                return Err(QueryError::InvalidResponse);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

pub(crate) async fn read_credits(
    region: Region,
    credential: &WorkBuddyCredential,
) -> Result<Readout, QueryError> {
    credits::read(region, credential).await
}

#[cfg(test)]
mod domestic_tests {
    use super::*;

    #[test]
    fn only_domestic_personal_routes_can_build() {
        let client = client().unwrap();
        for endpoint in [
            Endpoint::AuthState,
            Endpoint::AuthToken,
            Endpoint::Refresh,
            Endpoint::Account,
            Endpoint::Summary,
        ] {
            let request = build_request(
                client,
                Region::China,
                endpoint,
                HeaderMap::new(),
                Some("synthetic-state"),
                None,
            )
            .unwrap();
            assert_eq!(request.url().scheme(), "https");
            assert_eq!(request.url().host_str(), Some("www.workbuddy.cn"));
            assert_eq!(request.url().path(), endpoint.path());
            #[cfg(feature = "workbuddy-cn-personal-qa")]
            assert!(build_request(
                client,
                Region::International,
                endpoint,
                HeaderMap::new(),
                Some("synthetic-state"),
                None
            )
            .is_err());
        }
        for endpoint in [
            Endpoint::Team,
            Endpoint::Paid,
            Endpoint::Free,
            Endpoint::LoginAccount,
            Endpoint::Accounts,
        ] {
            assert!(build_request(
                client,
                Region::China,
                endpoint,
                HeaderMap::new(),
                None,
                None
            )
            .is_err());
        }
        for header in ["x-enterprise-id", "x-tenant-id"] {
            let mut headers = HeaderMap::new();
            headers.insert(
                header,
                reqwest::header::HeaderValue::from_static("synthetic-team"),
            );
            assert!(build_request(
                client,
                Region::China,
                Endpoint::Account,
                headers,
                None,
                None
            )
            .is_err());
        }
    }
}

#[cfg(all(test, not(feature = "workbuddy-cn-personal-qa")))]
mod tests {
    use super::*;

    #[test]
    fn regional_state_routes_are_fixed_and_poll_input_is_encoded() {
        let http = client().unwrap();
        for (region, domain, platform) in [
            (Region::China, "www.workbuddy.cn", "workbuddy"),
            (Region::International, "www.workbuddy.ai", "workbuddy-ai"),
        ] {
            let start = build_request(
                http,
                region,
                Endpoint::AuthState,
                HeaderMap::new(),
                None,
                None,
            )
            .unwrap();
            assert_eq!(start.url().host_str(), Some(domain));
            assert_eq!(
                start.url().query(),
                Some(format!("platform={platform}").as_str())
            );
            assert_eq!(start.method(), reqwest::Method::POST);
            let poll = build_request(
                http,
                region,
                Endpoint::AuthToken,
                HeaderMap::new(),
                Some("x&state=other#"),
                None,
            )
            .unwrap();
            assert_eq!(poll.url().host_str(), Some(domain));
            assert_eq!(
                poll.url().query_pairs().collect::<Vec<_>>(),
                vec![("state".into(), "x&state=other#".into())]
            );
        }
    }

    #[test]
    fn unsupported_regional_routes_are_rejected_before_http() {
        let http = client().unwrap();
        assert_eq!(
            build_request(
                http,
                Region::China,
                Endpoint::Team,
                HeaderMap::new(),
                None,
                None
            )
            .unwrap_err(),
            QueryError::UnsupportedTeam
        );
        assert_eq!(
            build_request(
                http,
                Region::International,
                Endpoint::Account,
                HeaderMap::new(),
                None,
                None
            )
            .unwrap_err(),
            QueryError::InvalidIdentity
        );
    }

    #[test]
    fn transport_and_business_errors_are_typed_and_redacted() {
        for (status, expected) in [
            (301, QueryError::Redirect),
            (401, QueryError::Unauthorized),
            (403, QueryError::Forbidden),
            (429, QueryError::RateLimited),
            (504, QueryError::Timeout),
            (500, QueryError::Http(500)),
        ] {
            assert_eq!(
                http_error(StatusCode::from_u16(status).unwrap()),
                Err(expected)
            );
        }
        assert_eq!(
            envelope(br#"{"code":"11217","message":"sensitive"}"#),
            Err(QueryError::Business(11217))
        );
        assert_eq!(
            envelope(br#"{"code":0,"data":[]}"#),
            Err(QueryError::InvalidResponse)
        );
        assert_eq!(
            envelope(br#"{"data":{}}"#),
            Err(QueryError::InvalidResponse)
        );
    }
}
