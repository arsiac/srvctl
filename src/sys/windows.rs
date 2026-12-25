//! Windows 平台实现。
//!
//! 降级说明（Windows 缺少对应 POSIX 语义之处）：
//!
//! - **无会话 / `setsid`**：后台子进程用 `DETACHED_PROCESS` 脱离父进程
//!   控制台（终端关闭后继续存活，等价 Unix 的 `setsid`）；前台子进程用
//!   `CREATE_NEW_PROCESS_GROUP` 与终端共享控制台但独立成组。Windows 上
//!   没有进程组/会话概念：状态中的 `pgid` 只是组长 PID 的镜像，残留判定
//!   与终止都按父子进程树处理；会话 ID 恒为 0。
//! - **无 `SIGTERM` / `SIGINT` / `SIGHUP`**：`Term`、`Interrupt`、`Hangup`
//!   统一降级为 `CTRL_BREAK_EVENT`（子进程需自行处理该控制台事件才能
//!   优雅退出，否则与强制终止效果相同）；`Kill` 为 `TerminateProcess`。
//! - **无 Unix 权限位**：0600 / 0700 等设置均为空操作，安全性依赖 Windows
//!   的访问控制列表（ACL）。
//! - **无僵尸态**：已退出进程直接判定为 `Dead`。
//! - **残留进程（orphan）判定**：改为按父子进程树（`th32ParentProcessID`）
//!   递归查找。Windows 不会像 Unix 那样在父进程退出后把子进程重新挂到
//!   init，因此父子关系可以保留，判定精度不低于 Unix 的会话/进程组匹配。

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, SetHandleInformation, FILETIME, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, LockFileEx, UnlockFileEx, BY_HANDLE_FILE_INFORMATION,
    LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, SYNCHRONIZE,
};
use windows_sys::Win32::System::Console::{
    GenerateConsoleCtrlEvent, GetStdHandle, CTRL_BREAK_EVENT, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, TerminateProcess, WaitForSingleObject, CREATE_NEW_PROCESS_GROUP,
    DETACHED_PROCESS, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};
use windows_sys::Win32::System::IO::OVERLAPPED;

use super::{ExitReason, ProcInfo, ProcStatus, Signal};

/// 按 `CommandLineToArgvW` 语义拆分命令行。
///
/// 规则（与 `CommandLineToArgvW` / MSDN 一致）：空白分隔参数；双引号内
/// 空白不分割；反斜杠仅在引号前有特殊含义——**偶数个**反斜杠 + 引号 →
/// 半数反斜杠，引号作为分隔符（切换引号态）；**奇数个**反斜杠 + 引号 →
/// 半数反斜杠 + 字面引号（不切换引号态）；引号后或非引号前的反斜杠一律
/// 按字面量保留。空引号参数 `""` 会被保留为空参数。
pub(crate) fn split_command_line(s: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    // 区分"尚未开始参数"与"空参数"：引号内空串 `""` 也是合法参数
    let mut has_arg = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' {
            in_quotes = !in_quotes;
            has_arg = true;
            continue;
        }
        if !in_quotes && (c == ' ' || c == '\t') {
            if has_arg {
                args.push(std::mem::take(&mut cur));
                has_arg = false;
            }
            continue;
        }
        if c == '\\' {
            let mut n = 1;
            while matches!(chars.peek(), Some('\\')) {
                chars.next();
                n += 1;
            }
            match chars.peek() {
                Some('"') => {
                    let half = n / 2;
                    cur.push_str(&"\\".repeat(half));
                    if n % 2 == 1 {
                        // 奇数个反斜杠 + 引号：半数反斜杠 + 字面引号（不切换引号态）
                        cur.push('"');
                    } else {
                        // 偶数个反斜杠 + 引号：半数反斜杠，引号作为分隔符（切换引号态）
                        in_quotes = !in_quotes;
                    }
                    chars.next();
                }
                _ => cur.push_str(&"\\".repeat(n)),
            }
            continue;
        }
        cur.push(c);
        has_arg = true;
    }
    if has_arg {
        args.push(cur);
    }
    args
}

/// 设置文件权限位。
///
/// 降级说明：Windows 没有 Unix 权限位，此处为空操作。
pub fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// 递归创建目录。
///
/// 降级说明：Windows 没有 Unix 权限位，此处为空操作。
pub fn create_dir_all_mode(path: &Path, _mode: u32) -> io::Result<()> {
    std::fs::create_dir_all(path)
}

/// 为"新建文件"指定权限位。
///
/// 降级说明：Windows 没有 Unix 权限位，此处为空操作。
pub fn open_with_mode(opts: &mut OpenOptions, _mode: u32) -> &mut OpenOptions {
    opts
}

/// 尝试获取排他锁；锁已被占用时返回 `Ok(false)`。
pub fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    lock_file(file, true)
}

/// 阻塞等待获取排他锁。
pub fn lock_exclusive(file: &File) -> io::Result<()> {
    lock_file(file, false).map(|_| ())
}

/// 释放排他锁。
pub fn unlock(file: &File) -> io::Result<()> {
    unsafe {
        let handle = file.as_raw_handle();
        let mut overlapped: OVERLAPPED = std::mem::zeroed();
        let ok = UnlockFileEx(handle, 0, u32::MAX, u32::MAX, &mut overlapped);
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

/// 底层 `LockFileEx` 调用；`fail_immediately` 为真时不等待。
fn lock_file(file: &File, fail_immediately: bool) -> io::Result<bool> {
    unsafe {
        let handle = file.as_raw_handle();
        let mut overlapped: OVERLAPPED = std::mem::zeroed();
        let mut flags = LOCKFILE_EXCLUSIVE_LOCK;
        if fail_immediately {
            flags |= LOCKFILE_FAIL_IMMEDIATELY;
        }
        let ok = LockFileEx(handle, flags, 0, u32::MAX, u32::MAX, &mut overlapped);
        if ok != 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        // 锁冲突（ERROR_LOCK_VIOLATION）表示被其他进程占用
        if err.raw_os_error() == Some(33) {
            Ok(false)
        } else {
            Err(err)
        }
    }
}

/// 按启动方式配置子进程。
///
/// 降级说明（Windows 没有 `setsid`/会话概念）：
/// - **后台**：`DETACHED_PROCESS`——子进程不继承父进程的控制台，关闭
///   启动终端不会导致服务退出（等价于 Unix 的 `setsid` 脱离终端）。
///   代价是子进程没有控制台，因此无法接收控制台事件，优雅停止只能
///   退化为强制终止（见 `signal_group`）。
/// - **前台**：`CREATE_NEW_PROCESS_GROUP`——子进程与当前终端共享控制台
///   但属于独立进程组，终端的 Ctrl-C 不会直接命中它，而由 srvctl 捕获
///   后转发（与 Unix 的行为一致）。
pub fn configure_process(cmd: &mut Command, mode: super::SpawnMode) {
    use std::os::windows::process::CommandExt;
    match mode {
        super::SpawnMode::Background => {
            // 清除标准句柄的可继承标志后再启动后台服务（见函数说明）
            clear_std_handles_inherit();
            cmd.creation_flags(DETACHED_PROCESS);
        }
        super::SpawnMode::Foreground => {
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
        }
    }
}

/// 清除当前进程标准输入/输出/错误句柄的 `HANDLE_FLAG_INHERIT` 标志。
///
/// Windows 上 `CreateProcessW` 在 `bInheritHandles=TRUE` 时，会把调用进程中
/// 所有标记为可继承的句柄复制给子进程。若调用方（如测试框架、CI 脚本）通过
/// 管道捕获 `srvctl start` 的输出，这些管道句柄在 `srvctl` 进程中仍是可继承
/// 的；后台服务继承它们后，管道读取端直到服务退出才会收到 EOF，导致
/// `srvctl start` 一直阻塞到服务自然结束。
///
/// 后台服务的 stdout/stderr 已显式重定向到日志文件，不需要继承父进程的标准
/// 句柄，因此在 spawn 前清除其可继承标志即可断开这条句柄链。
fn clear_std_handles_inherit() {
    unsafe {
        for kind in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let handle = GetStdHandle(kind);
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                let _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// 向进程组发送信号。
///
/// 降级说明（Windows 没有 POSIX 信号）：
/// - `Kill`：终止整棵进程树（按父子关系，且校验组长身份指纹）。
/// - `Term`/`Interrupt`/`Hangup`：使用 `CTRL_BREAK_EVENT`。该事件只能送达
///   **调用者所在控制台**上的进程组，因此后台服务（`DETACHED_PROCESS`，
///   没有控制台）无法接收；此时直接降级为终止进程树，不会等待
///   `stop_timeout` 超时。
pub fn signal_group(group: &super::ProcessGroup, sig: Signal) -> io::Result<()> {
    match sig {
        Signal::Kill => terminate_tree(group),
        Signal::Term | Signal::Interrupt | Signal::Hangup => {
            // 组长仍存在但指纹不一致：PID 已被复用，放弃发送
            if group.start_key != 0 {
                if let Some(info) = proc_info(group.pid) {
                    if info.start_key != group.start_key {
                        return Ok(());
                    }
                }
            }
            let ok = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, group.pgid as u32) };
            if ok != 0 {
                return Ok(());
            }
            // 目标不在当前控制台（如后台独立控制台）→ 降级为强制终止
            terminate_tree(group)
        }
    }
}

/// 解析子进程退出原因。
///
/// 降级说明：Windows 没有"被信号终止"的概念，只有退出码。
pub fn exit_reason(status: &ExitStatus) -> ExitReason {
    match status.code() {
        Some(code) => ExitReason::Code(code),
        None => ExitReason::Unknown,
    }
}

/// 默认 shell 解释器。
pub fn default_shell() -> String {
    std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string())
}

/// 新会话的会话 ID。
///
/// 降级说明：Windows 没有会话概念，恒为 0（残留进程判定改为父子树匹配）。
pub fn new_session_id(_pid: i32) -> i32 {
    0
}

/// 构造 shell 执行命令所需的参数。
///
/// 降级说明：Windows 上按解释器选择参数风格——`cmd.exe` 用 `/C`，
/// PowerShell（`powershell`/`pwsh`）用 `-Command`；其他解释器按 cmd
/// 语义处理（`/C`），在文档中声明 Windows 的自定义 shell 仅支持
/// cmd 兼容或 PowerShell。
pub fn shell_command_args(shell_bin: &str, command: &str) -> Vec<String> {
    let name = shell_bin.to_ascii_lowercase();
    if name.contains("powershell") || name.contains("pwsh") {
        vec!["-Command".to_string(), command.to_string()]
    } else {
        vec!["/C".to_string(), command.to_string()]
    }
}

/// 前台运行时需要捕获的终止信号（Windows CRT 信号编号）。
///
/// 降级说明：Windows 没有 POSIX 信号体系，这里使用 CRT 编号：
/// 2 为 `SIGINT`（Ctrl-C），15 为 `SIGTERM`，21 为 `SIGBREAK`
/// （`CTRL_BREAK_EVENT`，前台运行时由父进程转发给子进程组）。
pub fn interrupt_signals() -> Vec<i32> {
    vec![2, 15, 21]
}

/// 把平台原始信号号映射为平台无关的信号枚举；无法识别时返回 `None`。
#[allow(dead_code)]
pub fn signal_from_raw(raw: i32) -> Option<Signal> {
    match raw {
        2 | 21 => Some(Signal::Interrupt),
        15 => Some(Signal::Term),
        _ => None,
    }
}

/// 终止信号监听器：用于前台运行时把 Ctrl-C 等信号转发给子进程。
///
/// 降级说明：Windows 上 `signal_hook` 的信号迭代器不可用，这里改用
/// `signal_hook::flag` 注册控制台中断标志并轮询检查。
pub struct SignalWatcher {
    /// 中断标志。
    flag: Arc<AtomicBool>,
    /// 已注册的信号句柄（释放时注销）。
    _ids: Vec<signal_hook::SigId>,
}

impl SignalWatcher {
    /// 注册终止信号监听。
    pub fn new() -> io::Result<Self> {
        let flag = Arc::new(AtomicBool::new(false));
        let mut ids = Vec::new();
        for raw in interrupt_signals() {
            match signal_hook::flag::register(raw, flag.clone()) {
                Ok(id) => ids.push(id),
                // 某些信号在 Windows 上不受支持，忽略即可
                Err(_) => continue,
            }
        }
        Ok(SignalWatcher { flag, _ids: ids })
    }

    /// 等待下一个终止信号；超时返回 `None`。
    pub fn wait(&self, timeout: Duration) -> Option<Signal> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if self.flag.swap(false, Ordering::Relaxed) {
                return Some(Signal::Interrupt);
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return None;
            }
            std::thread::sleep(std::cmp::min(Duration::from_millis(20), deadline - now));
        }
    }
}

impl Drop for SignalWatcher {
    fn drop(&mut self) {
        for id in &self._ids {
            signal_hook::low_level::unregister(*id);
        }
    }
}

/// 读取单个进程信息；进程不存在或不可读时返回 `None`。
pub fn proc_info(pid: i32) -> Option<ProcInfo> {
    unsafe {
        // SYNCHRONIZE 是 WaitForSingleObject 的必需权限：缺少它时等待会
        // 返回 WAIT_FAILED，导致存活进程被误判为 Dead（状态显示 stopped）。
        let handle = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
            0,
            pid as u32,
        );
        if handle.is_null() {
            return None;
        }
        let mut creation: FILETIME = std::mem::zeroed();
        let mut exit_time: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        let ok = GetProcessTimes(
            handle,
            &mut creation,
            &mut exit_time,
            &mut kernel,
            &mut user,
        );
        let start_key = if ok != 0 {
            ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64
        } else {
            0
        };
        // 进程仍在运行当且仅当等待超时
        let status = if WaitForSingleObject(handle, 0) == WAIT_TIMEOUT {
            ProcStatus::Alive
        } else {
            ProcStatus::Dead
        };
        let _ = CloseHandle(handle);
        if ok == 0 {
            return None;
        }
        Some(ProcInfo {
            pid,
            // 父进程 ID 需要遍历快照才能得到，单个查询时留 0
            ppid: 0,
            // Windows 没有进程组概念：pgid 只是组长 PID 的镜像（状态记录
            // 与残留判定按进程树处理，不使用该字段做组匹配）
            pgid: pid,
            sid: 0,
            start_key,
            status,
        })
    }
}

/// 枚举系统内所有进程。
pub fn all_processes() -> Vec<ProcInfo> {
    let mut out = Vec::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                let pid = entry.th32ProcessID as i32;
                let ppid = entry.th32ParentProcessID as i32;
                let mut info = proc_info(pid).unwrap_or(ProcInfo {
                    pid,
                    ppid,
                    pgid: pid,
                    sid: 0,
                    start_key: 0,
                    status: ProcStatus::Dead,
                });
                info.ppid = ppid;
                out.push(info);
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    out
}

/// 判断进程组内是否仍有存活成员。
///
/// 降级说明：Windows 用父子进程树代替 Unix 的会话/进程组匹配。
/// 组长自身按创建时刻指纹校验（PID 复用防护）；子孙按进程树归属判定，
/// 不单独校验指纹（状态中只记录了组长的指纹）。
pub fn group_members_alive(leader_pid: i32, _pgid: i32, _sid: i32, start_key: u64) -> bool {
    let procs = all_processes();
    if let Some(leader) = procs
        .iter()
        .find(|p| p.pid == leader_pid && p.status == ProcStatus::Alive)
    {
        // 组长仍在：必须指纹一致才算原服务的进程
        if start_key != 0 && leader.start_key != start_key {
            return false;
        }
        return true;
    }
    // 组长已退出：扫描其进程树中的存活子孙（orphan 场景）
    let children = child_index(&procs);
    let mut stack = vec![leader_pid];
    let mut seen: HashSet<i32> = HashSet::new();
    seen.insert(leader_pid);
    while let Some(cur) = stack.pop() {
        if let Some(kids) = children.get(&cur) {
            for &kid in kids {
                if !seen.insert(kid) {
                    continue;
                }
                if procs
                    .iter()
                    .any(|p| p.pid == kid && p.status == ProcStatus::Alive)
                {
                    return true;
                }
                stack.push(kid);
            }
        }
    }
    false
}

/// 建立"父进程 ID -> 子进程列表"索引。
fn child_index(procs: &[ProcInfo]) -> HashMap<i32, Vec<i32>> {
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for p in procs {
        children.entry(p.ppid).or_default().push(p.pid);
    }
    children
}

/// 终止以组长为根的整棵进程树（先子后父）。
///
/// 身份校验规则：
/// - 组长仍存在但指纹不一致 → PID 已被复用，放弃终止，避免误杀无关进程；
/// - 组长已退出（orphan 场景）→ 仍按记录的组长 PID 遍历进程树终止残留
///   子孙：Windows 上孤儿进程的 `ppid` 仍指向已退出的组长，因此进程树
///   遍历照样能找到它们；这正是 `stop --force` 清理 orphan 的路径。
///
/// 已知限制：按父子链遍历，若中间子进程先退出而孙进程仍在运行，会丢失
/// 孙进程（链上中间节点已不在快照中）。Job Object 可以消除该限制，
/// 当前 preview 版本接受该近似。
fn terminate_tree(group: &super::ProcessGroup) -> io::Result<()> {
    if group.start_key != 0 {
        if let Some(info) = proc_info(group.pid) {
            if info.start_key != group.start_key {
                // 组长仍在但指纹不一致：PID 已被复用，拒绝终止
                return Ok(());
            }
        }
        // 组长已退出（orphan 场景）：继续按记录的组长 PID 遍历进程树，
        // 终止残留子孙
    }
    let procs = all_processes();
    let children = child_index(&procs);
    let mut order = Vec::new();
    collect_descendants(group.pid, &children, &mut order);
    // collect_descendants 已按后序把组长自身放入 order，无需重复终止
    for &victim in &order {
        let _ = terminate_process(victim);
    }
    Ok(())
}

/// 递归收集后代进程 ID（后序：子孙在前）。
fn collect_descendants(pid: i32, children: &HashMap<i32, Vec<i32>>, out: &mut Vec<i32>) {
    if let Some(kids) = children.get(&pid) {
        for &kid in kids {
            collect_descendants(kid, children, out);
        }
    }
    out.push(pid);
}

/// 强制终止单个进程。
fn terminate_process(pid: i32) -> io::Result<()> {
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid as u32);
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let ok = TerminateProcess(handle, 1);
        let _ = CloseHandle(handle);
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

/// 取得文件身份标识（卷序列号 + 文件索引），用于检测日志轮转。
pub fn file_identity(path: &Path) -> Option<(u64, u64)> {
    let file = std::fs::File::open(path).ok()?;
    unsafe {
        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        let ok = GetFileInformationByHandle(file.as_raw_handle(), &mut info);
        if ok == 0 {
            return None;
        }
        let index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
        Some((info.dwVolumeSerialNumber as u64, index))
    }
}

#[cfg(test)]
mod tests {
    use super::split_command_line;

    /// 普通反斜杠路径按字面量保留（不触发反斜杠规则）。
    #[test]
    fn plain_backslash_path_is_kept() {
        assert_eq!(
            split_command_line(r"C:\Users\me\ed.cmd"),
            vec![r"C:\Users\me\ed.cmd".to_string()]
        );
    }

    /// 带空格的引号路径与后续参数。
    #[test]
    fn quoted_path_with_args() {
        assert_eq!(
            split_command_line(r#""C:\Program Files\ed.exe" --wait"#),
            vec![r"C:\Program Files\ed.exe".to_string(), "--wait".to_string()]
        );
    }

    /// 奇数个反斜杠 + 引号：字面引号，引号态不切换。
    #[test]
    fn odd_backslashes_before_quote_is_escaped_quote() {
        assert_eq!(
            split_command_line(r#"ed.exe "a\"b""#),
            vec!["ed.exe".to_string(), "a\"b".to_string()]
        );
    }

    /// 空引号参数被保留（与 CommandLineToArgvW 一致）。
    #[test]
    fn empty_quoted_argument_is_preserved() {
        assert_eq!(
            split_command_line(r#"ed.exe "" --wait"#),
            vec!["ed.exe".to_string(), "".to_string(), "--wait".to_string()]
        );
    }

    /// 多个简单参数按空白分割。
    #[test]
    fn multiple_arguments() {
        assert_eq!(
            split_command_line("code --wait file.toml"),
            vec![
                "code".to_string(),
                "--wait".to_string(),
                "file.toml".to_string()
            ]
        );
    }
}
