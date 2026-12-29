use super::*;

impl DockerService {
    /// Create a new Docker service instance
    /// Connects to the system Docker daemon via the default socket
    /// Supports standard Docker, Docker Desktop, and Colima
    pub async fn new(config: DockerConfig) -> Result<Self, DockerError> {
        // Validate configuration
        config.validate()?;

        // Try to connect to Docker daemon
        // First check DOCKER_HOST, then try Colima sockets, then default
        let docker = if let Ok(docker_host) = env::var("DOCKER_HOST") {
            // Use DOCKER_HOST if set
            debug!("Connecting to Docker via DOCKER_HOST: {}", docker_host);
            Docker::connect_with_socket(
                &docker_host,
                DOCKER_CONNECT_TIMEOUT_SECS,
                bollard::API_DEFAULT_VERSION,
            )
            .map_err(|e| {
                DockerError::ConnectionFailed(format!(
                    "Failed to connect to Docker daemon at {}: {}",
                    docker_host, e
                ))
            })?
        } else if let Ok(home) = env::var("HOME") {
            // Try Colima sockets (new location first, then old)
            let colima_socket_new = format!("{}/.config/colima/default/docker.sock", home);
            let colima_socket_old = format!("{}/.colima/default/docker.sock", home);

            if Path::new(&colima_socket_new).exists() {
                debug!(
                    "Connecting to Docker via Colima socket (new): {}",
                    colima_socket_new
                );
                Docker::connect_with_socket(
                    &format!("unix://{}", colima_socket_new),
                    DOCKER_CONNECT_TIMEOUT_SECS,
                    bollard::API_DEFAULT_VERSION,
                )
                .map_err(|e| {
                    DockerError::ConnectionFailed(format!(
                        "Failed to connect to Colima Docker daemon: {}",
                        e
                    ))
                })?
            } else if Path::new(&colima_socket_old).exists() {
                debug!(
                    "Connecting to Docker via Colima socket (old): {}",
                    colima_socket_old
                );
                Docker::connect_with_socket(
                    &format!("unix://{}", colima_socket_old),
                    DOCKER_CONNECT_TIMEOUT_SECS,
                    bollard::API_DEFAULT_VERSION,
                )
                .map_err(|e| {
                    DockerError::ConnectionFailed(format!(
                        "Failed to connect to Colima Docker daemon: {}",
                        e
                    ))
                })?
            } else {
                // Fall back to default connection
                debug!("Connecting to Docker via local defaults");
                Docker::connect_with_local_defaults().map_err(|e| {
                    DockerError::ConnectionFailed(format!(
                        "Failed to connect to Docker daemon: {}. \
                        Make sure Docker is running and accessible.",
                        e
                    ))
                })?
            }
        } else {
            // No HOME, use default connection
            debug!("Connecting to Docker via local defaults (no HOME)");
            Docker::connect_with_local_defaults().map_err(|e| {
                DockerError::ConnectionFailed(format!(
                    "Failed to connect to Docker daemon: {}. \
                    Make sure Docker is running and accessible.",
                    e
                ))
            })?
        };

        let max = config.sandbox.max_concurrent;
        let concurrency = Arc::new(Semaphore::new(max));
        let persistent_permits = Arc::new(Mutex::new(HashMap::new()));

        Ok(Self {
            docker,
            config,
            concurrency,
            persistent_permits,
        })
    }

    /// Create a Docker service with default configuration
    pub async fn with_defaults() -> Result<Self, DockerError> {
        Self::new(DockerConfig::default()).await
    }

    pub(super) fn try_acquire_concurrency_permit(
        &self,
    ) -> Result<OwnedSemaphorePermit, DockerError> {
        self.concurrency
            .clone()
            .try_acquire_owned()
            .map_err(|_| DockerError::ConcurrencyLimitReached)
    }

    pub(super) async fn store_persistent_permit(
        &self,
        container_id: String,
        permit: OwnedSemaphorePermit,
    ) {
        let mut map = self.persistent_permits.lock().await;
        map.insert(container_id, permit);
    }

    pub(super) async fn take_persistent_permit(
        &self,
        container_id: &str,
    ) -> Option<OwnedSemaphorePermit> {
        let mut map = self.persistent_permits.lock().await;
        map.remove(container_id)
    }

    pub(super) fn build_host_config(
        &self,
        mounts: Option<Vec<(String, String)>>,
    ) -> Result<bollard::models::HostConfig, DockerError> {
        use bollard::models::{HostConfig, Mount, MountType};

        let sandbox = &self.config.sandbox;
        let docker_mounts: Option<Vec<Mount>> = if let Some(mounts) = mounts {
            Self::validate_mount_sources(&mounts)?;
            Some(
                mounts
                    .into_iter()
                    .map(|(host_path, container_path)| Mount {
                        target: Some(container_path),
                        source: Some(host_path),
                        typ: Some(MountType::BIND),
                        read_only: Some(false),
                        ..Default::default()
                    })
                    .collect(),
            )
        } else {
            None
        };

        let mut tmpfs: HashMap<String, String> = HashMap::new();
        // Explicit `exec` so interpreters under cache dirs remain executable if the daemon defaults differ.
        tmpfs.insert(
            "/tmp".to_string(),
            "rw,exec,nosuid,size=67108864,mode=1777".to_string(),
        );
        // Root of tmpfs defaults to root:root; sandbox user in the image is uid/gid 1000 (see Dockerfile).
        tmpfs.insert(
            "/workspace".to_string(),
            "rw,exec,nosuid,size=134217728,uid=1000,gid=1000,mode=755".to_string(),
        );

        Ok(HostConfig {
            memory: Some(sandbox.memory_bytes),
            memory_swap: Some(sandbox.memory_swap_bytes),
            nano_cpus: Some(sandbox.nano_cpus),
            pids_limit: Some(sandbox.pids_limit),
            network_mode: if sandbox.network_disabled {
                Some("none".to_string())
            } else {
                None
            },
            readonly_rootfs: Some(sandbox.readonly_rootfs),
            tmpfs: Some(tmpfs),
            cap_drop: Some(vec!["ALL".to_string()]),
            security_opt: Some(vec!["no-new-privileges:true".to_string()]),
            mounts: docker_mounts,
            ..Default::default()
        })
    }

    pub(super) fn extend_output_truncated(buf: &mut Vec<u8>, chunk: &[u8], max: usize) -> bool {
        let remaining = max.saturating_sub(buf.len());
        if remaining == 0 {
            if !buf
                .windows(OUTPUT_TRUNCATED_MARKER.len())
                .any(|w| w == OUTPUT_TRUNCATED_MARKER.as_bytes())
            {
                buf.extend_from_slice(OUTPUT_TRUNCATED_MARKER.as_bytes());
            }
            return true;
        }
        if chunk.len() <= remaining {
            buf.extend_from_slice(chunk);
            false
        } else {
            buf.extend_from_slice(&chunk[..remaining]);
            buf.extend_from_slice(OUTPUT_TRUNCATED_MARKER.as_bytes());
            true
        }
    }

    /// Best-effort: kill a stuck exec process by PID (persistent containers).
    pub(super) async fn kill_exec_process(&self, container_id: &str, exec_id: &str) {
        let inspect = self.docker.inspect_exec(exec_id).await.ok();
        if let Some(pid) = inspect.and_then(|i| i.pid).filter(|p| *p > 0) {
            let cmd = vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("kill -9 {} 2>/dev/null || true", pid),
            ];
            let exec_config = CreateExecOptions {
                cmd: Some(cmd),
                attach_stdout: Some(false),
                attach_stderr: Some(false),
                ..Default::default()
            };
            if let Ok(exec_result) = self.docker.create_exec(container_id, exec_config).await {
                let _ = self.docker.start_exec(&exec_result.id, None).await;
            }
        }
    }

    /// Run a command in a new container and return the output
    pub async fn run_command(
        &self,
        command: Vec<String>,
        env: Option<HashMap<String, String>>,
    ) -> Result<(String, String, i32), DockerError> {
        self.run_command_with_mounts(command, env, None).await
    }

    /// Execute Python code in a container
    pub async fn execute_python_code(
        &self,
        code: &str,
    ) -> Result<(String, String, i32), DockerError> {
        self.execute_python_code_with_mounts(code, None).await
    }

    /// Execute JavaScript code in a container
    pub async fn execute_javascript_code(
        &self,
        code: &str,
    ) -> Result<(String, String, i32), DockerError> {
        self.execute_javascript_code_with_mounts(code, None).await
    }

    /// Execute a Python script file in a container
    pub async fn execute_python_script(
        &self,
        script_path: &str,
    ) -> Result<(String, String, i32), DockerError> {
        let command = vec![
            "exec-code".to_string(),
            "--file".to_string(),
            script_path.to_string(),
        ];

        self.run_command(command, None).await
    }
}
