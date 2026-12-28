//! `medal` 二进制终端入口：初始化异步运行时、日志过滤器并委派 [`medal_cli::run_cli`]。

use std::io;
use std::process::ExitCode;

use clap::Parser;
use medal_cli::cli::Cli;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(cli.log_level.as_str()));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .try_init();

    match medal_cli::run_cli(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("medal error: {err}");
            ExitCode::FAILURE
        }
    }
}
