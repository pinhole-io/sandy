use super::*;

impl DockerService {
    /// Validate bind-mount source paths for sandbox safety.
    pub(super) fn validate_mount_sources(mounts: &[(String, String)]) -> Result<(), DockerError> {
        for (host_path, _) in mounts {
            let p = host_path.trim();
            if !p.starts_with('/') {
                return Err(DockerError::InvalidConfig(format!(
                    "Mount source must be an absolute path: {}",
                    host_path
                )));
            }
            if p.contains("/..") || p.ends_with("/..") || p == ".." {
                return Err(DockerError::InvalidConfig(format!(
                    "Mount source must not contain '..': {}",
                    host_path
                )));
            }
            let components: Vec<_> = Path::new(p).components().map(|c| c.as_os_str()).collect();
            if components.iter().any(|c| c == &std::ffi::OsStr::new("..")) {
                return Err(DockerError::InvalidConfig(format!(
                    "Mount source must not contain '..': {}",
                    host_path
                )));
            }
            const SENSITIVE: &[&str] = &["/etc", "/proc", "/sys", "/dev", "/root", "/home"];
            let norm = p.trim_end_matches('/');
            for prefix in SENSITIVE {
                if norm == *prefix || norm.starts_with(&format!("{}/", prefix)) {
                    return Err(DockerError::InvalidConfig(format!(
                        "Mount source is not allowed under {}: {}",
                        prefix, host_path
                    )));
                }
            }
        }
        Ok(())
    }

    /// Run a command in a new container with volume mounts and return the output
    pub async fn run_command_with_mounts(
        &self,
        command: Vec<String>,
        env: Option<HashMap<String, String>>,
        mounts: Option<Vec<(String, String)>>,
    ) -> Result<(String, String, i32), DockerError> {
        self.run_command_with_mounts_and_cleanup(command, env, mounts, true)
            .await
    }

    /// Run a command in a new container with volume mounts and return the output
    /// If `remove_after` is false, the container will be kept running and the container ID
    /// will be included in the error message (as a workaround since we can't change the return type)
    pub async fn run_command_with_mounts_and_cleanup(
        &self,
        command: Vec<String>,
        env: Option<HashMap<String, String>>,
        mounts: Option<Vec<(String, String)>>,
        remove_after: bool,
    ) -> Result<(String, String, i32), DockerError> {
        let permit = self.try_acquire_concurrency_permit()?;
        let mut permit_holder = Some(permit);

        let container_id = self
            .create_container_inner(command.clone(), env, mounts, None)
            .await?;
        if let Err(e) = self.start_container(&container_id).await {
            let _ = self
                .docker
                .remove_container(
                    &container_id,
                    Some(RemoveContainerOptionsBuilder::default().force(true).build()),
                )
                .await;
            drop(permit_holder.take());
            return Err(e);
        }

        let wait_result = self.wait_for_container_exit_or_kill(&container_id).await;

        if let Err(e) = wait_result {
            let _ = self.remove_container(&container_id, true).await;
            drop(permit_holder.take());
            return Err(e);
        }

        // Get logs
        let logs_options = LogsOptionsBuilder::default()
            .stdout(true)
            .stderr(true)
            .build();

        let mut logs = self.docker.logs(&container_id, Some(logs_options));

        let max_out = self.config.sandbox.max_output_bytes;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        while let Some(chunk) = logs.next().await {
            match chunk {
                Ok(LogOutput::StdOut { message }) => {
                    if Self::extend_output_truncated(&mut stdout, &message, max_out) {
                        let _ = self.remove_container(&container_id, true).await;
                        drop(permit_holder.take());
                        return Err(DockerError::OutputTruncated(max_out));
                    }
                }
                Ok(LogOutput::StdErr { message }) => {
                    if Self::extend_output_truncated(&mut stderr, &message, max_out) {
                        let _ = self.remove_container(&container_id, true).await;
                        drop(permit_holder.take());
                        return Err(DockerError::OutputTruncated(max_out));
                    }
                }
                Ok(LogOutput::Console { message }) => {
                    if Self::extend_output_truncated(&mut stdout, &message, max_out) {
                        let _ = self.remove_container(&container_id, true).await;
                        drop(permit_holder.take());
                        return Err(DockerError::OutputTruncated(max_out));
                    }
                }
                Ok(LogOutput::StdIn { .. }) => {}
                Err(e) => {
                    let _ = self.remove_container(&container_id, true).await;
                    drop(permit_holder.take());
                    return Err(DockerError::ExecutionFailed(format!(
                        "Log stream error: {}",
                        e
                    )));
                }
            }
        }

        // Get exit code
        let inspect_result = match self.docker.inspect_container(&container_id, None).await {
            Ok(r) => r,
            Err(e) => {
                let _ = self.remove_container(&container_id, true).await;
                drop(permit_holder.take());
                return Err(DockerError::ExecutionFailed(format!(
                    "Failed to inspect container: {}",
                    e
                )));
            }
        };

        let exit_code = inspect_result
            .state
            .and_then(|s| s.exit_code)
            .unwrap_or(-1)
            .try_into()
            .unwrap_or(-1);

        // Clean up container if requested
        if remove_after {
            let _ = self.remove_container(&container_id, true).await;
            // Ephemeral run: permit was never stored in the map; release it here.
            drop(permit_holder.take());
        } else {
            info!("Container {} kept alive (not removed)", container_id);
            if let Some(p) = permit_holder.take() {
                self.store_persistent_permit(container_id.clone(), p).await;
            }
        }

        Ok((
            String::from_utf8_lossy(&stdout).to_string(),
            String::from_utf8_lossy(&stderr).to_string(),
            exit_code,
        ))
    }

    /// Run a command in a new container with volume mounts and return the output and container ID
    /// The container is NOT removed, allowing it to be reused
    pub async fn run_command_with_mounts_keep_alive(
        &self,
        command: Vec<String>,
        env: Option<HashMap<String, String>>,
        mounts: Option<Vec<(String, String)>>,
    ) -> Result<(String, String, i32, String), DockerError> {
        let permit = self.try_acquire_concurrency_permit()?;

        let container_id = self
            .create_container_inner(command.clone(), env, mounts, None)
            .await?;
        if let Err(e) = self.start_container(&container_id).await {
            let _ = self
                .docker
                .remove_container(
                    &container_id,
                    Some(RemoveContainerOptionsBuilder::default().force(true).build()),
                )
                .await;
            return Err(e);
        }
        self.store_persistent_permit(container_id.clone(), permit)
            .await;

        let wait_result = self.wait_for_container_exit_or_kill(&container_id).await;

        if let Err(e) = wait_result {
            let _ = self.remove_container(&container_id, true).await;
            return Err(e);
        }

        // Get logs
        let logs_options = LogsOptionsBuilder::default()
            .stdout(true)
            .stderr(true)
            .build();

        let mut logs = self.docker.logs(&container_id, Some(logs_options));

        let max_out = self.config.sandbox.max_output_bytes;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        while let Some(chunk) = logs.next().await {
            match chunk {
                Ok(LogOutput::StdOut { message }) => {
                    if Self::extend_output_truncated(&mut stdout, &message, max_out) {
                        let _ = self.remove_container(&container_id, true).await;
                        return Err(DockerError::OutputTruncated(max_out));
                    }
                }
                Ok(LogOutput::StdErr { message }) => {
                    if Self::extend_output_truncated(&mut stderr, &message, max_out) {
                        let _ = self.remove_container(&container_id, true).await;
                        return Err(DockerError::OutputTruncated(max_out));
                    }
                }
                Ok(LogOutput::Console { message }) => {
                    if Self::extend_output_truncated(&mut stdout, &message, max_out) {
                        let _ = self.remove_container(&container_id, true).await;
                        return Err(DockerError::OutputTruncated(max_out));
                    }
                }
                Ok(LogOutput::StdIn { .. }) => {}
                Err(e) => {
                    let _ = self.remove_container(&container_id, true).await;
                    return Err(DockerError::ExecutionFailed(format!(
                        "Log stream error: {}",
                        e
                    )));
                }
            }
        }

        // Get exit code
        let inspect_result = self
            .docker
            .inspect_container(&container_id, None)
            .await
            .map_err(|e| {
                DockerError::ExecutionFailed(format!("Failed to inspect container: {}", e))
            })?;

        let exit_code = inspect_result
            .state
            .and_then(|s| s.exit_code)
            .unwrap_or(-1)
            .try_into()
            .unwrap_or(-1);

        // Container is NOT removed - caller is responsible for cleanup
        Ok((
            String::from_utf8_lossy(&stdout).to_string(),
            String::from_utf8_lossy(&stderr).to_string(),
            exit_code,
            container_id,
        ))
    }

    /// Execute Python code in a container with volume mounts
    pub async fn execute_python_code_with_mounts(
        &self,
        code: &str,
        mounts: Option<Vec<(String, String)>>,
    ) -> Result<(String, String, i32), DockerError> {
        self.execute_python_code_with_mounts_and_cleanup(code, mounts, true)
            .await
    }

    /// Execute Python code in a container with volume mounts
    /// If `remove_after` is false, the container will be kept running
    pub async fn execute_python_code_with_mounts_and_cleanup(
        &self,
        code: &str,
        mounts: Option<Vec<(String, String)>>,
        remove_after: bool,
    ) -> Result<(String, String, i32), DockerError> {
        let command = vec![
            "exec-code".to_string(),
            "--code".to_string(),
            code.to_string(),
        ];

        self.run_command_with_mounts_and_cleanup(command, None, mounts, remove_after)
            .await
    }

    /// Execute JavaScript code in a container with volume mounts
    pub async fn execute_javascript_code_with_mounts(
        &self,
        code: &str,
        mounts: Option<Vec<(String, String)>>,
    ) -> Result<(String, String, i32), DockerError> {
        self.execute_javascript_code_with_mounts_and_cleanup(code, mounts, true)
            .await
    }

    /// Execute JavaScript code in a container with volume mounts
    /// If `remove_after` is false, the container will be kept running
    pub async fn execute_javascript_code_with_mounts_and_cleanup(
        &self,
        code: &str,
        mounts: Option<Vec<(String, String)>>,
        remove_after: bool,
    ) -> Result<(String, String, i32), DockerError> {
        let command = vec![
            "exec-js".to_string(),
            "--code".to_string(),
            code.to_string(),
        ];

        self.run_command_with_mounts_and_cleanup(command, None, mounts, remove_after)
            .await
    }
}
