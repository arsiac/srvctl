//! 平台抽象层：屏蔽 Linux / macOS / Windows 之间的系统调用差异。
//!
//! 业务代码只依赖本模块暴露的接口；平台差异分别由 `unix.rs`（Linux 与
//! macOS 共用的部分）、`linux.rs`、`macos.rs` 与 `windows.rs` 实现。
//!
//! 某个平台无法等价实现某项能力时（功能降级），在对应实现处用注释
//! 明确说明降级后的行为。

use std::io;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

/// 进程存活状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcStatus {
    /// 进程存活。
    Alive,
    /// 僵尸进程：已退出但尚未被父进程回收（仅 Unix 会出现，Windows 上恒为 `Dead`）。
    #[allow(dead_code)]
    Zombie,
    /// 进程不存在或已彻底退出。
    Dead,
}

/// 进程信息快照。
#[derive(Debug, Clone, Copy)]
pub struct ProcInfo {
    /// 进程 ID。
    ///
    /// 注：仅部分平台（如 Windows 的进程树判定）会读取该字段。
    #[allow(dead_code)]
    pub pid: i32,
    /// 父进程 ID。
    ///
    /// 注：仅部分平台（如 Windows 的进程树判定）会读取该字段。
    #[allow(dead_code)]
    pub ppid: i32,
    /// 进程组 ID；平台不支持进程组时为 0。
    pub pgid: i32,
    /// 会话 ID；平台不支持会话时为 0。
    pub sid: i32,
    /// 进程创建时刻指纹，用于判定"还是不是同一个进程"（防止 PID 被复用）。
    ///
    /// 各平台取值单位不同：Linux 为 `/proc` 的启动时钟滴答数，macOS 为
    /// 启动时间（微秒），Windows 为文件时间计数（100 纳秒）。
    pub start_key: u64,
    /// 进程存活状态。
    pub status: ProcStatus,
}

/// 进程组引用：定位一个服务进程组，并携带身份指纹。
///
/// `start_key` 用于防止 PID 复用导致的误杀：只有创建时刻指纹仍然一致的
/// 进程才会被当作原来的服务进程处理。
#[derive(Debug, Clone, Copy)]
pub struct ProcessGroup {
    /// 组长进程 ID。
    pub pid: i32,
    /// 进程组 ID（Windows 上等于组长 PID）。
    pub pgid: i32,
    /// 组长进程的创建时刻指纹；为 0 表示不做校验。
    pub start_key: u64,
}

/// 进程启动方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnMode {
    /// 后台运行：脱离启动终端，终端关闭后服务继续存活。
    Background,
    /// 前台运行：与当前终端共享控制台，可响应 Ctrl-C。
    Foreground,
}

/// 服务停止/终止时使用的信号。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// 优雅终止。Windows 上降级为 `CTRL_BREAK_EVENT`。
    Term,
    /// 中断。Windows 上降级为 `CTRL_BREAK_EVENT`。
    Interrupt,
    /// 强制终止。Windows 上为 `TerminateProcess`（整棵进程树）。
    Kill,
    /// 挂起/重载。Windows 上降级为 `CTRL_BREAK_EVENT`。
    Hangup,
}

/// 子进程退出原因。
#[derive(Debug, Clone, Copy)]
pub enum ExitReason {
    /// 正常退出并带退出码。
    Code(i32),
    /// 被信号终止（信号编号；Windows 没有信号终止，此处恒为 `Unknown`）。
    #[allow(dead_code)]
    Signal(i32),
    /// 退出原因未知。
    Unknown,
}

/// 由信号名解析出平台无关的信号枚举。
///
/// 支持 `SIGTERM`/`TERM`、`SIGINT`/`INT`、`SIGKILL`/`KILL`、`SIGHUP`/`HUP`
///（大小写不敏感）。
pub fn parse_signal(s: &str) -> Option<Signal> {
    match s.trim().to_ascii_uppercase().as_str() {
        "SIGTERM" | "TERM" => Some(Signal::Term),
        "SIGINT" | "INT" => Some(Signal::Interrupt),
        "SIGKILL" | "KILL" => Some(Signal::Kill),
        "SIGHUP" | "HUP" => Some(Signal::Hangup),
        _ => None,
    }
}

/// 平台相关的辅助：把"新建文件"时的权限位应用到打开选项。
///
/// Unix 上设置 `mode`（仅对新建文件生效）；Windows 无对应权限位，为空操作。
pub fn open_with_mode(opts: &mut std::fs::OpenOptions, mode: u32) -> &mut std::fs::OpenOptions {
    #[cfg(unix)]
    {
        unix::open_with_mode(opts, mode)
    }
    #[cfg(not(unix))]
    {
        windows::open_with_mode(opts, mode)
    }
}

/// 平台相关的辅助：设置文件权限位。
///
/// Unix 上设置 `mode`；Windows 无对应权限位，为空操作（安全性依赖 ACL）。
pub fn set_mode(path: &std::path::Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        unix::set_mode(path, mode)
    }
    #[cfg(not(unix))]
    {
        windows::set_mode(path, mode)
    }
}

/// 平台相关的辅助：以指定权限递归创建目录。
///
/// Unix 上设置 `mode`；Windows 无对应权限位，为空操作。
pub fn create_dir_all_mode(path: &std::path::Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        unix::create_dir_all_mode(path, mode)
    }
    #[cfg(not(unix))]
    {
        windows::create_dir_all_mode(path, mode)
    }
}

/// 按平台规则拆分命令行（用于解析 `$VISUAL`/`$EDITOR` 这类
/// "程序 + 参数" 的字符串）。
///
/// Unix 使用 POSIX 词法（`shell_words`）；Windows 按
/// `CommandLineToArgvW` 语义：**反斜杠仅在引号前有特殊含义**（转义
/// 引号），其余情况按字面量保留——因此原生路径 `C:\Users\me\ed.cmd`
/// 无需转义即可正确解析，POSIX 词法会把反斜杠当转义符吃掉路径。
pub fn split_command_line(s: &str) -> Vec<String> {
    #[cfg(unix)]
    {
        shell_words::split(s).unwrap_or_else(|_| vec![s.to_string()])
    }
    #[cfg(not(unix))]
    {
        windows::split_command_line(s)
    }
}

/// 平台的根路径（相对路径解析失败时的回退值）。
///
/// Unix 为 `/`；Windows 为当前驱动器的根（`\`）。
pub fn root_path() -> std::path::PathBuf {
    #[cfg(unix)]
    {
        std::path::PathBuf::from("/")
    }
    #[cfg(not(unix))]
    {
        std::path::PathBuf::from(std::path::MAIN_SEPARATOR_STR)
    }
}

/// 路径的比较键：用于判断"是否同一个路径"。
///
/// Unix 下路径大小写敏感，直接使用字面量；Windows 下路径大小写不敏感，
/// 同时把分隔符统一为 `\`，因此 `C:/Proj/a.toml` 与 `c:\\proj\\a.toml`
/// 得到相同的键。该键同时用于 `config-id` 的推导，保证同一配置文件
/// 不会因为大小写或分隔符写法不同而产生两套状态目录。
///
/// 已知近似：Windows 分支用 Rust 的 `to_lowercase()` 近似 NTFS 的大小写
/// 折叠规则，对部分 Unicode 字符可能与系统规则不一致；Unix 分支的
/// `to_string_lossy` 会使两个仅在非法字节上不同的路径碰撞到同一键
/// （非 UTF-8 配置路径的极端边界）。
pub fn path_compare_key(path: &std::path::Path) -> String {
    #[cfg(unix)]
    {
        path.to_string_lossy().into_owned()
    }
    #[cfg(not(unix))]
    {
        let mut s = String::new();
        for c in path.components() {
            s.push_str(&c.as_os_str().to_string_lossy());
            s.push(std::path::MAIN_SEPARATOR);
        }
        s.to_lowercase()
    }
}

/// 向下标插入环境变量。
///
/// Windows 上环境变量键不区分大小写：若已存在同名（忽略大小写）的键，
/// 则覆盖该键的值并保留原键名，避免子进程环境里出现重复键。
pub fn env_insert(env: &mut std::collections::BTreeMap<String, String>, key: &str, value: String) {
    #[cfg(windows)]
    {
        if let Some(existing) = env.keys().find(|k| k.eq_ignore_ascii_case(key)).cloned() {
            env.insert(existing, value);
            return;
        }
    }
    env.insert(key.to_string(), value);
}

/// 取得文件身份标识（设备号 + 文件索引），用于检测日志文件被轮转替换。
///
/// Unix 上取自 `stat` 的设备号与 inode 号；Windows 上取自
/// `GetFileInformationByHandle` 的卷序列号与文件索引。无法取得时返回
/// `None`，调用方需退回到"仅按大小变化"判断。
pub fn file_identity(path: &std::path::Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        windows::file_identity(path)
    }
}
