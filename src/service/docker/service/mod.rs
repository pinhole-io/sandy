use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecResults};
use bollard::models::ContainerCreateBody;
use bollard::query_parameters::{
    CreateContainerOptionsBuilder, KillContainerOptionsBuilder, ListImagesOptionsBuilder,
    LogsOptionsBuilder, RemoveContainerOptionsBuilder,
};
use bollard::Docker;
use futures_util::stream::StreamExt;
use std::collections::HashMap;
use std::env;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use tokio::process::Command as TokioCommand;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::time;
use tracing::{debug, info, warn};

use crate::service::docker::config::{DockerConfig, DOCKER_UV_PYTHON_INSTALL_DIR};
use crate::service::docker::error::DockerError;

mod container_code;
mod container_exec;
mod image;
mod mount;
mod permit;

const OUTPUT_TRUNCATED_MARKER: &str = "\n[output truncated at limit]";
const POLL_INTERVAL_MS: u64 = 500;
const DOCKER_CONNECT_TIMEOUT_SECS: u64 = 120;

/// Service for managing Docker containers and executing code within them.
pub struct DockerService {
    docker: Docker,
    config: DockerConfig,
    concurrency: Arc<Semaphore>,
    /// Held until `remove_container` for persistent / keep-alive / explicit creates.
    persistent_permits: Arc<Mutex<HashMap<String, OwnedSemaphorePermit>>>,
}
