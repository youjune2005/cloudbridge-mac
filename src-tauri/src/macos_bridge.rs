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

#[derive(Debug, Clone, Deserialize)]
struct UploadStateResponse {
    state: String,
    #[serde(default)]
    exists: bool,
    #[serde(default = "default_neg_one")]
    size: i64,
    #[serde(default)]
    is_uploaded: Option<bool>,
    #[serde(default)]
    is_uploading: Option<bool>,
    #[serde(default)]
    upload_error: Option<String>,
    #[serde(default)]
    has_conflicts: Option<bool>,
    #[serde(default)]
    is_excluded: Option<bool>,
}

fn default_neg_one() -> i64 {
    -1
}

#[derive(Debug, Clone)]
pub struct UploadStateInfo {
    pub state: UploadState,
    pub exists: bool,
    pub size: i64,
    pub is_uploaded: Option<bool>,
    pub is_uploading: Option<bool>,
    pub upload_error: Option<String>,
    pub has_conflicts: Option<bool>,
    pub is_excluded: Option<bool>,
}

pub fn format_bytes_human(bytes: u64) -> String {
    let mut val = bytes as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if val < 1024.0 || unit == "TB" {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{val:.1} {unit}")
            };
        }
        val /= 1024.0;
    }
    format!("{bytes} B")
}

impl UploadStateInfo {
    pub fn unsupported() -> Self {
        Self {
            state: UploadState::Unsupported,
            exists: false,
            size: -1,
            is_uploaded: None,
            is_uploading: None,
            upload_error: None,
            has_conflicts: None,
            is_excluded: None,
        }
    }

    pub fn is_actively_uploading(&self) -> bool {
        self.state == UploadState::Uploading || self.is_uploading == Some(true)
    }

    /// UI-9 & R2-BUG-6: 일반 사용자 로그에 내부 필드명 대신 자연스러운 한국어 상태(업로드 오류·충돌 포함)를 제공
    pub fn user_summary(&self) -> String {
        let size_part = if self.size >= 0 {
            format!(" · 크기 {}", format_bytes_human(self.size as u64))
        } else {
            String::new()
        };
        if self.state == UploadState::Error {
            if let Some(err) = self.upload_error.as_deref().filter(|s| !s.is_empty()) {
                return format!("업로드 오류({err}){size_part}");
            }
            if self.is_excluded == Some(true) {
                return format!("클라우드 동기화 제외 항목{size_part}");
            }
            if self.has_conflicts == Some(true) {
                return format!("동기화 충돌 감지{size_part}");
            }
            return format!("업로드 오류{size_part}");
        }
        if self.state == UploadState::Uploaded || self.is_uploaded == Some(true) {
            format!("업로드 완료{size_part}")
        } else if self.is_actively_uploading() {
            format!("업로드 중{size_part}")
        } else if self.state == UploadState::Pending {
            format!("동기화 대기 중{size_part}")
        } else {
            "자동 확인 미지원".to_string()
        }
    }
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
    Error,
}

#[derive(Debug, Clone)]
pub enum SyncGateResult {
    Uploaded(UploadStateInfo),
    Stalled(UploadStateInfo),
    Unsupported(UploadStateInfo),
    Error(UploadStateInfo),
    Cancelled,
    Timeout(UploadStateInfo),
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
    run_bridge_with_timeout(args, stdin_data, Duration::from_secs(25)).await
}

/// R5-BUG-6 (H-2): File Provider XPC가 멈추더라도 취소 불능 영구 행(hang)이 되지 않도록
/// kill_on_drop(true) + 명시적 타임아웃을 강제합니다.
async fn run_bridge_with_timeout(
    args: &[&str],
    stdin_data: Option<&[u8]>,
    timeout: Duration,
) -> Result<String, String> {
    let bin = find_bridge_bin()?;
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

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
            tokio::time::timeout(Duration::from_secs(5), stdin.write_all(bytes))
                .await
                .map_err(|_| "cb-macos-bridge stdin 전달 시간 초과".to_string())?
                .map_err(|e| format!("cb-macos-bridge stdin 전달 실패: {e}"))?;
        }
    }

    let out = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| "cb-macos-bridge 응답 시간 초과 (File Provider 응답 지연)".to_string())?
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

pub async fn is_downloaded_locally_checked(path: &str) -> Option<bool> {
    match run_bridge(&["is-downloaded", path], None).await {
        Ok(out) => serde_json::from_str::<DownloadedResponse>(&out)
            .ok()
            .map(|r| r.downloaded),
        Err(_) => None,
    }
}

pub async fn is_downloaded_locally(path: &str) -> bool {
    is_downloaded_locally_checked(path).await.unwrap_or(false)
}

pub async fn check_upload_state(path: &str, expected_size: Option<i64>) -> UploadStateInfo {
    let exp_str = expected_size.map(|s| s.to_string());
    let args: Vec<&str> = match exp_str.as_deref() {
        Some(s) => vec!["upload-state", path, s],
        None => vec!["upload-state", path],
    };
    match run_bridge(&args, None).await {
        Ok(out) => match serde_json::from_str::<UploadStateResponse>(&out) {
            Ok(resp) => {
                let state = match resp.state.as_str() {
                    "uploaded" => UploadState::Uploaded,
                    "uploading" => UploadState::Uploading,
                    "pending" => UploadState::Pending,
                    "error" => UploadState::Error,
                    _ => UploadState::Unsupported,
                };
                UploadStateInfo {
                    state,
                    exists: resp.exists,
                    size: resp.size,
                    is_uploaded: resp.is_uploaded,
                    is_uploading: resp.is_uploading,
                    upload_error: resp.upload_error,
                    has_conflicts: resp.has_conflicts,
                    is_excluded: resp.is_excluded,
                }
            }
            Err(_) => UploadStateInfo::unsupported(),
        },
        Err(_) => UploadStateInfo::unsupported(),
    }
}

/// Sync Gate 대기 (BE-1, BUG-3, R4-BUG-1):
/// - `isUploaded == true && size == expected_size` 이고 오류·충돌·동기화 제외가 없을 때만 Uploaded 후보로 집계
/// - **R4-BUG-1 (치명 방어):** macOS OneDrive File Provider는 서버 검증에 실패할 파일(`CON.txt`, `trailing_dot.`,
///   선행/후행 공백 등)도 초기 1~3.5초 동안 낙관적으로 `isUploaded=true`를 반환했다가 3.5~4초 뒤에
///   `OneDriveItemError` 또는 `isUploaded=false`로 반전시킴. 따라서 `min_settle_secs` 경과 후
///   `required_uploaded_streak`회 연속 정상 `Uploaded`를 확인하기 전에는 절대 완료로 판정하지 않음!
/// - `isUploading == true` (실제 업로드 진행 중)일 때는 파일 크기가 먼저 고정되더라도 성급히 stalled로 끊지 않고 `hard_timeout_secs`까지 대기
/// - `Pending` 상태(업로드 플래그 꺼짐 + 미완료)가 `stall_secs` 이상 변화 없이 멈춰 있을 때만 Stalled 반환
/// - 로그는 상태 변경 시 + 20초 간격으로만 남겨 과도한 반복 방지
#[allow(clippy::too_many_arguments)]
pub async fn wait_until_uploaded<F, P>(
    path: &str,
    expected_size: Option<i64>,
    min_settle_secs: f64,
    required_uploaded_streak: u32,
    cancel_flag: &Arc<AtomicBool>,
    stall_secs: f64,
    hard_timeout_secs: f64,
    mut log_cb: F,
    mut tick_cb: P,
) -> SyncGateResult
where
    F: FnMut(String),
    P: FnMut(u64, &UploadStateInfo),
{
    let start = Instant::now();
    let mut last_log_elapsed = -100.0_f64;
    let mut last_logged_state: Option<UploadState> = None;
    let mut unsupported_streak = 0_u32;
    let mut uploaded_streak = 0_u32;
    let required_streak = required_uploaded_streak.max(1);
    let settle_secs = min_settle_secs.max(0.0);
    let mut pending_stable_size: Option<i64> = None;
    let mut pending_since = Instant::now();

    let file_name = std::path::Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string());

    // BUG-3 & R4-BUG-1: File Provider가 초기 낙관적 isUploaded=true를 반환하는 구간을 안전하게 넘기기 위해
    // 덮어쓰기/이동 시 최소 1.2초 초기 대기를 수행 (취소 즉시 반응)
    if settle_secs > 0.0 {
        let initial_wait_ms = (settle_secs.min(1.2) * 1000.0).round() as u64;
        let ticks = (initial_wait_ms / 200).max(1);
        for _ in 0..ticks {
            if cancel_flag.load(Ordering::Relaxed) {
                return SyncGateResult::Cancelled;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    while !cancel_flag.load(Ordering::Relaxed) {
        let info = check_upload_state(path, expected_size).await;
        let elapsed = start.elapsed().as_secs_f64();
        tick_cb(elapsed as u64, &info);

        match info.state {
            UploadState::Error => {
                log_cb(format!(
                    "  ❌ 클라우드 동기화 오류 감지: {} ({})",
                    file_name,
                    info.user_summary()
                ));
                return SyncGateResult::Error(info);
            }
            UploadState::Uploaded => {
                // R4-BUG-1: min_settle_secs 이전의 낙관적 Uploaded는 카운트하지 않고 안정화 대기
                if elapsed >= settle_secs {
                    uploaded_streak += 1;
                    if uploaded_streak >= required_streak {
                        return SyncGateResult::Uploaded(info);
                    }
                } else {
                    uploaded_streak = 0;
                }
            }
            UploadState::Unsupported => {
                uploaded_streak = 0;
                unsupported_streak += 1;
                if unsupported_streak >= 3 {
                    return SyncGateResult::Unsupported(info);
                }
            }
            UploadState::Uploading => {
                // BE-1: 실제 업로드 중(isUploading=true)에는 크기 안정만으로 중단하지 않고 hard_timeout까지 대기
                uploaded_streak = 0;
                unsupported_streak = 0;
                pending_stable_size = None;
            }
            UploadState::Pending => {
                uploaded_streak = 0;
                unsupported_streak = 0;
                if info.is_actively_uploading() {
                    pending_stable_size = None;
                } else if pending_stable_size == Some(info.size) && info.exists {
                    if pending_since.elapsed().as_secs_f64() >= stall_secs {
                        log_cb(format!(
                            "  ⏳ 클라우드 반영 확인 지연({}초 경과): {} ({})",
                            elapsed as u64,
                            file_name,
                            info.user_summary()
                        ));
                        return SyncGateResult::Stalled(info);
                    }
                } else {
                    pending_stable_size = Some(info.size);
                    pending_since = Instant::now();
                }
            }
        }

        if elapsed > hard_timeout_secs {
            log_cb(format!(
                "  ⏳ 클라우드 반영 대기 시간 도달({}초): {} ({})",
                elapsed as u64,
                file_name,
                info.user_summary()
            ));
            return SyncGateResult::Timeout(info);
        }

        let state_changed = last_logged_state != Some(info.state);
        if state_changed || (elapsed - last_log_elapsed >= 20.0) {
            log_cb(format!(
                "  ⏳ 클라우드 반영 확인 중... ({}, {}초 경과 · {})",
                file_name,
                elapsed as u64,
                info.user_summary()
            ));
            last_logged_state = Some(info.state);
            last_log_elapsed = elapsed;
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

pub async fn start_hydration(path: &str) -> (bool, String) {
    match run_bridge(&["hydrate", path], None).await {
        Ok(out) => match serde_json::from_str::<EvictResponse>(&out) {
            Ok(r) => (r.ok, r.error),
            Err(e) => (false, format!("Hydrate 응답 파싱 오류: {e}")),
        },
        Err(e) => (false, e),
    }
}

/// BUG-4: 클라우드 전용(dataless) Mode B 파일을 rclone 복사 전에 공식 macOS API로 먼저 내려받아
/// Hydration 도중 발생하는 수십 나노초 mtime 변동(`source file is being updated`) 오류를 예방합니다.
pub async fn wait_until_downloaded<F>(
    path: &str,
    cancel_flag: &Arc<AtomicBool>,
    timeout_secs: f64,
    mut log_cb: F,
) -> Result<(), String>
where
    F: FnMut(String),
{
    if is_downloaded_locally(path).await {
        return Ok(());
    }
    let file_name = std::path::Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string());

    let (ok, err) = start_hydration(path).await;
    if !ok {
        log_cb(format!(
            "  ℹ️ [{file_name}] 사전 다운로드 요청 생략({err}) — 전송 중 직접 읽기를 시도합니다."
        ));
        return Ok(());
    }
    log_cb(format!("  ☁️ Mac으로 임시 다운로드(Hydration) 중: {file_name}"));

    let start = Instant::now();
    let mut last_log = 0.0_f64;
    while !cancel_flag.load(Ordering::Relaxed) {
        if is_downloaded_locally(path).await {
            // Hydration 완료 직후 APFS mtime 메타데이터가 안정화되도록 짧게 대기
            tokio::time::sleep(Duration::from_millis(250)).await;
            return Ok(());
        }
        let elapsed = start.elapsed().as_secs_f64();
        if elapsed >= timeout_secs {
            log_cb(format!(
                "  ⏳ [{file_name}] 사전 다운로드 대기({}초) 초과 — 직접 읽기 폴백 진행",
                elapsed as u64
            ));
            return Ok(());
        }
        if elapsed - last_log >= 15.0 {
            log_cb(format!(
                "  ☁️ Mac 임시 다운로드 진행 중... ({file_name}, {}초 경과)",
                elapsed as u64
            ));
            last_log = elapsed;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    Err("사용자가 전송을 취소했습니다.".to_string())
}

pub async fn open_in_finder(path: &str) -> Result<(), String> {
    run_bridge(&["open-finder", path], None).await.map(|_| ())
}

pub async fn open_icloud_settings() -> Result<(), String> {
    run_bridge(&["open-icloud-settings"], None)
        .await
        .map(|_| ())
}
