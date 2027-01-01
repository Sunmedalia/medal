//! `medal` 二进制终端入口：初始化异步运行时、日志过滤器并委派 [`medal_cli::run_cli`]。

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use clap::Parser;
use medal_cli::catalog_cache::default_medal_home;
use medal_cli::cli::Cli;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

#[derive(Clone)]
enum LogTarget {
    Stderr,
    File(Arc<Mutex<File>>),
    Sink,
}

enum LogGuard {
    Stderr(io::Stderr),
    File(Arc<Mutex<File>>),
    Sink,
}

impl Write for LogGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Stderr(err) => err.write(buf),
            Self::File(file) => match file.lock() {
                Ok(mut f) => f.write(buf),
                Err(_) => Ok(buf.len()),
            },
            Self::Sink => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Stderr(err) => err.flush(),
            Self::File(file) => match file.lock() {
                Ok(mut f) => f.flush(),
                Err(_) => Ok(()),
            },
            Self::Sink => Ok(()),
        }
    }
}

impl<'a> MakeWriter<'a> for LogTarget {
    type Writer = LogGuard;

    fn make_writer(&'a self) -> Self::Writer {
        match self {
            Self::Stderr => LogGuard::Stderr(io::stderr()),
            Self::File(f) => LogGuard::File(Arc::clone(f)),
            Self::Sink => LogGuard::Sink,
        }
    }
}

const MAX_TUI_LOG_BYTES: u64 = 5 * 1024 * 1024;

fn select_log_target(cli: &Cli) -> LogTarget {
    if !cli.will_use_tui() {
        return LogTarget::Stderr;
    }
    if cli.ephemeral {
        return LogTarget::Sink;
    }
    let log_path = default_medal_home().join("logs").join("tui.log");
    if let Some(parent) = log_path.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return LogTarget::Sink;
    }
    if let Ok(meta) = std::fs::metadata(&log_path)
        && meta.len() > MAX_TUI_LOG_BYTES
    {
        let _ = std::fs::rename(&log_path, log_path.with_extension("log.1"));
    }
    match OpenOptions::new().create(true).append(true).open(&log_path) {
        Ok(file) => LogTarget::File(Arc::new(Mutex::new(file))),
        Err(_) => LogTarget::Sink,
    }
}

fn main() -> ExitCode {
    // 借鉴 OpenAI Codex arg0/自派发模式：在启动 Tokio 异步线程池之前同步拦截内置 Linux 沙箱入口，
    // 彻底避免多线程进程中施加 Landlock/Seccomp 或 `exec` 的安全隐患。
    if let Some(code) = medal_sandbox::maybe_run_linux_sandbox_helper_from_env() {
        return code;
    }
    medal_sandbox::register_current_exe_as_linux_helper();

    // Help and version can exit before creating worker threads.
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("medal error: failed to start async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async_main(cli))
}

async fn async_main(cli: Cli) -> ExitCode {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(cli.log_level.as_str()));
    let target = select_log_target(&cli);
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(target)
        .with_ansi(!cli.will_use_tui())
        .try_init();

    match Box::pin(medal_cli::run_cli(cli)).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("medal error: {err}");
            ExitCode::FAILURE
        }
    }
}
