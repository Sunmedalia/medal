use std::path::{Path, PathBuf};

use super::*;

#[test]
fn env_policy_scrubs_secrets_respects_pass_through_and_explicit_env() {
    let policy = SandboxEnvPolicy {
        scrub_secrets: true,
        pass_through: vec!["GITHUB_TOKEN".to_owned()],
        extra_scrub: vec!["MY_GATEWAY_CRED".to_owned()],
    };
    let mut explicit = BTreeMap::new();
    explicit.insert("OPENAI_API_KEY".to_owned(), "scoped-test".to_owned());

    let removed = collect_scrubbed_env_keys_from_iter(
        [
            "PATH",
            "HOME",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GITHUB_TOKEN",
            "CUSTOM_PROVIDER_API_KEY",
            "STRIPE_SECRET_KEY",
            "MY_GATEWAY_CRED",
            "CARGO_TARGET_DIR",
            "SSH_AUTH_SOCK",
            "GPG_AGENT_INFO",
            "DATABASE_URL",
            "CARGO_REGISTRIES_INTERNAL_TOKEN",
            "DB_PASSWORD",
            "RSA_PRIVATE_KEY",
        ],
        &policy,
        &explicit,
    );
    assert_eq!(
        removed,
        vec![
            "ANTHROPIC_API_KEY".to_owned(),
            "CARGO_REGISTRIES_INTERNAL_TOKEN".to_owned(),
            "CUSTOM_PROVIDER_API_KEY".to_owned(),
            "DATABASE_URL".to_owned(),
            "DB_PASSWORD".to_owned(),
            "GPG_AGENT_INFO".to_owned(),
            "MY_GATEWAY_CRED".to_owned(),
            "RSA_PRIVATE_KEY".to_owned(),
            "SSH_AUTH_SOCK".to_owned(),
            "STRIPE_SECRET_KEY".to_owned(),
        ]
    );

    let disabled = SandboxEnvPolicy::disabled();
    let none_removed = collect_scrubbed_env_keys_from_iter(
        [
            "ANTHROPIC_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "SSH_AUTH_SOCK",
        ],
        &disabled,
        &BTreeMap::new(),
    );
    assert_eq!(none_removed, [] as [String; 0]);
}

#[test]
fn offline_proxy_scrubbing_cannot_be_bypassed_by_pass_through() {
    let policy = SandboxEnvPolicy {
        scrub_secrets: true,
        pass_through: vec![
            "HTTP_PROXY".to_owned(),
            "SOCKS_PROXY".to_owned(),
            "ALL_PROXY".to_owned(),
            "GITHUB_TOKEN".to_owned(),
        ],
        extra_scrub: Vec::new(),
    };
    let removed_offline = collect_scrubbed_env_keys_from_iter_for_network(
        [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "SOCKS_PROXY",
            "ALL_PROXY",
            "GITHUB_TOKEN",
            "PATH",
        ],
        &policy,
        &BTreeMap::new(),
        false,
    );
    assert_eq!(
        removed_offline,
        vec![
            "ALL_PROXY".to_owned(),
            "HTTPS_PROXY".to_owned(),
            "HTTP_PROXY".to_owned(),
            "SOCKS_PROXY".to_owned(),
        ]
    );

    // 显式单次命令注入仍可显式覆写
    let mut explicit = BTreeMap::new();
    explicit.insert("HTTP_PROXY".to_owned(), "http://127.0.0.1:8080".to_owned());
    assert!(!should_scrub_env_var_for_network(
        "HTTP_PROXY",
        &policy,
        &explicit,
        false
    ));
}

#[test]
fn denied_read_paths_cover_credentials_and_skip_workspace_overlap() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let denied = default_denied_read_paths_for_home(&home, &ws);
    let canon_home = std::fs::canonicalize(&home).unwrap();
    for expected in [
        ".ssh",
        ".aws",
        ".medal/auth.json",
        ".medal/sessions",
        ".medal/logs",
        "Library/Keychains",
        ".config/gcloud",
        ".azure",
        ".git-credentials",
        ".pgpass",
        ".zsh_history",
        ".bash_history",
        ".claude",
        ".codex",
        ".cargo/credentials.toml",
    ] {
        assert!(
            denied.contains(&canon_home.join(expected)),
            "missing denied read path: {expected}"
        );
    }

    // 若工作区恰好就是 HOME（常见隔离测试场景），不得阻断工作区内部路径
    let overlap = default_denied_read_paths_for_home(&home, &home);
    assert_eq!(overlap, [] as [PathBuf; 0]);
}

#[test]
fn protected_git_subpaths_toggles_between_whole_git_and_hooks_config_only() {
    assert_eq!(protected_git_subpaths(false), vec![PathBuf::from(".git")]);
    assert_eq!(
        protected_git_subpaths(true),
        vec![
            PathBuf::from(".git/hooks"),
            PathBuf::from(".git/config"),
            PathBuf::from(".git/config.worktree"),
            PathBuf::from(".git/info"),
        ]
    );
}

#[test]
fn env_scrubbing_and_denied_reads_cover_expanded_credentials_and_auth_backups() {
    let removed = collect_scrubbed_env_keys_from_iter(
        [
            "GOOGLE_APPLICATION_CREDENTIALS",
            "PGPASSWORD",
            "MYSQL_PWD",
            "NPM_CONFIG__AUTHTOKEN",
            "REDIS_URL",
            "POSTGRES_URL",
            "JWT_SECRET",
            "CLOUD_ACCESS_KEY",
            "SAFE_ENV",
        ],
        &SandboxEnvPolicy::default(),
        &BTreeMap::new(),
    );
    assert_eq!(
        removed,
        vec![
            "CLOUD_ACCESS_KEY".to_owned(),
            "GOOGLE_APPLICATION_CREDENTIALS".to_owned(),
            "JWT_SECRET".to_owned(),
            "MYSQL_PWD".to_owned(),
            "NPM_CONFIG__AUTHTOKEN".to_owned(),
            "PGPASSWORD".to_owned(),
            "POSTGRES_URL".to_owned(),
            "REDIS_URL".to_owned(),
        ]
    );

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(home.join(".medal")).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(home.join(".medal/auth.json.bak.1"), "old-secret").unwrap();
    std::fs::write(home.join(".medal/auth.json.bak.2026"), "older-secret").unwrap();

    let denied = default_denied_read_paths_for_home(&home, &ws);
    let canon_home = std::fs::canonicalize(&home).unwrap();
    for expected in [
        ".medal/trusted_projects.json",
        ".medal/auth.json.bak",
        ".medal/auth.json.bak.1",
        ".medal/auth.json.bak.2026",
    ] {
        assert!(
            denied.contains(&canon_home.join(expected)),
            "missing denied credential path: {expected}"
        );
    }
}

#[test]
fn git_config_enables_worktree_config_detects_extension_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let git_dir = tmp.path().join(".git");
    std::fs::create_dir_all(&git_dir).unwrap();

    std::fs::write(git_dir.join("config"), "[core]\n\tbare = false\n").unwrap();
    assert!(!git_config_enables_worktree_config(&git_dir));

    std::fs::write(
        git_dir.join("config"),
        "[core]\n\tbare = false\n[extensions]\n\tworktreeConfig = true\n",
    )
    .unwrap();
    assert!(git_config_enables_worktree_config(&git_dir));

    std::fs::write(
        git_dir.join("config"),
        "[extensions]\n\tworktreeConfig = false\n",
    )
    .unwrap();
    assert!(!git_config_enables_worktree_config(&git_dir));
}

#[test]
fn resolve_git_worktree_info_parses_gitdir_and_commondir() {
    let tmp = tempfile::tempdir().unwrap();
    let main_git = tmp.path().join("main_repo/.git");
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

    let info = resolve_git_worktree_info(&wt_ws).unwrap();
    assert_eq!(
        info.dot_git_file,
        std::fs::canonicalize(wt_ws.join(".git")).unwrap()
    );
    assert_eq!(info.gitdir, std::fs::canonicalize(&wt_gitdir).unwrap());
    assert_eq!(
        info.commondir,
        Some(std::fs::canonicalize(&main_git).unwrap())
    );
}

#[test]
fn build_scrubbed_env_removes_secrets_and_merges_explicit_env() {
    let inherited = vec![
        (OsString::from("PATH"), OsString::from("/usr/bin")),
        (
            OsString::from("ANTHROPIC_API_KEY"),
            OsString::from("sk-secret"),
        ),
        (
            OsString::from("SOCKS_PROXY"),
            OsString::from("socks5://127.0.0.1:1080"),
        ),
        (OsString::from("MY_TOKEN"), OsString::from("tok-123")),
    ];
    let mut explicit = BTreeMap::new();
    explicit.insert("EXPLICIT".to_owned(), "val".to_owned());

    let result =
        build_scrubbed_env_from_iter(inherited, &SandboxEnvPolicy::default(), &explicit, false);
    assert_eq!(
        result,
        vec![
            (OsString::from("PATH"), OsString::from("/usr/bin")),
            (OsString::from("EXPLICIT"), OsString::from("val")),
        ]
    );
}

#[test]
fn env_policy_handles_lowercase_secrets_extra_scrub_and_proxy_stripping() {
    // 大小写不敏感匹配内置密钥变量
    let removed = collect_scrubbed_env_keys_from_iter(
        ["anthropic_api_key", "OpenAI_Api_Key", "PATH"],
        &SandboxEnvPolicy::default(),
        &BTreeMap::new(),
    );
    assert_eq!(
        removed,
        vec!["OpenAI_Api_Key".to_owned(), "anthropic_api_key".to_owned()]
    );

    // scrub_secrets = false 时仍尊重显式 extra_scrub
    let custom = SandboxEnvPolicy {
        scrub_secrets: false,
        pass_through: Vec::new(),
        extra_scrub: vec!["MY_PROVIDER_TOKEN".to_owned()],
    };
    let extra_only = collect_scrubbed_env_keys_from_iter(
        [
            "ANTHROPIC_API_KEY",
            "MY_PROVIDER_TOKEN",
            "my_provider_token",
        ],
        &custom,
        &BTreeMap::new(),
    );
    assert_eq!(
        extra_only,
        vec![
            "MY_PROVIDER_TOKEN".to_owned(),
            "my_provider_token".to_owned(),
        ]
    );

    // allow_network = false 时自动剥离代理环境变量，allow_network = true 时保留
    let stripped_no_net = collect_scrubbed_env_keys_from_iter_for_network(
        [
            "HTTP_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "SOCKS_PROXY",
            "NO_PROXY",
            "PATH",
        ],
        &SandboxEnvPolicy::default(),
        &BTreeMap::new(),
        false,
    );
    assert_eq!(
        stripped_no_net,
        vec![
            "ALL_PROXY".to_owned(),
            "HTTP_PROXY".to_owned(),
            "NO_PROXY".to_owned(),
            "SOCKS_PROXY".to_owned(),
            "https_proxy".to_owned(),
        ]
    );
    let kept_with_net = collect_scrubbed_env_keys_from_iter_for_network(
        ["HTTP_PROXY", "https_proxy", "SOCKS_PROXY", "PATH"],
        &SandboxEnvPolicy::default(),
        &BTreeMap::new(),
        true,
    );
    assert_eq!(kept_with_net, [] as [String; 0]);

    // normalize_extra_writable_path 拒绝 `/` 和 `~` 并解析相对路径
    let ws = tempfile::tempdir().unwrap();
    assert_eq!(
        normalize_extra_writable_path(Path::new("/"), ws.path()),
        None
    );
    assert_eq!(
        normalize_extra_writable_path(Path::new("~"), ws.path()),
        None
    );
    let rel = normalize_extra_writable_path(Path::new("build/cache"), ws.path()).unwrap();
    assert!(rel.ends_with("build/cache"));
}

#[test]
fn bypass_env_scrubs_llm_keys_while_preserving_host_credentials_and_proxies() {
    let inherited = vec![
        (OsString::from("PATH"), OsString::from("/usr/bin")),
        (
            OsString::from("ANTHROPIC_API_KEY"),
            OsString::from("sk-ant-secret"),
        ),
        (
            OsString::from("OPENAI_API_KEY"),
            OsString::from("sk-openai-secret"),
        ),
        (
            OsString::from("MEDAL_API_KEY"),
            OsString::from("sk-medal-secret"),
        ),
        (
            OsString::from("CUSTOM_LLM_KEY"),
            OsString::from("sk-custom-secret"),
        ),
        (
            OsString::from("SSH_AUTH_SOCK"),
            OsString::from("/tmp/ssh-agent.sock"),
        ),
        (
            OsString::from("DOCKER_PASSWORD"),
            OsString::from("docker-pass"),
        ),
        (OsString::from("GH_TOKEN"), OsString::from("ghp_123456")),
        (
            OsString::from("HTTP_PROXY"),
            OsString::from("http://127.0.0.1:7890"),
        ),
    ];
    let policy = SandboxEnvPolicy {
        scrub_secrets: true,
        pass_through: Vec::new(),
        extra_scrub: vec!["CUSTOM_LLM_KEY".to_owned()],
    };
    let out = build_bypass_env_from_iter(inherited, &policy, &BTreeMap::new());
    let keys: Vec<String> = out
        .iter()
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    assert!(keys.contains(&"PATH".to_owned()));
    assert!(keys.contains(&"SSH_AUTH_SOCK".to_owned()));
    assert!(keys.contains(&"DOCKER_PASSWORD".to_owned()));
    assert!(keys.contains(&"GH_TOKEN".to_owned()));
    assert!(keys.contains(&"HTTP_PROXY".to_owned()));
    assert!(!keys.contains(&"ANTHROPIC_API_KEY".to_owned()));
    assert!(!keys.contains(&"OPENAI_API_KEY".to_owned()));
    assert!(!keys.contains(&"MEDAL_API_KEY".to_owned()));
    assert!(!keys.contains(&"CUSTOM_LLM_KEY".to_owned()));
}

#[test]
fn expand_host_socket_paths_rejects_root_and_home_and_expands_symlinks() {
    let ws = tempfile::tempdir().unwrap();
    assert_eq!(
        expand_host_socket_paths(Path::new("/"), ws.path()),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        expand_host_socket_paths(Path::new("~"), ws.path()),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        expand_allow_read_paths(Path::new("/"), ws.path()),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        expand_allow_read_paths(Path::new("~"), ws.path()),
        Vec::<PathBuf>::new()
    );

    // 必须同时拒绝 $HOME 的祖先目录（如 /Users、/home），防止一次清空全部 $HOME 凭据拒读规则
    if let Some(home) = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        && let Some(ancestor) = home.parent()
    {
        assert!(
            normalize_extra_writable_path(ancestor, ws.path()).is_none(),
            "ancestor of $HOME must be rejected: {}",
            ancestor.display()
        );
        assert!(
            expand_allow_read_paths(ancestor, ws.path()).is_empty(),
            "ancestor of $HOME must be rejected for allow_read: {}",
            ancestor.display()
        );
        assert!(
            expand_host_socket_paths(ancestor, ws.path()).is_empty(),
            "ancestor of $HOME must be rejected for allow_socket: {}",
            ancestor.display()
        );
    }

    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real-docker.sock");
        std::fs::write(&target, b"").unwrap();
        let link = dir.path().join("docker.sock");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let expanded = expand_host_socket_paths(&link, ws.path());
        assert_eq!(expanded.len(), 2, "expected link + target: {expanded:?}");
        assert!(expanded.iter().any(|p| p.ends_with("docker.sock")));
        assert!(expanded.iter().any(|p| p.ends_with("real-docker.sock")));

        let allow_reads = expand_allow_read_paths(&link, ws.path());
        assert_eq!(
            allow_reads.len(),
            2,
            "expected link + target: {allow_reads:?}"
        );
        assert!(allow_reads.iter().any(|p| p.ends_with("docker.sock")));
        assert!(allow_reads.iter().any(|p| p.ends_with("real-docker.sock")));

        // 指向 `/` 的符号链接必须整条拒绝，绝不保留未解引用路径
        let evil_link = dir.path().join("root.sock");
        std::os::unix::fs::symlink(Path::new("/"), &evil_link).unwrap();
        assert_eq!(
            expand_host_socket_paths(&evil_link, ws.path()),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            expand_allow_read_paths(&evil_link, ws.path()),
            Vec::<PathBuf>::new()
        );
    }
}
