//! Browser polling, independent of the provider's protocol and the UI shell.

use super::{
    providers::{self, Credential, HealthStatus, Provider},
    scheduler::{self, Snapshots},
    store::{self, Revision},
};
use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::{rngs::OsRng, RngCore};
use serde::Deserialize;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::watch;

const TTL: Duration = Duration::from_secs(300);
const MAX_FORMS: usize = 64;

#[async_trait]
pub(crate) trait BrowserLogin: Send + Sync {
    async fn begin(&self) -> Result<(reqwest::Url, String)>;
    async fn exchange(&self, state: &str) -> Result<Credential>;
    fn same_account(&self, left: &Credential, right: &Credential) -> Result<bool>;
}

#[derive(Clone, Deserialize)]
pub(crate) struct FormAttempt {
    pub(crate) form_id: String,
    pub(crate) generation: u32,
}

impl FormAttempt {
    fn validate(&self) -> Result<()> {
        if !(16..=64).contains(&self.form_id.len())
            || !self
                .form_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || self.generation == 0
        {
            bail!("无效的授权表单");
        }
        Ok(())
    }
}

#[derive(Clone, Deserialize)]
pub(crate) struct Proof {
    pub(crate) form: FormAttempt,
    pub(crate) ticket: String,
}

struct Form {
    generation: u32,
    touched: Instant,
    session: Option<Session>,
}

struct Session {
    ticket: String,
    provider: Arc<dyn Provider>,
    target: Option<(String, Revision)>,
    stage: Stage,
    cancel: watch::Sender<()>,
}

enum Stage {
    Prepared,
    Starting,
    Ready(String),
    Polling,
}

#[derive(Default)]
pub(crate) struct BrowserAuth {
    forms: Mutex<HashMap<String, Form>>,
}

fn access_error() -> anyhow::Error {
    anyhow!("授权已取消、过期或被新的尝试替代")
}

fn adapter(provider: &dyn Provider) -> Result<&dyn BrowserLogin> {
    provider
        .browser_login()
        .ok_or_else(|| anyhow!("该供应商不支持此授权方式"))
}

fn registered(provider_id: &str) -> Result<Arc<dyn Provider>> {
    providers::addable_registry()
        .into_iter()
        .find(|p| p.id() == provider_id && p.browser_login().is_some())
        .ok_or_else(|| anyhow!("该浏览器授权入口暂不可用"))
}

fn prune(forms: &mut HashMap<String, Form>) {
    forms.retain(|_, form| form.touched.elapsed() < TTL);
}

fn current<'a>(
    forms: &'a mut HashMap<String, Form>,
    proof: &Proof,
) -> Result<(&'a mut Session, Instant)> {
    let form = forms
        .get_mut(&proof.form.form_id)
        .filter(|form| form.generation == proof.form.generation && form.touched.elapsed() < TTL)
        .ok_or_else(access_error)?;
    let session = form
        .session
        .as_mut()
        .filter(|session| session.ticket == proof.ticket)
        .ok_or_else(access_error)?;
    Ok((session, form.touched + TTL))
}

impl BrowserAuth {
    pub(crate) fn prepare(
        &self,
        provider_id: &str,
        form: &FormAttempt,
        account_id: Option<String>,
    ) -> Result<String> {
        form.validate()?;
        let mut forms = self.forms.lock().map_err(|_| access_error())?;
        prune(&mut forms);
        if forms
            .get(&form.form_id)
            .is_some_and(|f| f.generation >= form.generation)
        {
            return Err(access_error());
        }
        if forms.len() >= MAX_FORMS && !forms.contains_key(&form.form_id) {
            bail!("待处理的浏览器授权会话过多，请稍后重试");
        }
        // Even a failed newer prepare retires the previous attempt.
        forms.insert(
            form.form_id.clone(),
            Form {
                generation: form.generation,
                touched: Instant::now(),
                session: None,
            },
        );
        let provider = registered(provider_id)?;
        #[cfg(all(
            feature = "workbuddy-desktop-qa",
            not(feature = "workbuddy-desktop-qa-synthetic"),
            not(test)
        ))]
        {
            if forms.values().any(|form| form.session.is_some()) {
                bail!("请先完成或取消当前浏览器授权");
            }
            if account_id.is_none()
                && !store::configured_accounts_strict(|id| {
                    store::provider_id_from_account_id(id) == provider_id
                })?
                .is_empty()
            {
                bail!("此次 WorkBuddy 桌面 QA 仅允许一个指定的国内个人账户");
            }
        }
        let target = account_id
            .map(|id| {
                if store::provider_id_from_account_id(&id) != provider.id() {
                    bail!("账户与授权供应商不匹配");
                }
                let existing = store::load_versioned(&id)?.ok_or_else(|| anyhow!("账户已移除"))?;
                Ok::<_, anyhow::Error>((id, existing.revision))
            })
            .transpose()?;
        if let Some((id, _)) = &target {
            for other in forms.values_mut() {
                if other
                    .session
                    .as_ref()
                    .and_then(|s| s.target.as_ref())
                    .is_some_and(|(other_id, _)| other_id == id)
                {
                    other.session = None;
                }
            }
        }
        let mut bytes = [0; 24];
        OsRng.fill_bytes(&mut bytes);
        let ticket = URL_SAFE_NO_PAD.encode(bytes);
        forms
            .get_mut(&form.form_id)
            .ok_or_else(access_error)?
            .session = Some(Session {
            ticket: ticket.clone(),
            provider,
            target,
            stage: Stage::Prepared,
            cancel: watch::channel(()).0,
        });
        Ok(ticket)
    }

    pub(crate) fn cancel(&self, form: &FormAttempt) -> Result<()> {
        form.validate()?;
        let mut forms = self.forms.lock().map_err(|_| access_error())?;
        prune(&mut forms);
        if forms
            .get(&form.form_id)
            .is_some_and(|f| f.generation > form.generation)
        {
            return Ok(());
        }
        if forms.len() >= MAX_FORMS && !forms.contains_key(&form.form_id) {
            bail!("待处理的浏览器授权会话过多");
        }
        forms.insert(
            form.form_id.clone(),
            Form {
                generation: form.generation,
                touched: Instant::now(),
                session: None,
            },
        );
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn begin(&self, proof: &Proof) -> Result<String> {
        self.begin_with(proof, || async {
            Ok(|url: reqwest::Url| async move { Ok(url.into()) })
        })
        .await
    }

    pub(crate) async fn begin_with<P, Ready, F, Dispatch, T>(
        &self,
        proof: &Proof,
        prepare_dispatch: P,
    ) -> Result<T>
    where
        P: FnOnce() -> Ready,
        Ready: std::future::Future<Output = Result<F>>,
        F: FnOnce(reqwest::Url) -> Dispatch,
        Dispatch: std::future::Future<Output = Result<T>>,
    {
        let (provider, mut cancel, deadline) = {
            let mut forms = self.forms.lock().map_err(|_| access_error())?;
            let (session, deadline) = current(&mut forms, proof)?;
            if !matches!(session.stage, Stage::Prepared) {
                return Err(access_error());
            }
            session.stage = Stage::Starting;
            (
                session.provider.clone(),
                session.cancel.subscribe(),
                deadline,
            )
        };
        let begin_and_dispatch = async {
            let dispatch = prepare_dispatch().await?;
            let (url, state) = adapter(provider.as_ref())?.begin().await?;
            Ok((dispatch(url).await?, state))
        };
        let result = tokio::select! {
            biased;
            _ = cancel.changed() => Err(access_error()),
            result = tokio::time::timeout_at(deadline.into(), begin_and_dispatch) =>
                result.unwrap_or_else(|_| Err(access_error())),
        };
        let mut forms = self.forms.lock().map_err(|_| access_error())?;
        let (session, _) = current(&mut forms, proof)?;
        match result {
            Ok((dispatched, state)) => {
                session.stage = Stage::Ready(state);
                Ok(dispatched)
            }
            Err(error) => {
                if let Some(form) = forms.get_mut(&proof.form.form_id) {
                    form.session = None;
                }
                Err(error)
            }
        }
    }

    pub(crate) async fn finish(&self, proof: &Proof, cache: &Snapshots) -> Result<String> {
        let (provider, state, target_before_billing, mut cancel, deadline) = {
            let mut forms = self.forms.lock().map_err(|_| access_error())?;
            let (session, deadline) = current(&mut forms, proof)?;
            if !matches!(session.stage, Stage::Ready(_)) {
                return Err(access_error());
            }
            let Stage::Ready(state) = std::mem::replace(&mut session.stage, Stage::Polling) else {
                return Err(access_error());
            };
            (
                session.provider.clone(),
                state,
                session.target.clone(),
                session.cancel.subscribe(),
                deadline,
            )
        };
        let login = adapter(provider.as_ref())?;
        let validate = async {
            let credential = login.exchange(&state).await?;
            if let Some((id, expected_revision)) = &target_before_billing {
                let previous = store::load_versioned(id)?
                    .filter(|entry| entry.revision == *expected_revision)
                    .ok_or_else(access_error)?;
                if !login.same_account(&previous.credential, &credential)? {
                    bail!("重新授权必须使用原来的账户");
                }
            }
            let snapshot = provider.fetch(&credential).await?;
            if !matches!(
                snapshot.status,
                HealthStatus::Ok | HealthStatus::Exhausted | HealthStatus::Degraded
            ) || (snapshot.credits.is_none()
                && snapshot.balance.is_none()
                && snapshot.windows.is_empty())
            {
                bail!(
                    "{}",
                    snapshot
                        .last_error
                        .unwrap_or_else(|| "尚无可验证的额度".into())
                );
            }
            Ok((credential, snapshot))
        };
        let result = tokio::select! {
            biased;
            _ = cancel.changed() => Err(access_error()),
            result = tokio::time::timeout_at(deadline.into(), validate) =>
                result.unwrap_or_else(|_| Err(access_error())),
        };
        let mut forms = self.forms.lock().map_err(|_| access_error())?;
        let (session, _) = current(&mut forms, proof)?;
        let target = session.target.take();
        // Taking the session makes the proof single-use, even if persistence fails.
        if let Some(form) = forms.get_mut(&proof.form.form_id) {
            form.session = None;
        }
        let (credential, snapshot) = result?;
        // Lock order is forms → store → cache; none are held across network requests.
        store::save_browser_credential(
            provider.id(),
            target
                .as_ref()
                .map(|(id, revision)| (id.as_str(), *revision)),
            &credential,
            |a, b| login.same_account(a, b),
            |id| scheduler::publish_snapshot(cache, id, snapshot),
        )
    }
}
