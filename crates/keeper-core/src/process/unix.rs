//! Unix（macOS / Linux）进程组（PGID）纳管。
//!
//! **诚实边界**：与 Windows Job Object 不同，POSIX 进程组不具备宿主被 `SIGKILL` 强杀后的内核级
//! 自动收树能力，这里仅承诺宿主有序退出时向 `-pgid` 发送 `SIGTERM` -> `SIGKILL` 回收整棵进程树。

use std::fs::File;
use std::os::fd::{FromRawFd, IntoRawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::{LaunchRequest, ProcessError, StdioMode};

static GENERATION: AtomicI64 = AtomicI64::new(0);

pub(super) struct GroupProcess {
    pid: u32,
    generation_id: i64,
    child: Mutex<Child>,
    stdout: Option<File>,
    stderr: Option<File>,
}

impl GroupProcess {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn generation_id(&self) -> i64 {
        self.generation_id
    }

    pub fn is_running(&self) -> bool {
        let Ok(mut child) = self.child.lock() else {
            return false;
        };
        matches!(child.try_wait(), Ok(None))
    }

    pub fn try_exit_code(&self) -> Option<u32> {
        let Ok(mut child) = self.child.lock() else {
            return None;
        };
        match child.try_wait() {
            Ok(Some(status)) => Some(status.code().unwrap_or(1) as u32),
            _ => None,
        }
    }

    pub fn take_stdout(&mut self) -> Option<File> {
        self.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<File> {
        self.stderr.take()
    }

    pub fn process_ids(&self) -> Result<Vec<u32>, ProcessError> {
        if self.is_running() {
            Ok(vec![self.pid])
        } else {
            Ok(Vec::new())
        }
    }

    pub fn is_tree_empty(&self) -> Result<bool, ProcessError> {
        let group = self.pid as i32;
        if group <= 0 {
            return Ok(true);
        }
        if let Ok(mut child) = self.child.lock() {
            let _ = child.try_wait();
        }
        Ok(!group_has_members(group))
    }

    pub fn loopback_listener_ports(&self) -> Vec<u16> {
        Vec::new()
    }

    pub fn terminate_and_wait(&mut self, timeout: Duration) -> bool {
        let group = self.pid as i32;
        if group <= 0 {
            return true;
        }
        let Ok(mut child) = self.child.lock() else {
            return false;
        };
        let _ = child.try_wait();
        if !group_has_members(group) {
            return true;
        }

        unsafe {
            libc::kill(-group, libc::SIGTERM);
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let _ = child.try_wait();
            if !group_has_members(group) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
        let kill_deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < kill_deadline {
            let _ = child.try_wait();
            if !group_has_members(group) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.try_wait();
        !group_has_members(group)
    }
}

fn group_has_members(group: i32) -> bool {
    if group <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(-group, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

impl Drop for GroupProcess {
    fn drop(&mut self) {
        let _ = self.terminate_and_wait(Duration::from_secs(2));
    }
}

pub(super) fn launch(request: LaunchRequest<'_>) -> Result<GroupProcess, ProcessError> {
    let mut cmd = Command::new(request.program);
    cmd.args(&request.arguments);
    if let Some(dir) = request.working_directory {
        cmd.current_dir(dir);
    }
    for (key, value) in &request.environment {
        cmd.env(key, value);
    }
    cmd.stdin(Stdio::null());
    match request.stdio {
        StdioMode::Null => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
        StdioMode::Piped => {
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        }
    }
    // 子进程自成进程组，后续 `kill(-pid, ...)` 精确命中整棵进程树。
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|error| ProcessError::CreateProcess(error.to_string()))?;
    let pid = child.id();
    let stdout = child
        .stdout
        .take()
        .map(|s| unsafe { File::from_raw_fd(s.into_raw_fd()) });
    let stderr = child
        .stderr
        .take()
        .map(|s| unsafe { File::from_raw_fd(s.into_raw_fd()) });

    Ok(GroupProcess {
        pid,
        generation_id: GENERATION.fetch_add(1, Ordering::Relaxed) + 1,
        child: Mutex::new(child),
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    #[test]
    fn leader_exiting_early_still_reclaims_grandchild_in_same_pgid() {
        let mut proc = launch(LaunchRequest {
            program: std::path::Path::new("/bin/sh"),
            arguments: vec![
                "-c".into(),
                "sleep 60 </dev/null >/dev/null 2>&1 & echo $!; exit 0".into(),
            ],
            working_directory: None,
            environment: Vec::new(),
            stdio: StdioMode::Piped,
            hide_window: false,
        })
        .expect("launch sh");

        let stdout = proc.take_stdout().expect("piped stdout");
        let mut line = String::new();
        BufReader::new(stdout)
            .read_line(&mut line)
            .expect("read grandchild pid");
        let grandchild_pid: i32 = line.trim().parse().expect("valid grandchild pid");

        // 等待组长进程先退出，而孙进程仍存活在同 PGID 内
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while proc.is_running() && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!proc.is_running(), "group leader should have exited");
        assert_eq!(
            unsafe { libc::kill(grandchild_pid, 0) },
            0,
            "grandchild should still be alive before terminate_and_wait"
        );

        assert!(
            proc.terminate_and_wait(Duration::from_millis(400)),
            "terminate_and_wait should reclaim remaining pgid members"
        );
        let rc = unsafe { libc::kill(grandchild_pid, 0) };
        assert_eq!(rc, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
}
