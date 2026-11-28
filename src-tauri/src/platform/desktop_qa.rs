//! WorkBuddy QA shell: start only the signed bundled system-browser helper.

use anyhow::{anyhow, bail, Context, Result};
use std::{path::Path, process::Stdio, time::Duration};
use tauri::Manager;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
};

#[cfg(feature = "workbuddy-desktop-qa-synthetic")]
pub(crate) fn restrict_scene_network() -> Result<()> {
    use std::{ffi::c_char, ptr};

    unsafe extern "C" {
        fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> i32;
        fn sandbox_free_error(error: *mut c_char);
    }

    // Use the same Seatbelt profile as the fixture launcher. The kernel
    // applies it to this process before any scene state or UI is initialized.
    let profile = std::ffi::CStr::from_bytes_with_nul(
        concat!(include_str!("../../qa/desktop/fixture.sb"), "\0").as_bytes(),
    )
    .map_err(|_| anyhow!("WorkBuddy 合成场景无法建立系统禁网，已拒绝启动"))?;
    let mut error = ptr::null_mut();
    // A zero flag selects inline profile text, as used by sandbox-exec.
    // A different enclosing sandbox can make initialization fail. Reject any
    // failure without attempting to replace or weaken the enclosing policy.
    // SAFETY: profile is NUL-terminated; error is a writable out pointer,
    // and any returned diagnostic is freed by the matching system function.
    let status = unsafe {
        let status = sandbox_init(profile.as_ptr(), 0, &mut error);
        if !error.is_null() {
            sandbox_free_error(error);
        }
        status
    };
    if status != 0 {
        bail!("WorkBuddy 合成场景无法建立系统禁网，已拒绝启动");
    }
    Ok(())
}

pub(crate) fn observe_existing_panel(app: &tauri::AppHandle) {
    let Some(panel) = app.get_webview_window("popover") else {
        return;
    };
    super::tray::show_panel_on_primary_monitor(app);
    if let (Ok(size), Ok(scale)) = (panel.inner_size(), panel.scale_factor()) {
        let width = size.to_logical::<f64>(scale).width;
        eprintln!(
            "QA observe: panel_width_logical={width} panel_width_physical={} scale={scale}",
            size.width
        );
    }
}

pub(crate) fn isolate_webview<'a, R: tauri::Runtime, M: tauri::Manager<R>>(
    builder: tauri::WebviewWindowBuilder<'a, R, M>,
) -> tauri::WebviewWindowBuilder<'a, R, M> {
    builder
        .incognito(true)
        .devtools(false)
        .on_navigation(|url| {
            url.scheme() == "tauri"
                && url.host_str() == Some("localhost")
                && url.port().is_none()
                && url.username().is_empty()
                && url.password().is_none()
        })
}

const OPENER_TIMEOUT: Duration = Duration::from_secs(20);
const HELPER: &str = "Helpers/WorkBuddy QA Opener.app/Contents/MacOS/workbuddy-qa-opener";

pub(crate) struct BrowserOpener(Option<Child>);

impl BrowserOpener {
    pub(crate) async fn prepare() -> Result<Self> {
        if crate::core::desktop_qa::SYNTHETIC {
            return Ok(Self(None));
        }
        let exe = std::env::current_exe()?;
        let contents = exe
            .ancestors()
            .nth(2)
            .ok_or_else(|| anyhow!("缺少 QA 应用目录"))?;
        let helper = contents.join(HELPER);
        if helper.canonicalize().ok().as_ref() != Some(&helper) || !helper.is_file() {
            bail!("缺少隔离的系统浏览器打开器");
        }
        Ok(Self(Some(
            ready_opener(&helper, contents, OPENER_TIMEOUT).await?,
        )))
    }

    pub(crate) async fn dispatch(self, url: reqwest::Url) -> Result<()> {
        match self.0 {
            Some(opener) => open_official_page(opener, &url, OPENER_TIMEOUT).await,
            None if url.as_str() == "https://www.workbuddy.cn/synthetic/authorize" => Ok(()),
            None => bail!("合成模式拒绝非固定授权页"),
        }
    }
}

async fn ready_opener(helper: &Path, cwd: &Path, deadline: Duration) -> Result<Child> {
    let mut opener = Command::new(helper)
        .current_dir(cwd)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("无法启动系统浏览器打开器")?;
    let mut marker = [0; 6];
    let mut output = opener
        .stdout
        .take()
        .ok_or_else(|| anyhow!("无法核对打开器就绪状态"))?;
    tokio::time::timeout(deadline, output.read_exact(&mut marker))
        .await
        .context("等候系统浏览器打开器就绪超时")?
        .context("系统浏览器打开器未就绪")?;
    if &marker != b"READY\n" {
        bail!("系统浏览器打开器就绪状态无效");
    }
    Ok(opener)
}

async fn open_official_page(
    mut opener: Child,
    url: &reqwest::Url,
    deadline: Duration,
) -> Result<()> {
    let status = tokio::time::timeout(deadline, async {
        // The complete URL goes through this private pipe only.
        let mut pipe = opener
            .stdin
            .take()
            .ok_or_else(|| anyhow!("无法传递授权地址"))?;
        pipe.write_all(url.as_str().as_bytes())
            .await
            .context("无法传递授权地址")?;
        pipe.shutdown().await.context("无法关闭授权地址管道")?;
        drop(pipe);
        opener.wait().await.context("无法核对系统浏览器打开结果")
    })
    .await
    .map_err(|_| anyhow!("等待系统浏览器受理打开请求超时"))??;
    if status.success() {
        Ok(())
    } else {
        bail!("系统浏览器未受理此次官方授权页面打开请求");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake(directory: &Path, body: &str) -> std::path::PathBuf {
        let helper = directory.join("synthetic-opener");
        std::fs::write(&helper, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        helper
    }

    #[tokio::test]
    async fn url_travels_via_private_stdin_only_and_nonzero_exit_is_an_error() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let url =
            reqwest::Url::parse("https://www.workbuddy.cn/fixture?state=synthetic-private-marker")?;
        let body = format!(
            "[ \"$#\" = 0 ] || exit 9\nprintf 'READY\\n'\nIFS= read -r page || :\n[ \"$page\" = '{}' ] || exit 9",
            url.as_str()
        );
        let helper = fake(directory.path(), &body);
        let opener = ready_opener(&helper, directory.path(), OPENER_TIMEOUT).await?;
        open_official_page(opener, &url, OPENER_TIMEOUT).await?;

        let helper = fake(
            directory.path(),
            &format!("{body}\nprintf '%s' \"$page\" >&2\nexit 3"),
        );
        let opener = ready_opener(&helper, directory.path(), OPENER_TIMEOUT).await?;
        let error = open_official_page(opener, &url, OPENER_TIMEOUT)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("未受理"));
        assert!(!format!("{error:?}").contains("synthetic-private-marker"));
        Ok(())
    }

    #[tokio::test]
    async fn readiness_and_dispatch_timeouts_fail_closed() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let url = reqwest::Url::parse("https://www.workbuddy.cn/fixture")?;
        let helper = fake(directory.path(), "exec /bin/sleep 20");
        assert!(
            ready_opener(&helper, directory.path(), Duration::from_millis(40))
                .await
                .is_err()
        );
        let helper = fake(directory.path(), "printf 'READY\\n'\nexec /bin/sleep 20");
        let opener = ready_opener(&helper, directory.path(), OPENER_TIMEOUT).await?;
        let error = open_official_page(opener, &url, Duration::from_millis(40))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("超时"));
        Ok(())
    }
}
