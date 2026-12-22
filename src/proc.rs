//! 进程启动、信号发送、停止与控制锁。

use crate::config::{self, Config, ResolvedService, Service};
use crate::error::{CliError, Result};
use crate::lock::ExclusiveLock;
use crate::paths::Paths;
use crate::state::{self, Probe, StateRecord};
use crate::sys;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// 服务运行所需的已解析配置与环境。
pub struct Prepared {
    /// 已解析的服务配置。
    pub resolved: ResolvedService,
    /// 环境变量。
    pub env: BTreeMap<String, String>,
}

/// 实现 `prepare`。
pub fn prepare(
    paths: &Paths,
    cfg: &Config,
    name: &str,
    svc: &Service,
    vars: &BTreeMap<String, String>,
) -> Result<Prepared> {
    let resolved =
        config::resolve_service(paths, cfg, name, svc, vars).map_err(CliError::config)?;
    let env = config::build_runtime_env(vars, &resolved).map_err(CliError::config)?;
    Ok(Prepared { resolved, env })
}

/// 实现 `control_lock_path`。
pub fn control_lock_path(paths: &Paths, name: &str) -> std::path::PathBuf {
    paths.run_dir.join(format!("{}.lock", name))
}

/// 实现 `acquire_control_lock`。
pub fn acquire_control_lock(paths: &Paths, name: &str) -> Result<ExclusiveLock> {
    let path = control_lock_path(paths, name);
    ExclusiveLock::acquire(&path, &format!("waiting for control lock: {}", name)).map_err(|e| {
        CliError::runtime(format!(
            "failed to acquire control lock {}: {}",
            path.display(),
            e
        ))
    })
}

/// 实现 `build_command`。
///
/// `mode` 区分前后台：Unix 下两者都 `setsid`；Windows 下后台进程脱离
/// 控制台（终端关闭后继续存活），前台进程与终端共享控制台。
fn build_command(prepared: &Prepared, mode: sys::SpawnMode) -> Command {
    let r = &prepared.resolved;
    let mut cmd = if r.shell {
        // shell 参数按平台与解释器区分：Unix 用 -c；Windows 上 cmd.exe
        // 用 /C，PowerShell 用 -Command
        let shell_bin = r.shell_bin.clone().unwrap_or_else(sys::default_shell);
        let mut c = Command::new(shell_bin.clone());
        c.args(sys::shell_command_args(&shell_bin, &r.command));
        c
    } else {
        let mut c = Command::new(&r.command);
        c.args(&r.args);
        c
    };
    cmd.current_dir(&r.cwd);
    cmd.env_clear();
    cmd.envs(&prepared.env);
    // 让子进程进入独立会话/进程组
    sys::configure_process(&mut cmd, mode);
    cmd
}

/// 实现 `get_start_key_retry`。
///
/// 进程刚启动时系统接口可能还读不到创建时间，这里重试一小段时间。
///
/// 注意：这里只要求能读到创建时间指纹，不要求进程仍然存活——进程可能
/// 在启动后立刻执行完并退出（这类"瞬间完成"的服务由后面的快速失败
/// 检查负责报错）。
fn get_start_key_retry(pid: i32) -> Option<u64> {
    for _ in 0..40 {
        if let Some(st) = sys::proc_info(pid) {
            if st.start_key != 0 {
                return Some(st.start_key);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    None
}

/// 实现 `config_mismatch_err`。
fn config_mismatch_err(recorded: &str, current: &str) -> CliError {
    CliError::runtime(format!(
        "state file config path mismatch (recorded: {}, current: {}); check the -c configuration path",
        recorded, current
    ))
}

/// 持控制锁检查服务空闲；清理 corrupt/stale 状态；running → 4；orphaned → 1
fn lock_and_check_idle(paths: &Paths, name: &str) -> Result<ExclusiveLock> {
    let lock = acquire_control_lock(paths, name)?;
    match state::probe_service(paths, name) {
        Probe::ConfigMismatch { recorded, current } => {
            return Err(config_mismatch_err(&recorded, &current));
        }
        Probe::Corrupt(_) | Probe::Stale => {
            state::delete_state_file(paths, name);
        }
        Probe::Running(rec) => {
            return Err(CliError::already_running(format!(
                "already running (pid {})",
                rec.pid
            )));
        }
        Probe::Orphaned(rec) => {
            return Err(CliError::runtime(format!(
                "service is orphaned (remaining pid {}); run: srvctl stop {} --force",
                rec.pid, name
            )));
        }
        Probe::NoRecord => {}
    }
    Ok(lock)
}

/// 实现 `status_desc`。
fn status_desc(status: &std::process::ExitStatus) -> String {
    match sys::exit_reason(status) {
        sys::ExitReason::Code(code) => format!("exit code {}", code),
        sys::ExitReason::Signal(sig) => format!("signal {}", sig),
        sys::ExitReason::Unknown => "unknown".to_string(),
    }
}

/// 实现 `spawn_background_locked`。
fn spawn_background_locked(paths: &Paths, name: &str, prepared: &Prepared) -> Result<()> {
    let lp = state::log_path(paths, name);
    if let Some(parent) = lp.parent() {
        let _ = crate::paths::create_dir_0700(parent);
    }
    let mut log_opts = OpenOptions::new();
    log_opts.create(true).append(true);
    sys::open_with_mode(&mut log_opts, 0o600);
    let mut logf = log_opts.open(&lp).map_err(|e| {
        CliError::runtime(format!("failed to open log file {}: {}", lp.display(), e))
    })?;
    let _ = sys::set_mode(&lp, 0o600);
    let errf = logf
        .try_clone()
        .map_err(|e| CliError::runtime(format!("failed to duplicate log handle: {}", e)))?;
    let _ = writeln!(logf, "=== started at {} ===", state::now_rfc3339());

    let mut cmd = build_command(prepared, sys::SpawnMode::Background);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(logf))
        .stderr(Stdio::from(errf));
    let mut child = cmd
        .spawn()
        .map_err(|e| CliError::runtime(format!("failed to start service: {}", e)))?;
    let pid = child.id() as i32;
    let Some(start_key) = get_start_key_retry(pid) else {
        let _ = child.wait();
        return Err(CliError::runtime(
            "failed to start service: process exited immediately after start",
        ));
    };
    let rec = StateRecord {
        service: name.to_string(),
        config_path: paths.config_path.to_string_lossy().into_owned(),
        pid,
        pgid: pid,
        sid: sys::new_session_id(pid),
        started_at: state::now_rfc3339(),
        start_key,
        log_file: Some(lp.to_string_lossy().into_owned()),
        command_line: prepared.resolved.command_line.clone(),
    };
    if let Err(e) = state::write_state_atomic(paths, &rec) {
        // 状态写入失败：按组长的 PID 强制清理（此时指纹未知，不做校验）
        let group = sys::ProcessGroup {
            pid,
            pgid: pid,
            start_key: 0,
        };
        let _ = sys::signal_group(&group, sys::Signal::Kill);
        let _ = child.wait();
        return Err(CliError::runtime(format!(
            "failed to write state file: {}",
            e
        )));
    }

    // 约 200ms 快速失败检查（仅为快速失败优化，不保证之后仍存活）
    std::thread::sleep(Duration::from_millis(200));
    match child.try_wait() {
        Ok(Some(status)) => {
            state::delete_state_file(paths, name);
            let tail = crate::logs::tail_last_lines(&lp, 20);
            Err(CliError::runtime(format!(
                "process exited shortly after start ({})\n--- log tail ---\n{}",
                status_desc(&status),
                tail
            )))
        }
        Ok(None) => {
            println!("started {} (pid {})", name, pid);
            println!("log: {}", lp.display());
            drop(child);
            Ok(())
        }
        Err(e) => {
            state::delete_state_file(paths, name);
            Err(CliError::runtime(format!(
                "failed to check child process: {}",
                e
            )))
        }
    }
}

/// 实现 `start background` 命令。
pub fn cmd_start_background(
    paths: &Paths,
    _cfg: &Config,
    name: &str,
    _svc: &Service,
    prepared: &Prepared,
) -> Result<()> {
    let _lock = lock_and_check_idle(paths, name)?;
    spawn_background_locked(paths, name, prepared)
}

/// 实现 `spawn_foreground_locked`。
fn spawn_foreground_locked(
    paths: &Paths,
    name: &str,
    prepared: &Prepared,
) -> Result<(Child, StateRecord)> {
    let mut cmd = build_command(prepared, sys::SpawnMode::Foreground);
    // 继承 stdin/stdout/stderr，不重定向、不写日志
    let mut child = cmd
        .spawn()
        .map_err(|e| CliError::runtime(format!("failed to start service: {}", e)))?;
    let pid = child.id() as i32;
    let Some(start_key) = get_start_key_retry(pid) else {
        let _ = child.wait();
        return Err(CliError::runtime(
            "failed to start service: process exited immediately after start",
        ));
    };
    let rec = StateRecord {
        service: name.to_string(),
        config_path: paths.config_path.to_string_lossy().into_owned(),
        pid,
        pgid: pid,
        sid: sys::new_session_id(pid),
        started_at: state::now_rfc3339(),
        start_key,
        log_file: None,
        command_line: prepared.resolved.command_line.clone(),
    };
    if let Err(e) = state::write_state_atomic(paths, &rec) {
        // 状态写入失败：按组长的 PID 强制清理（此时指纹未知，不做校验）
        let group = sys::ProcessGroup {
            pid,
            pgid: pid,
            start_key: 0,
        };
        let _ = sys::signal_group(&group, sys::Signal::Kill);
        let _ = child.wait();
        return Err(CliError::runtime(format!(
            "failed to write state file: {}",
            e
        )));
    }
    Ok((child, rec))
}

/// 创建终止信号监听器（前台运行时把 Ctrl-C 转发给子进程）。
fn new_signal_watcher() -> Result<sys::SignalWatcher> {
    sys::SignalWatcher::new()
        .map_err(|e| CliError::runtime(format!("failed to register signal handler: {}", e)))
}

/// 实现 `wait_foreground`。
fn wait_foreground(
    paths: &Paths,
    name: &str,
    child: &mut Child,
    rec: &StateRecord,
    stop_timeout: Duration,
    watcher: &sys::SignalWatcher,
) -> Result<i32> {
    let mut first_sig: Option<sys::Signal> = None;
    let mut deadline: Option<Instant> = None;
    let mut kill_sent = false;

    let exit_code: i32 = loop {
        while let Some(sig) = watcher.wait(Duration::from_millis(0)) {
            if first_sig.is_none() {
                first_sig = Some(sig);
                let _ = sys::signal_group(&group_of(rec), sig);
                deadline = Some(Instant::now() + stop_timeout);
            } else if !kill_sent {
                let _ = sys::signal_group(&group_of(rec), sys::Signal::Kill);
                kill_sent = true;
            }
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                break match sys::exit_reason(&status) {
                    sys::ExitReason::Code(code) => code,
                    sys::ExitReason::Signal(sig) => 128 + sig,
                    sys::ExitReason::Unknown => 1,
                };
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("srvctl: failed to wait for child process: {}", e);
                break 1;
            }
        }

        if let Some(dl) = deadline {
            if !kill_sent && Instant::now() >= dl {
                let _ = sys::signal_group(&group_of(rec), sys::Signal::Kill);
                kill_sent = true;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    // 退出清理：CAS 仅当 pid/start_key 仍与自己一致时删除状态文件
    if let Ok(_lock) = acquire_control_lock(paths, name) {
        let sp = state::state_path(paths, name);
        if let Some(cur) = state::read_record_raw(&sp) {
            if cur.pid == rec.pid && cur.start_key == rec.start_key {
                let _ = fs::remove_file(&sp);
            }
        }
    }
    Ok(exit_code)
}

/// 实现 `foreground` 命令。
pub fn cmd_foreground(
    paths: &Paths,
    _cfg: &Config,
    name: &str,
    _svc: &Service,
    prepared: &Prepared,
) -> Result<i32> {
    // 信号处理需在 spawn/写状态前就绪，避免启动窗口内的信号丢失
    let watcher = new_signal_watcher()?;
    let lock = lock_and_check_idle(paths, name)?;
    let (mut child, rec) = spawn_foreground_locked(paths, name, prepared)?;
    // 控制锁只在启动临界区持有，运行期间不持锁
    drop(lock);
    wait_foreground(
        paths,
        name,
        &mut child,
        &rec,
        prepared.resolved.stop_timeout,
        &watcher,
    )
}

/// 停止服务时的覆盖参数。
#[derive(Default)]
pub struct StopParams {
    /// 是否强制执行。
    pub force: bool,
    /// 信号覆盖值。
    pub signal: Option<sys::Signal>,
    /// 超时覆盖值。
    pub timeout: Option<Duration>,
}

/// 停止服务的结果。
pub enum StopOutcome {
    /// 服务已停止。
    Stopped {
        /// 被停止服务的 PID。
        pid: i32,
    },
    /// 服务未在运行。
    NotRunning,
}

/// 实现 `effective_signal`。
fn effective_signal(svc: Option<&Service>, params: &StopParams) -> sys::Signal {
    if let Some(s) = params.signal {
        return s;
    }
    if let Some(svc) = svc {
        if let Some(sig) = &svc.stop_signal {
            if let Some(v) = config::parse_signal(sig) {
                return v;
            }
        }
    }
    sys::Signal::Term
}

/// 实现 `effective_timeout`。
fn effective_timeout(cfg: &Config, params: &StopParams) -> Duration {
    if let Some(t) = params.timeout {
        return t;
    }
    if let Some(s) = &cfg.settings.stop_timeout {
        if let Some(d) = config::parse_duration(s) {
            return d;
        }
    }
    config::default_stop_timeout()
}

/// 实现 `send_signal_group`。
fn send_signal_group(group: &sys::ProcessGroup, sig: sys::Signal) -> Result<()> {
    if group.pgid <= 0 {
        return Err(CliError::runtime(format!(
            "invalid process group id: {}",
            group.pgid
        )));
    }
    sys::signal_group(group, sig).map_err(|err| {
        CliError::runtime(format!(
            "failed to send signal to process group {} (signal {:?}): {}",
            group.pgid, sig, err
        ))
    })
}

/// 由状态记录构造进程组引用（携带身份指纹，用于防 PID 复用误杀）。
fn group_of(rec: &StateRecord) -> sys::ProcessGroup {
    sys::ProcessGroup {
        pid: rec.pid,
        pgid: rec.pgid,
        start_key: rec.start_key,
    }
}

/// 实现 `leader_alive`。
fn leader_alive(rec: &StateRecord) -> bool {
    match sys::proc_info(rec.pid) {
        Some(st) => st.status == sys::ProcStatus::Alive && st.start_key == rec.start_key,
        None => false,
    }
}

/// 实现 `wait_running_gone`。
fn wait_running_gone(rec: &StateRecord, deadline: Instant) -> bool {
    loop {
        if !state::orphan_members_alive(rec.pid, rec.pgid, rec.sid, rec.start_key)
            && !leader_alive(rec)
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 实现 `wait_orphan_gone`。
fn wait_orphan_gone(
    leader_pid: i32,
    sid: i32,
    pgid: i32,
    start_key: u64,
    deadline: Instant,
) -> bool {
    loop {
        if !state::orphan_members_alive(leader_pid, pgid, sid, start_key) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 实现 `stop_running`。
fn stop_running(
    paths: &Paths,
    name: &str,
    rec: &StateRecord,
    sig: sys::Signal,
    timeout: Duration,
) -> Result<StopOutcome> {
    send_signal_group(&group_of(rec), sig)?;
    let deadline = Instant::now() + timeout;
    if wait_running_gone(rec, deadline) {
        state::delete_state_file(paths, name);
        return Ok(StopOutcome::Stopped { pid: rec.pid });
    }
    // 超时升级 SIGKILL，继续轮询至多 2s
    let _ = send_signal_group(&group_of(rec), sys::Signal::Kill);
    let deadline2 = Instant::now() + Duration::from_secs(2);
    if wait_running_gone(rec, deadline2) {
        state::delete_state_file(paths, name);
        Ok(StopOutcome::Stopped { pid: rec.pid })
    } else {
        Err(CliError::runtime(format!(
            "failed to stop service {}: processes remain after timeout; state file kept",
            name
        )))
    }
}

/// 实现 `stop_orphan_verified`。
fn stop_orphan_verified(
    paths: &Paths,
    name: &str,
    rec: &StateRecord,
    sig: sys::Signal,
    timeout: Duration,
) -> Result<StopOutcome> {
    if !state::orphan_members_alive(rec.pid, rec.pgid, rec.sid, rec.start_key) {
        state::delete_state_file(paths, name);
        return Ok(StopOutcome::NotRunning);
    }
    send_signal_group(&group_of(rec), sig)?;
    let deadline = Instant::now() + timeout;
    if wait_orphan_gone(rec.pid, rec.sid, rec.pgid, rec.start_key, deadline) {
        state::delete_state_file(paths, name);
        return Ok(StopOutcome::Stopped { pid: rec.pid });
    }
    let _ = send_signal_group(&group_of(rec), sys::Signal::Kill);
    let deadline2 = Instant::now() + Duration::from_secs(2);
    if wait_orphan_gone(rec.pid, rec.sid, rec.pgid, rec.start_key, deadline2) {
        state::delete_state_file(paths, name);
        Ok(StopOutcome::Stopped { pid: rec.pid })
    } else {
        Err(CliError::runtime(format!(
            "failed to stop orphaned service {}: processes remain after timeout; state file kept",
            name
        )))
    }
}

/// 假定已持有该服务的控制锁
pub fn stop_locked(
    paths: &Paths,
    cfg: &Config,
    name: &str,
    svc: Option<&Service>,
    params: &StopParams,
) -> Result<StopOutcome> {
    let sig = effective_signal(svc, params);
    let timeout = effective_timeout(cfg, params);
    match state::probe_service(paths, name) {
        Probe::ConfigMismatch { recorded, current } => {
            Err(config_mismatch_err(&recorded, &current))
        }
        Probe::Corrupt(_) => {
            state::delete_state_file(paths, name);
            Ok(StopOutcome::NotRunning)
        }
        Probe::NoRecord => Ok(StopOutcome::NotRunning),
        Probe::Stale => {
            state::delete_state_file(paths, name);
            Ok(StopOutcome::NotRunning)
        }
        Probe::Running(rec) => stop_running(paths, name, &rec, sig, timeout),
        Probe::Orphaned(_) => {
            if !params.force {
                return Err(CliError::runtime(format!(
                    "service {} is orphaned; use --force to stop the remaining process group",
                    name
                )));
            }
            // 发信号前再次执行二次校验
            match state::probe_service(paths, name) {
                Probe::Orphaned(rec2) => stop_orphan_verified(paths, name, &rec2, sig, timeout),
                Probe::Running(rec2) => stop_running(paths, name, &rec2, sig, timeout),
                Probe::Stale | Probe::Corrupt(_) => {
                    state::delete_state_file(paths, name);
                    Ok(StopOutcome::NotRunning)
                }
                Probe::NoRecord => Ok(StopOutcome::NotRunning),
                Probe::ConfigMismatch { recorded, current } => {
                    Err(config_mismatch_err(&recorded, &current))
                }
            }
        }
    }
}

/// 实现 `stop` 命令。
pub fn cmd_stop(
    paths: &Paths,
    cfg: &Config,
    name: &str,
    svc: &Service,
    force: bool,
    signal: Option<sys::Signal>,
    timeout: Option<Duration>,
) -> Result<()> {
    let _lock = acquire_control_lock(paths, name)?;
    let params = StopParams {
        force,
        signal,
        timeout,
    };
    match stop_locked(paths, cfg, name, Some(svc), &params)? {
        StopOutcome::Stopped { pid } => println!("stopped {} (pid {})", name, pid),
        StopOutcome::NotRunning => println!("not running: {}", name),
    }
    Ok(())
}

/// 实现 `stop all` 命令。
pub fn cmd_stop_all(
    paths: &Paths,
    cfg: &Config,
    force: bool,
    signal: Option<sys::Signal>,
    timeout: Option<Duration>,
) -> Result<()> {
    let mut names: BTreeSet<String> = cfg.services.keys().cloned().collect();
    if let Ok(rd) = fs::read_dir(&paths.run_dir) {
        for entry in rd.flatten() {
            let fname = entry.file_name();
            let Some(s) = fname.to_str() else { continue };
            if let Some(stem) = s.strip_suffix(".json") {
                if config::valid_service_name(stem) {
                    names.insert(stem.to_string());
                }
            }
        }
    }
    let params = StopParams {
        force,
        signal,
        timeout,
    };
    let mut failed = 0usize;
    let mut stopped = 0usize;
    let mut not_running = 0usize;
    for name in names {
        let svc = cfg.services.get(&name);
        let res = (|| -> Result<StopOutcome> {
            let _lock = acquire_control_lock(paths, &name)?;
            stop_locked(paths, cfg, &name, svc, &params)
        })();
        match res {
            Ok(StopOutcome::Stopped { .. }) => {
                stopped += 1;
                println!("stopped {}", name);
            }
            Ok(StopOutcome::NotRunning) => {
                not_running += 1;
                println!("not running: {}", name);
            }
            Err(e) => {
                failed += 1;
                eprintln!("srvctl: stop {}: {}", name, e.msg);
            }
        }
    }
    println!(
        "summary: stopped={} not_running={} failed={}",
        stopped, not_running, failed
    );
    if failed > 0 {
        Err(CliError::runtime(format!(
            "{} service(s) failed to stop",
            failed
        )))
    } else {
        Ok(())
    }
}

/// remove 在持有控制锁与 config.lock 时调用，按 force 语义清理运行中/orphaned 服务
pub fn stop_for_remove_locked(
    paths: &Paths,
    cfg: &Config,
    name: &str,
    svc: &Service,
    force: bool,
) -> Result<()> {
    let params = StopParams {
        force,
        signal: None,
        timeout: None,
    };
    stop_locked(paths, cfg, name, Some(svc), &params)?;
    Ok(())
}

/// 实现 `restart` 命令。
pub fn cmd_restart(
    paths: &Paths,
    cfg: &Config,
    name: &str,
    svc: &Service,
    prepared: &Prepared,
    foreground: bool,
) -> Result<i32> {
    let signal_waiter = if foreground {
        Some(new_signal_watcher()?)
    } else {
        None
    };
    let lock = acquire_control_lock(paths, name)?;
    // restart 全程持控制锁完成 stop + start；-f 在前台 spawn/写状态后立即释放
    let params = StopParams::default();
    stop_locked(paths, cfg, name, Some(svc), &params)?;
    if foreground {
        let watcher = signal_waiter.expect("signal waiter");
        let (mut child, rec) = spawn_foreground_locked(paths, name, prepared)?;
        drop(lock);
        wait_foreground(
            paths,
            name,
            &mut child,
            &rec,
            prepared.resolved.stop_timeout,
            &watcher,
        )
    } else {
        spawn_background_locked(paths, name, prepared)?;
        drop(lock);
        Ok(0)
    }
}
