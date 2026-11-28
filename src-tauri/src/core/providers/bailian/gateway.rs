//! Fixed allowlist of read-only operations documented by the official Bailian CLI.

use super::Scope;
use anyhow::{anyhow, bail, Result};
use reqwest::{Client, Request, StatusCode, Url};
use serde_json::{json, Value};
use std::time::Duration;

const CODING_QUOTA: &str = "zeldaEasy.broadscope-bailian.codingPlan.queryCodingPlanInstanceInfoV2";
const TOKEN_QUOTA: &str = "zeldaHttp.apikeyMgr./tokenplan/personal/api/v2/usage";
const MAX_RESPONSE_BYTES: usize = 512 * 1024;

pub(super) struct Query {
    pub(super) url: Url,
    pub(super) region: &'static str,
    pub(super) params: String,
}

impl Query {
    pub(super) fn quota(scope: Scope) -> Result<Self> {
        let (host, region, action) = match scope {
            Scope::CodingChina | Scope::TokenPersonalChina => (
                "bailian-cs.console.aliyun.com",
                "cn-beijing",
                "BroadScopeAspnGateway",
            ),
            Scope::CodingInternational => (
                "bailian-singapore-cs.alibabacloud.com",
                "ap-southeast-1",
                "IntlBroadScopeAspnGateway",
            ),
        };
        let mut data = json!({
            "cornerstoneParam": {
                "protocol": "V2",
                "console": "ONE_CONSOLE",
                "productCode": "p_efm",
                "switchUserType": 3,
                "consoleSite": "BAILIAN_ALIYUN"
            }
        });
        let api = if scope == Scope::TokenPersonalChina {
            TOKEN_QUOTA
        } else {
            let commodity = match scope {
                Scope::CodingInternational => "sfm_codingplan_public_intl",
                _ => "sfm_codingplan_public_cn",
            };
            data["queryCodingPlanInstanceInfoRequest"] = json!({
                "commodityCode": commodity,
                "onlyLatestOne": true,
            });
            CODING_QUOTA
        };
        let mut url = Url::parse(&format!("https://{host}/cli/api.json"))?;
        url.query_pairs_mut()
            .append_pair("action", action)
            .append_pair("product", "sfm_bailian")
            .append_pair("api", api);
        let params = json!({ "Api": api, "V": "1.0", "Data": data }).to_string();
        Ok(Self {
            url,
            region,
            params,
        })
    }
    fn request(self, client: &Client, access_token: &str) -> Result<Request> {
        client
            .post(self.url)
            .header(reqwest::header::ACCEPT, "*/*")
            .bearer_auth(access_token)
            .form(&[("params", self.params.as_str()), ("region", self.region)])
            .build()
            .map_err(|_| anyhow!("无法构造百炼额度请求"))
    }
}

fn client(https_only: bool) -> Result<Client> {
    Client::builder()
        .https_only(https_only)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| anyhow!("无法初始化百炼额度客户端"))
}

// Available to a future Core adapter only once it can supply a verified,
// region-bound console session. No production entry point invokes this.
pub(super) async fn query(scope: Scope, access_token: &str) -> Result<Option<Value>> {
    let client = client(true)?;
    let request = Query::quota(scope)?.request(&client, access_token)?;
    execute(&client, request).await
}

async fn execute(client: &Client, request: Request) -> Result<Option<Value>> {
    let mut reply = client
        .execute(request)
        .await
        .map_err(|_| anyhow!("百炼额度查询连接失败或超时"))?;
    let status = reply.status();
    let mut body = Vec::new();
    if status.is_success() {
        while let Some(chunk) = reply
            .chunk()
            .await
            .map_err(|_| anyhow!("读取百炼额度响应失败"))?
        {
            if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                bail!("百炼额度响应过大");
            }
            body.extend_from_slice(&chunk);
        }
    }
    response(status, &body)
}

pub(super) fn response(status: StatusCode, body: &[u8]) -> Result<Option<Value>> {
    match status {
        StatusCode::UNAUTHORIZED => return Ok(None),
        StatusCode::FORBIDDEN => bail!("百炼拒绝额度读取权限（403）"),
        StatusCode::TOO_MANY_REQUESTS => bail!("百炼额度查询限流（429），请稍后重试"),
        _ if !status.is_success() => bail!("百炼额度服务返回 HTTP {}", status.as_u16()),
        _ => {}
    }
    if body.len() > MAX_RESPONSE_BYTES {
        bail!("百炼额度响应过大");
    }
    let mut node: Value =
        serde_json::from_slice(body).map_err(|_| anyhow!("百炼额度响应格式无效"))?;
    // The CLI fixtures show an optional data → DataV2 → data → data wrapper.
    // Inspect each layer for errors before taking the next protocol field.
    for _ in 0..=6 {
        let map = node
            .as_object_mut()
            .ok_or_else(|| anyhow!("百炼额度响应格式无效"))?;
        let error_code = map.get("errorCode").or_else(|| map.get("code"));
        let logged_out = error_code
            .and_then(|value| {
                value
                    .as_str()
                    .or_else(|| value.get("code").and_then(Value::as_str))
            })
            .is_some_and(|code| code.len() <= 128 && code.contains("NotLogined"));
        if logged_out {
            return Ok(None);
        }
        let invalid_ret = map
            .get("ret")
            .and_then(Value::as_array)
            .is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| !entry.as_str().is_some_and(|s| s.starts_with("SUCCESS::")))
            });
        let unexpected_code = map.get("errorCode").is_some_and(|code| {
            !code.is_null()
                && !matches!(code.as_str(), Some("" | "0" | "200"))
                && !matches!(code.as_i64(), Some(0 | 200))
        });
        if map.get("success") == Some(&Value::Bool(false))
            || map.get("successResponse") == Some(&Value::Bool(false))
            || map.get("failed") == Some(&Value::Bool(true))
            || invalid_ret
            || unexpected_code
        {
            bail!("百炼控制台拒绝额度查询");
        }
        if map.contains_key("codingPlanInstanceInfos")
            || map.contains_key("hasQuotaData")
            || map.keys().any(|key| {
                key.strip_prefix("per")
                    .and_then(|suffix| suffix.as_bytes().first())
                    .is_some_and(u8::is_ascii_digit)
                    || matches!(key.as_str(), "perWeek" | "perBillMonth")
            })
        {
            return Ok(Some(node));
        }
        match map.remove("DataV2").or_else(|| map.remove("data")) {
            Some(inner) => node = inner,
            None => return Ok(Some(node)),
        }
    }
    bail!("百炼额度响应信封层数超限")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destinations_and_operations_are_fixed_by_scope() {
        let coding_cn = Query::quota(Scope::CodingChina).unwrap();
        let coding_intl = Query::quota(Scope::CodingInternational).unwrap();
        let token = Query::quota(Scope::TokenPersonalChina).unwrap();
        assert_eq!(
            coding_cn.url.host_str(),
            Some("bailian-cs.console.aliyun.com")
        );
        assert_eq!(
            coding_intl.url.host_str(),
            Some("bailian-singapore-cs.alibabacloud.com")
        );
        for (query, region, action, api, commodity) in [
            (
                coding_cn,
                "cn-beijing",
                "BroadScopeAspnGateway",
                CODING_QUOTA,
                Some("sfm_codingplan_public_cn"),
            ),
            (
                coding_intl,
                "ap-southeast-1",
                "IntlBroadScopeAspnGateway",
                CODING_QUOTA,
                Some("sfm_codingplan_public_intl"),
            ),
            (
                token,
                "cn-beijing",
                "BroadScopeAspnGateway",
                TOKEN_QUOTA,
                None,
            ),
        ] {
            assert_eq!(query.url.scheme(), "https");
            assert_eq!(query.url.path(), "/cli/api.json");
            assert_eq!(query.region, region);
            let params: std::collections::HashMap<_, _> = query.url.query_pairs().collect();
            assert_eq!(params.get("action").unwrap().as_ref(), action);
            assert_eq!(params.get("product").unwrap().as_ref(), "sfm_bailian");
            assert_eq!(params.get("api").unwrap().as_ref(), api);
            let data: Value = serde_json::from_str(&query.params).unwrap();
            assert_eq!(data["Api"], api);
            let instance = &data["Data"]["queryCodingPlanInstanceInfoRequest"];
            assert_eq!(instance["commodityCode"].as_str(), commodity);
            assert_eq!(instance["onlyLatestOne"].as_bool(), commodity.map(|_| true));
            assert!(data["Data"]["cornerstoneParam"]
                .get("switchAgent")
                .is_none());
        }
    }

    #[test]
    fn errors_are_classified_without_raw_response_or_redirect() {
        let secret = b"synthetic-sensitive-body";
        assert!(response(StatusCode::UNAUTHORIZED, secret)
            .unwrap()
            .is_none());
        for (status, text) in [
            (StatusCode::FORBIDDEN, "403"),
            (StatusCode::TOO_MANY_REQUESTS, "429"),
            (StatusCode::FOUND, "302"),
            (StatusCode::OK, "格式"),
        ] {
            let error = response(status, secret).unwrap_err().to_string();
            assert!(error.contains(text) && !error.contains("sensitive"));
        }
        assert!(response(
            StatusCode::OK,
            br#"{"data":{"success":false,"errorCode":"NotLogined"}}"#
        )
        .unwrap()
        .is_none());
        let error = response(StatusCode::OK, br#"{"data":{"DataV2":{"success":false,"errorMsg":"synthetic-secret","data":{"per1MonthPercentage":0}}}}"#)
            .unwrap_err().to_string();
        assert!(!error.contains("synthetic-secret"));
    }

    #[test]
    fn structured_session_error_uses_only_a_bounded_code_field() {
        for raw in [
            br#"{"data":{"success":false,"errorCode":"Vendor.NotLogined","message":"fixture-sensitive"}}"#.as_slice(),
            br#"{"data":{"success":false,"errorCode":{"code":"NotLogined"},"message":"fixture-sensitive"}}"#.as_slice(),
        ] {
            assert_eq!(response(StatusCode::OK, raw).unwrap(), None);
        }
        let oversize = format!("{}NotLogined", "fixture-sensitive".repeat(10));
        for code in [
            json!({"code":"AccessDenied","message":"NotLogined fixture-sensitive"}),
            json!({"message":"NotLogined fixture-sensitive"}),
            json!({"code":{"code":"NotLogined"},"message":"fixture-sensitive"}),
            json!({"code":oversize}),
        ] {
            let raw =
                json!({"data":{"success":false,"errorCode":code,"errorMsg":"fixture-sensitive"}});
            let error = response(StatusCode::OK, raw.to_string().as_bytes()).unwrap_err();
            assert_eq!(error.to_string(), "百炼控制台拒绝额度查询");
        }
    }

    #[test]
    fn unwraps_nested_vendor_envelope_without_touching_payload() {
        let expected = json!({"per1MonthPercentage":0,"data":{"someOtherField": true}});
        let raw = json!({"data":{"DataV2":{"data":{"data":expected}}}});
        assert_eq!(
            response(StatusCode::OK, raw.to_string().as_bytes()).unwrap(),
            Some(expected)
        );
        assert!(response(StatusCode::OK, &vec![b' '; MAX_RESPONSE_BYTES + 1]).is_err());
    }
    #[tokio::test]
    async fn quota_http_future_is_cancelled_without_following_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::time::timeout;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let local = Url::parse(&format!("http://{addr}/fixture")).unwrap();
        // A redirect to a second listener would expose any policy failure.
        let redirect = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let target = redirect.local_addr().unwrap();
        let service = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                assert!(head.len() < 4096);
                head.push(conn.read_u8().await.unwrap());
            }
            let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
            assert!(head.starts_with("post /fixture http/1.1\r\n"));
            assert!(head.contains("authorization: bearer synthetic-fixture"));
            conn.write_all(format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{target}/must-not-follow\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ).as_bytes()).await.unwrap();

            let (mut conn, _) = listener.accept().await.unwrap();
            let mut data = [0; 4096];
            assert!(conn.read(&mut data).await.unwrap() > 0);
            // Begin a successful response without completing its body.
            conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n{")
                .await
                .unwrap();
            conn
        });

        let client = client(false).unwrap();
        let request = || {
            let mut request = Query::quota(Scope::TokenPersonalChina)
                .unwrap()
                .request(&client, "synthetic-fixture")
                .unwrap();
            *request.url_mut() = local.clone(); // test-only loopback destination
            request
        };
        let error = execute(&client, request()).await.unwrap_err();
        assert!(error.to_string().contains("302"));
        assert!(timeout(Duration::from_millis(30), redirect.accept())
            .await
            .is_err());

        let second = request();
        let pending = tokio::spawn(async move { execute(&client, second).await });
        let mut conn = timeout(Duration::from_secs(3), service)
            .await
            .unwrap()
            .unwrap();
        assert!(!pending.is_finished());
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        timeout(Duration::from_secs(3), async {
            let mut buffer = [0; 4096];
            loop {
                match conn.read(&mut buffer).await {
                    Ok(0) => return,
                    Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => return,
                    Ok(_) => {}
                    Err(err) => panic!("local fixture connection failed: {err}"),
                }
            }
        })
        .await
        .expect("transport drops in-flight connection when cancelled");
    }
}
