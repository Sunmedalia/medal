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
}

impl TestSandbox {
    fn new(root: &Path) -> TestResult<Self> {
        Ok(Self {
            root: std::fs::canonicalize(root)?,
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
        let out_task = tokio::spawn(async move {
            let mut full = String::new();
            let mut buf = [0_u8; 1024];
            if let Some(pipe) = stdout_pipe.as_mut() {
                while let Ok(n) = pipe.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let s = String::from_utf8_lossy(&buf[..n]);
                    cb_out(false, &s);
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
