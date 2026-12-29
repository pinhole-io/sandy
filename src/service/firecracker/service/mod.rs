use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tempfile::TempDir;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

use super::config::{FirecrackerConfig, API_SOCKET_NAME, VSOCK_SOCKET_NAME};
use super::error::FirecrackerError;
use super::protocol::{GuestRequest, GuestResponse};
use super::vsock::{connect_to_guest, receive_json_line, send_json_line, set_stream_timeout};

mod execute;

#[derive(Debug, Clone)]
pub struct FirecrackerExecutionResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirecrackerVmInfo {
    pub name: String,
    pub pid: u32,
    pub api_socket: PathBuf,
    pub vsock_socket: PathBuf,
    #[serde(default)]
    pub log_path: PathBuf,
    pub guest_cid: u32,
    pub agent_port: u32,
    pub kernel_path: PathBuf,
    pub rootfs_path: PathBuf,
    pub started_at: String,
    pub running: bool,
}

pub struct FirecrackerService {
    config: FirecrackerConfig,
}

fn spawn_firecracker(
    config: &FirecrackerConfig,
    api_socket: &Path,
    stderr_path: Option<&Path>,
) -> Result<Child, FirecrackerError> {
    let mut command = Command::new(&config.binary);
    command
        .arg("--api-sock")
        .arg(api_socket)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    if let Some(stderr_path) = stderr_path {
        let stdout = std::fs::File::create(stderr_path)?;
        command.stdout(Stdio::from(stdout.try_clone()?));
        command.stderr(Stdio::from(stdout));
    } else {
        command.stdout(Stdio::null());
        command.stderr(Stdio::null());
    }
    Ok(command.spawn()?)
}

async fn wait_for_socket(path: &Path, timeout_secs: u64) -> Result<(), FirecrackerError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    while tokio::time::Instant::now() < deadline {
        if path.exists() {
            return Ok(());
        }
        sleep(Duration::from_millis(20)).await;
    }
    Err(FirecrackerError::Unavailable(format!(
        "socket did not appear: {}",
        path.display()
    )))
}

async fn api_put(
    socket_path: &Path,
    endpoint: &str,
    body: &serde_json::Value,
) -> Result<(), FirecrackerError> {
    let socket_path = socket_path.to_path_buf();
    let body = serde_json::to_vec(body)?;
    let endpoint = endpoint.to_string();
    tokio::task::spawn_blocking(move || {
        let mut stream = std::os::unix::net::UnixStream::connect(socket_path)?;
        let request = format!(
            "PUT {endpoint} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(request.as_bytes())?;
        stream.write_all(&body)?;
        stream.flush()?;

        let mut response = Vec::new();
        let mut byte = [0_u8; 1];
        while !response.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte)?;
            response.push(byte[0]);
            if response.len() > 64 * 1024 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Firecracker API headers are too large",
                ));
            }
        }
        let header_end = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid API response")
            })?;
        let status = String::from_utf8_lossy(&response[..header_end]);
        let status_line = status.lines().next().unwrap_or_default();
        if !status_line.contains(" 2") {
            let content_length = status
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    (name.eq_ignore_ascii_case("content-length"))
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let mut body = vec![0_u8; content_length];
            if content_length > 0 {
                stream.read_exact(&mut body)?;
            }
            return Err(std::io::Error::other(format!(
                "{endpoint}: {status_line}: {}",
                String::from_utf8_lossy(&body).trim()
            )));
        }
        Ok(())
    })
    .await
    .map_err(|e| FirecrackerError::Api(e.to_string()))?
    .map_err(|e: std::io::Error| FirecrackerError::Api(e.to_string()))
}

fn absolute_path(path: &Path) -> Result<String, FirecrackerError> {
    std::fs::canonicalize(path)
        .map(|path| path.display().to_string())
        .map_err(|e| FirecrackerError::InvalidConfig(format!("{}: {e}", path.display())))
}

fn command_available(binary: &Path) -> bool {
    if binary.components().count() > 1 {
        return binary.is_file();
    }
    std::env::var_os("PATH")
        .unwrap_or_default()
        .to_string_lossy()
        .split(':')
        .map(PathBuf::from)
        .map(|dir| dir.join(binary))
        .any(|path| path.is_file())
}

fn validate_vm_name(name: &str) -> Result<(), FirecrackerError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(FirecrackerError::InvalidConfig(
            "VM name must contain only letters, numbers, '.', '_' or '-'".into(),
        ));
    }
    Ok(())
}

fn read_vm_info(path: &Path) -> Result<FirecrackerVmInfo, FirecrackerError> {
    let data = std::fs::read(path)?;
    serde_json::from_slice(&data).map_err(FirecrackerError::Json)
}

fn write_vm_info(path: &Path, info: &FirecrackerVmInfo) -> Result<(), FirecrackerError> {
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, serde_json::to_vec_pretty(info)?)?;
    std::fs::rename(temporary, path)?;
    Ok(())
}

fn refresh_vm_info(mut info: FirecrackerVmInfo) -> FirecrackerVmInfo {
    info.running = process_alive(info.pid);
    info
}

fn process_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(raw) = i32::try_from(pid) else {
            return false;
        };
        let Some(pid) = rustix::process::Pid::from_raw(raw) else {
            return false;
        };
        match rustix::process::test_kill_process(pid) {
            Ok(()) => true,
            Err(error) => error.kind() == std::io::ErrorKind::PermissionDenied,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        false
    }
}

fn terminate_process(pid: u32, force: bool) -> Result<(), FirecrackerError> {
    #[cfg(target_os = "linux")]
    {
        let Ok(raw) = i32::try_from(pid) else {
            return Ok(());
        };
        let Some(pid) = rustix::process::Pid::from_raw(raw) else {
            return Ok(());
        };
        let signal = if force {
            rustix::process::Signal::KILL
        } else {
            rustix::process::Signal::TERM
        };
        if let Err(error) = rustix::process::kill_process(pid, signal) {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(FirecrackerError::Io(error.into()));
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, force);
        Err(FirecrackerError::UnsupportedPlatform)
    }
}

fn remove_vm_files(info: &FirecrackerVmInfo, state_path: &Path) {
    let _ = std::fs::remove_file(state_path);
    let _ = std::fs::remove_file(&info.api_socket);
    let _ = std::fs::remove_file(&info.vsock_socket);
    let _ = std::fs::remove_file(&info.log_path);
}
