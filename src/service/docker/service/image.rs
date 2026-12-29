use super::*;

impl DockerService {
    /// Get the full image name (name:tag)
    pub(super) fn image_full_name(&self) -> String {
        format!("{}:{}", self.config.image_name, self.config.image_tag)
    }

    pub(super) fn default_sandbox_env(&self) -> HashMap<String, String> {
        let pv = self.config.sandbox.python_version.clone();
        [
            ("HOME".to_string(), "/workspace".to_string()),
            (
                "PATH".to_string(),
                "/usr/local/bin:/usr/bin:/bin".to_string(),
            ),
            (
                "XDG_CACHE_HOME".to_string(),
                "/workspace/.cache".to_string(),
            ),
            (
                "UV_CACHE_DIR".to_string(),
                "/workspace/.cache/uv".to_string(),
            ),
            ("SANDY_IN_DOCKER".to_string(), "1".to_string()),
            ("UV_PYTHON".to_string(), pv),
            (
                "UV_PYTHON_INSTALL_DIR".to_string(),
                DOCKER_UV_PYTHON_INSTALL_DIR.to_string(),
            ),
            (
                "npm_config_cache".to_string(),
                "/workspace/.cache/npm".to_string(),
            ),
            (
                "npm_config_update_notifier".to_string(),
                "false".to_string(),
            ),
            ("npm_config_fund".to_string(), "false".to_string()),
            ("npm_config_audit".to_string(), "false".to_string()),
            ("LANG".to_string(), "C.UTF-8".to_string()),
            ("LC_ALL".to_string(), "C.UTF-8".to_string()),
        ]
        .into_iter()
        .collect()
    }

    /// Check if the Docker image exists
    pub async fn image_exists(&self) -> Result<bool, DockerError> {
        let image_name = self.image_full_name();

        // Try inspect_image first (most reliable)
        match self.docker.inspect_image(&image_name).await {
            Ok(_) => Ok(true),
            Err(e) => {
                let error_msg = e.to_string().to_lowercase();

                // If it's a "not found" error, try fallback method
                if error_msg.contains("not found")
                    || error_msg.contains("no such image")
                    || error_msg.contains("404")
                {
                    // Fallback: list all images and check repo_tags
                    let list_options = ListImagesOptionsBuilder::default().all(true).build();

                    let images =
                        self.docker
                            .list_images(Some(list_options))
                            .await
                            .map_err(|e| {
                                DockerError::ImageNotFound(format!("Failed to list images: {}", e))
                            })?;

                    debug!("Looking for image: '{}'", image_name);
                    debug!("Checking {} images...", images.len());

                    // Check if any image has the tag we're looking for
                    let exists = images.iter().any(|img| {
                        // Check repo_tags (may be empty for some images)
                        if !img.repo_tags.is_empty() {
                            img.repo_tags.iter().any(|tag| {
                                let matches = tag == &image_name
                                    || tag == &self.config.image_name
                                    || tag.starts_with(&format!("{}:", self.config.image_name))
                                    || (tag.split(':').next().unwrap_or("")
                                        == self.config.image_name);
                                if matches {
                                    debug!("Found matching image: '{}'", tag);
                                }
                                matches
                            })
                        } else {
                            false
                        }
                    });

                    if !exists {
                        warn!(
                            "Image '{}' not found in {} listed images",
                            image_name,
                            images.len()
                        );

                        // Last resort: try to inspect by ID or try creating a container
                        // Sometimes images exist but aren't in list_images
                        debug!("Attempting direct container creation test...");
                        let test_config = ContainerCreateBody {
                            image: Some(image_name.clone()),
                            cmd: Some(vec!["echo".to_string(), "test".to_string()]),
                            ..Default::default()
                        };
                        match self.docker.create_container(None, test_config).await {
                            Ok(container) => {
                                // Image exists! Clean up the test container
                                let _ = self
                                    .docker
                                    .remove_container(
                                        &container.id,
                                        Some(
                                            RemoveContainerOptionsBuilder::default()
                                                .force(true)
                                                .build(),
                                        ),
                                    )
                                    .await;
                                debug!("Image exists (verified by test container creation)");
                                return Ok(true);
                            }
                            Err(e) => {
                                let err_msg = e.to_string().to_lowercase();
                                if err_msg.contains("no such image")
                                    || err_msg.contains("not found")
                                {
                                    debug!("Image confirmed not found via container creation test");
                                } else {
                                    // Other error might mean image exists but can't create container
                                    warn!("Container creation test error (might indicate image exists): {}", e);
                                }
                            }
                        }
                    }

                    Ok(exists)
                } else {
                    // For other errors (connection issues, etc.), return an error
                    Err(DockerError::ImageNotFound(format!(
                        "Failed to check if image exists: {}",
                        e
                    )))
                }
            }
        }
    }

    /// Build the runtime image using the Docker CLI (`docker build`), using `dockerfile_path`,
    /// `build_context`, and `image_name` / `image_tag` from [`DockerConfig`].
    ///
    /// Stdout/stderr are inherited so build progress is visible in the terminal.
    pub async fn build_image_via_cli(&self, python_version: &str) -> Result<(), DockerError> {
        let full_name = self.image_full_name();
        info!(
            "docker build --build-arg PYTHON_VERSION={} -f {} -t {} {}",
            python_version, self.config.dockerfile_path, full_name, self.config.build_context
        );

        let status = TokioCommand::new("docker")
            .arg("build")
            .arg("--build-arg")
            .arg(format!("PYTHON_VERSION={}", python_version))
            .arg("-f")
            .arg(&self.config.dockerfile_path)
            .arg("-t")
            .arg(&full_name)
            .arg(&self.config.build_context)
            .stdin(Stdio::null())
            .status()
            .await
            .map_err(|e| {
                DockerError::BuildFailed(format!(
                    "Failed to spawn `docker build` (is the Docker CLI installed and on PATH?): {e}"
                ))
            })?;

        if !status.success() {
            return Err(DockerError::BuildFailed(format!(
                "`docker build` exited with status {status}"
            )));
        }

        Ok(())
    }
}
