//! 运行时状态记录与基于系统接口的进程探测。

use crate::paths::Paths;
use crate::sys;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
// Path 用于 read_record_raw；config_path 校验使用词法规范化
use std::sync::atomic::{AtomicU64, Ordering};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// 持久化的服务进程运行时状态。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateRecord {
    /// 服务名称。
    pub service: String,
    /// 配置文件绝对路径。
    pub config_path: String,
    /// 进程 ID。
    pub pid: i32,
    /// 进程组 ID；平台不支持进程组时为 0。
    pub pgid: i32,
    /// 会话 ID；平台不支持会话时为 0。
    pub sid: i32,
    /// RFC3339 格式的启动时间戳。
    pub started_at: String,
    /// 进程创建时刻指纹，用于确认仍是同一个进程（防止 PID 复用）。
    ///
    /// 各平台单位不同：Linux 为时钟滴答数，macOS 为微秒，Windows 为
    /// 100 纳秒计数的文件时间。
    pub start_key: u64,
    /// 后台服务的日志文件路径。
    pub log_file: Option<String>,
    /// 渲染后的命令行。
    pub command_line: String,
}

/// 探测服务状态记录的结果。
#[derive(Debug, Clone)]
pub enum Probe {
    /// 不存在状态记录。
    NoRecord,
    /// 服务主进程正在运行。
    Running(StateRecord),
    /// 主进程已退出，但同一会话/进程组中仍有残留进程。
    Orphaned(StateRecord),
    /// 状态记录已过期，可清理。
    Stale,
    /// 状态文件已损坏。
    Corrupt(String),
    /// 记录的配置路径与当前路径不一致。
    ConfigMismatch {
        /// 状态文件中记录的配置路径。
        recorded: String,
        /// 当前配置路径。
        current: String,
    },
}

impl Probe {
    /// 只读展示用状态名
    pub fn state_name(&self) -> &'static str {
        match self {
            Probe::Running(_) => "running",
            Probe::Orphaned(_) => "orphaned",
            Probe::NoRecord | Probe::Stale | Probe::Corrupt(_) => "stopped",
            Probe::ConfigMismatch { .. } => "stopped",
        }
    }
}

/// 状态文件路径。
pub fn state_path(paths: &Paths, name: &str) -> PathBuf {
    paths.run_dir.join(format!("{}.json", name))
}

/// 日志文件路径。
pub fn log_path(paths: &Paths, name: &str) -> PathBuf {
    paths.logs_dir.join(format!("{}.log", name))
}

/// 当前时间的 RFC3339 表示。
pub fn now_rfc3339() -> String {
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    now.format(&Rfc3339)
        .unwrap_or_else(|_| now.unix_timestamp().to_string())
}

/// 计算运行时长（秒）。
pub fn uptime_secs(started_at: &str) -> Option<i64> {
    let dt = OffsetDateTime::parse(started_at, &Rfc3339).ok()?;
    let now = OffsetDateTime::now_utc();
    let secs = (now - dt).whole_seconds();
    Some(secs.max(0))
}

/// 临时文件计数器。
static STATE_TMP: AtomicU64 = AtomicU64::new(0);

/// 原子写入状态文件。
pub fn write_state_atomic(paths: &Paths, rec: &StateRecord) -> io::Result<()> {
    fs::create_dir_all(&paths.run_dir)?;
    let path = state_path(paths, &rec.service);
    let data = serde_json::to_vec_pretty(rec).map_err(io::Error::other)?;
    let n = STATE_TMP.fetch_add(1, Ordering::SeqCst);
    let tmp = paths.run_dir.join(format!(
        ".{}.json.tmp.{}.{}",
        rec.service,
        std::process::id(),
        n
    ));
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        sys::open_with_mode(&mut opts, 0o600);
        let mut f = opts.open(&tmp)?;
        f.write_all(&data)?;
        f.flush().ok();
    }
    let _ = sys::set_mode(&tmp, 0o600);
    match fs::rename(&tmp, &path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// 删除状态文件。
pub fn delete_state_file(paths: &Paths, name: &str) {
    let _ = fs::remove_file(state_path(paths, name));
}

/// 直接读取并解析状态文件（不做 config_path 校验），用于 CAS 清理等。
pub fn read_record_raw(path: &Path) -> Option<StateRecord> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<StateRecord>(&raw).ok()
}

/// 判断进程组内是否仍有存活成员。
///
/// `start_key` 为组长进程的创建时刻指纹（Windows 上用于 PID 复用防护）。
/// 判定方式由平台决定：Linux 按会话 + 进程组匹配，macOS 按进程组匹配
/// （无会话信息），Windows 按父子进程树匹配。
pub fn orphan_members_alive(pid: i32, pgid: i32, sid: i32, start_key: u64) -> bool {
    sys::group_members_alive(pid, pgid, sid, start_key)
}

/// 状态分类：区分运行中、残留、过期与损坏。
fn classify(rec: StateRecord) -> Probe {
    // 1. leader 仍在且身份匹配
    if let Some(st) = sys::proc_info(rec.pid) {
        if st.status == sys::ProcStatus::Alive
            && st.start_key == rec.start_key
            && st.pgid == rec.pgid
            && st.sid == rec.sid
        {
            return Probe::Running(rec);
        }
    }

    // 2. 会话代表进程的探针
    //
    // 仅在平台能提供会话 ID 时才有意义：macOS 与 Windows 的会话 ID 恒为 0，
    // 此时不能拿 pid 0 去查询（macOS 的 pid 0 是 kernel_task），必须直接
    // 进入第 3 步扫描残留进程。
    if rec.sid != 0 {
        if let Some(st) = sys::proc_info(rec.sid) {
            if st.status == sys::ProcStatus::Alive {
                if st.start_key == rec.start_key {
                    // 指纹匹配但身份不符 → 扫描残留
                    return if orphan_members_alive(rec.pid, rec.pgid, rec.sid, rec.start_key) {
                        Probe::Orphaned(rec)
                    } else {
                        Probe::Stale
                    };
                }
                // pid==sid 已被新进程占用
                if st.sid == rec.sid && st.pgid == rec.sid {
                    // 新进程以相同数值建立新会话，内核无法区分 → 保守判 stopped，不发信号
                    return Probe::Stale;
                }
            }
        }
    }

    // 3. 兜底：扫描进程组/进程树中是否仍有存活成员
    if orphan_members_alive(rec.pid, rec.pgid, rec.sid, rec.start_key) {
        Probe::Orphaned(rec)
    } else {
        Probe::Stale
    }
}

/// 只读探测：不修改任何状态文件。
pub fn probe_service(paths: &Paths, name: &str) -> Probe {
    let path = state_path(paths, name);
    let raw = match fs::read_to_string(&path) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Probe::NoRecord,
        Err(e) => return Probe::Corrupt(e.to_string()),
    };
    let rec = match serde_json::from_str::<StateRecord>(&raw) {
        Ok(r) => r,
        Err(e) => return Probe::Corrupt(e.to_string()),
    };
    // 用平台化的比较键比较：Windows 下大小写与分隔符写法不同不影响判定，
    // 非 UTF-8 路径也不会因为有损转换而误判为不一致
    let recorded_norm = crate::paths::normalize_abs(Path::new(&rec.config_path), &paths.config_dir);
    if sys::path_compare_key(&recorded_norm) != sys::path_compare_key(&paths.config_path) {
        return Probe::ConfigMismatch {
            recorded: rec.config_path.clone(),
            current: paths.config_path.to_string_lossy().into_owned(),
        };
    }
    classify(rec)
}

/// `status` 与 `list --json` 的状态输出结构。
#[derive(Debug, Clone, Serialize)]
pub struct ServiceStatus {
    /// 服务名称。
    pub name: String,
    /// 显示标签。
    pub label: String,
    /// 进程状态字符串。
    pub state: String,
    /// 进程 ID。
    pub pid: Option<i32>,
    /// 进程组 ID。
    pub pgid: Option<i32>,
    /// RFC3339 格式的启动时间戳。
    pub started_at: Option<String>,
    /// 运行时长（秒）。
    pub uptime_secs: Option<i64>,
    /// 后台服务的日志文件路径。
    pub log_file: Option<String>,
    /// 渲染后的命令行。
    pub command_line: Option<String>,
}

/// 构造服务状态输出。
pub fn build_status(name: &str, svc: &crate::config::Service, probe: &Probe) -> ServiceStatus {
    let label = svc.label.clone().unwrap_or_else(|| name.to_string());
    match probe {
        Probe::Running(rec) | Probe::Orphaned(rec) => ServiceStatus {
            name: name.to_string(),
            label,
            state: probe.state_name().to_string(),
            pid: Some(rec.pid),
            pgid: Some(rec.pgid),
            started_at: Some(rec.started_at.clone()),
            uptime_secs: uptime_secs(&rec.started_at),
            log_file: rec.log_file.clone(),
            command_line: Some(rec.command_line.clone()),
        },
        _ => ServiceStatus {
            name: name.to_string(),
            label,
            state: "stopped".to_string(),
            pid: None,
            pgid: None,
            started_at: None,
            uptime_secs: None,
            log_file: None,
            command_line: None,
        },
    }
}

/// 格式化运行时长。
pub fn format_uptime(secs: Option<i64>) -> String {
    match secs {
        Some(s) => format!("{}s", s),
        None => "-".to_string(),
    }
}
