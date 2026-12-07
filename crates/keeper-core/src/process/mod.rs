//! 通用进程树纳管器（Windows 创建时 Job Object / POSIX PGID）。
//!
//! 约束（对齐 `docs/SINGLE_PROCESS_ARCHITECTURE.md` §2.4）：
//! - **Windows**：为每个托管子进程（`mihomo`、Chrome 等）创建独立 Job Object，先武装
//!   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`，再通过 `PROC_THREAD_ATTRIBUTE_JOB_LIST` 在进程创建时
//!   原子纳管并调用 `IsProcessInJob` 验证（任一步失败立即 `TerminateProcess` fail-closed）；
//!   宿主独持 Job 句柄，强杀宿主后内核自动终止整棵进程树（含孙进程）。
//! - **macOS / Linux**：使用独立进程组（`process_group(0)`），**诚实边界**：仅承诺宿主有序退出
//!   时按 `-pgid` 回收进程树，不宣称在宿主被 `SIGKILL` 后仍具备内核级自动收树能力。
//! - **严禁按进程名强杀**：只按句柄 / Job / PGID 操作，绝不误杀用户自己的 Chrome 或 Clash Verge。

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

use std::ffi::OsString;
use std::fs::File;
use std::path::Path;
use std::time::Duration;

use crate::error::CoreError;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProcessError {
    #[error("创建 Job Object 失败：{0}")]
    CreateJob(String),
    #[error("武装 KILL_ON_JOB_CLOSE 失败：{0}")]
    ArmJob(String),
    #[error("准备进程属性列表失败：{0}")]
    AttributeList(String),
    #[error("创建标准流管道失败：{0}")]
    CreatePipe(String),
    #[error("创建子进程失败：{0}")]
    CreateProcess(String),
    #[error("创建出的子进程不在 Job 纳管范围内")]
    NotContained,
    #[error("查询 Job 进程成员失败：{0}")]
    QueryJob(String),
}

impl From<ProcessError> for CoreError {
    fn from(error: ProcessError) -> Self {
        CoreError::internal(error.to_string())
    }
}

/// 子进程标准输出/错误流配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StdioMode {
    /// 不继承父进程句柄（适用于 Chrome 等无需读取日志的进程）。
    #[default]
    Null,
    /// 为 stdout 与 stderr 创建匿名管道（Windows 上通过 `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`
    /// 严格仅继承这两枚写端句柄，绝不泄漏 Job 句柄）。
    Piped,
}

/// 进程树纳管启动参数。
#[derive(Debug, Clone)]
pub struct LaunchRequest<'a> {
    pub program: &'a Path,
    pub arguments: Vec<OsString>,
    pub working_directory: Option<&'a Path>,
    pub environment: Vec<(String, String)>,
    pub hide_window: bool,
    pub stdio: StdioMode,
}

impl<'a> LaunchRequest<'a> {
    pub fn new(program: &'a Path) -> Self {
        Self {
            program,
            arguments: Vec::new(),
            working_directory: None,
            environment: Vec::new(),
            hide_window: true,
            stdio: StdioMode::Null,
        }
    }
}

/// 受进程树纳管的子进程句柄。
///
/// - Windows：`Drop` 时先关进程句柄，最后关独持的 Job 句柄以触发 `KILL_ON_JOB_CLOSE`。
/// - Unix：`Drop` 时向整个进程组发终止信号并回收子进程。
pub struct ManagedProcess {
    #[cfg(windows)]
    inner: windows::JobProcess,
    #[cfg(unix)]
    inner: unix::GroupProcess,
}

impl std::fmt::Debug for ManagedProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedProcess")
            .field("pid", &self.pid())
            .field("generation_id", &self.generation_id())
            .finish()
    }
}

impl ManagedProcess {
    pub fn pid(&self) -> u32 {
        self.inner.pid()
    }

    pub fn generation_id(&self) -> i64 {
        self.inner.generation_id()
    }

    /// 进程是否仍在运行（仅按句柄/子进程状态判断，不看进程名）。
    pub fn is_running(&self) -> bool {
        self.inner.is_running()
    }

    /// 若主进程已退出，返回其退出码。
    pub fn try_exit_code(&self) -> Option<u32> {
        self.inner.try_exit_code()
    }

    /// 取出 `StdioMode::Piped` 模式下捕获的 stdout 读端（最多取一次）。
    pub fn take_stdout(&mut self) -> Option<File> {
        self.inner.take_stdout()
    }

    /// 取出 `StdioMode::Piped` 模式下捕获的 stderr 读端（最多取一次）。
    pub fn take_stderr(&mut self) -> Option<File> {
        self.inner.take_stderr()
    }

    /// 枚举当前仍处于本纳管容器中的全部进程 PID。
    ///
    /// Windows 通过 `QueryInformationJobObject(JobObjectBasicProcessIdList)` 返回权威成员集合（含孙进程）；
    /// Unix 仅在主进程仍存活时返回 `[pid]`。
    pub fn process_ids(&self) -> Result<Vec<u32>, ProcessError> {
        self.inner.process_ids()
    }

    /// 检查整个受管进程树是否已完全清空（零残留）。
    ///
    /// - Windows：通过 Job Object 成员列表核验计数为 0（含所有孙进程）；
    /// - Unix：先 `try_wait()` 回收组长，再以 `kill(-pgid, 0) == ESRCH` 核验整个进程组清空。
    pub fn is_tree_empty(&self) -> Result<bool, ProcessError> {
        self.inner.is_tree_empty()
    }

    /// 探测本纳管容器内全部进程正在监听的 `127.0.0.1` TCP 端口（去重排序）。
    ///
    /// Windows 通过 `GetExtendedTcpTable(TCP_TABLE_OWNER_PID_LISTENER)` 精确匹配；
    /// Unix 返回空列表（Unix 下 Chrome 通过 `DevToolsActivePort` 发现）。
    pub fn loopback_listener_ports(&self) -> Vec<u16> {
        self.inner.loopback_listener_ports()
    }

    /// 主动终止整个进程树并等待所有受管进程退出，返回是否在超时前确认归零。
    pub fn terminate_and_wait(&mut self, timeout: Duration) -> bool {
        self.inner.terminate_and_wait(timeout)
    }

    /// 释放并触发进程树回收（Windows 关闭 Job 触发 `KILL_ON_JOB_CLOSE`；Unix 终止整个 PGID）。
    pub fn reclaim(self) {
        drop(self);
    }
}

/// 在独立进程树容器中启动子进程（fail-closed）。
pub fn launch(request: LaunchRequest<'_>) -> Result<ManagedProcess, ProcessError> {
    #[cfg(windows)]
    {
        Ok(ManagedProcess {
            inner: windows::launch(request)?,
        })
    }
    #[cfg(unix)]
    {
        Ok(ManagedProcess {
            inner: unix::launch(request)?,
        })
    }
}

/// 查询指定 PID 在 `127.0.0.1` 上监听的 TCP 端口（去重升序）。
pub fn query_loopback_listener_ports(pid: u32) -> Vec<u16> {
    #[cfg(windows)]
    {
        windows::query_loopback_listener_ports_for_pids(&[pid])
    }
    #[cfg(unix)]
    {
        let _ = pid;
        Vec::new()
    }
}

#[cfg(windows)]
pub use windows::{build_command_line, build_environment_block};
