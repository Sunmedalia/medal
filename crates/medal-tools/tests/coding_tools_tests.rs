//! `medal-tools` Coding 工具包全功能测试（不依赖 `medal-sandbox`，内置轻量 `TestSandbox`）。

use std::error::Error;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{
    CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, ProgressSender, SandboxError,
    ToolContext, ToolError, ToolRegistry,
};
use medal_protocol::{SessionId, ToolCallId, TurnId};
use medal_tools::{CodingToolpack, register_coding_tools};
use serde_json::json;
use tempfile::tempdir;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

struct TestSandbox {
    root: PathBuf,
    split_stdout_lines: bool,
}

impl TestSandbox {
    fn new(root: &Path) -> TestResult<Self> {
        Ok(Self {
            root: std::fs::canonicalize(root)?,
            split_stdout_lines: false,
        })
    }
}

#[async_trait]
impl ExecutionSandbox for TestSandbox {
    fn validate_path(&self, path: &Path, _access: PathAccess) -> Result<PathBuf, SandboxError> {
        let joined = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        let mut normalized = PathBuf::new();
        for comp in joined.components() {
            match comp {
                Component::ParentDir => {
                    let _ = normalized.pop();
                }
                Component::CurDir => {}
                other => normalized.push(other.as_os_str()),
            }
        }
        if !normalized.starts_with(&self.root) {
            return Err(SandboxError::PathOutsideWorkspace {
                path: normalized,
                workspace_root: self.root.clone(),
            });
        }
        Ok(normalized)
    }

    async fn exec(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        self.exec_streaming(spec, cancel, Arc::new(|_, _| {})).await
    }

    async fn exec_streaming(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
        on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
    ) -> Result<CommandOutput, SandboxError> {
        use tokio::io::AsyncReadExt;

        let safe_cwd = self.validate_path(&spec.cwd, PathAccess::Read)?;
        if cancel.is_cancelled() {
            return Err(SandboxError::Cancelled);
        }
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .current_dir(safe_cwd)
            .envs(&spec.env)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|err| SandboxError::ExecutionFailed {
            message: err.to_string(),
        })?;
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let cb_out = Arc::clone(&on_chunk);
        let split_lines = self.split_stdout_lines;
        let out_task = tokio::spawn(async move {
            let mut full = String::new();
            let mut buf = [0_u8; 1024];
            if let Some(pipe) = stdout_pipe.as_mut() {
                while let Ok(n) = pipe.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let s = String::from_utf8_lossy(&buf[..n]);
                    if split_lines {
                        for chunk in s.split_inclusive('\n') {
                            cb_out(false, chunk);
                        }
                    } else {
                        cb_out(false, &s);
                    }
                    full.push_str(&s);
                }
            }
            full
        });
        let err_task = tokio::spawn(async move {
            let mut full = String::new();
            let mut buf = [0_u8; 1024];
            if let Some(pipe) = stderr_pipe.as_mut() {
                while let Ok(n) = pipe.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let s = String::from_utf8_lossy(&buf[..n]);
                    on_chunk(true, &s);
                    full.push_str(&s);
                }
            }
            full
        });

        tokio::select! {
            () = cancel.cancelled() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                out_task.abort();
                err_task.abort();
                Err(SandboxError::Cancelled)
            }
            status_res = child.wait() => {
                let status = status_res.map_err(|err| SandboxError::ExecutionFailed {
                    message: err.to_string(),
                })?;
                Ok(CommandOutput {
                    exit_code: status.code(),
                    stdout: out_task.await.unwrap_or_default(),
                    stderr: err_task.await.unwrap_or_default(),
                    timed_out: false,
                })
            }
        }
    }
}

fn make_ctx(root: &Path, sandbox: Arc<dyn ExecutionSandbox>) -> ToolContext {
    ToolContext {
        session_id: SessionId::new(),
        turn_id: TurnId::new(),
        call_id: ToolCallId::new("test_call").unwrap_or_else(|_| unreachable!()),
        workspace_root: root.to_path_buf(),
        sandbox,
        cancel: CancellationToken::new(),
        progress: ProgressSender::noop(),
        user_question: None,
    }
}

fn first_text(out: &medal_core::ToolOutput) -> String {
    out.content
        .iter()
        .filter_map(|b| match b {
            medal_protocol::ToolOutputBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn registers_coding_toolpack_with_deterministic_specs_and_schemas() -> TestResult {
    let mut reg = ToolRegistry::new();
    let count = register_coding_tools(&mut reg, None).await?;
    assert_eq!(count, 8);

    let names: Vec<String> = reg.specs().into_iter().map(|s| s.name).collect();
    assert_eq!(
        names,
        vec![
            "edit_file",
            "glob",
            "grep",
            "list_dir",
            "multi_edit",
            "read_file",
            "shell_exec",
            "write_file"
        ]
    );
    for spec in reg.specs() {
        assert!(spec.input_schema["properties"].is_object());
    }
    assert_eq!(
        medal_core::ToolProvider::name(&CodingToolpack::new()),
        "coding-toolpack"
    );
    Ok(())
}

#[tokio::test]
async fn write_read_and_edit_file_handle_ranges_binaries_and_diffs() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    let mut reg = ToolRegistry::new();
    register_coding_tools(&mut reg, None).await?;
    let write_tool = reg.get("write_file").ok_or("missing write_file")?;
    let read_tool = reg.get("read_file").ok_or("missing read_file")?;
    let edit_tool = reg.get("edit_file").ok_or("missing edit_file")?;

    // 1. 嵌套写文件
    let write_out = write_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "path": "src/lib.rs",
                "content": "fn alpha() {}\nfn beta() {}\nfn gamma() {}\nfn beta_two() {}\n"
            }),
        )
        .await?;
    assert!(first_text(&write_out).contains("4 lines"));

    // 2. 指定行号范围读取
    let read_out = read_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "src/lib.rs", "start_line": 2, "end_line": 3 }),
        )
        .await?;
    let read_txt = first_text(&read_out);
    assert!(read_txt.contains("lines 2-3 of 4"));
    assert!(read_txt.contains("2 | fn beta() {}"));
    assert!(!read_txt.contains("fn alpha()"));

    // 3. 拦截二进制文件读取与路径逃逸
    std::fs::write(root.join("bin.dat"), b"abc\0def")?;
    let bin_err = read_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "bin.dat" }),
        )
        .await
        .err()
        .ok_or("expected binary error")?;
    assert!(matches!(bin_err, ToolError::ExecutionFailed { .. }));

    let esc_err = read_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "../outside.txt" }),
        )
        .await
        .err()
        .ok_or("expected sandbox violation")?;
    assert!(matches!(esc_err, ToolError::SandboxViolation { .. }));

    // 4. edit_file：0 匹配报错、多处匹配默认报错、replace_all 与单点 diff
    let missing_err = edit_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "src/lib.rs", "old_text": "nope", "new_text": "x" }),
        )
        .await
        .err()
        .ok_or("expected not found")?;
    assert!(matches!(missing_err, ToolError::ExecutionFailed { .. }));

    let ambig_err = edit_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "src/lib.rs", "old_text": "beta", "new_text": "delta" }),
        )
        .await
        .err()
        .ok_or("expected ambiguity error")?;
    assert!(ambig_err.to_string().contains("matched 2 times"));

    let single_edit = edit_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "path": "src/lib.rs",
                "old_text": "fn alpha() {}",
                "new_text": "fn alpha() { println!(\"ok\"); }"
            }),
        )
        .await?;
    assert!(first_text(&single_edit).contains("-fn alpha() {}"));
    assert!(first_text(&single_edit).contains("+fn alpha() { println!(\"ok\"); }"));

    let all_edit = edit_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "path": "src/lib.rs",
                "old_text": "beta",
                "new_text": "delta",
                "replace_all": true
            }),
        )
        .await?;
    assert!(first_text(&all_edit).contains("applied 2 edit(s)"));
    Ok(())
}

#[tokio::test]
async fn glob_and_grep_respect_gitignore_and_filters() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    std::fs::create_dir_all(root.join("src/nested"))?;
    std::fs::create_dir_all(root.join("ignored_dir"))?;
    // ignore crate 仅在存在 .git 目录或启用默认配置时读取 .gitignore，WalkBuilder::git_ignore(true) 默认要求 .git
    std::fs::create_dir_all(root.join(".git"))?;
    std::fs::write(root.join(".gitignore"), "ignored_dir/\n*.log\n")?;
    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n")?;
    std::fs::write(root.join("src/main.rs"), "fn main() { let Needle = 1; }\n")?;
    std::fs::write(
        root.join("src/nested/mod.rs"),
        "pub fn needle_helper() {}\n",
    )?;
    std::fs::write(root.join("ignored_dir/skip.rs"), "fn needle_ignored() {}\n")?;
    std::fs::write(root.join("debug.log"), "needle in log\n")?;

    let mut reg = ToolRegistry::new();
    register_coding_tools(&mut reg, None).await?;
    let glob_tool = reg.get("glob").ok_or("missing glob")?;
    let grep_tool = reg.get("grep").ok_or("missing grep")?;

    let rs_files = glob_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "pattern": "**/*.rs" }),
        )
        .await?;
    let rs_txt = first_text(&rs_files);
    let mut rs_lines: Vec<&str> = rs_txt.lines().collect();
    rs_lines.sort_unstable();
    assert_eq!(rs_lines, vec!["src/main.rs", "src/nested/mod.rs"]);

    // 验证 base_dir 场景下返回的路径仍相对工作区根，且支持花括号展开
    let base_dir_files = glob_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "pattern": "**/*.{rs,toml}", "base_dir": "src" }),
        )
        .await?;
    let base_txt = first_text(&base_dir_files);
    let mut base_lines: Vec<&str> = base_txt.lines().collect();
    base_lines.sort_unstable();
    assert_eq!(base_lines, vec!["src/main.rs", "src/nested/mod.rs"]);

    let toml_files = glob_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "pattern": "*.toml" }),
        )
        .await?;
    assert_eq!(first_text(&toml_files), "Cargo.toml");

    let grep_out = grep_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "pattern": "needle",
                "include": "*.rs",
                "case_insensitive": true
            }),
        )
        .await?;
    let grep_txt = first_text(&grep_out);
    assert!(grep_txt.contains("src/main.rs:1:"));
    assert!(grep_txt.contains("src/nested/mod.rs:1:"));
    assert!(!grep_txt.contains("ignored_dir"));
    assert!(!grep_txt.contains("debug.log"));

    let bad_regex = grep_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "pattern": "[unclosed" }),
        )
        .await
        .err()
        .ok_or("expected invalid regex error")?;
    assert!(matches!(bad_regex, ToolError::InvalidInput { .. }));

    Ok(())
}

#[tokio::test]
async fn shell_exec_captures_output_nonzero_exit_and_sandbox_errors() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    let mut reg = ToolRegistry::new();
    register_coding_tools(&mut reg, None).await?;
    let shell = reg.get("shell_exec").ok_or("missing shell_exec")?;

    let ok = shell
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "command": "printf 'hello-shell'" }),
        )
        .await?;
    assert!(!ok.is_error);
    assert!(first_text(&ok).contains("exit_code: 0"));
    assert!(first_text(&ok).contains("hello-shell"));

    let nonzero = shell
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "command": "echo 'boom' >&2; exit 7" }),
        )
        .await?;
    assert!(nonzero.is_error);
    assert!(first_text(&nonzero).contains("exit_code: 7"));
    assert!(first_text(&nonzero).contains("boom"));

    let bad_cwd = shell
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "command": "pwd", "cwd": "../../etc" }),
        )
        .await
        .err()
        .ok_or("expected sandbox violation")?;
    assert!(matches!(bad_cwd, ToolError::SandboxViolation { .. }));

    // 验证 shell_exec 声明了超过 600s 的看门狗上限
    assert!(
        shell
            .max_timeout()
            .is_some_and(|d| d >= std::time::Duration::from_secs(600))
    );

    Ok(())
}

#[tokio::test]
async fn list_dir_respects_gitignore_depth_and_entry_cap() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    std::fs::create_dir_all(root.join("crates/core/src"))?;
    std::fs::create_dir_all(root.join("ignored_dir"))?;
    std::fs::write(root.join(".gitignore"), "ignored_dir/\n")?;
    std::fs::write(root.join("Cargo.toml"), "[workspace]\n")?;
    std::fs::write(root.join("crates/core/src/lib.rs"), "pub fn ok() {}\n")?;
    std::fs::write(root.join("ignored_dir/skip.txt"), "skip")?;

    let mut reg = ToolRegistry::new();
    register_coding_tools(&mut reg, None).await?;
    let list_dir = reg.get("list_dir").ok_or("missing list_dir")?;

    // 无 .git 目录也应遵守 .gitignore（require_git(false)），且默认 depth=2 不展开到第 3 层 src/lib.rs
    let out = list_dir
        .execute(make_ctx(&root, Arc::clone(&sb)), json!({}))
        .await?;
    let txt = first_text(&out);
    assert!(txt.contains("crates/"));
    assert!(txt.contains("Cargo.toml"));
    assert!(!txt.contains("ignored_dir"));
    assert!(!txt.contains("lib.rs"));

    // 增大 depth=4 即可看到深层文件
    let deep = list_dir
        .execute(make_ctx(&root, Arc::clone(&sb)), json!({ "max_depth": 4 }))
        .await?;
    assert!(first_text(&deep).contains("lib.rs"));

    // 尾随斜杠不应渲染出双斜杠
    let slash_out = list_dir
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "crates/" }),
        )
        .await?;
    let slash_txt = first_text(&slash_out);
    assert!(slash_txt.starts_with("crates/\n"));
    assert!(!slash_txt.starts_with("crates//"));

    // 传入文件路径时给出清晰指引
    let file_err = list_dir
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "Cargo.toml" }),
        )
        .await
        .err()
        .ok_or("expected not-a-dir error")?;
    assert!(file_err.to_string().contains("read_file"));
    Ok(())
}

#[tokio::test]
async fn edit_and_multi_edit_support_crlf_trailing_ws_atomicity_and_staleness() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    let mut reg = ToolRegistry::new();
    register_coding_tools(&mut reg, None).await?;
    let read_tool = reg.get("read_file").ok_or("missing read_file")?;
    let edit_tool = reg.get("edit_file").ok_or("missing edit_file")?;

    // 1. CRLF 文件：read_file 标注 CRLF，edit_file 传入 LF 仍可匹配并保留原文件 CRLF
    std::fs::write(root.join("win.rs"), "fn a() {}\r\nfn b() {}\r\n")?;
    let r = read_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "win.rs" }),
        )
        .await?;
    assert!(first_text(&r).contains("CRLF"));

    let e = edit_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "path": "win.rs",
                "old_text": "fn a() {}\nfn b() {}",
                "new_text": "fn a() { 1 }\nfn b() { 2 }"
            }),
        )
        .await?;
    assert!(first_text(&e).contains("CRLF/LF"));
    let win_disk = std::fs::read_to_string(root.join("win.rs"))?;
    assert_eq!(win_disk, "fn a() { 1 }\r\nfn b() { 2 }\r\n");

    // 1b. 混合行尾文件中编辑 CRLF 片段时，未改动的 LF 行必须保持 LF；纯行尾差异空编辑被拒绝
    std::fs::write(
        root.join("mixed.rs"),
        "lf_header\nwin_a\r\nwin_b\r\nlf_footer\n",
    )?;
    let _ = edit_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "path": "mixed.rs",
                "old_text": "win_a\nwin_b",
                "new_text": "win_A\nwin_B"
            }),
        )
        .await?;
    assert_eq!(
        std::fs::read_to_string(root.join("mixed.rs"))?,
        "lf_header\nwin_A\r\nwin_B\r\nlf_footer\n"
    );

    let eol_noop = edit_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "path": "mixed.rs",
                "old_text": "lf_header\r\nwin_A",
                "new_text": "lf_header\nwin_A"
            }),
        )
        .await
        .err()
        .ok_or("expected line-ending-only noop to fail")?;
    assert!(matches!(eol_noop, ToolError::InvalidInput { .. }));

    // 2. 行尾空白保守回退匹配 + old_text == new_text 拦截
    std::fs::write(root.join("ws.rs"), "let x = 1;   \nlet y = 2;\n")?;
    let noop_err = edit_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "ws.rs", "old_text": "let y = 2;", "new_text": "let y = 2;" }),
        )
        .await
        .err()
        .ok_or("expected identical error")?;
    assert!(matches!(noop_err, ToolError::InvalidInput { .. }));

    let ws_edit = edit_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "path": "ws.rs",
                "old_text": "let x = 1;\nlet y = 2;",
                "new_text": "let x = 42;\nlet y = 2;"
            }),
        )
        .await?;
    assert!(first_text(&ws_edit).contains("trailing whitespace"));
    assert_eq!(
        std::fs::read_to_string(root.join("ws.rs"))?,
        "let x = 42;\nlet y = 2;\n"
    );
    Ok(())
}

#[tokio::test]
async fn multi_edit_is_atomic_and_detects_stale_files() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    let mut reg = ToolRegistry::new();
    register_coding_tools(&mut reg, None).await?;
    let read_tool = reg.get("read_file").ok_or("missing read_file")?;
    let edit_tool = reg.get("edit_file").ok_or("missing edit_file")?;
    let multi_tool = reg.get("multi_edit").ok_or("missing multi_edit")?;

    // 1. multi_edit 原子性：第 2 步失败时第 1 步不得落盘
    std::fs::write(root.join("multi.rs"), "one\ntwo\nthree\n")?;
    let fail_multi = multi_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "path": "multi.rs",
                "edits": [
                    { "old_text": "one", "new_text": "ONE" },
                    { "old_text": "nonexistent", "new_text": "X" }
                ]
            }),
        )
        .await
        .err()
        .ok_or("expected multi_edit rollback")?;
    assert!(fail_multi.to_string().contains("edit #2 failed"));
    assert_eq!(
        std::fs::read_to_string(root.join("multi.rs"))?,
        "one\ntwo\nthree\n"
    );

    // 全部合法时一次性提交并输出 unified diff
    let ok_multi = multi_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "path": "multi.rs",
                "edits": [
                    { "old_text": "one", "new_text": "ONE" },
                    { "old_text": "three", "new_text": "THREE" }
                ]
            }),
        )
        .await?;
    assert!(first_text(&ok_multi).contains("applied 2 edit step(s)"));
    assert_eq!(
        std::fs::read_to_string(root.join("multi.rs"))?,
        "ONE\ntwo\nTHREE\n"
    );

    // 4. 陈旧文件检测：read_file 后外部改写磁盘 -> 下次 edit_file 报错提示重读
    let _ = read_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "multi.rs" }),
        )
        .await?;
    std::fs::write(root.join("multi.rs"), "EXTERNAL CHANGE\nONE\ntwo\nTHREE\n")?;
    let stale_err = edit_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "multi.rs", "old_text": "two", "new_text": "TWO" }),
        )
        .await
        .err()
        .ok_or("expected stale file error")?;
    assert!(stale_err.to_string().contains("changed on disk"));
    Ok(())
}

#[tokio::test]
async fn read_file_and_grep_enhanced_modes_work() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    let mut reg = ToolRegistry::new();
    register_coding_tools(&mut reg, None).await?;
    let read_tool = reg.get("read_file").ok_or("missing read_file")?;
    let grep_tool = reg.get("grep").ok_or("missing grep")?;

    // 1. 显式 end_line 超过 400 行不应被静默截断在 400，且超长单行应截断
    let mut big = String::new();
    for i in 1..=550 {
        use std::fmt::Write as _;
        if i == 10 {
            big.push_str(&"z".repeat(2500));
            big.push('\n');
        } else {
            let _ = writeln!(big, "line-{i}");
        }
    }
    std::fs::write(root.join("big.txt"), &big)?;
    let r = read_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "big.txt", "start_line": 1, "end_line": 500 }),
        )
        .await?;
    let r_txt = first_text(&r);
    assert!(r_txt.contains("lines 1-500 of 550"));
    assert!(r_txt.contains("500 | line-500"));
    assert!(r_txt.contains("[line truncated: 2500 chars]"));

    // 1b. 无换行的超长单行（超过单行缓冲上限）必须有界截断且不 OOM
    let huge_single_line = "m".repeat(20_000);
    std::fs::write(root.join("minified.json"), &huge_single_line)?;
    let mini = read_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "minified.json" }),
        )
        .await?;
    let mini_txt = first_text(&mini);
    assert!(mini_txt.contains("[line truncated: 20000 bytes]"));
    assert!(mini_txt.len() < 4_000);

    // 2. grep：context_lines / fixed_strings / exclude / files_with_matches / count
    std::fs::write(root.join("a.rs"), "before\nlet v = a[0] + b;\nafter\n")?;
    std::fs::write(root.join("b.lock"), "let v = a[0] + b;\n")?;

    let ctx_out = grep_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "pattern": "a[0]",
                "fixed_strings": true,
                "context_lines": 1,
                "exclude": "*.lock"
            }),
        )
        .await?;
    let ctx_txt = first_text(&ctx_out);
    assert!(ctx_txt.contains("a.rs-1- before"));
    assert!(ctx_txt.contains("a.rs:2: let v = a[0] + b;"));
    assert!(ctx_txt.contains("a.rs-3- after"));
    assert!(!ctx_txt.contains("b.lock"));

    let files_only = grep_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "pattern": "a[0]",
                "fixed_strings": true,
                "output_mode": "files_with_matches"
            }),
        )
        .await?;
    assert_eq!(first_text(&files_only), "a.rs\nb.lock");

    let count_out = grep_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "pattern": "a[0]",
                "fixed_strings": true,
                "output_mode": "count",
                "exclude": "*.lock"
            }),
        )
        .await?;
    assert_eq!(first_text(&count_out), "a.rs: 1");

    // 3. 单文件命中全局 max_matches 时不应误报 per-file cap
    let many_lines = (1..=10)
        .map(|i| format!("needle-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(root.join("many.txt"), many_lines)?;
    let capped = grep_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "path": "many.txt",
                "pattern": "needle-",
                "max_matches": 3
            }),
        )
        .await?;
    let capped_txt = first_text(&capped);
    assert!(capped_txt.contains("stopped at max_matches=3"));
    assert!(!capped_txt.contains("per-file cap"));
    Ok(())
}

#[tokio::test]
async fn todo_write_validates_and_emits_todo_update() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    let mut reg = ToolRegistry::new();
    let pack = CodingToolpack::new().with_todo_write(true);
    reg.register_provider(&pack).await?;
    let tool = reg.get("todo_write").ok_or("missing todo_write")?;

    let out = tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "items": [
                    {"id": "1", "content": "Read files", "status": "completed"},
                    {"id": "2", "content": "Patch bug", "status": "in_progress"}
                ]
            }),
        )
        .await?;
    assert!(!out.is_error);
    assert!(first_text(&out).contains("1 completed, 1 in_progress"));
    assert_eq!(out.todo_update.as_ref().map(Vec::len), Some(2));

    let dup_err = tool
        .execute(
            make_ctx(&root, sb),
            json!({
                "items": [
                    {"id": "1", "content": "A", "status": "pending"},
                    {"id": "1", "content": "B", "status": "pending"}
                ]
            }),
        )
        .await;
    assert!(matches!(dup_err, Err(ToolError::InvalidInput { .. })));
    Ok(())
}

#[tokio::test]
async fn ask_user_handles_interactive_reply_and_headless_fallback() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    let mut reg = ToolRegistry::new();
    let pack = CodingToolpack::new().with_ask_user(true);
    reg.register_provider(&pack).await?;
    let tool = reg.get("ask_user").ok_or("missing ask_user")?;

    // 1. 无头回退
    let headless = tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({"question": "Which style?"}),
        )
        .await?;
    assert!(headless.is_error);
    assert!(first_text(&headless).contains("headless"));

    // 2. 交互式问答往返
    let broker = medal_core::UserQuestionBroker::new();
    let (evt_tx, mut evt_rx) = tokio::sync::mpsc::channel(4);
    let mut ctx = make_ctx(&root, sb);
    ctx.user_question = Some(medal_core::UserQuestionHandle::new(
        broker.clone(),
        evt_tx,
        ctx.turn_id,
        ctx.call_id.clone(),
    ));

    let ask_task = tokio::spawn({
        let tool = Arc::clone(&tool);
        async move {
            tool.execute(
                ctx,
                json!({
                    "question": "Pick target",
                    "options": [{"label": "Rust"}, {"label": "Go"}],
                    "multi_select": false
                }),
            )
            .await
        }
    });

    let evt = evt_rx.recv().await.ok_or("missing UserQuestionRequested")?;
    let call_id = match evt {
        medal_protocol::AgentEvent::UserQuestionRequested {
            call_id, request, ..
        } => {
            assert_eq!(request.question, "Pick target");
            assert_eq!(request.options.len(), 2);
            call_id
        }
        other => return Err(format!("unexpected event: {other:?}").into()),
    };
    assert!(
        broker
            .resolve(
                &call_id,
                medal_protocol::UserQuestionResponse {
                    selected_options: vec!["Rust".to_owned()],
                    freeform_text: None,
                    cancelled: false,
                }
            )
            .await
    );

    let out = ask_task.await??;
    assert!(!out.is_error);
    assert!(first_text(&out).contains("Selected: Rust"));
    Ok(())
}

#[tokio::test]
async fn background_shell_starts_polls_incrementally_and_stops_cleanly() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    let bg = Arc::new(medal_tools::BackgroundShellManager::new());
    let mut reg = ToolRegistry::new();
    let pack = CodingToolpack::new().with_background_shell(Arc::clone(&bg));
    reg.register_provider(&pack).await?;

    let start_tool = reg.get("shell_bg_start").ok_or("missing shell_bg_start")?;
    let poll_tool = reg.get("shell_bg_poll").ok_or("missing shell_bg_poll")?;
    let stop_tool = reg.get("shell_bg_stop").ok_or("missing shell_bg_stop")?;

    let start_out = start_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "command": "printf 'ready-line\\n'; sleep 30"
            }),
        )
        .await?;
    assert!(!start_out.is_error);
    assert!(first_text(&start_out).contains("bg_1"));

    // 等待增量输出到达
    let poll1 = poll_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({"job_id": "bg_1", "wait_secs": 3}),
        )
        .await?;
    let p1_text = first_text(&poll1);
    assert!(p1_text.contains("status: running"), "got: {p1_text}");
    assert!(p1_text.contains("ready-line"), "got: {p1_text}");

    // 第二次立即 poll 不重复返回已读内容
    let poll2 = poll_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({"job_id": "bg_1", "wait_secs": 0}),
        )
        .await?;
    assert!(first_text(&poll2).contains("(no new output)"));

    // 省略 job_id 列出全部后台任务
    let list_out = poll_tool
        .execute(make_ctx(&root, Arc::clone(&sb)), json!({}))
        .await?;
    assert!(first_text(&list_out).contains("bg_1 [running]"));

    // 优雅终止后台任务并确认无残留活跃任务
    let stop_out = stop_tool
        .execute(make_ctx(&root, sb), json!({"job_id": "bg_1"}))
        .await?;
    assert!(first_text(&stop_out).contains("status: stopped"));
    assert_eq!(bg.active_count().await, 0);
    Ok(())
}

#[tokio::test]
async fn file_tracker_sha256_detects_same_mtime_same_len_and_persists_across_rebuilds() -> TestResult
{
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    let target = root.join("secret.txt");
    std::fs::write(&target, "alpha-1111\n")?;
    let orig_mtime = std::fs::metadata(&target)?.modified()?;

    // 共享同一 Arc<FileReadTracker> 跨 CodingToolpack 重建保留快照
    let shared_tracker = Arc::new(medal_tools::FileReadTracker::strict());
    let mut reg1 = ToolRegistry::new();
    let pack1 = CodingToolpack::new().with_shared_tracker(Arc::clone(&shared_tracker));
    assert!(Arc::ptr_eq(&pack1.file_tracker(), &shared_tracker));
    reg1.register_provider(&pack1).await?;

    let read1 = reg1.get("read_file").ok_or("missing read_file")?;
    let _ = read1
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "secret.txt" }),
        )
        .await?;

    // 模拟切换模型/热重载重建工具包，但复用同一个 shared_tracker
    let mut reg2 = ToolRegistry::new();
    let pack2 = CodingToolpack::new().with_shared_tracker(Arc::clone(&shared_tracker));
    reg2.register_provider(&pack2).await?;
    let edit2 = reg2.get("edit_file").ok_or("missing edit_file")?;

    // 同长度、并手动回拨 mtime 到完全相同的值 -> SHA-256 必须检出外部篡改
    std::fs::write(&target, "alpha-2222\n")?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&target)?
        .set_modified(orig_mtime)?;

    let stale_err = edit2
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "path": "secret.txt",
                "old_text": "alpha-2222",
                "new_text": "alpha-3333"
            }),
        )
        .await
        .err()
        .ok_or("expected SHA-256 stale detection")?;
    assert!(
        stale_err.to_string().contains("changed on disk"),
        "got: {stale_err}"
    );

    // 重新读取后允许编辑，编辑后 clear() 会清空快照使严格模式重新要求先读
    let read2 = reg2.get("read_file").ok_or("missing read_file")?;
    let _ = read2
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "secret.txt" }),
        )
        .await?;
    let ok = edit2
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "path": "secret.txt",
                "old_text": "alpha-2222",
                "new_text": "alpha-3333"
            }),
        )
        .await?;
    assert!(first_text(&ok).contains("applied 1 edit"));

    shared_tracker.clear();
    let unread_err = edit2
        .execute(
            make_ctx(&root, sb),
            json!({
                "path": "secret.txt",
                "old_text": "alpha-3333",
                "new_text": "alpha-4444"
            }),
        )
        .await
        .err()
        .ok_or("expected unread error after clear")?;
    assert!(unread_err.to_string().contains("has not been read"));
    Ok(())
}

#[tokio::test]
async fn fs_read_bounds_tracker_ordering_default_lines_budget_and_early_stop() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    let tracker = Arc::new(medal_tools::FileReadTracker::strict());
    let mut reg = ToolRegistry::new();
    let pack = CodingToolpack::new().with_shared_tracker(Arc::clone(&tracker));
    reg.register_provider(&pack).await?;
    let read_tool = reg.get("read_file").ok_or("missing read_file")?;
    let edit_tool = reg.get("edit_file").ok_or("missing edit_file")?;

    // 1. 越界 start_line 报错且绝不能记录进 FileReadTracker
    std::fs::write(root.join("short.txt"), "line1\nline2\n")?;
    let oob_err = read_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "short.txt", "start_line": 99 }),
        )
        .await
        .err()
        .ok_or("expected out-of-range error")?;
    assert!(oob_err.to_string().contains("exceeds file length"));
    assert!(tracker.is_empty());

    let edit_err = edit_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "short.txt", "old_text": "line1", "new_text": "LINE1" }),
        )
        .await
        .err()
        .ok_or("expected strict unread error after failed read")?;
    assert!(edit_err.to_string().contains("has not been read"));

    // 2. 默认最多返回 250 行并给出 start_line=251 续读提示
    let lines_400 = (1..=400)
        .map(|i| format!("row-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(root.join("lines400.txt"), format!("{lines_400}\n"))?;
    let r250 = read_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "lines400.txt" }),
        )
        .await?;
    let r250_txt = first_text(&r250);
    assert!(r250_txt.contains("lines 1-250 of 400"), "got: {r250_txt}");
    assert!(r250_txt.contains("start_line=251"));
    assert!(!r250_txt.contains("row-251"));

    // 3. 28 KiB 响应字节预算：单次正常读取不会撑爆 32 KiB spill 上限
    let wide_line = "x".repeat(600);
    let wide_content = (1..=100)
        .map(|i| format!("{i:03}-{wide_line}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(root.join("wide.txt"), format!("{wide_content}\n"))?;
    let r_budget = read_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "wide.txt" }),
        )
        .await?;
    let r_budget_txt = first_text(&r_budget);
    assert!(r_budget_txt.len() < 32 * 1024);
    assert!(r_budget_txt.contains("response budget"));
    assert!(r_budget_txt.contains("pass start_line="));

    // 4. 大文件（> 256 KiB）读前 10 行立即早停（标注 >10 lines）
    let mut large = String::with_capacity(400 * 1024);
    for i in 1..=4_000 {
        use std::fmt::Write as _;
        let _ = writeln!(large, "line-{i:05}-{}", "a".repeat(90));
    }
    std::fs::write(root.join("large.txt"), &large)?;
    let r_early = read_tool
        .execute(
            make_ctx(&root, sb),
            json!({ "path": "large.txt", "start_line": 1, "end_line": 10 }),
        )
        .await?;
    let r_early_txt = first_text(&r_early);
    assert!(
        r_early_txt.contains("lines 1-10 of >10 lines"),
        "got: {r_early_txt}"
    );
    assert!(r_early_txt.contains("start_line=11"));
    Ok(())
}

#[tokio::test]
async fn fs_edit_preserves_crlf_on_tier1_exact_match_and_rejects_oversized_files() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    let mut reg = ToolRegistry::new();
    register_coding_tools(&mut reg, None).await?;
    let edit_tool = reg.get("edit_file").ok_or("missing edit_file")?;
    let multi_tool = reg.get("multi_edit").ok_or("missing multi_edit")?;

    // Tier 1 精确匹配单行并替换为多行 LF 文本时，必须保留原文件 CRLF
    std::fs::write(root.join("crlf.rs"), "fn alpha() {}\r\nfn beta() {}\r\n")?;
    let out = edit_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "path": "crlf.rs",
                "old_text": "fn alpha() {}",
                "new_text": "fn alpha() {\n    let x = 1;\n}"
            }),
        )
        .await?;
    assert!(!first_text(&out).contains("CRLF/LF"));
    assert_eq!(
        std::fs::read_to_string(root.join("crlf.rs"))?,
        "fn alpha() {\r\n    let x = 1;\r\n}\r\nfn beta() {}\r\n"
    );

    // 超过 16 MiB 的大文件在读入内存前即被 edit_file 与 multi_edit 拒绝（使用稀疏文件避免磁盘开销）
    let huge_path = root.join("huge.txt");
    let huge_file = std::fs::File::create(&huge_path)?;
    huge_file.set_len(17 * 1024 * 1024)?;
    drop(huge_file);

    let edit_oversized = edit_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "huge.txt", "old_text": "a", "new_text": "b" }),
        )
        .await
        .err()
        .ok_or("expected oversized file error")?;
    assert!(edit_oversized.to_string().contains("too large"));

    let multi_oversized = multi_tool
        .execute(
            make_ctx(&root, sb),
            json!({
                "path": "huge.txt",
                "edits": [{ "old_text": "a", "new_text": "b" }]
            }),
        )
        .await
        .err()
        .ok_or("expected oversized file error in multi_edit")?;
    assert!(multi_oversized.to_string().contains("too large"));
    Ok(())
}

#[tokio::test]
async fn todo_read_companion_tool_shares_store_and_supports_status_filter() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    let store = Arc::new(medal_tools::TodoStore::new());
    let mut reg = ToolRegistry::new();
    let pack = CodingToolpack::new()
        .with_todo_write(true)
        .with_todo_store(Arc::clone(&store));
    reg.register_provider(&pack).await?;

    let write_tool = reg.get("todo_write").ok_or("missing todo_write")?;
    let read_tool = reg.get("todo_read").ok_or("missing todo_read")?;
    assert_eq!(
        read_tool.spec().concurrency,
        medal_protocol::ConcurrencySafety::ReadOnlyParallel
    );
    assert_eq!(
        read_tool.spec().capability,
        medal_protocol::CapabilityKind::Pure
    );

    // 初始为空
    let empty_out = read_tool
        .execute(make_ctx(&root, Arc::clone(&sb)), json!({}))
        .await?;
    assert!(first_text(&empty_out).contains("No todos"));

    // 写入后通过 todo_read 读取全量及按状态过滤
    let _ = write_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "items": [
                    {"id": "1", "content": "Audit tools", "status": "completed"},
                    {"id": "2", "content": "Implement fixes", "status": "in_progress"},
                    {"id": "3", "content": "Run clippy", "status": "pending"}
                ]
            }),
        )
        .await?;

    let all_out = read_tool
        .execute(make_ctx(&root, Arc::clone(&sb)), json!({}))
        .await?;
    let all_txt = first_text(&all_out);
    assert!(all_txt.contains("3 total: 1 completed, 1 in_progress, 1 pending"));
    assert!(all_txt.contains("[in_progress] (2) Implement fixes"));

    let filtered = read_tool
        .execute(make_ctx(&root, sb), json!({ "status": "pending" }))
        .await?;
    let filt_txt = first_text(&filtered);
    assert!(filt_txt.contains("[pending] (3) Run clippy"));
    assert!(!filt_txt.contains("Audit tools"));
    Ok(())
}

#[tokio::test]
async fn parallel_grep_glob_and_list_dir_support_multiline_no_ignore_and_aligned_include()
-> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    std::fs::create_dir_all(root.join("crates/sub/src"))?;
    std::fs::create_dir_all(root.join("ignored_dir"))?;
    std::fs::create_dir_all(root.join(".git"))?;
    std::fs::write(root.join(".gitignore"), "ignored_dir/\n")?;
    std::fs::write(root.join(".git/config"), "hidden_secret_token\n")?;
    std::fs::write(
        root.join("crates/sub/src/lib.rs"),
        "fn alpha() {\n    call_beta();\n}\n",
    )?;
    std::fs::write(
        root.join("ignored_dir/secret.rs"),
        "fn hidden_target() {}\n",
    )?;

    let mut reg = ToolRegistry::new();
    register_coding_tools(&mut reg, None).await?;
    let grep_tool = reg.get("grep").ok_or("missing grep")?;
    let glob_tool = reg.get("glob").ok_or("missing glob")?;
    let list_tool = reg.get("list_dir").ok_or("missing list_dir")?;

    // 1. 拒绝空正则模式
    let empty_err = grep_tool
        .execute(make_ctx(&root, Arc::clone(&sb)), json!({ "pattern": "" }))
        .await
        .err()
        .ok_or("expected empty pattern error")?;
    assert!(matches!(empty_err, ToolError::InvalidInput { .. }));

    // 2. multiline=true 跨行匹配
    let multi = grep_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "pattern": "fn alpha\\(\\) \\{\\n\\s+call_beta",
                "multiline": true
            }),
        )
        .await?;
    let multi_txt = first_text(&multi);
    assert!(multi_txt.contains("crates/sub/src/lib.rs:1: fn alpha() {"));
    assert!(multi_txt.contains("crates/sub/src/lib.rs:2:     call_beta();"));

    // 3. grep include 相对基准与 glob 一致（相对 path="crates/sub"）
    let aligned = grep_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "path": "crates/sub",
                "pattern": "call_beta",
                "include": "src/*.rs"
            }),
        )
        .await?;
    assert!(first_text(&aligned).contains("crates/sub/src/lib.rs:2:"));

    // 4. no_ignore=true 在 grep / glob / list_dir 中均能搜出被 .gitignore 忽略的目录，且始终跳过 .git
    let grep_no_ign = grep_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "pattern": "hidden_target", "no_ignore": true }),
        )
        .await?;
    assert!(first_text(&grep_no_ign).contains("ignored_dir/secret.rs:1:"));

    let grep_git = grep_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "pattern": "hidden_secret_token", "no_ignore": true }),
        )
        .await?;
    assert_eq!(first_text(&grep_git), "no matches found");

    let glob_no_ign = glob_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "pattern": "**/*.rs", "no_ignore": true }),
        )
        .await?;
    assert!(first_text(&glob_no_ign).contains("ignored_dir/secret.rs"));

    let list_no_ign = list_tool
        .execute(make_ctx(&root, sb), json!({ "no_ignore": true }))
        .await?;
    assert!(first_text(&list_no_ign).contains("ignored_dir/"));
    assert!(!first_text(&list_no_ign).contains(".git/"));
    Ok(())
}

#[tokio::test]
async fn shell_exec_injects_non_interactive_env_and_emits_multiline_progress() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    // Exercise separate callbacks even if the OS coalesces the entire printf.
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox {
        split_stdout_lines: true,
        ..TestSandbox::new(&root)?
    });

    let mut reg = ToolRegistry::new();
    register_coding_tools(&mut reg, None).await?;
    let shell = reg.get("shell_exec").ok_or("missing shell_exec")?;

    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let mut ctx = make_ctx(&root, sb);
    ctx.progress = ProgressSender::new(tx);

    let out = shell
        .execute(
            ctx,
            json!({
                "command": "printf 'line-a\\nline-b\\n%s|%s|%s|%s|%s\\n' \"$GIT_TERMINAL_PROMPT\" \"$PAGER\" \"$GIT_PAGER\" \"$PIP_NO_INPUT\" \"$CI\""
            }),
        )
        .await?;
    assert!(!out.is_error);
    let expected = format!(
        "{}|{}|{}|{}|{}",
        std::env::var("GIT_TERMINAL_PROMPT").unwrap_or_else(|_| "0".to_owned()),
        std::env::var("PAGER").unwrap_or_else(|_| "cat".to_owned()),
        std::env::var("GIT_PAGER").unwrap_or_else(|_| "cat".to_owned()),
        std::env::var("PIP_NO_INPUT").unwrap_or_else(|_| "1".to_owned()),
        std::env::var("CI").unwrap_or_default(),
    );
    assert!(
        first_text(&out).contains(&expected),
        "expected env line '{expected}', got: {}",
        first_text(&out)
    );

    let mut seen_multiline = false;
    while let Ok(msg) = rx.try_recv() {
        if msg.contains('\n') {
            seen_multiline = true;
        }
    }
    assert!(
        seen_multiline,
        "expected multi-line rolling progress preview"
    );
    Ok(())
}

#[tokio::test]
async fn background_shell_supports_peek_tail_filter_and_wait_for_pattern() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    let bg = Arc::new(medal_tools::BackgroundShellManager::new());
    let mut reg = ToolRegistry::new();
    let pack = CodingToolpack::new().with_background_shell(Arc::clone(&bg));
    reg.register_provider(&pack).await?;

    let start_tool = reg.get("shell_bg_start").ok_or("missing shell_bg_start")?;
    let poll_tool = reg.get("shell_bg_poll").ok_or("missing shell_bg_poll")?;

    // 1. wait_for_pattern + peek + filter + tail_bytes
    let _ = start_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "command": "printf 'INFO boot\\n'; sleep 0.05; printf 'WARN slow\\nREADY port=8080\\n'; sleep 30"
            }),
        )
        .await?;

    let waited = poll_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "job_id": "bg_1",
                "wait_for_pattern": "READY port=\\d+",
                "wait_ms": 3000,
                "peek": true
            }),
        )
        .await?;
    let waited_txt = first_text(&waited);
    assert!(
        waited_txt.contains("pattern_matched: true"),
        "got: {waited_txt}"
    );
    assert!(waited_txt.contains("READY port=8080"), "got: {waited_txt}");

    // 因为上面使用了 peek=true，再次 filter 读取仍能看到未消费内容
    let filtered = poll_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "job_id": "bg_1",
                "filter": "WARN|READY",
                "peek": false
            }),
        )
        .await?;
    let filt_txt = first_text(&filtered);
    let stdout_section = filt_txt
        .split("--- stdout (new) ---")
        .nth(1)
        .ok_or("missing stdout section")?;
    assert!(
        stdout_section.contains("WARN slow"),
        "got: {stdout_section}"
    );
    assert!(
        stdout_section.contains("READY port=8080"),
        "got: {stdout_section}"
    );
    assert!(
        !stdout_section.contains("INFO boot"),
        "got: {stdout_section}"
    );

    // tail_bytes 可在游标消费完后回看末尾字节
    let tailed = poll_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({
                "job_id": "bg_1",
                "tail_bytes": 16,
                "peek": true
            }),
        )
        .await?;
    assert!(first_text(&tailed).contains("READY port=8080"));

    // active_summary / running_count 反映运行中的任务
    assert_eq!(bg.running_count().await, 1);
    let summary = bg.active_summary().await;
    assert_eq!(summary.len(), 1);
    assert_eq!(summary[0].id, "bg_1");
    assert!(summary[0].running);

    bg.stop_all().await;
    assert_eq!(bg.running_count().await, 0);
    assert_eq!(bg.active_summary().await.len(), 0);
    Ok(())
}

#[tokio::test]
async fn background_shell_freezes_elapsed_on_exit_and_supports_wait_for_exit() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    let bg = Arc::new(medal_tools::BackgroundShellManager::new());
    let mut reg = ToolRegistry::new();
    let pack = CodingToolpack::new().with_background_shell(Arc::clone(&bg));
    reg.register_provider(&pack).await?;

    let start_tool = reg.get("shell_bg_start").ok_or("missing shell_bg_start")?;
    let poll_tool = reg.get("shell_bg_poll").ok_or("missing shell_bg_poll")?;

    let _ = start_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "command": "sleep 0.05; printf 'done-fast\\n'" }),
        )
        .await?;
    let exited = poll_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "job_id": "bg_1", "wait_for_exit": true, "wait_ms": 3000 }),
        )
        .await?;
    assert!(first_text(&exited).contains("status: exited(0)"));

    let elapsed1 = bg
        .list_summaries()
        .await
        .into_iter()
        .find(|j| j.id == "bg_1")
        .ok_or("missing bg_1 summary")?
        .elapsed_ms;
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    let elapsed2 = bg
        .list_summaries()
        .await
        .into_iter()
        .find(|j| j.id == "bg_1")
        .ok_or("missing bg_1 summary")?
        .elapsed_ms;
    assert_eq!(
        elapsed1, elapsed2,
        "finished job elapsed_ms must freeze after completion"
    );

    // 并发 stop_all 清理多个活跃任务
    let _ = start_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "command": "sleep 30" }),
        )
        .await?;
    let _ = start_tool
        .execute(make_ctx(&root, sb), json!({ "command": "sleep 30" }))
        .await?;
    assert_eq!(bg.running_count().await, 2);

    bg.stop_all().await;
    assert_eq!(bg.running_count().await, 0);
    assert_eq!(bg.active_summary().await.len(), 0);
    Ok(())
}

struct SlowCancelSandbox {
    root: PathBuf,
    cancel_delay: std::time::Duration,
    completed_stops: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl ExecutionSandbox for SlowCancelSandbox {
    fn validate_path(&self, path: &Path, _access: PathAccess) -> Result<PathBuf, SandboxError> {
        Ok(self.root.join(path))
    }

    async fn exec(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        self.exec_streaming(spec, cancel, Arc::new(|_, _| {})).await
    }

    async fn exec_streaming(
        &self,
        _spec: CommandSpec,
        cancel: CancellationToken,
        _on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
    ) -> Result<CommandOutput, SandboxError> {
        cancel.cancelled().await;
        tokio::time::sleep(self.cancel_delay).await;
        self.completed_stops
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(SandboxError::Cancelled)
    }
}

#[tokio::test]
async fn background_shell_stop_all_reaps_slow_jobs_concurrently_within_window() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(SlowCancelSandbox {
        root: root.clone(),
        cancel_delay: std::time::Duration::from_millis(600),
        completed_stops: Arc::clone(&completed),
    });

    let bg = Arc::new(medal_tools::BackgroundShellManager::new());
    let mut reg = ToolRegistry::new();
    let pack = CodingToolpack::new().with_background_shell(Arc::clone(&bg));
    reg.register_provider(&pack).await?;
    let start_tool = reg.get("shell_bg_start").ok_or("missing shell_bg_start")?;

    for i in 0..3 {
        let _ = start_tool
            .execute(
                make_ctx(&root, Arc::clone(&sb)),
                json!({ "command": format!("slow-job-{i}") }),
            )
            .await?;
    }
    assert_eq!(bg.running_count().await, 3);

    // 3 个各耗时 600ms 的退出清理若串行需 1800ms（且旧 400ms 超时会全部截断）；
    // 并发 stop_all 应在 ~600ms 左右完整回收全部 3 个任务。
    let t0 = std::time::Instant::now();
    bg.stop_all().await;
    let elapsed = t0.elapsed();

    assert_eq!(
        completed.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "all 3 slow jobs must be cleanly reaped"
    );
    assert!(
        elapsed < std::time::Duration::from_millis(1_400),
        "stop_all should stop jobs concurrently, took {elapsed:?}"
    );
    assert_eq!(bg.running_count().await, 0);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn read_and_edit_reject_non_regular_fifo_files() -> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let fifo = root.join("pipe.fifo");

    let status = std::process::Command::new("mkfifo").arg(&fifo).status()?;
    if !status.success() {
        return Ok(());
    }

    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);
    let mut reg = ToolRegistry::new();
    register_coding_tools(&mut reg, None).await?;
    let read_tool = reg.get("read_file").ok_or("missing read_file")?;
    let edit_tool = reg.get("edit_file").ok_or("missing edit_file")?;

    // 后台线程短暂打开写端使普通 File::open 立即返回，验证 fstat(!meta.is_file()) 拒绝 FIFO
    let fifo_for_read = fifo.clone();
    let writer1 = std::thread::spawn(move || {
        let _ = std::fs::OpenOptions::new().write(true).open(&fifo_for_read);
    });
    let read_err = read_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "pipe.fifo" }),
        )
        .await
        .err()
        .ok_or("expected non-regular file error on read_file")?;
    let _ = writer1.join();
    assert!(
        read_err.to_string().contains("not a regular file"),
        "got: {read_err}"
    );

    let fifo_for_edit = fifo.clone();
    let writer2 = std::thread::spawn(move || {
        let _ = std::fs::OpenOptions::new().write(true).open(&fifo_for_edit);
    });
    let edit_err = edit_tool
        .execute(
            make_ctx(&root, sb),
            json!({ "path": "pipe.fifo", "old_text": "a", "new_text": "b" }),
        )
        .await
        .err()
        .ok_or("expected non-regular file error on edit_file")?;
    let _ = writer2.join();
    assert!(
        edit_err.to_string().contains("not a regular file"),
        "got: {edit_err}"
    );
    Ok(())
}

struct StuckCancelSandbox {
    root: PathBuf,
    aborted: Arc<std::sync::atomic::AtomicBool>,
}

struct AbortGuard(Arc<std::sync::atomic::AtomicBool>);

impl Drop for AbortGuard {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait]
impl ExecutionSandbox for StuckCancelSandbox {
    fn validate_path(&self, path: &Path, _access: PathAccess) -> Result<PathBuf, SandboxError> {
        Ok(self.root.join(path))
    }

    async fn exec(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        self.exec_streaming(spec, cancel, Arc::new(|_, _| {})).await
    }

    async fn exec_streaming(
        &self,
        _spec: CommandSpec,
        _cancel: CancellationToken,
        _on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
    ) -> Result<CommandOutput, SandboxError> {
        let _guard = AbortGuard(Arc::clone(&self.aborted));
        std::future::pending::<Result<CommandOutput, SandboxError>>().await
    }
}

#[tokio::test]
async fn background_shell_stop_all_does_not_brick_future_jobs_and_wakes_waiters_on_timeout()
-> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    let bg = Arc::new(medal_tools::BackgroundShellManager::new());
    let mut reg = ToolRegistry::new();
    let pack = CodingToolpack::new().with_background_shell(Arc::clone(&bg));
    reg.register_provider(&pack).await?;

    let start_tool = reg.get("shell_bg_start").ok_or("missing shell_bg_start")?;
    let poll_tool = reg.get("shell_bg_poll").ok_or("missing shell_bg_poll")?;

    // 1. 启动任务并调用 stop_all()
    let _ = start_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "command": "sleep 30" }),
        )
        .await?;
    assert_eq!(bg.running_count().await, 1);
    bg.stop_all().await;
    assert_eq!(bg.running_count().await, 0);

    // 2. stop_all() 后必须能继续启动新后台任务并正常产生输出与退出
    let start2 = start_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "command": "printf 'after-stop-all-ok\\n'" }),
        )
        .await?;
    assert!(first_text(&start2).contains("bg_2"));

    let poll2 = poll_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "job_id": "bg_2", "wait_for_exit": true, "wait_ms": 3000 }),
        )
        .await?;
    let poll2_txt = first_text(&poll2);
    assert!(poll2_txt.contains("status: exited(0)"), "got: {poll2_txt}");
    assert!(poll2_txt.contains("after-stop-all-ok"), "got: {poll2_txt}");

    // 3. 模拟忽略 cancel 的卡死任务：stop_all() 超时时必须真实 abort 任务并立刻唤醒并发 wait_for_exit 轮询
    let aborted_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stuck_sb: Arc<dyn ExecutionSandbox> = Arc::new(StuckCancelSandbox {
        root: root.clone(),
        aborted: Arc::clone(&aborted_flag),
    });

    let _ = start_tool
        .execute(
            make_ctx(&root, Arc::clone(&stuck_sb)),
            json!({ "command": "stuck-forever" }),
        )
        .await?;

    let poll_clone = Arc::clone(&poll_tool);
    let root_clone = root.clone();
    let sb_clone = Arc::clone(&stuck_sb);
    let waiter = tokio::spawn(async move {
        poll_clone
            .execute(
                make_ctx(&root_clone, sb_clone),
                json!({ "job_id": "bg_3", "wait_for_exit": true, "wait_ms": 20_000 }),
            )
            .await
    });

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let t0 = std::time::Instant::now();
    bg.stop_all().await;

    let waiter_res = tokio::time::timeout(std::time::Duration::from_secs(2), waiter).await???;
    let waiter_txt = first_text(&waiter_res);
    assert!(
        waiter_txt.contains("status: stopped"),
        "expected waiter to wake immediately with stopped, got: {waiter_txt}"
    );
    assert!(
        t0.elapsed() < std::time::Duration::from_secs(5),
        "waiter should not sit until 20s timeout"
    );
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(
        aborted_flag.load(std::sync::atomic::Ordering::SeqCst),
        "inner stuck job task must be aborted on stop_all timeout"
    );
    Ok(())
}

#[tokio::test]
async fn directory_walks_skip_protected_credential_files_and_grep_exact_limit_not_truncated()
-> TestResult {
    let dir = tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;
    let sb: Arc<dyn ExecutionSandbox> = Arc::new(TestSandbox::new(&root)?);

    std::fs::create_dir_all(root.join(".ssh"))?;
    std::fs::create_dir_all(root.join(".aws"))?;
    std::fs::create_dir_all(root.join(".kube"))?;
    std::fs::write(root.join(".env"), "API_SECRET=super_secret_env\n")?;
    std::fs::write(root.join(".env.local"), "LOCAL_SECRET=super_secret_local\n")?;
    std::fs::write(
        root.join(".env.example"),
        "API_SECRET=example_placeholder\n",
    )?;
    std::fs::write(root.join(".ssh/id_rsa"), "PRIVATE_SSH_KEY_MATERIAL\n")?;
    std::fs::write(root.join(".aws/credentials"), "AWS_SECRET_ACCESS_KEY=123\n")?;
    std::fs::write(root.join(".kube/config"), "KUBE_TOKEN=xyz\n")?;
    std::fs::write(root.join("server.pem"), "BEGIN_PRIVATE_KEY\n")?;
    std::fs::write(root.join("exact.txt"), "hit-1\nhit-2\nhit-3\n")?;

    let mut reg = ToolRegistry::new();
    register_coding_tools(&mut reg, None).await?;
    let grep_tool = reg.get("grep").ok_or("missing grep")?;
    let glob_tool = reg.get("glob").ok_or("missing glob")?;
    let list_tool = reg.get("list_dir").ok_or("missing list_dir")?;

    // 1. grep 目录递归遍历（即使 no_ignore=true 且 include=".env"）必须跳过 .env / .ssh/id_rsa 等凭据文件
    let grep_env = grep_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "pattern": ".", "include": ".env", "no_ignore": true }),
        )
        .await?;
    assert_eq!(first_text(&grep_env), "no matches found");

    let grep_all = grep_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "pattern": "SECRET|PRIVATE|TOKEN", "no_ignore": true }),
        )
        .await?;
    let grep_all_txt = first_text(&grep_all);
    assert!(grep_all_txt.contains(".env.example"), "got: {grep_all_txt}");
    assert!(!grep_all_txt.contains("super_secret_env"));
    assert!(!grep_all_txt.contains("super_secret_local"));
    assert!(!grep_all_txt.contains("PRIVATE_SSH_KEY_MATERIAL"));
    assert!(!grep_all_txt.contains("AWS_SECRET_ACCESS_KEY"));
    assert!(!grep_all_txt.contains("KUBE_TOKEN"));
    assert!(!grep_all_txt.contains("BEGIN_PRIVATE_KEY"));

    // 2. glob 目录遍历（含 no_ignore=true）同样跳过凭据文件但放行 .env.example
    let glob_env = glob_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "pattern": "**/.env*", "no_ignore": true }),
        )
        .await?;
    assert_eq!(first_text(&glob_env), ".env.example");

    let glob_ssh = glob_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "pattern": "**/*", "no_ignore": true }),
        )
        .await?;
    let glob_ssh_txt = first_text(&glob_ssh);
    assert!(glob_ssh_txt.contains(".env.example"));
    assert!(!glob_ssh_txt.contains(".ssh/id_rsa"));
    assert!(!glob_ssh_txt.contains(".aws/credentials"));
    assert!(!glob_ssh_txt.contains(".kube/config"));
    assert!(!glob_ssh_txt.contains("server.pem"));

    // 3. list_dir（即使 show_hidden=true, no_ignore=true）跳过凭据文件与 .ssh/.aws
    let list_out = list_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "show_hidden": true, "no_ignore": true, "max_depth": 4 }),
        )
        .await?;
    let list_txt = first_text(&list_out);
    assert!(list_txt.contains(".env.example"), "got: {list_txt}");
    assert!(!list_txt.contains(".ssh"));
    assert!(!list_txt.contains(".aws"));
    assert!(!list_txt.contains("id_rsa"));
    assert!(!list_txt.contains("server.pem"));
    assert!(!list_txt.lines().any(|l| l.trim().starts_with(".env (")));

    // 4. grep 单文件模式命中数恰好等于 max_matches 时不得误报截断
    let exact_ok = grep_tool
        .execute(
            make_ctx(&root, Arc::clone(&sb)),
            json!({ "path": "exact.txt", "pattern": "hit-", "max_matches": 3 }),
        )
        .await?;
    let exact_ok_txt = first_text(&exact_ok);
    assert!(exact_ok_txt.contains("exact.txt:3: hit-3"));
    assert!(
        !exact_ok_txt.contains("stopped at max_matches"),
        "exact match count must not falsely report truncated: {exact_ok_txt}"
    );

    // 超过 max_matches 时才报告截断
    let exact_trunc = grep_tool
        .execute(
            make_ctx(&root, sb),
            json!({ "path": "exact.txt", "pattern": "hit-", "max_matches": 2 }),
        )
        .await?;
    assert!(first_text(&exact_trunc).contains("stopped at max_matches=2"));
    Ok(())
}
