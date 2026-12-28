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
        let safe_cwd = self.validate_path(&spec.cwd, PathAccess::Read)?;
        if cancel.is_cancelled() {
            return Err(SandboxError::Cancelled);
        }
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .current_dir(safe_cwd)
            .envs(&spec.env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let out = cmd
            .output()
            .await
            .map_err(|err| SandboxError::ExecutionFailed {
                message: err.to_string(),
            })?;

        Ok(CommandOutput {
            exit_code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            timed_out: false,
        })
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
    assert_eq!(count, 6);

    let names: Vec<String> = reg.specs().into_iter().map(|s| s.name).collect();
    assert_eq!(
        names,
        vec![
            "edit_file",
            "glob",
            "grep",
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
    assert_eq!(rs_txt, "src/main.rs\nsrc/nested/mod.rs");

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

    Ok(())
}
