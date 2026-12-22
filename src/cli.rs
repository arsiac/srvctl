//! 命令行参数定义。

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "srvctl",
    version,
    about = "Local service start/stop management tool"
)]
/// 顶层命令行接口。
pub struct Cli {
    /// 配置文件路径（优先于 SRVCTL_CONFIG 与 XDG 默认值）
    #[arg(short = 'c', long = "config", global = true, value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// 要执行的子命令。
    #[command(subcommand)]
    pub command: Commands,
}

/// srvctl 支持的子命令。
#[derive(Subcommand, Debug)]
pub enum Commands {
    /// 显示配置/状态/日志路径与 config-id（无副作用）
    Paths,
    /// 校验配置文件
    Validate,
    /// 列出服务及其状态
    #[command(visible_alias = "ls")]
    List {
        /// 以 JSON 格式输出。
        #[arg(long)]
        json: bool,
    },
    /// 显示服务定义详情
    Show {
        /// 服务名称。
        name: String,
        /// 以 JSON 格式输出。
        #[arg(long)]
        json: bool,
    },
    /// 添加服务
    Add {
        /// 服务名称。
        name: String,
        /// 显示标签。
        #[arg(long)]
        label: Option<String>,
        /// 命令；设置 --shell 时为完整命令行。
        #[arg(long)]
        command: Option<String>,
        /// 命令参数（可重复）。
        #[arg(long = "arg", allow_hyphen_values = true, value_name = "A")]
        args: Vec<String>,
        /// 工作目录。
        #[arg(long)]
        cwd: Option<String>,
        /// 以 K=V 形式指定的环境变量（可重复）。
        #[arg(long = "env", value_name = "K=V")]
        env: Vec<String>,
        /// dotenv 环境变量文件路径。
        #[arg(long = "env-file", value_name = "F")]
        env_file: Option<String>,
        /// 通过 shell 执行命令。
        #[arg(long)]
        shell: bool,
        /// 服务描述。
        #[arg(long)]
        description: Option<String>,
        /// 停止信号名称（默认 SIGTERM）。
        #[arg(long = "stop-signal", value_name = "SIG")]
        stop_signal: Option<String>,
        /// 逐字段交互式输入
        #[arg(short = 'i', long = "interactive")]
        interactive: bool,
    },
    /// 修改服务字段
    Set {
        /// 服务名称。
        name: String,
        /// 字段名。
        field: String,
        /// 字段值。
        value: Option<String>,
        /// 以 JSON 格式输出。
        #[arg(long = "json", value_name = "JSON")]
        json: Option<String>,
        /// -- 之后传递的参数。
        #[arg(last = true, allow_hyphen_values = true, value_name = "args")]
        rest: Vec<String>,
    },
    /// 清除服务字段
    Unset {
        /// 服务名称。
        name: String,
        /// 字段名。
        field: String,
    },
    /// 删除服务
    #[command(visible_alias = "rm")]
    Remove {
        /// 服务名称。
        name: String,
        /// 强制执行。
        #[arg(long)]
        force: bool,
        /// 同时删除服务的日志文件。
        #[arg(long = "purge-logs")]
        purge_logs: bool,
    },
    /// 使用 $VISUAL/$EDITOR 打开配置文件
    Edit {
        /// 服务名称。
        name: Option<String>,
        /// 仅做校验，不打开编辑器。
        #[arg(long)]
        check: bool,
    },
    /// 前台运行服务（继承终端，Ctrl-C 可停止）
    Run {
        /// 服务名称。
        name: String,
    },
    /// 启动服务（默认后台运行）
    Start {
        /// 服务名称。
        name: String,
        /// 前台运行而非后台运行。
        #[arg(short = 'f', long = "foreground")]
        foreground: bool,
    },
    /// 停止服务
    Stop {
        /// 服务名称。
        name: Option<String>,
        /// 停止所有服务。
        #[arg(long)]
        all: bool,
        /// 超时覆盖值，例如 10s。
        #[arg(long, value_name = "DUR")]
        timeout: Option<String>,
        /// 信号覆盖值，例如 SIGTERM。
        #[arg(long, value_name = "SIG")]
        signal: Option<String>,
        /// 强制执行。
        #[arg(long)]
        force: bool,
    },
    /// 重启服务
    Restart {
        /// 服务名称。
        name: String,
        /// 前台运行而非后台运行。
        #[arg(short = 'f', long = "foreground")]
        foreground: bool,
    },
    /// 显示服务状态
    Status {
        /// 服务名称。
        name: Option<String>,
        /// 以 JSON 格式输出。
        #[arg(long)]
        json: bool,
    },
    /// 查看/跟随/清空日志
    Logs {
        /// 服务名称。
        name: String,
        /// 显示的行数（0 表示全部）。
        #[arg(short = 'n', long = "lines", default_value = "200", value_name = "N")]
        lines: String,
        /// 跟随日志输出。
        #[arg(short = 'f', long = "follow")]
        follow: bool,
        /// 清空日志文件。
        #[arg(long)]
        clear: bool,
        /// 以 JSON 格式输出。
        #[arg(long)]
        json: bool,
    },
}
