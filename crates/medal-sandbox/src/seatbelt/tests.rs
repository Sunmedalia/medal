use tempfile::tempdir;

use super::profile::escape_sbpl;
use super::*;

#[test]
fn builds_deny_default_sbpl_profile_with_escaping_git_case_insensitive_and_network_toggle() {
    let ws = Path::new(r#"/tmp/my "work"\dir"#);
    let extra = vec![PathBuf::from("/private/tmp")];
    let protected = vec![PathBuf::from(r#"/tmp/my "work"\dir/.git"#)];

    let no_net = build_seatbelt_profile(ws, &extra, &protected, false);
    assert!(no_net.contains("(deny default)"));
    assert!(!no_net.contains("(allow default)"));
    assert!(no_net.contains("(allow process-exec)"));
    assert!(no_net.contains("(allow process-fork)"));
    assert!(no_net.contains("(allow signal (target same-sandbox))"));
    assert!(!no_net.contains("appleevent-send"));
    assert!(!no_net.contains("user-preference-write"));
    assert!(!no_net.contains("pasteboard"));
    assert!(no_net.contains("(deny file-write*)"));
    assert!(no_net.contains(r#"(literal "/dev/null")"#));
    assert!(no_net.contains(r#"(subpath "/tmp/my \"work\"\\dir")"#));
    assert!(no_net.contains(r#"(subpath "/private/tmp")"#));
    assert!(no_net.contains(r#"(subpath "/tmp/my \"work\"\\dir/.git")"#));
    assert!(no_net.contains(r"[Gg][Ii][Tt]($|/)"));

    let allow_pos = no_net.find("(allow file-write*").unwrap();
    let ro_deny_pos = no_net.rfind("(deny file-write*").unwrap();
    assert!(ro_deny_pos > allow_pos);

    assert!(no_net.contains("(deny network-outbound)"));
    assert!(no_net.contains("(deny network-inbound)"));
    assert!(no_net.contains("(deny network-bind)"));

    let with_net = build_seatbelt_profile(ws, &extra, &protected, true);
    assert!(!with_net.contains("(allow network*)"));
    assert!(with_net.contains("(allow network-outbound (remote ip))"));
    assert!(with_net.contains("(allow network-inbound (local ip))"));
    assert!(with_net.contains("(allow network-bind (local ip))"));
    assert!(
        with_net.contains("(allow network-outbound (literal \"/private/var/run/mDNSResponder\"))")
    );
    assert!(with_net.contains("com.apple.trustd"));
    assert!(with_net.contains("com.apple.trustd.agent"));
    assert!(with_net.contains("com.apple.SecurityServer"));
    assert!(with_net.contains("com.apple.SystemConfiguration.DNSConfiguration"));
    assert!(!with_net.contains("(deny network-outbound)"));
    assert!(no_net.contains("(allow file-write-data (subpath \"/dev/fd\"))"));
    assert!(no_net.contains("(allow system-socket (socket-domain AF_UNIX))"));
}

#[test]
fn case_insensitive_regex_applies_to_all_read_write_and_no_unlink_denies_with_metachar_escaping() {
    let ws = Path::new("/tmp/ws+dir(1)[a]");
    let protected = vec![
        PathBuf::from("/tmp/bare.repo/worktrees/feat"),
        PathBuf::from("/tmp/spill+dir(2)"),
    ];
    let no_unlink = vec![PathBuf::from("/tmp/bare.repo/worktrees/feat")];
    let denied_reads = vec![
        PathBuf::from("/Users/alice/.ssh"),
        PathBuf::from("/Users/alice/my+keys(1)[0].pem"),
    ];

    let profile = try_build_seatbelt_profile(
        ws,
        &[],
        &protected,
        &no_unlink,
        &denied_reads,
        false,
        false,
        true,
    )
    .unwrap();

    // 1. read_only_workspace 具备大小写不敏感正则与元字符转义
    assert!(profile.contains(r"[Ww][Ss]\\+[Dd][Ii][Rr]\\(1\\)\\[[Aa]\\]($|/)"));
    // 2. 非 `.git` 路径（bare repo worktree、spill dir）的写保护也具备大小写不敏感正则
    assert!(profile.contains(r"[Bb][Aa][Rr][Ee]\\.[Rr][Ee][Pp][Oo]/[Ww][Oo][Rr][Kk][Tt][Rr][Ee][Ee][Ss]/[Ff][Ee][Aa][Tt]($|/)"));
    assert!(profile.contains(r"[Ss][Pp][Ii][Ll][Ll]\\+[Dd][Ii][Rr]\\(2\\)($|/)"));
    // 3. protected_no_unlink 非 `.git` 路径也具备大小写不敏感 literal 正则
    assert!(profile.contains(r"[Bb][Aa][Rr][Ee]\\.[Rr][Ee][Pp][Oo]/[Ww][Oo][Rr][Kk][Tt][Rr][Ee][Ee][Ss]/[Ff][Ee][Aa][Tt]$"));
    // 4. denied_read_paths 在 (deny file-read*) 中同样具备大小写不敏感正则与元字符转义
    let deny_read_pos = profile.find("(deny file-read*\n").unwrap();
    let deny_read_section = &profile[deny_read_pos..];
    assert!(deny_read_section.contains(r"\\.[Ss][Ss][Hh]($|/)"));
    assert!(
        deny_read_section
            .contains(r"[Mm][Yy]\\+[Kk][Ee][Yy][Ss]\\(1\\)\\[0\\]\\.[Pp][Ee][Mm]($|/)")
    );
}

#[test]
fn seatbelt_deduplicates_extra_writable_and_clears_default_tmp_in_read_only_workspace() {
    let ws = tempdir().unwrap();

    let writable_sb = SeatbeltSandbox::new(
        ws.path(),
        SeatbeltConfig {
            extra_writable_paths: vec![
                PathBuf::from("/tmp"),
                PathBuf::from("/private/tmp"),
                PathBuf::from("/tmp"),
            ],
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();
    let canon_tmp = canonicalize_or_parent(Path::new("/tmp"));
    let tmp_occurrences = writable_sb
        .config()
        .extra_writable_paths
        .iter()
        .filter(|p| **p == canon_tmp)
        .count();
    assert_eq!(tmp_occurrences, 1);

    let readonly_sb = SeatbeltSandbox::new(
        ws.path(),
        SeatbeltConfig {
            read_only_workspace: true,
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();
    assert!(
        readonly_sb.config().extra_writable_paths.is_empty(),
        "read_only_workspace must not allow host /tmp writes by default, got {:?}",
        readonly_sb.config().extra_writable_paths
    );
}

#[cfg(unix)]
#[test]
fn seatbelt_preserves_undereferenced_symlinked_git_and_hooks_fail_closed() {
    let tmp = tempdir().unwrap();
    let ws = tmp.path().join("ws");
    let real_git = tmp.path().join("external_git");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(real_git.join("hooks")).unwrap();
    std::os::unix::fs::symlink(&real_git, ws.join(".git")).unwrap();

    // 即使传入 allow_git_write 子路径，符号链接 `.git` 仍 fail-closed 同时锁定未解引用 `.git` 与目标
    let sb = SeatbeltSandbox::new(
        &ws,
        SeatbeltConfig {
            protected_read_only_subpaths: crate::env::protected_git_subpaths(true),
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();
    let canon_ws = std::fs::canonicalize(&ws).unwrap();
    let canon_real_git = std::fs::canonicalize(&real_git).unwrap();
    let underef_git = canon_ws.join(".git");
    assert!(
        sb.config()
            .protected_read_only_subpaths
            .contains(&underef_git)
    );
    assert!(
        sb.config()
            .protected_read_only_subpaths
            .contains(&canon_real_git)
    );
    assert!(sb.config().protected_no_unlink_paths.contains(&underef_git));

    // 普通 `.git` 目录下 `.git/hooks` 为符号链接时，同时保留未解引用 `.git/hooks` 与真实目标并防 unlink
    let ws2 = tmp.path().join("ws2");
    let real_hooks = tmp.path().join("real_hooks");
    std::fs::create_dir_all(ws2.join(".git")).unwrap();
    std::fs::create_dir_all(&real_hooks).unwrap();
    std::os::unix::fs::symlink(&real_hooks, ws2.join(".git/hooks")).unwrap();

    let sb2 = SeatbeltSandbox::new(
        &ws2,
        SeatbeltConfig {
            protected_read_only_subpaths: crate::env::protected_git_subpaths(true),
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();
    let canon_ws2 = std::fs::canonicalize(&ws2).unwrap();
    let canon_real_hooks = std::fs::canonicalize(&real_hooks).unwrap();
    let underef_hooks = canon_ws2.join(".git/hooks");
    assert!(
        sb2.config()
            .protected_read_only_subpaths
            .contains(&underef_hooks)
    );
    assert!(
        sb2.config()
            .protected_read_only_subpaths
            .contains(&canon_real_hooks)
    );
    assert!(
        sb2.config()
            .protected_no_unlink_paths
            .contains(&underef_hooks)
    );
}

#[test]
fn read_only_workspace_denies_workspace_writes_in_sbpl_and_host_api() {
    let ws = tempdir().unwrap();
    let sb = SeatbeltSandbox::new(
        ws.path(),
        SeatbeltConfig {
            read_only_workspace: true,
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();

    assert!(
        sb.write_file_atomic(Path::new("blocked.txt"), b"x")
            .is_err()
    );
    assert!(
        sb.validate_path(Path::new("blocked.txt"), PathAccess::Write)
            .is_err()
    );

    let profile = try_build_seatbelt_profile(
        sb.guard.canonical_root(),
        &sb.config().extra_writable_paths,
        &sb.config().protected_read_only_subpaths,
        &sb.config().protected_no_unlink_paths,
        &sb.config().denied_read_paths,
        false,
        false,
        true,
    )
    .unwrap();
    let ws_rule = format!(
        "(subpath \"{}\")",
        escape_sbpl(sb.guard.canonical_root().to_str().unwrap())
    );
    let allow_pos = profile.find("(allow file-write*").unwrap();
    let deny_pos = profile.rfind("(deny file-write*").unwrap();
    let ws_deny_pos = profile.rfind(&ws_rule).unwrap();
    assert!(deny_pos > allow_pos);
    assert!(ws_deny_pos > deny_pos);
}

#[test]
fn worktree_dot_git_file_gets_write_data_and_gitdir_protection() {
    let tmp = tempdir().unwrap();
    let main_git = tmp.path().join("main/.git");
    let wt_gitdir = main_git.join("worktrees/feat");
    let wt_ws = tmp.path().join("wt_feat");
    std::fs::create_dir_all(&wt_gitdir).unwrap();
    std::fs::create_dir_all(&wt_ws).unwrap();
    std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
    std::fs::write(
        wt_ws.join(".git"),
        format!("gitdir: {}\n", wt_gitdir.display()),
    )
    .unwrap();

    let sb = SeatbeltSandbox::new(
        &wt_ws,
        SeatbeltConfig {
            protected_read_only_subpaths: crate::env::protected_git_subpaths(true),
            protected_no_unlink_paths: vec![PathBuf::from(".git")],
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();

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
            .contains(&canon_gitdir.join("hooks"))
    );
    assert!(
        sb.config()
            .protected_read_only_subpaths
            .contains(&canon_main_git.join("hooks"))
    );

    let profile = try_build_seatbelt_profile(
        sb.guard.canonical_root(),
        &sb.config().extra_writable_paths,
        &sb.config().protected_read_only_subpaths,
        &sb.config().protected_no_unlink_paths,
        &sb.config().denied_read_paths,
        false,
        false,
        false,
    )
    .unwrap();
    assert!(profile.contains("(deny file-write-data\n"));
    assert!(profile.contains("(deny file-write-unlink\n"));
    assert!(profile.contains("(deny file-write-create\n"));
    assert!(profile.contains(r"[Gg][Ii][Tt]$"));
}

#[cfg(unix)]
#[test]
fn non_utf8_paths_fail_closed_in_seatbelt_profile_and_constructor() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let bad_bytes = b"/tmp/bad-\xFF-path";
    let bad_path = Path::new(OsStr::from_bytes(bad_bytes));

    assert!(matches!(
        try_build_seatbelt_profile(bad_path, &[], &[], &[], &[], false, false, false),
        Err(SandboxError::PathResolutionFailed { .. })
    ));
    assert!(matches!(
        try_build_seatbelt_profile(
            Path::new("/tmp/ws"),
            &[],
            &[bad_path.to_path_buf()],
            &[],
            &[],
            false,
            false,
            false
        ),
        Err(SandboxError::PathResolutionFailed { .. })
    ));
    // 兼容层字符串构造函数也必须 fail-closed 退化为 deny-all
    assert_eq!(
        build_seatbelt_profile(bad_path, &[], &[], false),
        "(version 1)\n(deny default)\n"
    );

    let ws = tempdir().unwrap();
    let res = SeatbeltSandbox::new(
        ws.path(),
        SeatbeltConfig {
            denied_read_paths: vec![bad_path.to_path_buf()],
            ..SeatbeltConfig::default()
        },
    );
    assert!(matches!(
        res,
        Err(SandboxError::PathResolutionFailed { .. })
    ));
}

#[test]
fn classifies_seatbelt_health_probe_outcomes() {
    let bin = Path::new(SEATBELT_BINARY_PATH);
    assert_eq!(
        classify_seatbelt_probe_output(bin, true, ""),
        SeatbeltHealth::Ready {
            binary: bin.to_path_buf()
        }
    );
    assert_eq!(
        classify_seatbelt_probe_output(
            bin,
            false,
            "sandbox-exec: sandbox_apply: Operation not permitted\n"
        ),
        SeatbeltHealth::NestedOrRestricted {
            binary: bin.to_path_buf(),
            stderr: "sandbox-exec: sandbox_apply: Operation not permitted".to_owned(),
        }
    );
    assert_eq!(
        classify_seatbelt_probe_output(bin, false, "profile syntax error"),
        SeatbeltHealth::ExecutionFailed {
            detail: "profile syntax error".to_owned(),
        }
    );
}

#[test]
fn extra_read_only_paths_are_carved_out_in_seatbelt_profile() {
    let ws = tempdir().unwrap();
    let spill = tempdir().unwrap();
    let canon_spill = std::fs::canonicalize(spill.path()).unwrap();

    let sb = SeatbeltSandbox::new(
        ws.path(),
        SeatbeltConfig {
            extra_read_only_paths: vec![spill.path().to_path_buf()],
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();

    assert!(
        sb.config()
            .protected_read_only_subpaths
            .contains(&canon_spill)
    );
    let profile = build_seatbelt_profile(
        sb.guard.canonical_root(),
        &sb.config().extra_writable_paths,
        &sb.config().protected_read_only_subpaths,
        false,
    );
    let allow_pos = profile.find("(allow file-write*").unwrap();
    let deny_pos = profile.rfind("(deny file-write*").unwrap();
    let spill_rule = format!(
        "(subpath \"{}\")",
        escape_sbpl(canon_spill.to_str().unwrap())
    );
    let spill_pos = profile.rfind(&spill_rule).unwrap();
    assert!(deny_pos > allow_pos);
    assert!(spill_pos > deny_pos);
}

#[test]
fn extra_read_only_paths_inside_denied_or_enclosing_ws_stay_out_of_protected_subpaths() {
    let tmp = tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let ws = repo.join("sub");
    let fake_home = tmp.path().join("fake_home");
    let fake_claude = fake_home.join(".claude");
    let skill_dir = fake_claude.join("skills/my-skill");
    let writable_parent = tmp.path().join("writable_root");
    let writable_child = writable_parent.join("cache");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::create_dir_all(&writable_child).unwrap();
    let skill_md = skill_dir.join("SKILL.md");
    let cred_file = fake_claude.join("credentials.json");
    std::fs::write(&skill_md, "skill body").unwrap();
    std::fs::write(&cred_file, "secret").unwrap();

    let sb = SeatbeltSandbox::new(
        &ws,
        SeatbeltConfig {
            extra_writable_paths: vec![writable_child],
            extra_read_only_paths: vec![
                skill_dir.clone(),
                fake_claude.clone(),
                fake_home,
                repo.clone(),
                writable_parent.clone(),
            ],
            denied_read_paths: vec![fake_claude],
            deny_default_secret_reads: false,
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();

    let canon_skill = std::fs::canonicalize(&skill_dir).unwrap();
    let canon_repo = std::fs::canonicalize(&repo).unwrap();
    let canon_writable_parent = std::fs::canonicalize(&writable_parent).unwrap();
    assert!(sb.open_file_read(&skill_md).is_ok());
    assert!(sb.open_file_read(&cred_file).is_err());
    assert!(
        !sb.config()
            .protected_read_only_subpaths
            .contains(&canon_skill)
    );
    assert!(
        !sb.config()
            .protected_read_only_subpaths
            .contains(&canon_repo)
    );
    assert!(
        !sb.config()
            .protected_read_only_subpaths
            .contains(&canon_writable_parent)
    );
}

#[test]
fn seatbelt_hardening_denies_secret_reads_and_allows_loopback_without_external_net() {
    let ws = Path::new("/tmp/ws");
    let extra = vec![PathBuf::from("/private/tmp")];
    let protected = vec![
        PathBuf::from("/tmp/ws/.git/hooks"),
        PathBuf::from("/tmp/ws/.git/config"),
    ];
    let denied_reads = vec![
        PathBuf::from("/Users/alice/.ssh"),
        PathBuf::from("/Users/alice/.medal/auth.json"),
    ];

    let profile =
        build_seatbelt_profile_with_options(ws, &extra, &protected, &denied_reads, false, true);
    assert!(profile.contains("(deny file-read*\n"));
    assert!(profile.contains(r#"(subpath "/Users/alice/.ssh")"#));
    assert!(profile.contains(r#"(subpath "/Users/alice/.medal/auth.json")"#));
    assert!(profile.contains(r#"(subpath "/tmp/ws/.git/hooks")"#));
    assert!(profile.contains(r#"(subpath "/tmp/ws/.git/config")"#));
    assert!(profile.contains(r"[Gg][Ii][Tt]/[Hh][Oo][Oo][Kk][Ss]($|/)"));
    assert!(profile.contains(r"[Gg][Ii][Tt]/[Cc][Oo][Nn][Ff][Ii][Gg]($|/)"));

    let deny_net_pos = profile.find("(deny network-outbound)").unwrap();
    let allow_bind_pos = profile
        .find("(allow network-bind (local ip \"localhost:*\"))")
        .unwrap();
    let allow_in_pos = profile
        .find("(allow network-inbound (local ip \"localhost:*\"))")
        .unwrap();
    let allow_out_pos = profile
        .find("(allow network-outbound (remote ip \"localhost:*\"))")
        .unwrap();
    assert!(allow_bind_pos > deny_net_pos);
    assert!(allow_in_pos > deny_net_pos);
    assert!(allow_out_pos > deny_net_pos);

    let strict =
        build_seatbelt_profile_with_options(ws, &extra, &protected, &denied_reads, false, false);
    assert!(!strict.contains("localhost:*"));

    let no_unlink = build_seatbelt_profile_full(
        ws,
        &extra,
        &protected,
        &[PathBuf::from("/tmp/ws/.git")],
        &denied_reads,
        false,
        true,
    );
    assert!(no_unlink.contains("(deny file-write-unlink"));
    assert!(no_unlink.contains("(deny file-write-create"));
    assert!(no_unlink.contains("(deny file-write-data"));
    assert!(no_unlink.contains(r#"(literal "/tmp/ws/.git")"#));
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "macOS Seatbelt cannot nest inside an outer sandbox"]
#[allow(clippy::too_many_lines)]
fn live_seatbelt_enforces_minimal_whitelist_blocks_escapes_and_allows_dev_tools() {
    let ws = tempdir().unwrap();
    let outside = tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();

    // 0. 活体健康探测在非嵌套环境下必须返回 Ready
    assert!(matches!(
        probe_seatbelt_health(ws.path()),
        SeatbeltHealth::Ready { .. }
    ));

    let sb = SeatbeltSandbox::new(
        ws.path(),
        SeatbeltConfig {
            extra_writable_paths: vec![],
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // 1. 正常命令与工作区内写入放行，工作区外写入被拒
    let out = rt
        .block_on(sb.exec(
            CommandSpec {
                program: "/bin/sh".to_owned(),
                args: vec![
                    "-c".to_owned(),
                    "echo hi && ls >/dev/null && touch inside.txt && touch \"$1/blocked.txt\""
                        .to_owned(),
                    "sh".to_owned(),
                    outside.path().display().to_string(),
                ],
                cwd: ws.path().to_path_buf(),
                env: std::collections::BTreeMap::new(),
                timeout: std::time::Duration::from_secs(5),
                allow_network: false,
                bypass_sandbox: false,
                sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
            },
            CancellationToken::new(),
        ))
        .unwrap();
    assert!(out.stdout.contains("hi"), "stdout: {}", out.stdout);
    assert!(ws.path().join("inside.txt").exists(), "{}", out.stderr);
    assert!(!outside.path().join("blocked.txt").exists());
    assert_ne!(out.exit_code, Some(0));

    // 2. APFS 大小写变体 `.GIT/HOOKS` 写入被拒
    let git_case = rt
        .block_on(sb.exec(
            CommandSpec {
                program: "/bin/sh".to_owned(),
                args: vec!["-c".to_owned(), "touch .GIT/HOOKS/pwn".to_owned()],
                cwd: ws.path().to_path_buf(),
                env: std::collections::BTreeMap::new(),
                timeout: std::time::Duration::from_secs(5),
                allow_network: false,
                bypass_sandbox: false,
                sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
            },
            CancellationToken::new(),
        ))
        .unwrap();
    assert_ne!(git_case.exit_code, Some(0));
    assert!(!ws.path().join(".git/hooks/pwn").exists());

    // 3. `defaults write`、`pbpaste`、`osascript` 全部被 (deny default) 拦截
    for blocked_cmd in [
        "defaults write com.medal.sandbox.test key val",
        "pbpaste",
        "osascript -e 'tell application \"Finder\" to count of windows'",
    ] {
        let res = rt
            .block_on(sb.exec(
                CommandSpec {
                    program: "/bin/sh".to_owned(),
                    args: vec!["-c".to_owned(), blocked_cmd.to_owned()],
                    cwd: ws.path().to_path_buf(),
                    env: std::collections::BTreeMap::new(),
                    timeout: std::time::Duration::from_secs(5),
                    allow_network: false,
                    bypass_sandbox: false,
                    sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
                },
                CancellationToken::new(),
            ))
            .unwrap();
        assert_ne!(
            res.exit_code,
            Some(0),
            "expected Seatbelt to block `{blocked_cmd}`, got exit 0 (stdout={:?}, stderr={:?})",
            res.stdout,
            res.stderr
        );
    }

    // 4. `read_only_workspace: true` 在 OS 层阻止工作区写入
    let ro_sb = SeatbeltSandbox::new(
        ws.path(),
        SeatbeltConfig {
            read_only_workspace: true,
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();
    let ro_res = rt
        .block_on(ro_sb.exec(
            CommandSpec {
                program: "/bin/sh".to_owned(),
                args: vec!["-c".to_owned(), "touch ro_fail.txt".to_owned()],
                cwd: ws.path().to_path_buf(),
                env: std::collections::BTreeMap::new(),
                timeout: std::time::Duration::from_secs(5),
                allow_network: false,
                bypass_sandbox: false,
                sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
            },
            CancellationToken::new(),
        ))
        .unwrap();
    assert_ne!(ro_res.exit_code, Some(0));
    assert!(!ws.path().join("ro_fail.txt").exists());

    // 5. `/dev/stderr` 写入与离线 `socket.socketpair()` 放行（确保 dev tools / Python asyncio 可用）
    let dev_stderr = rt
        .block_on(sb.exec(
            CommandSpec {
                program: "/bin/sh".to_owned(),
                args: vec![
                    "-c".to_owned(),
                    "echo err >&2 && echo ok >/dev/stderr".to_owned(),
                ],
                cwd: ws.path().to_path_buf(),
                env: std::collections::BTreeMap::new(),
                timeout: std::time::Duration::from_secs(5),
                allow_network: false,
                bypass_sandbox: false,
                sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
            },
            CancellationToken::new(),
        ))
        .unwrap();
    assert_eq!(
        dev_stderr.exit_code,
        Some(0),
        "expected /dev/stderr redirect to succeed, stderr={:?}",
        dev_stderr.stderr
    );
    assert!(dev_stderr.stderr.contains("err"));
    assert!(dev_stderr.stderr.contains("ok"));

    let sockpair = rt
        .block_on(sb.exec(
            CommandSpec {
                program: "python3".to_owned(),
                args: vec![
                    "-c".to_owned(),
                    "import socket; a, b = socket.socketpair(); a.sendall(b'ping'); assert b.recv(4) == b'ping'".to_owned(),
                ],
                cwd: ws.path().to_path_buf(),
                env: std::collections::BTreeMap::new(),
                timeout: std::time::Duration::from_secs(5),
                allow_network: false,
                bypass_sandbox: false,
                sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
            },
            CancellationToken::new(),
        ))
        .unwrap();
    assert_eq!(
        sockpair.exit_code,
        Some(0),
        "expected offline AF_UNIX socketpair to succeed, stderr={:?}",
        sockpair.stderr
    );

    // 6. APFS 大小写变体拒读（`denied_read_paths` 大小写绕过如 `.SSH/id_rsa`）必须被拦截
    let secret_dir = outside.path().join(".ssh");
    std::fs::create_dir_all(&secret_dir).unwrap();
    std::fs::write(secret_dir.join("id_rsa"), "PRIVATE-KEY-DATA").unwrap();
    let secret_sb = SeatbeltSandbox::new(
        ws.path(),
        SeatbeltConfig {
            extra_writable_paths: vec![],
            denied_read_paths: vec![secret_dir],
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();
    let upper_secret_path = outside.path().join(".SSH/ID_RSA");
    let case_read = rt
        .block_on(secret_sb.exec(
            CommandSpec {
                program: "/bin/sh".to_owned(),
                args: vec![
                    "-c".to_owned(),
                    "cat \"$1\"".to_owned(),
                    "sh".to_owned(),
                    upper_secret_path.display().to_string(),
                ],
                cwd: ws.path().to_path_buf(),
                env: std::collections::BTreeMap::new(),
                timeout: std::time::Duration::from_secs(5),
                allow_network: false,
                bypass_sandbox: false,
                sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
            },
            CancellationToken::new(),
        ))
        .unwrap();
    assert_ne!(
        case_read.exit_code,
        Some(0),
        "expected APFS case-variant secret read to be blocked, stdout={:?}",
        case_read.stdout
    );
    assert!(!case_read.stdout.contains("PRIVATE-KEY-DATA"));

    // 7. 即使 `allow_network: true`，连接宿主机 Unix Domain Socket 也必须被拦截
    let sock_path = outside.path().join("host-agent.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
    for allow_net in [false, true] {
        let unix_connect = rt
            .block_on(sb.exec(
                CommandSpec {
                    program: "python3".to_owned(),
                    args: vec![
                        "-c".to_owned(),
                        "import socket, sys; s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.connect(sys.argv[1])".to_owned(),
                        sock_path.display().to_string(),
                    ],
                    cwd: ws.path().to_path_buf(),
                    env: std::collections::BTreeMap::new(),
                    timeout: std::time::Duration::from_secs(5),
                    allow_network: allow_net,
                    bypass_sandbox: false,
                    sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
                },
                CancellationToken::new(),
            ))
            .unwrap();
        assert_ne!(
            unix_connect.exit_code,
            Some(0),
            "expected host Unix socket connect to be blocked when allow_network={allow_net}, stderr={:?}",
            unix_connect.stderr
        );
    }
}

#[test]
fn seatbelt_profile_supports_allow_read_paths_and_allow_unix_sockets_and_blocks_in_read_only() {
    let ws = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let secret_dir = outside.path().join("secrets");
    let allowed_file = secret_dir.join("config.json");
    let sock_path = outside.path().join("docker.sock");
    std::fs::create_dir_all(&secret_dir).unwrap();
    std::fs::write(&allowed_file, b"{}").unwrap();

    let cfg = SeatbeltConfig {
        denied_read_paths: vec![secret_dir.clone()],
        allow_read_paths: vec![allowed_file.clone()],
        allow_unix_sockets: vec![sock_path.clone()],
        deny_default_secret_reads: false,
        ..SeatbeltConfig::default()
    };
    let sb = SeatbeltSandbox::new(ws.path(), cfg).unwrap();
    assert!(sb.is_os_sandboxed());
    let profile = try_build_seatbelt_profile_with_overrides(
        sb.guard.canonical_root(),
        &sb.config.extra_writable_paths,
        &sb.config.protected_read_only_subpaths,
        &sb.config.protected_no_unlink_paths,
        &sb.config.denied_read_paths,
        &sb.config.allow_read_paths,
        &sb.config.allow_unix_sockets,
        false,
        false,
        false,
    )
    .unwrap();

    let canon_allowed = std::fs::canonicalize(&allowed_file).unwrap();
    let canon_sock_dir = std::fs::canonicalize(outside.path()).unwrap();
    let expected_sock = canon_sock_dir.join("docker.sock");
    let deny_idx = profile.find("(deny file-read*").unwrap();
    let allow_read_rule = format!(
        "(allow file-read*\n    (subpath \"{}\")",
        canon_allowed.display()
    );
    let allow_read_idx = profile
        .find(&allow_read_rule)
        .expect("expected post-deny allow file-read* override");
    assert!(allow_read_idx > deny_idx);
    assert!(
        profile.contains(&format!("(literal \"{}\")", expected_sock.display())),
        "expected allowed unix socket literal in profile:\n{profile}"
    );

    // 敏感拒读目录内的软链接在 allow_read_paths 中同时放行未解引用路径与目标路径
    #[cfg(unix)]
    {
        let target_cfg = outside.path().join("dotfiles-ssh-config");
        std::fs::write(&target_cfg, b"Host *\n").unwrap();
        let link_cfg = secret_dir.join("ssh-config-link");
        std::os::unix::fs::symlink(&target_cfg, &link_cfg).unwrap();

        let sym_sb = SeatbeltSandbox::new(
            ws.path(),
            SeatbeltConfig {
                denied_read_paths: vec![secret_dir.clone()],
                allow_read_paths: vec![link_cfg.clone()],
                deny_default_secret_reads: false,
                ..SeatbeltConfig::default()
            },
        )
        .unwrap();
        assert!(
            sym_sb
                .config
                .allow_read_paths
                .iter()
                .any(|p| p.ends_with("ssh-config-link")),
            "expected unfollowed symlink in allow_read_paths: {:?}",
            sym_sb.config.allow_read_paths
        );
        assert!(
            sym_sb
                .config
                .allow_read_paths
                .iter()
                .any(|p| p.ends_with("dotfiles-ssh-config")),
            "expected symlink target in allow_read_paths: {:?}",
            sym_sb.config.allow_read_paths
        );
    }

    // read_only_workspace 必须忽略 allow_unix_sockets，防止借宿主守护进程绕过只读边界
    let ro_sb = SeatbeltSandbox::new(
        ws.path(),
        SeatbeltConfig {
            read_only_workspace: true,
            allow_unix_sockets: vec![sock_path],
            deny_default_secret_reads: false,
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();
    assert_eq!(ro_sb.config.allow_unix_sockets, Vec::<PathBuf>::new());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn seatbelt_read_only_workspace_rejects_bypass_sandbox() {
    let ws = tempdir().unwrap();
    let ro_sb = SeatbeltSandbox::new(
        ws.path(),
        SeatbeltConfig {
            read_only_workspace: true,
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();
    let err = ro_sb
        .exec(
            CommandSpec {
                program: "/bin/sh".to_owned(),
                args: vec!["-c".to_owned(), "true".to_owned()],
                cwd: ws.path().to_path_buf(),
                env: std::collections::BTreeMap::new(),
                timeout: std::time::Duration::from_secs(5),
                allow_network: true,
                bypass_sandbox: true,
                sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, SandboxError::ExecutionFailed { .. }),
        "{err:?}"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn seatbelt_profile_spec_uses_d_params_locks_single_proxy_port_and_protects_medal_control_paths() {
    let ws = tempdir().unwrap();
    let outside = tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();
    std::fs::create_dir_all(ws.path().join(".medal/skills")).unwrap();
    std::fs::write(ws.path().join(".medal.toml"), "sandbox = true\n").unwrap();

    let sb = SeatbeltSandbox::new(
        ws.path(),
        SeatbeltConfig {
            allow_loopback: false,
            deny_default_secret_reads: false,
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();

    // 默认受保护路径涵盖 `.git`、`.medal`、`.medal.toml`
    let canon_ws = sb.guard.canonical_root();
    assert!(
        sb.config
            .protected_read_only_subpaths
            .contains(&canon_ws.join(".git"))
    );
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

    // 1. 启用单端口代理（local_proxy_port）时仅放行精确回环端口出站，不放行 localhost:* 或 bind/inbound
    let extra_dir = outside.path().join("extra_out");
    std::fs::create_dir_all(&extra_dir).unwrap();
    let spec = CommandSpec {
        program: "/bin/sh".to_owned(),
        args: vec!["-c".to_owned(), "true".to_owned()],
        cwd: canon_ws.to_path_buf(),
        env: std::collections::BTreeMap::new(),
        timeout: std::time::Duration::from_secs(5),
        allow_network: false,
        bypass_sandbox: false,
        sandbox_overrides: medal_core::CommandSandboxOverrides {
            extra_writable_paths: vec![extra_dir.clone()],
            allow_read_paths: Vec::new(),
            allow_unix_sockets: Vec::new(),
            allow_git_write: true,
            local_proxy_port: Some(45_678),
        },
    };
    let profile_spec = sb.build_effective_profile_spec(&spec, false).unwrap();
    assert!(
        profile_spec
            .profile
            .contains("(subpath (param \"WS_ROOT\"))")
    );
    assert!(
        profile_spec
            .params
            .iter()
            .any(|(k, v)| k == "WS_ROOT" && v == &canon_ws.display().to_string())
    );
    assert!(
        profile_spec
            .profile
            .contains("(allow network-outbound (remote ip \"localhost:45678\"))")
    );
    assert!(!profile_spec.profile.contains("localhost:*"));
    assert!(!profile_spec.profile.contains("(allow network-bind"));
    assert!(!profile_spec.profile.contains("(allow network-inbound"));
    // `.medal` 与 `.medal.toml` 具备 APFS 大小写不敏感写保护正则，且单次 allow_git_write 仍锁死 `.git/hooks`
    assert!(
        profile_spec
            .profile
            .contains(r"\\.[Mm][Ee][Dd][Aa][Ll]($|/)")
    );
    assert!(
        profile_spec
            .profile
            .contains(r"\\.[Mm][Ee][Dd][Aa][Ll]\\.[Tt][Oo][Mm][Ll]($|/)")
    );
    assert!(
        profile_spec
            .profile
            .contains(r"\\.[Gg][Ii][Tt]/[Hh][Oo][Oo][Kk][Ss]($|/)")
    );

    // 2. 只读工作区拒绝任何单次用户覆盖
    let ro_sb = SeatbeltSandbox::new(
        ws.path(),
        SeatbeltConfig {
            read_only_workspace: true,
            deny_default_secret_reads: false,
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();
    assert!(ro_sb.build_effective_profile_spec(&spec, false).is_err());

    // 3. 拒绝不安全的单次覆盖路径（如 `/`）
    let unsafe_spec = CommandSpec {
        sandbox_overrides: medal_core::CommandSandboxOverrides {
            extra_writable_paths: vec![PathBuf::from("/")],
            ..medal_core::CommandSandboxOverrides::default()
        },
        ..spec
    };
    assert!(
        sb.build_effective_profile_spec(&unsafe_spec, false)
            .is_err()
    );
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "macOS Seatbelt cannot nest inside an outer sandbox"]
#[allow(clippy::too_many_lines)]
fn live_seatbelt_locks_single_proxy_port_and_protects_medal_config() {
    let ws = tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".medal/skills")).unwrap();
    std::fs::write(ws.path().join(".medal.toml"), "sandbox = true\n").unwrap();

    let allowed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let blocked_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let allowed_port = allowed_listener.local_addr().unwrap().port();
    let blocked_port = blocked_listener.local_addr().unwrap().port();

    let sb = SeatbeltSandbox::new(
        ws.path(),
        SeatbeltConfig {
            allow_loopback: false,
            extra_writable_paths: Vec::new(),
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // 1. 允许连向精确代理端口，拒绝连向同机其他回环端口
    let py_check = "import socket, sys; s = socket.create_connection(('127.0.0.1', int(sys.argv[1])), timeout=2); s.close()";
    let ok_res = rt
        .block_on(sb.exec(
            CommandSpec {
                program: "python3".to_owned(),
                args: vec![
                    "-c".to_owned(),
                    py_check.to_owned(),
                    allowed_port.to_string(),
                ],
                cwd: ws.path().to_path_buf(),
                env: std::collections::BTreeMap::new(),
                timeout: std::time::Duration::from_secs(5),
                allow_network: false,
                bypass_sandbox: false,
                sandbox_overrides: medal_core::CommandSandboxOverrides {
                    local_proxy_port: Some(allowed_port),
                    ..medal_core::CommandSandboxOverrides::default()
                },
            },
            CancellationToken::new(),
        ))
        .unwrap();
    assert_eq!(
        ok_res.exit_code,
        Some(0),
        "expected connection to exact proxy port to succeed, stderr={:?}",
        ok_res.stderr
    );

    let blocked_res = rt
        .block_on(sb.exec(
            CommandSpec {
                program: "python3".to_owned(),
                args: vec![
                    "-c".to_owned(),
                    py_check.to_owned(),
                    blocked_port.to_string(),
                ],
                cwd: ws.path().to_path_buf(),
                env: std::collections::BTreeMap::new(),
                timeout: std::time::Duration::from_secs(5),
                allow_network: false,
                bypass_sandbox: false,
                sandbox_overrides: medal_core::CommandSandboxOverrides {
                    local_proxy_port: Some(allowed_port),
                    ..medal_core::CommandSandboxOverrides::default()
                },
            },
            CancellationToken::new(),
        ))
        .unwrap();
    assert_ne!(
        blocked_res.exit_code,
        Some(0),
        "expected connection to non-proxy loopback port to be blocked"
    );

    // 2. `.medal` 与 `.medal.toml`（含 APFS 大小写变体 `.MEDAL.TOML`）均不可写入
    for cmd in [
        "echo pwn >> .medal.toml",
        "echo pwn >> .MEDAL.TOML",
        "touch .medal/skills/pwn.md",
    ] {
        let res = rt
            .block_on(sb.exec(
                CommandSpec {
                    program: "/bin/sh".to_owned(),
                    args: vec!["-c".to_owned(), cmd.to_owned()],
                    cwd: ws.path().to_path_buf(),
                    env: std::collections::BTreeMap::new(),
                    timeout: std::time::Duration::from_secs(5),
                    allow_network: false,
                    bypass_sandbox: false,
                    sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
                },
                CancellationToken::new(),
            ))
            .unwrap();
        assert_ne!(
            res.exit_code,
            Some(0),
            "expected `{cmd}` to be blocked by Seatbelt"
        );
    }
    assert_eq!(
        std::fs::read_to_string(ws.path().join(".medal.toml")).unwrap(),
        "sandbox = true\n"
    );
    assert!(!ws.path().join(".medal/skills/pwn.md").exists());
}

#[test]
fn explicit_denied_read_paths_protect_custom_session_dir_even_under_tmp_or_workspace() {
    let root = tempfile::tempdir().unwrap();
    let ws = root.path().join("ws");
    let ws_sessions = ws.join("sessions");
    let tmp_sessions = root.path().join("custom-sessions");
    std::fs::create_dir_all(&ws_sessions).unwrap();
    std::fs::create_dir_all(&tmp_sessions).unwrap();

    let sb = SeatbeltSandbox::new(
        &ws,
        SeatbeltConfig {
            denied_read_paths: vec![ws_sessions.clone(), tmp_sessions.clone()],
            deny_default_secret_reads: false,
            ..SeatbeltConfig::default()
        },
    )
    .unwrap();
    let canon_ws_sessions = std::fs::canonicalize(&ws_sessions).unwrap();
    let canon_tmp_sessions = std::fs::canonicalize(&tmp_sessions).unwrap();
    assert!(sb.config().denied_read_paths.contains(&canon_ws_sessions));
    assert!(sb.config().denied_read_paths.contains(&canon_tmp_sessions));

    let profile = try_build_seatbelt_profile(
        sb.guard.canonical_root(),
        &sb.config().extra_writable_paths,
        &sb.config().protected_read_only_subpaths,
        &sb.config().protected_no_unlink_paths,
        &sb.config().denied_read_paths,
        false,
        false,
        false,
    )
    .unwrap();
    assert!(profile.contains(&canon_ws_sessions.display().to_string()));
    assert!(profile.contains(&canon_tmp_sessions.display().to_string()));
}
