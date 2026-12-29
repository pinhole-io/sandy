use super::*;
use std::path::PathBuf;

use crate::exec_sandbox::EnvPolicy;

#[test]
fn bwrap_argv_includes_unshare_net_when_requested() {
    let policy = ExecPolicy {
        cwd: PathBuf::from("/tmp"),
        writable_roots: vec![PathBuf::from("/tmp")],
        allow_network: false,
        env: EnvPolicy::default(),
        max_output_bytes: 1024 * 1024,

        env_overrides: Vec::new(),
    };
    let argv = build_bwrap_argv(&policy, "echo hi", true, false).expect("argv");
    assert!(argv.contains(&"--unshare-net".to_string()));
    assert!(argv.contains(&"--die-with-parent".to_string()));
    assert!(!argv.contains(&"--unshare-pid".to_string()));
    assert!(argv.ends_with(&["sh".into(), "-c".into(), "echo hi".into()]));
}

#[test]
fn bwrap_argv_omits_unshare_net_when_not_requested() {
    let policy = ExecPolicy {
        cwd: PathBuf::from("/tmp"),
        writable_roots: vec![PathBuf::from("/tmp")],
        allow_network: true,
        env: EnvPolicy::default(),
        max_output_bytes: 1024 * 1024,

        env_overrides: Vec::new(),
    };
    let argv = build_bwrap_argv(&policy, "curl example.com", false, true).expect("argv");
    assert!(!argv.contains(&"--unshare-net".to_string()));
    assert!(argv.contains(&"--die-with-parent".to_string()));
    assert!(argv.contains(&"--unshare-pid".to_string()));
    assert!(argv.contains(&"--as-pid-1".to_string()));
}

#[test]
fn probe_argv_mounts_every_runtime_path() {
    let argv = build_probe_argv(true, true);
    for path in ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc"] {
        if Path::new(path).exists() {
            assert!(argv.windows(3).any(|window| {
                window[0] == "--ro-bind" && window[1] == path && window[2] == path
            }));
        }
    }
    assert!(argv.contains(&"--unshare-net".to_string()));
    assert!(argv.contains(&"--unshare-pid".to_string()));
    assert!(argv.ends_with(&["sh".into(), "-c".into(), "true".into()]));
}

#[test]
fn uid_map_failure_names_the_apparmor_profile() {
    let message = format_bwrap_unavailable_detail("bwrap: setting up uid map: Permission denied");
    assert!(message.contains("uid map"));
    assert!(message.contains("AppArmor"));
    assert!(message.contains("contrib/apparmor/bwrap"));
}

#[test]
fn other_bwrap_stderr_is_passed_through() {
    assert_eq!(
        format_bwrap_unavailable_detail("bwrap: No permissions to create a new namespace"),
        "bwrap: No permissions to create a new namespace"
    );
}

#[test]
fn empty_detail_says_bwrap_cannot_sandbox() {
    assert_eq!(
        format_bwrap_unavailable_detail(""),
        "bwrap is missing or cannot create a sandbox"
    );
}

#[test]
fn uid_map_reason_needs_an_apparmor_profile() {
    assert!(reason_needs_apparmor(
        "bwrap: setting up uid map: Permission denied. Ubuntu 24.04+"
    ));
    assert!(!reason_needs_apparmor("bwrap not found on PATH"));
}

#[test]
fn bundled_apparmor_profile_grants_userns() {
    let profile = bwrap_apparmor_profile();
    assert!(profile.contains("profile bwrap /usr/bin/bwrap"));
    assert!(profile.contains("userns,"));
}

#[test]
fn extra_gitdir_bind_hides_hooks() {
    let workspace = tempfile::TempDir::new().expect("workspace");
    let gitdir = tempfile::TempDir::new().expect("gitdir");
    std::fs::write(gitdir.path().join("HEAD"), "ref: refs/heads/main").expect("HEAD");
    let policy = ExecPolicy {
        cwd: workspace.path().to_path_buf(),
        writable_roots: vec![workspace.path().to_path_buf(), gitdir.path().to_path_buf()],
        allow_network: false,
        env: EnvPolicy::default(),
        max_output_bytes: 1024 * 1024,

        env_overrides: Vec::new(),
    };
    let argv = build_bwrap_argv(&policy, "true", false, false).expect("argv");
    let gitdir_path = gitdir
        .path()
        .canonicalize()
        .expect("gitdir")
        .display()
        .to_string();
    assert!(argv.windows(3).any(|window| {
        window[0] == "--bind" && window[1] == gitdir_path && window[2] == gitdir_path
    }));
    assert!(argv.contains(&format!("{gitdir_path}/hooks")));
}

#[test]
fn extra_read_root_is_read_only() {
    let workspace = tempfile::TempDir::new().expect("workspace");
    let readable = tempfile::TempDir::new().expect("readable");
    let policy = ExecPolicy {
        cwd: workspace.path().to_path_buf(),
        writable_roots: vec![workspace.path().to_path_buf()],
        allow_network: false,
        env: EnvPolicy::default(),
        max_output_bytes: 1024,

        env_overrides: Vec::new(),
    };
    let argv = build_bwrap_argv_with_read_only_roots(
        &policy,
        &[readable.path().to_path_buf()],
        "true",
        true,
        true,
    )
    .expect("argv");
    let path = readable.path().canonicalize().expect("readable path");
    let path = path.display().to_string();
    assert!(argv
        .windows(3)
        .any(|window| { window[0] == "--ro-bind" && window[1] == path && window[2] == path }));
    assert!(!argv
        .windows(3)
        .any(|window| window[0] == "--bind" && window[1] == path));
}

#[test]
fn extra_read_root_rejects_the_host_root() {
    let workspace = tempfile::TempDir::new().expect("workspace");
    let policy = ExecPolicy {
        cwd: workspace.path().to_path_buf(),
        writable_roots: vec![workspace.path().to_path_buf()],
        allow_network: false,
        env: EnvPolicy::default(),
        max_output_bytes: 1024,

        env_overrides: Vec::new(),
    };
    let error =
        build_bwrap_argv_with_read_only_roots(&policy, &[PathBuf::from("/")], "true", true, true)
            .expect_err("host root must be rejected");
    assert!(matches!(error, SandboxError::InvalidPolicy(_)));
}

#[tokio::test]
async fn strict_workspace_rejects_a_writable_sibling() {
    let workspace = tempfile::TempDir::new().expect("workspace");
    let sibling = tempfile::TempDir::new().expect("sibling");
    let policy = ExecPolicy {
        cwd: workspace.path().to_path_buf(),
        writable_roots: vec![sibling.path().to_path_buf()],
        allow_network: false,
        env: EnvPolicy::default(),
        max_output_bytes: 1024,

        env_overrides: Vec::new(),
    };
    let error = WorkspaceBubblewrapSandbox
        .run_shell(&policy, "touch outside", Duration::from_secs(1))
        .await
        .expect_err("sibling must be rejected");
    assert!(matches!(error, SandboxError::InvalidPolicy(_)));
}

#[test]
fn sandbox_argv_never_mounts_the_host_root() {
    let policy = ExecPolicy {
        cwd: PathBuf::from("/tmp"),
        writable_roots: vec![PathBuf::from("/tmp")],
        allow_network: false,
        env: EnvPolicy::default(),
        max_output_bytes: 1024,

        env_overrides: Vec::new(),
    };
    let argv = build_bwrap_argv(&policy, "true", true, true).expect("argv");
    assert!(!argv
        .windows(3)
        .any(|window| { window[0] == "--ro-bind" && window[1] == "/" && window[2] == "/" }));
}

fn repo_policy(workspace: &Path) -> ExecPolicy {
    ExecPolicy {
        cwd: workspace.to_path_buf(),
        writable_roots: vec![workspace.to_path_buf()],
        allow_network: false,
        env: EnvPolicy::default(),
        max_output_bytes: 1024 * 1024,

        env_overrides: Vec::new(),
    }
}

fn ro_bind_after(argv: &[String], bind: &str, path: &str) -> bool {
    let Some(bound) = argv
        .windows(3)
        .position(|window| window[0] == "--bind" && window[1] == bind)
    else {
        return false;
    };
    argv.windows(3).enumerate().any(|(index, window)| {
        index > bound && window[0] == "--ro-bind" && window[1] == path && window[2] == path
    })
}

#[test]
fn repo_config_and_hooks_are_read_only_after_the_workspace_bind() {
    let workspace = tempfile::TempDir::new().expect("workspace");
    let root = workspace.path().canonicalize().expect("canonical");
    std::fs::create_dir_all(root.join(".git/hooks")).expect("hooks");
    std::fs::write(root.join(".git/config"), "[core]\n").expect("config");
    let argv = build_bwrap_argv(&repo_policy(&root), "true", false, false).expect("argv");
    let bind = root.display().to_string();
    let git = root.join(".git");
    assert!(ro_bind_after(
        &argv,
        &bind,
        &git.join("config").display().to_string()
    ));
    assert!(ro_bind_after(
        &argv,
        &bind,
        &git.join("hooks").display().to_string()
    ));
}

#[test]
fn missing_repo_hooks_and_config_are_created_then_protected() {
    let workspace = tempfile::TempDir::new().expect("workspace");
    let root = workspace.path().canonicalize().expect("canonical");
    std::fs::create_dir(root.join(".git")).expect("git dir");
    let argv = build_bwrap_argv(&repo_policy(&root), "true", false, false).expect("argv");
    assert!(root.join(".git/hooks").is_dir());
    assert!(root.join(".git/config").is_file());
    let bind = root.display().to_string();
    assert!(ro_bind_after(
        &argv,
        &bind,
        &root.join(".git/hooks").display().to_string()
    ));
}

#[test]
fn a_symlinked_repo_hooks_dir_fails_closed() {
    let workspace = tempfile::TempDir::new().expect("workspace");
    let root = workspace.path().canonicalize().expect("canonical");
    std::fs::create_dir_all(root.join("scripts/hooks")).expect("scripts");
    std::fs::create_dir(root.join(".git")).expect("git dir");
    std::os::unix::fs::symlink("../scripts/hooks", root.join(".git/hooks")).expect("symlink");
    let error = build_bwrap_argv(&repo_policy(&root), "true", false, false)
        .expect_err("symlinked hooks must fail closed");
    assert!(matches!(error, SandboxError::InvalidPolicy(_)));
}

#[tokio::test]
async fn a_sandboxed_command_cannot_write_repo_hooks_or_config() {
    if !WorkspaceBubblewrapSandbox.is_available() {
        return;
    }
    let workspace = tempfile::TempDir::new().expect("workspace");
    let root = workspace.path().canonicalize().expect("canonical");
    std::fs::create_dir_all(root.join(".git/hooks")).expect("hooks");
    std::fs::write(root.join(".git/config"), "[core]\n").expect("config");
    let policy = repo_policy(&root);
    let run = |command: &'static str| {
        let policy = policy.clone();
        async move {
            WorkspaceBubblewrapSandbox
                .run_shell(&policy, command, Duration::from_secs(10))
                .await
                .expect("run")
                .exit_code
        }
    };
    assert_ne!(run("printf x > .git/hooks/post-merge").await, Some(0));
    assert_ne!(run("printf x >> .git/config").await, Some(0));
    assert_ne!(run("mv .git/hooks .git/hooks.old").await, Some(0));
    assert_eq!(run("printf ok > note.txt").await, Some(0));
    assert!(!root.join(".git/hooks/post-merge").exists());
    assert_eq!(
        std::fs::read_to_string(root.join(".git/config")).expect("config"),
        "[core]\n"
    );
    assert!(root.join("note.txt").is_file());
}

#[test]
fn a_nested_repo_and_a_submodule_git_dir_are_read_only() {
    let workspace = tempfile::TempDir::new().expect("workspace");
    let root = workspace.path().canonicalize().expect("canonical");
    std::fs::create_dir_all(root.join(".git/modules/lib/hooks")).expect("module");
    std::fs::write(root.join(".git/config"), "[core]\n").expect("config");
    std::fs::create_dir_all(root.join("vendor/lib/.git/hooks")).expect("nested");
    let argv = build_bwrap_argv(&repo_policy(&root), "true", false, false).expect("argv");
    let bind = root.display().to_string();
    for path in [
        root.join(".git/modules/lib/hooks"),
        root.join(".git/modules/lib/config"),
        root.join("vendor/lib/.git/hooks"),
        root.join("vendor/lib/.git/config.worktree"),
    ] {
        assert!(
            ro_bind_after(&argv, &bind, &path.display().to_string()),
            "{}",
            path.display()
        );
    }
}

#[test]
fn too_many_git_directories_fail_closed() {
    let workspace = tempfile::TempDir::new().expect("workspace");
    let root = workspace.path().canonicalize().expect("canonical");
    std::fs::create_dir_all(root.join(".git")).expect("git");
    for index in 0..=32 {
        std::fs::create_dir_all(root.join(format!("repo-{index}/.git"))).expect("nested");
    }
    let error = build_bwrap_argv(&repo_policy(&root), "true", false, false)
        .expect_err("the walk must fail closed");
    assert!(matches!(error, SandboxError::InvalidPolicy(_)));
}
