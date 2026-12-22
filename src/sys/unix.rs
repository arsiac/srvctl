//! Unix（Linux / macOS）通用实现：权限位、文件锁、进程组与信号。

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::sync::mpsc;
use std::time::Duration;

use super::{ExitReason, Signal};

/// 为"新建文件"指定 Unix 权限位（仅对新建文件生效）。
pub fn open_with_mode(opts: &mut OpenOptions, mode: u32) -> &mut OpenOptions {
    opts.mode(mode)
}

/// 设置文件的 Unix 权限位。
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// 以指定权限递归创建目录。
pub fn create_dir_all_mode(path: &Path, mode: u32) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(mode)
        .create(path)
}

/// 尝试获取排他锁；锁已被占用时返回 `Ok(false)`。
pub fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    let fd = file.as_raw_fd();
    loop {
        let r = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
        if r == 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EWOULDBLOCK) => return Ok(false),
            _ => return Err(e),
        }
    }
}

/// 阻塞等待获取排他锁。
pub fn lock_exclusive(file: &File) -> io::Result<()> {
    let fd = file.as_raw_fd();
    loop {
        let r = unsafe { libc::flock(fd, libc::LOCK_EX) };
        if r == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(e);
    }
}

/// 释放排他锁。
pub fn unlock(file: &File) -> io::Result<()> {
    let r = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// 按启动方式配置子进程。
///
/// Unix 下前后台都调用 `setsid`：子进程进入独立会话与进程组，既不随
/// 终端关闭而退出，也能由 srvctl 通过 `kill(-pgid)` 精确控制。
pub fn configure_process(cmd: &mut Command, _mode: super::SpawnMode) {
    configure_new_session(cmd)
}

/// 让子进程进入独立会话并成为新进程组的组长（`setsid`）。
///
/// 同时把子进程的信号处理恢复为默认动作，避免继承父进程中被忽略的
/// `SIGINT`/`SIGTERM`/`SIGHUP`/`SIGQUIT`。
pub fn configure_new_session(cmd: &mut Command) {
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            // 子进程恢复默认信号处理（避免继承父进程可能被忽略的 SIGINT/SIGTERM/SIGQUIT）
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut sa.sa_mask);
            for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
                libc::sigaction(sig, &sa, std::ptr::null_mut());
            }
            Ok(())
        });
    }
}

/// 向进程组发送信号。
///
/// 发送前校验组长身份（创建时刻指纹）：指纹不一致说明 PID 已被复用，
/// 此时放弃发送，避免误伤无关进程组。进程组不存在（`ESRCH`）视为成功
/// ——目标已经退出。
pub fn signal_group(group: &super::ProcessGroup, sig: Signal) -> io::Result<()> {
    if group.start_key != 0 {
        // 组长已退出（进程不存在）时仍要向进程组发信号——组内可能还有
        // 残留进程；只有指纹不一致（PID 被复用）才放弃发送。
        if let Some(info) = super::proc_info(group.pid) {
            if info.start_key != group.start_key {
                return Ok(());
            }
        }
    }
    let s = match sig {
        Signal::Term => libc::SIGTERM,
        Signal::Interrupt => libc::SIGINT,
        Signal::Kill => libc::SIGKILL,
        Signal::Hangup => libc::SIGHUP,
    };
    let r = unsafe { libc::kill(-group.pgid, s) };
    if r == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(err)
    }
}

/// 解析子进程退出原因。
pub fn exit_reason(status: &ExitStatus) -> ExitReason {
    if let Some(code) = status.code() {
        ExitReason::Code(code)
    } else if let Some(sig) = status.signal() {
        ExitReason::Signal(sig)
    } else {
        ExitReason::Unknown
    }
}

/// 默认 shell 解释器。
pub fn default_shell() -> String {
    "/bin/sh".to_string()
}

/// 新会话的会话 ID。
///
/// Unix 下子进程经 `setsid` 成为新会话首进程，会话 ID 即进程 PID。
pub fn new_session_id(pid: i32) -> i32 {
    pid
}

/// 构造 shell 执行命令所需的参数。
///
/// Unix 使用 `-c`（各类 Bourne 兼容 shell 均接受）。
pub fn shell_command_args(_shell_bin: &str, command: &str) -> Vec<String> {
    vec!["-c".to_string(), command.to_string()]
}

/// 前台运行时需要捕获的终止信号（原始信号号）。
pub fn interrupt_signals() -> Vec<i32> {
    vec![libc::SIGINT, libc::SIGTERM]
}

/// 把平台原始信号号映射为平台无关的信号枚举；无法识别时返回 `None`。
pub fn signal_from_raw(raw: i32) -> Option<Signal> {
    match raw {
        libc::SIGTERM => Some(Signal::Term),
        libc::SIGINT => Some(Signal::Interrupt),
        libc::SIGKILL => Some(Signal::Kill),
        libc::SIGHUP => Some(Signal::Hangup),
        _ => None,
    }
}

/// 终止信号监听器：用于前台运行时把 Ctrl-C 等信号转发给子进程。
pub struct SignalWatcher {
    /// 信号接收端。
    rx: mpsc::Receiver<i32>,
    /// 信号监听句柄（保持监听线程存活）。
    _handle: signal_hook::iterator::Handle,
}

impl SignalWatcher {
    /// 注册终止信号监听。
    pub fn new() -> io::Result<Self> {
        let mut signals = signal_hook::iterator::Signals::new(interrupt_signals())?;
        let handle = signals.handle();
        let (tx, rx) = mpsc::channel::<i32>();
        std::thread::spawn(move || {
            for sig in signals.forever() {
                if tx.send(sig).is_err() {
                    break;
                }
            }
        });
        Ok(SignalWatcher {
            rx,
            _handle: handle,
        })
    }

    /// 等待下一个终止信号；超时返回 `None`。
    pub fn wait(&self, timeout: Duration) -> Option<Signal> {
        match self.rx.recv_timeout(timeout) {
            Ok(raw) => signal_from_raw(raw),
            Err(_) => None,
        }
    }
}
