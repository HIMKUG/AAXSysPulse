//! 开机自启：HKCU\Software\Microsoft\Windows\CurrentVersion\Run。
//!
//! 值名 "AAX SysPulse"，数据为 `"<exe 完整路径>" --autostart`。
//!
//! # 双向保障
//!
//! 自启状态在两个地方各存一份，**两处必须一致**，否则用户看到的状态是假的：
//! 1. `Run` 键里的启动项（决定"会不会启动"）；
//! 2. `Explorer\StartupApproved\Run` 里的 12 字节标记（决定"是否被用户/系统禁用"）。
//!
//! 任务管理器「启动」页的启用/禁用只改第 2 处。因此：
//! - 开启 = 写第 1 处 **且** 清除第 2 处的禁用标记；
//! - 关闭 = 删第 1 处 **且** 删第 2 处的残留标记（否则下次开启仍被系统挡着）。
//!
//! `state()` 用于把系统**真实**状态读回来核对（仅在配置里记一个 bool 是不够的）。

use windows::core::{BSTR, HRESULT, Interface, PCWSTR, VARIANT};
use windows::Win32::Foundation::VARIANT_BOOL;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::TaskScheduler::{
    IExecAction, ILogonTrigger, IRegisteredTask, ITaskDefinition, ITaskFolder, ITaskService,
    TaskScheduler, TASK_ACTION_EXEC, TASK_CREATE_OR_UPDATE, TASK_INSTANCES_IGNORE_NEW,
    TASK_LOGON_INTERACTIVE_TOKEN, TASK_LOGON_TYPE, TASK_RUNLEVEL_HIGHEST, TASK_RUNLEVEL_TYPE,
    TASK_TRIGGER_LOGON,
};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegOpenKeyExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE,
    REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ,
};

const RUN_KEY: &str = aaxsyspulse_core::contract::RUN_KEY;
/// 任务管理器「启动」页的启用/禁用状态（12 字节二进制块）存放处。
const APPROVED_KEY: &str = aaxsyspulse_core::contract::APPROVED_RUN_KEY;
/// Run 键值名 —— 契约常量：卸载清理（引导 `install.rs`）引用同一份（7.1.2 / P1-22）。
const VALUE_NAME: &str = aaxsyspulse_core::contract::RUN_VALUE_MAIN;

/// 自启启动参数：登录时启动走这条路径，**不弹任何对话框、不弹 UAC**。
pub const AUTOSTART_FLAG: &str = "--autostart";

/// 系统侧的自启真实状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// 启动项存在且未被禁用 → 登录时真的会启动。
    Enabled,
    /// 启动项存在，但被用户在「任务管理器 → 启动」里禁用了 → **不会**启动。
    DisabledByUser,
    /// 启动项不存在。
    Absent,
}

/// 本次进程是否由自启拉起（`--autostart`）。
pub fn launched_at_logon() -> bool {
    // 审查 614：args_os —— 参数含非 UTF-8 字节时 `args()` 直接 panic。
    std::env::args_os()
        .any(|a| a == std::ffi::OsStr::new(AUTOSTART_FLAG))
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 当前进程的 exe 完整路径（审查 274：循环扩容防截断）。
fn exe_path() -> Option<String> {
    // 定长数组 + `try_into` 在截断扩容路径上必然失败（1024 → [u16; 512]），
    // 深路径会 panic 而非重试；改用 Vec + resize 直接扩容（审查 274 的循环重试）。
    let mut buf = vec![0u16; 512];
    loop {
        let len =
            unsafe { windows::Win32::System::LibraryLoader::GetModuleFileNameW(None, &mut buf) };
        let l = len as usize;
        if l == 0 {
            return None;
        }
        if l < buf.len() {
            return Some(String::from_utf16_lossy(&buf[..l]));
        }
        // 写满（可能截断）→ 扩容重试
        buf.resize(buf.len() * 2, 0);
    }
}

/// `Run` 项的数据：exe 完整路径（带引号，防路径含空格）+ 自启标记参数。
fn command_line() -> Option<String> {
    exe_path().map(|p| format!("\"{}\" {}", p, AUTOSTART_FLAG))
}

/// `Run` 键里的启动项是否存在。
fn run_command() -> Option<String> {
    unsafe {
        let key_name = to_wide(RUN_KEY);
        let value_name = to_wide(VALUE_NAME);
        let mut hkey = HKEY::default();
        let open = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key_name.as_ptr()),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        );
        if open.is_err() {
            return None;
        }
        // 审查 615：Run 值超长时 512 缓冲会返回 ERROR_MORE_DATA ——
        // 原先被当成"不存在"；改为：不够则按返回 size 扩容重读。
        let mut data: Vec<u16> = vec![0u16; 512];
        let mut size = (data.len() * 2) as u32;
        let mut ret = RegGetValueW(
            hkey,
            PCWSTR::null(),
            PCWSTR(value_name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(data.as_mut_ptr() as *mut _),
            Some(&mut size),
        );
        if ret == ERROR_MORE_DATA {
            data = vec![0u16; (size as usize).div_ceil(2) + 1];
            size = (data.len() * 2) as u32;
            ret = RegGetValueW(
                hkey,
                PCWSTR::null(),
                PCWSTR(value_name.as_ptr()),
                RRF_RT_REG_SZ,
                None,
                Some(data.as_mut_ptr() as *mut _),
                Some(&mut size),
            );
        }
        let _ = RegCloseKey(hkey);
        if ret != ERROR_SUCCESS { return None; }
        let end = data.iter().position(|&unit| unit == 0).unwrap_or(data.len());
        Some(String::from_utf16_lossy(&data[..end]))
    }
}

/// StartupApproved 二进制块的判定：首字节最低位 = 1 → 已禁用。
///
/// 系统写入的是 12 字节块，`[0]` 常见取值 0x02（启用）/ 0x03（禁用），
/// 也有 0x06 / 0x07 的变体（带"已被系统禁用"的高位），故只取最低位判断。
fn flag_is_disabled(first_byte: u8) -> bool {
    first_byte & 0x01 != 0
}

/// 读取 StartupApproved 标记。返回 `None` = 无标记（视为启用）。
fn approved_flag() -> Option<u8> {
    unsafe {
        let key_name = to_wide(APPROVED_KEY);
        let value_name = to_wide(VALUE_NAME);
        let mut hkey = HKEY::default();
        let open = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key_name.as_ptr()),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        );
        if open.is_err() {
            return None;
        }
        let mut data = [0u8; 16];
        let mut size = data.len() as u32;
        let ret = RegGetValueW(
            hkey,
            PCWSTR::null(),
            PCWSTR(value_name.as_ptr()),
            RRF_RT_REG_BINARY,
            None,
            Some(data.as_mut_ptr() as *mut _),
            Some(&mut size),
        );
        let _ = RegCloseKey(hkey);
        if ret == ERROR_SUCCESS && size >= 1 {
            Some(data[0])
        } else {
            None
        }
    }
}

/// 删除 StartupApproved 标记（不存在 = 成功）。
///
/// 关闭时必须清掉：否则用户"关掉再开启"后，第 1 处写回去了、第 2 处仍是禁用标记，
/// 登录时**依然不会启动** —— 表现为"开关显示已开启但就是不生效"。
fn clear_approved_flag() -> bool {
    unsafe {
        let key_name = to_wide(APPROVED_KEY);
        let value_name = to_wide(VALUE_NAME);
        let mut hkey = HKEY::default();
        let open = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key_name.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if open.is_err() {
            return true; // 键不存在 = 没有残留标记
        }
        let ret = RegDeleteValueW(hkey, PCWSTR(value_name.as_ptr()));
        let _ = RegCloseKey(hkey);
        ret == ERROR_SUCCESS || ret == ERROR_FILE_NOT_FOUND
    }
}

/// 系统侧真实状态（把注册表读回来核对）。
pub fn state() -> State {
    match mode() {
        Mode::Task => State::Enabled,
        Mode::TaskDisabled => State::DisabledByUser,
        Mode::None => State::Absent,
        Mode::Run => match approved_flag() {
            Some(b) if flag_is_disabled(b) => State::DisabledByUser,
            _ => State::Enabled,
        },
    }
}

/// 当前生效的自启机制。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// 未注册任何自启。
    None,
    /// 计划任务（**推荐**：登录触发 + 最高权限 + 延迟启动）。
    Task,
    /// 计划任务仍在，但用户已把它禁用。
    TaskDisabled,
    /// 注册表 `Run` 项（退化方案：无管理员权限，登录时不会提权）。
    Run,
}

/// 当前自启用的是哪种机制。
pub fn mode() -> Mode {
    let task = exe_path().map_or(TaskRegistration::Unknown, |exe| registration(&exe));
    if task == TaskRegistration::Disabled {
        Mode::TaskDisabled
    } else if matches!(task, TaskRegistration::Ready | TaskRegistration::Outdated) {
        Mode::Task
    } else if run_command().is_some() {
        Mode::Run
    } else {
        Mode::None
    }
}

/// 系统里是否已注册自启（任一机制）。
pub fn current() -> bool {
    state_as_switch(state())
}

/// 把系统状态折算成「开关应该显示成什么」（**纯函数**，便于单测）。
///
/// 关键：写失败回滚时**不能简单取反**。用户在任务管理器里可能动过开关，
/// 取反会把真实状态写反，下一轮幂等同步又改回来 ⇒ 开关反复横跳。
/// 以系统真实状态为准才是自愈。
pub fn state_as_switch(s: State) -> bool {
    // DisabledByUser 也算"已注册"：启动项在，只是被禁用 —— 开关应显示为开
    // （用户的显式禁用是另一件事，不该被一次写失败悄悄改掉）。
    matches!(s, State::Enabled | State::DisabledByUser)
}

// ── 计划任务（schtasks） ──────────────────────────────────
//
// 为什么用计划任务：`Run` 项启动**拿不到管理员权限**，而功耗监控需要读 MSR，
// 于是每次登录都要弹一次 UAC。计划任务用 `/RL HIGHEST` 直接以最高权限运行
// （登录时不弹 UAC），还能 `/DELAY` 错开登录高峰、失败可重试。
//
// 代价：创建/删除任务需要管理员。因此：
// - 已提权时 → 用计划任务，并清掉 `Run` 项（避免双启动）；
// - 未提权时 → 退回 `Run` 项（不做"静默弹 UAC"，避免开关一按就跳授权框）；
// - 关闭时若任务已存在而未提权 → 起一个提权的自身进程去删（会弹一次 UAC）。

/// 计划任务名 —— 契约常量，卸载侧删的是同一个名字（3.1.14 / P1-22）。
const TASK_NAME: &str = aaxsyspulse_core::contract::TASK_NAME;
const TASK_DELAY: &str = "PT30S";

pub const ARG_TASK_CREATE: &str = "--auto-task-create";
pub const ARG_TASK_REMOVE: &str = "--auto-task-remove";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskRegistration {
    Missing,
    Foreign,
    Disabled,
    Outdated,
    Ready,
    Unknown,
}

impl TaskRegistration {
    fn belongs_to_user(self) -> bool {
        matches!(self, Self::Disabled | Self::Outdated | Self::Ready)
    }
}

struct ComApartment;

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn with_scheduler<T>(
    action: impl FnOnce(&ITaskService, &ITaskFolder) -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let _apartment = ComApartment;
        let service: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        let empty = VARIANT::default();
        service.Connect(&empty, &empty, &empty, &empty)?;
        let folder = service.GetFolder(&BSTR::from("\\"))?;
        action(&service, &folder)
    }
}

fn current_sid(service: &ITaskService) -> windows::core::Result<String> {
    let (user, domain) = unsafe { (service.ConnectedUser()?, service.ConnectedDomain()?) };
    let account = if domain.is_empty() { user.to_string() } else { format!("{domain}\\{user}") };
    resolve_sid(&account)
}

fn resolve_sid(account: &str) -> windows::core::Result<String> {
    if account.starts_with("S-1-") {
        return Ok(account.to_owned());
    }
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{LookupAccountNameW, PSID, SID_NAME_USE};

    let account = to_wide(account);
    let mut sid = [0u32; 32];
    let mut sid_size = std::mem::size_of_val(&sid) as u32;
    let mut domain = [0u16; 256];
    let mut domain_size = domain.len() as u32;
    let mut name_use = SID_NAME_USE::default();
    let ptr = PSID(sid.as_mut_ptr().cast());
    let mut text = PWSTR::null();
    unsafe {
        LookupAccountNameW(
            None, PCWSTR(account.as_ptr()), ptr, &mut sid_size, PWSTR(domain.as_mut_ptr()),
            &mut domain_size, &mut name_use,
        )?;
        ConvertSidToStringSidW(ptr, &mut text)?;
        let result = text.to_string();
        let _ = LocalFree(HLOCAL(text.0.cast()));
        Ok(result?)
    }
}

fn task_or_missing(folder: &ITaskFolder) -> windows::core::Result<Option<IRegisteredTask>> {
    match unsafe { folder.GetTask(&BSTR::from(TASK_NAME)) } {
        Ok(task) => Ok(Some(task)),
        Err(err) if err.code() == HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0) => Ok(None),
        Err(err) => Err(err),
    }
}

fn task_owner(definition: &ITaskDefinition) -> windows::core::Result<String> {
    let mut owner = BSTR::new();
    unsafe { definition.Principal()?.UserId(&mut owner)? };
    resolve_sid(&owner.to_string())
}

fn inspect_task(
    service: &ITaskService, folder: &ITaskFolder, exe: &str,
) -> windows::core::Result<TaskRegistration> {
    let Some(task) = task_or_missing(folder)? else { return Ok(TaskRegistration::Missing) };
    let sid = current_sid(service)?;
    unsafe {
        let definition = task.Definition()?;
        if !task_owner(&definition)?.eq_ignore_ascii_case(&sid) {
            return Ok(TaskRegistration::Foreign);
        }
        if !task.Enabled()?.as_bool() {
            return Ok(TaskRegistration::Disabled);
        }

        let settings = definition.Settings()?;
        let mut on_battery = VARIANT_BOOL::default();
        let mut stop_on_battery = VARIANT_BOOL::default();
        let mut limit = BSTR::new();
        settings.DisallowStartIfOnBatteries(&mut on_battery)?;
        settings.StopIfGoingOnBatteries(&mut stop_on_battery)?;
        settings.ExecutionTimeLimit(&mut limit)?;

        let actions = definition.Actions()?;
        let mut action_count = 0;
        actions.Count(&mut action_count)?;
        let triggers = definition.Triggers()?;
        let mut trigger_count = 0;
        triggers.Count(&mut trigger_count)?;
        let principal = definition.Principal()?;
        let mut logon_type = TASK_LOGON_TYPE::default();
        let mut run_level = TASK_RUNLEVEL_TYPE::default();
        principal.LogonType(&mut logon_type)?;
        principal.RunLevel(&mut run_level)?;
        if action_count != 1 || trigger_count != 1 || on_battery.as_bool() || stop_on_battery.as_bool()
            || limit.to_string() != "PT0S" || logon_type != TASK_LOGON_INTERACTIVE_TOKEN
            || run_level != TASK_RUNLEVEL_HIGHEST
        {
            return Ok(TaskRegistration::Outdated);
        }

        let Ok(action) = actions.get_Item(1)?.cast::<IExecAction>() else {
            return Ok(TaskRegistration::Outdated);
        };
        let Ok(trigger) = triggers.get_Item(1)?.cast::<ILogonTrigger>() else {
            return Ok(TaskRegistration::Outdated);
        };
        let mut enabled = VARIANT_BOOL::default();
        let mut trigger_user = BSTR::new();
        trigger.Enabled(&mut enabled)?;
        trigger.UserId(&mut trigger_user)?;
        let mut path = BSTR::new();
        let mut args = BSTR::new();
        action.Path(&mut path)?;
        action.Arguments(&mut args)?;
        let same_trigger = !trigger_user.is_empty()
            && resolve_sid(&trigger_user.to_string())?.eq_ignore_ascii_case(&sid);
        let ready = enabled.as_bool() && same_trigger
            && path.to_string().trim_matches('"').eq_ignore_ascii_case(exe)
            && args.to_string().trim() == AUTOSTART_FLAG;
        Ok(if ready { TaskRegistration::Ready } else { TaskRegistration::Outdated })
    }
}

fn registration(exe: &str) -> TaskRegistration {
    match with_scheduler(|service, folder| inspect_task(service, folder, exe)) {
        Ok(state) => state,
        Err(err) => {
            crate::probe::log_lazy(|| format!("autostart: cannot inspect scheduled task: {}", err.code()));
            TaskRegistration::Unknown
        }
    }
}

unsafe fn task_definition(
    service: &ITaskService, exe: &str, sid: &str,
) -> windows::core::Result<ITaskDefinition> {
    let task = service.NewTask(0)?;
    let sid = BSTR::from(sid);
    let principal = task.Principal()?;
    principal.SetUserId(&sid)?;
    principal.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN)?;
    principal.SetRunLevel(TASK_RUNLEVEL_HIGHEST)?;

    let trigger: ILogonTrigger = task.Triggers()?.Create(TASK_TRIGGER_LOGON)?.cast()?;
    trigger.SetUserId(&sid)?;
    trigger.SetEnabled(VARIANT_BOOL(-1))?;
    trigger.SetDelay(&BSTR::from(TASK_DELAY))?;

    let settings = task.Settings()?;
    settings.SetDisallowStartIfOnBatteries(VARIANT_BOOL(0))?;
    settings.SetStopIfGoingOnBatteries(VARIANT_BOOL(0))?;
    settings.SetRunOnlyIfIdle(VARIANT_BOOL(0))?;
    settings.SetStartWhenAvailable(VARIANT_BOOL(-1))?;
    settings.SetExecutionTimeLimit(&BSTR::from("PT0S"))?;
    settings.SetMultipleInstances(TASK_INSTANCES_IGNORE_NEW)?;

    let action: IExecAction = task.Actions()?.Create(TASK_ACTION_EXEC)?.cast()?;
    action.SetPath(&BSTR::from(exe))?;
    action.SetArguments(&BSTR::from(AUTOSTART_FLAG))?;
    if let Some(dir) = std::path::Path::new(exe).parent() {
        action.SetWorkingDirectory(&BSTR::from(dir.to_string_lossy().as_ref()))?;
    }
    Ok(task)
}

/// A logon task can run an elevated overlay only in its owner's interactive session.
pub fn create_task() -> bool {
    let Some(exe) = exe_path() else { return false };
    if !crate::elevate::is_admin() {
        return false;
    }
    let result = with_scheduler(|service, folder| {
        let sid = current_sid(service)?;
        unsafe {
            if let Some(existing) = task_or_missing(folder)? {
                if !task_owner(&existing.Definition()?)?.eq_ignore_ascii_case(&sid) {
                    return Ok(false);
                }
            }
            let user = VARIANT::from(BSTR::from(sid.as_str()));
            let empty = VARIANT::default();
            folder.RegisterTaskDefinition(
                &BSTR::from(TASK_NAME), &task_definition(service, &exe, &sid)?,
                TASK_CREATE_OR_UPDATE.0, &user, &empty, TASK_LOGON_INTERACTIVE_TOKEN, &empty,
            )?;
            Ok(inspect_task(service, folder, &exe)? == TaskRegistration::Ready)
        }
    });
    match result {
        Ok(ready) => ready,
        Err(err) => {
            crate::probe::log_lazy(|| format!("autostart: task registration failed: {}", err.code()));
            false
        }
    }
}

pub fn task_exists() -> bool {
    exe_path().is_some_and(|exe| registration(&exe).belongs_to_user())
}

pub fn delete_task() -> bool {
    with_scheduler(|service, folder| {
        let Some(task) = task_or_missing(folder)? else { return Ok(true) };
        unsafe {
            if !task_owner(&task.Definition()?)?.eq_ignore_ascii_case(&current_sid(service)?) {
                return Ok(true);
            }
            folder.DeleteTask(&BSTR::from(TASK_NAME), 0)?;
        }
        Ok(task_or_missing(folder)?.is_none())
    }).unwrap_or(false)
}

/// 起一个**提权**的自身进程执行计划任务操作，等待其退出码。
///
/// 仅在「任务已存在但当前进程没有管理员权限」时使用（删除任务必须要权限）。
/// 用户取消 UAC → 返回 false（调用方据实回滚开关，不做假状态）。
pub fn task_op_elevated(arg: &str) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    };

    let Some(exe) = exe_path() else { return false };
    let exe_w: Vec<u16> = exe.encode_utf16().chain(std::iter::once(0)).collect();
    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let params: Vec<u16> = format!("{arg}\0").encode_utf16().collect();
    unsafe {
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(exe_w.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: 0, // SW_HIDE：只跑逻辑，不弹窗口
            ..Default::default()
        };
        if ShellExecuteExW(&mut sei).is_err() {
            // 用户取消 UAC / 提权被策略拦截
            crate::probe::log("autostart: elevated task op refused (UAC cancelled?)");
            return false;
        }
        if sei.hProcess.is_invalid() {
            return false;
        }
        let waited = WaitForSingleObject(sei.hProcess, 60_000);
        let mut code = 1u32;
        let got = GetExitCodeProcess(sei.hProcess, &mut code).is_ok();
        let _ = CloseHandle(sei.hProcess);
        waited == WAIT_OBJECT_0 && got && code == 0
    }
}

fn enable(explicit: bool) -> bool {
    let Some(exe) = exe_path() else { return false };
    let task = registration(&exe);
    let disabled_run = run_command().is_some() && approved_flag().is_some_and(flag_is_disabled);

    // Passive repair respects choices made in Task Scheduler or Startup Apps.
    if !explicit && (task == TaskRegistration::Disabled || disabled_run) {
        return true;
    }
    let use_task = task == TaskRegistration::Ready
        || (!matches!(task, TaskRegistration::Foreign | TaskRegistration::Unknown) && create_task());
    if use_task {
        // The task has been verified before withdrawing the backup route.
        if !delete() {
            crate::probe::degrade("autostart: verified task exists but duplicate Run entry could not be removed");
        }
        crate::probe::log("autostart: using the verified logon task");
        return true;
    }

    let Some(command) = command_line() else { return false };
    if run_command().as_deref() != Some(command.as_str()) && !write_value(&command) {
        return false;
    }
    if explicit && approved_flag().is_some_and(flag_is_disabled) && !clear_approved_flag() {
        return false;
    }
    let registered = run_command().as_deref() == Some(command.as_str())
        && !approved_flag().is_some_and(flag_is_disabled);
    if registered {
        crate::probe::log("autostart: using the verified per-user Run entry");
    }
    registered
}

fn disable(allow_elevation: bool) -> bool {
    let state = exe_path().map_or(TaskRegistration::Unknown, |exe| registration(&exe));
    let task_gone = match state {
        TaskRegistration::Missing | TaskRegistration::Foreign => true,
        TaskRegistration::Unknown => false,
        _ if crate::elevate::is_admin() => delete_task(),
        _ if allow_elevation => task_op_elevated(ARG_TASK_REMOVE) && !task_exists(),
        _ => false,
    };
    // Preserve a working Run entry if the other removal was refused.
    if !task_gone || !delete() {
        return false;
    }
    let _ = clear_approved_flag();
    run_command().is_none()
}

static APPLY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static USER_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Reconcile the saved preference with both registration paths. This is passive:
/// it never clears a system-level disable and never requests elevation.
pub fn apply_startup_async(enabled: bool, at_logon: bool) {
    std::thread::spawn(move || {
        let _guard = APPLY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // 若用户先提交设置操作，启动时读取的旧值已经过期。
        if USER_REQUESTED.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        // 启动同步不弹 UAC：需要提权的移除只发生在用户手动关闭开关时。
        let ok = if enabled { enable(false) } else { disable(false) };
        crate::probe::log(&format!("autostart: startup sync want={enabled} ok={ok} at_logon={at_logon}"));
    });
}

/// 用户在应用内显式切换时，允许解除系统禁用标记或提权移除任务。
pub fn apply_user(enabled: bool) -> bool {
    if enabled {
        enable(true)
    } else {
        disable(true)
    }
}

static USER_REQUEST_IN_FLIGHT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static USER_RESULT: std::sync::Mutex<Option<(bool, bool)>> = std::sync::Mutex::new(None);

/// Keep the saved preference unchanged until the worker confirms the OS operation.
pub fn apply_user_async(hwnd: windows::Win32::Foundation::HWND, enabled: bool) -> bool {
    use std::sync::atomic::Ordering;
    if USER_REQUEST_IN_FLIGHT.swap(true, Ordering::AcqRel) {
        return false;
    }
    USER_REQUESTED.store(true, Ordering::Release);
    let hwnd_addr = hwnd.0 as isize;
    let worker = std::thread::Builder::new().name("autostart".into()).spawn(move || {
        let ok = {
            let _guard = APPLY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            apply_user(enabled)
        };
        crate::probe::log_lazy(|| format!("autostart: request enabled={enabled} confirmed={ok}"));
        *USER_RESULT.lock().unwrap_or_else(|e| e.into_inner()) = Some((enabled, ok));
        use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
        let posted = unsafe {
            PostMessageW(
                HWND(hwnd_addr as *mut _), aaxsyspulse_core::contract::WM_AUTOSTART_DONE,
                WPARAM(enabled as usize), LPARAM(ok as isize),
            )
        };
        if posted.is_err() {
            let _ = take_user_result();
        }
    });
    if worker.is_err() {
        USER_REQUEST_IN_FLIGHT.store(false, Ordering::Release);
        return false;
    }
    true
}

pub(crate) fn take_user_result() -> Option<(bool, bool)> {
    let result = USER_RESULT.lock().unwrap_or_else(|e| e.into_inner()).take();
    if result.is_some() {
        USER_REQUEST_IN_FLIGHT.store(false, std::sync::atomic::Ordering::Release);
    }
    result
}

/// 写入 `Run` 项。
fn write_value(cmd: &str) -> bool {
    unsafe {
        let key_name = to_wide(RUN_KEY);
        let value_name = to_wide(VALUE_NAME);
        let mut hkey = HKEY::default();
        let open = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key_name.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        );
        if open.is_err() {
            return false;
        }
        let data = to_wide(cmd);
        // REG_SZ 数据 = UTF-16 字节（含结尾 NUL）
        let bytes: &[u8] =
            std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
        let ret = RegSetValueExW(hkey, PCWSTR(value_name.as_ptr()), 0, REG_SZ, Some(bytes));
        let _ = RegCloseKey(hkey);
        ret == ERROR_SUCCESS
    }
}

fn delete() -> bool {
    unsafe {
        let key_name = to_wide(RUN_KEY);
        let value_name = to_wide(VALUE_NAME);
        let mut hkey = HKEY::default();
        let open = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key_name.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if open.is_err() {
            return open == ERROR_FILE_NOT_FOUND;
        }
        let ret = RegDeleteValueW(hkey, PCWSTR(value_name.as_ptr()));
        let _ = RegCloseKey(hkey);
        ret == ERROR_SUCCESS || ret == ERROR_FILE_NOT_FOUND
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_approved_flag_low_bit_means_disabled() {
        // 0x02 / 0x06 = 启用；0x03 / 0x07 = 禁用（只取最低位）。
        assert!(!flag_is_disabled(0x02));
        assert!(!flag_is_disabled(0x06));
        assert!(flag_is_disabled(0x03));
        assert!(flag_is_disabled(0x07));
        assert!(!flag_is_disabled(0x00));
    }

    #[test]
    fn foreign_and_missing_tasks_are_never_deleted_as_ours() {
        assert!(TaskRegistration::Ready.belongs_to_user());
        assert!(TaskRegistration::Outdated.belongs_to_user());
        assert!(TaskRegistration::Disabled.belongs_to_user());
        assert!(!TaskRegistration::Foreign.belongs_to_user());
        assert!(!TaskRegistration::Missing.belongs_to_user());
        assert!(!TaskRegistration::Unknown.belongs_to_user());
    }

    #[test]
    fn disabled_registrations_still_show_an_enabled_preference() {
        assert!(state_as_switch(State::Enabled));
        assert!(state_as_switch(State::DisabledByUser));
        assert!(!state_as_switch(State::Absent));
    }

    #[test]
    fn generated_logon_task_is_interactive_and_battery_safe() {
        let xml = with_scheduler(|service, _| {
            let Some(exe) = exe_path() else {
                return Err(windows::core::Error::from_hresult(HRESULT::from_win32(1)));
            };
            let sid = current_sid(service)?;
            let task = unsafe { task_definition(service, &exe, &sid)? };
            let mut xml = BSTR::new();
            unsafe { task.XmlText(&mut xml)? };
            Ok(xml.to_string())
        })
        .expect("task definition XML");
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains(AUTOSTART_FLAG));
    }

    #[test]
    fn command_line_is_quoted_and_carries_autostart_flag() {
        // 只验证格式契约：路径必须带引号（防空格）+ 带 --autostart。
        let cmd = command_line().expect("GetModuleFileNameW 应能取到自身路径");
        assert!(cmd.starts_with('"'), "路径必须带引号：{cmd}");
        assert!(cmd.contains("\" --autostart"), "必须带自启标记：{cmd}");
    }

    /// 自愈决策：回滚时开关必须**跟随系统真实状态**，不是简单取反。
    #[test]
    fn state_as_switch_reflects_registration_not_enablement() {
        // 启动项不存在 → 显示关。
        assert!(!state_as_switch(State::Absent));
        // 存在且启用 → 显示开。
        assert!(state_as_switch(State::Enabled));
        // 存在但被用户在任务管理器禁用 → 仍显示"开"（禁用是另一件事，
        // 不该被一次写失败悄悄改成关，反之亦然 —— 否则开关反复横跳）。
        assert!(state_as_switch(State::DisabledByUser));
    }
}
