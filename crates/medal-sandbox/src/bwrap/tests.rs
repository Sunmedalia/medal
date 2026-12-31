use std::collections::BTreeMap;
use std::time::Duration;

use tempfile::tempdir;

use super::discovery::{classify_bwrap_probe_output, resolve_bwrap_binary_from};
use super::*;

fn find_subsequence(haystack: &[String], needle: &[&str]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
}

#[test]
fn builds_bwrap_args_with_strict_mount_layering_and_hardening_flags() {
    let ws = Path::new("/workspace/repo");
    let cwd = Path::new("/workspace/repo/src");
    let extra = vec![
        PathBuf::from("/tmp"),
        PathBuf::from("/home/u/.cargo/registry"),
    ];
    let protected = vec![PathBuf::from("/workspace/repo/.git")];
    let mut env = BTreeMap::new();
    env.insert("FOO".to_owned(), "super-secret-value".to_owned());

    let spec = CommandSpec {
        program: "/bin/sh".to_owned(),
        args: vec!["-c".to_owned(), "cargo test".to_owned()],
        cwd: cwd.to_path_buf(),
        env,
        timeout: Duration::from_secs(30),
        allow_network: false,
        bypass_sandbox: false,
        sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
    };
    let cfg = BubblewrapConfig::default();

    let no_net: Vec<String> = build_bwrap_args(ws, cwd, &extra, &protected, &cfg, &spec, false)
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();

    let ro_root_pos = find_subsequence(&no_net, &["--ro-bind", "/", "/"]).unwrap();
    let tmpfs_pos = find_subsequence(
        &no_net,
        &[
            "--size",
            &DEFAULT_TMPFS_SIZE_BYTES.to_string(),
            "--tmpfs",
            "/tmp",
        ],
    )
    .unwrap();
    let bind_ws_pos =
        find_subsequence(&no_net, &["--bind", "/workspace/repo", "/workspace/repo"]).unwrap();
    let ro_git_pos = find_subsequence(
        &no_net,
        &["--ro-bind", "/workspace/repo/.git", "/workspace/repo/.git"],
    )
    .unwrap();

    assert!(ro_root_pos < tmpfs_pos);
    assert!(tmpfs_pos < bind_ws_pos);
    assert!(bind_ws_pos < ro_git_pos);
    // 隔离 /tmp 启用时，绝不把宿主 /tmp --bind 进沙箱
    assert!(find_subsequence(&no_net, &["--bind", "/tmp", "/tmp"]).is_none());
    assert!(no_net.contains(&"--unshare-net".to_owned()));
    assert!(no_net.contains(&"--unshare-pid".to_owned()));
    assert!(no_net.contains(&"--unshare-ipc".to_owned()));
    assert!(no_net.contains(&"--unshare-uts".to_owned()));
    assert!(find_subsequence(&no_net, &["--cap-drop", "ALL"]).is_some());
    assert!(no_net.contains(&"--proc".to_owned()));
    assert!(no_net.contains(&"--die-with-parent".to_owned()));
    assert!(no_net.contains(&"--new-session".to_owned()));
    assert!(find_subsequence(&no_net, &["--chdir", "/workspace/repo/src"]).is_some());
    // 不再使用 --setenv 泄露敏感环境变量值到 /proc/<pid>/cmdline
    assert!(!no_net.contains(&"--setenv".to_owned()));
    assert!(!no_net.contains(&"super-secret-value".to_owned()));
    assert!(find_subsequence(&no_net, &["--", "/bin/sh", "-c", "cargo test"]).is_some());

    let with_net: Vec<String> = build_bwrap_args(ws, cwd, &extra, &protected, &cfg, &spec, true)
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    assert!(!with_net.contains(&"--unshare-net".to_owned()));
}

#[test]
fn read_only_workspace_mounts_workspace_ro_and_blocks_host_writes() {
    let ws = tempdir().unwrap();
    let cfg = BubblewrapConfig {
        read_only_workspace: true,
        ..BubblewrapConfig::default()
    };
    let sb = BubblewrapSandbox::new(ws.path(), cfg).unwrap();

    assert!(sb.write_file_atomic(Path::new("x.txt"), b"nope").is_err());
    assert!(
        sb.validate_path(Path::new("x.txt"), PathAccess::Write)
            .is_err()
    );

    let spec = CommandSpec {
        program: "/bin/sh".to_owned(),
        args: vec!["-c".to_owned(), "true".to_owned()],
        cwd: sb.guard.canonical_root().to_path_buf(),
        env: BTreeMap::new(),
        timeout: Duration::from_secs(5),
        allow_network: false,
        bypass_sandbox: false,
        sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
    };
    let args: Vec<String> = build_bwrap_args(
        sb.guard.canonical_root(),
        sb.guard.canonical_root(),
        &sb.config().extra_writable_paths,
        &sb.config().protected_read_only_subpaths,
        sb.config(),
        &spec,
        false,
    )
    .into_iter()
    .map(|s| s.to_string_lossy().into_owned())
    .collect();
    let ws_str = sb.guard.canonical_root().to_string_lossy().into_owned();
    assert!(find_subsequence(&args, &["--ro-bind", &ws_str, &ws_str]).is_some());
    assert!(find_subsequence(&args, &["--bind", &ws_str, &ws_str]).is_none());
}

#[test]
#[allow(clippy::too_many_lines)]
fn git_worktree_file_and_mountpoint_pin_are_protected_in_bwrap_config() {
    let tmp = tempdir().unwrap();
    let main_git = tmp.path().join("main/.git");
    let wt_gitdir = main_git.join("worktrees/branch1");
    let wt_ws = tmp.path().join("wt_branch1");
    std::fs::create_dir_all(&wt_gitdir).unwrap();
    std::fs::create_dir_all(&wt_ws).unwrap();
    std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
    std::fs::write(
        wt_ws.join(".git"),
        format!("gitdir: {}\n", wt_gitdir.display()),
    )
    .unwrap();

    // 即使 allow_git_write = true，外部 worktree 的 gitdir/commondir 必须保持整目录只读，
    // 绝不得进入 protected_mountpoint_pins（防止 `--bind` 授予工作区外写权限！）
    let cfg = BubblewrapConfig {
        protected_read_only_subpaths: crate::env::protected_git_subpaths(true),
        ..BubblewrapConfig::default()
    };
    let sb = BubblewrapSandbox::new(&wt_ws, cfg).unwrap();
    let canon_dot_git = std::fs::canonicalize(wt_ws.join(".git")).unwrap();
    let canon_gitdir = std::fs::canonicalize(&wt_gitdir).unwrap();
    let canon_main_git = std::fs::canonicalize(&main_git).unwrap();

    assert!(
        sb.config()
            .protected_read_only_subpaths
            .contains(&canon_dot_git)
    );
    assert!(
        sb.config()
            .protected_read_only_subpaths
            .contains(&canon_gitdir)
    );
    assert!(
        sb.config()
            .protected_read_only_subpaths
            .contains(&canon_main_git)
    );
    assert!(
        !sb.config()
            .protected_mountpoint_pins
            .contains(&canon_gitdir)
    );
    assert!(
        !sb.config()
            .protected_mountpoint_pins
            .contains(&canon_main_git)
    );

    let wt_spec = CommandSpec {
        program: "/bin/sh".to_owned(),
        args: vec!["-c".to_owned(), "true".to_owned()],
        cwd: sb.guard.canonical_root().to_path_buf(),
        env: BTreeMap::new(),
        timeout: Duration::from_secs(5),
        allow_network: false,
        bypass_sandbox: false,
        sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
    };
    let wt_prepared = sb.prepare_bwrap_mounts().unwrap();
    let wt_args: Vec<String> = build_bwrap_args(
        sb.guard.canonical_root(),
        sb.guard.canonical_root(),
        &wt_prepared.existing_extra,
        &wt_prepared.existing_protected,
        &wt_prepared.effective_cfg,
        &wt_spec,
        false,
    )
    .into_iter()
    .map(|s| s.to_string_lossy().into_owned())
    .collect();
    let gitdir_str = canon_gitdir.to_string_lossy().into_owned();
    let main_git_str = canon_main_git.to_string_lossy().into_owned();
    assert!(find_subsequence(&wt_args, &["--bind", &gitdir_str, &gitdir_str]).is_none());
    assert!(find_subsequence(&wt_args, &["--bind", &main_git_str, &main_git_str]).is_none());
    assert!(find_subsequence(&wt_args, &["--ro-bind", &gitdir_str, &gitdir_str]).is_some());
    assert!(find_subsequence(&wt_args, &["--ro-bind", &main_git_str, &main_git_str]).is_some());

    // 普通标准 Git 仓库（含 hooks/config/info，无可选 config.worktree）在 allow_git_write = true 时：
    // 不得误触发整目录 fail-closed，且 `.git` 固定为独立 `--bind` 挂载点，hooks/config/info 为 `--ro-bind`
    let normal_ws = tempdir().unwrap();
    std::fs::create_dir_all(normal_ws.path().join(".git/hooks")).unwrap();
    std::fs::create_dir_all(normal_ws.path().join(".git/info")).unwrap();
    std::fs::write(normal_ws.path().join(".git/config"), "[core]\n").unwrap();
    let normal_sb = BubblewrapSandbox::new(
        normal_ws.path(),
        BubblewrapConfig {
            protected_read_only_subpaths: crate::env::protected_git_subpaths(true),
            ..BubblewrapConfig::default()
        },
    )
    .unwrap();
    let canon_normal_git = normal_sb.guard.canonical_root().join(".git");
    let normal_prepared = normal_sb.prepare_bwrap_mounts().unwrap();
    assert!(
        !normal_prepared
            .existing_protected
            .contains(&canon_normal_git),
        "standard git repo without optional config.worktree must not fail-closed whole .git"
    );
    assert!(
        normal_prepared
            .effective_cfg
            .protected_mountpoint_pins
            .contains(&canon_normal_git)
    );
    assert!(
        normal_prepared
            .existing_protected
            .contains(&canon_normal_git.join("info"))
    );

    let spec = CommandSpec {
        program: "/bin/sh".to_owned(),
        args: vec!["-c".to_owned(), "true".to_owned()],
        cwd: normal_sb.guard.canonical_root().to_path_buf(),
        env: BTreeMap::new(),
        timeout: Duration::from_secs(5),
        allow_network: false,
        bypass_sandbox: false,
        sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
    };
    let args: Vec<String> = build_bwrap_args(
        normal_sb.guard.canonical_root(),
        normal_sb.guard.canonical_root(),
        &normal_prepared.existing_extra,
        &normal_prepared.existing_protected,
        &normal_prepared.effective_cfg,
        &spec,
        false,
    )
    .into_iter()
    .map(|s| s.to_string_lossy().into_owned())
    .collect();
    let git_str = canon_normal_git.to_string_lossy().into_owned();
    let hooks_str = canon_normal_git
        .join("hooks")
        .to_string_lossy()
        .into_owned();
    let info_str = canon_normal_git.join("info").to_string_lossy().into_owned();
    let pin_pos = find_subsequence(&args, &["--bind", &git_str, &git_str]).unwrap();
    let ro_hooks_pos = find_subsequence(&args, &["--ro-bind", &hooks_str, &hooks_str]).unwrap();
    let ro_info_pos = find_subsequence(&args, &["--ro-bind", &info_str, &info_str]).unwrap();
    assert!(pin_pos < ro_hooks_pos);
    assert!(pin_pos < ro_info_pos);
}

#[test]
fn bwrap_fail_closes_when_worktree_config_extension_enabled_but_file_missing_or_hooks_symlinked() {
    // 1. 当 `.git/config` 显式启用 extensions.worktreeConfig 但缺少 config.worktree 时必须 fail-closed
    let ws = tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();
    std::fs::create_dir_all(ws.path().join(".git/info")).unwrap();
    std::fs::write(
        ws.path().join(".git/config"),
        "[core]\n[extensions]\n\tworktreeConfig = true\n",
    )
    .unwrap();
    let sb = BubblewrapSandbox::new(
        ws.path(),
        BubblewrapConfig {
            protected_read_only_subpaths: crate::env::protected_git_subpaths(true),
            ..BubblewrapConfig::default()
        },
    )
    .unwrap();
    let prepared = sb.prepare_bwrap_mounts().unwrap();
    let canon_git = sb.guard.canonical_root().join(".git");
    assert!(prepared.existing_protected.contains(&canon_git));
    assert!(
        !prepared
            .effective_cfg
            .protected_mountpoint_pins
            .contains(&canon_git)
    );

    // 2. `.git/hooks` 为符号链接时必须 fail-closed 保护整个 `.git` 与符号链接目标
    let ws2 = tempdir().unwrap();
    let external_hooks = tempdir().unwrap();
    std::fs::create_dir_all(ws2.path().join(".git/info")).unwrap();
    std::fs::write(ws2.path().join(".git/config"), "[core]\n").unwrap();
    std::os::unix::fs::symlink(external_hooks.path(), ws2.path().join(".git/hooks")).unwrap();
    let sb2 = BubblewrapSandbox::new(
        ws2.path(),
        BubblewrapConfig {
            protected_read_only_subpaths: crate::env::protected_git_subpaths(true),
            ..BubblewrapConfig::default()
        },
    )
    .unwrap();
    let prepared2 = sb2.prepare_bwrap_mounts().unwrap();
    let canon_git2 = sb2.guard.canonical_root().join(".git");
    let canon_ext_hooks = std::fs::canonicalize(external_hooks.path()).unwrap();
    assert!(prepared2.existing_protected.contains(&canon_git2));
    assert!(prepared2.existing_protected.contains(&canon_ext_hooks));

    // 3. `.git` 本身为符号链接时，可写工作区下必须 fail-closed 报错拒绝执行
    let ws3 = tempdir().unwrap();
    let ext_git = tempdir().unwrap();
    std::os::unix::fs::symlink(ext_git.path(), ws3.path().join(".git")).unwrap();
    let sb3 = BubblewrapSandbox::new(
        ws3.path(),
        BubblewrapConfig {
            protected_read_only_subpaths: crate::env::protected_git_subpaths(true),
            ..BubblewrapConfig::default()
        },
    )
    .unwrap();
    assert!(sb3.prepare_bwrap_mounts().is_err());
}

#[test]
fn bwrap_pins_nested_writable_parent_directories_and_detects_old_bwrap_without_size() {
    // 1. 嵌套受保护路径的每个可写祖先目录都必须由浅入深固定为 `--bind` 挂载点
    let ws = Path::new("/workspace/repo");
    let protected = vec![PathBuf::from("/workspace/repo/a/b/secret.txt")];
    let spec = CommandSpec {
        program: "/bin/sh".to_owned(),
        args: vec!["-c".to_owned(), "true".to_owned()],
        cwd: ws.to_path_buf(),
        env: BTreeMap::new(),
        timeout: Duration::from_secs(5),
        allow_network: false,
        bypass_sandbox: false,
        sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
    };
    let cfg = BubblewrapConfig::default();
    let args: Vec<String> = build_bwrap_args(ws, ws, &[], &protected, &cfg, &spec, false)
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let pin_a =
        find_subsequence(&args, &["--bind", "/workspace/repo/a", "/workspace/repo/a"]).unwrap();
    let pin_ab = find_subsequence(
        &args,
        &["--bind", "/workspace/repo/a/b", "/workspace/repo/a/b"],
    )
    .unwrap();
    let ro_secret = find_subsequence(
        &args,
        &[
            "--ro-bind",
            "/workspace/repo/a/b/secret.txt",
            "/workspace/repo/a/b/secret.txt",
        ],
    )
    .unwrap();
    assert!(pin_a < pin_ab);
    assert!(pin_ab < ro_secret);

    // 2. bwrap 版本解析与 `< 0.7.0` 自动禁用 `--size` 选项
    assert_eq!(
        bwrap_version_supports_tmpfs_size("bubblewrap 0.6.1"),
        Some(false)
    );
    assert_eq!(
        bwrap_version_supports_tmpfs_size("bubblewrap 0.7.0"),
        Some(true)
    );
    assert_eq!(
        bwrap_version_supports_tmpfs_size("bubblewrap 0.11.0"),
        Some(true)
    );
    assert_eq!(
        bwrap_version_supports_tmpfs_size("bubblewrap 1.0.0"),
        Some(true)
    );
    assert_eq!(bwrap_version_supports_tmpfs_size("unknown"), None);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().unwrap();
        let ws_dir = tmp.path().join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let fake_bwrap = tmp.path().join("fake-bwrap-0.6.1");
        std::fs::write(&fake_bwrap, "#!/bin/sh\necho 'bubblewrap 0.6.1'\n").unwrap();
        std::fs::set_permissions(&fake_bwrap, std::fs::Permissions::from_mode(0o755)).unwrap();

        let sb = BubblewrapSandbox::new(
            &ws_dir,
            BubblewrapConfig {
                bwrap_path: fake_bwrap,
                ..BubblewrapConfig::default()
            },
        )
        .unwrap();
        assert!(!sb.config().supports_tmpfs_size);

        let old_args: Vec<String> = build_bwrap_args_with_hardening(
            sb.guard.canonical_root(),
            sb.guard.canonical_root(),
            &[],
            &[],
            &[PathBuf::from("/home/u/.ssh")],
            &[],
            &[],
            sb.config(),
            &spec,
            false,
        )
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
        assert!(!old_args.contains(&"--size".to_owned()));
        assert!(find_subsequence(&old_args, &["--tmpfs", "/tmp"]).is_some());
        assert!(find_subsequence(&old_args, &["--tmpfs", "/home/u/.ssh"]).is_some());
    }
}

#[test]
fn default_linux_masks_cover_runtime_dir_and_control_sockets() {
    let ws = Path::new("/workspace/repo");
    let masks =
        default_linux_runtime_and_socket_masks(ws, Some(1000), Some(Path::new("/run/user/1000")));
    assert!(masks.contains(&PathBuf::from("/run/user/1000")));
    assert!(masks.contains(&PathBuf::from("/run/docker.sock")));
    assert!(masks.contains(&PathBuf::from("/run/podman/podman.sock")));
    assert!(masks.contains(&PathBuf::from("/run/dbus/system_bus_socket")));
}

#[test]
fn extra_read_only_paths_are_mounted_ro_after_isolated_tmp() {
    let ws = tempdir().unwrap();
    let spill = tempdir().unwrap();
    let canon_spill = std::fs::canonicalize(spill.path()).unwrap();

    let sb = BubblewrapSandbox::new(
        ws.path(),
        BubblewrapConfig {
            extra_read_only_paths: vec![spill.path().to_path_buf()],
            ..BubblewrapConfig::default()
        },
    )
    .unwrap();

    assert!(
        sb.config()
            .protected_read_only_subpaths
            .contains(&canon_spill)
    );
    let spec = CommandSpec {
        program: "/bin/sh".to_owned(),
        args: vec!["-c".to_owned(), "true".to_owned()],
        cwd: sb.guard.canonical_root().to_path_buf(),
        env: BTreeMap::new(),
        timeout: Duration::from_secs(5),
        allow_network: false,
        bypass_sandbox: false,
        sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
    };
    let args: Vec<String> = build_bwrap_args(
        sb.guard.canonical_root(),
        sb.guard.canonical_root(),
        &sb.config().extra_writable_paths,
        &sb.config().protected_read_only_subpaths,
        sb.config(),
        &spec,
        false,
    )
    .into_iter()
    .map(|s| s.to_string_lossy().into_owned())
    .collect();

    let spill_str = canon_spill.to_string_lossy().into_owned();
    let ro_spill_pos = find_subsequence(&args, &["--ro-bind", &spill_str, &spill_str]).unwrap();
    let last_rw_bind_pos = args
        .windows(2)
        .enumerate()
        .filter(|(_, w)| w[0] == "--bind")
        .map(|(i, _)| i)
        .max()
        .unwrap();
    assert!(ro_spill_pos > last_rw_bind_pos);
}

#[test]
fn bubblewrap_sandbox_validates_workspace_paths() {
    let ws = tempdir().unwrap();
    let outside = tempdir().unwrap();
    std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();
    std::os::unix::fs::symlink(outside.path(), ws.path().join("escape")).unwrap();

    let sb = BubblewrapSandbox::new(ws.path(), BubblewrapConfig::default()).unwrap();
    assert!(
        sb.validate_path(Path::new("nested/new.rs"), PathAccess::Write)
            .is_ok()
    );
    assert!(matches!(
        sb.validate_path(Path::new("../escape.txt"), PathAccess::Read),
        Err(SandboxError::PathOutsideWorkspace { .. })
    ));
    assert!(matches!(
        sb.validate_path(Path::new("escape/secret.txt"), PathAccess::Read),
        Err(SandboxError::PathOutsideWorkspace { .. })
    ));
}

#[test]
fn resolves_bwrap_env_override_and_ignores_relative_dirs() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().unwrap();
    let sys_dir = root.path().join("sys");
    let path_dir = root.path().join("path");
    let override_bin = root.path().join("custom-bwrap");
    std::fs::create_dir_all(&sys_dir).unwrap();
    std::fs::create_dir_all(&path_dir).unwrap();

    let make_exec = |p: &Path| {
        std::fs::write(p, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    };

    let sys_bwrap = sys_dir.join("bwrap");
    let path_bwrap = path_dir.join("bwrap");
    make_exec(&sys_bwrap);
    make_exec(&path_bwrap);
    make_exec(&override_bin);

    // 1. Env override beats everything.
    let env_hit = resolve_bwrap_binary_from(
        Some(&override_bin),
        &[&sys_bwrap],
        std::slice::from_ref(&path_dir),
        &[],
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(env_hit.source, BwrapSource::EnvOverride);
    assert_eq!(env_hit.path, override_bin);

    // 2. Invalid env override fails closed without falling back.
    let missing = root.path().join("missing-bwrap");
    assert!(matches!(
        resolve_bwrap_binary_from(
            Some(&missing),
            &[&sys_bwrap],
            std::slice::from_ref(&path_dir),
            &[],
            None,
        ),
        Err(SandboxError::Unsupported { .. })
    ));

    // 3. Non-executable file is skipped/rejected.
    let non_exec = root.path().join("non-exec-bwrap");
    std::fs::write(&non_exec, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(
        resolve_bwrap_binary_from(Some(&non_exec), &[&sys_bwrap], &[], &[], None),
        Err(SandboxError::Unsupported { .. })
    ));
    let skip_non_exec = resolve_bwrap_binary_from(
        None,
        &[&non_exec],
        std::slice::from_ref(&path_dir),
        &[],
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(skip_non_exec.source, BwrapSource::Path);
    assert_eq!(skip_non_exec.path, path_bwrap);

    // 4. Relative PATH, sibling, and medal_home entries are ignored.
    let rel = resolve_bwrap_binary_from(
        None,
        &[],
        &[PathBuf::from("relative/path")],
        &[PathBuf::from("relative/sibling")],
        Some(Path::new("relative/home")),
    )
    .unwrap();
    assert!(rel.is_none());
}

#[test]
fn resolves_bwrap_fallback_precedence_chain() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().unwrap();
    let sys_dir = root.path().join("sys");
    let path_dir = root.path().join("path");
    let sibling_dir = root.path().join("sibling");
    let home_dir = root.path().join("home");
    let managed_bin = home_dir.join("bin");
    for d in [&sys_dir, &path_dir, &sibling_dir, &managed_bin] {
        std::fs::create_dir_all(d).unwrap();
    }

    let make_exec = |p: &Path| {
        std::fs::write(p, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    };

    let sys_bwrap = sys_dir.join("bwrap");
    let path_bwrap = path_dir.join("bwrap");
    let path_managed = path_dir.join(MANAGED_BWRAP_FILENAME);
    let sibling_bwrap = sibling_dir.join("bwrap");
    let sibling_managed = sibling_dir.join(MANAGED_BWRAP_FILENAME);
    let home_managed = managed_bin.join(MANAGED_BWRAP_FILENAME);

    for bin in [
        &path_managed,
        &home_managed,
        &sibling_bwrap,
        &sibling_managed,
        &path_bwrap,
        &sys_bwrap,
    ] {
        make_exec(bin);
    }

    let hit_sys = resolve_bwrap_binary_from(
        None,
        &[&sys_bwrap],
        std::slice::from_ref(&path_dir),
        std::slice::from_ref(&sibling_dir),
        Some(&home_dir),
    )
    .unwrap()
    .unwrap();
    assert_eq!(hit_sys.source, BwrapSource::System);

    let hit_path_bwrap = resolve_bwrap_binary_from(
        None,
        &[],
        std::slice::from_ref(&path_dir),
        std::slice::from_ref(&sibling_dir),
        Some(&home_dir),
    )
    .unwrap()
    .unwrap();
    assert_eq!(hit_path_bwrap.source, BwrapSource::Path);
    assert_eq!(hit_path_bwrap.path, path_bwrap);

    std::fs::remove_file(&path_bwrap).unwrap();
    let hit_sibling = resolve_bwrap_binary_from(
        None,
        &[],
        std::slice::from_ref(&path_dir),
        std::slice::from_ref(&sibling_dir),
        Some(&home_dir),
    )
    .unwrap()
    .unwrap();
    assert_eq!(hit_sibling.source, BwrapSource::BundledSibling);
    assert_eq!(hit_sibling.path, sibling_managed);

    let hit_home = resolve_bwrap_binary_from(
        None,
        &[],
        std::slice::from_ref(&path_dir),
        &[],
        Some(&home_dir),
    )
    .unwrap()
    .unwrap();
    assert_eq!(hit_home.source, BwrapSource::ManagedHome);
    assert_eq!(hit_home.path, home_managed);

    let hit_path_managed =
        resolve_bwrap_binary_from(None, &[], std::slice::from_ref(&path_dir), &[], None)
            .unwrap()
            .unwrap();
    assert_eq!(hit_path_managed.source, BwrapSource::Path);
    assert_eq!(hit_path_managed.path, path_managed);
}

#[test]
fn classifies_bwrap_health_probe_outcomes() {
    let resolved = ResolvedBwrap {
        path: PathBuf::from("/home/user/.medal/bin/medal-bwrap"),
        source: BwrapSource::ManagedHome,
    };

    assert_eq!(
        classify_bwrap_probe_output(
            &resolved,
            Some("bubblewrap 0.11.0".to_owned()),
            true,
            "",
            false,
        ),
        BwrapHealth::Ready {
            resolved: resolved.clone(),
            version: Some("bubblewrap 0.11.0".to_owned()),
        }
    );

    assert_eq!(
        classify_bwrap_probe_output(
            &resolved,
            Some("bubblewrap 0.11.0".to_owned()),
            false,
            "bwrap: setting up uid map: Permission denied\n",
            true,
        ),
        BwrapHealth::UsernsRestricted {
            resolved: resolved.clone(),
            stderr: "bwrap: setting up uid map: Permission denied".to_owned(),
            apparmor_restricted: true,
        }
    );

    assert_eq!(
        classify_bwrap_probe_output(
            &resolved,
            Some("bubblewrap 0.11.0".to_owned()),
            false,
            "bwrap: Creating new namespace failed: Operation not permitted",
            false,
        ),
        BwrapHealth::UsernsRestricted {
            resolved: resolved.clone(),
            stderr: "bwrap: Creating new namespace failed: Operation not permitted".to_owned(),
            apparmor_restricted: false,
        }
    );

    assert_eq!(
        classify_bwrap_probe_output(&resolved, None, false, "Exec format error", true),
        BwrapHealth::ExecutionFailed {
            resolved,
            detail: "Exec format error".to_owned(),
        }
    );
}

#[test]
fn bwrap_hardening_masks_secret_dirs_with_size_cap_and_omits_setenv() {
    let ws = Path::new("/workspace/repo");
    let extra = vec![PathBuf::from("/home/u/.cargo/registry")];
    let protected = vec![
        PathBuf::from("/workspace/repo/.git/hooks"),
        PathBuf::from("/workspace/repo/.git/config"),
    ];
    let denied_dirs = vec![
        PathBuf::from("/home/u/.ssh"),
        PathBuf::from("/run/user/1000"),
    ];
    let denied_files = vec![
        PathBuf::from("/home/u/.medal/auth.json"),
        PathBuf::from("/var/run/docker.sock"),
    ];
    let unset_env = vec![
        "ANTHROPIC_API_KEY".to_owned(),
        "AWS_SECRET_ACCESS_KEY".to_owned(),
    ];
    let mut env = BTreeMap::new();
    env.insert("SAFE_VAR".to_owned(), "secret-in-env".to_owned());
    let spec = CommandSpec {
        program: "/bin/sh".to_owned(),
        args: vec!["-c".to_owned(), "true".to_owned()],
        cwd: ws.to_path_buf(),
        env,
        timeout: Duration::from_secs(5),
        allow_network: false,
        bypass_sandbox: false,
        sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
    };
    let cfg = BubblewrapConfig::default();

    let args: Vec<String> = build_bwrap_args_with_hardening(
        ws,
        ws,
        &extra,
        &protected,
        &denied_dirs,
        &denied_files,
        &unset_env,
        &cfg,
        &spec,
        false,
    )
    .into_iter()
    .map(|s| s.to_string_lossy().into_owned())
    .collect();

    assert!(args.contains(&"--unshare-net".to_owned()));
    let rw_pos = find_subsequence(
        &args,
        &[
            "--bind",
            "/home/u/.cargo/registry",
            "/home/u/.cargo/registry",
        ],
    )
    .unwrap();
    let mask_size = DEFAULT_MASK_TMPFS_SIZE_BYTES.to_string();
    let ssh_pos =
        find_subsequence(&args, &["--size", &mask_size, "--tmpfs", "/home/u/.ssh"]).unwrap();
    let run_user_pos =
        find_subsequence(&args, &["--size", &mask_size, "--tmpfs", "/run/user/1000"]).unwrap();
    let auth_pos = find_subsequence(
        &args,
        &["--ro-bind", "/dev/null", "/home/u/.medal/auth.json"],
    )
    .unwrap();
    let docker_pos =
        find_subsequence(&args, &["--ro-bind", "/dev/null", "/var/run/docker.sock"]).unwrap();
    assert!(ssh_pos > rw_pos);
    assert!(run_user_pos > rw_pos);
    assert!(auth_pos > rw_pos);
    assert!(docker_pos > rw_pos);

    assert!(find_subsequence(&args, &["--unsetenv", "ANTHROPIC_API_KEY"]).is_some());
    assert!(!args.contains(&"--setenv".to_owned()));
    assert!(!args.contains(&"secret-in-env".to_owned()));
}

#[cfg(not(target_os = "linux"))]
#[tokio::test]
async fn bubblewrap_exec_returns_unsupported_off_linux() {
    let ws = tempdir().unwrap();
    let sb = BubblewrapSandbox::new(ws.path(), BubblewrapConfig::default()).unwrap();
    let res = sb
        .exec(
            CommandSpec {
                program: "/bin/sh".to_owned(),
                args: vec!["-c".to_owned(), "true".to_owned()],
                cwd: ws.path().to_path_buf(),
                env: BTreeMap::new(),
                timeout: Duration::from_secs(5),
                allow_network: false,
                bypass_sandbox: false,
                sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
            },
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(res, Err(SandboxError::Unsupported { .. })));
}

#[test]
fn extra_read_only_paths_inside_denied_dirs_stay_in_guard_only() {
    let tmp = tempdir().unwrap();
    let ws = tmp.path().join("ws");
    let fake_home = tmp.path().join("fake_home");
    let fake_claude = fake_home.join(".claude");
    let skill_dir = fake_claude.join("skills/my-skill");
    let cache_dir = tmp.path().join("writable_root/cache");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    let skill_md = skill_dir.join("SKILL.md");
    let cred_file = fake_claude.join("credentials.json");
    std::fs::write(&skill_md, "skill body").unwrap();
    std::fs::write(&cred_file, "secret").unwrap();

    let sb = BubblewrapSandbox::new(
        &ws,
        BubblewrapConfig {
            extra_writable_paths: vec![cache_dir.clone()],
            extra_read_only_paths: vec![
                skill_dir.clone(),
                fake_claude.clone(),
                fake_home.clone(),
                tmp.path().join("writable_root"),
            ],
            denied_read_paths: vec![fake_claude.clone()],
            deny_default_secret_reads: false,
            ..BubblewrapConfig::default()
        },
    )
    .unwrap();

    let canon_skill = std::fs::canonicalize(&skill_dir).unwrap();
    let canon_writable_parent = std::fs::canonicalize(tmp.path().join("writable_root")).unwrap();
    // 进程内 WorkspacePathGuard 放行具体 skill 子目录，但拒绝等于或包裹 denied_read_paths 的根目录。
    assert!(sb.open_file_read(&skill_md).is_ok());
    assert!(sb.open_file_read(&cred_file).is_err());
    // 子进程挂载清单不得对落入 denied_read_paths 内的子路径或包裹可写目录的父路径叠加 `--ro-bind`。
    assert!(
        !sb.config()
            .protected_read_only_subpaths
            .contains(&canon_skill),
        "skill dir inside denied_read_paths should not be added to bwrap protected_read_only_subpaths"
    );
    assert!(
        !sb.config()
            .protected_read_only_subpaths
            .contains(&canon_writable_parent),
        "extra_read_only_path enclosing an extra_writable_path should not be added to bwrap protected_read_only_subpaths"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires bwrap and unprivileged user namespaces"]
async fn live_bwrap_blocks_outside_writes_and_protects_git() {
    let ws = tempdir().unwrap();
    let outside = tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".git")).unwrap();

    let mut cfg = BubblewrapConfig {
        extra_writable_paths: vec![],
        ..BubblewrapConfig::default()
    };
    if let Some(bin) = find_bwrap_binary() {
        cfg.bwrap_path = bin;
    }
    let sb = BubblewrapSandbox::new(ws.path(), cfg).unwrap();

    let out = sb
        .exec(
            CommandSpec {
                program: "/bin/sh".to_owned(),
                args: vec![
                    "-c".to_owned(),
                    "touch inside.txt && (touch \"$1/blocked.txt\" || touch .git/hook)".to_owned(),
                    "sh".to_owned(),
                    outside.path().display().to_string(),
                ],
                cwd: ws.path().to_path_buf(),
                env: BTreeMap::new(),
                timeout: Duration::from_secs(5),
                allow_network: false,
                bypass_sandbox: false,
                sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(ws.path().join("inside.txt").exists(), "{}", out.stderr);
    assert!(!outside.path().join("blocked.txt").exists());
    assert!(!ws.path().join(".git/hook").exists());
    assert_ne!(out.exit_code, Some(0));
}

#[test]
fn bwrap_supports_allow_read_paths_and_allow_unix_sockets_and_ignores_sockets_in_read_only() {
    let ws = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let secret_dir = outside.path().join("secrets");
    let allowed_file = secret_dir.join("config.json");
    let sock_path = outside.path().join("docker.sock");
    std::fs::create_dir_all(&secret_dir).unwrap();
    std::fs::write(&allowed_file, b"{}").unwrap();
    #[cfg(unix)]
    let sock_listener = std::os::unix::net::UnixListener::bind(&sock_path).ok();
    #[cfg(not(unix))]
    std::fs::write(&sock_path, b"").unwrap();

    let sb = BubblewrapSandbox::new(
        ws.path(),
        BubblewrapConfig {
            denied_read_paths: vec![secret_dir.clone(), sock_path.clone()],
            allow_read_paths: vec![allowed_file.clone()],
            allow_unix_sockets: vec![sock_path.clone()],
            deny_default_secret_reads: false,
            ..BubblewrapConfig::default()
        },
    )
    .unwrap();
    assert!(sb.is_os_sandboxed());
    let canon_secret = std::fs::canonicalize(&secret_dir).unwrap();
    let canon_allowed = std::fs::canonicalize(&allowed_file).unwrap();
    let canon_sock = std::fs::canonicalize(&sock_path).unwrap();

    // 真实 Unix socket 被 allow_unix_sockets 放行后，不再保留在 denied_read_paths 中
    #[cfg(unix)]
    if sock_listener.is_some() {
        assert!(!sb.config.denied_read_paths.contains(&canon_sock));
    }
    assert!(sb.config.denied_read_paths.contains(&canon_secret));

    let spec = CommandSpec {
        program: "/bin/sh".to_owned(),
        args: vec!["-c".to_owned(), "true".to_owned()],
        cwd: sb.guard.canonical_root().to_path_buf(),
        env: BTreeMap::new(),
        timeout: Duration::from_secs(5),
        allow_network: false,
        bypass_sandbox: false,
        sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
    };
    let args: Vec<String> = build_bwrap_args_with_hardening(
        sb.guard.canonical_root(),
        sb.guard.canonical_root(),
        &[],
        &[],
        std::slice::from_ref(&canon_secret),
        &[],
        &[],
        &sb.config,
        &spec,
        false,
    )
    .into_iter()
    .map(|a| a.to_string_lossy().into_owned())
    .collect();

    let tmpfs_pos = args
        .windows(2)
        .position(|w| w[0] == "--tmpfs" && w[1] == canon_secret.display().to_string())
        .expect("secret dir should be tmpfs masked");
    let ro_rebind_pos = args
        .windows(3)
        .position(|w| {
            w[0] == "--ro-bind"
                && w[1] == canon_allowed.display().to_string()
                && w[2] == canon_allowed.display().to_string()
        })
        .expect("allowed file inside masked dir should be re-mounted read-only");
    let sock_bind_pos = args
        .windows(3)
        .position(|w| {
            w[0] == "--ro-bind"
                && w[1] == canon_sock.display().to_string()
                && w[2] == canon_sock.display().to_string()
        })
        .expect("allowed unix socket should be read-only bind-mounted");
    assert!(ro_rebind_pos > tmpfs_pos);
    assert!(sock_bind_pos > tmpfs_pos);
    assert!(
        !args.windows(3).any(|w| {
            w[0] == "--bind"
                && w[1] == canon_sock.display().to_string()
                && w[2] == canon_sock.display().to_string()
        }),
        "allow_unix_sockets must never use writable --bind"
    );

    // read_only_workspace 忽略 allow_unix_sockets
    let ro_sb = BubblewrapSandbox::new(
        ws.path(),
        BubblewrapConfig {
            read_only_workspace: true,
            allow_unix_sockets: vec![sock_path],
            deny_default_secret_reads: false,
            ..BubblewrapConfig::default()
        },
    )
    .unwrap();
    assert_eq!(ro_sb.config.allow_unix_sockets, Vec::<PathBuf>::new());
}

#[test]
fn bwrap_prepare_mounts_filters_non_sockets_and_workspace_paths() {
    let ws = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let regular_file = outside.path().join("fake.sock");
    let non_socket_dir = outside.path().join("not-a-socket-dir");
    std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();
    std::fs::write(&regular_file, b"").unwrap();
    std::fs::create_dir_all(&non_socket_dir).unwrap();

    let hardened_sb = BubblewrapSandbox::new(
        ws.path(),
        BubblewrapConfig {
            allow_unix_sockets: vec![regular_file, non_socket_dir, PathBuf::from(".git/hooks")],
            deny_default_secret_reads: false,
            ..BubblewrapConfig::default()
        },
    )
    .unwrap();
    // 工作区内路径在构造期即被剔除，绝不覆盖 `.git/hooks` 只读保护
    assert!(
        !hardened_sb
            .config
            .allow_unix_sockets
            .iter()
            .any(|p| p.ends_with(".git/hooks"))
    );
    let prepared = hardened_sb.prepare_bwrap_mounts().unwrap();
    assert!(
        prepared.effective_cfg.allow_unix_sockets.is_empty(),
        "regular files and directories must be filtered out of allow_unix_sockets: {:?}",
        prepared.effective_cfg.allow_unix_sockets
    );

    // 真实 Unix Domain Socket 在 prepare_bwrap_mounts 中被保留
    #[cfg(unix)]
    {
        let real_sock = outside.path().join("real.sock");
        if let Ok(_listener) = std::os::unix::net::UnixListener::bind(&real_sock) {
            let sock_sb = BubblewrapSandbox::new(
                ws.path(),
                BubblewrapConfig {
                    allow_unix_sockets: vec![real_sock.clone()],
                    deny_default_secret_reads: false,
                    ..BubblewrapConfig::default()
                },
            )
            .unwrap();
            let sock_prepared = sock_sb.prepare_bwrap_mounts().unwrap();
            let canon_real = std::fs::canonicalize(&real_sock).unwrap();
            assert!(
                sock_prepared
                    .effective_cfg
                    .allow_unix_sockets
                    .contains(&canon_real),
                "real unix socket should be retained: {:?}",
                sock_prepared.effective_cfg.allow_unix_sockets
            );
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn bwrap_wraps_builtin_seccomp_helper_and_mounts_proxy_uds_bridge_after_tmpfs() {
    let ws = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let extra_dir = outside.path().join("extra");
    std::fs::create_dir_all(&extra_dir).unwrap();
    std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();
    std::fs::create_dir_all(ws.path().join(".git/info")).unwrap();
    std::fs::write(ws.path().join(".git/config"), "[core]\n").unwrap();
    std::fs::create_dir_all(ws.path().join(".medal")).unwrap();
    std::fs::write(ws.path().join(".medal.toml"), "sandbox = true\n").unwrap();

    let mut cfg = BubblewrapConfig {
        builtin_helper_binary: Some(PathBuf::from("/usr/local/bin/medal")),
        deny_default_secret_reads: false,
        ..BubblewrapConfig::default()
    };
    let sb = BubblewrapSandbox::new(ws.path(), cfg.clone()).unwrap();
    let canon_ws = sb.guard.canonical_root();

    // 默认保护 `.git`、`.medal`、`.medal.toml`
    assert!(
        sb.config
            .protected_read_only_subpaths
            .contains(&canon_ws.join(".medal"))
    );
    assert!(
        sb.config
            .protected_read_only_subpaths
            .contains(&canon_ws.join(".medal.toml"))
    );

    let spec = CommandSpec {
        program: "/bin/sh".to_owned(),
        args: vec!["-c".to_owned(), "cargo fetch".to_owned()],
        cwd: canon_ws.to_path_buf(),
        env: BTreeMap::new(),
        timeout: Duration::from_secs(10),
        allow_network: false,
        bypass_sandbox: false,
        sandbox_overrides: medal_core::CommandSandboxOverrides {
            extra_writable_paths: vec![extra_dir.clone()],
            allow_git_write: true,
            local_proxy_port: Some(41_234),
            ..medal_core::CommandSandboxOverrides::default()
        },
    };
    let prepared = sb.prepare_bwrap_mounts_for_spec(&spec).unwrap();
    let canon_extra = std::fs::canonicalize(&extra_dir).unwrap();
    assert!(prepared.existing_extra.contains(&canon_extra));
    assert!(
        prepared
            .effective_cfg
            .protected_mountpoint_pins
            .contains(&canon_ws.join(".git"))
    );

    cfg.builtin_helper_binary = Some(PathBuf::from("/usr/local/bin/medal"));
    let host_sock = Path::new("/tmp/medal-proxy-bridge-test/proxy.sock");
    let raw_args = super::args::build_bwrap_args_with_hardening_and_bridge(
        canon_ws,
        canon_ws,
        &prepared.existing_extra,
        &prepared.existing_protected,
        &[],
        &[],
        &[],
        &prepared.effective_cfg,
        &spec,
        false,
        Some(host_sock),
    )
    .unwrap();
    let args: Vec<String> = raw_args
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();

    assert!(args.contains(&"--unshare-net".to_owned()));
    let tmpfs_pos = find_subsequence(&args, &["--tmpfs", "/tmp"]).unwrap();
    let proxy_sock_pos = find_subsequence(
        &args,
        &[
            "--ro-bind",
            "/tmp/medal-proxy-bridge-test/proxy.sock",
            crate::linux_helper::SANDBOX_PROXY_UDS_MOUNT_PATH,
        ],
    )
    .unwrap();
    assert!(proxy_sock_pos > tmpfs_pos);

    let sep_pos = args.iter().position(|a| a == "--").unwrap();
    assert_eq!(args[sep_pos + 1], "/usr/local/bin/medal");
    assert_eq!(
        args[sep_pos + 2],
        crate::linux_helper::LINUX_SANDBOX_HELPER_ARG
    );
    let helper_argv = &raw_args[sep_pos + 1..];
    let (plan, target_prog, target_args) =
        crate::linux_helper::parse_helper_invocation(helper_argv).unwrap();
    assert!(plan.apply_seccomp);
    assert!(!plan.apply_landlock);
    assert_eq!(
        plan.proxy_uds_path,
        Some(PathBuf::from(
            crate::linux_helper::SANDBOX_PROXY_UDS_MOUNT_PATH
        ))
    );
    assert!(!plan.inner_apply_only);
    assert!(plan.blocked_syscalls.iter().any(|s| s == "io_uring_setup"));
    assert_eq!(target_prog, std::ffi::OsString::from("/bin/sh"));
    assert_eq!(
        target_args,
        vec![
            std::ffi::OsString::from("-c"),
            std::ffi::OsString::from("cargo fetch")
        ]
    );
}
