use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::Utc;
use rand::{rngs::OsRng, RngCore};
use reqwest::{
    header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION},
    Url,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{request, Endpoint, QueryError, Region};

const POLL_INTERVAL: Duration = Duration::from_secs(3);
const MAX_TOKEN: usize = 32_768;

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct WorkBuddyCredential {
    identity: Identity,
    access_token: String,
    refresh_token: String,
    expires_at_ms: i64,
    refresh_expires_at_ms: Option<i64>,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
struct Identity {
    region: Region,
    uid: String,
    enterprise: Option<String>,
}

fn opaque(value: &str, limit: usize) -> bool {
    !value.is_empty()
        && value.len() <= limit
        && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

fn required(value: &Value, key: &str, limit: usize) -> Result<String, QueryError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| opaque(text, limit))
        .map(str::to_owned)
        .ok_or(QueryError::InvalidResponse)
}

fn optional_id(value: &Value, key: &str) -> Result<Option<String>, QueryError> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) if id.is_empty() => Ok(None),
        Some(_) => required(value, key, 1024).map(Some),
    }
}

fn put(
    headers: &mut HeaderMap,
    key: &'static str,
    value: &str,
    sensitive: bool,
) -> Result<(), QueryError> {
    let mut value = HeaderValue::from_str(value).map_err(|_| QueryError::InvalidIdentity)?;
    value.set_sensitive(sensitive);
    headers.insert(HeaderName::from_static(key), value);
    Ok(())
}

fn auth_headers(region: Region) -> Result<HeaderMap, QueryError> {
    let mut headers = HeaderMap::new();
    for (key, value) in [
        ("origin", region.origin()),
        ("x-requested-with", "XMLHttpRequest"),
        ("x-no-authorization", "true"),
        ("x-no-user-id", "true"),
        ("x-no-enterprise-id", "true"),
        ("x-no-department-info", "true"),
    ] {
        put(&mut headers, key, value, false)?;
    }
    put(
        &mut headers,
        "referer",
        &format!("{}/", region.origin()),
        false,
    )?;
    Ok(headers)
}

fn base_headers(region: Region, token: Option<&str>) -> Result<HeaderMap, QueryError> {
    let mut headers = HeaderMap::new();
    for (key, value) in [
        ("x-domain", region.domain()),
        ("x-product", "SaaS"),
        ("x-ide-type", "WorkBuddy"),
        ("x-ide-name", "WorkBuddy"),
        ("x-ide-version", region.version()),
        ("x-requested-with", "XMLHttpRequest"),
        ("x-request-id", &uuid_v4(false)),
    ] {
        put(&mut headers, key, value, false)?;
    }
    if let Some(token) = token {
        if !opaque(token, MAX_TOKEN) {
            return Err(QueryError::InvalidIdentity);
        }
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| QueryError::InvalidIdentity)?;
        value.set_sensitive(true);
        headers.insert(AUTHORIZATION, value);
    }
    Ok(headers)
}

fn identity_headers(identity: &Identity, token: Option<&str>) -> Result<HeaderMap, QueryError> {
    let mut headers = base_headers(identity.region, token)?;
    if !opaque(&identity.uid, 1024) {
        return Err(QueryError::InvalidIdentity);
    }
    put(&mut headers, "x-user-id", &identity.uid, true)?;
    if let Some(team) = &identity.enterprise {
        if !opaque(team, 1024) {
            return Err(QueryError::InvalidIdentity);
        }
        put(&mut headers, "x-enterprise-id", team, true)?;
        put(&mut headers, "x-tenant-id", team, true)?;
    }
    Ok(headers)
}

fn token_payload(token: &str) -> Option<Value> {
    // The token came from our fixed TLS authorization origin. These are hints, never a substitute
    // for checking the protected account response. JWT verification is done by WorkBuddy.
    let mut parts = token.split('.');
    let (_, payload, _) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn validate_region(region: Region, data: &Value, claims: Option<&Value>) -> Result<(), QueryError> {
    if let Some(domain) = data.get("domain") {
        if domain.as_str() != Some(region.domain()) {
            return Err(QueryError::InvalidIdentity);
        }
    }
    if let Some(host) = claims
        .and_then(|value| value.get("iss"))
        .and_then(Value::as_str)
        .and_then(|issuer| Url::parse(issuer).ok())
        .and_then(|issuer| issuer.host_str().map(str::to_owned))
    {
        let opposite = match region {
            Region::China => Region::International,
            Region::International => Region::China,
        };
        if opposite.allows_browser_host(&host) {
            return Err(QueryError::InvalidIdentity);
        }
    }
    Ok(())
}

fn unsigned_integer(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| {
            let digits = value.as_str()?;
            if digits.is_empty()
                || digits.len() > 18
                || !digits.bytes().all(|digit| digit.is_ascii_digit())
            {
                return None;
            }
            digits.parse().ok()
        })
        .filter(|number| *number > 0)
}

fn epoch_ms(number: i64) -> Option<i64> {
    let ms = if number < 100_000_000_000 {
        number.checked_mul(1000)?
    } else {
        number
    };
    // Reject values beyond year 9999.
    (ms <= 253_402_300_799_999).then_some(ms)
}

fn expiry(
    data: &Value,
    absolute: &str,
    relative: &str,
    now: i64,
) -> Result<Option<i64>, QueryError> {
    if let Some(value) = data.get(absolute) {
        return unsigned_integer(value)
            .and_then(epoch_ms)
            .map(Some)
            .ok_or(QueryError::InvalidResponse);
    }
    if let Some(value) = data.get(relative) {
        return unsigned_integer(value)
            .and_then(|secs| secs.checked_mul(1000))
            .and_then(|ms| now.checked_add(ms))
            .filter(|ms| *ms <= 253_402_300_799_999)
            .map(Some)
            .ok_or(QueryError::InvalidResponse);
    }
    Ok(None)
}

fn profile_kind(account: &Value) -> Result<Option<&str>, QueryError> {
    match account.get("type") {
        None => Ok(None),
        Some(Value::String(kind)) if opaque(kind, 128) => Ok(Some(kind)),
        Some(_) => Err(QueryError::InvalidIdentity),
    }
}

fn identity_from_profile(region: Region, account: &Value) -> Result<Identity, QueryError> {
    validate_region(region, account, None)?;
    let uid = required(account, "uid", 1024)?;
    let enterprise = optional_id(account, "enterpriseId")?;
    let personal = profile_kind(account)?.is_some_and(|kind| kind.eq_ignore_ascii_case("personal"));
    // An explicit enterprise ID identifies a team pool. Only an explicit
    // personal type can prove the personal pool; absence of a tenant cannot.
    if personal == enterprise.is_some() {
        return Err(QueryError::InvalidIdentity);
    }
    Ok(Identity {
        region,
        uid,
        enterprise,
    })
}

fn international_profiles<'a>(
    uid: &str,
    data: &'a Value,
) -> Result<Vec<(&'a Value, Identity)>, QueryError> {
    data.get("accounts")
        .and_then(Value::as_array)
        .ok_or(QueryError::InvalidResponse)?
        .iter()
        .filter(|account| account.get("uid").and_then(Value::as_str) == Some(uid))
        .map(|account| {
            Ok((
                account,
                identity_from_profile(Region::International, account)?,
            ))
        })
        .collect()
}

fn check_token_identity(
    identity: &Identity,
    data: &Value,
    claims: Option<&Value>,
) -> Result<(), QueryError> {
    validate_region(identity.region, data, claims)?;
    let reported_uid = optional_id(data, "uid")?;
    let subject = claims
        .map(|value| optional_id(value, "sub"))
        .transpose()?
        .flatten();
    let reported_team = optional_id(data, "enterpriseId")?;
    let claim_team = claims
        .map(|value| optional_id(value, "enterpriseId"))
        .transpose()?
        .flatten();
    for uid in [reported_uid, subject].into_iter().flatten() {
        if uid != identity.uid {
            return Err(QueryError::InvalidIdentity);
        }
    }
    for team in [reported_team, claim_team].into_iter().flatten() {
        if identity.enterprise.as_ref() != Some(&team) {
            return Err(QueryError::InvalidIdentity);
        }
    }
    Ok(())
}

fn credential_from_token(
    identity: Identity,
    data: &Value,
    previous: Option<&WorkBuddyCredential>,
    now: i64,
) -> Result<WorkBuddyCredential, QueryError> {
    let access_token = required(data, "accessToken", MAX_TOKEN)?;
    let claims = token_payload(&access_token);
    check_token_identity(&identity, data, claims.as_ref())?;
    let refresh_token = if data.get("refreshToken").is_some() {
        required(data, "refreshToken", MAX_TOKEN)?
    } else {
        previous
            .map(|cred| cred.refresh_token.clone())
            .ok_or(QueryError::InvalidResponse)?
    };
    let expires_at_ms = expiry(data, "expiresAt", "expiresIn", now)?
        .or_else(|| {
            claims
                .as_ref()?
                .get("exp")
                .and_then(unsigned_integer)
                .and_then(epoch_ms)
        })
        .filter(|expires| *expires > now)
        .ok_or(QueryError::InvalidResponse)?;
    let refresh_expires_at_ms = expiry(data, "refreshExpiresAt", "refreshExpiresIn", now)?
        .or_else(|| previous.and_then(|old| old.refresh_expires_at_ms));
    if refresh_expires_at_ms.is_some_and(|end| end <= now) {
        return Err(QueryError::Unauthorized);
    }
    Ok(WorkBuddyCredential {
        identity,
        access_token,
        refresh_token,
        expires_at_ms,
        refresh_expires_at_ms,
    })
}

impl WorkBuddyCredential {
    fn verify_scope(&self, region: Region) -> Result<(), QueryError> {
        if self.identity.region != region || !region.requests_enabled() {
            return Err(QueryError::InvalidIdentity);
        }
        if region == Region::China && self.is_team() {
            return Err(QueryError::UnsupportedTeam);
        }
        Ok(())
    }

    pub(super) fn billing_headers(&self, region: Region) -> Result<HeaderMap, QueryError> {
        self.verify_scope(region)?;
        if self.expires_at_ms <= Utc::now().timestamp_millis() {
            return Err(QueryError::Unauthorized);
        }
        identity_headers(&self.identity, Some(&self.access_token))
    }

    pub(super) fn is_team(&self) -> bool {
        self.identity.enterprise.is_some()
    }

    pub(crate) fn same_account(&self, other: &Self) -> bool {
        self.identity == other.identity
    }

    pub(crate) async fn refresh(&self, region: Region) -> Result<Self, QueryError> {
        self.verify_scope(region)?;
        if !opaque(&self.refresh_token, MAX_TOKEN) {
            return Err(QueryError::InvalidIdentity);
        }
        if self
            .refresh_expires_at_ms
            .is_some_and(|end| end <= Utc::now().timestamp_millis())
        {
            return Err(QueryError::Unauthorized);
        }
        let mut headers = identity_headers(&self.identity, None)?;
        put(&mut headers, "x-refresh-token", &self.refresh_token, true)?;
        put(&mut headers, "x-auth-refresh-source", "plugin", false)?;
        if region == Region::China {
            put(&mut headers, "x-codebuddy-request", "1", false)?;
            put(&mut headers, "origin", region.origin(), false)?;
            put(
                &mut headers,
                "referer",
                &format!("{}/", region.origin()),
                false,
            )?;
        }
        let data = request(region, Endpoint::Refresh, headers, None, Some(json!({}))).await?;
        let authorization = data
            .get("data")
            .filter(|nested| nested.is_object())
            .unwrap_or(&data);
        check_token_identity(&self.identity, &data, None)?;
        let refreshed = credential_from_token(
            self.identity.clone(),
            authorization,
            Some(self),
            Utc::now().timestamp_millis(),
        )?;
        refreshed.verify_account().await?;
        Ok(refreshed)
    }

    async fn verify_account(&self) -> Result<(), QueryError> {
        let region = self.identity.region;
        let endpoint = match region {
            Region::China => Endpoint::Account,
            Region::International => Endpoint::Accounts,
        };
        let profile = request(region, endpoint, self.billing_headers(region)?, None, None).await?;
        if !profile_matches(&self.identity, &profile) {
            return Err(QueryError::InvalidIdentity);
        }
        Ok(())
    }
}

fn profile_matches(identity: &Identity, data: &Value) -> bool {
    match identity.region {
        Region::China => {
            identity_from_profile(identity.region, data).is_ok_and(|observed| &observed == identity)
        }
        Region::International => {
            international_profiles(&identity.uid, data).is_ok_and(|accounts| {
                accounts
                    .iter()
                    .filter(|(_, candidate)| candidate == identity)
                    .take(2)
                    .count()
                    == 1
            })
        }
    }
}

fn uuid_v4(hyphenated: bool) -> String {
    use std::fmt::Write;
    let mut bytes = [0_u8; 16];
    OsRng.fill_bytes(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut value = String::with_capacity(if hyphenated { 36 } else { 32 });
    for (index, byte) in bytes.into_iter().enumerate() {
        if hyphenated && matches!(index, 4 | 6 | 8 | 10) {
            value.push('-');
        }
        let _ = write!(value, "{byte:02x}");
    }
    value
}

fn browser_url(region: Region, raw: &str) -> Result<Url, QueryError> {
    if raw.len() > 8192 || raw.chars().any(char::is_control) {
        return Err(QueryError::InvalidResponse);
    }
    let url = Url::parse(raw).map_err(|_| QueryError::InvalidResponse)?;
    if url.scheme() != "https"
        || url.port().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !url
            .host_str()
            .is_some_and(|host| region.allows_browser_host(host))
    {
        return Err(QueryError::InvalidIdentity);
    }
    Ok(url)
}

pub(crate) async fn begin(region: Region) -> Result<(Url, String), QueryError> {
    let auth = request(
        region,
        Endpoint::AuthState,
        auth_headers(region)?,
        None,
        (region == Region::International).then(|| json!({})),
    )
    .await?;
    let state = required(&auth, "state", 4096)?;
    let raw = auth
        .get("authUrl")
        .and_then(Value::as_str)
        .ok_or(QueryError::InvalidResponse)?;
    let mut url = browser_url(region, raw)?;
    if region == Region::International {
        let retained: Vec<_> = url
            .query_pairs()
            .filter(|(key, _)| key != "version" && key != "loginSessionId")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        url.query_pairs_mut()
            .clear()
            .extend_pairs(retained)
            .append_pair("version", "2.0.0")
            .append_pair("loginSessionId", &uuid_v4(true));
    }
    Ok((url, state))
}

async fn poll(
    region: Region,
    endpoint: Endpoint,
    headers: HeaderMap,
    state: &str,
    pending_code: i64,
) -> Result<Value, QueryError> {
    loop {
        let result = request(region, endpoint, headers.clone(), Some(state), None).await;
        match result {
            Err(QueryError::Business(code)) if code == pending_code => {}
            Ok(ref data) if data.as_object().is_some_and(|data| data.is_empty()) => {}
            _ => return result,
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

pub(crate) async fn authorize(
    region: Region,
    state: &str,
) -> Result<WorkBuddyCredential, QueryError> {
    let headers = if region == Region::China {
        auth_headers(region)?
    } else {
        HeaderMap::new()
    };
    let data = poll(region, Endpoint::AuthToken, headers, state, 11217).await?;
    let access = required(&data, "accessToken", MAX_TOKEN)?;
    let claims = token_payload(&access);
    validate_region(region, &data, claims.as_ref())?;
    let mut headers = base_headers(region, Some(&access))?;
    let identity = match region {
        Region::China => {
            let claims = claims.as_ref().ok_or(QueryError::InvalidIdentity)?;
            let identity = Identity {
                region,
                uid: required(claims, "sub", 1024)?,
                enterprise: optional_id(&data, "enterpriseId")?
                    .or(optional_id(claims, "enterpriseId")?),
            };
            if identity.enterprise.is_some() {
                return Err(QueryError::UnsupportedTeam);
            }
            let profile = request(
                region,
                Endpoint::Account,
                identity_headers(&identity, Some(&access))?,
                None,
                None,
            )
            .await?;
            if !profile_matches(&identity, &profile) {
                return Err(QueryError::InvalidIdentity);
            }
            identity
        }
        Region::International => {
            put(&mut headers, "x-no-user-id", "true", false)?;
            put(&mut headers, "x-no-enterprise-id", "true", false)?;
            let profile = poll(
                region,
                Endpoint::LoginAccount,
                headers.clone(),
                state,
                12151,
            )
            .await?;
            let accounts = request(region, Endpoint::Accounts, headers, None, None).await?;
            resolve_international(&profile, &accounts)?
        }
    };
    credential_from_token(identity, &data, None, Utc::now().timestamp_millis())
}

fn resolve_international(selected: &Value, list: &Value) -> Result<Identity, QueryError> {
    let region = Region::International;
    validate_region(region, selected, None)?;
    let uid = required(selected, "uid", 1024)?;
    let kind = profile_kind(selected)?;
    let enterprise = optional_id(selected, "enterpriseId")?;
    let profiles = international_profiles(&uid, list)?;
    let explicit = match (kind, enterprise) {
        (Some(kind), None) if !kind.eq_ignore_ascii_case("personal") => None,
        (None, None) => return Err(QueryError::InvalidIdentity),
        _ => Some(identity_from_profile(region, selected)?),
    };
    let mut matching = profiles.into_iter().filter(|(profile, candidate)| {
        match &explicit {
            Some(exact) => exact == candidate,
            // The selected response has an explicit team kind but omitted the
            // enterprise ID. Recover only from one matching protected entry.
            None => {
                candidate.enterprise.is_some()
                    && profile.get("type").and_then(Value::as_str) == kind
            }
        }
    });
    let (_, identity) = matching.next().ok_or(QueryError::InvalidIdentity)?;
    if matching.next().is_some() {
        return Err(QueryError::InvalidIdentity);
    }
    Ok(identity)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(region: Region, uid: &str, enterprise: Option<&str>) -> Identity {
        Identity {
            region,
            uid: uid.into(),
            enterprise: enterprise.map(str::to_owned),
        }
    }

    #[test]
    fn login_url_cannot_leave_its_region_or_have_credentials() {
        for (region, url) in [
            (Region::International, "https://www.workbuddy.ai/authorize"),
            (Region::China, "https://www.workbuddy.cn/authorize"),
        ] {
            assert!(browser_url(region, url).is_ok());
        }
        for url in [
            "https://www.workbuddy.ai/login",
            "https://www.workbuddy.cn.evil.test/",
            "https://www.workbuddy.cn:8443/",
            "https://user@www.workbuddy.cn/",
            "http://www.workbuddy.cn/",
        ] {
            assert!(browser_url(Region::China, url).is_err());
        }
    }

    #[test]
    fn exact_profile_match_does_not_select_other_team_or_duplicate_identity() {
        let team = identity(Region::International, "fixture-user", Some("team-a"));
        let match_entry = json!({"uid":"fixture-user","type":"team","enterpriseId":"team-a"});
        let wrong = json!({"uid":"fixture-user","type":"team","enterpriseId":"team-b"});
        assert!(!profile_matches(
            &team,
            &json!({"accounts":[wrong.clone()]})
        ));
        assert!(profile_matches(
            &team,
            &json!({"accounts":[wrong.clone(),match_entry.clone()]})
        ));
        assert!(!profile_matches(
            &team,
            &json!({"accounts":[match_entry.clone(),match_entry.clone()]})
        ));
        let selected = json!({"uid":"fixture-user","type":"team"});
        assert!(
            resolve_international(&selected, &json!({"accounts":[match_entry.clone()]})).is_ok()
        );
        assert!(
            resolve_international(&selected, &json!({"accounts":[match_entry,wrong]})).is_err()
        );
    }

    #[test]
    fn credential_rotation_preserves_identity_and_refuses_changed_subject_or_domain() {
        let now = 1_800_000_000_000;
        let user = identity(Region::International, "fixture-user", Some("team-a"));
        let got = json!({"accessToken":"fixture-access","refreshToken":"fixture-refresh","expiresIn":3600});
        let old = credential_from_token(user.clone(), &got, None, now).unwrap();
        let rotated = json!({"accessToken":"fixture-new","expiresIn":3600});
        let next = credential_from_token(user.clone(), &rotated, Some(&old), now).unwrap();
        assert!(old.same_account(&next));
        assert_eq!(next.refresh_token, "fixture-refresh");
        assert!(matches!(
            next.billing_headers(Region::China),
            Err(QueryError::InvalidIdentity)
        ));
        for changed in [
            json!({"uid":"somebody-else"}),
            json!({"domain":"www.workbuddy.cn"}),
            json!({"enterpriseId":"team-b"}),
        ] {
            let mut altered = got.clone();
            altered
                .as_object_mut()
                .unwrap()
                .extend(changed.as_object().unwrap().clone());
            assert!(matches!(
                credential_from_token(user.clone(), &altered, Some(&old), now),
                Err(QueryError::InvalidIdentity)
            ));
        }
    }

    #[test]
    fn refresh_checks_jwt_subject_and_never_uses_invalid_returned_expiry_or_header() {
        let now = 1_800_000_000_000;
        let user = identity(Region::China, "fixture-user", None);
        let jwt = format!(
            "synthetic.{}.fake",
            URL_SAFE_NO_PAD.encode(br#"{"sub":"unrelated","exp":4102444800}"#)
        );
        let got = json!({"accessToken":jwt,"refreshToken":"fixture-refresh"});
        assert!(matches!(
            credential_from_token(user.clone(), &got, None, now),
            Err(QueryError::InvalidIdentity)
        ));
        for data in [
            json!({"accessToken":"fixture\nheader","refreshToken":"fixture-refresh","expiresIn":3600}),
            json!({"accessToken":"fixture","refreshToken":"fixture-refresh","expiresAt":null,"expiresIn":3600}),
            json!({"accessToken":"fixture","refreshToken":"fixture-refresh"}),
        ] {
            assert!(matches!(
                credential_from_token(user.clone(), &data, None, now),
                Err(QueryError::InvalidResponse)
            ));
        }
    }
}
