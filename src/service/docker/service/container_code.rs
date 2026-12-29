use super::*;

impl DockerService {
    /// Execute JavaScript code in an existing container using exec with environment variables
    pub async fn execute_javascript_code_in_container_with_env(
        &self,
        container_id: &str,
        code: &str,
        env: Option<Vec<String>>,
    ) -> Result<(String, String, i32), DockerError> {
        self.ensure_container_running(container_id).await?;

        let command = vec![
            "sandy".to_string(),
            "exec-js".to_string(),
            "--code".to_string(),
            code.to_string(),
        ];

        self.exec_in_container_with_env(container_id, command, env)
            .await
    }

    /// Execute Python code in an existing container using exec
    /// This allows reusing a running container for multiple executions
    /// Automatically ensures the container is running before executing
    pub async fn execute_python_code_in_container(
        &self,
        container_id: &str,
        code: &str,
    ) -> Result<(String, String, i32), DockerError> {
        self.execute_python_code_in_container_with_env(container_id, code, None)
            .await
    }

    /// Execute Python code in an existing container using exec with environment variables
    pub async fn execute_python_code_in_container_with_env(
        &self,
        container_id: &str,
        code: &str,
        env: Option<Vec<String>>,
    ) -> Result<(String, String, i32), DockerError> {
        self.ensure_container_running(container_id).await?;

        let command = vec![
            "sandy".to_string(),
            "exec-code".to_string(),
            "--code".to_string(),
            code.to_string(),
        ];

        self.exec_in_container_with_env(container_id, command, env)
            .await
    }

    /// Create a long-running container that can be reused for multiple Python executions
    /// The container runs a sleep command to keep it alive
    /// Overrides the Dockerfile entrypoint to use /bin/sh since the image has ENTRYPOINT ["sandy"]
    pub async fn create_persistent_container(
        &self,
        mounts: Option<Vec<(String, String)>>,
    ) -> Result<String, DockerError> {
        let permit = self.try_acquire_concurrency_permit()?;

        let image_name = self.image_full_name();
        let container_name = format!("{}_{}", self.config.image_name, uuid::Uuid::new_v4());

        let host_config = Some(self.build_host_config(mounts)?);

        let container_config = ContainerCreateBody {
            image: Some(image_name),
            entrypoint: Some(vec!["/bin/sh".to_string()]),
            cmd: Some(vec!["-c".to_string(), "sleep infinity".to_string()]),
            user: Some(self.config.sandbox.container_user.clone()),
            env: self.merged_container_env(None),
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

        let container_id = result.id;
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
        Ok(container_id)
    }
}
