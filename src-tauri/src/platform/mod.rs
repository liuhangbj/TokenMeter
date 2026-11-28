//! 平台壳层（三层架构的 Platform Shell）。
//!
//! 所有平台差异集中在这里：
//! - `tray`：托盘/菜单栏（macOS 顶部菜单栏、Windows 任务栏托盘）
//! - `open_browser`：系统浏览器打开（Windows 使用 ShellExecuteW）
//! - `setup`：平台级启动配置（macOS Accessory 策略隐藏 Dock）
//!
//! 窗口失焦/退出守卫等平台细节见 `crate::main` 的 on_window_event / run 回调。

#[cfg(feature = "workbuddy-desktop-qa")]
pub(crate) mod desktop_qa;
pub mod floating_orb;
pub mod tray;

/// 平台相关的一次性启动配置。
pub fn setup(_app: &mut tauri::App) {
    // 纯菜单栏：运行时强制 Accessory 策略（不显示 Dock / Cmd+Tab），
    // 连 `tauri dev` 调试模式也生效；Info.plist 的 LSUIElement 只管打包后。
    #[cfg(all(target_os = "macos", not(feature = "workbuddy-desktop-qa")))]
    _app.set_activation_policy(tauri::ActivationPolicy::Accessory);

    #[cfg(feature = "workbuddy-desktop-qa")]
    _app.set_activation_policy(if crate::core::desktop_qa::stable_panel() {
        tauri::ActivationPolicy::Regular
    } else {
        tauri::ActivationPolicy::Accessory
    });
}

/// 用系统默认浏览器打开 URL。Windows 显式使用 ShellExecuteW，绕开 WebView2
/// 与前端 shell plugin 在无主窗口模式下偶发无法拉起默认浏览器的问题。
pub fn open_browser(url: &str) -> std::io::Result<()> {
    open::that_detached(url)
}

/// Dispatch a verified authorization URL through the system browser APIs.
/// Keep the URL inside native code and out of argv and error text.
#[cfg(all(target_os = "macos", not(feature = "workbuddy-desktop-qa")))]
pub(super) async fn open_private_browser(
    app: tauri::AppHandle,
    url: reqwest::Url,
) -> anyhow::Result<()> {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSString, NSURL};

    let (send, opened) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        if send.is_closed() {
            return;
        }
        let address = NSString::from_str(url.as_str());
        let accepted = NSURL::URLWithString(&address)
            .is_some_and(|address| NSWorkspace::sharedWorkspace().openURL(&address));
        let _ = send.send(accepted);
    })
    .map_err(|_| anyhow::anyhow!("无法请求系统打开授权页面"))?;
    anyhow::ensure!(opened.await.unwrap_or(false), "系统没有接受打开授权页面");
    Ok(())
}

#[cfg(all(target_os = "windows", not(feature = "workbuddy-desktop-qa")))]
pub(super) async fn open_private_browser(
    _app: tauri::AppHandle,
    url: reqwest::Url,
) -> anyhow::Result<()> {
    // The locked open crate uses ShellExecuteExW in process on Windows.
    open_browser(url.as_str()).map_err(|_| anyhow::anyhow!("系统没有接受打开授权页面"))
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "windows",
    feature = "workbuddy-desktop-qa"
)))]
pub(super) async fn open_private_browser(
    _app: tauri::AppHandle,
    _url: reqwest::Url,
) -> anyhow::Result<()> {
    anyhow::bail!("当前系统不支持此授权方式")
}
