use super::pipe::{PIPE_LIMIT, emit_utf8_stream_chunk};
use super::*;

#[tokio::test]
async fn drains_large_pipe_and_keeps_both_ends() {
    let mut input = vec![b'x'; 3 * PIPE_LIMIT];
    input[0] = b'A';
    input[3 * PIPE_LIMIT - 1] = b'Z';
    let output = spawn_pipe_reader(Some(std::io::Cursor::new(input)), false, None)
        .join()
        .await;
    assert!(output.starts_with('A') && output.ends_with('Z'));
    assert!(output.contains("[pipe truncated: 2097152 bytes omitted]"));
    assert!(output.len() < PIPE_LIMIT + 100);
}

#[tokio::test]
async fn streaming_reader_preserves_split_multibyte_utf8() {
    let collected = Arc::new(std::sync::Mutex::new(String::new()));
    let sink = Arc::clone(&collected);
    let mut pending = Vec::new();
    let bytes = "你好世界-stream".as_bytes();
    // 按 2 字节拆分（切在 3 字节中文字符中间），校验拼接无 U+FFFD
    for piece in bytes.chunks(2) {
        emit_utf8_stream_chunk(&mut pending, piece, false, &|is_err, text| {
            assert!(!is_err);
            sink.lock().unwrap().push_str(text);
        });
    }
    assert_eq!(pending, [] as [u8; 0]);
    assert_eq!(collected.lock().unwrap().as_str(), "你好世界-stream");
}

#[cfg(unix)]
#[tokio::test]
async fn timeout_kills_grandchild_process_group_and_preserves_partial_output() {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "printf 'partial-stdout\\n'; sleep 30 & wait"]);
    let out = run_command(cmd, Duration::from_millis(180), CancellationToken::new())
        .await
        .unwrap();
    assert!(out.timed_out);
    assert_eq!(out.exit_code, None);
    assert!(
        out.stdout.contains("partial-stdout"),
        "expected captured output before timeout, got: {:?}",
        out.stdout
    );
}

#[cfg(unix)]
#[tokio::test]
async fn run_command_with_io_pipes_stdin_and_supports_pty_wrapping() {
    let cmd = Command::new("/bin/cat");
    let out = run_command_with_io(
        cmd,
        ProcessIoOptions {
            stdin: Some(b"hello-via-stdin\n".to_vec()),
            use_pty: false,
        },
        Duration::from_secs(5),
        CancellationToken::new(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(out.exit_code, Some(0));
    assert_eq!(out.stdout, "hello-via-stdin\n");

    if let Some((prog, args)) =
        wrap_command_in_pty("/bin/sh", &["-c".to_owned(), "printf pty_ok".to_owned()])
    {
        let mut pty_cmd = Command::new(prog);
        pty_cmd.args(args);
        let pty_out = run_command_with_io(
            pty_cmd,
            ProcessIoOptions::default(),
            Duration::from_secs(5),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(pty_out.exit_code, Some(0));
        assert!(pty_out.stdout.contains("pty_ok"), "{:?}", pty_out.stdout);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn background_grandchild_holding_stdout_does_not_hang_after_child_exit() {
    // 经典挂起绕过用例：直接子进程立即退出，但后台孙进程 `sleep 3600 &` 仍持有 stdout/stderr FD
    let start = Instant::now();
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "printf 'hello-before-bg\\n'; sleep 3600 &"]);
    let out = run_command(cmd, Duration::from_secs(5), CancellationToken::new())
        .await
        .unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "command hung on background grandchild holding stdout"
    );
    assert_eq!(out.exit_code, Some(0));
    assert!(!out.timed_out);
    assert!(
        out.stdout.contains("hello-before-bg"),
        "expected partial output preserved, got: {:?}",
        out.stdout
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cancel_terminates_background_grandchild_quickly() {
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        trigger.cancel();
    });

    let start = Instant::now();
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "sleep 3600 & wait"]);
    let res = run_command(cmd, Duration::from_secs(30), cancel).await;
    assert!(matches!(res, Err(SandboxError::Cancelled)));
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_future_kills_process_group_via_raii_guard() {
    let marker = tempfile::tempdir().unwrap();
    let pid_file = marker.path().join("child.pid");
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        "sleep 3600 & echo $! > \"$1\"; wait",
        "sh",
        &pid_file.display().to_string(),
    ]);

    // 启动后短暂等待 pid 文件落盘，随后直接 Drop run_command Future
    let fut = run_command(cmd, Duration::from_secs(30), CancellationToken::new());
    let _ = tokio::time::timeout(Duration::from_millis(250), fut).await;

    if let Ok(raw_pid) = std::fs::read_to_string(&pid_file)
        && let Ok(grandchild_pid) = raw_pid.trim().parse::<i32>()
        && let Some(typed) = rustix::process::Pid::from_raw(grandchild_pid)
    {
        // 给内核短暂时间完成 SIGKILL 清理
        let mut dead = false;
        for _ in 0..20 {
            if rustix::process::test_kill_process(typed).is_err() {
                dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            dead,
            "grandchild PID {grandchild_pid} survived ProcessGroupGuard drop"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn resource_limits_enforces_max_file_size() {
    let ws = tempfile::tempdir().unwrap();
    let target = ws.path().join("too_big.bin");
    let limits = ResourceLimits {
        max_file_size_bytes: Some(1024),
        ..ResourceLimits::default()
    };
    let (prog, args) = limits.wrap_command(
        "/bin/sh",
        &[
            "-c".to_owned(),
            "dd if=/dev/zero of=\"$1\" bs=1024 count=64 2>/dev/null".to_owned(),
            "sh".to_owned(),
            target.display().to_string(),
        ],
    );
    let mut cmd = Command::new(prog);
    cmd.args(args);
    let out = run_command(cmd, Duration::from_secs(5), CancellationToken::new())
        .await
        .unwrap();
    assert_ne!(out.exit_code, Some(0));
    if let Ok(meta) = std::fs::metadata(&target) {
        assert!(
            meta.len() <= 2048,
            "expected file size capped by RLIMIT_FSIZE, got {}",
            meta.len()
        );
    }
}

#[tokio::test]
async fn bounded_drain_timeout_preserves_already_buffered_partial_output() {
    use tokio::io::AsyncWriteExt;

    let (mut writer, reader) = tokio::io::duplex(4096);
    let handle = spawn_pipe_reader(Some(reader), false, None);
    writer.write_all(b"already-buffered-line\n").await.unwrap();
    writer.flush().await.unwrap();
    // 故意保持 writer 打开，模拟脱离 PGID 的孙进程永久持有管道写端
    tokio::time::sleep(Duration::from_millis(30)).await;

    let captured = collect_reader_bounded(handle, Duration::from_millis(50)).await;
    drop(writer);
    assert_eq!(captured, "already-buffered-line\n");
}

#[cfg(unix)]
#[test]
fn resource_limits_wrap_command_uses_portable_ulimit_and_exec_double_dash() {
    let limits = ResourceLimits {
        max_processes: Some(128),
        max_file_size_bytes: Some(2048),
        max_cpu_secs: Some(60),
        max_address_space_bytes: Some(1024 * 1024),
    };
    let (prog, args) = limits.wrap_command("-weird-bin", &["arg1".to_owned()]);
    assert_eq!(prog, "/bin/sh");
    assert_eq!(args[0], "-c");
    let script = &args[1];
    assert!(script.contains("ulimit -f 4 2>/dev/null || ulimit -S -f 4 2>/dev/null || true;"));
    assert!(script.contains("ulimit -t 60 2>/dev/null || ulimit -S -t 60 2>/dev/null || true;"));
    assert!(script.contains("ulimit -u 128 2>/dev/null || ulimit -p 128 2>/dev/null || true;"));
    assert!(!script.contains("(ulimit"));
    assert!(script.ends_with("case \"$1\" in -*) exec env -- \"$@\" ;; *) exec \"$@\" ;; esac"));
    assert_eq!(args[3], "-weird-bin");
    assert_eq!(args[4], "arg1");
}

#[cfg(unix)]
#[tokio::test]
async fn resource_limits_silences_hard_limit_raise_error_and_execs_dash_program_safely() {
    let limits = ResourceLimits {
        max_file_size_bytes: Some(u64::MAX / 2),
        max_cpu_secs: Some(u64::MAX / 2),
        max_processes: Some(256),
        max_address_space_bytes: None,
    };
    let (prog, args) = limits.wrap_command("/bin/echo", &["hello".to_owned()]);
    let mut cmd = Command::new(prog);
    cmd.args(args);
    let out = run_command(cmd, Duration::from_secs(5), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0));
    assert_eq!(out.stdout.trim(), "hello");
    assert!(
        out.stderr.trim().is_empty(),
        "unexpected ulimit stderr: {:?}",
        out.stderr
    );
}

#[cfg(unix)]
#[tokio::test]
async fn clean_exit_does_not_signal_reaped_pgid_when_pipes_close_immediately() {
    let stdout_reader = spawn_pipe_reader(Some(std::io::Cursor::new(b"ok\n")), false, None);
    let stderr_reader = spawn_pipe_reader(Some(std::io::Cursor::new(b"")), true, None);
    // 传入一个假想 PID，验证管道自然关闭时绝不会触发信号发送路径
    let mut guard = ProcessGroupGuard::new(
        Some(999_999),
        None,
        stdout_reader.task.abort_handle(),
        stderr_reader.task.abort_handle(),
    );
    let (outcome, signaled) = drain_pipes_after_clean_exit_inner(
        stdout_reader,
        stderr_reader,
        Some(999_999),
        &mut guard,
        Instant::now() + Duration::from_secs(5),
        &CancellationToken::new(),
    )
    .await;
    guard.disarm_all();
    assert!(
        !signaled,
        "clean exit with closed pipes must not signal reaped PGID"
    );
    match outcome {
        PipeDrainOutcome::Completed { stdout, stderr } => {
            assert_eq!(stdout, "ok\n");
            assert_eq!(stderr, "");
        }
        _ => panic!("expected clean completion"),
    }
}

#[tokio::test]
async fn abort_and_snapshot_preserves_output_after_reader_eof_finalization() {
    let handle = spawn_pipe_reader(
        Some(std::io::Cursor::new(b"hello-after-eof".to_vec())),
        false,
        None,
    );
    while !handle.task.is_finished() {
        tokio::task::yield_now().await;
    }
    assert_eq!(handle.snapshot(), "hello-after-eof");
    assert_eq!(handle.abort_and_snapshot(), "hello-after-eof");
}
