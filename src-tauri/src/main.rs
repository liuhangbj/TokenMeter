#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! 组装根（三层架构）：
//! - `core`     平台无关核心（provider / 存储 / 调度 / 设置 / OAuth）
//! - `platform` 平台壳（托盘 / 浏览器 / macOS Accessory 策略）
//! - `commands` IPC 薄层；本文件只负责插件注册、窗口事件与退出守卫。

#[cfg(all(
    feature = "workbuddy-desktop-qa",
    not(all(target_os = "macos", feature = "custom-protocol"))
))]
compile_error!("WorkBuddy desktop QA requires macOS and custom-protocol");

mod commands;
mod core;
mod platform;
#[cfg(test)]
mod s1_synthetic_tests;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tauri::{Emitter, Manager};
#[cfg(not(feature = "workbuddy-desktop-qa"))]
use tauri_plugin_autostart::MacosLauncher;

/// 用户是否明确选择了退出（托盘菜单「退出」）。
/// `ExitRequested` 只在标志置位时放行，防止 Windows 上窗口隐藏/关闭等
/// 任意事件路径把纯菜单栏进程带退出（"单击托盘图标就退出"）。
pub static QUITTING: AtomicBool = AtomicBool::new(false);

/// popover 是否曾获得焦点（失焦隐藏守卫：未获焦前的失焦不隐藏，防"刚弹就关"）。
/// Windows 上无装饰+置顶窗口 show 后可能未真正获焦就收到 Focused(false)，
/// 直接 hide 会让面板刚弹出就消失（观感"闪退"）。
static POPOVER_HAS_FOCUS: AtomicBool = AtomicBool::new(false);
/// 每次显式 show/hide 都递增；延迟失焦任务只允许关闭同一代窗口状态。
static POPOVER_VISIBILITY_EPOCH: AtomicU64 = AtomicU64::new(0);
/// show 后的短保护期。WebView2 可能在真正聚焦前后发出瞬时 Focused(false)。
static POPOVER_SHOW_GRACE_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
const POPOVER_SHOW_GRACE_MS: u64 = 450;
#[cfg(target_os = "windows")]
const POPOVER_BLUR_CONFIRM_MS: u64 = 160;

fn monotonicish_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn mark_panel_shown() {
    POPOVER_HAS_FOCUS.store(false, Ordering::Relaxed);
    POPOVER_SHOW_GRACE_UNTIL_MS.store(
        monotonicish_ms().saturating_add(POPOVER_SHOW_GRACE_MS),
        Ordering::Relaxed,
    );
    POPOVER_VISIBILITY_EPOCH.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn mark_panel_hidden() {
    POPOVER_HAS_FOCUS.store(false, Ordering::Relaxed);
    POPOVER_SHOW_GRACE_UNTIL_MS.store(0, Ordering::Relaxed);
    POPOVER_VISIBILITY_EPOCH.fetch_add(1, Ordering::Relaxed);
}

#[tokio::main]
async fn main() {
    #[cfg(feature = "workbuddy-desktop-qa")]
    {
        use core::desktop_qa::{verify_offline, VERIFY_SAMPLE_ARG};
        let mut args = std::env::args_os().skip(1);
        if args.next().as_deref() == Some(std::ffi::OsStr::new(VERIFY_SAMPLE_ARG)) {
            let expected = args.next();
            if args.next().is_some() {
                eprintln!("QA AC10 replay rejected: InvalidArguments");
                std::process::exit(2);
            }
            match verify_offline(
                expected.as_deref().and_then(std::ffi::OsStr::to_str),
                std::io::stdin().lock(),
            ) {
                Ok(receipt) => println!("QA AC10 sample verified {receipt}"),
                Err(error) => {
                    eprintln!("QA AC10 replay rejected: {error:?}");
                    std::process::exit(2);
                }
            }
            return;
        }
    }
    let context = tauri::generate_context!();
    #[cfg(feature = "workbuddy-desktop-qa")]
    {
        if context.config().identifier != core::desktop_qa::IDENTIFIER
            || context.config().product_name.as_deref() != Some(core::desktop_qa::PRODUCT)
        {
            eprintln!("WorkBuddy 桌面 QA 的应用身份不匹配");
            std::process::exit(2);
        }
        if let Err(error) = core::desktop_qa::initialize(
            #[cfg(feature = "workbuddy-desktop-qa-synthetic")]
            platform::desktop_qa::restrict_scene_network,
        ) {
            eprintln!("WorkBuddy 桌面 QA 停止：{error}");
            std::process::exit(2);
        }
        std::panic::set_hook(Box::new(|_| eprintln!("WorkBuddy 桌面 QA 内部错误")));
        // Restrict QA diagnostics to the fixed messages emitted by this module.
        env_logger::Builder::new()
            .filter_module("tokenmeter::core::desktop_qa", log::LevelFilter::Warn)
            .init();
    }
    #[cfg(not(feature = "workbuddy-desktop-qa"))]
    initialize_logs();

    let builder = tauri::Builder::default();
    #[cfg(not(feature = "workbuddy-desktop-qa"))]
    let builder = builder
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_updater::Builder::new().build());

    let builder = builder.plugin(tauri_plugin_process::init());

    // QA already owns the data directory lock. A second QA launch is refused
    // before any plugin or store runs, so it cannot use the production IPC wakeup.
    #[cfg(not(feature = "workbuddy-desktop-qa"))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
        if app.get_webview_window("popover").is_some() {
            platform::tray::show_panel_on_primary_monitor(app);
        }
    }));

    let app = builder
        .invoke_handler(tauri::generate_handler![
            commands::get_account_cards,
            commands::list_addable_providers,
            commands::on_panel_open,
            commands::debug_auto_panel,
            commands::get_settings,
            commands::set_general_settings,
            commands::set_floating_orb_active_account,
            commands::set_floating_orb_collapsed,
            commands::sync_floating_orb_layout,
            commands::hide_floating_orb,
            commands::snap_floating_orb,
            commands::open_account_from_floating_orb,
            commands::resize_panel,
            commands::set_account_nickname,
            commands::set_card_order,
            #[cfg(not(feature = "workbuddy-desktop-qa"))]
            commands::open_external,
            commands::interval_options,
            #[cfg(not(feature = "workbuddy-desktop-qa"))]
            commands::save_api_key_provider,
            #[cfg(not(feature = "workbuddy-desktop-qa"))]
            commands::import_local_credential,
            #[cfg(not(feature = "workbuddy-desktop-qa"))]
            commands::kimi_device_start,
            #[cfg(not(feature = "workbuddy-desktop-qa"))]
            commands::kimi_device_poll,
            #[cfg(not(feature = "workbuddy-desktop-qa"))]
            commands::codex_device_start,
            #[cfg(not(feature = "workbuddy-desktop-qa"))]
            commands::codex_device_poll,
            #[cfg(not(feature = "workbuddy-desktop-qa"))]
            commands::claude_oauth_start,
            #[cfg(not(feature = "workbuddy-desktop-qa"))]
            commands::claude_oauth_complete,
            #[cfg(not(feature = "workbuddy-desktop-qa"))]
            commands::openrouter_oauth_start,
            #[cfg(not(feature = "workbuddy-desktop-qa"))]
            commands::openrouter_oauth_poll,
            #[cfg(not(feature = "workbuddy-desktop-qa"))]
            commands::gemini_oauth_start,
            #[cfg(not(feature = "workbuddy-desktop-qa"))]
            commands::gemini_oauth_poll,
            commands::browser_auth_prepare,
            commands::browser_auth_begin,
            commands::browser_auth_finish,
            commands::browser_auth_cancel,
            commands::remove_provider,
            commands::has_configured_providers,
            commands::quit_app,
            #[cfg(not(feature = "workbuddy-desktop-qa"))]
            commands::log_frontend_error,
        ])
        .setup(|app| {
            // 平台启动配置（macOS Accessory 策略隐藏 Dock）
            platform::setup(app);

            // 读取设置（core 文件存储），初始化调度控制（间隔广播 + 立即刷新信号）
            let current = core::settings::load();
            app.manage(core::scheduler_ctl::new_ctl(current.refresh_interval_secs));
            app.manage(core::scheduler::new_snapshots());
            app.manage(core::browser_auth::BrowserAuth::default());
            platform::tray::build_tray(app.handle())?;

            // 启动即创建隐藏面板：前端在后台完成测量与尺寸定型，
            // 首次点托盘时直接以最终尺寸定位显示，杜绝"先弹再重定位"闪切。
            let _ = platform::tray::get_or_create_panel(app.handle());
            platform::floating_orb::sync_visibility(
                app.handle(),
                &current.floating_orb,
                current.theme,
            );

            // 调度器运行：core 层不感知 Tauri，抓取完成通过闭包回发前端事件
            let cache = app.state::<core::scheduler::Snapshots>().inner().clone();
            let ctl = app
                .state::<core::scheduler_ctl::SchedulerCtl>()
                .inner()
                .clone();
            let notify = {
                let handle = app.handle().clone();
                move || {
                    let _ = handle.emit("snapshots-updated", ());
                }
            };
            tokio::spawn(async move {
                core::scheduler::run(cache, ctl, notify).await;
            });

            // 调试钩子：TOKENMETER_AUTO_PANEL=1 时启动即创建并显示面板，
            // 并通知前端进入"添加供应商"视图（UI 抓屏/布局调试用）。
            #[cfg(not(feature = "workbuddy-desktop-qa"))]
            if std::env::var("TOKENMETER_AUTO_PANEL").as_deref() == Ok("1") {
                let handle = app.handle().clone();
                let h2 = handle.clone();
                // Windows 上 WebviewWindow 必须在主线程创建（异步任务会拿到
                // 无效窗口句柄导致白屏/窗口缺失），因此用 run_on_main_thread。
                let _ = handle.run_on_main_thread(move || {
                    platform::tray::show_panel_on_primary_monitor(&h2);
                    let _ = h2.emit("debug-auto-panel", ());
                });
            }
            #[cfg(not(feature = "workbuddy-desktop-qa"))]
            if std::env::var("TOKENMETER_AUTO_ORB").as_deref() == Ok("1") {
                platform::floating_orb::show_for_debug(app.handle());
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // popover 面板：只有"获得过焦点"后再失焦才隐藏（防 Windows 刚弹就关）；
            // 任何关闭请求一律转成隐藏，避免"最后窗口关闭"把进程带退出。
            if window.label() == "popover" {
                match event {
                    tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => {
                        // macOS 可能在无边框 WebView 完成动态 resize 后再次移动窗口。
                        // 用最后一次显式锚点纠偏；目标位置相同时不重复 set_position，
                        // 因此处理 Moved 事件不会形成递归移动。
                        if let Err(error) =
                            platform::tray::reapply_panel_anchor(window.app_handle())
                        {
                            log::warn!("恢复主面板锚点失败: {error}");
                        }
                    }
                    tauri::WindowEvent::Focused(true) => {
                        POPOVER_HAS_FOCUS.store(true, Ordering::Relaxed);
                    }
                    tauri::WindowEvent::Focused(false) => {
                        #[cfg(feature = "workbuddy-desktop-qa")]
                        if core::desktop_qa::stable_panel() {
                            POPOVER_HAS_FOCUS.store(false, Ordering::Relaxed);
                            return;
                        }

                        #[cfg(not(target_os = "windows"))]
                        {
                            if POPOVER_HAS_FOCUS.swap(false, Ordering::Relaxed) {
                                mark_panel_hidden();
                                let _ = window.hide();
                            }
                        }

                        #[cfg(target_os = "windows")]
                        {
                            // 只处理真正获得过焦点的窗口。Windows 在 show 过程中可能先发
                            // false 再发 true；这种前置 false 不代表用户点击了外部。
                            if !POPOVER_HAS_FOCUS.swap(false, Ordering::Relaxed) {
                                return;
                            }

                            // 延迟确认失焦：点击托盘关闭时，托盘 Click(Up) 会在失焦之后到达。
                            // 显式 show/hide 会递增 epoch，从而取消这个延迟任务；若焦点恢复，
                            // POPOVER_HAS_FOCUS 也会阻止误隐藏。
                            let epoch = POPOVER_VISIBILITY_EPOCH.load(Ordering::Relaxed);
                            let now = monotonicish_ms();
                            let grace_until = POPOVER_SHOW_GRACE_UNTIL_MS.load(Ordering::Relaxed);
                            let delay = grace_until
                                .saturating_sub(now)
                                .saturating_add(POPOVER_BLUR_CONFIRM_MS)
                                .max(POPOVER_BLUR_CONFIRM_MS);
                            let app_handle = window.app_handle().clone();
                            std::thread::spawn(move || {
                                std::thread::sleep(std::time::Duration::from_millis(delay));
                                let main_handle = app_handle.clone();
                                let _ = app_handle.run_on_main_thread(move || {
                                    if POPOVER_VISIBILITY_EPOCH.load(Ordering::Relaxed) != epoch
                                        || POPOVER_HAS_FOCUS.load(Ordering::Relaxed)
                                    {
                                        return;
                                    }
                                    if let Some(panel) = main_handle.get_webview_window("popover") {
                                        mark_panel_hidden();
                                        let _ = panel.hide();
                                    }
                                });
                            });
                        }
                    }
                    tauri::WindowEvent::CloseRequested { api, .. } => {
                        api.prevent_close();
                        mark_panel_hidden();
                        let _ = window.hide();
                    }
                    _ => {}
                }
            }
            if window.label() == platform::floating_orb::WINDOW_LABEL {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .build(context)
        .expect("error while building tauri application");

    app.run(|_app_handle, event| {
        // 硬保险：不是用户明确点"退出"（QUITTING）或应用更新重启（RESTART_EXIT_CODE）时，
        // 任何 ExitRequested 都拦下，防止 Windows 上窗口隐藏/关闭等路径把进程带退出。
        if let tauri::RunEvent::ExitRequested { code, api, .. } = event {
            let restarting = code == Some(tauri::RESTART_EXIT_CODE);
            if !QUITTING.load(Ordering::Relaxed) && !restarting {
                api.prevent_exit();
            }
        }
    });
}

#[cfg(not(feature = "workbuddy-desktop-qa"))]
fn initialize_logs() {
    // 崩溃落盘：任何线程 panic 都写日志文件（若设置了 TOKENMETER_LOG_FILE），
    // 否则只走默认 stderr。这样 Windows 上闪退也能拿到根因。
    let log_file = std::env::var("TOKENMETER_LOG_FILE").ok();
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(path) = &log_file {
            let msg = format!("PANIC: {info}\n");
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                use std::io::Write;
                let _ = f.write_all(msg.as_bytes());
            }
        }
        default_hook(info);
    }));

    // 日志：默认输出到 stderr（GUI 子系统下不可见，无副作用）。
    // 设 TOKENMETER_LOG_FILE=<path> 时同时写文件——仅 CI/排查用，正常使用零文件。
    if let Ok(path) = std::env::var("TOKENMETER_LOG_FILE") {
        let file = std::fs::File::create(&path).expect("无法创建日志文件");
        let target = env_logger::Target::Pipe(Box::new(file));
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
            .target(target)
            .init();
    } else {
        env_logger::init();
    }
}
