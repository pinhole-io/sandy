use super::*;

pub(super) fn bounded_detail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let trimmed = text.trim();
    const LIMIT: usize = 512;
    if trimmed.len() <= LIMIT {
        return trimmed.to_string();
    }
    trimmed.chars().take(LIMIT).collect()
}

pub(in super::super) fn format_bwrap_unavailable_detail(detail: &str) -> String {
    if detail.is_empty() {
        return "bwrap is missing or cannot create a sandbox".to_string();
    }
    if detail.contains("uid map") {
        return format!(
            "{detail}. Ubuntu 24.04+ AppArmor blocks unprivileged user namespaces for /usr/bin/bwrap until a userns profile is loaded (sandy contrib/apparmor/bwrap)."
        );
    }
    detail.to_string()
}

/// Why auto/bubblewrap cannot run on this host. `None` when bubblewrap works.
pub fn bwrap_unavailable_reason() -> Option<String> {
    if BubblewrapSandbox.is_available() {
        return None;
    }
    if !BubblewrapSandbox::bwrap_on_path() {
        return Some("bwrap not found on PATH".to_string());
    }
    let probe = basic_bwrap_probe();
    Some(format_bwrap_unavailable_detail(&probe.detail))
}

pub(super) fn probe_basic_bwrap() -> BwrapProbe {
    if which_bwrap().is_none() {
        return BwrapProbe {
            ok: false,
            detail: "bwrap not found on PATH".to_string(),
        };
    }
    match run_probe(false, false) {
        Ok(output) if output.status.success() => BwrapProbe {
            ok: true,
            detail: String::new(),
        },
        Ok(output) => BwrapProbe {
            ok: false,
            detail: bounded_detail(&output.stderr),
        },
        Err(error) => BwrapProbe {
            ok: false,
            detail: error.to_string(),
        },
    }
}

pub(super) fn run_probe(
    isolate_network: bool,
    isolate_pid: bool,
) -> Result<std::process::Output, std::io::Error> {
    let Some(bwrap) = which_bwrap() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "bwrap not found on PATH",
        ));
    };
    std::process::Command::new(bwrap)
        .args(build_probe_argv(isolate_network, isolate_pid))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
}

pub(super) fn build_probe_argv(isolate_network: bool, isolate_pid: bool) -> Vec<String> {
    let mut args = Vec::new();
    push_runtime_mounts(&mut args);
    args.extend([
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
        "--tmpfs".into(),
        "/tmp".into(),
    ]);
    if isolate_network {
        args.push("--unshare-net".into());
    }
    if isolate_pid {
        args.extend([
            "--die-with-parent".into(),
            "--unshare-pid".into(),
            "--as-pid-1".into(),
        ]);
    }
    args.extend(["--".into(), "sh".into(), "-c".into(), "true".into()]);
    args
}

pub(super) fn push_runtime_mounts(args: &mut Vec<String>) {
    for path in ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc"] {
        if Path::new(path).exists() {
            args.extend(["--ro-bind".into(), path.into(), path.into()]);
        }
    }
}

pub(super) async fn spawn_bwrap(
    argv: &[String],
    timeout: Duration,
    policy: &ExecPolicy,
    on_output: Option<OutputSink>,
) -> Result<std::process::Output, SandboxError> {
    let program = argv.first().cloned().unwrap_or_else(|| "bwrap".into());
    let mut cmd = Command::new(program);
    for arg in argv.iter().skip(1) {
        cmd.arg(arg);
    }
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    super::super::env::apply_env(&mut cmd, &policy.env);
    for (key, value) in &policy.env_overrides {
        cmd.env(key, value);
    }
    run_command_with_timeout_and_output(cmd, timeout, policy.max_output_bytes, on_output).await
}

impl BubblewrapSandbox {
    pub fn bwrap_on_path() -> bool {
        which_bwrap().is_some()
    }

    /// Run a fixed command with additional host paths mounted read-only.
    ///
    /// The host root and paths that overlap a writable root are rejected.
    pub async fn run_shell_with_read_only_roots(
        &self,
        policy: &ExecPolicy,
        read_only_roots: &[PathBuf],
        command: &str,
        timeout: Duration,
    ) -> Result<ExecResult, SandboxError> {
        if command.is_empty() || command.contains('\0') {
            return Err(SandboxError::InvalidPolicy("invalid command".into()));
        }
        if !self.is_available() {
            return Err(SandboxError::Unavailable(
                "bubblewrap is unavailable".into(),
            ));
        }
        if !policy.allow_network && !unshare_net_supported() {
            return Err(SandboxError::Unavailable(
                "network namespace isolation is unavailable".into(),
            ));
        }
        if !unshare_pid_supported() {
            return Err(SandboxError::Unavailable(
                "process namespace isolation is unavailable".into(),
            ));
        }
        let argv = build_bwrap_argv_with_read_only_roots(
            policy,
            read_only_roots,
            command,
            !policy.allow_network,
            true,
        )?;
        let output = spawn_bwrap(&argv, timeout, policy, None).await?;
        Ok(ExecResult::from_output(output))
    }

    /// Start a process with both network and process namespace isolation.
    ///
    /// This method fails closed when either namespace is unavailable. The
    /// returned handle owns the process until it exits or the handle drops.
    pub async fn start_shell_process(
        &self,
        policy: &ExecPolicy,
        command: &str,
    ) -> Result<SupervisedProcess, SandboxError> {
        if command.is_empty() || command.contains('\0') {
            return Err(SandboxError::InvalidPolicy("invalid command".into()));
        }
        if !self.is_available() {
            return Err(SandboxError::Unavailable(
                "bubblewrap is unavailable".into(),
            ));
        }
        if !unshare_net_supported() {
            return Err(SandboxError::Unavailable(
                "network namespace isolation is unavailable".into(),
            ));
        }
        if !unshare_pid_supported() {
            return Err(SandboxError::Unavailable(
                "process namespace isolation is unavailable".into(),
            ));
        }
        let argv = build_bwrap_argv(policy, command, true, true)?;
        super::super::process::spawn_bwrap(&argv, policy).await
    }
}

/// Bubblewrap backend that exposes only the workspace and runtime directories.
///
/// The caller must provide a workspace as `cwd`. Every writable root must
/// remain below that directory. The host root is never mounted.
pub struct WorkspaceBubblewrapSandbox;

impl WorkspaceBubblewrapSandbox {
    pub async fn start_shell_process(
        &self,
        policy: &ExecPolicy,
        command: &str,
    ) -> Result<SupervisedProcess, SandboxError> {
        let policy = workspace_policy(policy)?;
        validate_isolated_backend(command)?;
        let argv = build_bwrap_argv(&policy, command, true, true)?;
        super::super::process::spawn_bwrap(&argv, &policy).await
    }
}

#[async_trait]
impl CommandSandbox for WorkspaceBubblewrapSandbox {
    fn id(&self) -> &'static str {
        "workspace-bubblewrap"
    }

    fn is_available(&self) -> bool {
        BubblewrapSandbox.is_available() && unshare_net_supported() && unshare_pid_supported()
    }

    async fn run_shell(
        &self,
        policy: &ExecPolicy,
        command: &str,
        timeout: Duration,
    ) -> Result<ExecResult, SandboxError> {
        let policy = workspace_policy(policy)?;
        validate_isolated_backend(command)?;
        match super::super::warm::run_warm(&policy, &[], command, timeout, true).await {
            Ok(result) => Ok(result),
            Err(SandboxError::Unavailable(_)) => {
                let argv = build_bwrap_argv(&policy, command, true, true)?;
                let output = spawn_bwrap(&argv, timeout, &policy, None).await?;
                Ok(ExecResult::from_output(output))
            }
            Err(error) => Err(error),
        }
    }

    async fn run_shell_streaming(
        &self,
        policy: &ExecPolicy,
        command: &str,
        timeout: Duration,
        on_output: Option<OutputSink>,
    ) -> Result<ExecResult, SandboxError> {
        let policy = workspace_policy(policy)?;
        validate_isolated_backend(command)?;
        let argv = build_bwrap_argv(&policy, command, true, true)?;
        let output = spawn_bwrap(&argv, timeout, &policy, on_output).await?;
        Ok(ExecResult::from_output(output))
    }
}

pub(super) fn validate_isolated_backend(command: &str) -> Result<(), SandboxError> {
    if command.is_empty() || command.contains('\0') {
        return Err(SandboxError::InvalidPolicy("invalid command".into()));
    }
    if !WorkspaceBubblewrapSandbox.is_available() {
        return Err(SandboxError::Unavailable(
            "workspace bubblewrap isolation is unavailable".into(),
        ));
    }
    Ok(())
}

pub(super) fn workspace_policy(policy: &ExecPolicy) -> Result<ExecPolicy, SandboxError> {
    let cwd = policy
        .cwd
        .canonicalize()
        .map_err(|error| SandboxError::InvalidPolicy(format!("workspace: {error}")))?;
    if !cwd.is_dir() {
        return Err(SandboxError::InvalidPolicy(
            "workspace is not a directory".into(),
        ));
    }
    let mut writable_roots = Vec::with_capacity(policy.writable_roots.len().max(1));
    for root in &policy.writable_roots {
        let root = root
            .canonicalize()
            .map_err(|error| SandboxError::InvalidPolicy(format!("writable root: {error}")))?;
        if !root.starts_with(&cwd) {
            return Err(SandboxError::InvalidPolicy(
                "writable root is outside workspace".into(),
            ));
        }
        writable_roots.push(root);
    }
    if !writable_roots.iter().any(|root| root == &cwd) {
        writable_roots.push(cwd.clone());
    }
    Ok(ExecPolicy {
        cwd,
        writable_roots,
        allow_network: false,
        env: policy.env.clone(),
        max_output_bytes: policy.max_output_bytes,
        env_overrides: policy.env_overrides.clone(),
    })
}

pub(super) fn which_bwrap() -> Option<std::path::PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|dir| {
            let candidate = dir.join("bwrap");
            candidate.is_file().then_some(candidate)
        })
    })
}

#[async_trait]
impl CommandSandbox for BubblewrapSandbox {
    fn id(&self) -> &'static str {
        "bubblewrap"
    }

    fn is_available(&self) -> bool {
        Self::bwrap_on_path() && basic_bwrap_supported()
    }

    async fn run_shell(
        &self,
        policy: &ExecPolicy,
        command: &str,
        timeout: Duration,
    ) -> Result<ExecResult, SandboxError> {
        if !policy.allow_network && !unshare_net_supported() {
            return Err(SandboxError::Unavailable(
                "network namespace isolation is unavailable".into(),
            ));
        }
        if !unshare_pid_supported() {
            return Err(SandboxError::Unavailable(
                "process namespace isolation is unavailable".into(),
            ));
        }
        let argv = build_bwrap_argv(policy, command, !policy.allow_network, true)?;
        let output = spawn_bwrap(&argv, timeout, policy, None).await?;
        Ok(ExecResult::from_output(output))
    }

    async fn run_shell_streaming(
        &self,
        policy: &ExecPolicy,
        command: &str,
        timeout: Duration,
        on_output: Option<OutputSink>,
    ) -> Result<ExecResult, SandboxError> {
        if !policy.allow_network && !unshare_net_supported() {
            return Err(SandboxError::Unavailable(
                "network namespace isolation is unavailable".into(),
            ));
        }
        if !unshare_pid_supported() {
            return Err(SandboxError::Unavailable(
                "process namespace isolation is unavailable".into(),
            ));
        }
        let argv = build_bwrap_argv(policy, command, !policy.allow_network, true)?;
        let output = spawn_bwrap(&argv, timeout, policy, on_output.clone()).await?;
        Ok(ExecResult::from_output(output))
    }

    async fn open_warm(
        &self,
        policy: &ExecPolicy,
    ) -> Result<Box<dyn super::super::WarmCommand>, SandboxError> {
        let session =
            super::super::warm::BwrapSession::start(policy, &[], !policy.allow_network).await?;
        Ok(Box::new(session))
    }
}
