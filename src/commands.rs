//! 命令分发与具体实现。

use crate::cli::Commands;
use crate::config::{self, Config, Service};
use crate::error::{CliError, Result};
use crate::lock::ExclusiveLock;
use crate::logs;
use crate::paths::{Paths, PathsEnv};
use crate::proc;
use crate::state::{self, Probe, ServiceStatus};
use crate::sys;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::process::Command;

/// 将解析后的 CLI 命令分发到对应实现。
pub fn dispatch(cmd: &Commands, paths: &Paths, env: &PathsEnv) -> Result<i32> {
    match cmd {
        Commands::Paths => cmd_paths(paths),
        Commands::Validate => cmd_validate(paths),
        Commands::List { json } => cmd_list(paths, *json),
        Commands::Show { name, json } => cmd_show(paths, name, *json),
        Commands::Add {
            name,
            label,
            command,
            args,
            cwd,
            env: envs,
            env_file,
            shell,
            description,
            stop_signal,
            interactive,
        } => {
            let opts = AddOptions {
                name,
                label: label.as_deref(),
                command: command.as_deref(),
                args,
                cwd: cwd.as_deref(),
                env: envs,
                env_file: env_file.as_deref(),
                shell: *shell,
                description: description.as_deref(),
                stop_signal: stop_signal.as_deref(),
                interactive: *interactive,
            };
            cmd_add(paths, env, &opts)
        }
        Commands::Set {
            name,
            field,
            value,
            json,
            rest,
        } => cmd_set(
            paths,
            env,
            name,
            field,
            value.as_deref(),
            json.as_deref(),
            rest,
        ),
        Commands::Unset { name, field } => cmd_unset(paths, env, name, field),
        Commands::Remove {
            name,
            force,
            purge_logs,
        } => cmd_remove(paths, env, name, *force, *purge_logs),
        Commands::Edit { name, check } => cmd_edit(paths, env, name.as_deref(), *check),
        Commands::Run { name } => cmd_run(paths, env, name, true),
        Commands::Start { name, foreground } => cmd_start(paths, env, name, *foreground),
        Commands::Stop {
            name,
            all,
            timeout,
            signal,
            force,
        } => cmd_stop(
            paths,
            name.as_deref(),
            *all,
            timeout.as_deref(),
            signal.as_deref(),
            *force,
        ),
        Commands::Restart { name, foreground } => cmd_restart(paths, env, name, *foreground),
        Commands::Status { name, json } => cmd_status(paths, name.as_deref(), *json),
        Commands::Logs {
            name,
            lines,
            follow,
            clear,
            json,
        } => cmd_logs(paths, name, lines, *follow, *clear, *json),
    }
}

/// 实现 `ensure_ready`。
fn ensure_ready(paths: &Paths) -> Result<()> {
    paths
        .ensure_ready()
        .map_err(|e| CliError::runtime(format!("failed to create XDG directories: {}", e)))
}

/// 实现 `get_service`。
fn get_service<'a>(cfg: &'a Config, name: &str) -> Result<&'a Service> {
    cfg.services.get(name).ok_or_else(|| {
        CliError::not_found(format!(
            "service not found: {} (use srvctl add to add one)",
            name
        ))
    })
}

/// 实现 `probe_readonly`。
fn probe_readonly(paths: &Paths, name: &str) -> Result<Probe> {
    match state::probe_service(paths, name) {
        Probe::ConfigMismatch { recorded, current } => Err(CliError::runtime(format!(
            "state file config path mismatch (recorded: {}, current: {}); check the -c configuration path",
            recorded, current
        ))),
        Probe::Corrupt(e) => {
            eprintln!("srvctl: warning: corrupt state file (service {}): {}", name, e);
            Ok(Probe::Corrupt(e))
        }
        other => Ok(other),
    }
}

/// 实现 `print_validation`。
fn print_validation(v: &config::Validation) {
    for w in &v.warnings {
        eprintln!("warning: {}", w);
    }
    for e in &v.errors {
        eprintln!("error: {}", e);
    }
}

/// 实现 `paths` 命令。
fn cmd_paths(paths: &Paths) -> Result<i32> {
    println!("config: {}", paths.config_path.display());
    println!("config-id: {}", paths.config_id);
    println!("config-root: {}", paths.config_root.display());
    println!("state-root: {}", paths.state_root.display());
    println!("run-dir: {}", paths.run_dir.display());
    println!("logs-dir: {}", paths.logs_dir.display());
    println!("config-lock: {}", paths.config_lock.display());
    Ok(0)
}

/// 实现 `validate` 命令。
fn cmd_validate(paths: &Paths) -> Result<i32> {
    let raw = config::read_raw(paths)?;
    let cfg = config::parse_config(&raw)?;
    let v = config::validate(&cfg, &raw, paths);
    print_validation(&v);
    if !v.errors.is_empty() {
        return Err(CliError::config("configuration validation failed"));
    }
    println!("configuration is valid");
    Ok(0)
}

/// 实现 `list` 命令。
fn cmd_list(paths: &Paths, json: bool) -> Result<i32> {
    let Some(raw) = config::read_raw_optional(paths)? else {
        if json {
            println!("[]");
        } else {
            println!("no services yet; use srvctl add to add one");
        }
        return Ok(0);
    };
    let cfg = config::parse_config(&raw)?;
    let v = config::validate(&cfg, &raw, paths);
    if !v.errors.is_empty() {
        print_validation(&v);
        return Err(CliError::config("configuration validation failed"));
    }
    let mut statuses = Vec::new();
    for (name, svc) in &cfg.services {
        let probe = probe_readonly(paths, name)?;
        statuses.push(state::build_status(name, svc, &probe));
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&statuses).unwrap_or_else(|_| "[]".to_string())
        );
        return Ok(0);
    }
    if statuses.is_empty() {
        println!("no services yet; use srvctl add to add one");
        return Ok(0);
    }
    println!("{:<24} {:<10} {:<8} LABEL", "NAME", "STATE", "PID");
    for s in &statuses {
        println!(
            "{:<24} {:<10} {:<8} {}",
            s.name,
            s.state,
            s.pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string()),
            s.label
        );
    }
    Ok(0)
}

/// 服务定义的可序列化 JSON 表示。
#[derive(Serialize)]
struct ShowJson<'a> {
    /// 服务名称。
    name: &'a str,
    /// 显示标签。
    label: Option<&'a str>,
    /// 服务描述。
    description: Option<&'a str>,
    /// 要执行的子命令。
    command: &'a str,
    /// 命令参数。
    args: &'a [String],
    /// 工作目录。
    cwd: Option<&'a str>,
    /// 环境变量。
    env: &'a BTreeMap<String, String>,
    /// 环境变量文件路径。
    env_file: Option<&'a str>,
    /// 是否通过 shell 执行。
    shell: bool,
    /// 停止服务时使用的信号。
    stop_signal: Option<&'a str>,
}

/// 实现 `show` 命令。
fn cmd_show(paths: &Paths, name: &str, json: bool) -> Result<i32> {
    let (cfg, _) = config::load_validated(paths)?;
    let svc = get_service(&cfg, name)?;
    if json {
        let out = ShowJson {
            name,
            label: svc.label.as_deref(),
            description: svc.description.as_deref(),
            command: &svc.command,
            args: &svc.args,
            cwd: svc.cwd.as_deref(),
            env: &svc.env,
            env_file: svc.env_file.as_deref(),
            shell: svc.shell,
            stop_signal: svc.stop_signal.as_deref(),
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".to_string())
        );
    } else {
        println!("name: {}", name);
        println!("label: {}", svc.label.as_deref().unwrap_or("-"));
        println!("description: {}", svc.description.as_deref().unwrap_or("-"));
        println!("command: {}", svc.command);
        println!("args: {}", svc.args.join(" "));
        println!("cwd: {}", svc.cwd.as_deref().unwrap_or("~"));
        println!("env_file: {}", svc.env_file.as_deref().unwrap_or("-"));
        println!("shell: {}", svc.shell);
        println!(
            "stop_signal: {}",
            svc.stop_signal.as_deref().unwrap_or("SIGTERM")
        );
        if svc.env.is_empty() {
            println!("env: -");
        } else {
            println!("env:");
            for (k, v) in &svc.env {
                println!("  {}={}", k, v);
            }
        }
    }
    Ok(0)
}

/// 实现 `prompt_line`。
fn prompt_line(prompt: &str) -> Result<String> {
    print!("{}", prompt);
    io::stdout().flush().ok();
    let mut s = String::new();
    let n = io::stdin()
        .read_line(&mut s)
        .map_err(|e| CliError::runtime(format!("failed to read input: {}", e)))?;
    if n == 0 {
        return Err(CliError::runtime("interactive input ended; cancelled"));
    }
    while s.ends_with('\n') || s.ends_with('\r') {
        s.pop();
    }
    Ok(s)
}

/// 实现 `parse_bool`。
fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// 实现 `parse_env_cli`。
fn parse_env_cli(list: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for item in list {
        match item.split_once('=') {
            Some((k, v)) if !k.is_empty() => {
                map.insert(k.to_string(), v.to_string());
            }
            _ => {
                return Err(CliError::usage(format!(
                    "invalid --env entry (expected K=V): {:?}",
                    item
                )))
            }
        }
    }
    Ok(map)
}

/// 实现 `collect_env_interactive`。
fn collect_env_interactive(defaults: &[String]) -> Result<BTreeMap<String, String>> {
    println!("env (one K=V per line, empty line to finish):");
    if !defaults.is_empty() {
        println!("  defaults: {}", defaults.join(", "));
    }
    let default_map = parse_env_cli(defaults)?;
    let first = prompt_line("> ")?;
    if first.is_empty() {
        return Ok(default_map);
    }
    let mut map = BTreeMap::new();
    let mut line = first;
    while !line.is_empty() {
        match line.split_once('=') {
            Some((k, v)) if !k.is_empty() => {
                map.insert(k.to_string(), v.to_string());
            }
            _ => {
                eprintln!(
                    "invalid env entry (expected K=V): {:?}; please re-enter",
                    line
                );
            }
        }
        line = prompt_line("> ")?;
    }
    Ok(map)
}

/// 实现 `collect_args_interactive`。
fn collect_args_interactive(defaults: &[String]) -> Result<Vec<String>> {
    println!("args (one per line, empty line to finish):");
    if !defaults.is_empty() {
        println!("  defaults: {}", defaults.join(" "));
    }
    let first = prompt_line("> ")?;
    let mut args = Vec::new();
    if first.is_empty() {
        args.extend(defaults.iter().cloned());
    } else {
        args.push(first);
        loop {
            let l = prompt_line("> ")?;
            if l.is_empty() {
                break;
            }
            args.push(l);
        }
    }
    Ok(args)
}

/// `add` 命令解析后的选项。
struct AddOptions<'a> {
    /// 服务名称。
    name: &'a str,
    /// 显示标签。
    label: Option<&'a str>,
    /// 要执行的子命令。
    command: Option<&'a str>,
    /// 命令参数。
    args: &'a [String],
    /// 工作目录。
    cwd: Option<&'a str>,
    /// 环境变量。
    env: &'a [String],
    /// 环境变量文件路径。
    env_file: Option<&'a str>,
    /// 是否通过 shell 执行。
    shell: bool,
    /// 服务描述。
    description: Option<&'a str>,
    /// 停止服务时使用的信号。
    stop_signal: Option<&'a str>,
    /// 是否使用交互式输入。
    interactive: bool,
}

/// 实现 `add` 命令。
fn cmd_add(paths: &Paths, env: &PathsEnv, opts: &AddOptions<'_>) -> Result<i32> {
    if !config::valid_service_name(opts.name) {
        return Err(CliError::usage(format!(
            "invalid service name: {:?} (allowed characters: [a-zA-Z0-9._-]+)",
            opts.name
        )));
    }
    if let Some(sig) = opts.stop_signal {
        if config::parse_signal(sig).is_none() {
            return Err(CliError::config(format!("invalid stop_signal: {:?}", sig)));
        }
    }

    let svc = if opts.interactive {
        collect_add_interactive(env, opts)?
    } else {
        build_add_service(env, opts)?
    };

    if svc.shell && !svc.args.is_empty() {
        return Err(CliError::config("args must be empty when shell=true"));
    }

    ensure_ready(paths)?;
    let _lock = ExclusiveLock::acquire(&paths.config_lock, "waiting for config lock...")
        .map_err(|e| CliError::runtime(format!("failed to acquire config lock: {}", e)))?;

    let mut doc = if paths.config_path.exists() {
        let raw = config::read_raw(paths)?;
        let cfg = config::parse_config(&raw)?;
        if cfg.services.contains_key(opts.name) {
            return Err(CliError::usage(format!(
                "service already exists: {}",
                opts.name
            )));
        }
        config::read_doc_from_str(&raw)?
    } else {
        config::minimal_doc()
    };

    config::insert_service(&mut doc, opts.name, &svc);
    config::write_config_content(paths, &doc.to_string())?;
    println!("added {}", opts.name);
    Ok(0)
}

/// 实现 `build_add_service`。
fn build_add_service(env: &PathsEnv, opts: &AddOptions<'_>) -> Result<Service> {
    let Some(cmd) = opts.command else {
        return Err(CliError::usage(format!(
            "missing --command (or use srvctl add {} -i for interactive input)",
            opts.name
        )));
    };
    if cmd.trim().is_empty() {
        return Err(CliError::usage("--command must not be empty"));
    }

    Ok(Service {
        label: opts.label.map(str::to_string),
        description: opts.description.map(str::to_string),
        command: cmd.to_string(),
        args: opts.args.to_vec(),
        cwd: opts
            .cwd
            .map(|s| config::normalize_user_path_value(s, &env.current_dir)),
        env: parse_env_cli(opts.env)?,
        env_file: opts
            .env_file
            .map(|s| config::normalize_user_path_value(s, &env.current_dir)),
        shell: opts.shell,
        stop_signal: opts.stop_signal.map(str::to_string),
    })
}

/// 实现 `collect_add_interactive`。
fn collect_add_interactive(env: &PathsEnv, opts: &AddOptions<'_>) -> Result<Service> {
    // command（必填）
    let def_cmd = opts.command.unwrap_or("").to_string();
    let command = loop {
        let prompt = if def_cmd.is_empty() {
            "command (required): ".to_string()
        } else {
            format!("command [{}]: ", def_cmd)
        };
        let line = prompt_line(&prompt)?;
        let val = if line.is_empty() {
            def_cmd.clone()
        } else {
            line
        };
        if val.trim().is_empty() {
            eprintln!("command must not be empty");
            continue;
        }
        break val;
    };

    let args = collect_args_interactive(opts.args)?;
    let default_cwd = opts
        .cwd
        .map(str::to_string)
        .unwrap_or_else(|| env.current_dir.to_string_lossy().into_owned());
    let cwd = loop {
        let line = prompt_line(&format!("cwd [{}]: ", default_cwd))?;
        let val = if line.is_empty() {
            default_cwd.clone()
        } else {
            line
        };
        if val.trim().is_empty() {
            eprintln!("cwd must not be empty");
            continue;
        }
        break config::normalize_user_path_value(&val, &env.current_dir);
    };

    let env_map = collect_env_interactive(opts.env)?;

    let def_label = opts.label.unwrap_or(opts.name).to_string();
    let line = prompt_line(&format!("label [{}]: ", def_label))?;
    let label = if line.is_empty() { def_label } else { line };

    let def_desc = opts.description.unwrap_or("").to_string();
    let desc_prompt = if def_desc.is_empty() {
        "description: ".to_string()
    } else {
        format!("description [{}]: ", def_desc)
    };
    let line = prompt_line(&desc_prompt)?;
    let desc = if line.is_empty() { def_desc } else { line };
    let description = if desc.is_empty() { None } else { Some(desc) };

    let shell = loop {
        let def = if opts.shell { "true" } else { "false" };
        let line = prompt_line(&format!("shell [{}]: ", def))?;
        let val = if line.is_empty() {
            def.to_string()
        } else {
            line
        };
        match parse_bool(&val) {
            Some(b) => break b,
            None => eprintln!("invalid value; enter true/false/1/0"),
        }
    };

    let def_sig = opts.stop_signal.unwrap_or("SIGTERM").to_string();
    let stop_signal = loop {
        let line = prompt_line(&format!("stop_signal [{}]: ", def_sig))?;
        let val = if line.is_empty() {
            def_sig.clone()
        } else {
            line
        };
        if config::parse_signal(&val).is_some() {
            break Some(val);
        }
        eprintln!("invalid signal; enter SIGTERM/SIGINT/SIGKILL/SIGHUP");
    };

    let env_file = opts
        .env_file
        .map(|s| config::normalize_user_path_value(s, &env.current_dir));

    Ok(Service {
        label: Some(label),
        description,
        command,
        args,
        cwd: Some(cwd),
        env: env_map,
        env_file,
        shell,
        stop_signal,
    })
}

/// 对服务字段执行的变更。
enum SetAction {
    /// 设置字符串字段。
    Str(String, String),
    /// 设置布尔字段。
    Bool(String, bool),
    /// 设置参数列表。
    Args(Vec<String>),
    /// 设置单个环境变量。
    Env(String, String),
}

/// 实现 `set` 命令。
fn cmd_set(
    paths: &Paths,
    env: &PathsEnv,
    name: &str,
    field: &str,
    value: Option<&str>,
    json: Option<&str>,
    rest: &[String],
) -> Result<i32> {
    if !config::valid_service_name(name) {
        return Err(CliError::usage(format!("invalid service name: {:?}", name)));
    }
    let need_value = |field: &str| -> Result<String> {
        value
            .map(|s| s.to_string())
            .ok_or_else(|| CliError::usage(format!("field {} requires a value", field)))
    };

    let action = match field {
        "command" => SetAction::Str("command".into(), need_value("command")?),
        "cwd" => SetAction::Str(
            "cwd".into(),
            config::normalize_user_path_value(&need_value("cwd")?, &env.current_dir),
        ),
        "env_file" => SetAction::Str(
            "env_file".into(),
            config::normalize_user_path_value(&need_value("env_file")?, &env.current_dir),
        ),
        "label" => SetAction::Str("label".into(), need_value("label")?),
        "description" => SetAction::Str("description".into(), need_value("description")?),
        "stop_signal" => SetAction::Str("stop_signal".into(), need_value("stop_signal")?),
        "shell" => {
            let v = need_value("shell")?;
            match parse_bool(&v) {
                Some(b) => SetAction::Bool("shell".into(), b),
                None => {
                    return Err(CliError::usage(format!(
                        "shell must be true/false/1/0, got: {:?}",
                        v
                    )))
                }
            }
        }
        "args" => {
            if let Some(js) = json {
                let args: Vec<String> = serde_json::from_str(js).map_err(|e| {
                    CliError::usage(format!("--json parse failed (expected array of strings): {}", e))
                })?;
                SetAction::Args(args)
            } else if !rest.is_empty() {
                SetAction::Args(rest.to_vec())
            } else {
                return Err(CliError::usage(
                    "set args requires --json '[\"a\",\"b\"]' or -- <args...>",
                ));
            }
        }
        "env" => {
            return Err(CliError::usage(
                "set env is not supported; use set <name> env.<K> <value> or unset <name> env",
            ))
        }
        _ if field.starts_with("env.") => {
            let key = &field[4..];
            if key.is_empty() {
                return Err(CliError::usage("env.<K> key must not be empty"));
            }
            SetAction::Env(key.to_string(), need_value("env.<K>")?)
        }
        _ => {
            return Err(CliError::usage(format!(
                "unknown field: {} (supported: command/cwd/env_file/label/description/shell/stop_signal/args/env.<K>)",
                field
            )))
        }
    };

    ensure_ready(paths)?;
    let _lock = ExclusiveLock::acquire(&paths.config_lock, "waiting for config lock...")
        .map_err(|e| CliError::runtime(format!("failed to acquire config lock: {}", e)))?;
    let raw = config::read_raw(paths)?;
    let cfg = config::parse_config(&raw)?;
    if !cfg.services.contains_key(name) {
        return Err(CliError::not_found(format!(
            "service not found: {} (use srvctl add to add one)",
            name
        )));
    }
    let running_hint = match state::probe_service(paths, name) {
        Probe::ConfigMismatch { recorded, current } => {
            return Err(CliError::runtime(format!(
                "state file config path mismatch (recorded: {}, current: {}); check the -c configuration path",
                recorded, current
            )))
        }
        Probe::Running(_) => true,
        _ => false,
    };
    let mut doc = config::read_doc_from_str(&raw)?;
    {
        let Some(tbl) = config::get_service_table(&mut doc, name) else {
            return Err(CliError::not_found(format!("service not found: {}", name)));
        };
        match &action {
            SetAction::Str(f, v) => {
                tbl.insert(f, toml_edit::value(v.as_str()));
            }
            SetAction::Bool(f, b) => {
                tbl.insert(f, toml_edit::value(*b));
            }
            SetAction::Args(args) => config::set_args_field(tbl, args),
            SetAction::Env(k, v) => {
                let et = config::ensure_env_table(tbl);
                et.insert(k, toml_edit::value(v.as_str()));
            }
        }
    }
    let new_raw = doc.to_string();
    let new_cfg = config::parse_config(&new_raw)?;
    let v = config::validate(&new_cfg, &new_raw, paths);
    if !v.errors.is_empty() {
        print_validation(&v);
        return Err(CliError::config(
            "configuration validation failed; changes not written",
        ));
    }
    config::write_config_content(paths, &new_raw)?;
    println!("updated {}", name);
    if running_hint {
        println!("note: service is running; configuration changes will take effect after restart");
    }
    Ok(0)
}

/// `unset` 对服务字段执行的变更。
enum UnsetAction {
    /// 删除可选字段。
    Remove(String),
    /// 清空参数列表。
    ClearArgs,
    /// 清空环境变量表。
    ClearEnv,
    /// 删除单个环境变量。
    RemoveEnvKey(String),
}

/// 实现 `unset` 命令。
fn cmd_unset(paths: &Paths, _env: &PathsEnv, name: &str, field: &str) -> Result<i32> {
    if !config::valid_service_name(name) {
        return Err(CliError::usage(format!("invalid service name: {:?}", name)));
    }
    let action = match field {
        "command" => return Err(CliError::usage("command cannot be unset")),
        "label" | "description" | "cwd" | "env_file" | "stop_signal" | "shell" => {
            UnsetAction::Remove(field.to_string())
        }
        "args" => UnsetAction::ClearArgs,
        "env" => UnsetAction::ClearEnv,
        _ if field.starts_with("env.") => {
            let key = &field[4..];
            if key.is_empty() {
                return Err(CliError::usage("env.<K> key must not be empty"));
            }
            UnsetAction::RemoveEnvKey(key.to_string())
        }
        _ => {
            return Err(CliError::usage(format!(
                "unknown field: {} (supported: label/description/cwd/env_file/stop_signal/shell/args/env/env.<K>)",
                field
            )))
        }
    };

    ensure_ready(paths)?;
    let _lock = ExclusiveLock::acquire(&paths.config_lock, "waiting for config lock...")
        .map_err(|e| CliError::runtime(format!("failed to acquire config lock: {}", e)))?;
    let raw = config::read_raw(paths)?;
    let cfg = config::parse_config(&raw)?;
    if !cfg.services.contains_key(name) {
        return Err(CliError::not_found(format!(
            "service not found: {} (use srvctl add to add one)",
            name
        )));
    }
    let running_hint = matches!(state::probe_service(paths, name), Probe::Running(_));
    let mut doc = config::read_doc_from_str(&raw)?;
    {
        let Some(tbl) = config::get_service_table(&mut doc, name) else {
            return Err(CliError::not_found(format!("service not found: {}", name)));
        };
        match &action {
            UnsetAction::Remove(f) => {
                tbl.remove(f);
            }
            UnsetAction::ClearArgs => config::set_args_field(tbl, &[]),
            UnsetAction::ClearEnv => {
                tbl.remove("env");
            }
            UnsetAction::RemoveEnvKey(k) => {
                let empty = {
                    let et = config::ensure_env_table(tbl);
                    et.remove(k);
                    et.is_empty()
                };
                if empty {
                    tbl.remove("env");
                }
            }
        }
    }
    let new_raw = doc.to_string();
    let new_cfg = config::parse_config(&new_raw)?;
    let v = config::validate(&new_cfg, &new_raw, paths);
    if !v.errors.is_empty() {
        print_validation(&v);
        return Err(CliError::config(
            "configuration validation failed; changes not written",
        ));
    }
    config::write_config_content(paths, &new_raw)?;
    println!("updated {}", name);
    if running_hint {
        println!("note: service is running; configuration changes will take effect after restart");
    }
    Ok(0)
}

/// 实现 `remove` 命令。
fn cmd_remove(
    paths: &Paths,
    _env: &PathsEnv,
    name: &str,
    force: bool,
    purge_logs: bool,
) -> Result<i32> {
    if !config::valid_service_name(name) {
        return Err(CliError::usage(format!("invalid service name: {:?}", name)));
    }
    ensure_ready(paths)?;
    // 全局加锁顺序：先控制锁，后 config.lock
    let _control = proc::acquire_control_lock(paths, name)?;
    let _config_lock = ExclusiveLock::acquire(&paths.config_lock, "waiting for config lock...")
        .map_err(|e| CliError::runtime(format!("failed to acquire config lock: {}", e)))?;
    let raw = config::read_raw(paths)?;
    let cfg = config::parse_config(&raw)?;
    let Some(svc) = cfg.services.get(name).cloned() else {
        return Err(CliError::not_found(format!(
            "service not found: {} (use srvctl add to add one)",
            name
        )));
    };

    match state::probe_service(paths, name) {
        Probe::ConfigMismatch { recorded, current } => {
            return Err(CliError::runtime(format!(
                "state file config path mismatch (recorded: {}, current: {}); check the -c configuration path",
                recorded, current
            )))
        }
        Probe::Running(_) | Probe::Orphaned(_) => {
            if !force {
                return Err(CliError::runtime(format!(
                    "service {} is running or has remaining processes; stop it first or use remove --force",
                    name
                )));
            }
            proc::stop_for_remove_locked(paths, &cfg, name, &svc, true)?;
        }
        Probe::Corrupt(_) | Probe::Stale => state::delete_state_file(paths, name),
        Probe::NoRecord => {}
    }

    let mut doc = config::read_doc_from_str(&raw)?;
    let mut empty = false;
    if let Some(services) = doc.get_mut("services").and_then(|i| i.as_table_mut()) {
        services.remove(name);
        empty = services.is_empty();
    }
    if empty {
        doc.as_table_mut().remove("services");
    }
    config::write_config_content(paths, &doc.to_string())?;
    if purge_logs {
        let lp = state::log_path(paths, name);
        let _ = fs::remove_file(&lp);
    }
    println!("removed {}", name);
    Ok(0)
}

/// 实现 `edit` 命令。
fn cmd_edit(paths: &Paths, env: &PathsEnv, name: Option<&str>, check: bool) -> Result<i32> {
    if check {
        // 只读：不调用 ensure_ready，不创建目录/配置
        let raw = config::read_raw(paths)?;
        let cfg = config::parse_config(&raw)?;
        if let Some(n) = name {
            if !cfg.services.contains_key(n) {
                return Err(CliError::not_found(format!("service not found: {}", n)));
            }
        }
        let v = config::validate(&cfg, &raw, paths);
        print_validation(&v);
        if !v.errors.is_empty() {
            return Err(CliError::config("configuration validation failed"));
        }
        println!("configuration is valid");
        return Ok(0);
    }

    ensure_ready(paths)?;
    let _lock = ExclusiveLock::acquire(&paths.config_lock, "waiting for config lock...")
        .map_err(|e| CliError::runtime(format!("failed to acquire config lock: {}", e)))?;
    // 锁内重新检查并创建最小配置，避免锁前检查的覆盖竞态
    config::ensure_config_exists_locked(paths)?;

    if let Some(n) = name {
        let raw = config::read_raw(paths)?;
        let cfg = config::parse_config(&raw)?;
        if !cfg.services.contains_key(n) {
            return Err(CliError::not_found(format!(
                "service not found: {} (use srvctl add to add one)",
                n
            )));
        }
        let needle = format!("[services.{}]", n);
        if let Some(pos) = raw
            .lines()
            .position(|l| l.trim_start().starts_with(&needle))
        {
            println!("note: service {} is defined at line {}", n, pos + 1);
        }
    }

    let editor = env
        .get("VISUAL")
        .or_else(|| env.get("EDITOR"))
        .ok_or_else(|| {
            CliError::runtime("neither $VISUAL nor $EDITOR is set; cannot open editor")
        })?;
    // 按平台规则拆分编辑器命令：Windows 上反斜杠是字面量（原生路径
    // 无需转义），POSIX 词法会把反斜杠当转义符吃掉路径
    let parts = sys::split_command_line(editor);
    let Some(program) = parts.first() else {
        return Err(CliError::runtime("editor command is empty"));
    };
    let mut cmd = Command::new(program);
    cmd.args(&parts[1..]).arg(&paths.config_path);
    let status = cmd
        .status()
        .map_err(|e| CliError::runtime(format!("failed to launch editor: {}", e)))?;
    if !status.success() {
        return Err(CliError::runtime(format!(
            "editor exited with code {} (configuration kept, not validated)",
            status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".to_string())
        )));
    }

    let raw = config::read_raw(paths)?;
    let cfg = match config::parse_config(&raw) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {}", e.msg);
            return Err(CliError::config(
                "configuration validation failed (file kept; use -c to specify a backup config or run srvctl edit again to fix)",
            ));
        }
    };
    let v = config::validate(&cfg, &raw, paths);
    print_validation(&v);
    if !v.errors.is_empty() {
        return Err(CliError::config(
            "configuration validation failed (file kept; use -c to specify a backup config or run srvctl edit again to fix)",
        ));
    }
    println!("configuration is valid");
    Ok(0)
}

/// 实现 `load_runtime`。
fn load_runtime(
    paths: &Paths,
    env: &PathsEnv,
    name: &str,
) -> Result<(Config, Service, proc::Prepared)> {
    let (cfg, _) = config::load_validated(paths)?;
    let svc = get_service(&cfg, name)?.clone();
    let prepared = proc::prepare(paths, &cfg, name, &svc, &env.vars)?;
    Ok((cfg, svc, prepared))
}

/// 实现 `run` 命令。
fn cmd_run(paths: &Paths, env: &PathsEnv, name: &str, foreground: bool) -> Result<i32> {
    ensure_ready(paths)?;
    let (cfg, svc, prepared) = load_runtime(paths, env, name)?;
    if foreground {
        proc::cmd_foreground(paths, &cfg, name, &svc, &prepared)
    } else {
        proc::cmd_start_background(paths, &cfg, name, &svc, &prepared)?;
        Ok(0)
    }
}

/// 实现 `start` 命令。
fn cmd_start(paths: &Paths, env: &PathsEnv, name: &str, foreground: bool) -> Result<i32> {
    cmd_run(paths, env, name, foreground)
}

/// 实现 `restart` 命令。
fn cmd_restart(paths: &Paths, env: &PathsEnv, name: &str, foreground: bool) -> Result<i32> {
    ensure_ready(paths)?;
    let (cfg, svc, prepared) = load_runtime(paths, env, name)?;
    proc::cmd_restart(paths, &cfg, name, &svc, &prepared, foreground)
}

/// 实现 `stop` 命令。
fn cmd_stop(
    paths: &Paths,
    name: Option<&str>,
    all: bool,
    timeout: Option<&str>,
    signal: Option<&str>,
    force: bool,
) -> Result<i32> {
    ensure_ready(paths)?;
    let sig = match signal {
        Some(s) => Some(
            config::parse_signal(s)
                .ok_or_else(|| CliError::usage(format!("invalid --signal: {:?}", s)))?,
        ),
        None => None,
    };
    let timeout = match timeout {
        Some(s) => Some(
            config::parse_duration(s)
                .ok_or_else(|| CliError::usage(format!("invalid --timeout: {:?}", s)))?,
        ),
        None => None,
    };
    if all {
        if name.is_some() {
            return Err(CliError::usage("--all cannot be used with a service name"));
        }
        let (cfg, _) = config::load_validated(paths)?;
        proc::cmd_stop_all(paths, &cfg, force, sig, timeout)?;
        return Ok(0);
    }
    let Some(name) = name else {
        return Err(CliError::usage("a service name or --all is required"));
    };
    let (cfg, _) = config::load_validated(paths)?;
    let svc = get_service(&cfg, name)?.clone();
    proc::cmd_stop(paths, &cfg, name, &svc, force, sig, timeout)?;
    Ok(0)
}

/// 实现 `status` 命令。
fn cmd_status(paths: &Paths, name: Option<&str>, json: bool) -> Result<i32> {
    let (cfg, _) = config::load_validated(paths)?;
    if let Some(name) = name {
        let svc = get_service(&cfg, name)?;
        let probe = probe_readonly(paths, name)?;
        let st = state::build_status(name, svc, &probe);
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&st).unwrap_or_else(|_| "{}".to_string())
            );
        } else {
            println!("name: {}", st.name);
            println!("label: {}", st.label);
            println!("state: {}", st.state);
            println!(
                "pid: {}",
                st.pid
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "-".to_string())
            );
            println!("started_at: {}", st.started_at.as_deref().unwrap_or("-"));
            println!("uptime: {}", state::format_uptime(st.uptime_secs));
            println!("log_file: {}", st.log_file.as_deref().unwrap_or("-"));
            println!(
                "command_line: {}",
                st.command_line.as_deref().unwrap_or("-")
            );
        }
        return Ok(0);
    }

    let mut statuses: Vec<ServiceStatus> = Vec::new();
    for (n, svc) in &cfg.services {
        let probe = probe_readonly(paths, n)?;
        statuses.push(state::build_status(n, svc, &probe));
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&statuses).unwrap_or_else(|_| "[]".to_string())
        );
        return Ok(0);
    }
    if statuses.is_empty() {
        println!("no services yet; use srvctl add to add one");
        return Ok(0);
    }
    println!(
        "{:<24} {:<10} {:<8} {:<10} LABEL",
        "NAME", "STATE", "PID", "UPTIME"
    );
    for s in &statuses {
        println!(
            "{:<24} {:<10} {:<8} {:<10} {}",
            s.name,
            s.state,
            s.pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string()),
            state::format_uptime(s.uptime_secs),
            s.label
        );
    }
    Ok(0)
}

/// `logs --clear` 的 JSON 输出。
#[derive(Serialize)]
struct ClearOut {
    /// 服务名称。
    service: String,
    /// 日志是否已被清空。
    cleared: bool,
}

/// 实现 `logs` 命令。
fn cmd_logs(
    paths: &Paths,
    name: &str,
    lines: &str,
    follow: bool,
    clear: bool,
    json: bool,
) -> Result<i32> {
    if clear {
        ensure_ready(paths)?;
        let (cfg, _) = config::load_validated(paths)?;
        let _svc = get_service(&cfg, name)?;
        let _lock = proc::acquire_control_lock(paths, name)?;
        match state::probe_service(paths, name) {
            Probe::ConfigMismatch { recorded, current } => {
                return Err(CliError::runtime(format!(
                    "state file config path mismatch (recorded: {}, current: {}); check the -c configuration path",
                    recorded, current
                )))
            }
            Probe::Running(_) | Probe::Orphaned(_) => {
                return Err(CliError::runtime(format!(
                    "service {} is running (or has remaining processes); cannot clear logs",
                    name
                )))
            }
            Probe::Corrupt(_) | Probe::Stale => state::delete_state_file(paths, name),
            Probe::NoRecord => {}
        }
        let lp = state::log_path(paths, name);
        logs::truncate_log(&lp).map_err(|e| {
            CliError::runtime(format!("failed to clear log {}: {}", lp.display(), e))
        })?;
        if json {
            println!(
                "{}",
                serde_json::to_string(&ClearOut {
                    service: name.to_string(),
                    cleared: true,
                })
                .unwrap_or_else(|_| "{}".to_string())
            );
        } else {
            println!("cleared log: {}", lp.display());
        }
        return Ok(0);
    }

    let (cfg, _) = config::load_validated(paths)?;
    let _svc = get_service(&cfg, name)?;
    logs::show_logs(paths, name, lines, follow, json)
}
