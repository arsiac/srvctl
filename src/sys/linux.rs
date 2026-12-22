//! Linux 平台实现：基于 `/proc` 的进程探测。

use std::fs;

use super::{ProcInfo, ProcStatus};

/// 读取单个进程信息；进程不存在或不可读时返回 `None`。
///
/// 解析 `/proc/<pid>/stat`：先定位最后一个 `)`（命令名可能含空格），
/// 再按空白切分字段。
pub fn proc_info(pid: i32) -> Option<ProcInfo> {
    let data = fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    let idx = data.rfind(')')?;
    let rest = data.get(idx + 1..)?.trim_start();
    let toks: Vec<&str> = rest.split_whitespace().collect();
    if toks.len() < 20 {
        return None;
    }
    let state = toks[0].chars().next()?;
    let ppid: i32 = toks[1].parse().ok()?;
    let pgid: i32 = toks[2].parse().ok()?;
    let sid: i32 = toks[3].parse().ok()?;
    let start_key: u64 = toks[19].parse().ok()?;
    Some(ProcInfo {
        pid,
        ppid,
        pgid,
        sid,
        start_key,
        status: status_from_char(state),
    })
}

/// 枚举系统内所有进程。
pub fn all_processes() -> Vec<ProcInfo> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/proc") else {
        return out;
    };
    for entry in rd.flatten() {
        let fname = entry.file_name();
        let Some(s) = fname.to_str() else { continue };
        let Ok(pid) = s.parse::<i32>() else { continue };
        if let Some(info) = proc_info(pid) {
            out.push(info);
        }
    }
    out
}

/// 判断进程组内是否仍有存活成员。
///
/// Linux 下同时要求会话 ID 与进程组 ID 匹配：服务进程会继承父进程的
/// 会话，外部程序（例如重新登录 shell）则不会。
pub fn group_members_alive(_leader_pid: i32, pgid: i32, sid: i32, _start_key: u64) -> bool {
    all_processes()
        .iter()
        .any(|p| p.status == ProcStatus::Alive && p.sid == sid && p.pgid == pgid)
}

/// 由 `/proc` 的状态字符映射为平台无关的存活状态。
fn status_from_char(state: char) -> ProcStatus {
    match state {
        'Z' => ProcStatus::Zombie,
        'X' | 'x' => ProcStatus::Dead,
        _ => ProcStatus::Alive,
    }
}
