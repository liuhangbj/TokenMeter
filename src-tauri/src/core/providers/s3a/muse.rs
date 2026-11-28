use super::{empty_snapshot, period_window, subscription_config, time_ms};
use crate::core::providers::*;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(super) const HOST_VERSION: &str = "1.4.25";
pub(super) const SCHEMA: &str =
    "sha256:6bf518067b065a503ea7d4f081a44fc056b532cf4b362a1894024863b25fb2aa";

pub(crate) struct Muse;

// Read-only NDJSON exchange for a future, identity-bound host connection.
// Process discovery, launch and credential access are intentionally outside it.
pub(super) async fn read_usage(
    muse: &Muse,
    mut output: impl AsyncBufRead + Unpin,
    mut input: impl AsyncWrite + Unpin,
    now: i64,
    deadline: Duration,
) -> Result<Option<ProviderSnapshot>> {
    tokio::time::timeout(deadline, async {
        write(
            &mut input,
            json!({
                "jsonrpc":"2.0","id":1,"method":"initialize",
                "params":{"clientInfo":{"name":"TokenMeter","version":env!("CARGO_PKG_VERSION")}}
            }),
        )
        .await?;
        let identity = reply(&mut output, 1).await?;
        if identity["schema"]["version"].as_u64() != Some(1)
            || identity["schema"]["fingerprint"].as_str() != Some(SCHEMA)
            || identity["serverInfo"]["version"].as_str() != Some(HOST_VERSION)
            || identity["experimentalApi"].as_bool() != Some(false)
        {
            bail!("Muse Host 版本或稳定协议指纹不匹配");
        }
        write(&mut input, json!({"jsonrpc":"2.0","method":"initialized"})).await?;
        write(
            &mut input,
            json!({"jsonrpc":"2.0","id":2,"method":"usage/read"}),
        )
        .await?;
        muse.cached(&reply(&mut output, 2).await?, now)
    })
    .await
    .map_err(|_| anyhow!("Muse 额度读取超时"))?
}

async fn write(input: &mut (impl AsyncWrite + Unpin), frame: Value) -> Result<()> {
    let mut bytes = frame.to_string().into_bytes();
    bytes.push(b'\n');
    input
        .write_all(&bytes)
        .await
        .map_err(|_| anyhow!("无法发送 Muse 只读消息"))?;
    input
        .flush()
        .await
        .map_err(|_| anyhow!("无法发送 Muse 只读消息"))
}

async fn reply(output: &mut (impl AsyncBufRead + Unpin), id: u64) -> Result<Value> {
    const MAX_MSG_SIZE: usize = 64 * 1024;
    for _ in 0..24 {
        let mut bytes = Vec::new();
        (&mut *output)
            .take((MAX_MSG_SIZE + 1) as u64)
            .read_until(b'\n', &mut bytes)
            .await
            .map_err(|_| anyhow!("无法读取 Muse 响应"))?;
        if bytes.len() > MAX_MSG_SIZE || !bytes.ends_with(b"\n") {
            bail!("Muse 响应过长或连接已关闭");
        }
        let response: Value =
            serde_json::from_slice(&bytes).map_err(|_| anyhow!("Muse 响应格式无效"))?;
        if response["jsonrpc"].as_str() != Some("2.0") {
            bail!("Muse 响应协议不匹配");
        }
        if response.get("id").is_none() && response["method"].is_string() {
            continue; // Ignore notifications, never drive network or tool actions.
        }
        if response["id"].as_u64() != Some(id) || response.get("method").is_some() {
            bail!("Muse 响应 ID 不匹配");
        }
        if response.get("error").is_some() {
            bail!("Muse 拒绝读取额度");
        }
        return response
            .get("result")
            .filter(|value| value.is_object())
            .cloned()
            .ok_or_else(|| anyhow!("Muse 额度响应缺少结果"));
    }
    bail!("Muse 响应前的通知过多")
}

fn percent(value: &Value) -> Option<f64> {
    value.as_u64().map(|used| used as f64)
}

impl Muse {
    pub(super) fn cached(&self, result: &Value, now: i64) -> Result<Option<ProviderSnapshot>> {
        let Some(usage) = result.get("usage") else {
            return Ok(None);
        };
        if !usage.is_object() {
            bail!("Muse 上次观测格式无效");
        }
        let observed = time_ms(&usage["observedAtMs"])
            .filter(|at| *at <= now)
            .ok_or_else(|| anyhow!("Muse 上次观测时间无法验证"))?;
        let mut snapshot = empty_snapshot(self);
        snapshot.fetched_at = observed;
        snapshot.last_error = Some("Muse 上次观测额度".into());
        snapshot.account_label = Some("上次观测".into());
        let window = &usage["window"];
        let minutes = window["windowDurationMins"]
            .as_u64()
            .filter(|mins| *mins > 0);
        let (period, label) = match minutes {
            Some(300) => (WindowPeriod::Hours5, "5 小时".into()),
            Some(mins) => {
                let seconds = i64::try_from(mins)
                    .ok()
                    .and_then(|mins| mins.checked_mul(60));
                (
                    WindowPeriod::Custom(seconds.unwrap_or(0)),
                    format!("{mins} 分钟"),
                )
            }
            None => (WindowPeriod::Custom(0), "短窗口".into()),
        };
        snapshot.windows.extend(period_window(
            period,
            &label,
            percent(&window["usedPercent"]),
            time_ms(&window["resetsAtMs"]),
        ));
        let weekly = &usage["weekly"];
        snapshot.windows.extend(period_window(
            WindowPeriod::Week,
            "每周",
            percent(&weekly["usedPercent"]),
            time_ms(&weekly["resetsAtMs"]),
        ));
        if snapshot.windows.is_empty() {
            return Ok(None);
        }
        if snapshot
            .windows
            .iter()
            .any(|window| window.used.is_some_and(|used| used >= 100.0))
        {
            snapshot.status = HealthStatus::Exhausted;
        }
        Ok(Some(snapshot))
    }
}

#[async_trait]
impl Provider for Muse {
    fn id(&self) -> &'static str {
        "muse_code"
    }
    fn display_name(&self) -> &'static str {
        "Muse Code"
    }
    fn brand(&self) -> Brand {
        Brand::Muse
    }
    fn billing_mode(&self) -> BillingMode {
        BillingMode::Subscription
    }
    fn detail_url(&self) -> Option<&'static str> {
        Some("https://dev.meta.ai/docs/muse-code/subscriptions")
    }
    fn card_config(&self) -> presentation::CardConfig {
        let mut config = subscription_config(self);
        config.primary_window = presentation::PrimaryWindowSelection::MostUsed;
        config
    }
    fn enabled(&self) -> bool {
        false
    }
    fn auth_spec(&self) -> AuthSpec {
        AuthSpec::ApiKey {
            fields: Vec::new(),
            hint: "Muse Code 会话入口尚未开放。",
        }
    }
    async fn fetch(&self, _credential: &Credential) -> Result<ProviderSnapshot> {
        bail!("Muse Code 会话入口尚未开放")
    }
}
