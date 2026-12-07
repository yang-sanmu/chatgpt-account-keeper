//! Windows 创建时 Job Object 进程树纳管、Job 成员枚举与回环监听端口探测。
//!
//! 关键不变量：
//! 1. `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 必须在任何进程加入前武装；
//! 2. 通过 `PROC_THREAD_ATTRIBUTE_JOB_LIST` 在 `CreateProcessW` 创建瞬间纳管（零竞态窗口），
//!    并立即 `IsProcessInJob` 核验，失败时 `TerminateProcess` fail-closed；
//! 3. 宿主独持 Job 句柄：即使启用 `StdioMode::Piped`，也通过 `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`
//!    严格限定子进程仅继承 stdout/stderr 写端，绝不泄漏 Job 句柄；
//! 4. 严禁按进程名查杀。

use std::collections::BTreeSet;
use std::ffi::{c_void, OsStr, OsString};
use std::fs::File;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, SetHandleInformation, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA, HANDLE,
    HANDLE_FLAG_INHERIT, STILL_ACTIVE, WAIT_TIMEOUT,
};
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows::Win32::Networking::WinSock::AF_INET;
use windows::Win32::System::JobObjects::{
    CreateJobObjectW, IsProcessInJob, JobObjectBasicProcessIdList,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_CREATION_FLAGS,
    PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
    STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

use super::{LaunchRequest, ProcessError, StdioMode};

static GENERATION: AtomicI64 = AtomicI64::new(0);

#[derive(Debug)]
pub(super) struct JobProcess {
    pid: u32,
    generation_id: i64,
    job: HANDLE,
    process: HANDLE,
    stdout: Option<File>,
    stderr: Option<File>,
}

// `HANDLE` 是裸指针包装，所有权完整属于 `JobProcess`，跨线程转移安全。
unsafe impl Send for JobProcess {}
unsafe impl Sync for JobProcess {}

impl JobProcess {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn generation_id(&self) -> i64 {
        self.generation_id
    }

    pub fn is_running(&self) -> bool {
        if self.process.is_invalid() {
            return false;
        }
        unsafe { WaitForSingleObject(self.process, 0) == WAIT_TIMEOUT }
    }

    pub fn try_exit_code(&self) -> Option<u32> {
        if self.process.is_invalid() {
            return None;
        }
        let mut code = 0u32;
        let ok = unsafe { GetExitCodeProcess(self.process, &mut code).is_ok() };
        if ok && code != STILL_ACTIVE.0 as u32 {
            Some(code)
        } else {
            None
        }
    }

    pub fn take_stdout(&mut self) -> Option<File> {
        self.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<File> {
        self.stderr.take()
    }

    pub fn process_ids(&self) -> Result<Vec<u32>, ProcessError> {
        if self.job.is_invalid() {
            return Ok(Vec::new());
        }
        query_job_process_ids(self.job)
    }

    pub fn is_tree_empty(&self) -> Result<bool, ProcessError> {
        Ok(self.process_ids()?.is_empty())
    }

    pub fn loopback_listener_ports(&self) -> Vec<u16> {
        let Ok(pids) = self.process_ids() else {
            return Vec::new();
        };
        if pids.is_empty() {
            return Vec::new();
        }
        query_loopback_listener_ports_for_pids(&pids)
    }

    pub fn terminate_and_wait(&mut self, timeout: Duration) -> bool {
        if self.job.is_invalid() {
            return true;
        }
        unsafe {
            let _ = TerminateJobObject(self.job, 1);
        }
        let deadline = Instant::now() + timeout;
        let empty = loop {
            match self.process_ids() {
                Ok(pids) if pids.is_empty() => break true,
                Ok(_) | Err(_) => {
                    if Instant::now() >= deadline {
                        break false;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        };
        if empty {
            // 仅在确认 Job 成员归零后才关闭句柄；超时或查询失败时保留 Job 句柄供后续 close_failed 复检。
            self.close_handles();
        }
        empty
    }

    fn close_handles(&mut self) {
        self.stdout.take();
        self.stderr.take();
        unsafe {
            if !self.process.is_invalid() {
                let _ = CloseHandle(self.process);
                self.process = HANDLE::default();
            }
            if !self.job.is_invalid() {
                let _ = CloseHandle(self.job);
                self.job = HANDLE::default();
            }
        }
    }
}

impl Drop for JobProcess {
    fn drop(&mut self) {
        self.close_handles();
    }
}

fn last_error() -> String {
    windows::core::Error::from_thread().message()
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

/// 创建一个已武装 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的 Job Object。
fn create_kill_on_close_job() -> Result<HANDLE, ProcessError> {
    let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }
        .map_err(|error| ProcessError::CreateJob(error.message()))?;
    if job.is_invalid() {
        return Err(ProcessError::CreateJob(last_error()));
    }

    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let result = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if let Err(error) = result {
        unsafe {
            let _ = CloseHandle(job);
        }
        return Err(ProcessError::ArmJob(error.message()));
    }
    Ok(job)
}

/// 按 Windows `CommandLineToArgvW` 规则拼接命令行。
pub fn build_command_line(program: &Path, arguments: &[OsString]) -> OsString {
    let mut result = OsString::new();
    append_argument(&mut result, program.as_os_str());
    for argument in arguments {
        result.push(" ");
        append_argument(&mut result, argument);
    }
    result
}

fn append_argument(target: &mut OsString, value: &OsStr) {
    let text = value.to_string_lossy();
    if !text.is_empty() && !text.contains([' ', '\t', '"', '\n', '\u{b}']) {
        target.push(value);
        return;
    }

    let mut quoted = String::from("\"");
    let characters: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < characters.len() {
        let mut backslashes = 0;
        while index < characters.len() && characters[index] == '\\' {
            backslashes += 1;
            index += 1;
        }
        if index == characters.len() {
            quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
            break;
        }
        if characters[index] == '"' {
            quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
        } else {
            quoted.extend(std::iter::repeat_n('\\', backslashes));
        }
        quoted.push(characters[index]);
        index += 1;
    }
    quoted.push('"');
    target.push(OsString::from(quoted));
}

/// 构造 Unicode 环境块：`NAME=VALUE\0...\0\0`（继承当前环境并应用显式覆盖）。
pub fn build_environment_block(overrides: &[(String, String)]) -> Vec<u16> {
    // Windows 环境变量名大小写不敏感，按大写去重避免 PATH/Path 冲突覆盖。
    let mut merged: std::collections::BTreeMap<String, (String, String)> = std::env::vars()
        .map(|(k, v)| (k.to_ascii_uppercase(), (k, v)))
        .collect();
    for (key, value) in overrides {
        merged.insert(key.to_ascii_uppercase(), (key.clone(), value.clone()));
    }

    let mut block: Vec<u16> = Vec::new();
    for (key, value) in merged.values() {
        block.extend(OsString::from(format!("{key}={value}")).encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }

    fn into_raw(self) -> HANDLE {
        let h = self.0;
        std::mem::forget(self);
        h
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn create_inheritable_output_pipe() -> Result<(OwnedHandle, OwnedHandle), ProcessError> {
    let mut read_handle = HANDLE::default();
    let mut write_handle = HANDLE::default();
    unsafe {
        CreatePipe(&mut read_handle, &mut write_handle, None, 0)
            .map_err(|error| ProcessError::CreatePipe(error.message()))?;
    }
    let read = OwnedHandle(read_handle);
    let write = OwnedHandle(write_handle);
    // 仅允许子进程继承写端，父进程读端不可继承。
    unsafe {
        SetHandleInformation(write.raw(), HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT)
            .map_err(|error| ProcessError::CreatePipe(error.message()))?;
    }
    Ok((read, write))
}

pub(super) fn launch(request: LaunchRequest<'_>) -> Result<JobProcess, ProcessError> {
    let job = OwnedHandle(create_kill_on_close_job()?);

    let piped = match request.stdio {
        StdioMode::Null => None,
        StdioMode::Piped => {
            let (out_r, out_w) = create_inheritable_output_pipe()?;
            let (err_r, err_w) = create_inheritable_output_pipe()?;
            Some((out_r, out_w, err_r, err_w))
        }
    };

    let attr_count: u32 = if piped.is_some() { 2 } else { 1 };
    let mut attr_size = 0usize;
    unsafe {
        let _ = InitializeProcThreadAttributeList(None, attr_count, None, &mut attr_size);
    }
    if attr_size == 0 {
        return Err(ProcessError::AttributeList(last_error()));
    }

    let mut attr_buffer = vec![0u8; attr_size];
    let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(attr_buffer.as_mut_ptr() as *mut c_void);
    unsafe {
        InitializeProcThreadAttributeList(Some(attr_list), attr_count, None, &mut attr_size)
            .map_err(|error| ProcessError::AttributeList(error.message()))?;
    }

    struct AttrListGuard(LPPROC_THREAD_ATTRIBUTE_LIST);
    impl Drop for AttrListGuard {
        fn drop(&mut self) {
            unsafe { DeleteProcThreadAttributeList(self.0) };
        }
    }
    let _attr_guard = AttrListGuard(attr_list);

    // 下列栈变量存储指针给 UpdateProcThreadAttribute 引用，必须活过 CreateProcessW。
    let job_handle_storage = job.raw();
    unsafe {
        UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
            Some(&job_handle_storage as *const HANDLE as *const c_void),
            std::mem::size_of::<HANDLE>(),
            None,
            None,
        )
        .map_err(|error| ProcessError::AttributeList(error.message()))?;
    }

    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    startup.lpAttributeList = attr_list;

    let mut inherited_handles = [HANDLE::default(); 2];
    let inherit_handles = if let Some((_, ref out_w, _, ref err_w)) = piped {
        inherited_handles[0] = out_w.raw();
        inherited_handles[1] = err_w.raw();
        unsafe {
            UpdateProcThreadAttribute(
                attr_list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(inherited_handles.as_ptr() as *const c_void),
                std::mem::size_of::<[HANDLE; 2]>(),
                None,
                None,
            )
            .map_err(|error| ProcessError::AttributeList(error.message()))?;
        }
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdOutput = out_w.raw();
        startup.StartupInfo.hStdError = err_w.raw();
        true
    } else {
        false
    };

    let mut command_line = wide(&build_command_line(request.program, &request.arguments));
    let mut environment_block = build_environment_block(&request.environment);
    let working_directory = request.working_directory.map(|path| wide(path.as_os_str()));

    let mut flags: PROCESS_CREATION_FLAGS =
        EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT;
    if request.hide_window {
        flags |= CREATE_NO_WINDOW;
    }

    let mut info = PROCESS_INFORMATION::default();
    let created = unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            inherit_handles,
            flags,
            Some(environment_block.as_mut_ptr() as *mut c_void),
            working_directory
                .as_ref()
                .map(|path| PCWSTR(path.as_ptr()))
                .unwrap_or(PCWSTR::null()),
            &startup.StartupInfo as *const _ as *const _,
            &mut info,
        )
    };

    // 无论成功或失败，先丢弃子进程写端，避免父进程持有写端导致读端无法 EOF。
    let (stdout, stderr) = match piped {
        Some((out_r, out_w, err_r, err_w)) => {
            drop(out_w);
            drop(err_w);
            let out_file = unsafe { File::from_raw_handle(out_r.into_raw().0) };
            let err_file = unsafe { File::from_raw_handle(err_r.into_raw().0) };
            (Some(out_file), Some(err_file))
        }
        None => (None, None),
    };

    if let Err(error) = created {
        return Err(ProcessError::CreateProcess(error.message()));
    }

    let process = OwnedHandle(info.hProcess);
    if !info.hThread.is_invalid() {
        unsafe {
            let _ = CloseHandle(info.hThread);
        }
    }

    // Fail-closed 验证：绝不交出未被证明处于 Job 纳管内的进程。
    let mut in_job = windows::core::BOOL(0);
    let verified = unsafe { IsProcessInJob(process.raw(), Some(job.raw()), &mut in_job) };
    if verified.is_err() || !in_job.as_bool() {
        unsafe {
            let _ = TerminateProcess(process.raw(), 1);
        }
        return Err(ProcessError::NotContained);
    }

    Ok(JobProcess {
        pid: info.dwProcessId,
        generation_id: GENERATION.fetch_add(1, Ordering::Relaxed) + 1,
        job: job.into_raw(),
        process: process.into_raw(),
        stdout,
        stderr,
    })
}

/// 通过 `QueryInformationJobObject(JobObjectBasicProcessIdList)` 枚举 Job 内所有进程 PID。
fn query_job_process_ids(job: HANDLE) -> Result<Vec<u32>, ProcessError> {
    let mut capacity: usize = 64;
    loop {
        // JOBOBJECT_BASIC_PROCESS_ID_LIST: 两个 u32（共 8 字节）后接 usize[]。
        let header_words = 8 / std::mem::size_of::<usize>();
        let mut buffer = vec![0usize; header_words + capacity];
        let byte_len = (buffer.len() * std::mem::size_of::<usize>()) as u32;
        let result = unsafe {
            QueryInformationJobObject(
                Some(job),
                JobObjectBasicProcessIdList,
                buffer.as_mut_ptr() as *mut c_void,
                byte_len,
                None,
            )
        };
        if let Err(error) = result {
            let code = error.code().0 as u32 & 0xFFFF;
            if code == ERROR_INSUFFICIENT_BUFFER.0 || code == ERROR_MORE_DATA.0 {
                capacity *= 4;
                if capacity > 65_536 {
                    return Err(ProcessError::QueryJob("Job 进程列表超过上限".into()));
                }
                continue;
            }
            return Err(ProcessError::QueryJob(error.message()));
        }

        let header_ptr = buffer.as_ptr() as *const u32;
        let assigned = unsafe { *header_ptr } as usize;
        let returned = unsafe { *header_ptr.add(1) } as usize;
        if assigned > returned {
            capacity = (capacity * 4).max(assigned + 16);
            if capacity > 65_536 {
                return Err(ProcessError::QueryJob("Job 进程列表超过上限".into()));
            }
            continue;
        }

        let mut pids = Vec::with_capacity(returned);
        for &raw_pid in &buffer[header_words..header_words + returned] {
            if let Ok(pid) = u32::try_from(raw_pid) {
                pids.push(pid);
            }
        }
        return Ok(pids);
    }
}

/// 通过 `GetExtendedTcpTable(TCP_TABLE_OWNER_PID_LISTENER)` 探测指定 PID 集合监听的 `127.0.0.1` 端口。
pub(super) fn query_loopback_listener_ports_for_pids(pids: &[u32]) -> Vec<u16> {
    if pids.is_empty() {
        return Vec::new();
    }
    let loopback_addr = u32::from_ne_bytes([127, 0, 0, 1]);
    let mut size = 0u32;
    let first = unsafe {
        GetExtendedTcpTable(
            None,
            &mut size,
            false,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    if first != ERROR_INSUFFICIENT_BUFFER.0 || size < 4 {
        return Vec::new();
    }

    let words = (size as usize).div_ceil(4);
    let mut buffer = vec![0u32; words];
    let second = unsafe {
        GetExtendedTcpTable(
            Some(buffer.as_mut_ptr() as *mut c_void),
            &mut size,
            false,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    if second != 0 {
        return Vec::new();
    }

    let count = buffer[0] as usize;
    let mut ports = BTreeSet::new();
    // MIB_TCPTABLE_OWNER_PID: 1 个 count + count 条 6-DWORD 行
    // [dwState, dwLocalAddr, dwLocalPort, dwRemoteAddr, dwRemotePort, dwOwningPid]
    for i in 0..count {
        let base = 1 + i * 6;
        if base + 5 >= buffer.len() {
            break;
        }
        let local_addr = buffer[base + 1];
        let local_port = buffer[base + 2];
        let owning_pid = buffer[base + 5];
        if local_addr == loopback_addr && pids.contains(&owning_pid) {
            let port = u16::from_be((local_port & 0xFFFF) as u16);
            if port > 0 {
                ports.insert(port);
            }
        }
    }
    ports.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(program: &str, args: &[&str]) -> String {
        let owned: Vec<OsString> = args.iter().map(OsString::from).collect();
        build_command_line(Path::new(program), &owned)
            .to_string_lossy()
            .to_string()
    }

    #[test]
    fn command_line_quoting_matches_windows_argv_rules() {
        assert_eq!(line("mihomo.exe", &["-v"]), "mihomo.exe -v");
        assert_eq!(
            line(r"C:\Program Files\mihomo.exe", &[r"C:\My Data\config.yaml"]),
            r#""C:\Program Files\mihomo.exe" "C:\My Data\config.yaml""#
        );
        assert_eq!(
            line("a.exe", &[r"C:\My Data\", r#"say "hi""#, ""]),
            r#"a.exe "C:\My Data\\" "say \"hi\"" """#
        );
    }

    #[test]
    fn environment_block_inherits_and_applies_case_insensitive_overrides() {
        let block = build_environment_block(&[("KEEPER_P2_ENV_TEST".into(), "ok".into())]);
        assert!(block.len() >= 2);
        assert_eq!(block[block.len() - 1], 0);
        assert_eq!(block[block.len() - 2], 0);
        let text = String::from_utf16_lossy(&block);
        assert!(text.contains("KEEPER_P2_ENV_TEST=ok"));
    }

    #[test]
    fn missing_executable_fails_closed() {
        let err = launch(LaunchRequest::new(Path::new(
            r"C:\definitely\missing\keeper-p2-binary.exe",
        )))
        .unwrap_err();
        assert!(matches!(err, ProcessError::CreateProcess(_)), "{err:?}");
    }
}
