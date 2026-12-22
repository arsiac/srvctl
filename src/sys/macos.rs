//! macOS 平台实现：基于 libproc（`proc_pidinfo`）的进程探测。
//!
//! 降级说明：macOS 的 `proc_bsdinfo` 不暴露会话 ID（session id），因此
//! 残留进程（orphan）判定只能依赖进程组 ID（pgid），无法像 Linux 那样
//! 再做一次会话二次校验。对"主进程退出、子孙进程残留"的判定结果与
//! Linux 保持一致，但理论上可能把同组但不同会话的外部进程误判为残留。

use std::collections::HashSet;
use std::ffi::c_void;

use super::{ProcInfo, ProcStatus};

/// 读取单个进程信息；进程不存在或不可读时返回 `None`。
pub fn proc_info(pid: i32) -> Option<ProcInfo> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut libc::proc_bsdinfo as *mut c_void,
            std::mem::size_of::<libc::proc_bsdinfo>() as i32,
        )
    };
    if n <= 0 {
        return None;
    }
    Some(ProcInfo {
        pid: info.pbi_pid as i32,
        ppid: info.pbi_ppid as i32,
        pgid: info.pbi_pgid as i32,
        // macOS 的 `proc_bsdinfo` 不含会话 ID，用 `getsid` 补齐
        // 失败（返回 -1）时视为无会话信息（0），避免与真实 sid 误匹配
        sid: (unsafe { libc::getsid(pid) }).max(0) as i32,
        start_key: info
            .pbi_start_tvsec
            .wrapping_mul(1_000_000)
            .wrapping_add(info.pbi_start_tvusec),
        status: status_from_code(info.pbi_status),
    })
}

/// 枚举系统内所有进程。
///
/// `proc_listallpids` 在缓冲区装满时只返回容量大小，因此这里逐步扩容并
/// 对进程 ID 去重，避免漏进程或重复读取。
pub fn all_processes() -> Vec<ProcInfo> {
    let mut out = Vec::new();
    let mut seen: HashSet<i32> = HashSet::new();
    let mut capacity = 4096usize;
    loop {
        let mut pids = vec![0i32; capacity];
        let n = unsafe {
            libc::proc_listallpids(
                pids.as_mut_ptr() as *mut c_void,
                (pids.len() * std::mem::size_of::<i32>()) as i32,
            )
        };
        if n <= 0 {
            break;
        }
        for &pid in &pids[..n as usize] {
            if pid <= 0 || !seen.insert(pid) {
                continue;
            }
            if let Some(info) = proc_info(pid) {
                out.push(info);
            }
        }
        if (n as usize) < pids.len() {
            // 未装满，说明已经取完
            break;
        }
        capacity = capacity.saturating_mul(2);
        if capacity > 1 << 20 {
            // 兜底：避免极端情况下无限扩容
            break;
        }
    }
    out
}

/// 判断进程组内是否仍有存活成员。
///
/// 会话 ID 由 `getsid` 提供，与 Linux 一样做"会话 + 进程组"双重匹配；
/// 会话 ID 不可得（0）时退化为仅按进程组匹配。
pub fn group_members_alive(_leader_pid: i32, pgid: i32, sid: i32, _start_key: u64) -> bool {
    all_processes()
        .iter()
        .any(|p| p.status == ProcStatus::Alive && p.pgid == pgid && (sid == 0 || p.sid == sid))
}

/// 由 `proc_bsdinfo` 的状态码映射为平台无关的存活状态。
fn status_from_code(status: u32) -> ProcStatus {
    match status {
        // SIDL 表示进程正在创建，刚 spawn 的瞬间会处于该状态，按存活处理
        libc::SIDL | libc::SRUN | libc::SSLEEP | libc::SSTOP => ProcStatus::Alive,
        libc::SZOMB => ProcStatus::Zombie,
        _ => ProcStatus::Dead,
    }
}
