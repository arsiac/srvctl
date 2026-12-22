//! srvctl —— 本地服务启动/停止管理工具。

mod cli;
mod commands;
mod config;
mod error;
mod lock;
mod logs;
mod paths;
mod proc;
mod state;
mod sys;

use clap::Parser;
use cli::Cli;
use paths::{Paths, PathsEnv};

fn main() {
    let cli = Cli::parse();
    let env = PathsEnv::from_process(cli.config.clone());
    let paths = Paths::resolve(&env);
    match commands::dispatch(&cli.command, &paths, &env) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            if !e.msg.is_empty() {
                eprintln!("srvctl: {}", e.msg);
            }
            std::process::exit(e.code);
        }
    }
}
