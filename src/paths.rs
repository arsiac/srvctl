//! XDG 路径解析与 config-id 推导。

use crate::sys;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// 显式承载路径解析所需的环境快照（不依赖进程全局 env，测试可直接构造）
#[derive(Clone, Debug)]
pub struct PathsEnv {
    /// 进程环境变量快照。
    pub vars: BTreeMap<String, String>,
    /// 调用时的工作目录。
    pub current_dir: PathBuf,
    /// 通过 -c/--config 指定的配置文件。
    pub config_arg: Option<PathBuf>,
    /// 由 dirs crate 解析的 XDG 基准目录（空字符串/未设置按 dirs 规范处理）
    pub config_home: Option<PathBuf>,
    /// 由 dirs 解析的 XDG state 基准目录。
    pub state_home: Option<PathBuf>,
    /// 由 dirs 解析的本地数据基准目录。
    pub data_local_home: Option<PathBuf>,
}

impl PathsEnv {
    /// 实现 `from_process`。
    pub fn from_process(config_arg: Option<PathBuf>) -> Self {
        let mut vars: BTreeMap<String, String> = BTreeMap::new();
        for (k, v) in std::env::vars_os() {
            let key = k.to_string_lossy().into_owned();
            let value = v.to_string_lossy().into_owned();
            // Windows 上环境变量键不区分大小写，快照时按同样规则去重，
            // 避免同一变量以不同大小写重复出现
            #[cfg(windows)]
            let key = match vars
                .keys()
                .find(|existing| existing.eq_ignore_ascii_case(&key))
                .cloned()
            {
                Some(existing) => {
                    vars.remove(&existing);
                    existing
                }
                None => key,
            };
            vars.insert(key, value);
        }
        let current_dir = std::env::current_dir().unwrap_or_else(|_| sys::root_path());
        PathsEnv {
            vars,
            current_dir,
            config_arg,
            config_home: dirs::config_dir(),
            state_home: dirs::state_dir(),
            data_local_home: dirs::data_local_dir(),
        }
    }

    /// 实现 `get`。
    ///
    /// Windows 上环境变量键不区分大小写，查找时按同样规则匹配。
    pub fn get(&self, key: &str) -> Option<&str> {
        #[cfg(windows)]
        let found = self
            .vars
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str());
        #[cfg(not(windows))]
        let found = self.vars.get(key).map(|s| s.as_str());
        found.filter(|s| !s.is_empty())
    }

    /// 取得显式指定的目录（仅接受绝对路径）。
    ///
    /// 依次尝试 `SRVCTL_<NAME>_HOME` 与 `XDG_<NAME>_HOME`：
    /// 前者是 srvctl 专用的覆盖入口，后者用于在 macOS / Windows 上把目录
    /// 重定向到临时位置（这两个平台上的 `dirs` 不读取 XDG 变量）。
    fn explicit_dir(&self, name: &str) -> Option<PathBuf> {
        let srvctl_key = format!("SRVCTL_{name}_HOME");
        let xdg_key = format!("XDG_{name}_HOME");
        for key in [srvctl_key, xdg_key] {
            if let Some(v) = self.get(&key) {
                let p = PathBuf::from(v);
                if p.is_absolute() {
                    return Some(p);
                }
            }
        }
        None
    }

    /// 实现 `home`。
    pub fn home(&self) -> PathBuf {
        if let Some(h) = self.get("HOME") {
            PathBuf::from(h)
        } else if let Some(h) = dirs::home_dir() {
            h
        } else {
            sys::root_path()
        }
    }
}

/// 当前配置解析出的路径与标识符。
#[derive(Clone, Debug)]
pub struct Paths {
    /// 配置文件绝对路径（词法规范化，不解析 symlink）
    pub config_path: PathBuf,
    /// 配置文件所在目录（用于 ${config_dir}）
    pub config_dir: PathBuf,
    /// 配置根目录（XDG 模式为 <config_home>/srvctl，开发目录为 <dev-dir>/config）
    pub config_root: PathBuf,
    /// 状态根（XDG 模式为 <state_home>/srvctl，开发目录为 <dev-dir>/state）
    pub state_root: PathBuf,
    /// 存放各配置运行目录的根目录。
    pub run_root: PathBuf,
    /// 存放各配置日志目录的根目录。
    pub logs_root: PathBuf,
    /// 当前配置的运行目录。
    pub run_dir: PathBuf,
    /// 当前配置的日志目录。
    pub logs_dir: PathBuf,
    /// 配置文件写锁路径。
    pub config_lock: PathBuf,
    /// 标识配置路径的短哈希。
    pub config_id: String,
    /// 用于波浪号展开的主目录。
    pub home: PathBuf,
}

/// 词法规范化：相对路径先拼当前目录，再折叠 `.` 与 `..`，不解析符号链接
pub fn normalize_abs(path: &Path, cwd: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        sys::root_path()
    } else {
        out
    }
}

impl Paths {
    /// 实现 `resolve`。
    pub fn resolve(env: &PathsEnv) -> Self {
        let home = env.home();
        // 开发构建且当前目录位于 Cargo 仓库内时使用仓库内 `.dev/`，其余一律按 dirs 解析的目录
        let root = dev_root(&env.current_dir).map(|r| normalize_abs(&r, &env.current_dir));

        let (config_root, state_root) = match &root {
            Some(r) => (r.join("config"), r.join("state")),
            None => {
                // 显式覆盖（SRVCTL_*_HOME / XDG_*_HOME）优先于平台默认目录
                let config_home = env
                    .explicit_dir("CONFIG")
                    .or_else(|| env.config_home.clone())
                    .unwrap_or_else(|| home.join(".config"));
                let config_root = config_home.join("srvctl");
                let state_root = match env.explicit_dir("STATE") {
                    Some(s) => s.join("srvctl"),
                    None => match &env.state_home {
                        Some(s) => s.join("srvctl"),
                        None => {
                            // dirs::state_dir() 在 macOS/Windows 返回 None，回退到 data_local_dir()/srvctl/state
                            let data_home = env
                                .data_local_home
                                .clone()
                                .unwrap_or_else(|| home.join(".local/share"));
                            data_home.join("srvctl").join("state")
                        }
                    },
                };
                (config_root, state_root)
            }
        };

        let config_path = if let Some(arg) = &env.config_arg {
            normalize_abs(arg, &env.current_dir)
        } else if let Some(cfg) = env.get("SRVCTL_CONFIG") {
            normalize_abs(Path::new(cfg), &env.current_dir)
        } else {
            normalize_abs(&config_root.join("config.toml"), &env.current_dir)
        };
        let config_dir = config_path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(sys::root_path);

        // config-id 基于路径比较键推导：Windows 下大小写与分隔符写法
        // 不同但指向同一文件时，仍落到同一套状态目录
        let mut hasher = Sha256::new();
        hasher.update(sys::path_compare_key(&config_path).as_bytes());
        let digest = hasher.finalize();
        let hex: String = digest.iter().map(|b| format!("{:02x}", b)).collect();
        let config_id = hex[..12].to_string();

        let run_root = state_root.join("run");
        let logs_root = state_root.join("logs");
        let run_dir = run_root.join(&config_id);
        let logs_dir = logs_root.join(&config_id);
        let config_lock = state_root.join("config.lock");

        Paths {
            config_path,
            config_dir,
            config_root,
            state_root,
            run_root,
            logs_root,
            run_dir,
            logs_dir,
            config_lock,
            config_id,
            home,
        }
    }

    /// 写/运行命令入口调用：只创建 XDG 目录骨架，不加锁、不写配置文件
    pub fn ensure_ready(&self) -> std::io::Result<()> {
        for dir in [
            &self.config_root,
            &self.state_root,
            &self.run_root,
            &self.logs_root,
            &self.run_dir,
            &self.logs_dir,
        ] {
            create_dir_0700(dir)?;
        }
        if let Some(parent) = self.config_path.parent() {
            create_dir_0700(parent)?;
        }
        Ok(())
    }
}

/// 开发构建下若当前目录位于 Cargo 仓库内，则使用仓库内的 `.dev/` 目录
fn dev_root(cwd: &Path) -> Option<PathBuf> {
    if !cfg!(debug_assertions) {
        return None;
    }
    repo_root(cwd).map(|r| r.join(".dev"))
}

/// 从给定目录向上查找包含 Cargo.toml 的仓库根目录
fn repo_root(start: &Path) -> Option<PathBuf> {
    let mut dir = Some(start);
    while let Some(d) = dir {
        if d.join("Cargo.toml").is_file() {
            return Some(d.to_path_buf());
        }
        dir = d.parent();
    }
    None
}

/// 实现 `create_dir_0700`。
pub fn create_dir_0700(dir: &Path) -> std::io::Result<()> {
    if !dir.exists() {
        sys::create_dir_all_mode(dir, 0o700)?;
        if dir.is_dir() {
            let _ = sys::set_mode(dir, 0o700);
        }
    }
    Ok(())
}
