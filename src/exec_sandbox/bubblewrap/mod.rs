use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use super::command::run_command_with_timeout_and_output;
use super::error::SandboxError;
use super::policy::ExecPolicy;
use super::process::SupervisedProcess;
use super::result::OutputSink;
use super::CommandSandbox;
use super::ExecResult;
use async_trait::async_trait;
use tokio::process::Command;

mod sandbox;

#[cfg(test)]
use sandbox::build_probe_argv;
#[cfg(test)]
pub(super) use sandbox::format_bwrap_unavailable_detail;
pub use sandbox::{bwrap_unavailable_reason, WorkspaceBubblewrapSandbox};
use sandbox::{probe_basic_bwrap, push_runtime_mounts, run_probe};

static UNSHARE_NET_WORKS: OnceLock<AtomicBool> = OnceLock::new();
static BASIC_BWRAP_PROBE: Mutex<Option<BwrapProbe>> = Mutex::new(None);

#[derive(Clone)]
struct BwrapProbe {
    ok: bool,
    detail: String,
}

/// Build bubblewrap argv for unit tests and runtime.
///
/// `isolate_network` adds `--unshare-net` when true. Callers should pass
/// `!policy.allow_network && unshare_net_supported()` so hosts that cannot
/// configure loopback in a new net namespace (common in nested containers)
/// still get filesystem isolation.
///
/// `isolate_pid` adds `--unshare-pid --as-pid-1` when true so children die
/// with the sandbox. `--die-with-parent` is always set.
pub fn build_bwrap_argv(
    policy: &ExecPolicy,
    command: &str,
    isolate_network: bool,
    isolate_pid: bool,
) -> Result<Vec<String>, SandboxError> {
    build_bwrap_argv_with_read_only_roots(policy, &[], command, isolate_network, isolate_pid)
}

pub(super) fn build_bwrap_argv_with_read_only_roots(
    policy: &ExecPolicy,
    read_only_roots: &[PathBuf],
    command: &str,
    isolate_network: bool,
    isolate_pid: bool,
) -> Result<Vec<String>, SandboxError> {
    if !Path::new("/").exists() {
        return Err(SandboxError::InvalidPolicy("host root missing".into()));
    }

    let mut args = vec!["bwrap".to_string()];
    push_runtime_mounts(&mut args);
    // A later `--tmpfs /tmp` hides a workspace that lives under `/tmp`.
    // Mount the empty tmpfs first. Workspace binds that follow stay visible.
    args.push("--tmpfs".into());
    args.push("/tmp".into());

    let cwd = policy
        .cwd
        .canonicalize()
        .map_err(|e| SandboxError::InvalidPolicy(format!("cwd {}: {e}", policy.cwd.display())))?;

    let mut writable_hosts = Vec::with_capacity(policy.writable_roots.len());
    for root in &policy.writable_roots {
        let host = root.canonicalize().map_err(|e| {
            SandboxError::InvalidPolicy(format!("writable root {}: {e}", root.display()))
        })?;
        if host == Path::new("/") {
            return Err(SandboxError::InvalidPolicy(
                "host root cannot be writable".into(),
            ));
        }
        let s = host.display().to_string();
        args.push("--bind".into());
        args.push(s.clone());
        args.push(s);
        // Extra gitdirs are writable so fetch can update FETCH_HEAD. Hide hooks
        // so a sandboxed command cannot persist a hook into the host gitdir.
        if host != cwd && host.join("HEAD").is_file() {
            args.push("--tmpfs".into());
            args.push(format!("{}/hooks", host.display()));
        }
        writable_hosts.push(host);
    }
    for host in &writable_hosts {
        if host != &cwd && host.join("HEAD").is_file() {
            protect_git_dir(&mut args, host, false)?;
        } else {
            protect_contained_git(&mut args, host)?;
        }
    }

    for root in read_only_roots {
        let host = root.canonicalize().map_err(|error| {
            SandboxError::InvalidPolicy(format!("read-only root {}: {error}", root.display()))
        })?;
        if host == Path::new("/") {
            return Err(SandboxError::InvalidPolicy(
                "host root cannot be mounted".into(),
            ));
        }
        if writable_hosts
            .iter()
            .any(|writable| host.starts_with(writable) || writable.starts_with(&host))
        {
            return Err(SandboxError::InvalidPolicy(
                "read-only and writable roots overlap".into(),
            ));
        }
        let path = host.display().to_string();
        args.extend(["--ro-bind".into(), path.clone(), path]);
    }

    args.push("--dev".into());
    args.push("/dev".into());
    args.push("--proc".into());
    args.push("/proc".into());

    if isolate_network {
        args.push("--unshare-net".into());
    }

    args.push("--die-with-parent".into());
    if isolate_pid {
        args.push("--unshare-pid".into());
        args.push("--as-pid-1".into());
    }

    args.push("--chdir".into());
    args.push(cwd.display().to_string());

    args.push("--".into());
    args.push("sh".into());
    args.push("-c".into());
    args.push(command.to_string());
    Ok(args)
}

/// Mount the Git files that host `git` executes from, read-only.
///
/// Host `git` runs hooks from `hooks/` and commands named in `config`, such as
/// `core.fsmonitor`. A sandboxed command that writes either one gets code run
/// on the host by the next host `git` call. A missing `config` or `hooks/` is
/// created empty first, as `git init` does, so the command cannot create one.
/// A symlink cannot be protected by a bind, so it fails closed.
/// Nested repos and submodule git dirs are covered too. The walk is bounded
/// and fails closed, so a large tree does not run with a git dir left writable.
const MAX_GIT_DIRS: usize = 32;
const MAX_WALK_ENTRIES: usize = 8_192;

fn protect_contained_git(args: &mut Vec<String>, root: &Path) -> Result<(), SandboxError> {
    let mut count = 0usize;
    let main = root.join(".git");
    let Ok(main_meta) = std::fs::symlink_metadata(&main) else {
        return Ok(());
    };
    if main_meta.file_type().is_symlink() {
        return Err(SandboxError::InvalidPolicy(
            "git control path is a symlink".into(),
        ));
    }
    if main_meta.is_dir() {
        protect_one(args, &main, &mut count)?;
        protect_modules(args, &main.join("modules"), &mut count)?;
    }
    let mut stack = vec![root.to_path_buf()];
    let mut seen = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            seen += 1;
            if seen > MAX_WALK_ENTRIES {
                return Err(SandboxError::InvalidPolicy(
                    "too many git directories to protect".into(),
                ));
            }
            let Ok(entry) = entry else {
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() || !kind.is_dir() {
                continue;
            }
            let path = entry.path();
            if entry.file_name() == ".git" {
                if path != main {
                    protect_one(args, &path, &mut count)?;
                }
                continue;
            }
            stack.push(path);
        }
    }
    Ok(())
}

fn protect_modules(
    args: &mut Vec<String>,
    modules: &Path,
    count: &mut usize,
) -> Result<(), SandboxError> {
    let Ok(entries) = std::fs::read_dir(modules) else {
        return Ok(());
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            return Err(SandboxError::InvalidPolicy(
                "git module path is a symlink".into(),
            ));
        }
        if kind.is_dir() {
            protect_one(args, &entry.path(), count)?;
        }
    }
    Ok(())
}

fn protect_one(args: &mut Vec<String>, git: &Path, count: &mut usize) -> Result<(), SandboxError> {
    if *count >= MAX_GIT_DIRS {
        return Err(SandboxError::InvalidPolicy(
            "too many git directories to protect".into(),
        ));
    }
    protect_git_dir(args, git, true)?;
    *count += 1;
    Ok(())
}

fn protect_git_dir(args: &mut Vec<String>, git: &Path, hooks: bool) -> Result<(), SandboxError> {
    let config = git.join("config");
    if std::fs::symlink_metadata(&config).is_err() {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&config)
            .map_err(|e| SandboxError::InvalidPolicy(format!("git config: {e}")))?;
    }
    let worktree_config = git.join("config.worktree");
    if std::fs::symlink_metadata(&worktree_config).is_err() {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&worktree_config)
            .map_err(|e| SandboxError::InvalidPolicy(format!("git config.worktree: {e}")))?;
    }
    let mut protected = vec![config, worktree_config];
    if hooks {
        let dir = git.join("hooks");
        if std::fs::symlink_metadata(&dir).is_err() {
            std::fs::create_dir(&dir)
                .map_err(|e| SandboxError::InvalidPolicy(format!("git hooks: {e}")))?;
        }
        protected.push(dir);
    }
    for path in protected {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(SandboxError::InvalidPolicy(format!(
                    "git control path is a symlink: {}",
                    path.display()
                )));
            }
            Ok(_) => {
                let path = path.display().to_string();
                args.extend(["--ro-bind".into(), path.clone(), path]);
            }
            Err(_) => {}
        }
    }
    Ok(())
}

fn unshare_net_flag() -> &'static AtomicBool {
    UNSHARE_NET_WORKS.get_or_init(|| AtomicBool::new(probe_unshare_net()))
}

/// Whether `bwrap --unshare-net` works on this host (cached after first probe).
pub fn unshare_net_supported() -> bool {
    unshare_net_flag().load(Ordering::Relaxed)
}

static UNSHARE_PID_WORKS: OnceLock<AtomicBool> = OnceLock::new();

fn unshare_pid_flag() -> &'static AtomicBool {
    UNSHARE_PID_WORKS.get_or_init(|| AtomicBool::new(probe_unshare_pid()))
}

/// Whether `bwrap --unshare-pid --as-pid-1` works on this host.
pub fn unshare_pid_supported() -> bool {
    unshare_pid_flag().load(Ordering::Relaxed)
}

fn probe_unshare_pid() -> bool {
    run_probe(false, true).is_ok_and(|output| output.status.success())
}

fn probe_unshare_net() -> bool {
    run_probe(true, false).is_ok_and(|output| output.status.success())
}

fn basic_bwrap_supported() -> bool {
    basic_bwrap_probe().ok
}

fn probe_lock() -> std::sync::MutexGuard<'static, Option<BwrapProbe>> {
    BASIC_BWRAP_PROBE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn basic_bwrap_probe() -> BwrapProbe {
    let mut slot = probe_lock();
    if let Some(probe) = slot.as_ref() {
        return probe.clone();
    }
    let probe = probe_basic_bwrap();
    *slot = Some(probe.clone());
    probe
}

/// Clear the cached bubblewrap probe so a later call can see a newly loaded profile.
pub fn reset_bwrap_probe() {
    *probe_lock() = None;
}

/// AppArmor profile that grants `/usr/bin/bwrap` a `userns` permission.
pub fn bwrap_apparmor_profile() -> &'static str {
    include_str!("../../../contrib/apparmor/bwrap")
}

/// Whether the bubblewrap failure is the Ubuntu AppArmor uid_map denial.
pub fn needs_bwrap_apparmor() -> bool {
    reason_needs_apparmor(bwrap_unavailable_reason().as_deref().unwrap_or(""))
}

pub(super) fn reason_needs_apparmor(reason: &str) -> bool {
    reason.contains("uid map")
}

pub struct BubblewrapSandbox;

#[cfg(test)]
mod tests;
