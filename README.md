# srvctl

一个本地服务管理工具：服务以声明式的方式写在 TOML 配置文件中，配置、运行状态与日志分别存放在独立目录里（Linux 遵循 XDG 约定）。
srvctl 可以在前台或后台启动/停止服务、编辑服务定义、查看日志。它没有常驻守护进程，进程管理依赖 PID 文件、进程组/会话以及 flock 控制锁。

## 构建

```bash
cargo build --release
cargo test
```

## 使用

### 配置示例

```toml
version = 1

[settings]
stop_timeout = "10s"     # 收到 SIGTERM 后等待多久再发送 SIGKILL
# shell = "/bin/sh"      # shell=true 时使用的 shell 解释器（Unix 默认取 $SHELL 或 /bin/sh；Windows 忽略 $SHELL，默认 cmd.exe）

[services.my-service]
label       = "我的服务"
description = "示例服务"
command     = "java"
args = [
  "-jar", "app.jar",
  "--server.port=8081",
]
cwd      = "/path/to/project"
shell    = false
env_file = "/path/to/project/.env"
stop_signal = "SIGTERM"

[services.my-service.env]
JAVA_HOME  = "/usr/lib/jvm/java-25-openjdk-amd64"
MAVEN_OPTS = "-Xmx2g -XX:+UseG1GC"
```

可用字段：`label`、`description`、`command`（必填）、`args`、`cwd`（默认 `~`）、`env`、`env_file`、`shell`、`stop_signal`。

- 当 `shell = true` 时，`command` 是一条完整的命令行，且 `args` 必须为空；`${...}`/`~` 由 shell 自己展开。
- `${config_dir}`、`${env:NAME}` 与 `${env:NAME:-default}` 会在服务启动时展开；`$$` 表示字面量 `$`。`${env:NAME}` 读取的是 CLI 进程的环境变量。`env_file` 按 dotenv 规则解析，不做插值展开。
- 环境变量优先级：继承的进程环境 < `env_file` < 显式 `env`。
- 通过 `add`/`set` 写入的相对 `cwd`/`env_file` 会按调用时的当前目录转换成绝对路径保存；以 `~` 开头或包含 `${...}` 的值则原样保存。手写配置中的相对路径按配置文件所在目录解析。

### 命令

```bash
srvctl paths                                   # 显示解析后的路径与 config-id
srvctl validate                                # 校验配置（有错误时退出码为 3）
srvctl list | ls [--json]                      # 列出服务及其状态
srvctl show <name> [--json]                    # 显示服务定义

srvctl add <name> --command CMD [--arg A]... [--cwd DIR] \
  [--env K=V]... [--env-file F] [--shell] [--label L] \
  [--description D] [--stop-signal SIG]
srvctl add <name> -i                           # 交互式输入
srvctl set <name> <field> [<value>] [--json V] [-- <args...>]
srvctl unset <name> <field>
srvctl remove | rm <name> [--force] [--purge-logs]
srvctl edit [name] [--check]                   # 用 $VISUAL/$EDITOR 打开配置文件

srvctl run <name>                              # 前台运行，Ctrl-C 停止
srvctl start <name> [-f|--foreground]          # 默认后台启动
srvctl stop <name> [--timeout 10s] [--signal SIGTERM] [--force]
srvctl stop --all [--timeout 10s] [--signal SIGTERM] [--force]
srvctl restart <name> [-f]

srvctl status [<name>] [--json]
srvctl logs <name> [-n 200] [-f|--follow] [--clear] [--json]
```

`set` 支持的字段：`command`、`cwd`、`env_file`、`label`、`description`、`shell`（`true`/`false`/`1`/`0`）、`stop_signal`、`args`（`--json '["a","b"]'` 或 `-- a b`）、`env.<K>`（`env.` 之后的全部内容都是键名，可以包含点号）。`unset` 支持相同的字段，但不包括 `command`，另外还支持 `env`（清空整张表）和 `env.<K>`。

示例：

```bash
srvctl add my-service \
  --label "我的服务" \
  --command mvn \
  --cwd "/path/to/project" \
  --arg "exec:java" \
  --arg "-Dexec.mainClass=com.example.App" \
  --arg "--server.port=8081" \
  --env JAVA_HOME=/usr/lib/jvm/java-25-openjdk-amd64 \
  --env MAVEN_OPTS="-Xmx2g -XX:+UseG1GC"
```
