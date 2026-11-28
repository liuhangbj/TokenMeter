use anyhow::{anyhow, bail, Result};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde_json::Value;
use std::time::Duration;

pub(in crate::core::providers) struct Readout {
    pub status: StatusCode,
    pub body: Value,
}

impl Readout {
    pub fn success(self) -> Result<Value> {
        match self.status {
            status if status.is_success() => Ok(self.body),
            StatusCode::UNAUTHORIZED => bail!("认证已失效（HTTP 401）"),
            StatusCode::FORBIDDEN => bail!("权限不足（HTTP 403）"),
            StatusCode::TOO_MANY_REQUESTS => bail!("查询限流（HTTP 429）"),
            status => bail!("只读服务返回 HTTP {}", status.as_u16()),
        }
    }
}

pub(in crate::core::providers) struct Http {
    pub client: Client,
    #[cfg(test)]
    loopback_origin: Option<reqwest::Url>,
}

impl Http {
    fn builder() -> reqwest::ClientBuilder {
        Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
    }

    pub fn production() -> Result<Self> {
        Ok(Self {
            client: Self::builder()
                .https_only(true)
                .build()
                .map_err(|_| anyhow!("无法初始化只读客户端"))?,
            #[cfg(test)]
            loopback_origin: None,
        })
    }

    #[cfg(test)]
    pub fn fixture(address: std::net::SocketAddr, timeout: Duration) -> Self {
        assert!(address.ip().is_loopback());
        Self {
            client: Self::builder().timeout(timeout).build().unwrap(),
            loopback_origin: Some(reqwest::Url::parse(&format!("http://{address}")).unwrap()),
        }
    }

    pub async fn json(&self, request: RequestBuilder) -> Result<Readout> {
        let mut request = request.build().map_err(|_| anyhow!("无法构造只读请求"))?;
        request
            .headers_mut()
            .entry(reqwest::header::ACCEPT)
            .or_insert(reqwest::header::HeaderValue::from_static(
                "application/json",
            ));
        #[cfg(test)]
        if let Some(origin) = &self.loopback_origin {
            let uri = request.url();
            let mut local = origin.clone();
            local.set_path(uri.path());
            local.set_query(uri.query());
            *request.url_mut() = local;
        }
        let mut response = self.client.execute(request).await.map_err(|error| {
            if error.is_timeout() {
                anyhow!("只读查询超时")
            } else {
                anyhow!("只读查询连接失败")
            }
        })?;
        let status = response.status();
        if !status.is_success() {
            // Error bodies may include secret material. Do not read or format them.
            return Ok(Readout {
                status,
                body: Value::Null,
            });
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow!("读取只读响应失败"))?
        {
            if body.len() + chunk.len() > 512 * 1024 {
                bail!("只读响应过大");
            }
            body.extend_from_slice(&chunk);
        }
        let body = serde_json::from_slice(&body).map_err(|_| anyhow!("只读响应格式无效"))?;
        Ok(Readout { status, body })
    }
}
