//! 受管卷开机自动挂载：通过 Windows Task Scheduler 2.0 COM 原生接口管理计划任务。
//! 任务以 SYSTEM 最高权限在系统启动时直接调用 yugfs.exe volume mount <id> --home <registry>，
//! 不经由外部 shell 拼接，并保留普通用户对任务状态的只读查询权限。
use super::{Record, native::admin, read_record, record_name, registry};
use crate::{Error, Result, storage::platform::*, unsafe_path};
use serde::Serialize;
use std::path::{Path, PathBuf};
use windows::{
    Win32::{
        Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, RPC_E_CHANGED_MODE, VARIANT_FALSE,
            VARIANT_TRUE,
        },
        System::{Com::*, TaskScheduler::*, Variant::VARIANT},
    },
    core::{BSTR, Interface},
};

const TASK_FOLDER_NAME: &str = "YuG-Agents-FS";
const TASK_FOLDER_PATH: &str = r"\YuG-Agents-FS";
const TASK_RUN_AS: &str = r"NT AUTHORITY\SYSTEM";
// SYSTEM 与 Administrators 完全控制，Authenticated Users 只读（便于普通用户运行 doctor/status）
const TASK_SDDL: &str = "D:(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;AU)";

#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AutoMount {
    pub volume_id: String,
    pub enabled: bool,
    pub task_path: String,
    pub trigger: Option<String>,
    pub run_as: Option<String>,
    pub executable: Option<PathBuf>,
    pub executable_exists: Option<bool>,
    pub arguments: Option<String>,
    pub registry: Option<PathBuf>,
    pub state: Option<String>,
    pub last_task_result: Option<i32>,
}

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(windows::core::Error::from(hr).into())
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() }
        }
    }
}

fn task_name(id: &str) -> Result<String> {
    let _ = record_name(id)?;
    Ok(format!("Mount-{id}"))
}

fn task_path(id: &str) -> Result<String> {
    Ok(format!("{TASK_FOLDER_PATH}\\{}", task_name(id)?))
}

fn disabled_status(id: &str) -> Result<AutoMount> {
    Ok(AutoMount {
        volume_id: id.to_string(),
        enabled: false,
        task_path: task_path(id)?,
        trigger: None,
        run_as: None,
        executable: None,
        executable_exists: None,
        arguments: None,
        registry: None,
        state: None,
        last_task_result: None,
    })
}

fn is_not_found(e: &windows::core::Error) -> bool {
    let code = e.code().0 as u32;
    let win32 = code & 0xFFFF;
    (code >> 16) == 0x8007 && (win32 == ERROR_FILE_NOT_FOUND.0 || win32 == ERROR_PATH_NOT_FOUND.0)
}

fn connect_scheduler() -> Result<ITaskService> {
    unsafe {
        let svc: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        let empty = VARIANT::default();
        svc.Connect(&empty, &empty, &empty, &empty)?;
        Ok(svc)
    }
}

fn open_or_create_folder(svc: &ITaskService) -> Result<ITaskFolder> {
    unsafe {
        match svc.GetFolder(&BSTR::from(TASK_FOLDER_PATH)) {
            Ok(folder) => Ok(folder),
            Err(e) if is_not_found(&e) => {
                let root = svc.GetFolder(&BSTR::from(r"\"))?;
                let sddl = VARIANT::from(BSTR::from(TASK_SDDL));
                Ok(root.CreateFolder(&BSTR::from(TASK_FOLDER_NAME), &sddl)?)
            }
            Err(e) => Err(e.into()),
        }
    }
}

fn verify_executable(exe: &Path) -> Result<PathBuf> {
    let normalized = local(exe)?;
    let parent = normalized
        .parent()
        .ok_or_else(|| unsafe_path("可执行文件路径缺少父目录"))?;
    let name = normalized
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| unsafe_path("可执行文件名无效"))?;
    let chain = Chain::plain(parent)?;
    let file = child(chain.last(), name, None, true)?;
    reject_link(&file)?;
    if !file.metadata()?.is_file() {
        return Err(unsafe_path("自动挂载目标必须是常规可执行文件").at(&normalized));
    }
    let text = normalized
        .to_str()
        .ok_or_else(|| unsafe_path("可执行文件路径编码无效"))?;
    if text.contains(['\0', '\r', '\n', '"']) {
        return Err(unsafe_path("可执行文件路径包含非法字符").at(&normalized));
    }
    Ok(normalized)
}

pub(crate) fn quote_windows_arg(arg: &str) -> Result<String> {
    if arg.is_empty() || arg.contains(['\0', '\r', '\n']) {
        return Err(unsafe_path("计划任务参数包含无效字符"));
    }
    if !arg.chars().any(|c| matches!(c, ' ' | '\t' | '"')) {
        return Ok(arg.to_string());
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    Ok(out)
}

fn split_windows_args(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if !in_quotes && matches!(ch, ' ' | '\t') {
            if !cur.is_empty() {
                args.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if ch == '\\' {
            let mut slashes = 1usize;
            while chars.peek() == Some(&'\\') {
                chars.next();
                slashes += 1;
            }
            if chars.peek() == Some(&'"') {
                for _ in 0..(slashes / 2) {
                    cur.push('\\');
                }
                if slashes % 2 == 1 {
                    chars.next();
                    cur.push('"');
                } else {
                    chars.next();
                    in_quotes = !in_quotes;
                }
            } else {
                for _ in 0..slashes {
                    cur.push('\\');
                }
            }
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            continue;
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    args
}

pub(crate) fn build_mount_args(id: &str, reg: &Path) -> Result<String> {
    let _ = record_name(id)?;
    let reg = local(reg)?;
    let reg_str = reg
        .to_str()
        .ok_or_else(|| unsafe_path("登记目录路径编码无效"))?;
    Ok(format!(
        "volume mount {id} --home {}",
        quote_windows_arg(reg_str)?
    ))
}

pub(crate) fn extract_home_arg(args: &str) -> Option<PathBuf> {
    let tokens = split_windows_args(args);
    let mut it = tokens.into_iter();
    while let Some(tok) = it.next() {
        if tok == "--home" {
            return it.next().map(PathBuf::from);
        }
    }
    None
}

fn task_state_name(state: TASK_STATE) -> &'static str {
    if state == TASK_STATE_DISABLED {
        "disabled"
    } else if state == TASK_STATE_QUEUED {
        "queued"
    } else if state == TASK_STATE_READY {
        "ready"
    } else if state == TASK_STATE_RUNNING {
        "running"
    } else {
        "unknown"
    }
}

fn read_task_info(id: &str, task: &IRegisteredTask) -> Result<AutoMount> {
    unsafe {
        let task_path = task.Path()?.to_string();
        let state = task.State().ok().map(|s| task_state_name(s).to_string());
        let task_enabled = task.Enabled().map(|v| v.as_bool()).unwrap_or(false);
        let last_task_result = task.LastTaskResult().ok();

        let def = task.Definition()?;
        let settings_enabled = def
            .Settings()
            .and_then(|s| {
                let mut v = VARIANT_FALSE;
                s.Enabled(&mut v)?;
                Ok(v.as_bool())
            })
            .unwrap_or(true);
        let enabled = task_enabled && settings_enabled;

        let run_as = def
            .Principal()
            .and_then(|p| {
                let mut user = BSTR::new();
                p.UserId(&mut user)?;
                let s = user.to_string();
                Ok((!s.is_empty()).then_some(s))
            })
            .ok()
            .flatten();

        let trigger = def.Triggers().ok().and_then(|triggers| {
            let mut count = 0i32;
            triggers.Count(&mut count).ok()?;
            if count <= 0 {
                return None;
            }
            let t = triggers.get_Item(1).ok()?;
            let mut kind = TASK_TRIGGER_TYPE2::default();
            t.Type(&mut kind).ok()?;
            Some(if kind == TASK_TRIGGER_BOOT {
                "boot".to_string()
            } else {
                format!("type({})", kind.0)
            })
        });

        let mut executable: Option<PathBuf> = None;
        let mut arguments: Option<String> = None;
        if let Ok(actions) = def.Actions() {
            let mut count = 0i32;
            if actions.Count(&mut count).is_ok()
                && count > 0
                && let Ok(action) = actions.get_Item(1)
                && let Ok(exec) = action.cast::<IExecAction>()
            {
                let mut path = BSTR::new();
                if exec.Path(&mut path).is_ok() {
                    let s = path.to_string();
                    if !s.is_empty() {
                        executable = Some(PathBuf::from(s));
                    }
                }
                let mut args = BSTR::new();
                if exec.Arguments(&mut args).is_ok() {
                    let s = args.to_string();
                    if !s.is_empty() {
                        arguments = Some(s);
                    }
                }
            }
        }

        let executable_exists = executable.as_ref().map(|p| p.is_file());
        let registry = arguments.as_deref().and_then(extract_home_arg);

        Ok(AutoMount {
            volume_id: id.to_string(),
            enabled,
            task_path,
            trigger,
            run_as,
            executable,
            executable_exists,
            arguments,
            registry,
            state,
            last_task_result,
        })
    }
}

pub(crate) fn register_for_record(
    rec: &Record,
    reg: &Path,
    executable: &Path,
) -> Result<AutoMount> {
    admin()?;
    let exe = verify_executable(executable)?;
    let reg = local(reg)?;
    let name = task_name(&rec.volume_id)?;
    let arguments = build_mount_args(&rec.volume_id, &reg)?;
    let _com = ComGuard::init()?;
    let svc = connect_scheduler()?;
    let folder = open_or_create_folder(&svc)?;

    unsafe {
        let def = svc.NewTask(0)?;

        let info = def.RegistrationInfo()?;
        info.SetAuthor(&BSTR::from("YuG-Agents-FS"))?;
        info.SetDescription(&BSTR::from(format!(
            "系统启动时自动挂载受管 ReFS 工作卷 {}（镜像：{}，入口：{}）",
            rec.volume_id,
            rec.image().display(),
            rec.path().display()
        )))?;

        let principal = def.Principal()?;
        principal.SetId(&BSTR::from("System"))?;
        principal.SetUserId(&BSTR::from(TASK_RUN_AS))?;
        principal.SetLogonType(TASK_LOGON_SERVICE_ACCOUNT)?;
        principal.SetRunLevel(TASK_RUNLEVEL_HIGHEST)?;

        let settings = def.Settings()?;
        settings.SetEnabled(VARIANT_TRUE)?;
        settings.SetDisallowStartIfOnBatteries(VARIANT_FALSE)?;
        settings.SetStopIfGoingOnBatteries(VARIANT_FALSE)?;
        settings.SetStartWhenAvailable(VARIANT_TRUE)?;
        settings.SetExecutionTimeLimit(&BSTR::from("PT5M"))?;
        settings.SetMultipleInstances(TASK_INSTANCES_IGNORE_NEW)?;
        settings.SetRestartInterval(&BSTR::from("PT1M"))?;
        settings.SetRestartCount(3)?;

        let triggers = def.Triggers()?;
        let trigger = triggers.Create(TASK_TRIGGER_BOOT)?;
        let boot: IBootTrigger = trigger.cast()?;
        boot.SetId(&BSTR::from("BootTrigger"))?;
        boot.SetEnabled(VARIANT_TRUE)?;
        boot.SetDelay(&BSTR::from("PT3S"))?;

        let actions = def.Actions()?;
        let action = actions.Create(TASK_ACTION_EXEC)?;
        let exec: IExecAction = action.cast()?;
        let exe_str = exe
            .to_str()
            .ok_or_else(|| unsafe_path("可执行文件路径编码无效"))?;
        exec.SetPath(&BSTR::from(exe_str))?;
        exec.SetArguments(&BSTR::from(&arguments))?;

        let user = VARIANT::from(BSTR::from(TASK_RUN_AS));
        let empty = VARIANT::default();
        let sddl = VARIANT::from(BSTR::from(TASK_SDDL));
        let registered = folder.RegisterTaskDefinition(
            &BSTR::from(&name),
            &def,
            TASK_CREATE_OR_UPDATE.0,
            &user,
            &empty,
            TASK_LOGON_SERVICE_ACCOUNT,
            &sddl,
        )?;
        read_task_info(&rec.volume_id, &registered)
    }
}

pub fn enable_auto_mount(id: &str) -> Result<AutoMount> {
    let exe = std::env::current_exe().map_err(|e| Error::from(e).stage("preflight"))?;
    enable_auto_mount_with_exe(id, exe)
}

pub fn enable_auto_mount_with_exe(id: &str, executable: impl AsRef<Path>) -> Result<AutoMount> {
    admin().map_err(|e| e.stage("preflight"))?;
    let rec = read_record(id)?;
    let _ = rec.check_readonly()?;
    let reg = registry()?;
    register_for_record(&rec, &reg, executable.as_ref()).map_err(|e| e.stage("automount"))
}

pub fn disable_auto_mount(id: &str) -> Result<AutoMount> {
    admin().map_err(|e| e.stage("preflight"))?;
    let name = task_name(id)?;
    let _com = ComGuard::init()?;
    let svc = connect_scheduler().map_err(|e| e.stage("automount"))?;
    unsafe {
        let folder = match svc.GetFolder(&BSTR::from(TASK_FOLDER_PATH)) {
            Ok(folder) => folder,
            Err(e) if is_not_found(&e) => return disabled_status(id),
            Err(e) => return Err(Error::from(e).stage("automount")),
        };
        match folder.DeleteTask(&BSTR::from(&name), 0) {
            Ok(()) => (),
            Err(e) if is_not_found(&e) => (),
            Err(e) => return Err(Error::from(e).stage("automount")),
        }
        // 若文件夹下已无任务和子目录，顺手清理空文件夹，忽略非空或并发冲突
        let empty_tasks = folder
            .GetTasks(0)
            .and_then(|t| t.Count())
            .is_ok_and(|c| c == 0);
        let empty_subfolders = folder
            .GetFolders(0)
            .and_then(|f| f.Count())
            .is_ok_and(|c| c == 0);
        if empty_tasks
            && empty_subfolders
            && let Ok(root) = svc.GetFolder(&BSTR::from(r"\"))
        {
            let _ = root.DeleteFolder(&BSTR::from(TASK_FOLDER_NAME), 0);
        }
    }
    disabled_status(id)
}

pub fn auto_mount_status(id: &str) -> Result<AutoMount> {
    let name = task_name(id)?;
    let _com = ComGuard::init()?;
    let svc = connect_scheduler().map_err(|e| e.stage("automount"))?;
    unsafe {
        let folder = match svc.GetFolder(&BSTR::from(TASK_FOLDER_PATH)) {
            Ok(folder) => folder,
            Err(e) if is_not_found(&e) => return disabled_status(id),
            Err(e) => return Err(Error::from(e).stage("automount")),
        };
        let task = match folder.GetTask(&BSTR::from(&name)) {
            Ok(task) => task,
            Err(e) if is_not_found(&e) => return disabled_status(id),
            Err(e) => return Err(Error::from(e).stage("automount")),
        };
        read_task_info(id, &task).map_err(|e| e.stage("automount"))
    }
}

pub(crate) fn status_optional(id: &str) -> Option<AutoMount> {
    auto_mount_status(id).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_arg_quoting_and_home_extraction() {
        assert_eq!(
            quote_windows_arg(r"C:\Users\EDY\AppData\Local\YuG-Agents-FS").unwrap(),
            r"C:\Users\EDY\AppData\Local\YuG-Agents-FS"
        );
        assert_eq!(
            quote_windows_arg(r"C:\Program Files\YuG Agents FS\registry").unwrap(),
            r#""C:\Program Files\YuG Agents FS\registry""#
        );
        assert_eq!(
            quote_windows_arg(r"C:\My Folder\with trailing\").unwrap(),
            r#""C:\My Folder\with trailing\\""#
        );
        assert!(quote_windows_arg("").is_err());
        assert!(quote_windows_arg("bad\nline").is_err());
        assert!(quote_windows_arg("bad\0nul").is_err());

        let simple = build_mount_args("12ab-34cd", Path::new(r"C:\Users\EDY\YuG")).unwrap();
        assert_eq!(simple, r"volume mount 12ab-34cd --home C:\Users\EDY\YuG");
        assert_eq!(
            extract_home_arg(&simple),
            Some(PathBuf::from(r"C:\Users\EDY\YuG"))
        );

        let spaced = build_mount_args(
            "12ab-34cd",
            Path::new(r"D:\测试 目录\YuG Agents FS\registry"),
        )
        .unwrap();
        assert_eq!(
            spaced,
            r#"volume mount 12ab-34cd --home "D:\测试 目录\YuG Agents FS\registry""#
        );
        assert_eq!(
            extract_home_arg(&spaced),
            Some(PathBuf::from(r"D:\测试 目录\YuG Agents FS\registry"))
        );
    }

    #[test]
    fn invalid_id_rejected_and_missing_task_is_disabled() {
        assert_eq!(
            auto_mount_status("../escape").unwrap_err().code,
            "PATH_UNSAFE"
        );
        let st = auto_mount_status("deadbeef-0000").unwrap();
        assert!(!st.enabled);
        assert_eq!(st.task_path, r"\YuG-Agents-FS\Mount-deadbeef-0000");
        assert!(st.executable.is_none());
    }

    #[test]
    fn task_scheduler_roundtrip() {
        if !super::super::is_admin() {
            assert_eq!(
                disable_auto_mount("deadbeef-0000").unwrap_err().code,
                "ACCESS_DENIED"
            );
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let reg_dir = temp.path().join("reg with space");
        std::fs::create_dir_all(&reg_dir).unwrap();
        let exe = std::env::current_exe().unwrap();
        let test_id = crate::operation_id();
        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = disable_auto_mount(&self.0);
            }
        }
        let _guard = Cleanup(test_id.clone());
        let rec = Record {
            volume_id: test_id.clone(),
            root: temp.path().to_path_buf(),
            host_id: Id(0, [0; 16]),
            image_id: Id(0, [0; 16]),
            entry_id: Id(0, [0; 16]),
            virtual_disk_id: "{00000000-0000-0000-0000-000000000000}".into(),
            volume_guid: r"\\?\Volume{00000000-0000-0000-0000-000000000000}\".into(),
            virtual_bytes: 52 << 30,
            partition_offset: None,
            partition_length: None,
            sparse: None,
        };

        let created = register_for_record(&rec, &reg_dir, &exe).unwrap();
        assert!(created.enabled, "{created:?}");
        assert_eq!(created.trigger.as_deref(), Some("boot"));
        assert!(
            matches!(created.run_as.as_deref(), Some("SYSTEM" | TASK_RUN_AS)),
            "{created:?}"
        );
        assert_eq!(created.executable_exists, Some(true));
        assert_eq!(
            created.registry.as_deref(),
            Some(local(&reg_dir).unwrap().as_path())
        );

        let queried = auto_mount_status(&test_id).unwrap();
        assert!(queried.enabled, "{queried:?}");
        assert_eq!(queried.task_path, created.task_path);
        assert_eq!(queried.arguments, created.arguments);
        assert_eq!(queried.registry, created.registry);

        // 验证普通（非管理员受限）令牌可以只读查询已注册任务状态，但不能禁用/修改
        std::thread::scope(|scope| {
            scope
                .spawn(|| unsafe {
                    use std::os::windows::io::{FromRawHandle, OwnedHandle};
                    use windows::Win32::{
                        Foundation::HANDLE,
                        Security::*,
                        System::Threading::{GetCurrentProcess, OpenProcessToken},
                    };
                    let mut sid = [0u64; 10];
                    let ptr = PSID(sid.as_mut_ptr().cast());
                    CreateWellKnownSid(WinBuiltinAdministratorsSid, None, Some(ptr), &mut 80)
                        .unwrap();
                    let mut token = HANDLE::default();
                    OpenProcessToken(
                        GetCurrentProcess(),
                        TOKEN_DUPLICATE | TOKEN_QUERY,
                        &mut token,
                    )
                    .unwrap();
                    let _token = OwnedHandle::from_raw_handle(token.0);
                    let mut restricted = HANDLE::default();
                    CreateRestrictedToken(
                        token,
                        DISABLE_MAX_PRIVILEGE,
                        Some(&[SID_AND_ATTRIBUTES {
                            Sid: ptr,
                            Attributes: 0,
                        }]),
                        None,
                        None,
                        &mut restricted,
                    )
                    .unwrap();
                    let _restricted = OwnedHandle::from_raw_handle(restricted.0);
                    ImpersonateLoggedOnUser(restricted).unwrap();
                    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        assert!(!super::super::is_admin());
                        let non_admin = auto_mount_status(&test_id).unwrap();
                        assert!(non_admin.enabled, "{non_admin:?}");
                        assert_eq!(non_admin.task_path, created.task_path);
                        assert_eq!(
                            disable_auto_mount(&test_id).unwrap_err().code,
                            "ACCESS_DENIED"
                        );
                    }));
                    RevertToSelf().unwrap();
                    if let Err(p) = res {
                        std::panic::resume_unwind(p);
                    }
                })
                .join()
                .unwrap();
        });

        // 幂等更新验证
        let reg_dir_v2 = temp.path().join("reg-v2");
        std::fs::create_dir_all(&reg_dir_v2).unwrap();
        let updated = register_for_record(&rec, &reg_dir_v2, &exe).unwrap();
        assert!(updated.enabled);
        assert_eq!(
            updated.registry.as_deref(),
            Some(local(&reg_dir_v2).unwrap().as_path())
        );

        let disabled = disable_auto_mount(&test_id).unwrap();
        assert!(!disabled.enabled);
        assert!(!auto_mount_status(&test_id).unwrap().enabled);
        // 再次禁用保持幂等
        assert!(!disable_auto_mount(&test_id).unwrap().enabled);
    }
}
