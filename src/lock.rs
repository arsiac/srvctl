//! 基于文件锁的独占锁。

use crate::sys;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// 排他锁；File 默认带 O_CLOEXEC，锁在 Drop（或进程退出）时释放。
///
/// 底层使用 `flock`（Unix）/ `LockFileEx`（Windows）实现，语义差异见
/// `sys` 模块说明。
pub struct ExclusiveLock {
    /// 底层锁文件句柄。
    file: File,
}

impl ExclusiveLock {
    /// 获取独占锁：先尝试非阻塞，失败则打印等待提示后阻塞等待。
    pub fn acquire(path: &Path, wait_msg: &str) -> io::Result<Self> {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        sys::open_with_mode(&mut opts, 0o600);
        let file = opts.open(path)?;
        match sys::try_lock_exclusive(&file) {
            Ok(true) => {}
            Ok(false) => {
                if !wait_msg.is_empty() {
                    eprintln!("{}", wait_msg);
                }
                sys::lock_exclusive(&file)?;
            }
            Err(e) => return Err(e),
        }
        Ok(ExclusiveLock { file })
    }
}

impl Drop for ExclusiveLock {
    fn drop(&mut self) {
        let _ = sys::unlock(&self.file);
    }
}
