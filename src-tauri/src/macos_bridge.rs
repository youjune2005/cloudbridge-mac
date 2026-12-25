use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalBridgeInfo {
    pub provider: String,
    pub name: String,
    pub root: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DiscoverResponse {
    pub gdrive: Vec<LocalBridgeInfo>,
    pub onedrive: Vec<LocalBridgeInfo>,
    pub icloud: Vec<LocalBridgeInfo>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
pub struct DiskSpace {
    pub free_bytes: u64,
    #[serde(default)]
    pub total_bytes: u64,
}

#[derive(Debug, Deserialize)]
struct UploadStateResponse {
    state: String,
}

#[derive(Debug, Deserialize)]
struct EvictResponse {
    ok: bool,
    error: String,
}

#[derive(Debug, Deserialize)]
struct DownloadedResponse {
    downloaded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadState {
    Uploaded,
    Uploading,
    Pending,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncGateResult {
    Uploaded,
    Unsupported,
    Cancelled,
    Timeout,
}

fn find_bridge_bin() -> Result<PathBuf, String> {
    // S-06: 번들 Resources 또는 실행 파일 인접 바이너리를 최우선 탐색 (이동/배포 시 컴파일 시점 경로 하이재킹 방지)
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let resource = dir.join("../Resources/bin/cb-macos-bridge");
            if resource.is_file() {
                return Ok(resource);
            }
            let sibling = dir.join("cb-macos-bridge");
            if sibling.is_file() {
                return Ok(sibling);
            }
        }
    }

    // 개발 환경(cargo run / cargo test) 폴백
    let manifest_bin = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("bin")
        .join("cb-macos-bridge");
    if manifest_bin.is_file() {
        return Ok(manifest_bin);
    }

    Err("Apple Swift 브리지 바이너리(cb-macos-bridge)를 찾을 수 없습니다.".to_string())
}

async fn run_bridge(args: &[&str], stdin_data: Option<&[u8]>) -> Result<String, String> {
    let bin = find_bridge_bin()?;
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cb-macos-bridge 실행 실패: {e}"))?;

    if let Some(bytes) = stdin_data {
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(bytes)
                .await
                .map_err(|e| format!("cb-macos-bridge stdin 전달 실패: {e}"))?;
        }
    }

    let out = child
        .wait_with_output()
        .await
        .map_err(|e| format!("cb-macos-bridge 대기 실패: {e}"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("cb-macos-bridge 오류: {stderr}"));
    }

    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

pub async fn discover_local_bridges() -> Result<DiscoverResponse, String> {
    let out = run_bridge(&["discover"], None).await?;
    serde_json::from_str(&out).map_err(|e| format!("브리지 탐색 응답 파싱 실패: {e}"))
}

pub async fn get_disk_space(path: Option<&str>) -> DiskSpace {
    let args: Vec<&str> = match path {
        Some(p) if !p.is_empty() => vec!["disk-free", p],
        _ => vec!["disk-free"],
    };
    match run_bridge(&args, None).await {
        Ok(out) => serde_json::from_str::<DiskSpace>(&out).unwrap_or_default(),
        Err(_) => DiskSpace::default(),
    }
}

pub async fn get_free_disk_bytes(path: Option<&str>) -> u64 {
    get_disk_space(path).await.free_bytes
}

pub async fn is_downloaded_batch(paths: &[String]) -> HashMap<String, bool> {
    if paths.is_empty() {
        return HashMap::new();
    }
    let payload = match serde_json::to_vec(paths) {
        Ok(b) => b,
        Err(_) => return HashMap::new(),
    };
    match run_bridge(&["status-batch"], Some(&payload)).await {
        Ok(out) => serde_json::from_str(&out).unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

pub async fn is_downloaded_locally(path: &str) -> bool {
    match run_bridge(&["is-downloaded", path], None).await {
        Ok(out) => serde_json::from_str::<DownloadedResponse>(&out)
            .map(|r| r.downloaded)
            .unwrap_or(false),
        Err(_) => false,
    }
}

pub async fn check_upload_state(path: &str) -> UploadState {
    match run_bridge(&["upload-state", path], None).await {
        Ok(out) => match serde_json::from_str::<UploadStateResponse>(&out)
            .map(|r| r.state)
            .unwrap_or_default()
            .as_str()
        {
            "uploaded" => UploadState::Uploaded,
            "uploading" => UploadState::Uploading,
            "pending" => UploadState::Pending,
            _ => UploadState::Unsupported,
        },
        Err(_) => UploadState::Unsupported,
    }
}

pub async fn wait_until_uploaded<F>(
    path: &str,
    cancel_flag: &Arc<AtomicBool>,
    timeout_secs: f64,
    mut log_cb: F,
) -> SyncGateResult
where
    F: FnMut(String),
{
    let start = Instant::now();
    let mut last_log = 0.0_f64;
    let mut unsupported_streak = 0_u32;
    let file_name = std::path::Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string());

    while !cancel_flag.load(Ordering::Relaxed) {
        match check_upload_state(path).await {
            UploadState::Uploaded => return SyncGateResult::Uploaded,
            UploadState::Unsupported => {
                unsupported_streak += 1;
                if unsupported_streak >= 3 {
                    return SyncGateResult::Unsupported;
                }
            }
            UploadState::Uploading | UploadState::Pending => {
                unsupported_streak = 0;
            }
        }

        let elapsed = start.elapsed().as_secs_f64();
        if elapsed > timeout_secs {
            log_cb(format!("  ⚠️ 업로드 대기 시간 초과: {file_name}"));
            return SyncGateResult::Timeout;
        }
        if elapsed - last_log >= 10.0 {
            log_cb(format!(
                "  ⏳ 클라우드 동기화 업로드 대기 중... ({file_name}, {}초 경과)",
                elapsed as u64
            ));
            last_log = elapsed;
        }

        tokio::time::sleep(Duration::from_millis(1500)).await;
    }

    SyncGateResult::Cancelled
}

pub async fn evict_local_copy(path: &str) -> (bool, String) {
    match run_bridge(&["evict", path], None).await {
        Ok(out) => match serde_json::from_str::<EvictResponse>(&out) {
            Ok(r) => (r.ok, r.error),
            Err(e) => (false, format!("Evict 응답 파싱 오류: {e}")),
        },
        Err(e) => (false, e),
    }
}

pub async fn open_in_finder(path: &str) -> Result<(), String> {
    run_bridge(&["open-finder", path], None).await.map(|_| ())
}

pub async fn open_icloud_settings() -> Result<(), String> {
    run_bridge(&["open-icloud-settings"], None)
        .await
        .map(|_| ())
}
