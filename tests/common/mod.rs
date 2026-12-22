//! 跨平台测试支持代码。
//!
//! 各平台在"命令构造、环境变量、路径期望、信号发送、编辑器脚本"上的
//! 差异集中封装在这里，测试用例本身只调用这些辅助函数。
//!
//! 平台差异一览：
//!
//! - **Unix（Linux / macOS）**：使用 `sleep`、`/bin/echo`、`/bin/sh`、`awk`、
//!   `kill`；Linux 与 macOS 行为一致（macOS 的 `sed -i` 需要额外参数，
//!   因此改用 `awk` 生成新文件再替换）。
//! - **Windows**：没有 `sleep`/`echo`/`sh`，改用 `cmd /c` 配合 `ping`
//!   实现延时与输出；没有 POSIX 信号，中断用 `CTRL_BREAK_EVENT`；强制
//!   终止单个进程用 `taskkill /F /PID`（刻意不带 `/T`，保留其子进程）。
//!
//! 某些语义在某个平台上无法等价表达（例如"忽略 SIGTERM 的进程"、
//! "符号链接"、"Unix 权限位"），这类断言由调用处用 `cfg` 标注并说明
//! 原因，不在本模块中强行模拟。

use std::path::{Path, PathBuf};
use std::time::Duration;

/// 构造"运行若干秒后退出"的命令（命令与参数）。
///
/// Windows 上没有 `sleep`，用 `ping -n N 127.0.0.1` 近似计时。
pub fn sleep_cmd(secs: u32) -> (String, Vec<String>) {
    #[cfg(unix)]
    {
        ("sleep".to_string(), vec![secs.to_string()])
    }
    #[cfg(not(unix))]
    {
        (
            "cmd".to_string(),
            vec![
                "/c".to_string(),
                format!("ping -n {} 127.0.0.1 > nul", secs + 1),
            ],
        )
    }
}

/// 构造"逐行打印文本后继续运行若干秒"的命令。
pub fn echo_sleep_cmd(lines: &[&str], secs: u32) -> (String, Vec<String>) {
    #[cfg(unix)]
    {
        let script = format!("{}; sleep {}", lines.join("; "), secs);
        ("/bin/sh".to_string(), vec!["-c".to_string(), script])
    }
    #[cfg(not(unix))]
    {
        // 调用方传入的是完整命令（"echo line1"），与 Unix 分支的 `; ` 拼接
        // 契约一致：直接用 ` & ` 连接即可，不能再拼一个 echo
        let joined = lines.join(" & ");
        (
            "cmd".to_string(),
            vec![
                "/c".to_string(),
                format!("{} & ping -n {} 127.0.0.1 > nul", joined, secs + 1),
            ],
        )
    }
}

/// 构造"打印若干个参数后退出"的命令。
///
/// Unix 直接使用 `/bin/echo`；Windows 用 `cmd /c echo` 拼接参数。
pub fn echo_args_cmd(args: &[String]) -> (String, Vec<String>) {
    #[cfg(unix)]
    {
        ("/bin/echo".to_string(), args.to_vec())
    }
    #[cfg(not(unix))]
    {
        (
            "cmd".to_string(),
            vec!["/c".to_string(), format!("echo {}", args.join(" "))],
        )
    }
}

/// 构造"打印环境变量后继续运行若干秒"的命令。
///
/// Unix 用 shell 的 `$VAR` 展开，Windows 用 cmd 的 `%VAR%` 展开。
pub fn echo_env_sleep_cmd(vars: &[&str], secs: u32) -> (String, Vec<String>) {
    #[cfg(unix)]
    {
        let joined = vars
            .iter()
            .map(|v| format!("${}", v))
            .collect::<Vec<_>>()
            .join(" ");
        (
            "/bin/sh".to_string(),
            vec!["-c".to_string(), format!("echo \"{joined}\"; sleep {secs}")],
        )
    }
    #[cfg(not(unix))]
    {
        // 注意：Windows 的 `|` 是管道符，这里用空格分隔
        let joined = vars
            .iter()
            .map(|v| format!("%{}%", v))
            .collect::<Vec<_>>()
            .join(" ");
        (
            "cmd".to_string(),
            vec![
                "/c".to_string(),
                format!("echo {joined} & ping -n {} 127.0.0.1 > nul", secs + 1),
            ],
        )
    }
}

/// 构造"用 shell 执行一段脚本"的命令。
pub fn shell_cmd(script: &str) -> (String, Vec<String>) {
    #[cfg(unix)]
    {
        (
            "/bin/sh".to_string(),
            vec!["-c".to_string(), script.to_string()],
        )
    }
    #[cfg(not(unix))]
    {
        (
            "cmd".to_string(),
            vec!["/c".to_string(), script.to_string()],
        )
    }
}

/// 强制终止指定进程，且不连带终止其子进程（用于模拟主进程崩溃）。
#[cfg(unix)]
pub fn force_kill_only(pid: i32) {
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
}

/// 强制终止指定进程，且不连带终止其子进程（用于模拟主进程崩溃）。
///
/// 降级说明：Windows 用不带 `/T` 的 `taskkill`，只终止目标进程本身。
#[cfg(not(unix))]
pub fn force_kill_only(pid: i32) {
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// 构造"在后台启动子进程后继续等待"的命令。
///
/// 用于制造"主进程退出但子孙进程残留"的场景。
pub fn background_child_sleep_cmd(secs: u32) -> (String, Vec<String>) {
    #[cfg(unix)]
    {
        (
            "/bin/sh".to_string(),
            vec!["-c".to_string(), format!("sleep {secs} & wait")],
        )
    }
    #[cfg(not(unix))]
    {
        // `start /b` 在后台启动子进程，父进程继续等待
        (
            "cmd".to_string(),
            vec![
                "/c".to_string(),
                format!(
                    "start /b ping -n {} 127.0.0.1 > nul & ping -n {} 127.0.0.1 > nul",
                    secs + 1,
                    secs + 1
                ),
            ],
        )
    }
}

/// 构造"忽略终止信号继续运行"的命令。
///
/// 仅 Unix 可用：Windows 的控制台事件无法被子进程忽略。
#[cfg(unix)]
pub fn ignore_term_sleep_cmd(secs: u32) -> (String, Vec<String>) {
    (
        "/bin/sh".to_string(),
        vec!["-c".to_string(), format!("trap '' TERM INT; sleep {secs}")],
    )
}

/// 向进程发送中断（等价于 Ctrl-C）。
#[cfg(unix)]
pub fn interrupt(pid: i32) {
    unsafe {
        libc::kill(pid, libc::SIGINT);
    }
}

/// 向进程发送中断（等价于 Ctrl-C）。
///
/// 降级说明：Windows 没有 SIGINT，改用 `CTRL_BREAK_EVENT`。目标必须是
/// 用 `CREATE_NEW_PROCESS_GROUP` 创建的进程组组长（用
/// [`spawn_process_group_leader`] 启动），否则事件静默失败——这里显式
/// 报错，避免测试因等待子进程退出而挂死。
#[cfg(not(unix))]
pub fn interrupt(pid: i32) {
    use windows_sys::Win32::System::Console::{GenerateConsoleCtrlEvent, CTRL_BREAK_EVENT};
    let ok = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid as u32) };
    assert!(ok != 0, "GenerateConsoleCtrlEvent failed for pid {pid}");
}

/// 等待子进程退出，带超时兜底：超时后强制终止并 panic，把挂死变成
/// 明确失败（Windows 控制台信号路径依赖实机行为，超时兜底保证测试
/// 不会永久等待）。
pub fn wait_with_timeout(
    child: &mut std::process::Child,
    timeout: Duration,
) -> std::process::Output {
    use std::io::Read;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().expect("try_wait failed") {
            // 排空 stdout（piped 场景下调用方需要读取管道内容）
            let mut stdout = Vec::new();
            if let Some(mut handle) = child.stdout.take() {
                let _ = handle.read_to_end(&mut stdout);
            }
            return std::process::Output {
                status,
                stdout,
                stderr: Vec::new(),
            };
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            panic!("child did not exit within {:?}; killed", timeout);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// 以进程组组长方式启动命令（Windows 上附加 `CREATE_NEW_PROCESS_GROUP`，
/// 使 `GenerateConsoleCtrlEvent` 能命中该进程；Unix 上原样启动）。
///
/// 用于需要接收控制台中断事件的 srvctl 子进程（`logs -f`、`run`）。
pub fn spawn_process_group_leader(cmd: &mut std::process::Command) -> std::process::Child {
    #[cfg(not(unix))]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x00000200); // CREATE_NEW_PROCESS_GROUP
    }
    cmd.spawn().expect("spawn process group leader")
}

/// 写入一个可执行的编辑器脚本，返回脚本路径。
///
/// `name` 不含扩展名：Unix 写 `sh` 脚本（`chmod 755`），Windows 写 `.cmd`
/// 脚本；脚本体由调用方按平台给出。
pub fn write_editor_script(root: &Path, name: &str, body: &str) -> PathBuf {
    #[cfg(unix)]
    let p = root.join(format!("{name}.sh"));
    #[cfg(not(unix))]
    let p = root.join(format!("{name}.cmd"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&p, format!("#!/bin/sh\n{}\n", body)).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&p, format!("@echo off\r\n{}\r\n", body)).unwrap();
    }
    p
}

/// 生成"在 `[services.<service>]` 段后插入一行 description"的编辑器脚本体。
///
/// Unix 用 `awk` 生成新文件再替换（macOS 的 `sed -i` 需要额外参数，
/// 不可移植）；Windows 直接追加到文件末尾——测试配置中目标服务段恰好是
/// 最后一段，追加等价。
pub fn editor_body_insert_description(service: &str, description: &str) -> String {
    #[cfg(unix)]
    {
        format!(
            "for last; do :; done\nawk '{{print}} /^\\[services\\.{}\\]$/ {{print \"description = \\\"{}\\\"\"}}' \"$last\" > \"$last.tmp\" && mv \"$last.tmp\" \"$last\"",
            service, description
        )
    }
    #[cfg(not(unix))]
    {
        let _ = service;
        format!("echo description = \"{}\" >> \"%~1\"", description)
    }
}

/// 生成"以指定退出码退出"的编辑器脚本体。
pub fn editor_body_exit_code(code: i32) -> String {
    #[cfg(unix)]
    {
        format!("exit {}", code)
    }
    #[cfg(not(unix))]
    {
        format!("exit /b {}", code)
    }
}

/// 生成"写入非法 TOML"的编辑器脚本体。
pub fn editor_body_write_broken() -> String {
    #[cfg(unix)]
    {
        "for last; do :; done\necho 'broken = [' > \"$last\"".to_string()
    }
    #[cfg(not(unix))]
    {
        "echo broken = [ > \"%~1\"".to_string()
    }
}

/// 生成"先等待若干秒再修改配置"的编辑器脚本体（用于测试配置锁）。
pub fn editor_body_slow_insert_description(
    service: &str,
    description: &str,
    delay_secs: u32,
) -> String {
    #[cfg(unix)]
    {
        format!(
            "sleep {delay_secs}\n{}",
            editor_body_insert_description(service, description)
        )
    }
    #[cfg(not(unix))]
    {
        format!(
            "ping -n {} 127.0.0.1 > nul\n{}",
            delay_secs + 1,
            editor_body_insert_description(service, description)
        )
    }
}
