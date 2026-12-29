use super::*;

impl DockerService {
    pub(super) fn merged_container_env(
        &self,
        env: Option<HashMap<String, String>>,
    ) -> Option<Vec<String>> {
        let mut map = self.default_sandbox_env();
        if let Some(user) = env {
            map.extend(user);
        }
        Some(
            map.into_iter()
                .map(|(k, v)| format!("{}={}", k, v))
                .collect(),
        )
    }

    pub(super) async fn kill_container_force(&self, container_id: &str) {
        let _ = self
            .docker
            .kill_container(
                container_id,
                Some(
                    KillContainerOptionsBuilder::default()
                        .signal("SIGKILL")
                        .build(),
                ),
            )
            .await;
    }

    pub(super) async fn wait_for_container_exit_or_kill(
        &self,
        container_id: &str,
    ) -> Result<(), DockerError> {
        let timeout_secs = self.config.sandbox.timeout_secs;
        let deadline = time::Instant::now() + time::Duration::from_secs(timeout_secs);

        let wait_result = time::timeout(time::Duration::from_secs(timeout_secs), async {
            let mut wait_stream = self.docker.wait_container(container_id, None);
            match wait_stream.next().await {
                Some(Ok(_)) => Ok::<bool, DockerError>(true),
                Some(Err(e)) => {
                    warn!(
                        "Container wait stream error: {}, will check container state directly",
                        e
                    );
                    Ok::<bool, DockerError>(false)
                }
                None => Ok::<bool, DockerError>(false),
            }
        })
        .await;

        if wait_result.is_err() {
            self.kill_container_force(container_id).await;
            return Err(DockerError::ExecutionTimedOut(timeout_secs));
        }

        // Wait stream reported the container finished successfully.
        if matches!(wait_result, Ok(Ok(true))) {
            return Ok(());
        }

        // Stream ended or errored — poll until exit or deadline.
        loop {
            if time::Instant::now() >= deadline {
                self.kill_container_force(container_id).await;
                return Err(DockerError::ExecutionTimedOut(timeout_secs));
            }

            let inspect_result = self
                .docker
                .inspect_container(container_id, None)
                .await
                .map_err(|e| {
                    DockerError::ExecutionFailed(format!("Failed to inspect container: {}", e))
                })?;

            if let Some(state) = inspect_result.state {
                if matches!(
                    state.status,
                    Some(
                        bollard::models::ContainerStateStatusEnum::EXITED
                            | bollard::models::ContainerStateStatusEnum::DEAD
                    )
                ) {
                    break;
                }
            }

            time::sleep(time::Duration::from_millis(POLL_INTERVAL_MS)).await;
        }

        Ok(())
    }

    /// Create a container with the specified command
    pub async fn create_container(
        &self,
        command: Vec<String>,
        env: Option<HashMap<String, String>>,
    ) -> Result<String, DockerError> {
        self.create_container_with_mounts(command, env, None).await
    }

    pub(super) async fn create_container_inner(
        &self,
        command: Vec<String>,
        env: Option<HashMap<String, String>>,
        mounts: Option<Vec<(String, String)>>,
        user_override: Option<String>,
    ) -> Result<String, DockerError> {
        let image_name = self.image_full_name();
        let container_name = format!("{}_{}", self.config.image_name, uuid::Uuid::new_v4());

        let host_config = Some(self.build_host_config(mounts)?);

        let user = user_override.unwrap_or_else(|| self.config.sandbox.container_user.clone());

        let container_config = ContainerCreateBody {
            image: Some(image_name),
            cmd: Some(command),
            env: self.merged_container_env(env),
            user: Some(user),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            host_config,
            ..Default::default()
        };

        let options = CreateContainerOptionsBuilder::default()
            .name(&container_name)
            .build();

        let result = self
            .docker
            .create_container(Some(options), container_config)
            .await
            .map_err(|e| {
                DockerError::ContainerCreationFailed(format!("Failed to create container: {}", e))
            })?;

        Ok(result.id)
    }

    /// Create a container with the specified command and volume mounts.
    /// Acquires a concurrency slot until the container is removed via [`remove_container`].
    pub async fn create_container_with_mounts(
        &self,
        command: Vec<String>,
        env: Option<HashMap<String, String>>,
        mounts: Option<Vec<(String, String)>>,
    ) -> Result<String, DockerError> {
        let permit = self.try_acquire_concurrency_permit()?;
        let id = self
            .create_container_inner(command, env, mounts, None)
            .await?;
        self.store_persistent_permit(id.clone(), permit).await;
        Ok(id)
    }

    /// Start a container by ID
    pub async fn start_container(&self, container_id: &str) -> Result<(), DockerError> {
        self.docker
            .start_container(container_id, None)
            .await
            .map_err(|e| {
                DockerError::ContainerStartFailed(format!("Failed to start container: {}", e))
            })?;

        Ok(())
    }

    /// Check if a container is running
    pub async fn is_container_running(&self, container_id: &str) -> Result<bool, DockerError> {
        let inspect_result = self
            .docker
            .inspect_container(container_id, None)
            .await
            .map_err(|e| {
                DockerError::ExecutionFailed(format!("Failed to inspect container: {}", e))
            })?;

        if let Some(state) = inspect_result.state {
            if let Some(status) = &state.status {
                return Ok(matches!(
                    status,
                    bollard::models::ContainerStateStatusEnum::RUNNING
                ));
            }
        }

        Ok(false)
    }

    /// Ensure a container is running, restarting it if necessary
    pub async fn ensure_container_running(&self, container_id: &str) -> Result<(), DockerError> {
        let is_running = self.is_container_running(container_id).await?;

        if !is_running {
            // Container is not running - try to start it
            // This works for both stopped and exited containers
            debug!(
                "Container {} is not running, attempting to start it...",
                container_id
            );
            match self.start_container(container_id).await {
                Ok(_) => {
                    // Give it a moment to start
                    time::sleep(time::Duration::from_millis(POLL_INTERVAL_MS)).await;
                    // Verify it's actually running now
                    let is_running_after = self.is_container_running(container_id).await?;
                    if !is_running_after {
                        return Err(DockerError::ContainerStartFailed(format!(
                            "Container {} started but is not running",
                            container_id
                        )));
                    }
                    debug!("Container {} successfully started", container_id);
                }
                Err(e) => {
                    // Check if container exists at all
                    let inspect_result = self.docker.inspect_container(container_id, None).await;
                    match inspect_result {
                        Ok(_) => {
                            // Container exists but failed to start
                            return Err(DockerError::ContainerStartFailed(format!(
                                "Failed to restart container {}: {}",
                                container_id, e
                            )));
                        }
                        Err(_) => {
                            // Container doesn't exist
                            return Err(DockerError::ContainerStartFailed(format!(
                                "Container {} does not exist. It may have been removed.",
                                container_id
                            )));
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Execute a command in a container and wait for completion
    pub async fn exec_in_container(
        &self,
        container_id: &str,
        command: Vec<String>,
    ) -> Result<(String, String, i32), DockerError> {
        self.exec_in_container_with_env(container_id, command, None)
            .await
    }

    pub async fn exec_in_container_with_env(
        &self,
        container_id: &str,
        command: Vec<String>,
        env: Option<Vec<String>>,
    ) -> Result<(String, String, i32), DockerError> {
        let exec_config = CreateExecOptions {
            cmd: Some(command),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            env,
            user: Some(self.config.sandbox.container_user.clone()),
            ..Default::default()
        };

        let exec_result = self
            .docker
            .create_exec(container_id, exec_config)
            .await
            .map_err(|e| DockerError::ExecutionFailed(format!("Failed to create exec: {}", e)))?;

        let exec_response = self
            .docker
            .start_exec(&exec_result.id, None)
            .await
            .map_err(|e| DockerError::ExecutionFailed(format!("Failed to start exec: {}", e)))?;

        let max_out = self.config.sandbox.max_output_bytes;
        let timeout_secs = self.config.sandbox.timeout_secs;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut truncated = false;

        match exec_response {
            StartExecResults::Attached {
                mut output,
                input: _,
            } => {
                let read_stream = async {
                    while let Some(result) = output.next().await {
                        match result {
                            Ok(LogOutput::StdOut { message }) => {
                                if Self::extend_output_truncated(&mut stdout, &message, max_out) {
                                    truncated = true;
                                    break;
                                }
                            }
                            Ok(LogOutput::StdErr { message }) => {
                                if Self::extend_output_truncated(&mut stderr, &message, max_out) {
                                    truncated = true;
                                    break;
                                }
                            }
                            Ok(LogOutput::Console { message }) => {
                                if Self::extend_output_truncated(&mut stdout, &message, max_out) {
                                    truncated = true;
                                    break;
                                }
                            }
                            Ok(LogOutput::StdIn { .. }) => {}
                            Err(e) => {
                                return Err(DockerError::ExecutionFailed(format!(
                                    "Exec stream error: {}",
                                    e
                                )));
                            }
                        }
                    }
                    Ok::<(), DockerError>(())
                };

                match time::timeout(time::Duration::from_secs(timeout_secs), read_stream).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => return Err(e),
                    Err(_) => {
                        self.kill_exec_process(container_id, &exec_result.id).await;
                        return Err(DockerError::ExecutionTimedOut(timeout_secs));
                    }
                }
                if truncated {
                    return Err(DockerError::OutputTruncated(max_out));
                }
            }
            StartExecResults::Detached => {
                time::sleep(time::Duration::from_millis(100)).await;
            }
        }

        // Get exit code
        let inspect_result = self
            .docker
            .inspect_exec(&exec_result.id)
            .await
            .map_err(|e| DockerError::ExecutionFailed(format!("Failed to inspect exec: {}", e)))?;

        let exit_code = inspect_result
            .exit_code
            .unwrap_or(-1)
            .try_into()
            .unwrap_or(-1);

        Ok((
            String::from_utf8_lossy(&stdout).to_string(),
            String::from_utf8_lossy(&stderr).to_string(),
            exit_code,
        ))
    }

    /// Remove a container
    pub async fn remove_container(
        &self,
        container_id: &str,
        force: bool,
    ) -> Result<(), DockerError> {
        let _ = self.take_persistent_permit(container_id).await;

        let options = RemoveContainerOptionsBuilder::default()
            .force(force)
            .build();

        self.docker
            .remove_container(container_id, Some(options))
            .await
            .map_err(|e| {
                DockerError::ExecutionFailed(format!("Failed to remove container: {}", e))
            })?;

        Ok(())
    }

    /// Execute JavaScript code in an existing container using exec
    pub async fn execute_javascript_code_in_container(
        &self,
        container_id: &str,
        code: &str,
    ) -> Result<(String, String, i32), DockerError> {
        self.execute_javascript_code_in_container_with_env(container_id, code, None)
            .await
    }
}
