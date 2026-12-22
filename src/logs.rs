//! 日志查看、跟随、JSONL 输出与清空。

use crate::error::{CliError, Result};
use crate::paths::Paths;
use crate::state;
use crate::sys;
use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// JSONL 模式下序列化的一行日志。
#[derive(Serialize)]
struct LogLine {
    /// 服务名称。
    service: String,
    /// 日志行文本。
    text: String,
}

/// 实现 `tail_last_lines`。
pub fn tail_last_lines(path: &std::path::Path, n: usize) -> String {
    let Ok(content) = fs::read(path) else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&content);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// 实现 `parse_n_arg`。
pub fn parse_n_arg(s: &str) -> Result<Option<usize>> {
    let s = s.trim();
    if s == "all" || s == "0" {
        return Ok(None);
    }
    match s.parse::<usize>() {
        Ok(n) => Ok(Some(n)),
        Err(_) => Err(CliError::usage(format!(
            "invalid -n value: {:?} (expected a positive integer, 0, or all)",
            s
        ))),
    }
}

/// 实现 `output_line`。
fn output_line(service: &str, line: &str, json: bool) {
    if json {
        let obj = LogLine {
            service: service.to_string(),
            text: line.to_string(),
        };
        println!("{}", serde_json::to_string(&obj).unwrap_or_default());
    } else {
        println!("{}", line);
    }
}

/// 实现 `output_json_chunk`。
fn output_json_chunk(service: &str, pending: &mut Vec<u8>, chunk: &[u8]) {
    pending.extend_from_slice(chunk);
    while let Some(pos) = pending.iter().position(|b| *b == b'\n') {
        let mut line_bytes: Vec<u8> = pending.drain(..=pos).collect();
        if line_bytes.last() == Some(&b'\n') {
            line_bytes.pop();
        }
        if line_bytes.last() == Some(&b'\r') {
            line_bytes.pop();
        }
        let text = String::from_utf8_lossy(&line_bytes).into_owned();
        let obj = LogLine {
            service: service.to_string(),
            text,
        };
        println!("{}", serde_json::to_string(&obj).unwrap_or_default());
    }
}

/// 实现 `show_logs`。
pub fn show_logs(paths: &Paths, name: &str, n_arg: &str, follow: bool, json: bool) -> Result<i32> {
    let n = parse_n_arg(n_arg)?;
    let lp = state::log_path(paths, name);

    if !lp.exists() {
        if json {
            eprintln!("no log yet");
        } else {
            println!("no log yet");
        }
        if !follow {
            return Ok(0);
        }
    } else {
        let content = fs::read(&lp).map_err(|e| {
            CliError::runtime(format!("failed to read log {}: {}", lp.display(), e))
        })?;
        let text = String::from_utf8_lossy(&content);
        let lines: Vec<&str> = text.lines().collect();
        let start = match n {
            None => 0,
            Some(k) => lines.len().saturating_sub(k),
        };
        for line in &lines[start..] {
            output_line(name, line, json);
        }
    }

    if !follow {
        return Ok(0);
    }

    // 跟随模式：Ctrl-C 退出码 0
    let stop = Arc::new(AtomicBool::new(false));
    // 注册终止信号（Unix: SIGINT/SIGTERM；Windows: CRT 的 SIGINT/SIGTERM）
    let mut signal_ids = Vec::new();
    for raw in sys::interrupt_signals() {
        if let Ok(id) = signal_hook::flag::register(raw, stop.clone()) {
            signal_ids.push(id);
        }
    }

    let mut inode: Option<(u64, u64)> = None;
    let mut offset: u64 = 0;
    let mut pending: Vec<u8> = Vec::new();
    if let Ok(meta) = fs::metadata(&lp) {
        inode = sys::file_identity(&lp);
        offset = meta.len();
    }

    while !stop.load(Ordering::Relaxed) {
        match fs::metadata(&lp) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if inode.is_some() {
                    inode = None;
                    offset = 0;
                    pending.clear();
                }
            }
            Err(_) => {}
            Ok(meta) => {
                let cur = sys::file_identity(&lp).unwrap_or((0, 0));
                let mut reopen_from_start = false;
                if inode != Some(cur) {
                    inode = Some(cur);
                    reopen_from_start = true;
                    pending.clear();
                } else if meta.len() < offset {
                    reopen_from_start = true;
                    pending.clear();
                }
                let start_off = if reopen_from_start { 0 } else { offset };
                if reopen_from_start || meta.len() > start_off {
                    if let Ok(mut f) = File::open(&lp) {
                        if f.seek(SeekFrom::Start(start_off)).is_ok() {
                            let mut buf = Vec::new();
                            if f.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                                if json {
                                    output_json_chunk(name, &mut pending, &buf);
                                } else {
                                    let mut out = io::stdout();
                                    let _ = out.write_all(&buf);
                                    let _ = out.flush();
                                }
                                offset = start_off + buf.len() as u64;
                            } else {
                                offset = start_off;
                            }
                        }
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    for id in signal_ids {
        signal_hook::low_level::unregister(id);
    }
    Ok(0)
}

/// 实现 `truncate_log`。
pub fn truncate_log(path: &std::path::Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        let _ = crate::paths::create_dir_0700(parent);
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    sys::open_with_mode(&mut opts, 0o600);
    let f = opts.open(path)?;
    drop(f);
    let _ = sys::set_mode(path, 0o600);
    Ok(())
}
