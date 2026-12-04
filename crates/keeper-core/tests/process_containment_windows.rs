//! P2 强制验收测试（Windows）：
//! 子测试进程作为宿主，经创建时 Job Object 同时拉起：
//! 1. 会继续派生孙进程的测试目标（模拟 Chrome 进程树）；
//! 2. 监听回环 TCP 端口的 `mihomo` 替身进程（同时验证 `StdioMode::Piped` 不泄漏 Job 句柄、
//!    `process_ids()` 包含孙进程、`loopback_listener_ports()` 精确探测监听端口）。
//!
//! 随后外部测试用 Win32 `TerminateProcess` **直接强杀宿主进程**（跳过任何 Rust `Drop` 清理），
//! 断言测试目标、其孙进程以及 `mihomo` 替身在内核 `KILL_ON_JOB_CLOSE` 驱动下全部自动退出。

#![cfg(windows)]

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use keeper_core::process::{launch, LaunchRequest, StdioMode};
use windows::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, STILL_ACTIVE};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_TERMINATE,
};

const ROLE_ENV: &str = "KEEPER_P2_CONTAINMENT_ROLE";
const STATE_DIR_ENV: &str = "KEEPER_P2_CONTAINMENT_DIR";

fn write_atomic(path: &Path, content: &str) {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content).expect("write temp state file");
    std::fs::rename(&tmp, path).expect("rename state file");
}

fn wait_for_file(path: &Path, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(content) = std::fs::read_to_string(path) {
            if !content.trim().is_empty() {
                return content;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("等待文件超时：{}", path.display());
}

fn pid_is_alive(pid: u32) -> bool {
    unsafe {
        let handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) if h != INVALID_HANDLE_VALUE && !h.is_invalid() => h,
            _ => return false,
        };
        let mut code = 0u32;
        let alive = GetExitCodeProcess(handle, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32;
        let _ = CloseHandle(handle);
        alive
    }
}

fn hard_kill_pid(pid: u32) {
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, false, pid).expect("打开宿主进程句柄失败");
        TerminateProcess(handle, 99).expect("强杀宿主进程失败");
        let _ = CloseHandle(handle);
    }
}

fn wait_until_dead(pid: u32, label: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !pid_is_alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    panic!("强杀宿主后 {label} (PID {pid}) 仍未退出！");
}

fn run_role(role: &str, dir: &Path) {
    let self_exe = std::env::current_exe().expect("current_exe");
    match role {
        "grandchild" => {
            write_atomic(&dir.join("grandchild.pid"), &std::process::id().to_string());
            // 持续存活，仅在被 Job 终止时退出。
            loop {
                std::thread::sleep(Duration::from_secs(60));
            }
        }
        "target" => {
            // 立即派生一个孙进程（模拟 Chrome 拉起 renderer/gpu/crashpad 孙进程）。
            let mut grandchild = Command::new(&self_exe)
                .args(["--exact", "containment_role_entry", "--nocapture"])
                .env(ROLE_ENV, "grandchild")
                .env(STATE_DIR_ENV, dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn grandchild");
            write_atomic(&dir.join("target.pid"), &std::process::id().to_string());
            let _ = grandchild.wait();
        }
        "mihomo_standin" => {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let port = listener.local_addr().unwrap().port();
            println!("mihomo-standin ready port={port}");
            let _ = std::io::stdout().flush();
            write_atomic(
                &dir.join("mihomo.info"),
                &format!("{}\n{}", std::process::id(), port),
            );
            // 保持监听存活直至宿主死亡触发 KILL_ON_JOB_CLOSE。
            let _keep_listener = listener;
            loop {
                std::thread::sleep(Duration::from_secs(60));
            }
        }
        "host" => {
            // 1) 创建时 Job #1：拉起带孙进程的测试目标
            let target_job = launch(LaunchRequest {
                program: &self_exe,
                arguments: vec![
                    OsString::from("--exact"),
                    OsString::from("containment_role_entry"),
                    OsString::from("--nocapture"),
                ],
                working_directory: None,
                environment: vec![
                    (ROLE_ENV.into(), "target".into()),
                    (STATE_DIR_ENV.into(), dir.to_string_lossy().into_owned()),
                ],
                hide_window: true,
                stdio: StdioMode::Null,
            })
            .expect("host launch target job");

            // 2) 创建时 Job #2：拉起 mihomo 替身（启用 StdioMode::Piped 验证仅继承管道、绝不泄漏 Job 句柄）
            let mut mihomo_job = launch(LaunchRequest {
                program: &self_exe,
                arguments: vec![
                    OsString::from("--exact"),
                    OsString::from("containment_role_entry"),
                    OsString::from("--nocapture"),
                ],
                working_directory: None,
                environment: vec![
                    (ROLE_ENV.into(), "mihomo_standin".into()),
                    (STATE_DIR_ENV.into(), dir.to_string_lossy().into_owned()),
                ],
                hide_window: true,
                stdio: StdioMode::Piped,
            })
            .expect("host launch mihomo job");

            let stdout = mihomo_job.take_stdout().expect("mihomo stdout pipe");
            let mut reader = BufReader::new(stdout);
            let mut saw_ready = false;
            for _ in 0..20 {
                let mut line = String::new();
                if reader.read_line(&mut line).expect("read mihomo line") == 0 {
                    break;
                }
                if line.contains("mihomo-standin ready") {
                    saw_ready = true;
                    break;
                }
            }
            assert!(saw_ready, "未收到 mihomo 替身管道输出");

            let target_pid: u32 = wait_for_file(&dir.join("target.pid"), Duration::from_secs(5))
                .trim()
                .parse()
                .unwrap();
            let grandchild_pid: u32 =
                wait_for_file(&dir.join("grandchild.pid"), Duration::from_secs(5))
                    .trim()
                    .parse()
                    .unwrap();
            let mihomo_info = wait_for_file(&dir.join("mihomo.info"), Duration::from_secs(5));
            let mut lines = mihomo_info.lines();
            let mihomo_pid: u32 = lines.next().unwrap().trim().parse().unwrap();
            let mihomo_port: u16 = lines.next().unwrap().trim().parse().unwrap();

            assert_eq!(target_job.pid(), target_pid);
            assert_eq!(mihomo_job.pid(), mihomo_pid);

            // 验证 Job 成员枚举包含目标进程与孙进程
            let target_pids = target_job.process_ids().expect("query target job pids");
            assert!(
                target_pids.contains(&target_pid) && target_pids.contains(&grandchild_pid),
                "target job 成员应同时包含子进程 {target_pid} 与孙进程 {grandchild_pid}，实际：{target_pids:?}"
            );

            // 验证 mihomo Job 的回环端口探测能发现其监听端口
            let mihomo_ports = mihomo_job.loopback_listener_ports();
            assert!(
                mihomo_ports.contains(&mihomo_port),
                "应探测到 mihomo 监听端口 {mihomo_port}，实际：{mihomo_ports:?}"
            );

            // 通知外层测试：所有进程均已就绪并处于 Job 内，等待被强杀。
            let ready_payload = format!(
                "{}\n{}\n{}\n{}",
                std::process::id(),
                target_pid,
                grandchild_pid,
                mihomo_pid
            );
            write_atomic(&dir.join("host.ready"), &ready_payload);

            // 持续持有两个 Job 对象直至被外层 TerminateProcess 强杀。
            let _hold = (target_job, mihomo_job, reader);
            loop {
                std::thread::sleep(Duration::from_secs(60));
            }
        }
        other => panic!("unknown role: {other}"),
    }
}

/// 子进程角色入口：普通 `cargo test` 跑过时环境变量未设置，立即无副作用返回。
#[test]
fn containment_role_entry() {
    let Ok(role) = std::env::var(ROLE_ENV) else {
        return;
    };
    let dir = PathBuf::from(std::env::var(STATE_DIR_ENV).expect("missing state dir"));
    run_role(&role, &dir);
}

#[test]
fn hard_killing_host_reclaims_grandchildren_and_mihomo_standin() {
    // 防止在子角色进程中递归触发外层用例。
    if std::env::var_os(ROLE_ENV).is_some() {
        return;
    }

    let dir = std::env::temp_dir().join(format!("keeper-p2-hardkill-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();

    let self_exe = std::env::current_exe().expect("current_exe");
    let mut host = Command::new(&self_exe)
        .args(["--exact", "containment_role_entry", "--nocapture"])
        .env(ROLE_ENV, "host")
        .env(STATE_DIR_ENV, &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn host process");

    let ready = wait_for_file(&dir.join("host.ready"), Duration::from_secs(15));
    let pids: Vec<u32> = ready
        .lines()
        .map(|l| l.trim().parse::<u32>().expect("valid pid"))
        .collect();
    assert_eq!(pids.len(), 4);
    let [host_pid, target_pid, grandchild_pid, mihomo_pid] = [pids[0], pids[1], pids[2], pids[3]];
    assert_eq!(host_pid, host.id());

    // 强杀前四者均确认存活。
    assert!(pid_is_alive(host_pid), "宿主进程应存活");
    assert!(pid_is_alive(target_pid), "目标子进程应存活");
    assert!(pid_is_alive(grandchild_pid), "孙进程应存活");
    assert!(pid_is_alive(mihomo_pid), "mihomo 替身应存活");

    // 模拟宿主进程崩溃/被任务管理器强杀：直接调用 TerminateProcess，不运行任何 Drop。
    hard_kill_pid(host_pid);
    let _ = host.wait();

    // 验收：宿主、目标子进程、孙进程、mihomo 替身必须全部自动退出。
    wait_until_dead(host_pid, "宿主进程", Duration::from_secs(5));
    wait_until_dead(target_pid, "目标子进程", Duration::from_secs(5));
    wait_until_dead(grandchild_pid, "孙进程", Duration::from_secs(5));
    wait_until_dead(mihomo_pid, "mihomo 替身", Duration::from_secs(5));

    let _ = std::fs::remove_dir_all(&dir);
}
