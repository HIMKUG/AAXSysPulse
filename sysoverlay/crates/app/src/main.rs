#![windows_subsystem = "windows"]
//! AAX SysPulse Application Entry Point
//!
//! Responsibilities:
//! 1. Single-instance enforcement via `CreateMutexW`
//! 2. Load / persist config via `config_io`
//! 3. Apply DPI awareness before creating windows
//! 4. Spawn sampling thread that drives `SystemSampler` → `snap_store()`
//! 5. Create `OverlayWindow` and run message loop
//! 6. Panic minidump on crash
//! 7. Self-heal: resume notification resets sampler backoff

// 批次 6·②：非测试代码禁 `unwrap()`（实测本 crate 生产代码 0 处命中）。
#![cfg_attr(not(test), warn(clippy::unwrap_used))]

use std::thread;
use std::time::Duration;

use aaxsyspulse_win::{window::publish_schedule_cfg, OverlayWindow};
use aaxsyspulse_win::dpi;
use aaxsyspulse_win::config_io;
use aaxsyspulse_win::autostart;

mod pre_launch_checks;
mod sampling;
use pre_launch_checks::run_pre_launch_checks;

/// 诊断自动点击循环参数（审查 823：裸魔数提具名）。
const DIAG_CLICK_FIRST_DELAY_MS: u64 = 2_500;
const DIAG_CLICK_INTERVAL_MS: u64 = 3_000;
const DIAG_CLICK_REPEATS: usize = 9;

/// Enables the panic hook that writes a minidump before aborting.
///
/// 审查 240：原实现先 `set_hook`（写 stderr + minidump），随后 :272 的
/// `probe::install_panic_hook()` 又 `take_hook + set_hook` 把它**整个覆盖**，
/// minidump 从未生成。修复：本函数改为**链式**安装 —— 先 take 默认 hook，
/// 在新 hook 内完成「stderr + probe 落盘 + minidump」后调用默认 hook；
/// `main` 后续的 `probe::install_panic_hook()` 调用已删除（全仓只装一个 hook）。
fn setup_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        let location = panic_info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());
        let message = panic_info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| panic_info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".to_string());

        eprintln!("[AAX SysPulse] PANIC at {}: {}", location, message);
        // 与 probe 流同格式落盘（无条件：panic 时开关多半没开，但这是最需要抓的现场）。
        aaxsyspulse_win::probe::log(&format!(
            "PANIC thread loc={location} msg={message}"
        ));

        #[cfg(feature = "minidump")]
        {
            write_minidump(&location, &message);
        }
        // 保留默认 hook（adb/调试器集成等）。
        default(panic_info);
    }));
}

#[cfg(feature = "minidump")]
fn write_minidump(_location: &str, _message: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{CloseHandle, GENERIC_WRITE, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, CREATE_ALWAYS, FILE_SHARE_READ,
    };
    use windows::Win32::System::Diagnostics::Debug::{
        MiniDumpWriteDump, MiniDumpNormal, MiniDumpWithIndirectlyReferencedMemory,
    };
    use windows::Win32::System::SystemInformation::GetLocalTime;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId};

    // Build minidump path: %LOCALAPPDATA%\AAXSysPulseC\dumps\
    let dump_dir = std::env::var_os("LOCALAPPDATA")
        .map(|p| {
            std::path::PathBuf::from(p)
                .join(aaxsyspulse_core::contract::APP_DATA_DIR_NAME)
                .join("dumps")
        })
        .unwrap_or_else(|| std::path::PathBuf::from("."));

    // Format: AAXSysPulse_YYYY-MM-DD_HH-MM-SS_PID.dmp
    // 本地日历日期必须用 GetLocalTime（与 win::gdi 同源，同样零依赖）。
    // ⚠️ 勿改回 epoch 秒手算年月日：平均年/月长度（31556926s / 2629746s）与
    // 真实日历的偏差会随时间累积，数月后文件名日期就会漂移出真实日期。
    let st = unsafe { GetLocalTime() };

    let pid = unsafe { GetCurrentProcessId() };
    let name = format!(
        "AAXSysPulse_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}_{}.dmp",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, pid,
    );

    if std::fs::create_dir_all(&dump_dir).is_err() {
        return;
    }

    let dump_path = dump_dir.join(&name);
    let path_wide: Vec<u16> = OsStr::new(dump_path.to_string_lossy().as_ref())
        .encode_wide()
        .chain(Some(0))
        .collect();

    // panic hook 里没有异常上下文：exception / user-stream / callback 一律 None。
    // GetCurrentProcess() 返回伪句柄，无需 CloseHandle。
    let process_handle = unsafe { GetCurrentProcess() };
    let dump_type = MiniDumpNormal | MiniDumpWithIndirectlyReferencedMemory;

    // ⚠️ MiniDumpWriteDump 的 hfile 吃的是**文件句柄**，不是路径字符串指针。
    // 旧实现把路径 PCWSTR 直接当 hfile 传——该特性此前从未对本 windows 版本
    // 编译通过，无从暴露；现先 CreateFileW 建文件再传句柄，写完即关。
    let file: HANDLE = match unsafe {
        CreateFileW(
            windows::core::PCWSTR(path_wide.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_READ,
            None,
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    } {
        Ok(h) => h,
        Err(e) => {
            eprintln!("[AAX SysPulse] Failed to create minidump file: {e}");
            return;
        }
    };

    let result = unsafe { MiniDumpWriteDump(process_handle, pid, file, dump_type, None, None, None) };
    unsafe {
        let _ = CloseHandle(file);
    }

    if result.is_ok() {
        eprintln!("[AAX SysPulse] Minidump written to: {:?}", dump_path);
    } else {
        eprintln!("[AAX SysPulse] Failed to write minidump");
    }
}

fn main() {
    // ── 0a. 提权辅助模式：只增删计划任务，做完立即退出 ──────────────────
    // ⚠️ 必须在单实例互斥体**之前**：辅助进程由运行中的主进程拉起，
    // 若先抢互斥体就会因"已有实例"静默退出 → 任务永远删不掉（关不掉的自启）。
    if let Some(op) = std::env::args()
        .find(|a| a == autostart::ARG_TASK_CREATE || a == autostart::ARG_TASK_REMOVE)
    {
        let ok = if op == autostart::ARG_TASK_CREATE {
            autostart::create_task()
        } else {
            autostart::delete_task()
        };
        aaxsyspulse_win::probe::log(&format!("autostart helper: {op} ok={ok}"));
        std::process::exit(if ok { 0 } else { 1 });
    }

    setup_panic_hook();
    let at_logon = autostart::launched_at_logon();

    // ── 0. DPI awareness (must be before any window creation) ─────────────
    let _ = dpi::apply_dpi_awareness();

    // ── 1. Single instance ────────────────────────────────────────────────
    unsafe {
        use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
        use windows::Win32::System::Threading::CreateMutexW;

        let name = windows::core::w!("AAXSysPulse_SingleInstance_Mutex");
        let elevated = std::env::args().any(|a| a == "--elevated");
        let restart = std::env::args().any(|a| a == "--restart");
        // 手动启动可等待首个实例建窗，重启则等待旧进程退出。
        let attempts = if at_logon { 1 } else { 30 };
        let mut owned: Option<HANDLE> = None;
        for attempt in 0..attempts {
            let m = CreateMutexW(None, true, windows::core::PCWSTR(name.as_ptr()));
            let Ok(h) = m else {
                eprintln!("[AAX SysPulse] Failed to create single-instance mutex");
                std::process::exit(1);
            };
            let err = GetLastError();
            if err != ERROR_ALREADY_EXISTS {
                owned = Some(h);
                break;
            }
            let _ = CloseHandle(h);
            if at_logon
                || (!elevated && !restart && aaxsyspulse_win::window::handle_second_instance())
            {
                std::process::exit(0);
            }
            if attempt + 1 < attempts {
                thread::sleep(Duration::from_millis(100));
            }
        }
        let Some(_handle) = owned else {
            // 首实例窗口始终未出现：登录启动直接退出，手动启动留下排障线索。
            aaxsyspulse_win::probe::log(&format!(
                "single-instance: first instance did not answer (at_logon={at_logon})"
            ));
            eprintln!("[AAX SysPulse] Another instance is already running. Exiting.");
            std::process::exit(0);
        };
    };

    // ── 2. Load config ─────────────────────────────────────────────────────
    let mut cfg = match config_io::load_config() {
        Ok(cfg) => cfg,
        Err(config_io::ConfigError::VersionSpanTooLarge { .. }) if at_logon => {
            aaxsyspulse_win::probe::degrade("autostart: incompatible config, using read-only defaults");
            aaxsyspulse_core::config::Config::default()
        }
        Err(config_io::ConfigError::VersionSpanTooLarge { min, max }) => {
            // 版本跨度过大：弹窗让用户选择，绝不静默按某个版本解析
            // （否则旧格式文件字段被忽略 → 配置丢失）。
            use std::os::windows::ffi::OsStrExt;
            use windows::Win32::UI::WindowsAndMessaging::{
                MessageBoxW, IDYES, MB_ICONERROR, MB_YESNOCANCEL, MB_OK, MB_ICONINFORMATION,
                MB_SETFOREGROUND,
            };
            let title = "配置版本不兼容";
            let msg = format!(
                "检测到配置文件版本跨度过大（最低 v{}，最高 v{}）。\n\n\
                 若继续用现有文件，部分配置可能无法正确加载。\n\n\
                 选择「是」：用默认配置覆盖当前【所有】配置\n\
                 （system / appearance / monitor / layout_h / layout_v 全部重置为默认值，\n\
                 原文件已自动备份）。\n\
                 选择「否」或「取消」：退出程序，不动任何配置，请手动检查或重新配置。",
                min, max
            );
            let title_w: Vec<u16> =
                std::ffi::OsStr::new(title).encode_wide().chain(std::iter::once(0)).collect();
            let msg_w: Vec<u16> =
                std::ffi::OsStr::new(&msg).encode_wide().chain(std::iter::once(0)).collect();
            let choice = unsafe {
                MessageBoxW(
                    None,
                    windows::core::PCWSTR(msg_w.as_ptr()),
                    windows::core::PCWSTR(title_w.as_ptr()),
                    MB_ICONERROR | MB_YESNOCANCEL | MB_SETFOREGROUND,
                )
            };
            if choice != IDYES {
                // 否 / 取消：退出，不动配置
                eprintln!("[AAX SysPulse] 配置版本跨度过大，用户选择退出（不动配置）。");
                std::process::exit(1);
            }
            // 是：用默认配置覆盖，立即落盘消除版本不一致。
            // 必须写全 5 个文件（含非激活布局）：`save_config` 只写当前激活布局，
            // 旧格式的非激活布局文件永远不被重写 → 下次启动版本校验再次失败 → 反复弹窗。
            let cfg = aaxsyspulse_core::config::Config::default();
            if !config_io::save_config_all(&cfg) {
                unsafe {
                    MessageBoxW(
                        None,
                        windows::core::w!("配置重置失败。请检查配置目录的写入权限和备份。"),
                        windows::core::PCWSTR(title_w.as_ptr()),
                        MB_ICONERROR | MB_OK | MB_SETFOREGROUND,
                    );
                }
                return;
            }
            let done_w: Vec<u16> = std::ffi::OsStr::new(
                "配置已重置为默认值，原配置已备份在 config 目录。",
            )
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
            let done_title_w: Vec<u16> =
                std::ffi::OsStr::new("配置已重置").encode_wide().chain(std::iter::once(0)).collect();
            unsafe {
                MessageBoxW(
                    None,
                    windows::core::PCWSTR(done_w.as_ptr()),
                    windows::core::PCWSTR(done_title_w.as_ptr()),
                    MB_ICONINFORMATION | MB_OK | MB_SETFOREGROUND,
                );
            }
            cfg
        }
    };
    // 调试日志开关：按配置初始化（必须在下面任何 probe::log 之前，
    // 否则本次启动的 cfg / 启动头会被自己吞掉）。设置面板可实时改。
    aaxsyspulse_win::probe::set_debug(cfg.debug_log);
    // 全局 panic hook：审查 240 —— `setup_panic_hook()` 已把 probe 落盘逻辑
    // 链进统一 hook（stderr + probe + [minidump]），此处**不再**重复安装
    // probe 的 hook（它会把本 hook 覆盖掉，minidump 将永不生成）。
    // 探针：记录运行时实际生效的配置（裁决「power 分支没跑」这类问题）
    {
        let appdata = std::env::var_os("APPDATA");
        let cfg_exists = appdata
            .as_ref()
            .map(|a| {
                std::path::PathBuf::from(a)
                    .join(aaxsyspulse_core::contract::APP_DATA_DIR_NAME)
                    .join("config")
                    .join("system.cfg")
                    .exists()
            })
            .unwrap_or(false);
        aaxsyspulse_win::probe::log(&format!(
            "cfg show_cpu={} show_mem={} show_gpu={} show_net={} show_util={} power={} interval={} auto={} exclude_virtual={} power_interval={} appdata_set={} cfg_file_exists={}",
            cfg.show_cpu as u8, cfg.show_mem as u8, cfg.show_gpu as u8, cfg.show_net as u8,
            cfg.show_util as u8,
            cfg.power_enabled as u8, cfg.interval_ms, cfg.refresh_auto,
            cfg.exclude_virtual_nic as u8, cfg.power_interval_ms,
            appdata.is_some() as u8, cfg_exists as u8,
        ));
    }

    // 全局语言同步：托盘提示、提权弹窗等"窗口外"文案依赖它。
    // 默认 En，这里按配置对齐；设置页切换语言时会再同步一次。
    aaxsyspulse_win::i18n::set_global_lang(cfg.lang);
    if at_logon && !cfg.autostart && !config_io::config_degraded() {
        aaxsyspulse_win::probe::log("autostart: stored preference is off");
        return;
    }

    // ── 2b. Pre-launch checks: admin & driver status ──────────────────────
    // 登录自启（--autostart）时**完全静默**：登录瞬间不该弹任何模态框，
    // 也不该因为用户点了「取消」就让自启变成「启动了但立刻退出」。
    // 降级加载（某 .cfg 存在却读不出来）必须让用户知情：旧行为是静默按默认值继续、
    // 且照常保存 ⇒ 一次读失败 + 一次点设置 = 全部设置被默认值覆盖（P1-4）。
    // 现在这类会话内 config_io 拒绝回写，这里把原因和自救路径说清楚。
    if config_io::config_degraded() {
        let broken = config_io::broken_config_files();
        aaxsyspulse_win::probe::log(&format!(
            "config degraded (unreadable: {:?}); saving disabled this session",
            broken
        ));
        if !at_logon {
            config_io::prompt_config_degraded(&broken);
        }
    }
    if at_logon {
        aaxsyspulse_win::probe::log("pre-launch checks skipped (--autostart quiet mode)");
    } else {
        let outcome = run_pre_launch_checks(&mut cfg);
        if outcome.changed {
            // Save updated continue counts and dates
            let _ = config_io::save_config(&cfg);
        }
        if !outcome.proceed {
            // 弹窗承诺 "Click Cancel to exit" —— 旧实现把它当成"配置没改"，
            // 用户点了取消程序照样启动（语义错位）。
            aaxsyspulse_win::probe::log("pre-launch: user chose exit");
            return;
        }
    }

    // ── 2c. 管理员权限（用户拍板：无权限提示+runas 重启，拒绝则关闭 Power 行）──
    // 自启进程例外：`Run` 项启动**拿不到管理员**，此处不弹 UAC、也**不落盘**
    // 关闭 Power —— 只在本次会话里关掉功耗行，用户下次手动以管理员启动时
    // 功耗照常回来（否则"开了自启 → 功耗监控永久消失"）。
    let mut power_restore_at_exit: Option<bool> = None;
    if cfg.power_enabled && !aaxsyspulse_win::elevate::is_admin() {
        if at_logon {
            aaxsyspulse_win::probe::log(
                "autostart: not elevated -> power row off for this session only (not persisted)",
            );
            power_restore_at_exit = Some(cfg.power_enabled);
            cfg.power_enabled = false;
        } else {
            // 传入配置里的语言：本弹窗在启动阶段显示，早于设置页，
            // 全局语言此时还是默认值，必须显式传。
            if aaxsyspulse_win::elevate::prompt_and_relaunch(cfg.lang) {
                // 已发起管理员重启：立即退出让位（新进程带 --elevated 重试抢互斥体）
                std::process::exit(0);
            }
            // 拒绝提权：强制关闭 Power 行（不显示、不计算）
            cfg.power_enabled = false;
            aaxsyspulse_win::probe::log("elevate declined -> power_enabled forced off");
        }
    }

    // ── 3. Set up resume notification channel ────────────────────────────────


    // ── 4. Create overlay window（先于采样线程：线程需要 hwnd 推送消息）────
    // P1：渲染线程必须先于窗口创建启动，否则首帧渲染请求无人消费。
    // 先发布配置镜像（不投递请求）：让渲染线程一起来就按正确的字重/字号预热
    // DWrite 字体（首次解析实测 317ms），与下面建窗/托盘/自启初始化并行。
    aaxsyspulse_win::render_thread::publish_cfg(&cfg);
    aaxsyspulse_win::render_thread::start();
    let window = match OverlayWindow::new(cfg) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("[AAX SysPulse] Failed to create overlay window: {}", e);
            std::process::exit(1);
        }
    };

    // ── 4b. 后台同步自启，随后发布采样参数 ────────────────────────────────
    if !config_io::config_degraded() {
        autostart::apply_startup_async(cfg.autostart, at_logon);
    }
    publish_schedule_cfg(&cfg);

    // ── 4b''. 内存主动适配：内存优先级 VERY_LOW + 启动稳定修剪（见 mem_tune 模块头）──
    aaxsyspulse_win::mem_tune::init();

    // ── 4b'. 诊断模式：AAXSYSPULSE_DIAG 自动打开辅助窗口（子串匹配）──
    // 无人值守复现与二分定位用（配合 AAXSYSPULSE_PERF=1 / AAXSYSPULSE_PROBE=1
    // 收集 UI 线程卡顿与 CPU 占用证据）：
    //   "1"/"all"     → 全部窗口
    //   "settings"    → 仅设置窗口    "graph" → 仅曲线    "procs" → 仅进程榜
    //   ",click"      → 附加：每 3s 自动模拟点击设置页 CPU 开关（复现 UI 不刷新）
    let diag = std::env::var("AAXSYSPULSE_DIAG").unwrap_or_default();
    let diag_on = |token: &str| {
        // 审查 822：逐 token trim —— "settings, click" 的 click 此前永远匹配不上。
        diag == "1" || diag == "all" || diag.split(',').any(|t| t.trim() == token)
    };
    if diag_on("settings") {
        aaxsyspulse_win::settings::open_settings(window.hwnd());
        if diag_on("click") {
            aaxsyspulse_win::probe::log("diag: auto click loop started");
            // 审查 823：一次性开关 —— 重复触发不再起多个线程；常量提具名。
            static CLICK_LOOP_STARTED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !CLICK_LOOP_STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
                thread::spawn(move || {
                    // 先等设置窗口完成首帧，再每 3s 模拟点击一次 CPU 开关（共 10 次）
                    thread::sleep(Duration::from_millis(DIAG_CLICK_FIRST_DELAY_MS));
                    aaxsyspulse_win::probe::log("diag: first click");
                    aaxsyspulse_win::settings::diag_click_cpu();
                    for i in 0..DIAG_CLICK_REPEATS {
                        thread::sleep(Duration::from_millis(DIAG_CLICK_INTERVAL_MS));
                        aaxsyspulse_win::probe::log(&format!("diag: click #{}", i + 2));
                        aaxsyspulse_win::settings::diag_click_cpu();
                    }
                });
            }
        }
    }

    let workers = sampling::Workers::start(window.hwnd());

    // ── 5. Enter message loop ───────────────────────────────────────────────
    window.run_message_loop();
    workers.stop();
    aaxsyspulse_win::render_thread::stop();

    // ── 6. Save config on exit ────────────────────────────────────────────
    let mut final_cfg = window.get_config();
    // 自启静默模式下的「会话内关闭功耗行」不是用户意图 → 退出时还原，不落盘。
    // 若用户在会话里**主动**开了功耗（值已是 true），则以用户为准，不覆盖。
    if let Some(orig) = power_restore_at_exit {
        if !final_cfg.power_enabled {
            final_cfg.power_enabled = orig;
            aaxsyspulse_win::probe::log("exit: restored power_enabled (autostart session-only off)");
        }
    }
    if !config_io::save_config(&final_cfg) {
        // 审查 817：GUI 子系统无控制台 —— 关键警告统一走 probe（无条件落盘）。
        aaxsyspulse_win::probe::degrade(
            "degrade: exit 时落盘配置失败 —— 本次会话的最终设置未持久化",
        );
    }
}
