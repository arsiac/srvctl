//! 配置解析、校验、插值与 TOML 编辑。

use crate::error::{CliError, Result};
use crate::paths::Paths;
use crate::sys;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use toml_edit::{DocumentMut, Item, Table, Value};

/// 常量 `MINIMAL_CONFIG`。
pub const MINIMAL_CONFIG: &str = "version = 1\n\n[settings]\n";

/// 常量 `ALLOWED_SERVICE_FIELDS`。
pub const ALLOWED_SERVICE_FIELDS: &[&str] = &[
    "label",
    "description",
    "command",
    "args",
    "cwd",
    "env",
    "env_file",
    "shell",
    "stop_signal",
];

/// 顶层配置文档。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// 配置 schema 版本。
    #[serde(default)]
    pub version: i64,
    /// 全局设置。
    #[serde(default)]
    pub settings: Settings,
    /// 以名称为键的服务配置集合。
    #[serde(default)]
    pub services: BTreeMap<String, Service>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            version: 1,
            settings: Settings::default(),
            services: BTreeMap::new(),
        }
    }
}

/// 全局配置项。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Settings {
    /// 默认停止超时时间字符串。
    #[serde(default)]
    pub stop_timeout: Option<String>,
    /// 是否通过 shell 执行。
    #[serde(default)]
    pub shell: Option<String>,
}

/// 服务定义。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Service {
    /// 显示标签。
    #[serde(default)]
    pub label: Option<String>,
    /// 服务描述。
    #[serde(default)]
    pub description: Option<String>,
    /// 要执行的子命令。
    #[serde(default)]
    pub command: String,
    /// 命令参数。
    #[serde(default)]
    pub args: Vec<String>,
    /// 工作目录。
    #[serde(default)]
    pub cwd: Option<String>,
    /// 环境变量。
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// 环境变量文件路径。
    #[serde(default)]
    pub env_file: Option<String>,
    /// 是否通过 shell 执行。
    #[serde(default)]
    pub shell: bool,
    /// 停止服务时使用的信号。
    #[serde(default)]
    pub stop_signal: Option<String>,
}

/// 实现 `valid_service_name`。
pub fn valid_service_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

/// 实现 `parse_signal`。
pub fn parse_signal(s: &str) -> Option<sys::Signal> {
    sys::parse_signal(s)
}

/// 实现 `parse_duration`。
pub fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (num, mult_ms) = if let Some(v) = s.strip_suffix("ms") {
        (v, 1u64)
    } else if let Some(v) = s.strip_suffix('s') {
        (v, 1000)
    } else if let Some(v) = s.strip_suffix('m') {
        (v, 60 * 1000)
    } else if let Some(v) = s.strip_suffix('h') {
        (v, 3600 * 1000)
    } else {
        (s, 1000)
    };
    let n: u64 = num.trim().parse().ok()?;
    Some(Duration::from_millis(n.checked_mul(mult_ms)?))
}

/// 实现 `default_stop_timeout`。
pub fn default_stop_timeout() -> Duration {
    Duration::from_secs(10)
}

/// 实现 `read_raw`。
pub fn read_raw(paths: &Paths) -> Result<String> {
    match fs::read_to_string(&paths.config_path) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(CliError::config(format!(
            "configuration not found: {} (use srvctl add to create one)",
            paths.config_path.display()
        ))),
        Err(e) => Err(CliError::config(format!(
            "failed to read configuration {}: {}",
            paths.config_path.display(),
            e
        ))),
    }
}

/// 实现 `read_raw_optional`。
pub fn read_raw_optional(paths: &Paths) -> Result<Option<String>> {
    match fs::read_to_string(&paths.config_path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(CliError::config(format!(
            "failed to read configuration {}: {}",
            paths.config_path.display(),
            e
        ))),
    }
}

/// 实现 `parse_config`。
pub fn parse_config(raw: &str) -> Result<Config> {
    toml::from_str::<Config>(raw)
        .map_err(|e| CliError::config(format!("failed to parse configuration: {}", e)))
}

/// 读取并做完整校验（error 级别失败即返回配置错误 3）
pub fn load_validated(paths: &Paths) -> Result<(Config, String)> {
    let raw = read_raw(paths)?;
    let cfg = parse_config(&raw)?;
    let v = validate(&cfg, &raw, paths);
    if !v.errors.is_empty() {
        return Err(CliError::config(format!(
            "configuration validation failed:\n  - {}",
            v.errors.join("\n  - ")
        )));
    }
    Ok((cfg, raw))
}

/// 实现 `read_doc_from_str`。
pub fn read_doc_from_str(raw: &str) -> Result<DocumentMut> {
    raw.parse::<DocumentMut>()
        .map_err(|e| CliError::config(format!("failed to parse configuration: {}", e)))
}

/// 静态变量 `TMP_COUNTER`。
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 实现 `write_atomic`。
pub fn write_atomic(path: &Path, content: &str) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".to_string());
    let n = TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let tmp = parent.join(format!(".{}.tmp.{}.{}", file_name, std::process::id(), n));
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        sys::open_with_mode(&mut opts, 0o600);
        let mut f = opts.open(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.flush().ok();
    }
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// 实现 `write_config_content`。
pub fn write_config_content(paths: &Paths, content: &str) -> Result<()> {
    write_atomic(&paths.config_path, content).map_err(|e| {
        CliError::runtime(format!(
            "failed to write configuration {}: {}",
            paths.config_path.display(),
            e
        ))
    })
}

/// 在持有 config.lock 的临界区内调用：配置不存在则创建最小配置
pub fn ensure_config_exists_locked(paths: &Paths) -> Result<()> {
    if !paths.config_path.exists() {
        write_config_content(paths, MINIMAL_CONFIG)?;
    }
    Ok(())
}

/// 常量 `DOLLAR_SENTINEL`。
const DOLLAR_SENTINEL: char = '\u{1}';

/// 实现 `protect_dollars`。
fn protect_dollars(s: &str) -> String {
    s.replace("$$", &DOLLAR_SENTINEL.to_string())
}

/// 实现 `restore_dollars`。
fn restore_dollars(s: &str) -> String {
    s.replace(DOLLAR_SENTINEL, "$")
}

/// 实现 `expand_tilde`。
pub fn expand_tilde(s: &str, home: &Path) -> String {
    let home = home.to_string_lossy();
    if s == "~" {
        home.into_owned()
    } else if let Some(rest) = strip_home_prefix(s) {
        format!("{}/{}", home.trim_end_matches(['/', '\\']), rest)
    } else {
        s.to_string()
    }
}

/// 去掉主目录前缀，返回相对部分。
///
/// Windows 上除 `~/` 外也接受 `~\\`。
fn strip_home_prefix(s: &str) -> Option<&str> {
    #[cfg(windows)]
    {
        s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\"))
    }
    #[cfg(not(windows))]
    {
        s.strip_prefix("~/")
    }
}

/// 校验时的静态替换：~ 展开 + 保护 $$ 哨兵后替换 ${config_dir}，不展开 ${env:...}
pub fn static_expand_path(s: &str, config_dir: &Path, home: &Path) -> String {
    let with_tilde = expand_tilde(s, home);
    let protected = protect_dollars(&with_tilde);
    let cfg_dir = config_dir.to_string_lossy();
    let replaced = protected.replace("${config_dir}", &cfg_dir);
    restore_dollars(&replaced)
}

/// 实现 `contains_unresolved`。
fn contains_unresolved(s: &str) -> bool {
    // 仅 ${env:...} 无法静态确定；$${...} 已转义为字面量，不视为占位符
    s.contains("${env:")
}

/// 实现 `resolve_rel_config`。
fn resolve_rel_config(s: &str, config_dir: &Path) -> PathBuf {
    let p = Path::new(s);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        config_dir.join(p)
    }
}

/// 包含错误与警告的校验结果。
pub struct Validation {
    /// 校验错误信息列表。
    pub errors: Vec<String>,
    /// 校验警告信息列表。
    pub warnings: Vec<String>,
}

/// 实现 `validate`。
pub fn validate(cfg: &Config, raw: &str, paths: &Paths) -> Validation {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    if cfg.version != 1 {
        errors.push(format!(
            "unsupported configuration version: {} (only version 1 is supported)",
            cfg.version
        ));
    }
    if let Some(st) = &cfg.settings.stop_timeout {
        if parse_duration(st).is_none() {
            errors.push(format!("invalid settings.stop_timeout: {:?}", st));
        }
    }
    if let Some(sh) = &cfg.settings.shell {
        if sh.trim().is_empty() {
            errors.push("settings.shell must not be empty".to_string());
        }
    }

    for (name, svc) in &cfg.services {
        if !valid_service_name(name) {
            errors.push(format!(
                "invalid service name: {:?} (allowed characters: [a-zA-Z0-9._-]+)",
                name
            ));
        }
        if svc.command.trim().is_empty() {
            errors.push(format!("service {}: command must not be empty", name));
        }
        if svc.shell && !svc.args.is_empty() {
            errors.push(format!(
                "service {}: args must be empty when shell=true ({} provided)",
                name,
                svc.args.len()
            ));
        }
        if let Some(sig) = &svc.stop_signal {
            if parse_signal(sig).is_none() {
                errors.push(format!(
                    "service {}: invalid stop_signal: {:?} (supported: SIGTERM/SIGINT/SIGKILL/SIGHUP)",
                    name, sig
                ));
            }
        }
        if let Some(ef) = &svc.env_file {
            let expanded = static_expand_path(ef, &paths.config_dir, &paths.home);
            if !contains_unresolved(&expanded) {
                let p = resolve_rel_config(&expanded, &paths.config_dir);
                if !p.exists() {
                    errors.push(format!(
                        "service {}: env_file not found: {}",
                        name,
                        p.display()
                    ));
                }
            }
        }
        if let Some(cwd) = &svc.cwd {
            let expanded = static_expand_path(cwd, &paths.config_dir, &paths.home);
            if !contains_unresolved(&expanded) {
                let p = resolve_rel_config(&expanded, &paths.config_dir);
                if !p.is_dir() {
                    warnings.push(format!(
                        "service {}: cwd directory not found: {}",
                        name,
                        p.display()
                    ));
                }
            }
        }
    }

    // 未知字段检查（在 toml_edit 层，产生 warning）
    if let Ok(doc) = raw.parse::<DocumentMut>() {
        for (k, _) in doc.iter() {
            if !["version", "settings", "services"].contains(&k) {
                warnings.push(format!("unknown top-level field: {}", k));
            }
        }
        if let Some(settings) = doc.get("settings").and_then(|i| i.as_table()) {
            for (k, _) in settings.iter() {
                if !["stop_timeout", "shell"].contains(&k) {
                    warnings.push(format!("unknown settings field: {}", k));
                }
            }
        }
        if let Some(services) = doc.get("services").and_then(|i| i.as_table()) {
            for (sname, item) in services.iter() {
                if let Some(tbl) = item.as_table() {
                    for (k, _) in tbl.iter() {
                        if !ALLOWED_SERVICE_FIELDS.contains(&k) {
                            warnings.push(format!("service {}: unknown field {}", sname, k));
                        }
                    }
                }
            }
        }
    }

    Validation { errors, warnings }
}

/// 运行时变量插值所用的上下文。
pub struct InterpCtx<'a> {
    /// 配置文件所在目录。
    pub config_dir: &'a Path,
    /// 进程环境变量快照。
    pub vars: &'a BTreeMap<String, String>,
}

/// 查找环境变量：Windows 上键不区分大小写，其他平台精确匹配。
fn env_lookup(vars: &BTreeMap<String, String>, key: &str) -> Option<String> {
    #[cfg(windows)]
    {
        vars.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.clone())
    }
    #[cfg(not(windows))]
    {
        vars.get(key).cloned()
    }
}

/// 实现 `interpolate`。
pub fn interpolate(s: &str, ctx: &InterpCtx) -> std::result::Result<String, String> {
    let protected = protect_dollars(s);
    let bytes = protected.as_bytes();
    let mut out = String::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        if let Some(rel) = protected[pos..].find("${") {
            let start = pos + rel;
            out.push_str(&protected[pos..start]);
            let rest = &protected[start + 2..];
            let Some(end_rel) = rest.find('}') else {
                return Err(format!("unclosed interpolation placeholder: {}", s));
            };
            let spec = &rest[..end_rel];
            if spec == "config_dir" {
                out.push_str(&ctx.config_dir.to_string_lossy());
            } else if let Some(env_spec) = spec.strip_prefix("env:") {
                let (name, default) = match env_spec.split_once(":-") {
                    Some((n, d)) => (n, Some(d)),
                    None => (env_spec, None),
                };
                if name.is_empty() {
                    return Err(format!("invalid interpolation placeholder: ${{{}}}", spec));
                }
                let looked = env_lookup(ctx.vars, name);
                let value = match looked.as_deref() {
                    Some(v) if !v.is_empty() || default.is_none() => Some(v),
                    _ => None,
                };
                match value {
                    Some(v) => out.push_str(v),
                    None => {
                        if let Some(d) = default {
                            out.push_str(d);
                        } else {
                            return Err(format!("environment variable {} is not defined", name));
                        }
                    }
                }
            } else {
                return Err(format!(
                    "unsupported interpolation placeholder: ${{{}}}",
                    spec
                ));
            }
            pos = start + 2 + end_rel + 1;
        } else {
            out.push_str(&protected[pos..]);
            break;
        }
    }
    Ok(restore_dollars(&out))
}

/// 实现 `static_expand_str_for_runtime`。
pub fn static_expand_str_for_runtime(
    s: &str,
    ctx: &InterpCtx,
    home: &Path,
    do_tilde: bool,
) -> std::result::Result<String, String> {
    let step1 = if do_tilde {
        expand_tilde(s, home)
    } else {
        s.to_string()
    };
    interpolate(&step1, ctx)
}

/// 已完全解析、可直接执行的服务配置。
pub struct ResolvedService {
    /// 要执行的子命令。
    pub command: String,
    /// 命令参数。
    pub args: Vec<String>,
    /// 环境变量。
    pub env: BTreeMap<String, String>,
    /// 工作目录。
    pub cwd: PathBuf,
    /// 环境变量文件路径。
    pub env_file: Option<PathBuf>,
    /// 是否通过 shell 执行。
    pub shell: bool,
    /// shell=true 时使用的 shell 解释器。
    pub shell_bin: Option<String>,
    /// 默认停止超时时间字符串。
    pub stop_timeout: Duration,
    /// 渲染后的命令行。
    pub command_line: String,
}

/// 实现 `resolve_service`。
pub fn resolve_service(
    paths: &Paths,
    cfg: &Config,
    name: &str,
    svc: &Service,
    vars: &BTreeMap<String, String>,
) -> std::result::Result<ResolvedService, String> {
    let ctx = InterpCtx {
        config_dir: &paths.config_dir,
        vars,
    };

    let mut args = Vec::with_capacity(svc.args.len());
    for a in &svc.args {
        args.push(interpolate(a, &ctx).map_err(|e| format!("service {}: args: {}", name, e))?);
    }
    let mut env = BTreeMap::new();
    for (k, v) in &svc.env {
        env.insert(
            k.clone(),
            interpolate(v, &ctx).map_err(|e| format!("service {}: env.{}: {}", name, k, e))?,
        );
    }

    // cwd：默认 ~
    let cwd_raw = svc.cwd.clone().unwrap_or_else(|| "~".to_string());
    let cwd_exp = static_expand_str_for_runtime(&cwd_raw, &ctx, &paths.home, true)
        .map_err(|e| format!("service {}: cwd: {}", name, e))?;
    let cwd_path = resolve_rel_config(&cwd_exp, &paths.config_dir);
    if !cwd_path.is_dir() {
        return Err(format!(
            "service {}: cwd does not exist or is not a directory: {}",
            name,
            cwd_path.display()
        ));
    }

    let env_file_path = match &svc.env_file {
        Some(ef) => {
            let exp = static_expand_str_for_runtime(ef, &ctx, &paths.home, true)
                .map_err(|e| format!("service {}: env_file: {}", name, e))?;
            let p = resolve_rel_config(&exp, &paths.config_dir);
            if !p.exists() {
                return Err(format!(
                    "service {}: env_file not found: {}",
                    name,
                    p.display()
                ));
            }
            Some(p)
        }
        None => None,
    };

    if let Some(s) = &svc.stop_signal {
        if parse_signal(s).is_none() {
            return Err(format!("service {}: invalid stop_signal: {}", name, s));
        }
    }
    let stop_timeout = match &cfg.settings.stop_timeout {
        Some(s) => {
            parse_duration(s).ok_or_else(|| format!("invalid settings.stop_timeout: {}", s))?
        }
        None => default_stop_timeout(),
    };

    let shell_bin = if svc.shell {
        // Windows 上不取 $SHELL：Git Bash/MSYS 常把 SHELL 设为 /bin/sh，
        // 与平台化的 /C 参数不兼容；只认显式配置或平台默认解释器（cmd.exe）。
        #[cfg(windows)]
        let shell_from_env: Option<String> = None;
        #[cfg(not(windows))]
        let shell_from_env = env_lookup(vars, "SHELL");
        Some(
            cfg.settings
                .shell
                .clone()
                .or(shell_from_env)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(sys::default_shell),
        )
    } else {
        None
    };

    let command_line = if svc.shell || args.is_empty() {
        svc.command.clone()
    } else {
        format!("{} {}", svc.command, args.join(" "))
    };

    Ok(ResolvedService {
        command: svc.command.clone(),
        args,
        env,
        cwd: cwd_path,
        env_file: env_file_path,
        shell: svc.shell,
        shell_bin,
        stop_timeout,
        command_line,
    })
}

/// 合并环境：继承进程环境 < env_file < 显式 env
pub fn build_runtime_env(
    vars: &BTreeMap<String, String>,
    resolved: &ResolvedService,
) -> std::result::Result<BTreeMap<String, String>, String> {
    let mut env = vars.clone();
    if let Some(ef) = &resolved.env_file {
        let iter = dotenvy::from_path_iter(ef)
            .map_err(|e| format!("failed to parse env_file {}: {}", ef.display(), e))?;
        for item in iter {
            let (k, v) =
                item.map_err(|e| format!("failed to parse env_file {}: {}", ef.display(), e))?;
            sys::env_insert(&mut env, &k, v);
        }
    }
    for (k, v) in &resolved.env {
        sys::env_insert(&mut env, k, v.clone());
    }
    Ok(env)
}

/// 实现 `minimal_doc`。
pub fn minimal_doc() -> DocumentMut {
    MINIMAL_CONFIG
        .parse::<DocumentMut>()
        .expect("minimal config valid")
}

/// 实现 `string_array_item`。
fn string_array_item(args: &[String]) -> Item {
    let mut arr = toml_edit::Array::new();
    for a in args {
        arr.push(a.as_str());
    }
    Item::Value(Value::Array(arr))
}

/// 实现 `set_args_field`。
pub fn set_args_field(tbl: &mut Table, args: &[String]) {
    tbl.insert("args", string_array_item(args));
}

/// 取得服务 env 子表；遇到内联表 `env = { ... }` 时转换为标准表
pub fn ensure_env_table(svc_tbl: &mut Table) -> &mut Table {
    let is_table = svc_tbl
        .get("env")
        .map(|i| i.as_table().is_some())
        .unwrap_or(false);
    if is_table {
        return svc_tbl.get_mut("env").unwrap().as_table_mut().unwrap();
    }
    let mut t = Table::new();
    t.set_implicit(false);
    if let Some(item) = svc_tbl.get("env") {
        if let Some(inline) = item.as_value().and_then(|v| v.as_inline_table()) {
            for (k, v) in inline.iter() {
                if let Some(s) = v.as_str() {
                    t.insert(k, toml_edit::value(s));
                }
            }
        }
    }
    svc_tbl.insert("env", Item::Table(t));
    svc_tbl.get_mut("env").unwrap().as_table_mut().unwrap()
}

/// 实现 `env_table`。
fn env_table(env: &BTreeMap<String, String>) -> Table {
    let mut t = Table::new();
    for (k, v) in env {
        t.insert(k, toml_edit::value(v.as_str()));
    }
    t
}

/// 实现 `service_to_table`。
pub fn service_to_table(svc: &Service) -> Table {
    let mut t = Table::new();
    if let Some(v) = &svc.label {
        t.insert("label", toml_edit::value(v.as_str()));
    }
    if let Some(v) = &svc.description {
        t.insert("description", toml_edit::value(v.as_str()));
    }
    t.insert("command", toml_edit::value(svc.command.as_str()));
    if !svc.args.is_empty() {
        t.insert("args", string_array_item(&svc.args));
    }
    if let Some(v) = &svc.cwd {
        t.insert("cwd", toml_edit::value(v.as_str()));
    }
    t.insert("shell", toml_edit::value(svc.shell));
    if let Some(v) = &svc.env_file {
        t.insert("env_file", toml_edit::value(v.as_str()));
    }
    if let Some(v) = &svc.stop_signal {
        t.insert("stop_signal", toml_edit::value(v.as_str()));
    }
    if !svc.env.is_empty() {
        let mut et = env_table(&svc.env);
        et.set_implicit(false);
        t.insert("env", Item::Table(et));
    }
    t
}

/// 实现 `ensure_services_table`。
pub fn ensure_services_table(doc: &mut DocumentMut) -> &mut Table {
    let root = doc.as_table_mut();
    if !root.contains_key("services") {
        let mut t = Table::new();
        t.set_implicit(true);
        root.insert("services", Item::Table(t));
    }
    root.get_mut("services")
        .and_then(|i| i.as_table_mut())
        .expect("services is table")
}

/// 实现 `insert_service`。
pub fn insert_service(doc: &mut DocumentMut, name: &str, svc: &Service) {
    let services = ensure_services_table(doc);
    services.insert(name, Item::Table(service_to_table(svc)));
}

/// 实现 `get_service_table`。
pub fn get_service_table<'a>(doc: &'a mut DocumentMut, name: &str) -> Option<&'a mut Table> {
    doc.get_mut("services")?
        .as_table_mut()?
        .get_mut(name)?
        .as_table_mut()
}

/// 把用户传入的 cwd/env_file 相对路径（普通相对路径）按调用时当前目录转为绝对路径
pub fn normalize_user_path_value(s: &str, cwd: &Path) -> String {
    let is_tilde = s == "~" || s.starts_with("~/");
    let has_placeholder = s.contains("${");
    if is_tilde || has_placeholder || Path::new(s).is_absolute() {
        s.to_string()
    } else {
        crate::paths::normalize_abs(Path::new(s), cwd)
            .to_string_lossy()
            .into_owned()
    }
}
