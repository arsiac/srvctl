//! srvctl CLI 集成测试。
//!
//! 平台说明：命令构造、路径期望、信号发送等平台差异统一放在
//! `tests/common/mod.rs` 中；用例本身尽量跨平台共享。少数语义在某个
//! 平台上无法等价表达（Unix 权限位、符号链接、忽略终止信号、特定的
//! 信号退出码），这些断言用 `cfg(unix)` 标注并在原地说明原因。

mod common;

#[cfg(unix)]
use common::ignore_term_sleep_cmd;
use common::{
    background_child_sleep_cmd, echo_args_cmd, echo_env_sleep_cmd, echo_sleep_cmd,
    editor_body_exit_code, editor_body_insert_description, editor_body_slow_insert_description,
    editor_body_write_broken, force_kill_only, interrupt, shell_cmd, sleep_cmd,
    spawn_process_group_leader, wait_with_timeout, write_editor_script,
};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_srvctl")
}

/// 未设置任何路径变量时的期望路径（由 dirs 依据 HOME 解析）
///
/// 仅 Unix 可用：Windows 的 Known Folder 由系统决定，无法在测试中
/// 重定向到临时目录。macOS 与 Linux 的默认目录不同（macOS 走
/// `~/Library/Application Support`），需分别断言。
#[cfg(all(unix, target_os = "linux"))]
fn expected_default_paths(home: &Path) -> (PathBuf, PathBuf) {
    (
        home.join(".config").join("srvctl").join("config.toml"),
        home.join(".local").join("state").join("srvctl"),
    )
}

/// macOS 上的期望路径：dirs 的 config/data_local 均为
/// `~/Library/Application Support`，状态根在其下 `state/`。
#[cfg(all(unix, target_os = "macos"))]
fn expected_default_paths(home: &Path) -> (PathBuf, PathBuf) {
    let base = home
        .join("Library")
        .join("Application Support")
        .join("srvctl");
    (base.join("config.toml"), base.join("state"))
}

struct Ctx {
    temp: TempDir,
    root: PathBuf,
    home: PathBuf,
    config_home: PathBuf,
    state_home: PathBuf,
    /// 显式指定的配置文件（通过 -c 传入），位于临时目录内。
    config_file: PathBuf,
}

impl Ctx {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        // macOS 上 /var 是指向 /private/var 的符号链接：子进程的 getcwd()
        // 返回内核解析后的物理路径，与程序按当前目录拼接出的绝对路径
        // 比较时需保持一致。Windows 不 canonicalize：会引入 \\?\ 前缀。
        #[cfg(target_os = "macos")]
        let root = std::fs::canonicalize(&root).unwrap();
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        // 路径只由 dirs 解析（依据 HOME），不注入 XDG_* 变量
        let config_home = home.join(".config");
        let state_home = home.join(".local").join("state");
        // 配置文件显式指定，避免依赖各平台的默认目录解析
        let config_file = root.join("config.toml");
        Ctx {
            temp,
            root,
            home,
            config_home,
            state_home,
            config_file,
        }
    }

    fn cmd_full(&self, args: &[&str], extra_env: &[(&str, &str)], cwd: Option<&Path>) -> Command {
        let mut c = Command::new(bin());
        c.env_clear();
        c.env("HOME", &self.home);
        // Windows 上 dirs 依据 USERPROFILE / APPDATA / LOCALAPPDATA 解析
        c.env("USERPROFILE", &self.home);
        c.env("APPDATA", self.config_home.to_string_lossy().into_owned());
        c.env(
            "LOCALAPPDATA",
            self.state_home.to_string_lossy().into_owned(),
        );
        // 显式指定配置/状态目录：macOS 的默认配置目录（~/Library/Application
        // Support）与测试断言的临时目录不一致，用覆盖变量统一隔离
        c.env("SRVCTL_CONFIG_HOME", &self.config_home);
        // 显式指定状态目录，保证状态与日志落在临时目录内（跨平台一致）
        c.env("SRVCTL_STATE_HOME", &self.state_home);
        if let Ok(path) = std::env::var("PATH") {
            c.env("PATH", path);
        }
        // Windows 上 $SHELL 被忽略（Git Bash 的 /bin/sh 与 /C 不兼容），
        // 这里仍按平台设置，便于覆盖"取 $SHELL"的解析路径
        if cfg!(windows) {
            c.env("SHELL", "cmd.exe");
        } else {
            c.env("SHELL", "/bin/sh");
        }
        for (k, v) in extra_env {
            c.env(k, v);
        }
        c.current_dir(cwd.unwrap_or(&self.root));
        c.args(args);
        c
    }

    /// 带显式配置文件（-c）的命令。
    fn cmd_with_config(
        &self,
        args: &[&str],
        extra_env: &[(&str, &str)],
        cwd: Option<&Path>,
    ) -> Command {
        // -c 是全局参数，必须放在子命令之前
        let mut with_config = Command::new(bin());
        with_config
            .env_clear()
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("APPDATA", self.config_home.to_string_lossy().into_owned())
            .env(
                "LOCALAPPDATA",
                self.state_home.to_string_lossy().into_owned(),
            )
            // 与 cmd_full 一致：显式隔离配置/状态目录（macOS 的默认
            // 配置目录与测试断言不一致，用覆盖变量统一）
            .env("SRVCTL_CONFIG_HOME", &self.config_home)
            .env("SRVCTL_STATE_HOME", &self.state_home);
        if let Ok(path) = std::env::var("PATH") {
            with_config.env("PATH", path);
        }
        // Windows 上 $SHELL 被忽略，按平台设置以便覆盖解析路径
        if cfg!(windows) {
            with_config.env("SHELL", "cmd.exe");
        } else {
            with_config.env("SHELL", "/bin/sh");
        }
        for (k, v) in extra_env {
            with_config.env(k, v);
        }
        with_config.current_dir(cwd.unwrap_or(&self.root));
        with_config.arg("-c");
        with_config.arg(&self.config_file);
        with_config.args(args);
        with_config
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd_with_config(args, &[], None).output().unwrap()
    }

    fn run_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        self.cmd_with_config(args, extra_env, None)
            .output()
            .unwrap()
    }

    fn run_cwd(&self, args: &[&str], cwd: &Path) -> Output {
        self.cmd_with_config(args, &[], Some(cwd)).output().unwrap()
    }

    /// 不带 -c 的命令（用于验证默认路径解析与配置选择优先级）。
    fn run_raw(&self, args: &[&str]) -> Output {
        self.cmd_full(args, &[], None).output().unwrap()
    }

    /// 不带 -c、且带额外环境变量的命令。
    fn run_raw_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        self.cmd_full(args, extra_env, None).output().unwrap()
    }

    fn run_stdin(&self, args: &[&str], input: &str) -> Output {
        let mut child = self
            .cmd_with_config(args, &[], None)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        drop(child.stdin.take());
        child.wait_with_output().unwrap()
    }

    /// 显式指定的配置文件路径（-c）。
    fn config_path(&self) -> PathBuf {
        self.config_file.clone()
    }

    /// 状态根目录（由 paths 输出推导，跨平台一致）。
    ///
    /// 目录结构为 `<状态根>/run/<config-id>`，因此向上两级才是状态根。
    fn state_dir(&self) -> PathBuf {
        self.run_dir()
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| self.state_home.join("srvctl"))
    }

    fn paths_output(&self) -> String {
        let out = self.run(&["paths"]);
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn run_dir(&self) -> PathBuf {
        let text = self.paths_output();
        let line = text
            .lines()
            .find_map(|l| l.strip_prefix("run-dir: "))
            .expect("run-dir line");
        PathBuf::from(line)
    }

    fn logs_dir(&self) -> PathBuf {
        let text = self.paths_output();
        let line = text
            .lines()
            .find_map(|l| l.strip_prefix("logs-dir: "))
            .expect("logs-dir line");
        PathBuf::from(line)
    }

    fn add_sleep(&self, name: &str, secs: u32) {
        let (cmd, cmd_args) = sleep_cmd(secs);
        let mut args: Vec<String> = vec!["add".into(), name.into(), "--command".into(), cmd];
        for a in cmd_args {
            args.push("--arg".into());
            args.push(a);
        }
        args.push("--cwd".into());
        args.push(self.root.to_string_lossy().into_owned());
        let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let out = self.run(&refs);
        assert!(
            out.status.success(),
            "add failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn start(&self, name: &str) -> Output {
        self.run(&["start", name])
    }

    fn stop_ok(&self, name: &str) {
        let out = self.run(&["stop", name]);
        assert!(
            out.status.success(),
            "stop failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

impl Drop for Ctx {
    fn drop(&mut self) {
        let _ = self
            .cmd_with_config(&["stop", "--all", "--force"], &[], None)
            .output();
        let _ = self.temp.path().to_path_buf();
    }
}

/// 取文件权限位（仅 Unix 有权限位概念）。
#[cfg(unix)]
fn file_mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p).unwrap().permissions().mode() & 0o777
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap_or(-1)
}

fn wait_until<F: Fn() -> bool>(timeout: Duration, f: F) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    false
}

// 平台差异：默认目录断言按 Linux 与 macOS 分别定义（expected_default_paths），
// 其他 Unix 目标的 dirs 语义未验证，限定这两个平台
#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn paths_no_side_effects_and_fallbacks() {
    let ctx = Ctx::new();
    // 不带 -c 且不带状态覆盖，验证平台默认路径解析：用独立命令构造
    let mut c = Command::new(bin());
    c.env_clear();
    c.env("HOME", &ctx.home);
    if let Ok(path) = std::env::var("PATH") {
        c.env("PATH", path);
    }
    c.current_dir(&ctx.root);
    c.args(["paths"]);
    let out = c.output().unwrap();
    assert!(out.status.success());
    let text = stdout(&out);
    assert!(text.contains("config-id: "));
    assert!(text.contains("config-lock: "));
    let (default_config, _) = expected_default_paths(&ctx.home);
    assert!(text.contains(&default_config.to_string_lossy().to_string()));
    assert!(
        !ctx.config_home.join("srvctl").exists(),
        "paths must not create config directory"
    );
    assert!(
        !ctx.state_home.join("srvctl").exists(),
        "paths must not create state directory"
    );

    // 路径仅由 dirs 解析（依据 HOME），不依赖 XDG_* 环境变量；
    // 各平台默认目录不同，期望路径由 expected_default_paths 给出
    let (expected_config, expected_state) = expected_default_paths(&ctx.home);
    assert!(text.contains(&format!("config: {}", expected_config.display())));
    assert!(text.contains(&format!("state-root: {}", expected_state.display())));
    assert!(!ctx.home.join(".config").exists());
    assert!(!ctx.home.join(".local").exists());
}

#[test]
fn missing_config_and_readonly_zero_side_effects() {
    let ctx = Ctx::new();

    let out = ctx.run(&["list"]);
    assert_eq!(code(&out), 0);
    assert!(stdout(&out).contains("no services yet"));
    let out = ctx.run(&["list", "--json"]);
    assert_eq!(code(&out), 0);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v, serde_json::json!([]));

    for args in [
        vec!["validate"],
        vec!["show", "x"],
        vec!["status"],
        vec!["status", "x"],
        vec!["logs", "x"],
        vec!["edit", "--check"],
    ] {
        let out = ctx.run(&args);
        assert_eq!(code(&out), 3, "args {:?}: {}", args, stderr(&out));
        assert!(stderr(&out).contains("configuration not found"));
    }
    assert!(!ctx.config_home.join("srvctl").exists());
    assert!(!ctx.state_home.join("srvctl").exists());

    // 写/运行命令：配置缺失退出码 3 且不创建配置文件（仅可留下目录骨架）
    for args in [
        vec!["set", "x", "label", "y"],
        vec!["unset", "x", "label"],
        vec!["remove", "x"],
        vec!["start", "x"],
        vec!["stop", "x"],
    ] {
        let out = ctx.run(&args);
        assert_eq!(code(&out), 3, "args {:?}: {}", args, stderr(&out));
        assert!(!ctx.config_path().exists());
    }

    // add 缺 command 参数校验失败不留下空配置
    let out = ctx.run(&["add", "svc"]);
    assert_eq!(code(&out), 2);
    assert!(!ctx.config_path().exists());
    assert!(stderr(&out).contains("--command"));
}

#[test]
fn add_show_list_and_aliases() {
    let ctx = Ctx::new();
    let (cmd, cmd_args) = sleep_cmd(30);
    let mut add: Vec<String> = vec![
        "add".into(),
        "svc".into(),
        "--label".into(),
        "My Service".into(),
        "--description".into(),
        "desc".into(),
        "--command".into(),
        cmd.clone(),
    ];
    for a in &cmd_args {
        add.push("--arg".into());
        add.push(a.clone());
    }
    add.push("--cwd".into());
    add.push(ctx.root.to_string_lossy().into_owned());
    add.push("--env".into());
    add.push("A=B".into());
    add.push("--env".into());
    add.push("EMPTY=".into());
    add.push("--stop-signal".into());
    add.push("SIGINT".into());
    let add_refs: Vec<&str> = add.iter().map(|s| s.as_str()).collect();
    let out = ctx.run(&add_refs);
    assert!(out.status.success(), "{}", stderr(&out));
    let out = ctx.run(&["validate"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));

    let out = ctx.run(&["show", "svc", "--json"]);
    assert_eq!(code(&out), 0);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["name"], "svc");
    assert_eq!(v["label"], "My Service");
    assert_eq!(v["description"], "desc");
    assert_eq!(v["command"], cmd);
    assert_eq!(v["args"], serde_json::json!(cmd_args));
    assert_eq!(v["cwd"], ctx.root.to_string_lossy().to_string());
    assert_eq!(v["env"]["A"], "B");
    assert_eq!(v["env"]["EMPTY"], "");
    assert_eq!(v["shell"], false);
    assert_eq!(v["stop_signal"], "SIGINT");
    assert_eq!(v["env_file"], serde_json::Value::Null);

    let out = ctx.run(&["list", "--json"]);
    let arr: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let item = &arr[0];
    assert_eq!(item["name"], "svc");
    assert_eq!(item["label"], "My Service");
    assert_eq!(item["state"], "stopped");
    assert!(item["pid"].is_null());
    assert!(item["pgid"].is_null());
    assert!(item["started_at"].is_null());
    assert!(item["uptime_secs"].is_null());
    assert!(item["log_file"].is_null());
    assert!(item["command_line"].is_null());

    let ls = ctx.run(&["ls", "--json"]);
    let ls_v: serde_json::Value = serde_json::from_str(&stdout(&ls)).unwrap();
    assert_eq!(ls_v, arr);
}

#[test]
fn add_shell_args_reject_and_interactive_defaults() {
    let ctx = Ctx::new();
    let out = ctx.run(&["add", "bad", "--command", "echo x", "--shell", "--arg", "y"]);
    assert_eq!(code(&out), 3);
    assert!(!ctx.config_path().exists());

    // 交互式：命令行参数作为默认值，连续回车采用默认
    let input = "\n\n\n\n\n\n\n\n"; // 依次为 command、args、cwd、env、label、description、shell、stop_signal
    let (sh, sh_args) = shell_cmd("echo hi");
    let mut add: Vec<String> = vec![
        "add".into(),
        "isvc".into(),
        "-i".into(),
        "--command".into(),
        sh.clone(),
    ];
    for a in &sh_args {
        add.push("--arg".into());
        add.push(a.clone());
    }
    let add_refs: Vec<&str> = add.iter().map(|s| s.as_str()).collect();
    let out = ctx.run_stdin(&add_refs, input);
    assert_eq!(
        code(&out),
        0,
        "stdout={} stderr={}",
        stdout(&out),
        stderr(&out)
    );
    let out = ctx.run(&["show", "isvc", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["command"], sh);
    assert_eq!(v["args"], serde_json::json!(sh_args));
    assert_eq!(v["cwd"], ctx.root.to_string_lossy().to_string());
    assert_eq!(v["shell"], false);
    assert_eq!(v["label"], "isvc");

    // 交互式非法值重输
    let input = "sleep 30\n\n\n\n\n\nmaybe\ntrue\nBAD\nSIGTERM\n";
    let out = ctx.run_stdin(&["add", "isvc2", "-i"], input);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let out = ctx.run(&["show", "isvc2", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["command"], "sleep 30");
    assert_eq!(v["shell"], true);
    assert_eq!(v["stop_signal"], "SIGTERM");
}

#[test]
fn set_unset_dotted_env_args_and_comment_preservation() {
    let ctx = Ctx::new();
    ctx.add_sleep("svc", 30);
    // 添加注释检查 toml_edit 保留
    let p = ctx.config_path();
    let raw = fs::read_to_string(&p).unwrap();
    fs::write(&p, format!("# my comment\n{}", raw)).unwrap();

    let out = ctx.run(&["set", "svc", "env.FOO.BAR", "1"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let raw = fs::read_to_string(&p).unwrap();
    assert!(raw.starts_with("# my comment"));
    assert!(raw.contains("\"FOO.BAR\" = \"1\""), "{}", raw);
    let out = ctx.run(&["show", "svc", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["env"]["FOO.BAR"], "1");

    let out = ctx.run(&["unset", "svc", "env.FOO.BAR"]);
    assert_eq!(code(&out), 0);
    let out = ctx.run(&["show", "svc", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert!(v["env"].get("FOO.BAR").is_none());

    // 设置 args：-- a b c
    let out = ctx.run(&["set", "svc", "args", "--", "a", "b", "c"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let out = ctx.run(&["show", "svc", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["args"], serde_json::json!(["a", "b", "c"]));

    // set shell true 且 args 非空 -> 错误 3 且不写入
    let out = ctx.run(&["set", "svc", "shell", "true"]);
    assert_eq!(code(&out), 3);
    let out = ctx.run(&["show", "svc", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["shell"], false);

    // 设置 args：--json
    let out = ctx.run(&["set", "svc", "args", "--json", "[\"x\",\"y\"]"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let out = ctx.run(&["show", "svc", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["args"], serde_json::json!(["x", "y"]));

    // 清除 args -> []
    let out = ctx.run(&["unset", "svc", "args"]);
    assert_eq!(code(&out), 0);
    let out = ctx.run(&["show", "svc", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["args"], serde_json::json!([]));

    // shell 非法值 -> 2
    let out = ctx.run(&["set", "svc", "shell", "maybe"]);
    assert_eq!(code(&out), 2);

    // set env 不支持 -> 2
    let out = ctx.run(&["set", "svc", "env", "A=B"]);
    assert_eq!(code(&out), 2);

    // unset command 不允许 -> 2
    let out = ctx.run(&["unset", "svc", "command"]);
    assert_eq!(code(&out), 2);

    // unset env 清空整表
    ctx.run(&["set", "svc", "env.A", "1"]);
    ctx.run(&["set", "svc", "env.B", "2"]);
    let out = ctx.run(&["unset", "svc", "env"]);
    assert_eq!(code(&out), 0);
    let out = ctx.run(&["show", "svc", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["env"], serde_json::json!({}));

    // 服务不存在 -> 2
    let out = ctx.run(&["set", "nope", "label", "x"]);
    assert_eq!(code(&out), 2);
}

#[test]
fn interpolation_static_and_runtime() {
    let ctx = Ctx::new();
    fs::create_dir_all(ctx.config_home.join("srvctl")).unwrap();
    // echo 命令按平台构造（Unix: /bin/echo；Windows: cmd /c echo）
    let (echo_cmd, echo_args) = echo_args_cmd(&[
        "${config_dir}".to_string(),
        "$$HOME".to_string(),
        "${env:DEF:-fallback}".to_string(),
        "${env:NEEDED}".to_string(),
    ]);
    let mut echoer = format!("[services.echoer]\ncommand = {:?}\n", echo_cmd);
    echoer.push_str("args = [");
    for (i, a) in echo_args.iter().enumerate() {
        if i > 0 {
            echoer.push_str(", ");
        }
        echoer.push_str(&format!("{:?}", a));
    }
    echoer.push_str("]\ncwd = \"${config_dir}\"\n");
    let config = format!(
        r#"
version = 1

[settings]
stop_timeout = "1s"

{}
[services.shsvc]
command = "echo '${{config_dir}}'"
shell = true
cwd = "${{config_dir}}"
"#,
        echoer
    );
    fs::write(ctx.config_path(), config).unwrap();

    // validate 不做 ${env:...} 插值，NEEDED 未定义也不报错
    let out = ctx.run(&["validate"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));

    // 运行 echoer：${env:NEEDED} 未定义 -> 启动前配置错误 3
    let out = ctx.run(&["run", "echoer"]);
    assert_eq!(code(&out), 3, "{}", stderr(&out));
    assert!(stderr(&out).contains("NEEDED"));
    assert!(stderr(&out).contains("echoer"));
    assert!(stderr(&out).contains("args"));

    // 定义后正常插值
    let out = ctx.run_env(&["run", "echoer"], &[("NEEDED", "val")]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let text = stdout(&out);
    // ${config_dir} 展开为配置文件所在目录
    assert!(text.contains(&ctx.root.to_string_lossy().to_string()));
    assert!(text.contains("$HOME"));
    assert!(text.contains("fallback"));
    assert!(text.contains("val"));

    // shell=true 的 command 不做配置插值（单引号保护 shell 也不展开）
    let out = ctx.run(&["run", "shsvc"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(stdout(&out).contains("${config_dir}"), "{}", stdout(&out));

    // shell=true 且 args 非空 -> 校验错误 3
    fs::write(
        ctx.config_path(),
        r#"
version = 1
[services.bad]
command = "echo x"
args = ["y"]
shell = true
"#,
    )
    .unwrap();
    let out = ctx.run(&["validate"]);
    assert_eq!(code(&out), 3);
}

#[test]
fn env_file_priority_and_relative_paths() {
    let ctx = Ctx::new();
    let work = ctx.root.join("work");
    fs::create_dir_all(&work).unwrap();
    let env_file = ctx.root.join(".env");
    fs::write(
        &env_file,
        "FOO=from-file\nBAR=from-file\n# comment\nQUX=\"quoted value\"\n",
    )
    .unwrap();

    let (env_cmd, env_cmd_args) = echo_env_sleep_cmd(&["FOO", "BAR", "BAZ", "QUX"], 10);
    let mut add: Vec<String> = vec!["add".into(), "svc".into(), "--command".into(), env_cmd];
    for a in &env_cmd_args {
        add.push("--arg".into());
        add.push(a.clone());
    }
    add.push("--cwd".into());
    add.push(".".into());
    add.push("--env-file".into());
    add.push(env_file.to_string_lossy().into_owned());
    add.push("--env".into());
    add.push("FOO=explicit".into());
    add.push("--env".into());
    add.push("BAZ=explicit".into());
    let add_refs: Vec<&str> = add.iter().map(|s| s.as_str()).collect();
    let out = ctx.run(&add_refs);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    // cwd 相对路径按调用时当前目录解析为绝对路径保存
    let out = ctx.run(&["show", "svc", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["cwd"], ctx.root.to_string_lossy().to_string());

    // 从 work 目录调用 add，相对 cwd 按 work 解析
    let (rel_cmd, rel_cmd_args) = sleep_cmd(5);
    let mut add: Vec<String> = vec!["add".into(), "relsvc".into(), "--command".into(), rel_cmd];
    for a in &rel_cmd_args {
        add.push("--arg".into());
        add.push(a.clone());
    }
    add.push("--cwd".into());
    add.push(".".into());
    let add_refs: Vec<&str> = add.iter().map(|s| s.as_str()).collect();
    let out = ctx.run_cwd(&add_refs, &work);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let out = ctx.run(&["show", "relsvc", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["cwd"], work.to_string_lossy().to_string());

    // 启动验证 env_file 优先级：显式 env > env_file > 继承
    let out = ctx.start("svc");
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(wait_until(Duration::from_secs(3), || {
        fs::read_to_string(ctx.logs_dir().join("svc.log"))
            .map(|s| s.contains("explicit from-file explicit quoted value"))
            .unwrap_or(false)
    }));
    ctx.stop_ok("svc");

    // env_file 不存在 -> validate error 3
    let (bad_cmd, bad_cmd_args) = sleep_cmd(1);
    let mut add: Vec<String> = vec!["add".into(), "badsvc".into(), "--command".into(), bad_cmd];
    for a in &bad_cmd_args {
        add.push("--arg".into());
        add.push(a.clone());
    }
    add.push("--cwd".into());
    add.push(ctx.root.to_string_lossy().into_owned());
    add.push("--env-file".into());
    add.push(ctx.root.join("missing.env").to_string_lossy().into_owned());
    let add_refs: Vec<&str> = add.iter().map(|s| s.as_str()).collect();
    let out = ctx.run(&add_refs);
    assert_eq!(code(&out), 0);
    let out = ctx.run(&["validate"]);
    assert_eq!(code(&out), 3);
    assert!(stderr(&out).contains("env_file"));

    // 手写配置中的相对 cwd 相对配置文件所在目录解析
    fs::create_dir_all(ctx.config_home.join("srvctl").join("work")).unwrap();
    let (rel2_cmd, rel2_args) = sleep_cmd(5);
    let mut rel2 = String::from("version = 1\n[services.rel2]\n");
    rel2.push_str(&format!("command = {:?}\n", rel2_cmd));
    rel2.push_str("args = [");
    for (i, a) in rel2_args.iter().enumerate() {
        if i > 0 {
            rel2.push_str(", ");
        }
        rel2.push_str(&format!("{:?}", a));
    }
    rel2.push_str("]\ncwd = \"work\"\n");
    fs::write(ctx.config_path(), rel2).unwrap();
    let out = ctx.run(&["validate"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let out = ctx.start("rel2");
    assert!(out.status.success(), "{}", stderr(&out));
    ctx.stop_ok("rel2");
}

#[test]
fn background_lifecycle_double_start_and_stop_all() {
    let ctx = Ctx::new();
    // 期望命令行按平台构造（Unix: "sleep 30"；Windows: "cmd /c ping ..."）
    let (expected_cmd, expected_args) = sleep_cmd(30);
    let expected_line = format!("{} {}", expected_cmd, expected_args.join(" "));
    ctx.add_sleep("svc", 30);
    let out = ctx.start("svc");
    assert!(out.status.success(), "{}", stderr(&out));

    let out = ctx.run(&["status", "svc", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["state"], "running");
    assert!(v["pid"].as_i64().unwrap() > 0);
    assert_eq!(v["pgid"], v["pid"]);
    assert!(v["log_file"].as_str().unwrap().ends_with("svc.log"));
    assert_eq!(v["command_line"], expected_line);
    let pid = v["pid"].as_i64().unwrap();

    // 已在运行 -> 4
    let out = ctx.start("svc");
    assert_eq!(code(&out), 4);
    assert!(stderr(&out).contains("already running"));

    // 日志文件权限 0600 且含分隔头
    let lp = ctx.logs_dir().join("svc.log");
    // 权限位仅 Unix 有效
    #[cfg(unix)]
    assert_eq!(file_mode(&lp), 0o600);
    let log = fs::read_to_string(&lp).unwrap();
    assert!(log.contains("=== started at "));

    // 状态文件的 config_path 与当前一致
    let sp = ctx.run_dir().join("svc.json");
    assert!(sp.exists());
    let rec: serde_json::Value = serde_json::from_str(&fs::read_to_string(&sp).unwrap()).unwrap();
    assert_eq!(
        rec["config_path"],
        ctx.config_path().to_string_lossy().to_string()
    );

    let out = ctx.run(&["stop", "svc"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let _ = pid;
    let out = ctx.run(&["status", "svc", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["state"], "stopped");
    assert!(v["pid"].is_null());
    assert!(!sp.exists());

    // 幂等 stop 未运行 -> 0
    let out = ctx.run(&["stop", "svc"]);
    assert_eq!(code(&out), 0);
    assert!(stdout(&out).contains("not running"));

    // stop --all 覆盖运行中与未运行
    ctx.add_sleep("svc2", 30);
    ctx.start("svc2");
    let out = ctx.run(&["stop", "--all"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let out = ctx.run(&["status", "svc2", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["state"], "stopped");
}

#[test]
fn orphan_stale_corrupt_state_handling() {
    let ctx = Ctx::new();
    // orphan: leader 死亡但子进程仍在同一进程组（Windows 上为同一父子树）
    let (orph_cmd, orph_cmd_args) = background_child_sleep_cmd(30);
    let mut add: Vec<String> = vec!["add".into(), "orph".into(), "--command".into(), orph_cmd];
    for a in &orph_cmd_args {
        add.push("--arg".into());
        add.push(a.clone());
    }
    add.push("--cwd".into());
    add.push(ctx.root.to_string_lossy().into_owned());
    let add_refs: Vec<&str> = add.iter().map(|s| s.as_str()).collect();
    let out = ctx.run(&add_refs);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let out = ctx.start("orph");
    assert!(out.status.success(), "{}", stderr(&out));
    let st: serde_json::Value =
        serde_json::from_str(&stdout(&ctx.run(&["status", "orph", "--json"]))).unwrap();
    let pid = st["pid"].as_i64().unwrap();
    // 只杀 leader，保留其子进程以制造"残留进程"场景
    force_kill_only(pid as i32);
    assert!(wait_until(Duration::from_secs(2), || {
        let o = ctx.run(&["status", "orph", "--json"]);
        let v: serde_json::Value = serde_json::from_str(&stdout(&o)).unwrap();
        v["state"] == "orphaned"
    }));
    let v: serde_json::Value =
        serde_json::from_str(&stdout(&ctx.run(&["status", "orph", "--json"]))).unwrap();
    assert_eq!(v["state"], "orphaned");
    assert_eq!(v["pid"], pid);

    let out = ctx.run(&["stop", "orph"]);
    assert_eq!(code(&out), 1);
    let out = ctx.run(&["stop", "orph", "--force"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v: serde_json::Value =
        serde_json::from_str(&stdout(&ctx.run(&["status", "orph", "--json"]))).unwrap();
    assert_eq!(v["state"], "stopped");

    // corrupt state：只读视作 stopped + stderr 警告且不删除；写命令清理后可按 stopped
    ctx.add_sleep("svc", 30);
    let sp = ctx.run_dir().join("svc.json");
    fs::create_dir_all(ctx.run_dir()).unwrap();
    fs::write(&sp, "not-json").unwrap();
    let out = ctx.run(&["status", "svc", "--json"]);
    assert_eq!(code(&out), 0);
    assert!(stderr(&out).contains("corrupt"));
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["state"], "stopped");
    assert!(
        sp.exists(),
        "read-only command must not delete corrupt state file"
    );

    let out = ctx.start("svc");
    assert!(out.status.success(), "{}", stderr(&out));
    ctx.stop_ok("svc");
    assert!(!sp.exists());

    // stale state（start_key 不匹配）
    ctx.add_sleep("svc3", 30);
    let rec = serde_json::json!({
        "service": "svc3",
        "config_path": ctx.config_path().to_string_lossy().to_string(),
        "pid": std::process::id(),
        "pgid": std::process::id(),
        "sid": std::process::id(),
        "started_at": "2025-01-01T00:00:00+00:00",
        "start_key": 1,
        "log_file": null,
        "command_line": "sleep 30"
    });
    fs::write(ctx.run_dir().join("svc3.json"), rec.to_string()).unwrap();
    let out = ctx.run(&["status", "svc3", "--json"]);
    assert_eq!(code(&out), 0);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["state"], "stopped");
    let out = ctx.start("svc3");
    assert!(out.status.success(), "{}", stderr(&out));
    ctx.stop_ok("svc3");
}

#[test]
fn foreground_signal_exit_and_remote_stop() {
    let ctx = Ctx::new();
    ctx.add_sleep("svc", 30);
    // Windows 上 `cmd /c ping` 运行子进程时会忽略 CTRL_BREAK_EVENT，优雅停止
    // 需等满默认 stop_timeout（10s）才升级为强制终止，与下方 10s 等待兜底
    // 相撞；这里缩短停止超时，使信号转发与远程停止都能及时完成。
    #[cfg(windows)]
    {
        let raw = fs::read_to_string(ctx.config_path()).unwrap();
        fs::write(
            ctx.config_path(),
            raw.replacen("[settings]\n", "[settings]\nstop_timeout = \"1s\"\n", 1),
        )
        .unwrap();
    }

    let spawn_run = |ctx: &Ctx| -> std::process::Child {
        // Windows 上 `run` 需以进程组组长启动，interrupt() 才能命中它
        spawn_process_group_leader(
            ctx.cmd_with_config(&["run", "svc"], &[], None)
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
    };
    let wait_running = |ctx: &Ctx| -> bool {
        wait_until(Duration::from_secs(3), || {
            let o = ctx.run(&["status", "svc", "--json"]);
            if !o.status.success() {
                return false;
            }
            let v: serde_json::Value = serde_json::from_str(&stdout(&o)).unwrap();
            v["state"] == "running"
        })
    };

    // 前台 Ctrl-C 透传 -> 128+2=130，且清理状态；前台 log_file 为 null
    let mut child = spawn_run(&ctx);
    assert!(wait_running(&ctx));
    let st: serde_json::Value =
        serde_json::from_str(&stdout(&ctx.run(&["status", "svc", "--json"]))).unwrap();
    assert!(st["log_file"].is_null());
    interrupt(child.id() as i32);
    // 超时兜底：Windows 控制台信号路径依赖实机行为，挂死时宁可明确失败
    let status = wait_with_timeout(&mut child, Duration::from_secs(10)).status;
    #[cfg(not(unix))]
    let _ = status;
    // Unix 下 Ctrl-C 透传后退出码为 128+SIGINT=130；Windows 没有 POSIX
    // 信号，退出码由控制台事件处理方式决定，不做断言。
    #[cfg(unix)]
    assert_eq!(status.code(), Some(130));
    let st: serde_json::Value =
        serde_json::from_str(&stdout(&ctx.run(&["status", "svc", "--json"]))).unwrap();
    assert_eq!(st["state"], "stopped");

    // 另一终端 stop 能停止前台服务（控制锁不跨运行期持有）
    let mut child = spawn_run(&ctx);
    assert!(wait_running(&ctx));
    let out = ctx.run(&["stop", "svc"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let status = wait_with_timeout(&mut child, Duration::from_secs(10)).status;
    #[cfg(not(unix))]
    let _ = status;
    // Unix 下 SIGTERM 终止后退出码为 128+SIGTERM=143
    #[cfg(unix)]
    assert_eq!(status.code(), Some(143));
    let st: serde_json::Value =
        serde_json::from_str(&stdout(&ctx.run(&["status", "svc", "--json"]))).unwrap();
    assert_eq!(st["state"], "stopped");
}

#[test]
fn logs_tail_json_follow_rotate_clear() {
    let ctx = Ctx::new();
    let (log_cmd, log_cmd_args) = echo_sleep_cmd(&["echo line1", "echo line2"], 30);
    let mut add: Vec<String> = vec!["add".into(), "svc".into(), "--command".into(), log_cmd];
    for a in &log_cmd_args {
        add.push("--arg".into());
        add.push(a.clone());
    }
    add.push("--cwd".into());
    add.push(ctx.root.to_string_lossy().into_owned());
    let add_refs: Vec<&str> = add.iter().map(|s| s.as_str()).collect();
    let out = ctx.run(&add_refs);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let out = ctx.start("svc");
    assert!(out.status.success(), "{}", stderr(&out));
    let lp = ctx.logs_dir().join("svc.log");
    assert!(wait_until(Duration::from_secs(3), || {
        fs::read_to_string(&lp)
            .map(|s| s.contains("line2"))
            .unwrap_or(false)
    }));

    let out = ctx.run(&["logs", "svc", "-n", "1"]);
    assert_eq!(stdout(&out).trim(), "line2");

    let out = ctx.run(&["logs", "svc", "--json"]);
    assert_eq!(code(&out), 0);
    let lines: Vec<serde_json::Value> = stdout(&out)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // 注意：Windows 的 `echo` 会保留尾随空格，比较前先去掉空白
    assert!(lines
        .iter()
        .any(|v| { v["service"] == "svc" && v["text"].as_str().unwrap_or("").trim() == "line1" }));
    assert!(lines
        .iter()
        .any(|v| { v["text"].as_str().unwrap_or("").trim() == "line2" }));

    // 运行中 --clear 拒绝，退出码 1
    let out = ctx.run(&["logs", "svc", "--clear"]);
    assert_eq!(code(&out), 1);
    ctx.stop_ok("svc");

    // 停止后 --clear --json
    let out = ctx.run(&["logs", "svc", "--clear", "--json"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v: serde_json::Value = serde_json::from_str(stdout(&out).trim()).unwrap();
    assert_eq!(v, serde_json::json!({"service":"svc","cleared":true}));
    assert_eq!(fs::metadata(&lp).unwrap().len(), 0);
    #[cfg(unix)]
    assert_eq!(file_mode(&lp), 0o600);

    // 跟随模式：追加、轮转后重开、Ctrl-C 退出码 0
    // Windows 上 `logs -f` 需以进程组组长启动，interrupt() 才能命中它
    let follower = spawn_process_group_leader(
        ctx.cmd_with_config(&["logs", "svc", "-f", "-n", "0"], &[], None)
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    );
    std::thread::sleep(Duration::from_millis(300));
    {
        let mut f = fs::OpenOptions::new().append(true).open(&lp).unwrap();
        writeln!(f, "appended-line").unwrap();
    }
    assert!(wait_until(Duration::from_secs(2), || {
        fs::read_to_string(&lp)
            .map(|s| s.contains("appended-line"))
            .unwrap_or(false)
    }));
    // 等 follower 读取到追加内容后再轮转
    std::thread::sleep(Duration::from_millis(400));
    // 外部 logrotate：重命名并新建文件
    fs::rename(&lp, ctx.logs_dir().join("svc.log.1")).unwrap();
    fs::write(&lp, "rotated-new\n").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    interrupt(follower.id() as i32);
    // 超时兜底：Windows 控制台信号路径依赖实机行为，挂死时宁可明确失败
    let mut follower = follower;
    let output = wait_with_timeout(&mut follower, Duration::from_secs(10));
    assert_eq!(output.status.code(), Some(0));
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("appended-line"), "{}", text);
    assert!(text.contains("rotated-new"), "{}", text);
}

#[test]
fn config_isolation_and_mismatch() {
    let ctx = Ctx::new();
    let alt = ctx.root.join("alt.toml");
    let alt_s = alt.to_str().unwrap();
    ctx.add_sleep("svc", 30);
    let (alt_cmd, alt_cmd_args) = sleep_cmd(30);
    let mut add: Vec<String> = vec![
        "-c".into(),
        alt_s.into(),
        "add".into(),
        "svc".into(),
        "--command".into(),
        alt_cmd,
    ];
    for a in &alt_cmd_args {
        add.push("--arg".into());
        add.push(a.clone());
    }
    add.push("--cwd".into());
    add.push(ctx.root.to_string_lossy().into_owned());
    let add_refs: Vec<&str> = add.iter().map(|s| s.as_str()).collect();
    let out = ctx.run_raw(&add_refs);
    assert_eq!(code(&out), 0, "{}", stderr(&out));

    let out = ctx.run_raw(&["-c", alt_s, "start", "svc"]);
    assert!(out.status.success(), "{}", stderr(&out));

    // 默认配置下看不到 alt 配置的运行状态
    let v: serde_json::Value =
        serde_json::from_str(&stdout(&ctx.run(&["status", "svc", "--json"]))).unwrap();
    assert_eq!(v["state"], "stopped");
    let out = ctx.run(&["stop", "svc"]);
    assert_eq!(code(&out), 0);
    assert!(stdout(&out).contains("not running"));

    // 两个 config-id 目录不同
    let rd = ctx.state_dir().join("run");
    let dirs: Vec<_> = fs::read_dir(&rd)
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_dir())
        .collect();
    assert_eq!(
        dirs.len(),
        2,
        "different configs must use different config-id directories"
    );

    let v: serde_json::Value = serde_json::from_str(&stdout(
        &ctx.run_raw(&["-c", alt_s, "status", "svc", "--json"]),
    ))
    .unwrap();
    assert_eq!(v["state"], "running");
    let out = ctx.run_raw(&["-c", alt_s, "stop", "svc"]);
    assert_eq!(code(&out), 0);

    // config_path 不一致 -> 退出码 1
    let alt_paths = {
        let out = ctx.run_raw(&["-c", alt_s, "paths"]);
        let text = stdout(&out);
        let run_dir = text
            .lines()
            .find_map(|l| l.strip_prefix("run-dir: "))
            .unwrap()
            .to_string();
        PathBuf::from(run_dir)
    };
    fs::create_dir_all(&alt_paths).unwrap();
    let bad = serde_json::json!({
        "service": "svc",
        "config_path": ctx.config_path().to_string_lossy().to_string(),
        "pid": std::process::id(),
        "pgid": std::process::id(),
        "sid": std::process::id(),
        "started_at": "2025-01-01T00:00:00+00:00",
        "start_key": 1,
        "log_file": null,
        "command_line": "sleep 30"
    });
    fs::write(alt_paths.join("svc.json"), bad.to_string()).unwrap();
    let out = ctx.run_raw(&["-c", alt_s, "status", "svc"]);
    assert_eq!(code(&out), 1);
    assert!(stderr(&out).contains("config path mismatch"));

    // symlink 别名得到不同 config-id（已知限制；符号链接仅 Unix 有效）
    #[cfg(unix)]
    {
        let link = ctx.root.join("link.toml");
        std::os::unix::fs::symlink(ctx.config_path(), &link).unwrap();
        let a = ctx.run_raw(&["-c", link.to_str().unwrap(), "paths"]);
        let b = ctx.run_raw(&["paths"]);
        let id = |o: &Output| -> String {
            stdout(o)
                .lines()
                .find_map(|l| l.strip_prefix("config-id: ").map(|s| s.to_string()))
                .unwrap()
        };
        assert_ne!(id(&a), id(&b));
    }
}

#[test]
fn dotted_service_name_and_unset_shell() {
    let ctx = Ctx::new();
    let out = ctx.run(&[
        "add",
        "foo.bar",
        "--command",
        "sleep",
        "--arg",
        "5",
        "--cwd",
        ctx.root.to_str().unwrap(),
        "--shell",
    ]);
    // shell=true 且有 args -> 3
    assert_eq!(code(&out), 3);
    let out = ctx.run(&[
        "add",
        "foo.bar",
        "--command",
        "sleep 5",
        "--cwd",
        ctx.root.to_str().unwrap(),
        "--shell",
    ]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let raw = fs::read_to_string(ctx.config_path()).unwrap();
    assert!(raw.contains("[services.\"foo.bar\"]"), "{}", raw);
    let v: serde_json::Value =
        serde_json::from_str(&stdout(&ctx.run(&["show", "foo.bar", "--json"]))).unwrap();
    assert_eq!(v["shell"], true);
    let out = ctx.run(&["unset", "foo.bar", "shell"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v: serde_json::Value =
        serde_json::from_str(&stdout(&ctx.run(&["show", "foo.bar", "--json"]))).unwrap();
    assert_eq!(v["shell"], false);
}

#[test]
fn remove_force_and_purge_logs() {
    let ctx = Ctx::new();
    ctx.add_sleep("svc", 30);
    let out = ctx.start("svc");
    assert!(out.status.success(), "{}", stderr(&out));
    let sp = ctx.run_dir().join("svc.json");
    let lp = ctx.logs_dir().join("svc.log");

    let out = ctx.run(&["remove", "svc"]);
    assert_eq!(code(&out), 1);
    assert!(sp.exists());

    let out = ctx.run(&["rm", "svc", "--force", "--purge-logs"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(!sp.exists());
    assert!(!lp.exists());
    assert!(ctx.config_path().exists());
    let raw = fs::read_to_string(ctx.config_path()).unwrap();
    assert!(raw.contains("version = 1"));
    assert!(!raw.contains("services.svc"));
    let v: serde_json::Value =
        serde_json::from_str(&stdout(&ctx.run(&["list", "--json"]))).unwrap();
    assert_eq!(v, serde_json::json!([]));

    let out = ctx.run(&["remove", "svc"]);
    assert_eq!(code(&out), 2);
}

#[test]
fn edit_flow_validation_and_config_lock() {
    let ctx = Ctx::new();
    ctx.add_sleep("svc", 30);

    // 编辑器含参数（shell-words 拆分），最后一个参数是配置文件
    let editor = write_editor_script(
        &ctx.root,
        "ed",
        &editor_body_insert_description("svc", "edited"),
    );
    // Unix 上额外传参以验证 shell-words 拆分；Windows 的 cmd 脚本用 %~1
    // 取配置文件路径，因此不能附加额外参数
    let visual = if cfg!(unix) {
        format!("{} --wait", editor.display())
    } else {
        editor.display().to_string()
    };
    let out = ctx.run_env(&["edit", "svc"], &[("VISUAL", &visual)]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(stdout(&out).contains("line"));
    let v: serde_json::Value =
        serde_json::from_str(&stdout(&ctx.run(&["show", "svc", "--json"]))).unwrap();
    assert_eq!(v["description"], "edited");

    // 编辑器非 0 退出 -> 1，保留文件
    let bad_ed = write_editor_script(&ctx.root, "bad", &editor_body_exit_code(1));
    let out = ctx.run_env(&["edit"], &[("EDITOR", bad_ed.to_str().unwrap())]);
    assert_eq!(code(&out), 1);

    // 保存非法 TOML -> 3，保留用户文件，并给出恢复提示
    let broken_ed = write_editor_script(&ctx.root, "broken", &editor_body_write_broken());
    let out = ctx.run_env(&["edit"], &[("EDITOR", broken_ed.to_str().unwrap())]);
    assert_eq!(code(&out), 3, "{}", stderr(&out));
    assert!(stderr(&out).contains("kept"));
    assert!(fs::read_to_string(ctx.config_path())
        .unwrap()
        .contains("broken"));

    // edit --check 只读：错误 3 / 警告 0
    let out = ctx.run(&["edit", "--check"]);
    assert_eq!(code(&out), 3);
    fs::write(
        ctx.config_path(),
        r#"
version = 1
[services.warn]
command = "sleep"
args = ["1"]
cwd = "/definitely/not/exist"
unknown_field = 1
"#,
    )
    .unwrap();
    let out = ctx.run(&["edit", "--check"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(stderr(&out).contains("cwd directory not found"));
    assert!(stderr(&out).contains("unknown field"));

    // edit name 不存在 -> 2
    let out = ctx.run_env(&["edit", "nope"], &[("EDITOR", "true")]);
    assert_eq!(code(&out), 2);

    // 全程持 config.lock：慢编辑器编辑期间另一 add 阻塞等待且不丢修改
    fs::write(
        ctx.config_path(),
        "version = 1\n\n[settings]\n\n[services.svc]\ncommand = \"sleep\"\nargs = [\"30\"]\n",
    )
    .unwrap();
    let slow_ed = write_editor_script(
        &ctx.root,
        "slow",
        &editor_body_slow_insert_description("svc", "slow-edit", 1),
    );
    let mut edit_child = ctx
        .cmd_with_config(&["edit"], &[("EDITOR", slow_ed.to_str().unwrap())], None)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(150));
    let t0 = Instant::now();
    let (other_cmd, other_cmd_args) = sleep_cmd(1);
    let mut add: Vec<String> = vec!["add".into(), "other".into(), "--command".into(), other_cmd];
    for a in &other_cmd_args {
        add.push("--arg".into());
        add.push(a.clone());
    }
    add.push("--cwd".into());
    add.push(ctx.root.to_string_lossy().into_owned());
    let add_refs: Vec<&str> = add.iter().map(|s| s.as_str()).collect();
    let out = ctx.run(&add_refs);
    let elapsed = t0.elapsed();
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(
        elapsed >= Duration::from_millis(400),
        "add must wait for edit to release config.lock, took {:?}",
        elapsed
    );
    assert_eq!(edit_child.wait().unwrap().code(), Some(0));
    let v: serde_json::Value =
        serde_json::from_str(&stdout(&ctx.run(&["show", "svc", "--json"]))).unwrap();
    assert_eq!(v["description"], "slow-edit");
    let out = ctx.run(&["show", "other", "--json"]);
    assert_eq!(
        code(&out),
        0,
        "service definition added by add must not be overwritten by edit"
    );

    // edit 在配置不存在时创建最小配置
    let ctx2 = Ctx::new();
    let noop_ed = write_editor_script(&ctx2.root, "noop", &editor_body_exit_code(0));
    let out = ctx2.run_env(&["edit"], &[("EDITOR", noop_ed.to_str().unwrap())]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(ctx2.config_path().exists());
}

// 平台说明：Windows 的控制台事件无法被子进程忽略，无法构造"忽略终止信号"
// 的进程，因此该用例仅在 Unix 上运行。
#[test]
#[cfg(unix)]
fn stop_timeout_escalates_to_sigkill() {
    let ctx = Ctx::new();
    fs::create_dir_all(ctx.config_home.join("srvctl")).unwrap();
    let (ign_cmd, ign_args) = ignore_term_sleep_cmd(30);
    let mut cfg = String::from("version = 1\n[settings]\nstop_timeout = \"5s\"\n[services.ign]\n");
    cfg.push_str(&format!("command = {:?}\n", ign_cmd));
    cfg.push_str("args = [");
    for (i, a) in ign_args.iter().enumerate() {
        if i > 0 {
            cfg.push_str(", ");
        }
        cfg.push_str(&format!("{:?}", a));
    }
    cfg.push_str("]\ncwd = \".\"\n");
    fs::write(ctx.config_path(), cfg).unwrap();
    // cwd "." 相对配置文件目录解析（已存在）
    let out = ctx.start("ign");
    assert!(out.status.success(), "{}", stderr(&out));
    let t0 = Instant::now();
    let out = ctx.run(&["stop", "ign", "--timeout", "400ms"]);
    let elapsed = t0.elapsed();
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(
        elapsed >= Duration::from_millis(350),
        "stop must wait for --timeout before escalating to SIGKILL, took {:?}",
        elapsed
    );
    let v: serde_json::Value =
        serde_json::from_str(&stdout(&ctx.run(&["status", "ign", "--json"]))).unwrap();
    assert_eq!(v["state"], "stopped");
}

#[test]
fn config_selection_priority_and_permissions() {
    let ctx = Ctx::new();
    let env_cfg = ctx.root.join("envcfg.toml");
    let cli_cfg = ctx.root.join("clicfg.toml");
    let env_cfg_s = env_cfg.to_str().unwrap();
    let cli_cfg_s = cli_cfg.to_str().unwrap();

    // SRVCTL_CONFIG 优先于 XDG 默认；add 自动创建配置文件与父目录
    let (sel_cmd, sel_cmd_args) = sleep_cmd(5);
    let mut add: Vec<String> = vec![
        "add".into(),
        "svc".into(),
        "--command".into(),
        sel_cmd.clone(),
    ];
    for a in &sel_cmd_args {
        add.push("--arg".into());
        add.push(a.clone());
    }
    add.push("--cwd".into());
    add.push(ctx.root.to_string_lossy().into_owned());
    let add_refs: Vec<&str> = add.iter().map(|s| s.as_str()).collect();
    let out = ctx.run_raw_env(&add_refs, &[("SRVCTL_CONFIG", env_cfg_s)]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(env_cfg.exists());
    assert!(!ctx.config_path().exists());
    let out = ctx.run_raw_env(&["paths"], &[("SRVCTL_CONFIG", env_cfg_s)]);
    assert!(stdout(&out).contains(&format!("config: {}", env_cfg.display())));

    // -c 优先级高于 SRVCTL_CONFIG
    let out = ctx.run_raw_env(&["-c", cli_cfg_s, "paths"], &[("SRVCTL_CONFIG", env_cfg_s)]);
    assert!(out.status.success());
    assert!(stdout(&out).contains(&format!("config: {}", cli_cfg.display())));

    // -c 下 add/start 并检查目录 0700、状态 0600
    let mut add: Vec<String> = vec![
        "-c".into(),
        cli_cfg_s.into(),
        "add".into(),
        "svc".into(),
        "--command".into(),
        sel_cmd.clone(),
    ];
    for a in &sel_cmd_args {
        add.push("--arg".into());
        add.push(a.clone());
    }
    add.push("--cwd".into());
    add.push(ctx.root.to_string_lossy().into_owned());
    let add_refs: Vec<&str> = add.iter().map(|s| s.as_str()).collect();
    let out = ctx.run_raw(&add_refs);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let out = ctx.run_raw(&["-c", cli_cfg_s, "start", "svc"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));

    // 权限位仅 Unix 有效
    #[cfg(unix)]
    {
        let mode = |p: &Path| file_mode(p);
        assert_eq!(mode(&ctx.config_home.join("srvctl")), 0o700);
        assert_eq!(mode(&ctx.state_home.join("srvctl")), 0o700);
    }

    let out = ctx.run_raw(&["-c", cli_cfg_s, "paths"]);
    let text = stdout(&out);
    let run_dir = PathBuf::from(
        text.lines()
            .find_map(|l| l.strip_prefix("run-dir: "))
            .unwrap(),
    );
    let logs_dir = PathBuf::from(
        text.lines()
            .find_map(|l| l.strip_prefix("logs-dir: "))
            .unwrap(),
    );
    // 权限断言仅 Unix 生效，其他平台下这两个路径仍需读取
    let _ = (&run_dir, &logs_dir);
    #[cfg(unix)]
    {
        let mode = |p: &Path| file_mode(p);
        assert_eq!(mode(&run_dir), 0o700);
        assert_eq!(mode(&logs_dir), 0o700);
        assert_eq!(mode(&run_dir.join("svc.json")), 0o600);
        assert_eq!(mode(&logs_dir.join("svc.log")), 0o600);
    }
    let out = ctx.run_raw(&["-c", cli_cfg_s, "stop", "svc"]);
    assert_eq!(code(&out), 0);
}

#[test]
fn config_validation_error_cases() {
    let ctx = Ctx::new();
    fs::create_dir_all(ctx.config_home.join("srvctl")).unwrap();
    let cases = vec![
        "version = 2\n",
        "version = 1\n[services.a]\ncommand = \"\"\n",
        "version = 1\n[services.a]\ncommand = \"x\"\nargs = [1]\n",
        "version = 1\n[services.a]\ncommand = \"x\"\nstop_signal = \"NOPE\"\n",
        "version = 1\n[services.a]\ncommand = \"x\"\n[services.a.env]\nK = 1\n",
        "version = 1\n[services.a]\ncommand = \"x\"\nenv_file = \"/no/such/file.env\"\n",
    ];
    for cfg in cases {
        fs::write(ctx.config_path(), cfg).unwrap();
        let out = ctx.run(&["validate"]);
        assert_eq!(code(&out), 3, "cfg={:?} stderr={}", cfg, stderr(&out));
    }
    // 未知字段仅 warning，退出码 0
    fs::write(
        ctx.config_path(),
        "version = 1\n[services.a]\ncommand = \"x\"\nunknown_key = 1\n",
    )
    .unwrap();
    let out = ctx.run(&["validate"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(stderr(&out).contains("unknown field"));
}

#[test]
fn debug_build_inside_repo_uses_dev_dir() {
    if !cfg!(debug_assertions) {
        return;
    }
    let ctx = Ctx::new();
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let out = ctx.cmd_full(&["paths"], &[], Some(&repo)).output().unwrap();
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let text = stdout(&out);
    let dev = repo.join(".dev");
    // 逐级 join：Windows 上 Paths::resolve 会把分隔符规范化为 \，
    // 字符串拼接的 "config/config.toml" 在 Windows 上保留 /，比较必失败
    assert!(
        text.contains(&format!(
            "config: {}",
            dev.join("config").join("config.toml").display()
        )),
        "{}",
        text
    );
    assert!(text.contains(&format!("state-root: {}", dev.join("state").display())));
}

/// 平台能力说明：Windows 上没有 POSIX 信号与 shell 语义，相关断言按
/// 平台裁剪，见各用例内的 `cfg` 标注。

#[test]
fn state_and_logs_are_isolated_by_override() {
    let ctx = Ctx::new();
    // 状态与日志目录由 SRVCTL_STATE_HOME 决定，应落在临时目录内
    let text = ctx.paths_output();
    let state_home = ctx.state_home.to_string_lossy().into_owned();
    assert!(
        text.contains(&format!("state-root: {}", ctx.state_dir().display())),
        "{}",
        text
    );
    assert!(
        text.contains(&state_home),
        "state root must be inside the overridden state home: {}",
        text
    );
}

#[test]
fn shell_mode_runs_command_with_platform_shell() {
    // 平台差异：Unix 的 shell 用 `-c`，Windows 的 cmd.exe 用 `/C`。
    // 该用例覆盖 shell=true 的启动路径，防止参数写死导致 Windows 上失败。
    let ctx = Ctx::new();
    // shell=true 时整条命令作为脚本交给 shell 解释（args 被忽略），
    // 脚本内容按平台区分：Unix 用 `;`，Windows 的 cmd 用 `&`
    let script = if cfg!(unix) {
        "echo shell-ok; sleep 30"
    } else {
        "echo shell-ok & ping -n 31 127.0.0.1 > nul"
    };
    let out = ctx.run(&[
        "add",
        "shsvc",
        "--command",
        script,
        "--shell",
        "--cwd",
        ctx.root.to_str().unwrap(),
    ]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));

    let out = ctx.start("shsvc");
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(wait_until(Duration::from_secs(5), || {
        fs::read_to_string(ctx.logs_dir().join("shsvc.log"))
            .map(|s| s.contains("shell-ok"))
            .unwrap_or(false)
    }));
    ctx.stop_ok("shsvc");
}

// 平台差异：环境变量键大小写不敏感仅 Windows 成立；Linux 上
// `path` 与 `PATH` 是两个独立变量，行为本就不同。
#[test]
#[cfg(windows)]
fn env_file_and_explicit_env_merge_case_insensitively_on_windows() {
    // 平台差异：Windows 的环境变量键不区分大小写，显式 env 与继承环境
    // 合并时不能出现同名不同大小写的重复键。
    // 注意：故意不用 PATH 做覆盖对象——覆盖 PATH 会破坏 cmd 的命令
    // 查找；改用注入的自定义变量 FOO（继承值 original，显式覆盖 foo）。
    let ctx = Ctx::new();
    let (cmd, cmd_args) = echo_env_sleep_cmd(&["FOO"], 30);
    let mut add: Vec<String> = vec!["add".into(), "envsvc".into(), "--command".into(), cmd];
    for a in &cmd_args {
        add.push("--arg".into());
        add.push(a.clone());
    }
    add.push("--cwd".into());
    add.push(ctx.root.to_string_lossy().into_owned());
    add.push("--env".into());
    add.push("foo=overridden".into());
    let add_refs: Vec<&str> = add.iter().map(|s| s.as_str()).collect();
    let out = ctx.run(&add_refs);
    assert_eq!(code(&out), 0, "{}", stderr(&out));

    // 继承环境里的 FOO=original（srvctl 进程的环境快照），显式覆盖为
    // foo=overridden（小写键），合并后子进程应只看到 overridden
    let out = ctx.run_env(&["start", "envsvc"], &[("FOO", "original")]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(wait_until(Duration::from_secs(5), || {
        let text = fs::read_to_string(ctx.logs_dir().join("envsvc.log")).unwrap_or_default();
        text.contains("overridden") && !text.contains("original")
    }));
    ctx.stop_ok("envsvc");
}

// 平台差异：路径大小写不敏感仅 Windows 成立；Linux 上两种写法指向
// 不同文件，config-id 本就应该不同。
#[test]
#[cfg(windows)]
fn config_path_case_insensitivity_on_windows() {
    // 平台差异：Windows 上路径大小写不敏感，`C:\a\config.toml` 与
    // `c:\A\CONFIG.TOML` 指向同一文件，必须得到同一个 config-id。
    let ctx = Ctx::new();
    ctx.add_sleep("svc", 30);
    let lower = ctx.config_path().to_string_lossy().to_lowercase();
    let upper = ctx.config_path().to_string_lossy().to_uppercase();
    assert_ne!(lower, upper);

    let id_of = |path: &str| -> String {
        let out = ctx.run_raw(&["-c", path, "paths"]);
        assert!(out.status.success(), "{}", stderr(&out));
        stdout(&out)
            .lines()
            .find_map(|l| l.strip_prefix("config-id: ").map(|s| s.to_string()))
            .expect("config-id line")
    };
    assert_eq!(id_of(&lower), id_of(&upper));
}

#[test]
fn unknown_platform_placeholder_is_ignored() {
    // 兜底用例：确保平台无关的基础行为在三平台都成立
    let ctx = Ctx::new();
    let out = ctx.run(&["validate"]);
    assert_eq!(code(&out), 3, "{}", stderr(&out));
    assert!(stderr(&out).contains("configuration not found"));
}
