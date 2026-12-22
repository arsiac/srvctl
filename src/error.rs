//! CLI 错误类型与退出码辅助函数。

/// 带进程退出码的 CLI 错误。
#[derive(Debug)]
pub struct CliError {
    /// 进程退出码。
    pub code: i32,
    /// 错误信息。
    pub msg: String,
}

/// `Result` 类型别名。
pub type Result<T> = std::result::Result<T, CliError>;

impl CliError {
    /// 实现 `new`。
    pub fn new(code: i32, msg: impl Into<String>) -> Self {
        CliError {
            code,
            msg: msg.into(),
        }
    }
    /// 一般运行时错误（退出码 1）
    pub fn runtime(msg: impl Into<String>) -> Self {
        CliError::new(1, msg)
    }
    /// 用法错误 / 未知服务 / 服务未找到（退出码 2）
    pub fn usage(msg: impl Into<String>) -> Self {
        CliError::new(2, msg)
    }
    /// 实现 `not_found`。
    pub fn not_found(msg: impl Into<String>) -> Self {
        CliError::new(2, msg)
    }
    /// 配置错误（退出码 3）
    pub fn config(msg: impl Into<String>) -> Self {
        CliError::new(3, msg)
    }
    /// 服务已在运行（退出码 4）
    pub fn already_running(msg: impl Into<String>) -> Self {
        CliError::new(4, msg)
    }
}
