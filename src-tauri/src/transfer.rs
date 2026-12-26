use crate::filename_fix;
use crate::macos_bridge::{self, format_bytes_human, SyncGateResult, UploadState};
use crate::rclone::{negotiate_common_hash, FileStat, RcloneClient};
use crate::security;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use tauri::{AppHandle, Emitter};
use tokio::sync::{Mutex, Semaphore};
use unicode_normalization::UnicodeNormalization;

const GB: f64 = 1024.0 * 1024.0 * 1024.0;
const MB: f64 = 1024.0 * 1024.0;
const MAX_VERIFY_RETRIES: usize = 2;
const CANCELLED_ERR_MSG: &str = "사용자가 전송을 취소했습니다.";

static DELAYED_WATCHER_SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();

fn delayed_watcher_semaphore() -> Arc<Semaphore> {
    DELAYED_WATCHER_SEM
        .get_or_init(|| Arc::new(Semaphore::new(4)))
        .clone()
}

/// R5-BUG-1 (C-1): macOS APFS 로컬 브리지뿐 아니라 OneDrive·iCloud Drive Mode A도
/// 대소문자를 구분하지 않으므로(Report.txt == report.txt), 동일 경로 충돌·중복 분리에 일관 적용합니다.
pub fn is_case_insensitive_endpoint(ep: &CloudEndpoint) -> bool {
    ep.is_local_bridge
        || ep.provider.eq_ignore_ascii_case("onedrive")
        || ep.provider.eq_ignore_ascii_case("icloud")
        || ep.fs.eq_ignore_ascii_case("onedrive:")
        || ep.fs.eq_ignore_ascii_case("iclouddrive:")
}

/// R5-BUG-10 (M-1): OneDrive 서버가 동기화를 거부하는 대표적 금지 폴더/파일명 판별
pub fn is_onedrive_invalid_segment(name: &str) -> bool {
    if name.is_empty() || name.starts_with(' ') || name.ends_with(' ') || name.ends_with('.') {
        return true;
    }
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM0"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT0"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

// 적응형 Disk Guard 제어 상수
const HARD_MIN_RESERVE_GB: f64 = 4.0;
const BASE_RESERVE_RATIO: f64 = 0.04;
const BASE_RESERVE_MIN_GB: f64 = 10.0;
const BASE_RESERVE_MAX_GB: f64 = 30.0;
const TIGHT_DISK_RESERVE_RATIO: f64 = 0.65;
const DISK_BATCH_FRACTION: f64 = 0.25;
const TARGET_CYCLE_SECS: f64 = 60.0;
const WARMUP_SPEED_BPS: f64 = 20.0 * MB; // 실측 전 초기 탐색 속도 (20 MB/s ≈ 160 Mbps)
const MIN_EWMA_SAMPLE_BYTES: u64 = 4 * (1024 * 1024); // P0-2 & BE-1: 4 MB 미만 소용량 핸드셰이크 노이즈 제외
const MIN_VALID_SPEED_BPS: f64 = 2.0 * MB; // 비정상 정체/취소 샘플(0.5 MB/s 등)이 한도를 0.25 GB에 고정하지 않도록 차단
const EWMA_ALPHA: f64 = 0.4;
const MIN_BATCH_GB: f64 = 0.25;
const MAX_BATCH_GB: f64 = 16.0;
const MAX_FILES_PER_BRIDGE_BATCH: usize = 150;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudEndpoint {
    pub key: String,
    pub provider: String, // "gdrive" | "onedrive" | "icloud"
    pub label: String,
    #[serde(default)]
    pub detail_name: Option<String>,
    pub fs: String,
    pub is_local_bridge: bool,
    pub local_root: Option<String>,
    pub api_fallback_fs: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferItem {
    pub name: String,
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
    #[serde(default)]
    pub mod_time: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_reserve_gb() -> f64 {
    15.0
}

fn default_batch_gb() -> f64 {
    4.0
}

fn default_conflict_policy() -> String {
    "skip".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskGuardConfig {
    #[serde(default = "default_reserve_gb")]
    pub reserve_gb: f64,
    #[serde(default = "default_batch_gb")]
    pub batch_gb: f64,
    pub force_evict_after_read: bool,
    pub auto_fallback_mode_a: bool,
    #[serde(default = "default_true")]
    pub fix_korean_filenames: bool,
    #[serde(default = "default_true")]
    pub verify_before_delete: bool,
    #[serde(default = "default_true")]
    pub auto_tune: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptiveDiskGuardPlan {
    pub free_bytes: u64,
    pub total_bytes: u64,
    pub reserve_bytes: u64,
    pub avail_buffer_bytes: u64,
    pub batch_limit_bytes: u64,
    pub max_files_per_batch: usize,
    pub speed_bps: f64,
    pub speed_measured: bool,
    pub disk_multiplier: u64,
    pub remaining_bytes: u64,
    pub remaining_files: usize,
}

/// 실시간 EWMA(지수이동평균) 네트워크 처리량 갱신기 (P0-2 & BE-1: 소용량 노이즈 및 비정상 저속 샘플 차단)
pub fn update_ewma_speed(prev_bps: Option<f64>, bytes: u64, elapsed_secs: f64) -> Option<f64> {
    if bytes < MIN_EWMA_SAMPLE_BYTES || elapsed_secs < 0.25 {
        return prev_bps;
    }
    let raw_speed = bytes as f64 / elapsed_secs;
    if raw_speed < MIN_VALID_SPEED_BPS {
        return prev_bps;
    }
    let sample = raw_speed.clamp(MIN_VALID_SPEED_BPS, 2000.0 * MB);
    let next = match prev_bps {
        Some(prev) if prev >= MIN_VALID_SPEED_BPS => EWMA_ALPHA * sample + (1.0 - EWMA_ALPHA) * prev,
        _ => sample,
    };
    Some(next)
}

/// Mac SSD 여유/전체 용량 + 실측 인터넷 속도(EWMA) + 전송 파일 규모를 수식으로 종합해
/// 최적의 SSD 최소 여유(reserve)와 최대 배치 한도(batch_limit)를 자동 산출합니다.
/// P0-2: 작은 선택(14 B / 1 MB) 때문에 한도가 0.25 GB로 떨어지지 않도록 single-shot 덮어쓰기를 제거하고,
/// 디스크/속도 기준 한도를 유지합니다 (작은 큐는 make_next_batch에서 자연스럽게 한 배치로 처리).
pub fn compute_adaptive_plan(
    free_bytes: u64,
    total_bytes: u64,
    measured_speed_bps: Option<f64>,
    remaining_bytes: u64,
    remaining_files: usize,
    disk_multiplier: u64,
) -> AdaptiveDiskGuardPlan {
    let mult = disk_multiplier.max(1);
    let free_f = free_bytes as f64;
    let total_f = if total_bytes > 0 {
        total_bytes as f64
    } else {
        free_f.max(256.0 * GB)
    };

    let r_base =
        (total_f * BASE_RESERVE_RATIO).clamp(BASE_RESERVE_MIN_GB * GB, BASE_RESERVE_MAX_GB * GB);
    let r_tight = (free_f * TIGHT_DISK_RESERVE_RATIO).max(HARD_MIN_RESERVE_GB * GB);
    let reserve_bytes = r_base.min(r_tight).round().max(0.0) as u64;

    let avail_buffer_bytes = free_bytes.saturating_sub(reserve_bytes) / mult;
    let avail_f = avail_buffer_bytes as f64;
    let b_disk = avail_f * DISK_BATCH_FRACTION;

    let (speed_bps, speed_measured) = match measured_speed_bps {
        Some(v) if v >= MIN_VALID_SPEED_BPS => (v, true),
        _ => (WARMUP_SPEED_BPS, false),
    };
    let b_net = (speed_bps * TARGET_CYCLE_SECS).clamp(MIN_BATCH_GB * GB, MAX_BATCH_GB * GB);

    let avg_file = if remaining_files > 0 && remaining_bytes > 0 {
        remaining_bytes as f64 / remaining_files as f64
    } else {
        0.0
    };
    let target_with_avg = b_net.max((avg_file * 2.0).min(b_disk));
    let b_opt = b_disk.min(target_with_avg);

    let batch_limit_bytes = if avail_buffer_bytes == 0 {
        0
    } else {
        let lo = (MIN_BATCH_GB * GB).min(avail_f);
        let hi = (MAX_BATCH_GB * GB).min(avail_f);
        b_opt.clamp(lo, hi).round() as u64
    };

    AdaptiveDiskGuardPlan {
        free_bytes,
        total_bytes: if total_bytes > 0 {
            total_bytes
        } else {
            total_f as u64
        },
        reserve_bytes,
        avail_buffer_bytes,
        batch_limit_bytes,
        max_files_per_batch: MAX_FILES_PER_BRIDGE_BATCH,
        speed_bps,
        speed_measured,
        disk_multiplier: mult,
        remaining_bytes,
        remaining_files,
    }
}

/// R3-BUG-7: 대용량 클라우드 전용(dataless) 파일 사전 Hydration 대기 시간을 파일 크기에 비례해 산출 (최소 180초 ~ 최대 1800초)
pub fn hydration_timeout_secs(file_size: u64) -> f64 {
    let size_mb = file_size as f64 / MB;
    (180.0 + size_mb * 1.5).clamp(180.0, 1800.0)
}

/// R3-BUG-2: Google Drive 로컬 브리지(`My Drive/` 또는 `내 드라이브/` 하위 마운트) 경로를
/// Mode A(`gdrive:` 루트 = 내 드라이브) 상대 경로로 안전 변환합니다.
/// 공유 드라이브(`Shared drives/` 등)나 매핑 불가 경로는 `None`을 반환해 오경로 우회를 차단합니다.
pub fn map_bridge_rel_to_api_fallback(
    ep: &CloudEndpoint,
    rel: &str,
) -> Option<(String, Option<String>)> {
    let clean = rel.trim_matches('/');
    if clean.is_empty() {
        return None;
    }
    if !ep.is_local_bridge {
        return Some((clean.to_string(), None));
    }
    if ep.provider == "gdrive" {
        let (first, rest) = clean.split_once('/')?;
        let first_nfc: String = first.nfc().collect();
        if first_nfc == "My Drive" || first_nfc == "내 드라이브" {
            let clean_rest = rest.trim_matches('/');
            if clean_rest.is_empty() {
                None
            } else {
                Some((clean_rest.to_string(), Some(first.to_string())))
            }
        } else {
            None
        }
    } else {
        Some((clean.to_string(), None))
    }
}

/// P13: 로컬 브리지 Disk Guard 배수(×1 vs ×2) 정밀 판정.
/// - 단방향 Mode B: ×1 (한쪽만 Mac 로컬 디스크 사용)
/// - 양방향 Mode B + 출발지 중 클라우드 전용(dataless) 파일 존재: ×2 (출발 임시 다운로드 + 도착 쓰기 공간 동시 확보)
/// - 양방향 Mode B + 모든 출발 파일이 이미 Mac 로컬에 존재(동일 APFS 볼륨): ×1 (추가 소요 공간은 도착 쓰기 기준)
pub fn determine_bridge_disk_multiplier(
    src_is_bridge: bool,
    dst_is_bridge: bool,
    any_src_dataless: bool,
    same_volume: bool,
) -> (u64, &'static str) {
    if !src_is_bridge || !dst_is_bridge {
        (1, "단방향 Mode B")
    } else if any_src_dataless {
        (2, "양방향 Mode B · 클라우드 전용 출발 파일 임시 다운로드 공간 포함")
    } else if same_volume {
        (1, "양방향 Mode B · 출발 파일 이미 로컬 존재(도착 쓰기 기준)")
    } else {
        (2, "양방향 Mode B · 서로 다른 볼륨 동시 버퍼 확보")
    }
}

/// R4-BUG-1 & R5-BUG-2 (C-2 + 실전 프로브 1 확인): macOS File Provider별 Sync Gate 안정화 대기 및 연속 확인 횟수.
/// - 실전 프로브 1 확인: 동일 크기 덮어쓰기 직후 iCloud(t=0.02s)와 OneDrive(t=0.32s) 모두 일시적으로
///   기존 버전의 stale `isUploaded=true`를 반환했다가 곧바로 `isUploading=true`로 반전됨.
/// - OneDrive 이동: 4.5초 안정화 + 연속 2회 확인 (서버 거부 반전 + 덮어쓰기 플래시 모두 차단).
/// - 기타 Mode B 이동 덮어쓰기: 3.0초 안정화 + 연속 2회 확인, 신규 파일 이동: 1.5초 + 연속 2회 확인.
/// - 복사 모드: 덮어쓰기 2.5초 + 연속 2회, OneDrive 신규 1.5초 + 연속 2회, 기타 신규 0.5초 + 1회.
pub fn sync_gate_settle_policy(move_mode: bool, existed_before: bool, provider: &str) -> (f64, u32) {
    if move_mode {
        if provider == "onedrive" {
            (4.5, 2)
        } else if existed_before {
            (3.0, 2)
        } else {
            (1.5, 2)
        }
    } else if existed_before {
        (2.5, 2)
    } else if provider == "onedrive" {
        (1.5, 2)
    } else {
        (0.5, 1)
    }
}

/// Sync Gate 대기 임계값 계산 (BE-1):
/// - 복사: iCloud 등 File Provider는 실제 업로드(isUploading=true) 중에도 로컬 크기가 먼저 고정되므로
///   12초 만에 성급히 지연 처리하지 않고 충분한 확인 창(iCloud 60초~, 기타 45초~)을 부여.
///   진짜 멈춤(Pending 지속)만 stall_secs에서 조기 분리하며, 지연 시 Evict 생략 후 백그라운드 후속 감시.
/// - 이동: 원본 보호를 위해 충분한 반영 대기(최대 600초, 3600초 무한 대기 금지). 지연 시 원본 보존.
pub fn sync_gate_timeouts(file_size: u64, move_mode: bool, provider: &str) -> (f64, f64) {
    let size_mb = file_size as f64 / MB;
    let is_icloud = provider == "icloud";
    if move_mode {
        if is_icloud {
            let stall = (75.0 + size_mb * 1.5).clamp(75.0, 300.0);
            let hard = (150.0 + size_mb * 2.5).clamp(150.0, 600.0);
            (stall, hard)
        } else {
            let stall = (60.0 + size_mb * 1.5).clamp(60.0, 300.0);
            let hard = (120.0 + size_mb * 2.0).clamp(120.0, 600.0);
            (stall, hard)
        }
    } else if is_icloud {
        let stall = (35.0 + size_mb * 0.5).clamp(35.0, 90.0);
        let hard = (60.0 + size_mb * 1.2).clamp(60.0, 180.0);
        (stall, hard)
    } else {
        let stall = (25.0 + size_mb * 0.5).clamp(25.0, 75.0);
        let hard = (45.0 + size_mb * 1.0).clamp(45.0, 150.0);
        (stall, hard)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TransferRequest {
    pub src: CloudEndpoint,
    pub dst: CloudEndpoint,
    pub items: Vec<TransferItem>,
    pub dst_dir: String,
    pub move_mode: bool,
    pub guard: DiskGuardConfig,
    #[serde(default = "default_conflict_policy")]
    pub conflict_policy: String, // "skip" | "overwrite" | "rename"
}

#[derive(Debug, Clone, Serialize)]
pub struct TransferProgressEvent {
    pub done: usize,
    pub total: usize,
    pub percent: u8,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransferStageEvent {
    pub stage: String, // "copy" | "verify" | "sync_gate" | "commit" | "done" | "cancelled" | "failed" | "idle"
    pub detail: String,
    pub skipped_stages: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransferDstUpdatedEvent {
    pub dst_fs: String,
    pub dst_dir: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DelayedSyncResolvedEvent {
    pub dst_fs: String,
    pub dst_dir: String,
    pub dst_rel: String,
    pub evicted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreatedDstRecord {
    pub rel_path: String,
    pub existed_before: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerificationItemRecord {
    pub src_rel: String,
    pub dst_rel: String,
    pub is_dir: bool,
    pub size: i64,
    pub verified: bool,
    pub method: String,
    pub hash_algo: Option<String>,
    pub hash_short: Option<String>,
    pub source_action: String,    // "deleted" | "protected" | "kept"
    pub cloud_sync_state: String, // "confirmed" | "delayed" | "unsupported" | "na"
    pub skipped: bool,
    pub kept_local_after_evict: bool,
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransferReport {
    pub report_kind: String, // "verified_move" | "copy" | "move"
    pub move_mode: bool,
    pub verified_move_enabled: bool,
    pub hash_algo: Option<String>,
    pub total_files: usize,
    pub total_dirs: usize,
    pub dir_completed_count: usize,
    pub dir_deleted_count: usize,
    pub completed_count: usize,
    pub verified_count: usize,
    pub hash_verified_count: usize,
    pub size_verified_count: usize,
    pub cloud_confirmed_count: usize,
    pub cloud_delayed_count: usize,
    pub cloud_error_count: usize,
    pub skipped_count: usize,
    pub deleted_count: usize,
    pub protected_count: usize,
    pub evict_kept_local_count: usize,
    pub total_bytes: u64,
    pub items: Vec<VerificationItemRecord>,
}

impl TransferReport {
    fn new(move_mode: bool, verified_move_enabled: bool, hash_algo: Option<String>) -> Self {
        let report_kind = if verified_move_enabled {
            "verified_move"
        } else if move_mode {
            "move"
        } else {
            "copy"
        };
        Self {
            report_kind: report_kind.to_string(),
            move_mode,
            verified_move_enabled,
            hash_algo,
            total_files: 0,
            total_dirs: 0,
            dir_completed_count: 0,
            dir_deleted_count: 0,
            completed_count: 0,
            verified_count: 0,
            hash_verified_count: 0,
            size_verified_count: 0,
            cloud_confirmed_count: 0,
            cloud_delayed_count: 0,
            cloud_error_count: 0,
            skipped_count: 0,
            deleted_count: 0,
            protected_count: 0,
            evict_kept_local_count: 0,
            total_bytes: 0,
            items: Vec::new(),
        }
    }

    fn total_items(&self) -> usize {
        self.total_files + self.total_dirs
    }

    fn push(&mut self, rec: VerificationItemRecord) {
        // B4 & R5-BUG-10 (M-4): 빈 폴더 작업은 total_dirs / dir_completed_count / dir_deleted_count에만 집계해
        // 파일 카운트(total_files / completed_count / deleted_count / verified_count)와 이중 집계를 완전히 차단
        if rec.is_dir {
            self.total_dirs += 1;
            if rec.skipped {
                self.skipped_count += 1;
            } else {
                self.dir_completed_count += 1;
            }
            match rec.source_action.as_str() {
                "deleted" => self.dir_deleted_count += 1,
                "protected" => self.protected_count += 1,
                _ => {}
            }
            self.items.push(rec);
            return;
        }

        self.total_files += 1;
        if rec.size > 0 {
            self.total_bytes = self.total_bytes.saturating_add(rec.size as u64);
        }
        if rec.skipped {
            self.skipped_count += 1;
        } else if self.verified_move_enabled {
            if rec.verified {
                self.completed_count += 1;
            }
        } else if !matches!(
            rec.cloud_sync_state.as_str(),
            "delayed" | "unsupported" | "error"
        ) {
            // UI-8, BE-6 & R5-BUG-2: 복사 모드에서 반영 지연/미지원/업로드 오류 항목은 완료와 이중 집계하지 않음
            self.completed_count += 1;
        }
        if rec.verified {
            self.verified_count += 1;
            // 해시 일치 시 크기 검사도 함께 통과했으므로 해시·크기 카운트를 모두 증가
            if rec.hash_short.is_some() {
                self.hash_verified_count += 1;
                self.size_verified_count += 1;
            } else {
                self.size_verified_count += 1;
            }
        }
        match rec.cloud_sync_state.as_str() {
            "confirmed" => self.cloud_confirmed_count += 1,
            "delayed" | "unsupported" => self.cloud_delayed_count += 1,
            "error" => self.cloud_error_count += 1,
            _ => {}
        }
        if rec.kept_local_after_evict {
            self.evict_kept_local_count += 1;
        }
        match rec.source_action.as_str() {
            "deleted" => self.deleted_count += 1,
            "protected" => self.protected_count += 1,
            _ => {}
        }
        self.items.push(rec);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TransferFinishedEvent {
    pub ok: bool,
    pub cancelled: bool,
    pub move_mode: bool,
    pub result_status: String, // "ok" | "skipped_only" | "delayed" | "protected" | "cancelled" | "failed"
    pub message: String,
    pub report: Option<TransferReport>,
    pub dst_endpoint: Option<CloudEndpoint>,
    pub created_dst_paths: Vec<CreatedDstRecord>,
    pub created_dst_dirs: Vec<String>,
}

#[derive(Debug, Clone)]
struct FileTask {
    src_rel: String,
    dst_rel: String,
    size: u64,
    raw_size: i64,
    origin_dir: Option<String>,
    existed_before: bool,
}

/// P0-3 & BUG-8: 빈 폴더(또는 선택된 폴더/중첩 빈 폴더) 생성·검증용 작업 단위
#[derive(Debug, Clone)]
struct DirTask {
    origin_dir: String,
    src_rel: String,
    dst_rel: String,
    is_empty_dir: bool,
    existed_before: bool,
}

/// BUG-3, BUG-9 & R5-BUG-5: Case 2(Mode B 도착) 쓰기 완료 후 Sync Gate·Evict·원본 보호에 필요한 컨텍스트
struct WrittenBridgeRecord {
    task: FileTask,
    dst_local: std::path::PathBuf,
    local_verify: Option<VerifyOutcome>,
    existed_before: bool,
    src_local: Option<std::path::PathBuf>,
    was_src_local: bool,
    /// R5-BUG-5: 무결성 검증 비활성 이동에서도 삭제 직전 원본 변경(TOCTOU)을 차단하기 위한 사전 스냅샷
    pre_copy_src_freshness: Option<(i64, String)>,
}

#[derive(Debug, Clone)]
pub struct VerifyOutcome {
    pub passed: bool,
    pub method: String,
    pub hash_algo: Option<String>,
    pub hash_short: Option<String>,
    pub verified_size: i64,
    pub verified_src_mod_time: String,
    pub reason: String,
}

/// P0-1 & S-09: 직전 취소된 전송의 (dst_fs, 새로 만든 파일 집합, 새로 만든 폴더 집합)
type CancelledDstAllowlist = Option<(String, HashSet<String>, HashSet<String>)>;

#[derive(Clone)]
pub struct TransferController {
    pub running: Arc<AtomicBool>,
    pub cancel_flag: Arc<AtomicBool>,
    pub active_job_id: Arc<Mutex<Option<i64>>>,
    pub ewma_speed_bps: Arc<Mutex<Option<f64>>>,
    /// S-09 & P0-1: 직전 취소된 전송에서 실제 새로 생성된 도착지 (dst_fs, 파일 집합, 폴더 집합) 서버 측 화이트리스트
    pub last_cancelled_dst: Arc<Mutex<CancelledDstAllowlist>>,
}

impl TransferController {
    pub fn new() -> Self {
        Self {
            running: Arc::new(AtomicBool::new(false)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            active_job_id: Arc::new(Mutex::new(None)),
            ewma_speed_bps: Arc::new(Mutex::new(None)),
            last_cancelled_dst: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn clear_cancelled_dst(&self) {
        *self.last_cancelled_dst.lock().await = None;
    }

    pub async fn record_cancelled_dst(
        &self,
        dst_fs: String,
        files: HashSet<String>,
        created_dirs: HashSet<String>,
    ) {
        if files.is_empty() && created_dirs.is_empty() {
            *self.last_cancelled_dst.lock().await = None;
        } else {
            *self.last_cancelled_dst.lock().await = Some((dst_fs, files, created_dirs));
        }
    }

    /// S-09 & P0-1: WebView가 요청한 잔여 정리 경로가 실제로 직전 취소된 전송에서 백엔드가 새로 생성한 파일인지 검증하고,
    /// 이번 전송이 새로 만든 폴더 목록(형제·기존 폴더 절대 제외)과 함께 1회 소비
    pub async fn authorize_cancelled_cleanup(
        &self,
        dst_fs: &str,
        requested: &[String],
    ) -> Result<(Vec<String>, Vec<String>), String> {
        let mut guard = self.last_cancelled_dst.lock().await;
        let Some((recorded_fs, recorded_files, recorded_dirs)) = guard.as_ref() else {
            return Err("정리할 수 있는 취소된 전송 기록이 없습니다.".to_string());
        };
        if recorded_fs != dst_fs {
            return Err("취소된 전송의 도착 드라이브와 일치하지 않습니다.".to_string());
        }
        let mut authorized_files = Vec::with_capacity(requested.len());
        for raw in requested {
            let clean = security::validate_rel_path(raw, false)?;
            if !recorded_files.contains(&clean) {
                return Err(format!(
                    "직전 취소된 전송에서 생성된 파일이 아니므로 삭제할 수 없습니다: {clean}"
                ));
            }
            authorized_files.push(clean);
        }
        let mut authorized_dirs: Vec<String> = recorded_dirs.iter().cloned().collect();
        authorized_dirs.sort_by_key(|d| std::cmp::Reverse(d.len()));
        *guard = None;
        Ok((authorized_files, authorized_dirs))
    }

    pub async fn get_ewma_speed(&self) -> Option<f64> {
        *self.ewma_speed_bps.lock().await
    }

    pub async fn set_ewma_speed(&self, val: Option<f64>) {
        *self.ewma_speed_bps.lock().await = val;
    }

    pub async fn record_throughput(&self, bytes: u64, elapsed_secs: f64) -> Option<f64> {
        if self.cancel_flag.load(Ordering::Relaxed) {
            return self.get_ewma_speed().await;
        }
        let mut guard = self.ewma_speed_bps.lock().await;
        let next = update_ewma_speed(*guard, bytes, elapsed_secs);
        *guard = next;
        next
    }

    pub async fn cancel(&self, rclone: &RcloneClient) {
        self.cancel_flag.store(true, Ordering::Relaxed);
        let job_opt = *self.active_job_id.lock().await;
        if let Some(jobid) = job_opt {
            rclone.stop_job(jobid).await;
        }
    }
}

/// 전송 컨텍스트 묶음 (중복 인자 제거 및 iCloud 연결 폴더 안전 해석 일원화)
struct TransferCtx<'a> {
    app: &'a AppHandle,
    rclone: &'a RcloneClient,
    ctrl: &'a TransferController,
    skipped_stages: &'a [String],
}

/// 전송 경로의 실제 rclone 대상(fs, is_bridge, case_insensitive)
#[derive(Clone, Copy)]
struct FsRef<'a> {
    fs: &'a str,
    is_local_bridge: bool,
    case_insensitive: bool,
}

impl<'a> FsRef<'a> {
    fn from_endpoint(ep: &'a CloudEndpoint) -> Self {
        Self {
            fs: &ep.fs,
            is_local_bridge: ep.is_local_bridge,
            case_insensitive: is_case_insensitive_endpoint(ep),
        }
    }

    fn resolve(&self, rel: &str) -> (String, String) {
        security::resolve_bridge_rclone_target(self.fs, self.is_local_bridge, rel)
    }
}

struct SourceDeleteMeta {
    size: i64,
    verified: bool,
    method: String,
    hash_algo: Option<String>,
    hash_short: Option<String>,
    cloud_sync_state: String,
    kept_local_after_evict: bool,
    note: String,
    log_prefix: String,
    /// R4-BUG-2 (TOCTOU 방어): 원본 삭제 직전 출발지 파일의 (크기, ModTime) 변동 여부를 재확인
    src_freshness_guard: Option<(i64, String)>,
}

fn emit_log(app: &AppHandle, msg: impl Into<String>) {
    let _ = app.emit("transfer-log", msg.into());
}

fn calc_percent(done: usize, total: usize, stage_frac: f64) -> u8 {
    if total == 0 {
        return 0;
    }
    let raw = (((done as f64 + stage_frac) / total as f64) * 100.0).round() as i64;
    raw.clamp(0, 99) as u8
}

fn emit_progress(
    app: &AppHandle,
    done: usize,
    total: usize,
    percent: u8,
    msg: impl Into<String>,
) {
    let _ = app.emit(
        "transfer-progress",
        TransferProgressEvent {
            done,
            total,
            percent,
            message: msg.into(),
        },
    );
}

fn emit_stage(app: &AppHandle, stage: &str, detail: impl Into<String>, skipped: &[String]) {
    let _ = app.emit(
        "transfer-stage",
        TransferStageEvent {
            stage: stage.to_string(),
            detail: detail.into(),
            skipped_stages: skipped.to_vec(),
        },
    );
}

fn emit_disk_guard_plan(app: &AppHandle, plan: &AdaptiveDiskGuardPlan) {
    let _ = app.emit("disk-guard-plan", plan.clone());
}

fn emit_dst_updated(app: &AppHandle, dst_fs: &str, dst_dir: &str) {
    let _ = app.emit(
        "transfer-dst-updated",
        TransferDstUpdatedEvent {
            dst_fs: dst_fs.to_string(),
            dst_dir: dst_dir.to_string(),
        },
    );
}

fn short_hash(hash: &str) -> String {
    hash.chars().take(10).collect()
}

fn basename(rel: &str) -> String {
    Path::new(rel)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| rel.to_string())
}

/// R2-BUG-4: macOS Finder가 자동 생성하는 .DS_Store 메타 파일만 정밀 판별 (.env/.gitignore 등 사용자 숨김 파일은 절대 건드리지 않음)
fn is_macos_ds_store(rel: &str) -> bool {
    Path::new(rel).file_name().and_then(|s| s.to_str()) == Some(".DS_Store")
}

/// R2-BUG-2: 도착지 충돌 추적용 키 정규화 (로컬 브리지 APFS에서는 NFC + 대소문자 미구분)
fn normalize_dst_key(rel: &str, case_insensitive: bool) -> String {
    let nfc: String = rel.trim_matches('/').nfc().collect();
    if case_insensitive {
        nfc.to_lowercase()
    } else {
        nfc
    }
}

/// R2-BUG-1: 취소 시 도착지 잔여 정리 목록에서 (1) 기존 파일과 (2) 출발지 원본이 이미 삭제 확정(committed)된
/// 이동 파일을 완전히 제외해 유일 사본 삭제(데이터 유실)를 원천 차단합니다.
pub fn filter_safe_cancel_remnants(
    created: Vec<CreatedDstRecord>,
    committed_dsts: &HashSet<String>,
) -> Vec<CreatedDstRecord> {
    created
        .into_iter()
        .filter(|c| !c.existed_before && !committed_dsts.contains(&c.rel_path))
        .collect()
}

/// R4-BUG-6: 취소 시 신규 생성된 도착 폴더 중 이미 커밋된 파일(원본 삭제 완료)을 품고 있는 상위 폴더를 제외합니다.
pub fn filter_cleanable_cancel_dirs(
    created_dirs: &HashSet<String>,
    committed_dsts: &HashSet<String>,
) -> Vec<String> {
    let mut dirs: Vec<String> = created_dirs
        .iter()
        .filter(|d| {
            let prefix = format!("{d}/");
            !committed_dsts
                .iter()
                .any(|c| c == *d || c.starts_with(&prefix))
        })
        .cloned()
        .collect();
    dirs.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    dirs
}

/// R4-BUG-2 (TOCTOU 방어): 검증 완료 이후 원본 삭제 직전 시점에 출발지 파일이 외부에서 수정/대체되었는지 검사합니다.
pub fn is_source_unchanged(
    live: Option<&FileStat>,
    expected_size: i64,
    expected_mod_time: &str,
) -> Result<(), String> {
    let Some(st) = live else {
        return Err("출발지 파일이 이미 사라졌거나 이동되어 삭제를 생략합니다.".to_string());
    };
    if st.is_dir {
        return Err("출발지 경로가 폴더로 변경되어 삭제를 차단합니다.".to_string());
    }
    if expected_size >= 0 && st.size != expected_size {
        return Err(format!(
            "검증 이후 출발지 파일 크기가 변경됨 ({expected_size} B → {} B) — 최신 원본을 보호합니다.",
            st.size
        ));
    }
    if !expected_mod_time.is_empty() && !st.mod_time.is_empty() && st.mod_time != expected_mod_time {
        return Err("검증 이후 출발지 파일이 수정됨(ModTime 변경) — 최신 원본을 보호합니다.".to_string());
    }
    Ok(())
}

/// R4-BUG-3: Google Drive처럼 동일 경로에 파일(`same_name`)과 폴더(`same_name/child.txt`)가 공존하는 경우,
/// macOS POSIX/APFS 충돌(`EISDIR`/`ENOTDIR`)을 방지하기 위해 파일 쪽 도착 경로를 자동 분리합니다.
fn resolve_file_dir_path_collisions(
    tasks: &mut [FileTask],
    dir_tasks: &[DirTask],
    case_insensitive: bool,
) -> Vec<(String, String)> {
    let mut dir_keys: HashSet<String> = HashSet::new();
    for dt in dir_tasks {
        let mut cur = dt.dst_rel.as_str();
        while !cur.is_empty() {
            dir_keys.insert(normalize_dst_key(cur, case_insensitive));
            match cur.rsplit_once('/') {
                Some((p, _)) => cur = p,
                None => break,
            }
        }
    }
    for t in tasks.iter() {
        let mut cur = t.dst_rel.as_str();
        while let Some((p, _)) = cur.rsplit_once('/') {
            dir_keys.insert(normalize_dst_key(p, case_insensitive));
            cur = p;
        }
    }

    let mut occupied: HashSet<String> = dir_keys.clone();
    for t in tasks.iter() {
        let k = normalize_dst_key(&t.dst_rel, case_insensitive);
        if !dir_keys.contains(&k) {
            occupied.insert(k);
        }
    }

    let mut renamed = Vec::new();
    for t in tasks.iter_mut() {
        let k = normalize_dst_key(&t.dst_rel, case_insensitive);
        if dir_keys.contains(&k) {
            let old = t.dst_rel.clone();
            let new_dst = filename_fix::deduplicate_dst_path_ex(&old, &mut occupied, case_insensitive);
            if new_dst != old {
                t.dst_rel = new_dst.clone();
                renamed.push((old, new_dst));
            }
        }
    }
    renamed
}

async fn ep_copy_file(
    rclone: &RcloneClient,
    src: FsRef<'_>,
    src_rel: &str,
    dst: FsRef<'_>,
    dst_rel: &str,
    ignore_times: bool,
) -> Result<i64, String> {
    let (s_fs, s_rel) = src.resolve(src_rel);
    let (d_fs, d_rel) = dst.resolve(dst_rel);
    rclone
        .copy_file_opts(&s_fs, &s_rel, &d_fs, &d_rel, ignore_times)
        .await
}

async fn ep_move_file(
    rclone: &RcloneClient,
    src: FsRef<'_>,
    src_rel: &str,
    dst: FsRef<'_>,
    dst_rel: &str,
    ignore_times: bool,
) -> Result<i64, String> {
    let (s_fs, s_rel) = src.resolve(src_rel);
    let (d_fs, d_rel) = dst.resolve(dst_rel);
    rclone
        .move_file_opts(&s_fs, &s_rel, &d_fs, &d_rel, ignore_times)
        .await
}

/// BUG-4 Layer 2: macOS File Provider Hydration 직후 수십 나노초 mtime 변동으로 rclone이
/// `source file is being updated` 오류를 낸 경우, 안정화 대기 후 1회 안전 재시도합니다.
async fn ep_copy_file_and_wait(
    ctx: &TransferCtx<'_>,
    src: FsRef<'_>,
    src_rel: &str,
    dst: FsRef<'_>,
    dst_rel: &str,
    ignore_times: bool,
) -> Result<(), String> {
    let jobid = ep_copy_file(ctx.rclone, src, src_rel, dst, dst_rel, ignore_times).await?;
    match wait_job(ctx.rclone, ctx.ctrl, jobid).await {
        Ok(()) => Ok(()),
        Err(e)
            if src.is_local_bridge
                && !ctx.ctrl.cancel_flag.load(Ordering::Relaxed)
                && e.contains("source file is being updated") =>
        {
            emit_log(
                ctx.app,
                format!(
                    "  ℹ️ [{}] 클라우드 파일 임시 다운로드 직후 메타데이터 안정화 대기 후 재시도...",
                    basename(dst_rel)
                ),
            );
            tokio::time::sleep(Duration::from_millis(600)).await;
            let retry_id = ep_copy_file(ctx.rclone, src, src_rel, dst, dst_rel, true).await?;
            wait_job(ctx.rclone, ctx.ctrl, retry_id).await
        }
        Err(e) => Err(e),
    }
}

async fn ep_move_file_and_wait(
    ctx: &TransferCtx<'_>,
    src: FsRef<'_>,
    src_rel: &str,
    dst: FsRef<'_>,
    dst_rel: &str,
    ignore_times: bool,
) -> Result<(), String> {
    let jobid = ep_move_file(ctx.rclone, src, src_rel, dst, dst_rel, ignore_times).await?;
    match wait_job(ctx.rclone, ctx.ctrl, jobid).await {
        Ok(()) => Ok(()),
        Err(e)
            if src.is_local_bridge
                && !ctx.ctrl.cancel_flag.load(Ordering::Relaxed)
                && e.contains("source file is being updated") =>
        {
            emit_log(
                ctx.app,
                format!(
                    "  ℹ️ [{}] 클라우드 파일 임시 다운로드 직후 메타데이터 안정화 대기 후 재시도...",
                    basename(dst_rel)
                ),
            );
            tokio::time::sleep(Duration::from_millis(600)).await;
            let retry_id = ep_move_file(ctx.rclone, src, src_rel, dst, dst_rel, true).await?;
            wait_job(ctx.rclone, ctx.ctrl, retry_id).await
        }
        Err(e) => Err(e),
    }
}

/// BUG-2 & R5-BUG-1: 출발지·도착지가 논리 경로(NFC/APFS·OneDrive·iCloud 대소문자 포함) 또는 실제 로컬 inode 기준으로 동일 파일인지 검사
fn assert_not_same_target(
    req: &TransferRequest,
    src_rel: &str,
    dst_rel: &str,
) -> Result<(), String> {
    let both_local = req.src.is_local_bridge && req.dst.is_local_bridge;
    let same_ci =
        is_case_insensitive_endpoint(&req.src) && is_case_insensitive_endpoint(&req.dst);
    if security::is_same_destination_ex(&req.src.fs, src_rel, &req.dst.fs, dst_rel, same_ci) {
        return Err(
            "출발지와 도착지가 동일한 파일입니다. 데이터 보호를 위해 자기 덮어쓰기/삭제를 차단했습니다."
                .to_string(),
        );
    }
    if both_local {
        if let (Some(sr), Some(dr)) = (req.src.local_root.as_deref(), req.dst.local_root.as_deref())
        {
            if let (Ok(sp), Ok(dp)) = (
                security::resolve_safe_local_path(sr, src_rel, false),
                security::resolve_safe_local_path(dr, dst_rel, false),
            ) {
                if security::is_same_local_file(&sp, &dp) {
                    return Err(
                        "출발지와 도착지가 macOS 파일시스템상 동일한 파일(inode)입니다. 데이터 보호를 위해 전송을 차단했습니다."
                            .to_string(),
                    );
                }
            }
        }
    }
    Ok(())
}

async fn ep_stat_file(
    rclone: &RcloneClient,
    ep: FsRef<'_>,
    rel: &str,
    hash_type: Option<&str>,
) -> Result<Option<FileStat>, String> {
    let (e_fs, e_rel) = ep.resolve(rel);
    rclone.stat_file(&e_fs, &e_rel, hash_type).await
}

async fn ep_stat_any(
    rclone: &RcloneClient,
    ep: FsRef<'_>,
    rel: &str,
) -> Result<Option<FileStat>, String> {
    let (e_fs, e_rel) = ep.resolve(rel);
    rclone.stat_any(&e_fs, &e_rel).await
}

/// R5-BUG-3 (C-3): `/operations/stat`는 파일이 없을 때 HTTP 200 `{item: null}`(`Ok(None)`)을 반환하므로
/// `Err`는 항상 실제 API/네트워크/레이트리밋 오류입니다. 절대 `.ok().flatten()`으로 묵살해
/// '파일 없음'으로 오판(건너뛰기 위반·덮어쓰기·취소 정리 시 기존 파일 삭제)하지 않고,
/// 일시적 오류에 1회 재시도한 뒤 실패하면 오류를 상위로 전파합니다.
async fn ep_stat_any_checked(
    rclone: &RcloneClient,
    ep: FsRef<'_>,
    rel: &str,
) -> Result<Option<FileStat>, String> {
    match ep_stat_any(rclone, ep, rel).await {
        Ok(res) => Ok(res),
        Err(first_err) => {
            let low = first_err.to_lowercase();
            if low.contains("not a directory") || low.contains("enotdir") {
                return Err(first_err);
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
            ep_stat_any(rclone, ep, rel)
                .await
                .map_err(|e| format!("도착지 존재 여부 조회 실패({rel}): {e}"))
        }
    }
}

fn is_not_a_directory_err(err: &str) -> bool {
    let low = err.to_lowercase();
    low.contains("not a directory") || low.contains("enotdir")
}

async fn ep_delete_file(rclone: &RcloneClient, ep: FsRef<'_>, rel: &str) -> Result<(), String> {
    let (e_fs, e_rel) = ep.resolve(rel);
    rclone.delete_file(&e_fs, &e_rel).await
}

async fn ep_rmdirs(rclone: &RcloneClient, ep: FsRef<'_>, dir: &str) -> Result<(), String> {
    let (e_fs, e_dir) = ep.resolve(dir);
    if e_dir.is_empty() && ep.is_local_bridge && (dir == "Desktop" || dir == "Documents") {
        // iCloud 공식 연결 폴더 루트 자체는 삭제하지 않음
        return Ok(());
    }
    rclone.rmdirs(&e_fs, &e_dir, false).await
}

async fn ep_mkdir(rclone: &RcloneClient, ep: FsRef<'_>, dir: &str) -> Result<(), String> {
    let (e_fs, e_dir) = ep.resolve(dir);
    rclone.mkdir(&e_fs, &e_dir).await
}

/// 충돌 건너뛰기 공통 기록 헬퍼 (중복 제거)
fn record_conflict_skip(
    app: &AppHandle,
    report: &mut TransferReport,
    dir_protected_counts: &mut HashMap<String, usize>,
    task: FileTask,
) {
    if let Some(dir) = &task.origin_dir {
        *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
    }
    emit_log(
        app,
        format!(
            "  ⏭️ [충돌 건너뛰기] 이미 존재하는 도착지 파일 유지: {}",
            task.dst_rel
        ),
    );
    report.push(VerificationItemRecord {
        src_rel: task.src_rel,
        dst_rel: task.dst_rel,
        is_dir: false,
        size: task.size as i64,
        verified: false,
        method: "충돌 건너뛰기".into(),
        hash_algo: None,
        hash_short: None,
        source_action: "kept".into(),
        cloud_sync_state: "na".into(),
        skipped: true,
        kept_local_after_evict: false,
        note: "도착지에 동일 파일이 있어 덮어쓰지 않고 건너뜀".into(),
    });
}

/// 검증 통과 후 출발지 원본 삭제 및 실패 시 보호 기록 공통 헬퍼 (중복 제거 + R2-BUG-1 커밋 추적 + R4-BUG-2 TOCTOU 방어)
async fn commit_source_delete(
    ctx: &TransferCtx<'_>,
    src: FsRef<'_>,
    task: FileTask,
    meta: SourceDeleteMeta,
    dir_protected_counts: &mut HashMap<String, usize>,
    committed_dsts: &mut HashSet<String>,
    report: &mut TransferReport,
) -> bool {
    // R4-BUG-2: 검증 완료와 원본 삭제 사이에 출발지 파일이 외부에서 수정된 경우 최신 원본 삭제를 차단
    if let Some((exp_sz, exp_mt)) = meta.src_freshness_guard.as_ref() {
        let live_res = ep_stat_file(ctx.rclone, src, &task.src_rel, None).await;
        let check = match live_res {
            Ok(opt) => is_source_unchanged(opt.as_ref(), *exp_sz, exp_mt),
            Err(e) => Err(format!("삭제 직전 출발지 상태 재확인 실패({e}) — 안전을 위해 원본을 보존합니다.")),
        };
        if let Err(reason) = check {
            if let Some(dir) = &task.origin_dir {
                *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
            }
            emit_log(
                ctx.app,
                format!("  🛡️ [원본 보호] {}: {reason}", task.src_rel),
            );
            report.push(VerificationItemRecord {
                src_rel: task.src_rel,
                dst_rel: task.dst_rel,
                is_dir: false,
                size: meta.size,
                verified: false,
                method: "원본 변경 감지 보호".into(),
                hash_algo: meta.hash_algo,
                hash_short: meta.hash_short,
                source_action: "protected".into(),
                cloud_sync_state: meta.cloud_sync_state,
                skipped: false,
                kept_local_after_evict: meta.kept_local_after_evict,
                note: reason,
            });
            return false;
        }
    }

    match ep_delete_file(ctx.rclone, src, &task.src_rel).await {
        Ok(()) => {
            committed_dsts.insert(task.dst_rel.clone());
            emit_log(ctx.app, format!("  🗑️ {}: {}", meta.log_prefix, task.src_rel));
            report.push(VerificationItemRecord {
                src_rel: task.src_rel,
                dst_rel: task.dst_rel,
                is_dir: false,
                size: meta.size,
                verified: meta.verified,
                method: meta.method,
                hash_algo: meta.hash_algo,
                hash_short: meta.hash_short,
                source_action: "deleted".into(),
                cloud_sync_state: meta.cloud_sync_state,
                skipped: false,
                kept_local_after_evict: meta.kept_local_after_evict,
                note: meta.note,
            });
            true
        }
        Err(e) => {
            if let Some(dir) = &task.origin_dir {
                *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
            }
            emit_log(
                ctx.app,
                format!("  ⚠️ 원본 삭제 실패(도착지 사본은 안전): {} ({e})", task.src_rel),
            );
            report.push(VerificationItemRecord {
                src_rel: task.src_rel,
                dst_rel: task.dst_rel,
                is_dir: false,
                size: meta.size,
                verified: meta.verified,
                method: meta.method,
                hash_algo: meta.hash_algo,
                hash_short: meta.hash_short,
                source_action: "protected".into(),
                cloud_sync_state: meta.cloud_sync_state,
                skipped: false,
                kept_local_after_evict: meta.kept_local_after_evict,
                note: format!("원본 삭제 오류: {e}"),
            });
            false
        }
    }
}

/// 출발지·도착지 FileStat 비교 핵심 판정기 (실용형 정책: 공통 해시 있으면 암호학적 해시 대조, 없으면 크기·존재 검증; 가상 문서 Size<0은 원본 보호)
pub fn evaluate_stat_pair(
    src_stat: Option<&FileStat>,
    dst_stat: Option<&FileStat>,
    expected_algo: Option<&str>,
) -> VerifyOutcome {
    let Some(src) = src_stat else {
        return VerifyOutcome {
            passed: false,
            method: "검증 실패".into(),
            hash_algo: expected_algo.map(str::to_string),
            hash_short: None,
            verified_size: -1,
            verified_src_mod_time: String::new(),
            reason: "출발지 파일 메타데이터 조회 실패".into(),
        };
    };

    if src.size < 0 {
        return VerifyOutcome {
            passed: false,
            method: "가상 문서 보호".into(),
            hash_algo: None,
            hash_short: None,
            verified_size: src.size,
            verified_src_mod_time: src.mod_time.clone(),
            reason: "Google Docs 등 크기 미지원 가상 문서는 안전을 위해 원본을 유지합니다.".into(),
        };
    }

    let Some(dst) = dst_stat else {
        return VerifyOutcome {
            passed: false,
            method: "검증 실패".into(),
            hash_algo: expected_algo.map(str::to_string),
            hash_short: None,
            verified_size: -1,
            verified_src_mod_time: src.mod_time.clone(),
            reason: "도착지에서 파일을 찾을 수 없습니다.".into(),
        };
    };

    if dst.is_dir {
        return VerifyOutcome {
            passed: false,
            method: "검증 실패".into(),
            hash_algo: expected_algo.map(str::to_string),
            hash_short: None,
            verified_size: -1,
            verified_src_mod_time: src.mod_time.clone(),
            reason: "도착지 경로가 파일이 아니라 디렉터리입니다.".into(),
        };
    }

    if dst.size != src.size {
        return VerifyOutcome {
            passed: false,
            method: "검증 실패".into(),
            hash_algo: expected_algo.map(str::to_string),
            hash_short: None,
            verified_size: dst.size,
            verified_src_mod_time: src.mod_time.clone(),
            reason: format!(
                "바이트 크기 불일치 (출발지 {} B ≠ 도착지 {} B)",
                src.size, dst.size
            ),
        };
    }

    if let Some(algo) = expected_algo {
        if let (Some(sh), Some(dh)) = (src.hash.as_deref(), dst.hash.as_deref()) {
            if sh.eq_ignore_ascii_case(dh) {
                return VerifyOutcome {
                    passed: true,
                    method: format!("{} 일치", algo.to_uppercase()),
                    hash_algo: Some(algo.to_string()),
                    hash_short: Some(short_hash(dh)),
                    verified_size: dst.size,
                    verified_src_mod_time: src.mod_time.clone(),
                    reason: format!("크기({} B) 및 {} 해시 일치", dst.size, algo.to_uppercase()),
                };
            } else {
                return VerifyOutcome {
                    passed: false,
                    method: "검증 실패".into(),
                    hash_algo: Some(algo.to_string()),
                    hash_short: None,
                    verified_size: dst.size,
                    verified_src_mod_time: src.mod_time.clone(),
                    reason: format!(
                        "{} 해시 불일치 ({}… ≠ {}…)",
                        algo.to_uppercase(),
                        short_hash(sh),
                        short_hash(dh)
                    ),
                };
            }
        }
        // R3-BUG-1: 공통 해시 알고리즘이 협상된 조합에서 출발지 또는 도착지 해시가 누락된 경우
        // 절대 실용형(크기 비교)으로 묵음 우회하지 않고 검증 실패(재시도 → 실패 시 원본 보호)로 처리합니다.
        let missing_side = match (src.hash.as_deref(), dst.hash.as_deref()) {
            (None, None) => "출발지·도착지",
            (None, Some(_)) => "출발지",
            (Some(_), None) => "도착지",
            _ => "",
        };
        return VerifyOutcome {
            passed: false,
            method: "검증 실패".into(),
            hash_algo: Some(algo.to_string()),
            hash_short: None,
            verified_size: dst.size,
            verified_src_mod_time: src.mod_time.clone(),
            reason: format!(
                "{} 해시 조회 실패({missing_side}) — 안전을 위해 원본을 보존합니다.",
                algo.to_uppercase()
            ),
        };
    }

    VerifyOutcome {
        passed: true,
        method: "크기·존재 일치 (실용형)".into(),
        hash_algo: None,
        hash_short: None,
        verified_size: dst.size,
        verified_src_mod_time: src.mod_time.clone(),
        reason: format!(
            "파일 존재 및 바이트 크기({} B) 일치 (공통 해시 미지원 조합)",
            dst.size
        ),
    }
}

/// 도착지 충돌 정책("skip" | "overwrite" | "rename")을 적용해 실제 쓸 목적지 경로와 기존 존재 여부를 결정합니다.
/// BUG-6: 도착지에 같은 이름의 폴더가 이미 존재하는 경우, 파일로 덮어쓰기를 시도하지 않고 명확히 차단합니다.
/// R2-BUG-2 & R5-BUG-1: 로컬 브리지(APFS)뿐 아니라 OneDrive/iCloud Mode A에서도 대소문자 미구분 키를 사용합니다.
/// R5-BUG-3 (C-3): ep_stat_any 오류를 .ok().flatten()으로 묵살하지 않고 전파해 API 일시 오류로 인한 묵음 덮어쓰기를 차단합니다.
/// R5-BUG-10 (M-4): reserved_planned 집합을 참조해 '이름 바꿔 저장'이 같은 배치의 후속 정상 파일 슬롯을 빼앗지 않도록 보호합니다.
async fn resolve_conflict_target(
    rclone: &RcloneClient,
    dst: FsRef<'_>,
    dst_rel: &str,
    policy: &str,
    used_dsts: &mut HashSet<String>,
    reserved_planned: Option<&HashSet<String>>,
) -> Result<Option<(String, bool)>, String> {
    let dst_key = normalize_dst_key(dst_rel, dst.case_insensitive);
    let existing_stat = if used_dsts.contains(&dst_key) {
        None
    } else {
        match ep_stat_any_checked(rclone, dst, dst_rel).await {
            Ok(st) => st,
            Err(e) if is_not_a_directory_err(&e) => {
                if policy == "skip" {
                    return Ok(None);
                }
                return Err(format!(
                    "도착지 상위 경로에 같은 이름의 파일이 이미 있어 업로드할 수 없습니다: {dst_rel}"
                ));
            }
            Err(e) => return Err(e),
        }
    };
    let exists = used_dsts.contains(&dst_key) || existing_stat.is_some();

    if !exists {
        used_dsts.insert(dst_key);
        return Ok(Some((dst_rel.to_string(), false)));
    }

    match policy {
        "overwrite" => {
            if matches!(existing_stat, Some(ref st) if st.is_dir) {
                return Err(format!(
                    "도착지에 같은 이름의 폴더가 이미 있어 파일로 덮어쓸 수 없습니다: {dst_rel} ('이름 바꿔 저장' 또는 '건너뛰기'를 선택해 주세요.)"
                ));
            }
            used_dsts.insert(dst_key);
            Ok(Some((dst_rel.to_string(), true)))
        }
        "rename" => {
            let (parent, filename) = match dst_rel.rsplit_once('/') {
                Some((p, n)) => (Some(p), n),
                None => (None, dst_rel),
            };
            let (stem, ext) = match filename.rsplit_once('.') {
                Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
                _ => (filename, String::new()),
            };
            for i in 1..=9999 {
                let new_name = format!("{stem} ({i}){ext}");
                let cand = match parent {
                    Some(p) => format!("{p}/{new_name}"),
                    None => new_name,
                };
                let cand_key = normalize_dst_key(&cand, dst.case_insensitive);
                if used_dsts.contains(&cand_key)
                    || reserved_planned.is_some_and(|r| r.contains(&cand_key))
                {
                    continue;
                }
                let cand_exists = match ep_stat_any_checked(rclone, dst, &cand).await {
                    Ok(st) => st.is_some(),
                    Err(e) if is_not_a_directory_err(&e) => {
                        return Err(format!(
                            "도착지 상위 경로에 같은 이름의 파일이 이미 있어 이름을 바꿔 저장할 수 없습니다: {cand}"
                        ));
                    }
                    Err(e) => return Err(e),
                };
                if !cand_exists {
                    used_dsts.insert(cand_key);
                    return Ok(Some((cand, false)));
                }
            }
            Err(format!("충돌 회피 이름을 생성하지 못했습니다: {dst_rel}"))
        }
        _ => Ok(None),
    }
}

/// 대소문자 미구분·정규화 충돌 영구 차단 불변식(Hard Invariant Gate):
/// 전송 실행 직전 active_tasks 전체에서 도착지 정규화 키(NFC + 대소문자 미구분 드라이브 소문자 폴딩)가
/// 단 1건이라도 중복되면 복사/삭제를 시작하기 전에 즉시 차단합니다.
fn assert_unique_dst_paths(tasks: &[FileTask], case_insensitive: bool) -> Result<(), String> {
    let mut seen: HashMap<String, &str> = HashMap::with_capacity(tasks.len());
    for t in tasks {
        let key = normalize_dst_key(&t.dst_rel, case_insensitive);
        if let Some(prev) = seen.insert(key, t.dst_rel.as_str()) {
            return Err(format!(
                "도착지 경로 충돌 불변식 위반 감지('{prev}' ↔ '{}') — 동명 파일 덮어쓰기/유실 방지를 위해 전송을 안전하게 중단했습니다.",
                t.dst_rel
            ));
        }
    }
    Ok(())
}

/// B6, R5-BUG-1, R5-BUG-3, R5-BUG-10: 복사·Disk Guard 배치 시작 전에 모든 파일의 도착지 충돌을 선판정합니다.
async fn pre_resolve_file_conflicts(
    ctx: &TransferCtx<'_>,
    dst: FsRef<'_>,
    tasks: Vec<FileTask>,
    conflict_policy: &str,
    report: &mut TransferReport,
    dir_protected_counts: &mut HashMap<String, usize>,
) -> Result<Vec<FileTask>, String> {
    let mut active = Vec::with_capacity(tasks.len());
    let mut conflict_used: HashSet<String> = HashSet::new();
    // M-4 #3: 같은 배치 안의 후속 정상 파일 예정 경로를 미리 예약해 앞선 충돌 파일의 rename이 슬롯을 가로채지 않게 보호
    let reserved_planned: HashSet<String> = tasks
        .iter()
        .map(|t| normalize_dst_key(&t.dst_rel, dst.case_insensitive))
        .collect();
    for mut task in tasks {
        if ctx.ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err(CANCELLED_ERR_MSG.to_string());
        }
        let Some((resolved_dst, existed_before)) = resolve_conflict_target(
            ctx.rclone,
            dst,
            &task.dst_rel,
            conflict_policy,
            &mut conflict_used,
            Some(&reserved_planned),
        )
        .await?
        else {
            record_conflict_skip(ctx.app, report, dir_protected_counts, task);
            continue;
        };
        task.dst_rel = resolved_dst;
        task.existed_before = existed_before;
        active.push(task);
    }
    // 최종 실행 직전 도착지 유일성 불변식 검증 (대소문자 미구분 드라이브 동명 유실 원천 불가능화)
    assert_unique_dst_paths(&active, dst.case_insensitive)?;
    Ok(active)
}

async fn wait_job(
    rclone: &RcloneClient,
    ctrl: &TransferController,
    jobid: i64,
) -> Result<(), String> {
    *ctrl.active_job_id.lock().await = Some(jobid);
    let result = loop {
        if ctrl.cancel_flag.load(Ordering::Relaxed) {
            rclone.stop_job(jobid).await;
            // R5-BUG-7 (H-3): /job/stop 직후 rclone 고루틴이 파일 핸들을 닫고 .partial을 정리할 때까지 최대 5초 종료 대기
            for _ in 0..25 {
                match rclone.job_status(jobid).await {
                    Ok(st)
                        if st
                            .get("finished")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false) =>
                    {
                        break;
                    }
                    Err(_) => break,
                    _ => tokio::time::sleep(Duration::from_millis(200)).await,
                }
            }
            break Err(CANCELLED_ERR_MSG.to_string());
        }
        let status = match rclone.job_status(jobid).await {
            Ok(s) => s,
            Err(e) => break Err(e),
        };
        if status
            .get("finished")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            let ok = status
                .get("success")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !ok {
                let err = status
                    .get("error")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("알 수 없는 전송 오류")
                    .to_string();
                break Err(err);
            }
            break Ok(());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    *ctrl.active_job_id.lock().await = None;
    result
}

fn resolve_fallback_fs(
    ep: &CloudEndpoint,
    remotes: &HashSet<String>,
    guard: &DiskGuardConfig,
) -> Option<String> {
    if !ep.is_local_bridge {
        return Some(ep.fs.clone());
    }
    if guard.auto_fallback_mode_a {
        if let Some(fb) = &ep.api_fallback_fs {
            if remotes.contains(fb.trim_end_matches(':')) {
                return Some(fb.clone());
            }
        }
    }
    None
}

/// R2-BUG-2 & R5-BUG-1: 도착지가 대소문자 미구분(APFS·OneDrive·iCloud)이면 동일 배치 내 충돌을 자동 분리하고,
/// 자동 생성된 `_fixedN` 이름이 도착지에 이미 무관한 기존 파일로 존재하면 빈 슬롯이 나올 때까지 번호를 증가시켜
/// `overwrite` 모드에서도 엉뚱한 기존 `_fixed1` 파일을 덮어쓰지 않도록 원천 차단합니다.
async fn find_free_deduped_dst(
    rclone: &RcloneClient,
    dst_ref: FsRef<'_>,
    combined: &str,
    dst_case_insensitive: bool,
    used_dsts: &mut HashSet<String>,
) -> Result<String, String> {
    let mut deduped =
        filename_fix::deduplicate_dst_path_ex(combined, used_dsts, dst_case_insensitive);
    if deduped != combined {
        loop {
            match ep_stat_any_checked(rclone, dst_ref, &deduped).await {
                Ok(Some(_)) => {
                    deduped = filename_fix::deduplicate_dst_path_ex(
                        combined,
                        used_dsts,
                        dst_case_insensitive,
                    );
                }
                Ok(None) => break,
                Err(e) => return Err(e),
            }
        }
    }
    Ok(deduped)
}

async fn resolve_repaired_dst(
    ctx: &TransferCtx<'_>,
    dst_ref: FsRef<'_>,
    dst_prefix: &str,
    raw_target_subpath: &str,
    fix_enabled: bool,
    dst_case_insensitive: bool,
    used_dsts: &mut HashSet<String>,
) -> Result<String, String> {
    let clean_sub = security::validate_rel_path(raw_target_subpath, false)?;
    let final_sub = if fix_enabled {
        let fix = filename_fix::fix_rel_path(&clean_sub);
        if fix.changed {
            emit_log(
                ctx.app,
                format!(
                    "  ✨ 파일명 자동 보정: '{}' → '{}' ({})",
                    clean_sub,
                    fix.fixed,
                    fix.reasons.join(", ")
                ),
            );
        }
        security::validate_rel_path(&fix.fixed, false)?
    } else {
        clean_sub
    };

    let combined = if dst_prefix.is_empty() {
        final_sub
    } else {
        format!("{dst_prefix}/{final_sub}")
    };
    let deduped = find_free_deduped_dst(
        ctx.rclone,
        dst_ref,
        &combined,
        dst_case_insensitive,
        used_dsts,
    )
    .await?;
    if deduped != combined {
        emit_log(
            ctx.app,
            format!("  ℹ️ 대소문자/정규화 이름 충돌 방지: '{combined}' → '{deduped}'"),
        );
    }
    Ok(deduped)
}

async fn expand_items(
    ctx: &TransferCtx<'_>,
    src: &CloudEndpoint,
    dst: &CloudEndpoint,
    items: &[TransferItem],
    dst_dir: &str,
    fix_korean_filenames: bool,
    conflict_policy: &str,
) -> Result<(Vec<FileTask>, Vec<String>, Vec<DirTask>), String> {
    let mut tasks = Vec::new();
    let mut origin_dirs = Vec::new();
    let mut dir_tasks = Vec::new();
    let mut used_dsts: HashSet<String> = HashSet::new();
    let mut used_dst_dirs: HashSet<String> = HashSet::new();
    let mut seen_src_files: HashSet<String> = HashSet::new();
    let mut seen_src_dirs: HashSet<String> = HashSet::new();
    let dst_prefix = security::validate_rel_path(dst_dir, true)?;
    let src_ref = FsRef::from_endpoint(src);
    let dst_ref = FsRef::from_endpoint(dst);
    // R5-BUG-1 (C-1): 로컬 브리지(APFS)뿐 아니라 OneDrive/iCloud Mode A도 대소문자 미구분으로 처리
    let dst_ci = dst_ref.case_insensitive;

    for item in items {
        let clean_name = security::validate_single_name(&item.name)?;
        let clean_item_rel = security::validate_rel_path(&item.rel_path, false)?;
        if !item.is_dir {
            if !seen_src_files.insert(clean_item_rel.clone()) {
                return Err(format!(
                    "출발지 폴더 내에 완전히 같은 이름의 중복 파일이 여러 개 존재합니다: '{clean_item_rel}'. 데이터 유실 방지를 위해 해당 클라우드 웹에서 중복 파일 이름을 구분한 뒤 다시 시도해 주세요."
                ));
            }
            let dst_rel = resolve_repaired_dst(
                ctx,
                dst_ref,
                &dst_prefix,
                &clean_name,
                fix_korean_filenames,
                dst_ci,
                &mut used_dsts,
            )
            .await?;
            // R5-BUG-8 (H-4): 최상위 Google Docs/Sheets/Slides는 list_directory에서 Size -1이 0으로 전달되므로
            // 원격 0B 항목은 실제 stat을 1회 확인해 raw_size(-1)를 보존
            let (size_val, raw_size_val) = if !src.is_local_bridge && item.size == 0 {
                match ep_stat_file(ctx.rclone, src_ref, &clean_item_rel, None).await {
                    Ok(Some(st)) => (st.size.max(0) as u64, st.size),
                    _ => (item.size, item.size as i64),
                }
            } else {
                (item.size, item.size as i64)
            };
            tasks.push(FileTask {
                src_rel: clean_item_rel,
                dst_rel,
                size: size_val,
                raw_size: raw_size_val,
                origin_dir: None,
                existed_before: false,
            });
        } else {
            seen_src_dirs.insert(clean_item_rel.clone());
            origin_dirs.push(clean_item_rel.clone());
            emit_log(ctx.app, format!("📂 폴더 스캔 중: {clean_item_rel}"));

            // BE-3: 폴더 충돌 시 'rename' 정책이면 기존 폴더와 섞이지 않도록 도착 폴더 이름 자체를 '폴더 (1)'로 분리
            let repaired_folder = if fix_korean_filenames {
                let fx = filename_fix::fix_segment(&clean_name);
                if fx.changed {
                    emit_log(
                        ctx.app,
                        format!(
                            "  ✨ 폴더명 자동 보정: '{}' → '{}' ({})",
                            clean_name,
                            fx.fixed,
                            fx.reasons.join(", ")
                        ),
                    );
                }
                security::validate_single_name(&fx.fixed)?
            } else {
                clean_name.clone()
            };
            let base_rel = if dst_prefix.is_empty() {
                repaired_folder.clone()
            } else {
                format!("{dst_prefix}/{repaired_folder}")
            };
            let base_key = normalize_dst_key(&base_rel, dst_ci);
            let base_stat = if used_dst_dirs.contains(&base_key) {
                None
            } else {
                ep_stat_any_checked(ctx.rclone, dst_ref, &base_rel).await?
            };
            let base_existed = used_dst_dirs.contains(&base_key) || base_stat.is_some();
            // BUG-6 & R3-BUG-4: 도착지에 같은 이름의 파일이 이미 있는 경우 형식 충돌 처리
            if matches!(base_stat, Some(ref st) if !st.is_dir) {
                if conflict_policy == "overwrite" {
                    return Err(format!(
                        "도착지에 같은 이름의 파일이 이미 있어 폴더로 덮어쓸 수 없습니다: {base_rel} ('이름 바꿔 저장' 또는 '건너뛰기'를 선택해 주세요.)"
                    ));
                }
                if conflict_policy == "skip" {
                    // R3-BUG-4: 건너뛰기 정책에서 도착지에 동일 이름 파일이 존재하면 하위 파일 task를 생성하지 않고
                    // 폴더 전체를 형식 충돌 건너뛰기로 안전 처리 (ENOTDIR 크래시·GDrive 중복 폴더 생성 방지)
                    used_dst_dirs.insert(base_key);
                    dir_tasks.push(DirTask {
                        origin_dir: clean_item_rel.clone(),
                        src_rel: clean_item_rel.clone(),
                        dst_rel: base_rel,
                        is_empty_dir: true,
                        existed_before: true,
                    });
                    continue;
                }
            }

            // R3-BUG-3 & R5-BUG-1: 동일 전송 내 서로 다른 폴더가 보정/정규화/대소문자 충돌로 같은 이름이 된 경우
            // 자동 번호 분리해 잘못된 병합·건너뜀 방지
            let (target_folder_name, target_folder_rel, folder_existed_before) =
                if (conflict_policy == "rename" && base_existed)
                    || used_dst_dirs.contains(&base_key)
                {
                    let mut chosen = (repaired_folder.clone(), base_rel.clone(), true);
                    for i in 1..=9999 {
                        let cand_name = format!("{repaired_folder} ({i})");
                        let cand_rel = if dst_prefix.is_empty() {
                            cand_name.clone()
                        } else {
                            format!("{dst_prefix}/{cand_name}")
                        };
                        let cand_key = normalize_dst_key(&cand_rel, dst_ci);
                        if used_dst_dirs.contains(&cand_key) {
                            continue;
                        }
                        let exists = ep_stat_any_checked(ctx.rclone, dst_ref, &cand_rel)
                            .await?
                            .is_some();
                        if !exists {
                            emit_log(
                                ctx.app,
                                format!("  ℹ️ 폴더 충돌 회피(이름 바꿔 저장): '{repaired_folder}' → '{cand_name}'"),
                            );
                            used_dst_dirs.insert(cand_key);
                            chosen = (cand_name, cand_rel, false);
                            break;
                        }
                    }
                    chosen
                } else {
                    used_dst_dirs.insert(base_key);
                    (repaired_folder.clone(), base_rel, base_existed)
                };

            let (eff_fs, eff_dir) =
                security::resolve_bridge_rclone_target(&src.fs, src.is_local_bridge, &clean_item_rel);
            let entries = ctx.rclone.list_dir_recursive_all(&eff_fs, &eff_dir).await?;
            let src_base = eff_dir.as_str();
            let mut file_count_in_dir = 0_usize;
            let mut sub_dirs: Vec<String> = Vec::new();
            let mut repaired_dirs_with_files: HashSet<String> = HashSet::new();

            for e in entries {
                let raw_path = e
                    .get("Path")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim_matches('/');
                if raw_path.is_empty() {
                    continue;
                }
                let safe_raw = security::validate_rel_path(raw_path, false)?;
                let inner_sub = if !src_base.is_empty() {
                    safe_raw
                        .strip_prefix(&format!("{src_base}/"))
                        .unwrap_or(&safe_raw)
                        .to_string()
                } else {
                    safe_raw
                };
                if e.get("IsDir").and_then(|v| v.as_bool()).unwrap_or(false) {
                    seen_src_dirs.insert(format!("{clean_item_rel}/{inner_sub}"));
                    sub_dirs.push(inner_sub);
                    continue;
                }
                // R2-BUG-4: macOS 로컬 브리지 폴더 내부의 .DS_Store는 클라우드 전송 및 검증 대상에서 자동 제외
                if src.is_local_bridge && is_macos_ds_store(&inner_sub) {
                    continue;
                }
                let src_rel = format!("{clean_item_rel}/{inner_sub}");
                // R4-BUG-4: Google Drive 폴더 내에 완전히 같은 이름의 중복 파일이 여러 개 존재하는 경우
                // 삭제 대상 모호성으로 인한 데이터 유실을 막기 위해 전송 전에 즉시 차단
                if !seen_src_files.insert(src_rel.clone()) {
                    return Err(format!(
                        "출발지 폴더 내에 완전히 같은 이름의 중복 파일이 여러 개 존재합니다: '{src_rel}'. 데이터 유실 방지를 위해 해당 클라우드 웹에서 중복 파일 이름을 구분한 뒤 다시 시도해 주세요."
                    ));
                }
                file_count_in_dir += 1;
                let raw_dst_sub = format!("{target_folder_name}/{inner_sub}");
                let dst_rel = resolve_repaired_dst(
                    ctx,
                    dst_ref,
                    &dst_prefix,
                    &raw_dst_sub,
                    fix_korean_filenames,
                    dst_ci,
                    &mut used_dsts,
                )
                .await?;
                // R4-BUG-3 & R5-BUG-1: 보정·대소문자 정규화된 도착 상위 폴더 기준으로 non-empty 추적
                let mut cur_dst = dst_rel.as_str();
                while let Some((p, _)) = cur_dst.rsplit_once('/') {
                    repaired_dirs_with_files.insert(normalize_dst_key(p, dst_ci));
                    cur_dst = p;
                }
                let raw_size = e.get("Size").and_then(|v| v.as_i64()).unwrap_or(0);
                let size = raw_size.max(0) as u64;
                tasks.push(FileTask {
                    src_rel,
                    dst_rel,
                    size,
                    raw_size,
                    origin_dir: Some(clean_item_rel.clone()),
                    existed_before: false,
                });
            }

            // P0-3, P0-1, BUG-8: 선택된 폴더 자체를 기록 (origin_dir 포함)
            dir_tasks.push(DirTask {
                origin_dir: clean_item_rel.clone(),
                src_rel: clean_item_rel.clone(),
                dst_rel: target_folder_rel.clone(),
                is_empty_dir: file_count_in_dir == 0 && sub_dirs.is_empty(),
                existed_before: folder_existed_before,
            });
            // P0-3 & R5-BUG-9 (H-5): 빈 하위 폴더뿐 아니라 기존 도착 폴더와 병합되는 비어있지 않은 하위 폴더도
            // 사전 형식 충돌(파일 vs 폴더) 검사를 위해 dir_tasks에 포함 (is_empty_dir=false로 리포트 오염 방지)
            let mut seen_sub_keys: HashSet<String> = HashSet::new();
            for sub in sub_dirs {
                let repaired_sub = if fix_korean_filenames {
                    security::validate_rel_path(&filename_fix::fix_rel_path(&sub).fixed, false)?
                } else {
                    security::validate_rel_path(&sub, false)?
                };
                let dst_sub_rel = format!("{target_folder_rel}/{repaired_sub}");
                let dst_sub_key = normalize_dst_key(&dst_sub_rel, dst_ci);
                if !seen_sub_keys.insert(dst_sub_key.clone()) {
                    continue;
                }
                let is_empty_sub = !repaired_dirs_with_files.contains(&dst_sub_key);
                // 기존 도착 폴더가 없었으면 하위 폴더도 신규이므로 불필요한 원격 stat 생략
                let sub_stat = if folder_existed_before {
                    match ep_stat_any_checked(ctx.rclone, dst_ref, &dst_sub_rel).await {
                        Ok(st) => st,
                        Err(e) if is_not_a_directory_err(&e) => None,
                        Err(e) => return Err(e),
                    }
                } else {
                    None
                };
                let sub_is_file_conflict = matches!(sub_stat, Some(ref st) if !st.is_dir);
                if !is_empty_sub && !sub_is_file_conflict {
                    continue;
                }
                dir_tasks.push(DirTask {
                    origin_dir: clean_item_rel.clone(),
                    src_rel: format!("{clean_item_rel}/{sub}"),
                    dst_rel: dst_sub_rel,
                    is_empty_dir: is_empty_sub,
                    existed_before: sub_stat.is_some(),
                });
            }
        }
    }

    // R4-BUG-4 (실전 재현 확인): Google Drive 출발지 자체에 동일한 상대 경로로 파일과 폴더가 공존하면
    // rclone copyfile/deletefile이 디렉터리로 해석해 'is a directory not a file' 오류를 내므로 사전 차단
    for f_rel in &seen_src_files {
        if seen_src_dirs.contains(f_rel) {
            return Err(format!(
                "출발지 폴더 내에 완전히 같은 이름의 파일과 폴더가 동시에 존재합니다: '{f_rel}'. 데이터 유실 방지를 위해 해당 클라우드 웹에서 파일 또는 폴더 이름을 구분한 뒤 다시 시도해 주세요."
            ));
        }
    }

    // R4-BUG-3 & R5-BUG-1: 서로 다른 출발지 경로(예: 대소문자·한글 보정)가 도착지에서 동명 파일+폴더로 충돌하는 경우 자동 분리
    for (old_p, new_p) in resolve_file_dir_path_collisions(&mut tasks, &dir_tasks, dst_ci) {
        emit_log(
            ctx.app,
            format!("  ℹ️ 동명 파일·폴더 충돌 방지: '{old_p}' → '{new_p}'"),
        );
    }

    Ok((tasks, origin_dirs, dir_tasks))
}

/// P0-3, BUG-6, BUG-8, R5-BUG-9 (H-5), R5-BUG-10 (M-1):
/// 빈 폴더(또는 새로 생성할 도착 폴더)를 생성·검증하고, 파일-폴더 형식 충돌로 건너뛴
/// 도착 폴더 prefix 집합(skipped_dir_prefixes)을 반환해 하위 파일 전송도 사전 차단합니다.
async fn ensure_destination_dirs(
    ctx: &TransferCtx<'_>,
    req: &TransferRequest,
    dir_tasks: &[DirTask],
    dir_protected_counts: &mut HashMap<String, usize>,
    report: &mut TransferReport,
    created_dst_dirs: &mut HashSet<String>,
) -> Result<Vec<String>, String> {
    let dst_ref = FsRef::from_endpoint(&req.dst);
    let mut skipped_dir_prefixes: Vec<String> = Vec::new();
    for dt in dir_tasks {
        if ctx.ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err(CANCELLED_ERR_MSG.to_string());
        }
        // R5-BUG-3 & BUG-6: 도착지 동일 경로에 이미 '파일'이 존재하는지 오류 묵살 없이 확인
        let existing_stat = match ep_stat_any_checked(ctx.rclone, dst_ref, &dt.dst_rel).await {
            Ok(st) => st,
            Err(e) if is_not_a_directory_err(&e) => {
                if req.conflict_policy == "skip" {
                    *dir_protected_counts
                        .entry(dt.origin_dir.clone())
                        .or_insert(0) += 1;
                    skipped_dir_prefixes.push(normalize_dst_key(&dt.dst_rel, dst_ref.case_insensitive));
                    continue;
                }
                return Err(format!(
                    "도착지 상위 경로에 같은 이름의 파일이 이미 있어 폴더를 생성할 수 없습니다: {}",
                    dt.dst_rel
                ));
            }
            Err(e) => return Err(e),
        };
        if matches!(existing_stat, Some(ref st) if !st.is_dir) {
            if req.conflict_policy == "skip" {
                *dir_protected_counts
                    .entry(dt.origin_dir.clone())
                    .or_insert(0) += 1;
                skipped_dir_prefixes.push(normalize_dst_key(&dt.dst_rel, dst_ref.case_insensitive));
                emit_log(
                    ctx.app,
                    format!(
                        "  ⏭️ [형식 충돌 건너뛰기] 도착지에 같은 이름의 파일이 있어 폴더 생성을 건너뜁니다: {}",
                        dt.dst_rel
                    ),
                );
                if dt.is_empty_dir {
                    report.push(VerificationItemRecord {
                        src_rel: dt.src_rel.clone(),
                        dst_rel: dt.dst_rel.clone(),
                        is_dir: true,
                        size: 0,
                        verified: false,
                        method: "형식 충돌 건너뛰기".into(),
                        hash_algo: None,
                        hash_short: None,
                        source_action: "kept".into(),
                        cloud_sync_state: "na".into(),
                        skipped: true,
                        kept_local_after_evict: false,
                        note: "도착지에 같은 이름의 파일이 있어 건너뜀".into(),
                    });
                }
                continue;
            }
            return Err(format!(
                "도착지에 같은 이름의 파일이 이미 있어 폴더를 생성할 수 없습니다: {} ('이름 바꿔 저장' 또는 '건너뛰기'를 선택해 주세요.)",
                dt.dst_rel
            ));
        }

        // 충돌 건너뛰기 정책이고 빈 폴더가 이미 도착지에 있으면 기존 폴더 유지 (원본 폴더도 삭제 차단)
        if dt.existed_before && dt.is_empty_dir && req.conflict_policy == "skip" {
            *dir_protected_counts
                .entry(dt.origin_dir.clone())
                .or_insert(0) += 1;
            emit_log(
                ctx.app,
                format!("  ⏭️ [충돌 건너뛰기] 이미 존재하는 폴더 유지: {}", dt.dst_rel),
            );
            report.push(VerificationItemRecord {
                src_rel: dt.src_rel.clone(),
                dst_rel: dt.dst_rel.clone(),
                is_dir: true,
                size: 0,
                verified: false,
                method: "폴더 충돌 건너뛰기".into(),
                hash_algo: None,
                hash_short: None,
                source_action: "kept".into(),
                cloud_sync_state: "na".into(),
                skipped: true,
                kept_local_after_evict: false,
                note: "도착지에 같은 이름의 폴더가 이미 있어 건너뜀".into(),
            });
            continue;
        }

        // R5-BUG-10 (M-1): OneDrive Mode B 이동 시 서버가 동기화를 거부하는 금지 폴더명(CON, 끝 점/공백 등)은
        // 로컬 mkdir만 성공하고 서버 반영이 거부될 수 있으므로 원본 빈 폴더 삭제를 차단합니다.
        if req.move_mode
            && dt.is_empty_dir
            && req.dst.is_local_bridge
            && req.dst.provider == "onedrive"
            && dt.dst_rel.split('/').any(is_onedrive_invalid_segment)
        {
            *dir_protected_counts
                .entry(dt.origin_dir.clone())
                .or_insert(0) += 1;
            emit_log(
                ctx.app,
                format!(
                    "  🛡️ [원본 보호] OneDrive 서버 정책상 동기화할 수 없는 폴더명({}) — 원본 폴더를 보존합니다.",
                    dt.dst_rel
                ),
            );
            report.push(VerificationItemRecord {
                src_rel: dt.src_rel.clone(),
                dst_rel: dt.dst_rel.clone(),
                is_dir: true,
                size: 0,
                verified: false,
                method: "OneDrive 금지 폴더명 보호".into(),
                hash_algo: None,
                hash_short: None,
                source_action: "protected".into(),
                cloud_sync_state: "error".into(),
                skipped: false,
                kept_local_after_evict: true,
                note: "OneDrive 예약어·끝 점/공백 등 동기화 불가 폴더명으로 원본 보존".into(),
            });
            continue;
        }

        // 로컬 브리지면 먼저 안전 경로로 생성, 그 외/공통으로 rclone mkdir 호출
        if req.dst.is_local_bridge {
            if let Some(root) = req.dst.local_root.as_deref() {
                let safe_dir = security::resolve_safe_local_path(root, &dt.dst_rel, false)?;
                tokio::fs::create_dir_all(&safe_dir)
                    .await
                    .map_err(|e| format!("도착 폴더 생성 실패({}): {e}", dt.dst_rel))?;
            }
        }
        ep_mkdir(ctx.rclone, dst_ref, &dt.dst_rel).await?;

        // 도착지에 실제로 폴더가 생성되었는지 확인 (실패 시 성공으로 보고 금지!)
        let stat = ep_stat_any_checked(ctx.rclone, dst_ref, &dt.dst_rel).await?;
        if !matches!(stat, Some(s) if s.is_dir) {
            return Err(format!(
                "도착지에 폴더를 생성했으나 확인되지 않았습니다: {}",
                dt.dst_rel
            ));
        }

        if !dt.existed_before {
            created_dst_dirs.insert(dt.dst_rel.clone());
        }
        emit_dst_updated(ctx.app, &req.dst.fs, &req.dst_dir);

        if dt.is_empty_dir {
            emit_log(ctx.app, format!("  📁 빈 폴더 생성 및 확인 완료: {}", dt.dst_rel));
            let is_verified = req.move_mode && req.guard.verify_before_delete;
            // BUG-8 & B4: 빈 폴더는 is_dir=true로 기록해 파일 집계·파일 크기 검증 카운트와 분리
            report.push(VerificationItemRecord {
                src_rel: dt.src_rel.clone(),
                dst_rel: dt.dst_rel.clone(),
                is_dir: true,
                size: 0,
                verified: is_verified,
                method: if is_verified {
                    "빈 폴더 생성·존재 확인".into()
                } else {
                    "빈 폴더 생성 완료".into()
                },
                hash_algo: None,
                hash_short: None,
                source_action: "kept".into(),
                cloud_sync_state: "na".into(),
                skipped: false,
                kept_local_after_evict: false,
                note: "도착지 빈 폴더 생성 및 존재 확인 완료".into(),
            });
        }
    }
    Ok(skipped_dir_prefixes)
}

/// R5-BUG-9 (H-5): 상위 폴더가 파일-폴더 형식 충돌로 건너뛰어진 경우, 그 하위 파일 task도 사전 건너뛰기 처리
fn filter_tasks_under_skipped_dirs(
    app: &AppHandle,
    tasks: Vec<FileTask>,
    skipped_dir_prefixes: &[String],
    dst_case_insensitive: bool,
    report: &mut TransferReport,
    dir_protected_counts: &mut HashMap<String, usize>,
) -> Vec<FileTask> {
    if skipped_dir_prefixes.is_empty() {
        return tasks;
    }
    let mut kept = Vec::with_capacity(tasks.len());
    for task in tasks {
        let key = normalize_dst_key(&task.dst_rel, dst_case_insensitive);
        let under_skipped = skipped_dir_prefixes
            .iter()
            .any(|p| key == *p || key.starts_with(&format!("{p}/")));
        if under_skipped {
            record_conflict_skip(app, report, dir_protected_counts, task);
        } else {
            kept.push(task);
        }
    }
    kept
}

async fn make_next_batch(
    ctx: &TransferCtx<'_>,
    queue: &mut VecDeque<FileTask>,
    guard: &DiskGuardConfig,
    disk_multiplier: u64,
) -> (Vec<FileTask>, Option<FileTask>) {
    let space = macos_bridge::get_disk_space(None).await;
    let remaining_bytes: u64 = queue.iter().map(|t| t.size).sum();
    let remaining_files = queue.len();

    let (avail_buffer, batch_limit, max_files) = if guard.auto_tune {
        let ewma = ctx.ctrl.get_ewma_speed().await;
        let plan = compute_adaptive_plan(
            space.free_bytes,
            space.total_bytes,
            ewma,
            remaining_bytes,
            remaining_files,
            disk_multiplier,
        );
        emit_disk_guard_plan(ctx.app, &plan);
        let speed_tag = if plan.speed_measured {
            format!("실측 {:.1} MB/s", plan.speed_bps / MB)
        } else {
            format!("초기 탐색 {:.0} MB/s", plan.speed_bps / MB)
        };
        emit_log(
            ctx.app,
            format!(
                "🧠 [자동 Disk Guard] SSD {:.1}/{:.0} GB · {} · 잔여 {} ({}개, ×{}) → 최대 배치 한도 {} | 최소여유 {:.1} GB",
                plan.free_bytes as f64 / GB,
                plan.total_bytes as f64 / GB,
                speed_tag,
                format_bytes_human(plan.remaining_bytes),
                plan.remaining_files,
                plan.disk_multiplier,
                format_bytes_human(plan.batch_limit_bytes),
                plan.reserve_bytes as f64 / GB
            ),
        );
        (
            plan.avail_buffer_bytes,
            plan.batch_limit_bytes,
            plan.max_files_per_batch,
        )
    } else {
        let reserve_bytes = (guard.reserve_gb.max(0.0) * GB) as u64;
        let avail_buffer = space.free_bytes.saturating_sub(reserve_bytes) / disk_multiplier.max(1);
        let batch_cap = (guard.batch_gb.max(0.1) * GB) as u64;
        let batch_limit = batch_cap.min(avail_buffer);
        emit_log(
            ctx.app,
            format!(
                "💾 SSD 여유: {:.1} GB | 실효 배치 한도(×{}): {}",
                space.free_bytes as f64 / GB,
                disk_multiplier,
                format_bytes_human(batch_limit)
            ),
        );
        (avail_buffer, batch_limit, MAX_FILES_PER_BRIDGE_BATCH)
    };

    let Some(first) = queue.front() else {
        return (Vec::new(), None);
    };

    if first.size > avail_buffer {
        return (Vec::new(), queue.pop_front());
    }

    let mut batch = Vec::new();
    let mut acc: u64 = 0;
    while let Some(nxt) = queue.front() {
        if !batch.is_empty()
            && (acc.saturating_add(nxt.size) > batch_limit || batch.len() >= max_files)
        {
            break;
        }
        if let Some(task) = queue.pop_front() {
            acc = acc.saturating_add(task.size);
            batch.push(task);
        }
        if acc >= batch_limit || batch.len() >= max_files {
            break;
        }
    }

    (batch, None)
}

/// Mac 로컬 사본 비우기(Evict) 시도 후 실제 파일 상태(dataless 여부)를 재확인해 반환합니다.
/// B7: OneDrive/Google 등 서드파티 클라우드의 경우 시도 성공/실패를 추측하지 않고 실제 최종 로컬 상태를 판정·기록합니다.
/// 규칙 준수: 공식 evictUbiquitousItem API만 호출하며 절대 rm/unlink를 사용하지 않습니다.
async fn try_evict(app: &AppHandle, path: &Path, provider: &str, role_label: &str) -> bool {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string_lossy().to_string());
    let path_str = path.to_string_lossy().to_string();

    let (ok, err) = macos_bridge::evict_local_copy(&path_str).await;
    if ok {
        // APFS SF_DATALESS 플래그 반영 대기 후 실제 로컬 상태 재확인
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    // R5-BUG-10 (M-4): 브리지 호출 자체가 실패(None)하거나 evict API가 실패(ok=false)한 경우
    // 거짓으로 '비우기 완료'를 보고하지 않고 실제 Some(false)일 때만 확정
    let checked = macos_bridge::is_downloaded_locally_checked(&path_str).await;
    let confirmed_evicted = ok && matches!(checked, Some(false));

    if confirmed_evicted {
        emit_log(
            app,
            format!(
                "  🧹 {role_label} Mac 로컬 사본 비우기 완료 → 최종 상태: 클라우드에만 있음 ({name})"
            ),
        );
        true
    } else if provider == "onedrive" || provider == "gdrive" {
        emit_log(
            app,
            format!(
                "  ℹ️ {role_label} Mac 로컬 사본 유지 → 최종 상태: Mac에 있음 ({name} · 자동 비우기 미적용, 필요 시 Finder '공간 확보' 사용)"
            ),
        );
        false
    } else {
        emit_log(
            app,
            format!(
                "  ℹ️ {role_label} Mac 로컬 사본 유지 → 최종 상태: Mac에 있음 ({name}): {err}"
            ),
        );
        false
    }
}

/// 단일 파일을 복사 후 무결성 검증(크기·해시)하며, 불일치 시 최대 MAX_VERIFY_RETRIES회 자동 재시도합니다.
async fn verify_with_retries(
    ctx: &TransferCtx<'_>,
    src: FsRef<'_>,
    dst: FsRef<'_>,
    src_rel: &str,
    dst_rel: &str,
    common_hash: Option<&str>,
    precomputed_src_stat: Option<FileStat>,
) -> Result<VerifyOutcome, String> {
    let mut src_stat = match precomputed_src_stat {
        Some(s) if common_hash.is_none() || s.size < 0 || s.hash.is_some() => Some(s),
        _ => ep_stat_file(ctx.rclone, src, src_rel, common_hash).await?,
    };

    let mut last_outcome = {
        let dst_stat = ep_stat_file(ctx.rclone, dst, dst_rel, common_hash).await?;
        evaluate_stat_pair(src_stat.as_ref(), dst_stat.as_ref(), common_hash)
    };

    if last_outcome.passed || last_outcome.method == "가상 문서 보호" {
        return Ok(last_outcome);
    }

    let fname = basename(dst_rel);
    for attempt in 1..=MAX_VERIFY_RETRIES {
        if ctx.ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err("사용자가 전송을 취소했습니다.".to_string());
        }
        emit_log(
            ctx.app,
            format!(
                "  🔁 [{fname}] 검증 불일치({}) — 재복사 및 재검증 ({attempt}/{MAX_VERIFY_RETRIES})...",
                last_outcome.reason
            ),
        );
        // R3-BUG-1: 출발지 메타/해시가 일시적으로 비어 있던 경우 재시도 시 출발지도 함께 재조회
        if src_stat.is_none()
            || (common_hash.is_some() && src_stat.as_ref().and_then(|s| s.hash.as_ref()).is_none())
        {
            if let Ok(fresh) = ep_stat_file(ctx.rclone, src, src_rel, common_hash).await {
                src_stat = fresh;
            }
        }
        // BUG-5: 무결성 불일치 재복사 시에는 반드시 IgnoreTimes=true로 강제 재업로드
        ep_copy_file_and_wait(ctx, src, src_rel, dst, dst_rel, true).await?;
        let dst_stat = ep_stat_file(ctx.rclone, dst, dst_rel, common_hash).await?;
        last_outcome = evaluate_stat_pair(src_stat.as_ref(), dst_stat.as_ref(), common_hash);
        if last_outcome.passed || last_outcome.method == "가상 문서 보호" {
            break;
        }
    }

    Ok(last_outcome)
}

async fn cleanup_empty_source_dirs(
    ctx: &TransferCtx<'_>,
    src: FsRef<'_>,
    origin_dirs: &[String],
    dir_protected_counts: &HashMap<String, usize>,
    report: &mut TransferReport,
) {
    for dir in origin_dirs {
        let protected = dir_protected_counts.get(dir).copied().unwrap_or(0);
        if protected > 0 {
            emit_log(
                ctx.app,
                format!(
                    "  🛡️ 폴더 '{dir}' 내 미검증/보호/건너뜀 항목({protected}건)이 있어 원본 폴더를 유지합니다."
                ),
            );
            continue;
        }
        // R2-BUG-4 & R3-BUG-8: macOS 로컬 브리지(OneDrive/iCloud) File Provider 삭제 전파 지연 및
        // Finder .DS_Store 재성성 경합에 대비해 실제 파일 0개 확인 후 최대 2회 안전 재시도
        let max_rmdirs_attempts: usize = if src.is_local_bridge { 3 } else { 1 };
        let mut last_rmdirs_err: Option<String> = None;
        for attempt in 0..max_rmdirs_attempts {
            if src.is_local_bridge {
                let (e_fs, e_dir) = src.resolve(dir);
                if !e_dir.is_empty() {
                    if let Ok(entries) = ctx.rclone.list_dir_recursive_all(&e_fs, &e_dir).await {
                        let mut ds_stores: Vec<String> = Vec::new();
                        let mut has_real_files = false;
                        for e in entries {
                            if e.get("IsDir").and_then(|v| v.as_bool()).unwrap_or(false) {
                                continue;
                            }
                            if let Some(p) = e.get("Path").and_then(|v| v.as_str()) {
                                let clean_p = p.trim_matches('/');
                                if is_macos_ds_store(clean_p) {
                                    ds_stores.push(clean_p.to_string());
                                } else {
                                    has_real_files = true;
                                    break;
                                }
                            }
                        }
                        if !has_real_files && !ds_stores.is_empty() {
                            for ds in ds_stores {
                                let _ = ctx.rclone.delete_file(&e_fs, &ds).await;
                            }
                        }
                    }
                }
            }
            match ep_rmdirs(ctx.rclone, src, dir).await {
                Ok(()) => {
                    last_rmdirs_err = None;
                    break;
                }
                Err(e) => {
                    last_rmdirs_err = Some(e);
                    if attempt + 1 < max_rmdirs_attempts {
                        tokio::time::sleep(Duration::from_millis(800)).await;
                    }
                }
            }
        }
        if let Some(e) = last_rmdirs_err {
            let friendly_reason = if src.is_local_bridge && e.contains("directory not empty") {
                "폴더 내에 심볼릭 링크 또는 미전송 항목이 남아 있어 안전을 위해 유지됨".to_string()
            } else {
                e.clone()
            };
            emit_log(
                ctx.app,
                format!("  ℹ️ 빈 원본 폴더 정리 생략({dir}): {friendly_reason}"),
            );
            // R2-BUG-8: 이동 모드에서 원본 빈 폴더 정리에 실패하면 리포트에 보호 상태로 정확히 반영
            let prefix = format!("{dir}/");
            for item in &mut report.items {
                if !item.skipped
                    && item.source_action == "kept"
                    && (item.src_rel == *dir || item.src_rel.starts_with(&prefix))
                    && item.method.contains("빈 폴더")
                {
                    item.source_action = "protected".into();
                    item.note = format!("원본 빈 폴더 정리 생략({friendly_reason})");
                    report.protected_count += 1;
                }
            }
        } else {
            emit_log(ctx.app, format!("  🧹 빈 원본 폴더 정리 완료: {dir}"));
            // BUG-8 & B4: 실제로 원본 빈 폴더가 정리된 경우에만 리포트의 빈 폴더 항목을 deleted로 반영
            let prefix = format!("{dir}/");
            for item in &mut report.items {
                if !item.skipped
                    && item.source_action == "kept"
                    && (item.src_rel == *dir || item.src_rel.starts_with(&prefix))
                    && item.is_dir
                {
                    item.source_action = "deleted".into();
                    report.dir_deleted_count += 1;
                }
            }
        }
    }
}

/// Mode A ↔ Mode A 2-Phase Commit 무손실 검증 이동 (같은 드라이브 포함)
#[allow(clippy::too_many_arguments)]
async fn run_verified_direct_move(
    ctx: &TransferCtx<'_>,
    req: &TransferRequest,
    common_hash: Option<String>,
    report: &mut TransferReport,
    created_dsts: &mut Vec<CreatedDstRecord>,
    created_dst_dirs: &mut HashSet<String>,
    committed_dsts: &mut HashSet<String>,
) -> Result<(), String> {
    let (tasks, origin_dirs, dir_tasks) = expand_items(
        ctx,
        &req.src,
        &req.dst,
        &req.items,
        &req.dst_dir,
        req.guard.fix_korean_filenames,
        &req.conflict_policy,
    )
    .await?;

    if tasks.is_empty() && dir_tasks.is_empty() {
        return Err("이동할 파일 또는 폴더가 없습니다.".to_string());
    }

    let src_ref = FsRef::from_endpoint(&req.src);
    let dst_ref = FsRef::from_endpoint(&req.dst);
    let mut dir_protected_counts: HashMap<String, usize> = HashMap::new();
    let skipped_dir_prefixes = ensure_destination_dirs(
        ctx,
        req,
        &dir_tasks,
        &mut dir_protected_counts,
        report,
        created_dst_dirs,
    )
    .await?;
    let tasks = filter_tasks_under_skipped_dirs(
        ctx.app,
        tasks,
        &skipped_dir_prefixes,
        dst_ref.case_insensitive,
        report,
        &mut dir_protected_counts,
    );

    // B5: Mode A 직접 전송도 대상 파일·빈 폴더 수와 Mode A 직접 경로 안내를 명확히 기록
    let empty_dir_count = dir_tasks.iter().filter(|d| d.is_empty_dir).count();
    let total_raw_bytes: u64 = tasks.iter().map(|t| t.size).sum();
    if tasks.is_empty() {
        emit_log(
            ctx.app,
            format!("총 0개 파일 · 빈 폴더 {empty_dir_count}개 감지됨"),
        );
        emit_log(
            ctx.app,
            "☁️ Mode A 직접 전송 · 로컬 SSD를 사용하지 않아 로컬 Disk Guard 배치를 생략합니다.",
        );
        cleanup_empty_source_dirs(ctx, src_ref, &origin_dirs, &dir_protected_counts, report).await;
        return Ok(());
    }
    if empty_dir_count > 0 {
        emit_log(
            ctx.app,
            format!(
                "총 {}개 파일 ({}) · 빈 폴더 {empty_dir_count}개 감지됨",
                tasks.len(),
                format_bytes_human(total_raw_bytes)
            ),
        );
    } else {
        emit_log(
            ctx.app,
            format!(
                "총 {}개 파일 ({}) 감지됨",
                tasks.len(),
                format_bytes_human(total_raw_bytes)
            ),
        );
    }
    emit_log(
        ctx.app,
        "☁️ Mode A 직접 전송 · 로컬 SSD를 사용하지 않아 로컬 Disk Guard 배치를 생략합니다.",
    );

    // B6: 복사 시작 전 모든 파일의 도착지 충돌을 선판정 (전부 건너뛰기면 실제 전송 단계를 시작하지 않음)
    let active_tasks = pre_resolve_file_conflicts(
        ctx,
        dst_ref,
        tasks,
        &req.conflict_policy,
        report,
        &mut dir_protected_counts,
    )
    .await?;

    if active_tasks.is_empty() {
        cleanup_empty_source_dirs(ctx, src_ref, &origin_dirs, &dir_protected_counts, report).await;
        return Ok(());
    }

    let total = active_tasks.len();
    let total_bytes: u64 = active_tasks.iter().map(|t| t.size).sum();
    emit_log(
        ctx.app,
        format!(
            "📋 [무손실 검증 이동] 총 {total}개 파일 ({}) — 2-Phase Commit 시작",
            format_bytes_human(total_bytes)
        ),
    );

    // Phase 1: Copy-Only
    emit_stage(
        ctx.app,
        "copy",
        format!("1단계: 전체 파일 복사 중 (0/{total})"),
        ctx.skipped_stages,
    );
    let mut copied_tasks: Vec<(FileTask, Option<(i64, String)>)> = Vec::with_capacity(total);
    let phase1_started = Instant::now();
    let mut phase1_transferred_bytes: u64 = 0;

    for (idx, task) in active_tasks.into_iter().enumerate() {
        if ctx.ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err(CANCELLED_ERR_MSG.to_string());
        }
        let existed_before = task.existed_before;
        assert_not_same_target(req, &task.src_rel, &task.dst_rel)?;
        let fname = basename(&task.dst_rel);
        emit_progress(
            ctx.app,
            idx,
            total,
            calc_percent(idx, total, 0.25),
            format!("{}/{total} 복사 중 · {fname}", idx + 1),
        );

        // R5-BUG-5 (H-1): 공통 해시가 없는 API 조합(gdrive <-> onedrive 등)에서는 Phase 1 복사 직전
        // 출발지 (크기, ModTime)을 스냅샷해 Phase 1~2 사이 동일 크기 수정(TOCTOU)으로 인한 유실을 차단
        let pre_copy_src_snap = if common_hash.is_none() {
            ep_stat_file(ctx.rclone, src_ref, &task.src_rel, None)
                .await
                .ok()
                .flatten()
                .map(|s| (s.size, s.mod_time))
        } else {
            None
        };

        let copy_started = Instant::now();
        ep_copy_file_and_wait(
            ctx,
            src_ref,
            &task.src_rel,
            dst_ref,
            &task.dst_rel,
            existed_before,
        )
        .await?;
        phase1_transferred_bytes = phase1_transferred_bytes.saturating_add(task.size);
        let _ = ctx
            .ctrl
            .record_throughput(task.size, copy_started.elapsed().as_secs_f64())
            .await;

        created_dsts.push(CreatedDstRecord {
            rel_path: task.dst_rel.clone(),
            existed_before,
        });
        emit_dst_updated(ctx.app, &req.dst.fs, &req.dst_dir);
        copied_tasks.push((task, pre_copy_src_snap));
    }
    // P12: 다수의 소용량 파일 합계가 >= 4 MB인 경우 전체 단계 집계 처리량으로 EWMA 학습 보강
    let _ = ctx
        .ctrl
        .record_throughput(phase1_transferred_bytes, phase1_started.elapsed().as_secs_f64())
        .await;

    if copied_tasks.is_empty() {
        // R3-BUG-4: 파일은 모두 건너뛰었더라도 함께 이동한 빈 폴더가 있으면 안전하게 원본 정리 수행
        // (건너뛴 파일이 속한 폴더는 dir_protected_counts로 자동 보호됨)
        cleanup_empty_source_dirs(ctx, src_ref, &origin_dirs, &dir_protected_counts, report).await;
        return Ok(());
    }
    emit_log(
        ctx.app,
        format!("  ✓ 1단계 복사 완료 ({}/{total}개)", copied_tasks.len()),
    );

    // Phase 2: Integrity Verification Gate (R4-BUG-2 + R5-BUG-5: Phase 1~2 사이 출발지 수정 여부까지 검사)
    let active_total = copied_tasks.len();
    emit_stage(
        ctx.app,
        "verify",
        format!("2단계: 도착지 무결성 검증 중 (0/{active_total})"),
        ctx.skipped_stages,
    );
    let mut verified_list: Vec<(FileTask, VerifyOutcome)> = Vec::with_capacity(active_total);

    for (idx, (task, pre_copy_src_snap)) in copied_tasks.into_iter().enumerate() {
        if ctx.ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err(CANCELLED_ERR_MSG.to_string());
        }
        let fname = basename(&task.dst_rel);
        emit_progress(
            ctx.app,
            idx,
            active_total,
            calc_percent(idx, active_total, 0.60),
            format!("{}/{active_total} 무결성 검증 중 · {fname}", idx + 1),
        );

        let mut outcome = verify_with_retries(
            ctx,
            src_ref,
            dst_ref,
            &task.src_rel,
            &task.dst_rel,
            common_hash.as_deref(),
            None,
        )
        .await?;

        // R5-BUG-5 (H-1): 공통 해시 미지원 실용형 검증에서 Phase 1 복사 중/이후 출발지 파일이 수정된 경우
        // 도착지가 구버전(v1)일 수 있으므로 최신 출발지 기준으로 1회 안전 재복사 후 재검증 (불일치 시 원본 보호)
        if outcome.passed && common_hash.is_none() {
            if let Some((pre_sz, pre_mt)) = pre_copy_src_snap.as_ref() {
                let changed_during_p1 = (*pre_sz >= 0 && outcome.verified_size != *pre_sz)
                    || (!pre_mt.is_empty()
                        && !outcome.verified_src_mod_time.is_empty()
                        && outcome.verified_src_mod_time != *pre_mt);
                if changed_during_p1 {
                    emit_log(
                        ctx.app,
                        format!("  🔁 [{fname}] 1단계 복사 이후 출발지 변경 감지 — 최신본으로 1회 재복사 및 재검증..."),
                    );
                    let fresh_before = ep_stat_file(ctx.rclone, src_ref, &task.src_rel, None)
                        .await
                        .ok()
                        .flatten();
                    ep_copy_file_and_wait(ctx, src_ref, &task.src_rel, dst_ref, &task.dst_rel, true)
                        .await?;
                    outcome = verify_with_retries(
                        ctx,
                        src_ref,
                        dst_ref,
                        &task.src_rel,
                        &task.dst_rel,
                        None,
                        None,
                    )
                    .await?;
                    if outcome.passed {
                        if let Some(fb) = fresh_before {
                            if !fb.mod_time.is_empty()
                                && !outcome.verified_src_mod_time.is_empty()
                                && outcome.verified_src_mod_time != fb.mod_time
                            {
                                outcome.passed = false;
                                outcome.method = "원본 변경 감지 보호".into();
                                outcome.reason =
                                    "재복사 도중 출발지가 다시 수정되어 최신 원본을 보호합니다.".into();
                            }
                        }
                    }
                }
            }
        }

        if outcome.passed {
            let hash_disp = outcome
                .hash_short
                .as_deref()
                .map(|h| format!(" ({h}…)"))
                .unwrap_or_default();
            emit_log(
                ctx.app,
                format!("  🔍 [검증 통과] {fname} — {}{hash_disp}", outcome.method),
            );
        } else {
            if let Some(dir) = &task.origin_dir {
                *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
            }
            emit_log(
                ctx.app,
                format!(
                    "  🛡️ [원본 보호] {fname} — {} ({}) → 출발지 원본을 삭제하지 않습니다.",
                    outcome.method, outcome.reason
                ),
            );
        }

        verified_list.push((task, outcome));
    }

    // Phase 3: Safe Commit
    emit_stage(
        ctx.app,
        "commit",
        "3단계: 검증 통과 파일의 원본 정리 중...",
        ctx.skipped_stages,
    );
    let mut cancelled_in_phase3 = false;
    for (idx, (task, outcome)) in verified_list.into_iter().enumerate() {
        let fname = basename(&task.dst_rel);
        if outcome.passed {
            if ctx.ctrl.cancel_flag.load(Ordering::Relaxed) {
                cancelled_in_phase3 = true;
                if let Some(dir) = &task.origin_dir {
                    *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                }
                report.push(VerificationItemRecord {
                    src_rel: task.src_rel,
                    dst_rel: task.dst_rel,
                    is_dir: false,
                    size: outcome.verified_size,
                    verified: true,
                    method: outcome.method,
                    hash_algo: outcome.hash_algo,
                    hash_short: outcome.hash_short,
                    source_action: "protected".into(),
                    cloud_sync_state: "na".into(),
                    skipped: false,
                    kept_local_after_evict: false,
                    note: "취소 요청으로 원본 삭제 생략".into(),
                });
                continue;
            }
            emit_progress(
                ctx.app,
                idx,
                active_total,
                calc_percent(idx, active_total, 0.88),
                format!("{}/{active_total} 원본 정리 중 · {fname}", idx + 1),
            );
            let _ = commit_source_delete(
                ctx,
                src_ref,
                task,
                SourceDeleteMeta {
                    size: outcome.verified_size,
                    verified: true,
                    method: outcome.method,
                    hash_algo: outcome.hash_algo,
                    hash_short: outcome.hash_short,
                    cloud_sync_state: "na".into(),
                    kept_local_after_evict: false,
                    note: outcome.reason,
                    log_prefix: "검증 확인 후 원본 삭제 완료".into(),
                    src_freshness_guard: Some((
                        outcome.verified_size,
                        outcome.verified_src_mod_time,
                    )),
                },
                &mut dir_protected_counts,
                committed_dsts,
                report,
            )
            .await;
        } else {
            report.push(VerificationItemRecord {
                src_rel: task.src_rel,
                dst_rel: task.dst_rel,
                is_dir: false,
                size: outcome.verified_size.max(task.size as i64),
                verified: false,
                method: outcome.method,
                hash_algo: outcome.hash_algo,
                hash_short: None,
                source_action: "protected".into(),
                cloud_sync_state: "na".into(),
                skipped: false,
                kept_local_after_evict: false,
                note: outcome.reason,
            });
        }
        let pct = if idx + 1 == active_total {
            99
        } else {
            calc_percent(idx + 1, active_total, 0.0)
        };
        emit_progress(ctx.app, idx + 1, active_total, pct, format!("완료: {fname}"));
    }

    // R2-BUG-3: 3단계 도중 사용자가 취소한 경우 완료(ok=true)로 오보고하지 않고 취소 상태로 명확히 반환
    if cancelled_in_phase3 {
        return Err("사용자가 전송을 취소했습니다.".to_string());
    }

    cleanup_empty_source_dirs(ctx, src_ref, &origin_dirs, &dir_protected_counts, report).await;
    Ok(())
}

/// 복사 모드 또는 무결성 검증 비활성 직접 전송 (P0-3 빈 폴더 생성·검증 + BE-2 파일 크기·존재 확인)
async fn run_direct(
    ctx: &TransferCtx<'_>,
    req: &TransferRequest,
    report: &mut TransferReport,
    created_dsts: &mut Vec<CreatedDstRecord>,
    created_dst_dirs: &mut HashSet<String>,
    committed_dsts: &mut HashSet<String>,
) -> Result<(), String> {
    let (tasks, origin_dirs, dir_tasks) = expand_items(
        ctx,
        &req.src,
        &req.dst,
        &req.items,
        &req.dst_dir,
        req.guard.fix_korean_filenames,
        &req.conflict_policy,
    )
    .await?;

    if tasks.is_empty() && dir_tasks.is_empty() {
        return Err("전송할 파일 또는 폴더가 없습니다.".to_string());
    }

    let src_ref = FsRef::from_endpoint(&req.src);
    let dst_ref = FsRef::from_endpoint(&req.dst);
    let mut dir_protected_counts: HashMap<String, usize> = HashMap::new();

    emit_stage(ctx.app, "copy", "직접 전송 진행 중...", ctx.skipped_stages);
    let skipped_dir_prefixes = ensure_destination_dirs(
        ctx,
        req,
        &dir_tasks,
        &mut dir_protected_counts,
        report,
        created_dst_dirs,
    )
    .await?;
    let tasks = filter_tasks_under_skipped_dirs(
        ctx.app,
        tasks,
        &skipped_dir_prefixes,
        dst_ref.case_insensitive,
        report,
        &mut dir_protected_counts,
    );

    // B5: Mode A 직접 전송에서도 대상 파일/폴더 수와 Mode A 직접 경로 생략 안내를 통일 출력
    let empty_dir_count = dir_tasks.iter().filter(|d| d.is_empty_dir).count();
    let total_raw_bytes: u64 = tasks.iter().map(|t| t.size).sum();
    if tasks.is_empty() {
        emit_log(
            ctx.app,
            format!("총 0개 파일 · 빈 폴더 {empty_dir_count}개 감지됨"),
        );
        emit_log(
            ctx.app,
            "☁️ Mode A 직접 전송 · 로컬 SSD를 사용하지 않아 로컬 Disk Guard 배치를 생략합니다.",
        );
        if req.move_mode {
            cleanup_empty_source_dirs(ctx, src_ref, &origin_dirs, &dir_protected_counts, report)
                .await;
        }
        return Ok(());
    }
    if empty_dir_count > 0 {
        emit_log(
            ctx.app,
            format!(
                "총 {}개 파일 ({}) · 빈 폴더 {empty_dir_count}개 감지됨",
                tasks.len(),
                format_bytes_human(total_raw_bytes)
            ),
        );
    } else {
        emit_log(
            ctx.app,
            format!(
                "총 {}개 파일 ({}) 감지됨",
                tasks.len(),
                format_bytes_human(total_raw_bytes)
            ),
        );
    }
    emit_log(
        ctx.app,
        "☁️ Mode A 직접 전송 · 로컬 SSD를 사용하지 않아 로컬 Disk Guard 배치를 생략합니다.",
    );

    // B6: 충돌 선판정 — 전부 건너뛰기면 실제 복사를 시작하지 않음
    let active_tasks = pre_resolve_file_conflicts(
        ctx,
        dst_ref,
        tasks,
        &req.conflict_policy,
        report,
        &mut dir_protected_counts,
    )
    .await?;

    if active_tasks.is_empty() {
        if req.move_mode {
            cleanup_empty_source_dirs(ctx, src_ref, &origin_dirs, &dir_protected_counts, report)
                .await;
        }
        return Ok(());
    }

    let total = active_tasks.len();
    let run_started = Instant::now();
    let mut run_transferred_bytes: u64 = 0;

    for (idx, task) in active_tasks.into_iter().enumerate() {
        if ctx.ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err("사용자가 전송을 취소했습니다.".to_string());
        }
        let existed_before = task.existed_before;
        assert_not_same_target(req, &task.src_rel, &task.dst_rel)?;

        let fname = basename(&task.dst_rel);
        emit_progress(
            ctx.app,
            idx,
            total,
            calc_percent(idx, total, 0.45),
            format!("{}/{total} 전송 중 · {fname}", idx + 1),
        );

        let t0 = Instant::now();
        // R5-BUG-8 (H-4): 일반 이동 직전에 출발지 실시간 크기를 스냅샷해 가상 문서(-1) 및 목록 조회 후 크기 변동 파일 오탐 방지
        let pre_move_src_size = if req.move_mode {
            ep_stat_file(ctx.rclone, src_ref, &task.src_rel, None)
                .await
                .ok()
                .flatten()
                .map(|s| s.size)
        } else {
            None
        };
        if req.move_mode {
            ep_move_file_and_wait(
                ctx,
                src_ref,
                &task.src_rel,
                dst_ref,
                &task.dst_rel,
                existed_before,
            )
            .await?;
            // R2-BUG-1: 원본이 이미 이동(삭제)되었으므로 추후 취소 정리 대상에서 영구 제외
            committed_dsts.insert(task.dst_rel.clone());
        } else {
            ep_copy_file_and_wait(
                ctx,
                src_ref,
                &task.src_rel,
                dst_ref,
                &task.dst_rel,
                existed_before,
            )
            .await?;
        }
        run_transferred_bytes = run_transferred_bytes.saturating_add(task.size);
        let _ = ctx
            .ctrl
            .record_throughput(task.size, t0.elapsed().as_secs_f64())
            .await;

        // BE-2, R4-BUG-5 & R5-BUG-8: 직접 복사/이동 완료 후 도착 파일 존재와 바이트 크기 확인 (가상 문서 raw_size<0 및 실시간 크기 변동 대응)
        let dst_stat = ep_stat_file(ctx.rclone, dst_ref, &task.dst_rel, None).await?;
        let live_src_size = if !req.move_mode && task.raw_size >= 0 {
            ep_stat_file(ctx.rclone, src_ref, &task.src_rel, None)
                .await
                .ok()
                .flatten()
                .map(|s| s.size)
        } else {
            pre_move_src_size
        };
        let is_virtual_src = task.raw_size < 0 || matches!(live_src_size, Some(sz) if sz < 0);
        let actual_report_size = match dst_stat {
            Some(st)
                if !st.is_dir
                    && (st.size < 0
                        || is_virtual_src
                        || st.size as u64 == task.size
                        || live_src_size == Some(st.size)) =>
            {
                if st.size >= 0 {
                    st.size
                } else {
                    task.size as i64
                }
            }
            Some(st) => {
                return Err(format!(
                    "도착 파일 크기가 일치하지 않습니다: {} (기대 {} ≠ 실제 {} B)",
                    task.dst_rel,
                    format_bytes_human(task.size),
                    st.size
                ));
            }
            None => {
                return Err(format!(
                    "전송 후 도착지에서 파일을 찾을 수 없습니다: {}",
                    task.dst_rel
                ));
            }
        };

        created_dsts.push(CreatedDstRecord {
            rel_path: task.dst_rel.clone(),
            existed_before,
        });
        emit_dst_updated(ctx.app, &req.dst.fs, &req.dst_dir);

        report.push(VerificationItemRecord {
            src_rel: task.src_rel,
            dst_rel: task.dst_rel,
            is_dir: false,
            size: actual_report_size,
            verified: false,
            method: if req.move_mode {
                "이동 완료 · 크기 확인 (해시 검증 없음)".into()
            } else {
                "복사 완료 · 크기 확인 (해시 검증 없음)".into()
            },
            hash_algo: None,
            hash_short: None,
            source_action: if req.move_mode {
                "deleted".into()
            } else {
                "kept".into()
            },
            cloud_sync_state: "na".into(),
            skipped: false,
            kept_local_after_evict: false,
            note: "도착 파일 존재·크기 확인 완료".into(),
        });

        emit_log(ctx.app, format!("  ✓ 완료: {fname}"));
        let pct = if idx + 1 == total {
            99
        } else {
            calc_percent(idx + 1, total, 0.0)
        };
        emit_progress(
            ctx.app,
            idx + 1,
            total,
            pct,
            format!("{}/{total} 완료 · {fname}", idx + 1),
        );
    }
    // P12: 다수 소용량 파일 합계가 >= 4 MB이면 집계 처리량으로 EWMA 보강
    let _ = ctx
        .ctrl
        .record_throughput(run_transferred_bytes, run_started.elapsed().as_secs_f64())
        .await;

    if req.move_mode {
        cleanup_empty_source_dirs(ctx, src_ref, &origin_dirs, &dir_protected_counts, report).await;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_bridged(
    ctx: &TransferCtx<'_>,
    req: &TransferRequest,
    tasks: Vec<FileTask>,
    origin_dirs: Vec<String>,
    mut dir_protected_counts: HashMap<String, usize>,
    common_hash: Option<String>,
    report: &mut TransferReport,
    created_dsts: &mut Vec<CreatedDstRecord>,
    committed_dsts: &mut HashSet<String>,
) -> Result<(), String> {
    let src_ref = FsRef::from_endpoint(&req.src);
    let dst_ref = FsRef::from_endpoint(&req.dst);
    let verify_move = req.move_mode && req.guard.verify_before_delete;

    // B6: Disk Guard와 배치 시작 전에 모든 파일의 충돌을 먼저 판정하여,
    // 건너뛸 파일은 배치 용량에 포함하지 않고 전부 건너뛰기면 배치를 시작하지 않음
    let active_tasks = pre_resolve_file_conflicts(
        ctx,
        dst_ref,
        tasks,
        &req.conflict_policy,
        report,
        &mut dir_protected_counts,
    )
    .await?;

    if active_tasks.is_empty() {
        if req.move_mode {
            cleanup_empty_source_dirs(ctx, src_ref, &origin_dirs, &dir_protected_counts, report)
                .await;
        }
        return Ok(());
    }

    // P13: 양쪽 모두 로컬 브리지일 때 출발 파일이 이미 로컬에 있고 같은 볼륨이면 불필요한 ×2 반감을 피하고 ×1 적용
    let (disk_multiplier, mult_reason) = if req.src.is_local_bridge && req.dst.is_local_bridge {
        let same_volume = match (req.src.local_root.as_deref(), req.dst.local_root.as_deref()) {
            (Some(sr), Some(dr)) => match (std::fs::metadata(sr), std::fs::metadata(dr)) {
                (Ok(ms), Ok(md)) => ms.dev() == md.dev(),
                _ => false,
            },
            _ => false,
        };
        let mut any_src_dataless = false;
        if let Some(sr) = req.src.local_root.as_deref() {
            let local_paths: Vec<String> = active_tasks
                .iter()
                .filter_map(|t| {
                    security::resolve_safe_local_path(sr, &t.src_rel, false)
                        .ok()
                        .map(|p| p.to_string_lossy().to_string())
                })
                .collect();
            // R5-BUG-6 (H-2): 대량 파일 폴더에서 status-batch가 장시간 취소 불능 블로킹되지 않도록
            // 200건씩 분할 조회 + 취소 확인 + 첫 dataless 발견 즉시 단락 종료
            for chunk in local_paths.chunks(200) {
                if ctx.ctrl.cancel_flag.load(Ordering::Relaxed) {
                    return Err(CANCELLED_ERR_MSG.to_string());
                }
                let status_map = macos_bridge::is_downloaded_batch(chunk).await;
                if chunk
                    .iter()
                    .any(|p| !status_map.get(p).copied().unwrap_or(false))
                {
                    any_src_dataless = true;
                    break;
                }
            }
        }
        determine_bridge_disk_multiplier(true, true, any_src_dataless, same_volume)
    } else {
        determine_bridge_disk_multiplier(
            req.src.is_local_bridge,
            req.dst.is_local_bridge,
            false,
            true,
        )
    };
    if req.src.is_local_bridge && req.dst.is_local_bridge {
        emit_log(
            ctx.app,
            format!("ℹ️ [Disk Guard 배수] ×{disk_multiplier} 적용 ({mult_reason})"),
        );
    }

    let mut queue: VecDeque<FileTask> = active_tasks.into();
    let total = queue.len();
    let mut done: usize = 0;
    let mut written_total: usize = 0;

    let remotes: HashSet<String> = ctx
        .rclone
        .list_remotes()
        .await?
        .into_iter()
        .map(|r| r.trim_end_matches(':').to_string())
        .collect();

    while !queue.is_empty() {
        if ctx.ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err("사용자가 전송을 취소했습니다.".to_string());
        }

        let (batch, oversized) = make_next_batch(ctx, &mut queue, &req.guard, disk_multiplier).await;

        if let Some(ov) = oversized {
            let fb_src = resolve_fallback_fs(&req.src, &remotes, &req.guard);
            let fb_dst = resolve_fallback_fs(&req.dst, &remotes, &req.guard);
            // R3-BUG-2: Google Drive Mode B('My Drive/' / '내 드라이브/') 경로를 Mode A('gdrive:') 경로로 안전 변환
            let mapped_src = map_bridge_rel_to_api_fallback(&req.src, &ov.src_rel);
            let mapped_dst = map_bridge_rel_to_api_fallback(&req.dst, &ov.dst_rel);
            if let (Some(fs_s), Some(fs_d), Some((fb_src_rel, _)), Some((fb_dst_rel_raw, _))) =
                (fb_src, fb_dst, mapped_src, mapped_dst)
            {
                let fb_src_ref = FsRef {
                    fs: &fs_s,
                    is_local_bridge: false,
                    case_insensitive: req.src.provider == "onedrive" || req.src.provider == "icloud",
                };
                let fb_dst_ref = FsRef {
                    fs: &fs_d,
                    is_local_bridge: false,
                    case_insensitive: req.dst.provider == "onedrive" || req.dst.provider == "icloud",
                };
                // R5-BUG-4 (C-4): Mode A 우회 실행 전 (1) 출발지 리모트가 동일 계정·동일 크기 파일인지 확인하고
                // (2) 실제 Mode A 도착지(fb_dst_ref) 기준으로 충돌 정책을 재검증해 타 계정 오덮어쓰기·오삭제 차단
                let src_account_matches = if req.src.is_local_bridge {
                    matches!(
                        ep_stat_file(ctx.rclone, fb_src_ref, &fb_src_rel, None).await,
                        Ok(Some(st)) if !st.is_dir && (ov.raw_size < 0 || st.size as u64 == ov.size)
                    )
                } else {
                    true
                };
                if !src_account_matches {
                    return Err(format!(
                        "초대용량 파일 '{}'({})의 Mode A 우회 계정이 로컬 브리지 계정과 일치하지 않아 안전을 위해 중단했습니다. SSD 여유 공간을 확보한 뒤 다시 시도해 주세요.",
                        ov.src_rel,
                        format_bytes_human(ov.size)
                    ));
                }

                let mut fb_used_dsts: HashSet<String> = HashSet::new();
                let Some((fb_dst_rel, existed_before)) = resolve_conflict_target(
                    ctx.rclone,
                    fb_dst_ref,
                    &fb_dst_rel_raw,
                    &req.conflict_policy,
                    &mut fb_used_dsts,
                    None,
                )
                .await?
                else {
                    record_conflict_skip(ctx.app, report, &mut dir_protected_counts, ov);
                    done += 1;
                    continue;
                };
                if security::is_same_destination_ex(
                    &fs_s,
                    &fb_src_rel,
                    &fs_d,
                    &fb_dst_rel,
                    fb_src_ref.case_insensitive && fb_dst_ref.case_insensitive,
                ) {
                    return Err("출발지와 도착지가 동일한 경로입니다.".to_string());
                }

                let ov_name = basename(&fb_dst_rel);
                emit_log(
                    ctx.app,
                    format!(
                        "⚠️ [{}] ({}) SSD 버퍼 초과 → Mode A({fs_s} → {fs_d}) 자동 우회",
                        ov.src_rel,
                        format_bytes_human(ov.size)
                    ),
                );
                emit_stage(
                    ctx.app,
                    "copy",
                    format!("Mode A 자동 우회 복사: {ov_name}"),
                    ctx.skipped_stages,
                );
                if verify_move {
                    let fb_hash = negotiate_common_hash(
                        &ctx.rclone.fs_hashes(&fs_s).await,
                        &ctx.rclone.fs_hashes(&fs_d).await,
                    );
                    ep_copy_file_and_wait(
                        ctx,
                        fb_src_ref,
                        &fb_src_rel,
                        fb_dst_ref,
                        &fb_dst_rel,
                        existed_before,
                    )
                    .await?;
                    if !req.dst.is_local_bridge {
                        created_dsts.push(CreatedDstRecord {
                            rel_path: fb_dst_rel.clone(),
                            existed_before,
                        });
                    }
                    emit_dst_updated(ctx.app, &req.dst.fs, &req.dst_dir);

                    emit_stage(
                        ctx.app,
                        "verify",
                        format!("Mode A 우회 무결성 검증: {ov_name}"),
                        ctx.skipped_stages,
                    );
                    let outcome = verify_with_retries(
                        ctx,
                        fb_src_ref,
                        fb_dst_ref,
                        &fb_src_rel,
                        &fb_dst_rel,
                        fb_hash.as_deref(),
                        None,
                    )
                    .await?;

                    if outcome.passed {
                        if ctx.ctrl.cancel_flag.load(Ordering::Relaxed) {
                            return Err(CANCELLED_ERR_MSG.to_string());
                        }
                        emit_stage(
                            ctx.app,
                            "commit",
                            format!("검증 통과 후 원본 삭제: {ov_name}"),
                            ctx.skipped_stages,
                        );
                        let mut ov_commit = ov.clone();
                        ov_commit.src_rel = fb_src_rel.clone();
                        ov_commit.dst_rel = fb_dst_rel.clone();
                        let _ = commit_source_delete(
                            ctx,
                            fb_src_ref,
                            ov_commit,
                            SourceDeleteMeta {
                                size: outcome.verified_size,
                                verified: true,
                                method: outcome.method,
                                hash_algo: outcome.hash_algo,
                                hash_short: outcome.hash_short,
                                cloud_sync_state: "na".into(),
                                kept_local_after_evict: false,
                                note: format!("Mode A 우회 — {}", outcome.reason),
                                log_prefix: "Mode A 우회 검증 통과 후 원본 삭제 완료".into(),
                                src_freshness_guard: Some((
                                    outcome.verified_size,
                                    outcome.verified_src_mod_time,
                                )),
                            },
                            &mut dir_protected_counts,
                            committed_dsts,
                            report,
                        )
                        .await;
                    } else {
                        if let Some(dir) = &ov.origin_dir {
                            *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                        }
                        emit_log(ctx.app, format!("  🛡️ [원본 보호] {ov_name} — {}", outcome.reason));
                        report.push(VerificationItemRecord {
                            src_rel: ov.src_rel,
                            dst_rel: fb_dst_rel,
                            is_dir: false,
                            size: ov.size as i64,
                            verified: false,
                            method: outcome.method,
                            hash_algo: outcome.hash_algo,
                            hash_short: None,
                            source_action: "protected".into(),
                            cloud_sync_state: "na".into(),
                            skipped: false,
                            kept_local_after_evict: false,
                            note: outcome.reason,
                        });
                    }
                } else {
                    if req.move_mode {
                        ep_move_file_and_wait(
                            ctx,
                            fb_src_ref,
                            &fb_src_rel,
                            fb_dst_ref,
                            &fb_dst_rel,
                            existed_before,
                        )
                        .await?;
                        committed_dsts.insert(fb_dst_rel.clone());
                    } else {
                        ep_copy_file_and_wait(
                            ctx,
                            fb_src_ref,
                            &fb_src_rel,
                            fb_dst_ref,
                            &fb_dst_rel,
                            existed_before,
                        )
                        .await?;
                    }
                    // R5-BUG-4 (C-4): 일반 Mode A 우회에서도 도착지 파일 존재·바이트 크기 사후 확인 필수 수행
                    let fb_dst_stat = ep_stat_file(ctx.rclone, fb_dst_ref, &fb_dst_rel, None).await?;
                    let actual_fb_size = match fb_dst_stat {
                        Some(st) if !st.is_dir && (st.size < 0 || ov.raw_size < 0 || st.size as u64 == ov.size) => {
                            if st.size >= 0 { st.size } else { ov.size as i64 }
                        }
                        Some(st) => {
                            return Err(format!(
                                "Mode A 우회 후 도착 파일 크기가 일치하지 않습니다: {fb_dst_rel} (기대 {} ≠ 실제 {} B)",
                                format_bytes_human(ov.size),
                                st.size
                            ));
                        }
                        None => {
                            return Err(format!(
                                "Mode A 우회 후 도착지에서 파일을 찾을 수 없습니다: {fb_dst_rel}"
                            ));
                        }
                    };
                    if !req.dst.is_local_bridge {
                        created_dsts.push(CreatedDstRecord {
                            rel_path: fb_dst_rel.clone(),
                            existed_before,
                        });
                    }
                    emit_dst_updated(ctx.app, &req.dst.fs, &req.dst_dir);
                    report.push(VerificationItemRecord {
                        src_rel: ov.src_rel,
                        dst_rel: fb_dst_rel,
                        is_dir: false,
                        size: actual_fb_size,
                        verified: false,
                        method: "Mode A 우회 완료 · 크기 확인 (해시 검증 없음)".into(),
                        hash_algo: None,
                        hash_short: None,
                        source_action: if req.move_mode {
                            "deleted".into()
                        } else {
                            "kept".into()
                        },
                        cloud_sync_state: "na".into(),
                        skipped: false,
                        kept_local_after_evict: false,
                        note: "초대용량 Mode A 우회 · 도착 존재·크기 확인 완료".into(),
                    });
                }
                done += 1;
                emit_progress(
                    ctx.app,
                    done,
                    total,
                    calc_percent(done, total, 0.0),
                    format!("{done}/{total} Mode A 우회 완료 · {ov_name}"),
                );
                continue;
            }

            return Err(format!(
                "파일 '{}'({})이 남은 SSD 안전 버퍼를 초과하며, 우회할 Mode A(Rclone API) 리모트가 없습니다. SSD 여유 공간을 확보해 주세요.",
                ov.src_rel,
                format_bytes_human(ov.size)
            ));
        }

        let batch_bytes: u64 = batch.iter().map(|t| t.size).sum();
        emit_log(
            ctx.app,
            format!(
                "📦 배치 시작: {}개 파일 ({})",
                batch.len(),
                format_bytes_human(batch_bytes)
            ),
        );

        // Case 1: 로컬 브리지(Mode B) → 원격 API(Mode A)
        if req.src.is_local_bridge && !req.dst.is_local_bridge {
            let src_root = req
                .src
                .local_root
                .as_deref()
                .ok_or_else(|| "출발지 로컬 브리지 경로가 없습니다.".to_string())?;
            let batch_copy_started = Instant::now();
            let mut batch_transferred_bytes: u64 = 0;

            for task in batch {
                // R5-BUG-7 (H-3): 배치 내 파일 간 취소 즉시 중단 (try_evict 중 취소된 경우 다음 파일 실행 차단)
                if ctx.ctrl.cancel_flag.load(Ordering::Relaxed) {
                    return Err(CANCELLED_ERR_MSG.to_string());
                }
                let existed_before = task.existed_before;
                assert_not_same_target(req, &task.src_rel, &task.dst_rel)?;

                let src_local = security::resolve_safe_local_path(src_root, &task.src_rel, false)?;
                let fname = basename(&task.dst_rel);
                let was_local =
                    macos_bridge::is_downloaded_locally(&src_local.to_string_lossy()).await;

                // BUG-4 Layer 1: 클라우드 전용(dataless) 출발지 파일은 복사 전에 공식 API로 먼저 Hydration 완료
                if !was_local {
                    emit_progress(
                        ctx.app,
                        done,
                        total,
                        calc_percent(done, total, 0.15),
                        format!("{}/{total} Mac 임시 다운로드 중 · {fname}", done + 1),
                    );
                    macos_bridge::wait_until_downloaded(
                        &src_local.to_string_lossy(),
                        &ctx.ctrl.cancel_flag,
                        hydration_timeout_secs(task.size),
                        |msg| emit_log(ctx.app, msg),
                    )
                    .await?;
                }

                emit_stage(ctx.app, "copy", format!("원격 업로드 중: {fname}"), ctx.skipped_stages);
                emit_progress(
                    ctx.app,
                    done,
                    total,
                    calc_percent(done, total, 0.30),
                    format!("{}/{total} 업로드 중 · {fname}", done + 1),
                );

                if verify_move {
                    let file_t0 = Instant::now();
                    ep_copy_file_and_wait(
                        ctx,
                        src_ref,
                        &task.src_rel,
                        dst_ref,
                        &task.dst_rel,
                        existed_before,
                    )
                    .await?;
                    batch_transferred_bytes = batch_transferred_bytes.saturating_add(task.size);
                    let _ = ctx
                        .ctrl
                        .record_throughput(task.size, file_t0.elapsed().as_secs_f64())
                        .await;
                    created_dsts.push(CreatedDstRecord {
                        rel_path: task.dst_rel.clone(),
                        existed_before,
                    });
                    emit_dst_updated(ctx.app, &req.dst.fs, &req.dst_dir);

                    emit_stage(
                        ctx.app,
                        "verify",
                        format!("로컬↔원격 해시 검증 중: {fname}"),
                        ctx.skipped_stages,
                    );
                    emit_progress(
                        ctx.app,
                        done,
                        total,
                        calc_percent(done, total, 0.65),
                        format!("{}/{total} 해시 무결성 검증 중 · {fname}", done + 1),
                    );
                    let outcome = verify_with_retries(
                        ctx,
                        src_ref,
                        dst_ref,
                        &task.src_rel,
                        &task.dst_rel,
                        common_hash.as_deref(),
                        None,
                    )
                    .await?;

                    if outcome.passed {
                        // R3-BUG-6: 검증 직후 사용자가 취소를 요청한 경우 원본 삭제를 수행하지 않고 안전 중단
                        if ctx.ctrl.cancel_flag.load(Ordering::Relaxed) {
                            return Err("사용자가 전송을 취소했습니다.".to_string());
                        }
                        let hash_disp = outcome
                            .hash_short
                            .as_deref()
                            .map(|h| format!(" ({h}…)"))
                            .unwrap_or_default();
                        emit_log(
                            ctx.app,
                            format!("  🔍 [검증 통과] {fname} — {}{hash_disp}", outcome.method),
                        );
                        emit_stage(
                            ctx.app,
                            "commit",
                            format!("검증 완료 후 원본 삭제: {fname}"),
                            ctx.skipped_stages,
                        );
                        emit_progress(
                            ctx.app,
                            done,
                            total,
                            calc_percent(done, total, 0.88),
                            format!("{}/{total} 원본 정리 중 · {fname}", done + 1),
                        );
                        let _ = commit_source_delete(
                            ctx,
                            src_ref,
                            task,
                            SourceDeleteMeta {
                                size: outcome.verified_size,
                                verified: true,
                                method: outcome.method,
                                hash_algo: outcome.hash_algo,
                                hash_short: outcome.hash_short,
                                cloud_sync_state: "na".into(),
                                kept_local_after_evict: false,
                                note: outcome.reason,
                                log_prefix: "검증 확인 후 원본 삭제 완료".into(),
                                src_freshness_guard: Some((
                                    outcome.verified_size,
                                    outcome.verified_src_mod_time,
                                )),
                            },
                            &mut dir_protected_counts,
                            committed_dsts,
                            report,
                        )
                        .await;
                    } else {
                        if let Some(dir) = &task.origin_dir {
                            *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                        }
                        emit_log(
                            ctx.app,
                            format!(
                                "  🛡️ [원본 보호] {fname} — {} ({}) → 출발지 원본 보존",
                                outcome.method, outcome.reason
                            ),
                        );
                        let kept_local = (!was_local || req.guard.force_evict_after_read)
                            && !try_evict(ctx.app, &src_local, &req.src.provider, "출발지").await;
                        report.push(VerificationItemRecord {
                            src_rel: task.src_rel,
                            dst_rel: task.dst_rel,
                            is_dir: false,
                            size: outcome.verified_size.max(task.size as i64),
                            verified: false,
                            method: outcome.method,
                            hash_algo: outcome.hash_algo,
                            hash_short: None,
                            source_action: "protected".into(),
                            cloud_sync_state: "na".into(),
                            skipped: false,
                            kept_local_after_evict: kept_local,
                            note: outcome.reason,
                        });
                    }
                } else {
                    let file_t0 = Instant::now();
                    // R5-BUG-8 (H-4): 일반 이동 직전에 출발지 실시간 크기를 스냅샷해 크기 변동 오탐 방지
                    let pre_move_src_size = if req.move_mode {
                        ep_stat_file(ctx.rclone, src_ref, &task.src_rel, None)
                            .await
                            .ok()
                            .flatten()
                            .map(|s| s.size)
                    } else {
                        None
                    };
                    if req.move_mode {
                        ep_move_file_and_wait(
                            ctx,
                            src_ref,
                            &task.src_rel,
                            dst_ref,
                            &task.dst_rel,
                            existed_before,
                        )
                        .await?;
                        committed_dsts.insert(task.dst_rel.clone());
                    } else {
                        ep_copy_file_and_wait(
                            ctx,
                            src_ref,
                            &task.src_rel,
                            dst_ref,
                            &task.dst_rel,
                            existed_before,
                        )
                        .await?;
                    }
                    batch_transferred_bytes = batch_transferred_bytes.saturating_add(task.size);
                    let _ = ctx
                        .ctrl
                        .record_throughput(task.size, file_t0.elapsed().as_secs_f64())
                        .await;
                    // BUG-9, R4-BUG-5 & R5-BUG-8: Case 1 일반 복사/이동에서도 도착 파일 존재와 바이트 크기 확인
                    let dst_stat = ep_stat_file(ctx.rclone, dst_ref, &task.dst_rel, None).await?;
                    let live_src_size = if !req.move_mode && task.raw_size >= 0 {
                        ep_stat_file(ctx.rclone, src_ref, &task.src_rel, None)
                            .await
                            .ok()
                            .flatten()
                            .map(|s| s.size)
                    } else {
                        pre_move_src_size
                    };
                    let is_virtual_src =
                        task.raw_size < 0 || matches!(live_src_size, Some(sz) if sz < 0);
                    let actual_report_size = match dst_stat {
                        Some(st)
                            if !st.is_dir
                                && (st.size < 0
                                    || is_virtual_src
                                    || st.size as u64 == task.size
                                    || live_src_size == Some(st.size)) =>
                        {
                            if st.size >= 0 {
                                st.size
                            } else {
                                task.size as i64
                            }
                        }
                        Some(st) => {
                            return Err(format!(
                                "도착 파일 크기가 일치하지 않습니다: {} (기대 {} ≠ 실제 {} B)",
                                task.dst_rel,
                                format_bytes_human(task.size),
                                st.size
                            ));
                        }
                        None => {
                            return Err(format!(
                                "전송 후 도착지에서 파일을 찾을 수 없습니다: {}",
                                task.dst_rel
                            ));
                        }
                    };
                    created_dsts.push(CreatedDstRecord {
                        rel_path: task.dst_rel.clone(),
                        existed_before,
                    });
                    emit_dst_updated(ctx.app, &req.dst.fs, &req.dst_dir);

                    let kept_local = !req.move_mode
                        && (!was_local || req.guard.force_evict_after_read)
                        && !try_evict(ctx.app, &src_local, &req.src.provider, "출발지").await;
                    report.push(VerificationItemRecord {
                        src_rel: task.src_rel,
                        dst_rel: task.dst_rel,
                        is_dir: false,
                        size: actual_report_size,
                        verified: false,
                        method: "업로드 완료 (해시 검증 없음)".into(),
                        hash_algo: None,
                        hash_short: None,
                        source_action: if req.move_mode {
                            "deleted".into()
                        } else {
                            "kept".into()
                        },
                        cloud_sync_state: "na".into(),
                        skipped: false,
                        kept_local_after_evict: kept_local,
                        note: if kept_local {
                            "업로드 완료 · 출발지 로컬 사본 유지".into()
                        } else {
                            "로컬 브리지 → 원격 전송 완료".into()
                        },
                    });
                }

                done += 1;
                let pct = if done == total {
                    99
                } else {
                    calc_percent(done, total, 0.0)
                };
                emit_progress(ctx.app, done, total, pct, format!("{done}/{total} 완료 · {fname}"));
            }
            let _ = ctx
                .ctrl
                .record_throughput(
                    batch_transferred_bytes,
                    batch_copy_started.elapsed().as_secs_f64(),
                )
                .await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }

        // Case 2: 타 클라우드(또는 브리지) → 로컬 브리지 (Mode B 쓰기 + 로컬 검증 + Sync Gate 복사/이동 분리 + 멈춤 감지)
        let dst_root = req
            .dst
            .local_root
            .as_deref()
            .ok_or_else(|| "도착지 로컬 브리지 경로가 없습니다.".to_string())?;

        let mut written_records: Vec<WrittenBridgeRecord> = Vec::new();
        let case2_copy_started = Instant::now();
        let mut case2_transferred_bytes: u64 = 0;

        for task in batch {
            // R5-BUG-7 (H-3): 배치 내 파일 간 취소 즉시 중단 (create_dir_all 및 후속 복사 실행 차단)
            if ctx.ctrl.cancel_flag.load(Ordering::Relaxed) {
                return Err(CANCELLED_ERR_MSG.to_string());
            }
            let existed_before = task.existed_before;
            assert_not_same_target(req, &task.src_rel, &task.dst_rel)?;

            let src_local = if req.src.is_local_bridge {
                match req.src.local_root.as_deref() {
                    Some(r) => Some(security::resolve_safe_local_path(r, &task.src_rel, false)?),
                    None => None,
                }
            } else {
                None
            };
            let was_src_local = match &src_local {
                Some(p) => macos_bridge::is_downloaded_locally(&p.to_string_lossy()).await,
                None => true,
            };

            let dst_local = security::resolve_safe_local_path(dst_root, &task.dst_rel, false)?;
            // R4-BUG-3: 중첩 하위 폴더의 상위 경로가 도착지에 이미 '파일'로 존재하는 경우 ENOTDIR 크래시 방지
            if let Some(parent) = dst_local.parent() {
                let mut parent_is_file = false;
                let mut probe = Some(parent);
                let canon_dst_root = std::fs::canonicalize(dst_root).ok();
                while let Some(cur) = probe {
                    if canon_dst_root.as_deref() == Some(cur) {
                        break;
                    }
                    if let Ok(m) = std::fs::symlink_metadata(cur) {
                        if !m.is_dir() {
                            parent_is_file = true;
                        }
                        break;
                    }
                    probe = cur.parent();
                }
                if parent_is_file {
                    if req.conflict_policy == "skip" {
                        record_conflict_skip(ctx.app, report, &mut dir_protected_counts, task);
                        done += 1;
                        written_total += 1;
                        continue;
                    }
                    return Err(format!(
                        "도착지 상위 경로에 같은 이름의 파일이 이미 있어 하위 폴더를 생성할 수 없습니다: {}",
                        task.dst_rel
                    ));
                }
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| format!("대상 폴더 생성 실패: {e}"))?;
            }
            let dst_name = basename(&task.dst_rel);

            // BUG-4 Layer 1: 출발지가 클라우드 전용(dataless) 로컬 브리지 파일이면 복사 전 사전 Hydration 수행
            if let Some(sp) = &src_local {
                if !was_src_local {
                    emit_progress(
                        ctx.app,
                        done,
                        total,
                        calc_percent(written_total, total, 0.12),
                        format!("{}/{total} Mac 임시 다운로드 중 · {dst_name}", written_total + 1),
                    );
                    macos_bridge::wait_until_downloaded(
                        &sp.to_string_lossy(),
                        &ctx.ctrl.cancel_flag,
                        hydration_timeout_secs(task.size),
                        |msg| emit_log(ctx.app, msg),
                    )
                    .await?;
                }
            }

            emit_stage(ctx.app, "copy", format!("로컬 브리지 수신 중: {dst_name}"), ctx.skipped_stages);
            emit_progress(
                ctx.app,
                done,
                total,
                calc_percent(written_total, total, 0.25),
                format!("{}/{total} 로컬 쓰기 중 · {dst_name}", written_total + 1),
            );
            // R5-BUG-5 (H-1): 무결성 검증 비활성 이동에서도 복사 직전 출발지 (크기, ModTime)을 스냅샷해
            // Sync Gate 대기 중 원본 수정(TOCTOU)이 발생하면 삭제를 차단합니다.
            let pre_copy_src_freshness = if req.move_mode && !verify_move {
                ep_stat_file(ctx.rclone, src_ref, &task.src_rel, None)
                    .await
                    .ok()
                    .flatten()
                    .map(|s| (s.size, s.mod_time))
            } else {
                None
            };

            let file_t0 = Instant::now();
            ep_copy_file_and_wait(
                ctx,
                src_ref,
                &task.src_rel,
                dst_ref,
                &task.dst_rel,
                existed_before,
            )
            .await?;
            case2_transferred_bytes = case2_transferred_bytes.saturating_add(task.size);
            let _ = ctx
                .ctrl
                .record_throughput(task.size, file_t0.elapsed().as_secs_f64())
                .await;

            // R5-BUG-5 (H-1): Case 2 복사/일반 이동에서도 로컬 기록 직후 실제 파일 존재·크기를 검증해
            // 잘린(truncated) 0B 파일이 Sync Gate를 통과해 완료로 오보고되는 문제를 원천 차단
            if !verify_move {
                let dst_meta = std::fs::metadata(&dst_local).map_err(|e| {
                    format!(
                        "로컬 브리지 기록 후 도착 파일을 확인할 수 없습니다({}): {e}",
                        task.dst_rel
                    )
                })?;
                if dst_meta.is_dir() {
                    return Err(format!(
                        "도착지 경로가 파일이 아니라 폴더입니다: {}",
                        task.dst_rel
                    ));
                }
                let written_len = dst_meta.len();
                if task.raw_size >= 0 && written_len != task.size {
                    let live_src_size = ep_stat_file(ctx.rclone, src_ref, &task.src_rel, None)
                        .await
                        .ok()
                        .flatten()
                        .map(|s| s.size);
                    let matches_live =
                        matches!(live_src_size, Some(sz) if sz < 0 || sz as u64 == written_len);
                    if !matches_live {
                        return Err(format!(
                            "로컬 브리지 도착 파일 크기가 일치하지 않습니다: {} (기대 {} ≠ 실제 {} B)",
                            task.dst_rel,
                            format_bytes_human(task.size),
                            written_len
                        ));
                    }
                }
            }

            written_total += 1;
            created_dsts.push(CreatedDstRecord {
                rel_path: task.dst_rel.clone(),
                existed_before,
            });
            emit_dst_updated(ctx.app, &req.dst.fs, &req.dst_dir);
            emit_progress(
                ctx.app,
                done,
                total,
                calc_percent(written_total.saturating_sub(1), total, 0.50),
                format!("{written_total}/{total} 로컬 쓰기 완료 · {dst_name}"),
            );

            let local_verify = if verify_move {
                emit_stage(
                    ctx.app,
                    "verify",
                    format!("로컬 사본 해시 검증 중: {dst_name}"),
                    ctx.skipped_stages,
                );
                emit_progress(
                    ctx.app,
                    done,
                    total,
                    calc_percent(written_total.saturating_sub(1), total, 0.62),
                    format!("{written_total}/{total} 로컬 쓰기 완료 · 무결성 검증 중 · {dst_name}"),
                );
                // R4-BUG-2: 복사 직후 실시간 출발지 메타/해시와 대조 (오래된 사전 스냅샷 미사용)
                let outcome = verify_with_retries(
                    ctx,
                    src_ref,
                    dst_ref,
                    &task.src_rel,
                    &task.dst_rel,
                    common_hash.as_deref(),
                    None,
                )
                .await?;
                if outcome.passed {
                    let hash_disp = outcome
                        .hash_short
                        .as_deref()
                        .map(|h| format!(" ({h}…)"))
                        .unwrap_or_default();
                    emit_log(
                        ctx.app,
                        format!("  🔍 [로컬 검증 통과] {dst_name} — {}{hash_disp}", outcome.method),
                    );
                } else {
                    emit_log(
                        ctx.app,
                        format!(
                            "  🛡️ [원본 보호] {dst_name} 로컬 사본 검증 실패({}) → 원본 삭제를 차단합니다.",
                            outcome.reason
                        ),
                    );
                }
                Some(outcome)
            } else {
                None
            };

            if let Some(sp) = &src_local {
                if !req.move_mode && (!was_src_local || req.guard.force_evict_after_read) {
                    let _ = try_evict(ctx.app, sp, &req.src.provider, "출발지").await;
                }
            }

            written_records.push(WrittenBridgeRecord {
                task,
                dst_local,
                local_verify,
                existed_before,
                src_local,
                was_src_local,
                pre_copy_src_freshness,
            });
        }

        let _ = ctx
            .ctrl
            .record_throughput(
                case2_transferred_bytes,
                case2_copy_started.elapsed().as_secs_f64(),
            )
            .await;

        if written_records.is_empty() {
            continue;
        }

        emit_stage(
            ctx.app,
            "sync_gate",
            format!("[{}] 클라우드 반영 확인 중...", req.dst.label),
            ctx.skipped_stages,
        );
        emit_log(
            ctx.app,
            format!(
                "🔒 Sync Gate: [{}] 클라우드 반영 확인 중 ({}개 파일)...",
                req.dst.label,
                written_records.len()
            ),
        );

        for rec in written_records {
            let WrittenBridgeRecord {
                task,
                dst_local,
                local_verify,
                existed_before,
                src_local,
                was_src_local,
                pre_copy_src_freshness,
            } = rec;
            let dst_name = basename(&task.dst_rel);
            // R4-BUG-5: 가상 문서(raw_size < 0)이거나 일반 복사일 때는 로컬 실제 기록 크기를 사용해 Sync Gate 오판 방지
            let expected_sz = if let Some(v) = local_verify.as_ref() {
                if v.verified_size >= 0 {
                    v.verified_size
                } else {
                    std::fs::metadata(&dst_local)
                        .map(|m| m.len() as i64)
                        .unwrap_or(-1)
                }
            } else if task.raw_size < 0 {
                std::fs::metadata(&dst_local)
                    .map(|m| m.len() as i64)
                    .unwrap_or(-1)
            } else {
                std::fs::metadata(&dst_local)
                    .map(|m| m.len() as i64)
                    .unwrap_or(task.size as i64)
            };
            let (stall_secs, hard_timeout_secs) =
                sync_gate_timeouts(task.size, req.move_mode, &req.dst.provider);
            // BUG-3 & R4-BUG-1: OneDrive 이동 시 초기 낙관적 isUploaded=true(1~3.5초) 허위 완료를
            // 걸러내기 위한 최소 안정화 시간 + 연속 확인 횟수 적용
            let (min_settle_secs, required_streak) =
                sync_gate_settle_policy(req.move_mode, existed_before, &req.dst.provider);

            let res = macos_bridge::wait_until_uploaded(
                &dst_local.to_string_lossy(),
                if expected_sz >= 0 {
                    Some(expected_sz)
                } else {
                    None
                },
                min_settle_secs,
                required_streak,
                &ctx.ctrl.cancel_flag,
                stall_secs,
                hard_timeout_secs,
                |msg| emit_log(ctx.app, msg),
                |elapsed_sec, _info| {
                    emit_progress(
                        ctx.app,
                        done,
                        total,
                        calc_percent(done, total, 0.78),
                        format!(
                            "{written_total}/{total} 로컬 쓰기 완료 · 클라우드 반영 확인 중 · {elapsed_sec}초 ({dst_name})"
                        ),
                    );
                },
            )
            .await;

            match res {
                SyncGateResult::Cancelled => {
                    return Err("사용자가 전송을 취소했습니다.".to_string());
                }
                SyncGateResult::Uploaded(info) => {
                    emit_log(
                        ctx.app,
                        format!(
                            "  ☁️ 클라우드 반영 확인 완료: {dst_name} ({})",
                            info.user_summary()
                        ),
                    );
                    if req.move_mode {
                        let local_ok = local_verify.as_ref().map(|v| v.passed).unwrap_or(true);
                        if !local_ok {
                            let v = local_verify.unwrap();
                            if let Some(dir) = &task.origin_dir {
                                *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                            }
                            // BUG-9: 이동 원본이 보존될 때 임시 다운로드된 출발지 로컬 사본 회수
                            if let Some(sp) = &src_local {
                                if !was_src_local || req.guard.force_evict_after_read {
                                    let _ = try_evict(ctx.app, sp, &req.src.provider, "출발지").await;
                                }
                            }
                            report.push(VerificationItemRecord {
                                src_rel: task.src_rel,
                                dst_rel: task.dst_rel,
                                is_dir: false,
                                size: v.verified_size.max(task.size as i64),
                                verified: false,
                                method: v.method,
                                hash_algo: v.hash_algo,
                                hash_short: None,
                                source_action: "protected".into(),
                                cloud_sync_state: "confirmed".into(),
                                skipped: false,
                                kept_local_after_evict: true,
                                note: v.reason,
                            });
                            done += 1;
                            emit_progress(
                                ctx.app,
                                done,
                                total,
                                calc_percent(done, total, 0.0),
                                format!("{done}/{total} 원본 보호 · {dst_name}"),
                            );
                            continue;
                        }

                        // R2-BUG-7 & R4-BUG-1: Sync Gate 통과 후 안정화 재확인 (해시 + 최종 업로드 상태 이중 확인)
                        let mut stability_ok = true;
                        let mut stability_fail_reason =
                            "Sync Gate 이후 파일 상태 변동 감지".to_string();
                        if verify_move {
                            tokio::time::sleep(Duration::from_millis(800)).await;
                            // R4-BUG-1: 원본 삭제 직전 File Provider 오류(OneDriveItemError 등) 지연 발생 여부 최종 재확인
                            let final_sync = macos_bridge::check_upload_state(
                                &dst_local.to_string_lossy(),
                                if expected_sz >= 0 {
                                    Some(expected_sz)
                                } else {
                                    None
                                },
                            )
                            .await;
                            if final_sync.state != UploadState::Uploaded {
                                stability_ok = false;
                                stability_fail_reason = format!(
                                    "최종 클라우드 동기화 재확인 실패 ({})",
                                    final_sync.user_summary()
                                );
                            }
                            if stability_ok {
                                let recheck_hash_algo =
                                    if existed_before || task.size <= 64 * 1024 * 1024 {
                                        local_verify.as_ref().and_then(|v| v.hash_algo.as_deref())
                                    } else {
                                        None
                                    };
                                let expected_hash_prefix = local_verify
                                    .as_ref()
                                    .and_then(|v| v.hash_short.as_deref());
                                match ep_stat_file(
                                    ctx.rclone,
                                    dst_ref,
                                    &task.dst_rel,
                                    recheck_hash_algo,
                                )
                                .await
                                {
                                    Ok(Some(st))
                                        if !st.is_dir
                                            && (expected_sz < 0 || st.size == expected_sz) =>
                                    {
                                        // R3-BUG-1: 해시 재검증이 요청된 경우 도착지 해시가 누락되거나 불일치하면 즉시 원본 보호
                                        if let (Some(_), Some(exp_short)) =
                                            (recheck_hash_algo, expected_hash_prefix)
                                        {
                                            match st.hash.as_deref() {
                                                Some(got_hash)
                                                    if short_hash(got_hash)
                                                        .eq_ignore_ascii_case(exp_short) => {}
                                                _ => {
                                                    stability_ok = false;
                                                    stability_fail_reason =
                                                        "안정화 재확인 중 해시 변동/누락 감지"
                                                            .to_string();
                                                }
                                            }
                                        }
                                    }
                                    _ => {
                                        stability_ok = false;
                                    }
                                }
                            }
                        }

                        if !stability_ok {
                            if let Some(dir) = &task.origin_dir {
                                *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                            }
                            if let Some(sp) = &src_local {
                                if !was_src_local || req.guard.force_evict_after_read {
                                    let _ = try_evict(ctx.app, sp, &req.src.provider, "출발지").await;
                                }
                            }
                            emit_log(
                                ctx.app,
                                format!(
                                    "  🛡️ [원본 보호] {dst_name} 업로드 직후 안정화 재확인 실패({stability_fail_reason}) → 원본 보존"
                                ),
                            );
                            report.push(VerificationItemRecord {
                                src_rel: task.src_rel,
                                dst_rel: task.dst_rel,
                                is_dir: false,
                                size: task.size as i64,
                                verified: false,
                                method: "안정화 재확인 실패".into(),
                                hash_algo: common_hash.clone(),
                                hash_short: None,
                                source_action: "protected".into(),
                                cloud_sync_state: "delayed".into(),
                                skipped: false,
                                kept_local_after_evict: true,
                                note: stability_fail_reason,
                            });
                        } else {
                            // R3-BUG-6: 800ms 안정화 재확인 도중 사용자가 취소한 경우 원본 삭제를 중단
                            if ctx.ctrl.cancel_flag.load(Ordering::Relaxed) {
                                return Err("사용자가 전송을 취소했습니다.".to_string());
                            }
                            emit_stage(
                                ctx.app,
                                "commit",
                                format!("검증·업로드 완료 후 원본 삭제: {dst_name}"),
                                ctx.skipped_stages,
                            );
                            emit_progress(
                                ctx.app,
                                done,
                                total,
                                calc_percent(done, total, 0.90),
                                format!("{}/{total} 원본 정리 중 · {dst_name}", done + 1),
                            );
                            let (method, algo, short_h, size_val, note, freshness_guard) =
                                match local_verify {
                                    Some(v) => (
                                        format!("{} + Sync Gate", v.method),
                                        v.hash_algo,
                                        v.hash_short,
                                        v.verified_size,
                                        format!("{} · 클라우드 서버 업로드 확정", v.reason),
                                        Some((v.verified_size, v.verified_src_mod_time)),
                                    ),
                                    None => (
                                        "Sync Gate 완료 (해시 검증 없음)".into(),
                                        None,
                                        None,
                                        expected_sz.max(0),
                                        "클라우드 서버 업로드 확인 완료".into(),
                                        pre_copy_src_freshness,
                                    ),
                                };
                            // R2-BUG-7: 원본 삭제 순간에도 도착지 클라우드+로컬 이중 안전을 유지하기 위해
                            // 원본 삭제 완료 후 도착지 로컬 캐시를 비웁니다.
                            let deleted = commit_source_delete(
                                ctx,
                                src_ref,
                                task,
                                SourceDeleteMeta {
                                    size: size_val,
                                    verified: verify_move,
                                    method,
                                    hash_algo: algo,
                                    hash_short: short_h,
                                    cloud_sync_state: "confirmed".into(),
                                    kept_local_after_evict: false,
                                    note: note.clone(),
                                    log_prefix: "검증·업로드 확인 후 원본 삭제 완료".into(),
                                    src_freshness_guard: freshness_guard,
                                },
                                &mut dir_protected_counts,
                                committed_dsts,
                                report,
                            )
                            .await;
                            if !deleted {
                                if let Some(sp) = &src_local {
                                    if !was_src_local || req.guard.force_evict_after_read {
                                        let _ = try_evict(ctx.app, sp, &req.src.provider, "출발지").await;
                                    }
                                }
                            }
                            let evicted =
                                try_evict(ctx.app, &dst_local, &req.dst.provider, "도착지").await;
                            if !evicted {
                                report.evict_kept_local_count += 1;
                                if let Some(last_rec) = report.items.last_mut() {
                                    last_rec.kept_local_after_evict = true;
                                    last_rec.note = format!("{} · 로컬 사본 유지", last_rec.note);
                                }
                            }
                        }
                    } else {
                        let evicted =
                            try_evict(ctx.app, &dst_local, &req.dst.provider, "도착지").await;
                        let kept_local = !evicted;
                        report.push(VerificationItemRecord {
                            src_rel: task.src_rel,
                            dst_rel: task.dst_rel,
                            is_dir: false,
                            size: task.size as i64,
                            verified: false,
                            method: "클라우드 반영 확인 (해시 검증 없음)".into(),
                            hash_algo: None,
                            hash_short: None,
                            source_action: "kept".into(),
                            cloud_sync_state: "confirmed".into(),
                            skipped: false,
                            kept_local_after_evict: kept_local,
                            note: if kept_local {
                                "클라우드 반영 확인 완료 · 로컬 사본 유지".into()
                            } else {
                                "클라우드 반영 확인 및 로컬 캐시 비우기 완료".into()
                            },
                        });
                    }
                }
                SyncGateResult::Stalled(info) | SyncGateResult::Timeout(info) => {
                    if req.move_mode {
                        if let Some(dir) = &task.origin_dir {
                            *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                        }
                        if let Some(sp) = &src_local {
                            if !was_src_local || req.guard.force_evict_after_read {
                                let _ = try_evict(ctx.app, sp, &req.src.provider, "출발지").await;
                            }
                        }
                        emit_log(
                            ctx.app,
                            format!(
                                "  🛡️ [원본 보존] {dst_name} — 클라우드 반영 확인 지연으로 Evict 및 출발지 원본 삭제를 건너뜁니다. ({})",
                                info.user_summary()
                            ),
                        );
                        let (algo, short_h) = match &local_verify {
                            Some(v) => (v.hash_algo.clone(), v.hash_short.clone()),
                            None => (None, None),
                        };
                        report.push(VerificationItemRecord {
                            src_rel: task.src_rel,
                            dst_rel: task.dst_rel,
                            is_dir: false,
                            size: task.size as i64,
                            verified: false,
                            method: "클라우드 반영 확인 지연".into(),
                            hash_algo: algo,
                            hash_short: short_h,
                            source_action: "protected".into(),
                            cloud_sync_state: "delayed".into(),
                            skipped: false,
                            kept_local_after_evict: true,
                            note: format!(
                                "도착지 로컬 사본 유지 · 업로드 확인 지연으로 출발지 원본 보존 ({})",
                                info.user_summary()
                            ),
                        });
                    } else {
                        emit_log(
                            ctx.app,
                            format!(
                                "  ℹ️ [{dst_name}] 로컬 쓰기 완료 — 클라우드 반영 확인 지연으로 로컬 사본을 유지하고 백그라운드에서 반영 완료를 계속 감시합니다. ({})",
                                info.user_summary()
                            ),
                        );
                        let initial_meta = std::fs::metadata(&dst_local).ok();
                        let initial_mtime = initial_meta.as_ref().and_then(|m| m.modified().ok());
                        spawn_delayed_sync_watcher(
                            ctx.app.clone(),
                            ctx.ctrl.running.clone(),
                            dst_local.clone(),
                            req.dst.fs.clone(),
                            req.dst_dir.clone(),
                            task.dst_rel.clone(),
                            req.dst.provider.clone(),
                            if expected_sz >= 0 {
                                Some(expected_sz)
                            } else {
                                None
                            },
                            initial_mtime,
                        );
                        report.push(VerificationItemRecord {
                            src_rel: task.src_rel,
                            dst_rel: task.dst_rel,
                            is_dir: false,
                            size: task.size as i64,
                            verified: false,
                            method: "로컬 쓰기 완료 · 반영 확인 지연".into(),
                            hash_algo: None,
                            hash_short: None,
                            source_action: "kept".into(),
                            cloud_sync_state: "delayed".into(),
                            skipped: false,
                            kept_local_after_evict: true,
                            note: format!(
                                "로컬 쓰기·크기 확인 완료 · 백그라운드 동기화 감시 중 ({})",
                                info.user_summary()
                            ),
                        });
                    }
                }
                SyncGateResult::Error(info) => {
                    // R2-BUG-6: macOS File Provider 업로드 오류(용량 부족·동기화 충돌 등) 즉시 감지 → 원본 절대 보존 & Evict 금지
                    if req.move_mode {
                        if let Some(dir) = &task.origin_dir {
                            *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                        }
                        if let Some(sp) = &src_local {
                            if !was_src_local || req.guard.force_evict_after_read {
                                let _ = try_evict(ctx.app, sp, &req.src.provider, "출발지").await;
                            }
                        }
                    }
                    emit_log(
                        ctx.app,
                        format!(
                            "  🛡️ [원본 보존] {dst_name} — 클라우드 업로드 오류로 Evict 및 출발지 원본 삭제를 차단합니다. ({})",
                            info.user_summary()
                        ),
                    );
                    let (algo, short_h) = match &local_verify {
                        Some(v) => (v.hash_algo.clone(), v.hash_short.clone()),
                        None => (None, None),
                    };
                    report.push(VerificationItemRecord {
                        src_rel: task.src_rel,
                        dst_rel: task.dst_rel,
                        is_dir: false,
                        size: task.size as i64,
                        verified: false,
                        method: "클라우드 업로드 오류".into(),
                        hash_algo: algo,
                        hash_short: short_h,
                        source_action: if req.move_mode {
                            "protected".into()
                        } else {
                            "kept".into()
                        },
                        // R5-BUG-2: 업로드 오류를 '지연(delayed)'으로 위장하지 않고 'error'로 정확히 기록
                        cloud_sync_state: "error".into(),
                        skipped: false,
                        kept_local_after_evict: true,
                        note: format!(
                            "클라우드 동기화 오류 감지 — 로컬 사본 및 원본 안전 보존 ({})",
                            info.user_summary()
                        ),
                    });
                }
                SyncGateResult::Unsupported(info) => {
                    if req.move_mode {
                        if let Some(dir) = &task.origin_dir {
                            *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                        }
                        if let Some(sp) = &src_local {
                            if !was_src_local || req.guard.force_evict_after_read {
                                let _ = try_evict(ctx.app, sp, &req.src.provider, "출발지").await;
                            }
                        }
                    }
                    emit_log(
                        ctx.app,
                        format!(
                            "  ⚠️ [{dst_name}] 자동 업로드 상태 조회 미지원 — 안전을 위해 Evict 및 이동 원본 삭제는 건너뜁니다. ({})",
                            info.user_summary()
                        ),
                    );
                    let (method, algo, short_h) = match local_verify {
                        Some(v) => (
                            format!("{} (Sync Gate 미지원)", v.method),
                            v.hash_algo,
                            v.hash_short,
                        ),
                        None => ("반영 자동확인 미지원 (해시 검증 없음)".into(), None, None),
                    };
                    report.push(VerificationItemRecord {
                        src_rel: task.src_rel,
                        dst_rel: task.dst_rel,
                        is_dir: false,
                        size: task.size as i64,
                        verified: false,
                        method,
                        hash_algo: algo,
                        hash_short: short_h,
                        source_action: if req.move_mode {
                            "protected".into()
                        } else {
                            "kept".into()
                        },
                        cloud_sync_state: "unsupported".into(),
                        skipped: false,
                        kept_local_after_evict: true,
                        note: format!(
                            "자동 업로드 확인 미지원으로 안전을 위해 로컬 사본 유지 ({})",
                            info.user_summary()
                        ),
                    });
                }
            }

            done += 1;
            let pct = if done == total {
                99
            } else {
                calc_percent(done, total, 0.0)
            };
            emit_progress(ctx.app, done, total, pct, format!("{done}/{total} 완료 · {dst_name}"));
        }

        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // BUG-7: 무결성 검증 이동이 꺼진 일반 이동에서도 빈 원본 폴더 정리 수행 (보호·건너뜀 폴더는 자동 제외)
    if req.move_mode {
        cleanup_empty_source_dirs(ctx, src_ref, &origin_dirs, &dir_protected_counts, report).await;
    }

    Ok(())
}

/// BE-1 & R5-BUG-10 (M-2): 복사 모드에서 Sync Gate가 지연으로 끝난 Mode B 파일을 백그라운드에서 계속 감시.
/// - 동시 실행 워처를 최대 4개로 제한해 오프라인 대량 배치 시 서브프로세스 폭주 방지
/// - UploadState::Error 감지 시 즉시 종료 (오류 파일 Evict 금지)
/// - 사용자 수정(mtime/크기 변동) 또는 새 전송 진행 중에는 Evict 중단
/// - 연속 2회 Uploaded 확인 후에만 공식 evictUbiquitousItem 호출
#[allow(clippy::too_many_arguments)]
fn spawn_delayed_sync_watcher(
    app: AppHandle,
    transfer_running: Arc<AtomicBool>,
    dst_local: std::path::PathBuf,
    dst_fs: String,
    dst_dir: String,
    dst_rel: String,
    provider: String,
    expected_size: Option<i64>,
    initial_mtime: Option<SystemTime>,
) {
    tokio::spawn(async move {
        let sem = delayed_watcher_semaphore();
        let Ok(_permit) = sem.acquire_owned().await else {
            return;
        };
        let path_str = dst_local.to_string_lossy().to_string();
        let name = basename(&dst_rel);
        let mut uploaded_streak: u32 = 0;
        // 5초 간격으로 최대 10분간 후속 업로드 완료 여부를 감시
        for _ in 0..120 {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let info = macos_bridge::check_upload_state(&path_str, expected_size).await;
            if !info.exists || info.state == UploadState::Error {
                return;
            }
            if let Some(exp_mt) = initial_mtime {
                if let Ok(cur_meta) = std::fs::metadata(&dst_local) {
                    if let Ok(cur_mt) = cur_meta.modified() {
                        if cur_mt != exp_mt {
                            // 사용자가 파일을 수정했으므로 백그라운드 Evict를 안전하게 중단
                            return;
                        }
                    }
                }
            }
            if info.state == UploadState::Uploaded {
                uploaded_streak += 1;
                if uploaded_streak < 2 {
                    continue;
                }
                if transfer_running.load(Ordering::Relaxed) {
                    // 다른 전송이 진행 중이면 충돌 방지를 위해 Evict를 보류
                    continue;
                }
                emit_log(
                    &app,
                    format!(
                        "  ☁️ [후속 확인 완료] {name} — 클라우드 서버 반영이 완료되었습니다. ({})",
                        info.user_summary()
                    ),
                );
                // Sync Gate 통과가 확정된 뒤에만 공식 evictUbiquitousItem 호출
                let evicted = try_evict(&app, &dst_local, &provider, "도착지").await;
                let _ = app.emit(
                    "delayed-sync-resolved",
                    DelayedSyncResolvedEvent {
                        dst_fs,
                        dst_dir,
                        dst_rel,
                        evicted,
                    },
                );
                return;
            } else {
                uploaded_streak = 0;
            }
        }
    });
}

pub async fn execute_transfer(
    app: AppHandle,
    rclone: RcloneClient,
    ctrl: TransferController,
    req: TransferRequest,
) {
    ctrl.cancel_flag.store(false, Ordering::Relaxed);
    ctrl.clear_cancelled_dst().await;
    // BE-1 & P0-2: 취소·실패 시 비정상 속도 샘플이 EWMA에 남지 않도록 시작 전 값을 스냅샷
    let ewma_before_run = ctrl.get_ewma_speed().await;
    let op_name = if req.move_mode { "이동" } else { "복사" };
    // P0-4: 무결성 검증 이동이 켜져 있으면 같은 드라이브(iCloud 내부, Google 내부 포함) 이동에서도 검증 수행
    let verified_move = req.move_mode && req.guard.verify_before_delete;

    let mut skipped_stages: Vec<String> = Vec::new();
    if !verified_move {
        skipped_stages.push("verify".to_string());
        skipped_stages.push("commit".to_string());
    }
    if !req.dst.is_local_bridge {
        skipped_stages.push("sync_gate".to_string());
    }

    let ctx = TransferCtx {
        app: &app,
        rclone: &rclone,
        ctrl: &ctrl,
        skipped_stages: &skipped_stages,
    };

    emit_log(
        &app,
        format!(
            "🚀 [{} → {}] {}개 항목 {}{} 시작 (충돌 정책: {})",
            req.src.label,
            req.dst.label,
            req.items.len(),
            if verified_move { "무손실 검증 " } else { "" },
            op_name,
            req.conflict_policy
        ),
    );

    let common_hash = if verified_move {
        let src_h = rclone.fs_hashes(&req.src.fs).await;
        let dst_h = rclone.fs_hashes(&req.dst.fs).await;
        let negotiated = negotiate_common_hash(&src_h, &dst_h);
        match &negotiated {
            Some(algo) => emit_log(
                &app,
                format!(
                    "🔎 [사전 점검] 공통 해시 알고리즘 선택: {} (바이트 무결성 검증 활성)",
                    algo.to_uppercase()
                ),
            ),
            None => emit_log(
                &app,
                "🔎 [사전 점검] 공통 해시 미지원 API 조합 → 크기·존재 실용형 무결성 검증 모드 적용",
            ),
        }
        negotiated
    } else {
        None
    };

    let mut report = TransferReport::new(req.move_mode, verified_move, common_hash.clone());
    let mut created_dsts: Vec<CreatedDstRecord> = Vec::new();
    let mut created_dst_dirs: HashSet<String> = HashSet::new();
    let mut committed_dsts: HashSet<String> = HashSet::new();

    let outcome: Result<(), String> = async {
        // P0-4: 양쪽 모두 Mode A일 때만 직접 경로 사용; 출발/도착 중 하나라도 로컬 브리지(같은 iCloud 포함)이면 run_bridged로 검증·Sync Gate·Evict 수행
        if !req.src.is_local_bridge && !req.dst.is_local_bridge {
            if verified_move {
                run_verified_direct_move(
                    &ctx,
                    &req,
                    common_hash,
                    &mut report,
                    &mut created_dsts,
                    &mut created_dst_dirs,
                    &mut committed_dsts,
                )
                .await?;
            } else {
                run_direct(
                    &ctx,
                    &req,
                    &mut report,
                    &mut created_dsts,
                    &mut created_dst_dirs,
                    &mut committed_dsts,
                )
                .await?;
            }
            return Ok(());
        }

        let (tasks, origin_dirs, dir_tasks) = expand_items(
            &ctx,
            &req.src,
            &req.dst,
            &req.items,
            &req.dst_dir,
            req.guard.fix_korean_filenames,
            &req.conflict_policy,
        )
        .await?;
        if tasks.is_empty() && dir_tasks.is_empty() {
            return Err("전송할 파일 또는 폴더가 없습니다.".to_string());
        }

        // P0-3, BUG-8 & R5-BUG-9: 빈 폴더 및 새로 생성될 도착 폴더를 먼저 생성·검증하고
        // 파일-폴더 충돌로 건너뛴 하위 경로는 tasks에서도 사전 제외
        let mut dir_protected_counts: HashMap<String, usize> = HashMap::new();
        let skipped_dir_prefixes = ensure_destination_dirs(
            &ctx,
            &req,
            &dir_tasks,
            &mut dir_protected_counts,
            &mut report,
            &mut created_dst_dirs,
        )
        .await?;
        let tasks = filter_tasks_under_skipped_dirs(
            &app,
            tasks,
            &skipped_dir_prefixes,
            is_case_insensitive_endpoint(&req.dst),
            &mut report,
            &mut dir_protected_counts,
        );

        if tasks.is_empty() {
            if req.move_mode {
                let src_ref = FsRef::from_endpoint(&req.src);
                cleanup_empty_source_dirs(
                    &ctx,
                    src_ref,
                    &origin_dirs,
                    &dir_protected_counts,
                    &mut report,
                )
                .await;
            }
            return Ok(());
        }

        let total_bytes: u64 = tasks.iter().map(|t| t.size).sum();
        emit_log(
            &app,
            format!(
                "총 {}개 파일 ({}) 감지됨",
                tasks.len(),
                format_bytes_human(total_bytes)
            ),
        );
        run_bridged(
            &ctx,
            &req,
            tasks,
            origin_dirs,
            dir_protected_counts,
            common_hash,
            &mut report,
            &mut created_dsts,
            &mut committed_dsts,
        )
        .await?;
        Ok(())
    }
    .await;

    ctrl.running.store(false, Ordering::Relaxed);
    let was_cancelled = ctrl.cancel_flag.load(Ordering::Relaxed);

    match outcome {
        Ok(()) => {
            let total_items = report.total_items();
            let total_deleted = report.deleted_count + report.dir_deleted_count;
            let total_completed = report.completed_count + report.dir_completed_count;
            let skipped_only = total_items > 0 && report.skipped_count == total_items;
            let result_status = if skipped_only {
                "skipped_only"
            } else if report.protected_count > 0 || report.cloud_error_count > 0 {
                "protected"
            } else if report.cloud_delayed_count > 0 {
                "delayed"
            } else {
                "ok"
            };

            let end_stage = match result_status {
                "skipped_only" => "skipped_only",
                "delayed" => "delayed",
                _ => "done",
            };
            emit_stage(&app, end_stage, "작업 종료", &skipped_stages);

            // B4, P11, P16, R5-BUG-2 & R5-BUG-10: 파일/폴더 이중 집계 제거 + 업로드 오류 명시
            let summary_msg = if skipped_only {
                format!(
                    "충돌로 {}개 건너뜀 · 기존 도착 파일 유지 · 새로 전송한 파일 없음",
                    report.skipped_count
                )
            } else if report.cloud_error_count > 0 && !verified_move {
                format!(
                    "⚠️ 클라우드 업로드 오류 {}건 감지 — 로컬 사본 및 원본을 안전하게 보존했습니다 (리포트를 확인해 주세요)",
                    report.cloud_error_count
                )
            } else if verified_move {
                if report.protected_count > 0 {
                    format!(
                        "검증 이동 완료: {}/{}개 검증·삭제 완료, {}개 원본 안전 보존 (검증 리포트를 확인해 주세요)",
                        total_deleted, total_items, report.protected_count
                    )
                } else if report.skipped_count > 0 {
                    format!(
                        "검증 이동 완료: {}개 검증·삭제 · {}개 건너뜀 (해시/크기 검증 후 원본 정리)",
                        total_deleted, report.skipped_count
                    )
                } else if report.total_files == 0 && report.total_dirs > 0 {
                    format!(
                        "✅ 검증 이동 완료: 총 {}개 폴더 생성 확인 후 원본 빈 폴더 정리 완료",
                        report.dir_deleted_count.max(report.dir_completed_count)
                    )
                } else if report.total_dirs > 0 {
                    format!(
                        "✅ 무손실 검증 이동 완료: 파일 {}개 · 폴더 {}개 해시/크기 검증 후 원본 정리 완료",
                        report.total_files, report.total_dirs
                    )
                } else {
                    format!(
                        "✅ 무손실 검증 이동 완료: 총 {}개 파일 해시/크기 검증 후 원본 정리 완료",
                        report.deleted_count
                    )
                }
            } else if report.cloud_delayed_count > 0 {
                format!(
                    "로컬 쓰기 완료 · 클라우드 반영 확인 지연 {}건 (원본 유지 · 로컬 사본 유지 · 백그라운드 감시 중)",
                    report.cloud_delayed_count
                )
            } else if report.skipped_count > 0 {
                if req.move_mode {
                    format!(
                        "일반 이동 완료: {}개 이동 · {}개 건너뜀 (해시 검증 없음)",
                        total_completed, report.skipped_count
                    )
                } else {
                    format!(
                        "복사 완료: {}개 전송 · {}개 건너뜀 (원본 유지 · 해시 검증 없음)",
                        total_completed, report.skipped_count
                    )
                }
            } else if !req.move_mode {
                if report.total_files == 0 && report.total_dirs > 0 {
                    format!(
                        "✅ 복사 완료: 총 {}개 폴더 생성 완료 (원본 유지 · 해시 검증 없음)",
                        report.total_dirs
                    )
                } else {
                    format!(
                        "✅ 복사 완료: 총 {}개 항목 전송 완료 (원본 유지 · 해시 검증 없음)",
                        total_items
                    )
                }
            } else {
                format!("✅ 일반 {op_name} 완료: 총 {}개 항목 처리 (해시 검증 없음)", total_items)
            };
            let _ = app.emit(
                "transfer-finished",
                TransferFinishedEvent {
                    ok: true,
                    cancelled: false,
                    move_mode: req.move_mode,
                    result_status: result_status.to_string(),
                    message: summary_msg,
                    report: Some(report),
                    dst_endpoint: Some(req.dst),
                    created_dst_paths: Vec::new(),
                    created_dst_dirs: Vec::new(),
                },
            );
        }
        Err(msg) => {
            // BE-1 & P0-2: 취소·실패한 전송에서 기록된 속도 샘플을 되돌려 다음 유휴 한도가 0.25 GB에 고정되지 않도록 차단
            ctrl.set_ewma_speed(ewma_before_run).await;

            // R5-BUG-10 (M-3): 파일명에 '취소'가 포함된 실제 오류(예: 계약취소서.pdf 크기 불일치)를
            // 사용자 취소로 오분류하지 않도록 cancel_flag 또는 정확히 일치하는 취소 센티넬만 인정
            let is_cancel = was_cancelled || msg == CANCELLED_ERR_MSG;
            if is_cancel {
                emit_stage(&app, "cancelled", "전송 취소됨", &skipped_stages);
            } else {
                emit_stage(&app, "failed", "전송 실패", &skipped_stages);
            }
            let final_msg = if is_cancel {
                "사용자가 전송을 취소했습니다.".to_string()
            } else {
                msg
            };
            // R2-BUG-1: 이미 출발지 원본이 삭제 확정된 이동 파일은 취소 잔여 정리 목록에서 영구 제외 (유일 사본 유실 원천 차단)
            for item in &report.items {
                if item.source_action == "deleted" {
                    committed_dsts.insert(item.dst_rel.clone());
                }
            }
            let new_dst_records: Vec<CreatedDstRecord> = if is_cancel {
                filter_safe_cancel_remnants(created_dsts, &committed_dsts)
            } else {
                Vec::new()
            };
            let cleanable_dirs_list: Vec<String> = if is_cancel {
                filter_cleanable_cancel_dirs(&created_dst_dirs, &committed_dsts)
            } else {
                Vec::new()
            };
            if is_cancel && (!new_dst_records.is_empty() || !cleanable_dirs_list.is_empty()) {
                let allowed_set: HashSet<String> = new_dst_records
                    .iter()
                    .map(|c| c.rel_path.clone())
                    .collect();
                let allowed_dirs_set: HashSet<String> =
                    cleanable_dirs_list.iter().cloned().collect();
                ctrl.record_cancelled_dst(req.dst.fs.clone(), allowed_set, allowed_dirs_set)
                    .await;
            }
            let _ = app.emit(
                "transfer-finished",
                TransferFinishedEvent {
                    ok: false,
                    cancelled: is_cancel,
                    move_mode: req.move_mode,
                    result_status: if is_cancel {
                        "cancelled".to_string()
                    } else {
                        "failed".to_string()
                    },
                    message: final_msg,
                    report: if report.total_items() > 0 {
                        Some(report)
                    } else {
                        None
                    },
                    dst_endpoint: Some(req.dst),
                    created_dst_paths: new_dst_records,
                    created_dst_dirs: cleanable_dirs_list,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_verified_move_hash_match_passes() {
        let src = FileStat {
            size: 1024,
            is_dir: false,
            hash: Some("a87dd243d78f06b38ab1453e15e3abab".into()),
            mod_time: String::new(),
        };
        let dst = FileStat {
            size: 1024,
            is_dir: false,
            hash: Some("A87DD243D78F06B38AB1453E15E3ABAB".into()),
            mod_time: String::new(),
        };
        let out = evaluate_stat_pair(Some(&src), Some(&dst), Some("sha256"));
        assert!(out.passed);
        assert_eq!(out.method, "SHA256 일치");
        assert_eq!(out.hash_short.as_deref(), Some("A87DD243D7"));
    }

    #[test]
    fn test_verified_move_hash_mismatch_protects_source() {
        let src = FileStat {
            size: 1024,
            is_dir: false,
            hash: Some("1111111111111111".into()),
            mod_time: String::new(),
        };
        let dst = FileStat {
            size: 1024,
            is_dir: false,
            hash: Some("2222222222222222".into()),
            mod_time: String::new(),
        };
        let out = evaluate_stat_pair(Some(&src), Some(&dst), Some("md5"));
        assert!(!out.passed, "Hash mismatch MUST fail verification and protect source");
        assert!(out.reason.contains("불일치"));
    }

    #[test]
    fn test_verified_move_size_mismatch_and_missing_dst_protect_source() {
        let src = FileStat {
            size: 4096,
            is_dir: false,
            hash: None,
            mod_time: String::new(),
        };
        let truncated = FileStat {
            size: 2048,
            is_dir: false,
            hash: None,
            mod_time: String::new(),
        };
        assert!(!evaluate_stat_pair(Some(&src), Some(&truncated), None).passed);
        assert!(!evaluate_stat_pair(Some(&src), None, None).passed);
    }

    #[test]
    fn test_verified_move_practical_api_fallback_and_virtual_doc_protection() {
        let src = FileStat {
            size: 2048,
            is_dir: false,
            hash: None,
            mod_time: String::new(),
        };
        let dst = FileStat {
            size: 2048,
            is_dir: false,
            hash: None,
            mod_time: String::new(),
        };
        let ok = evaluate_stat_pair(Some(&src), Some(&dst), None);
        assert!(ok.passed);
        assert!(ok.method.contains("실용형"));

        let vdoc = FileStat {
            size: -1,
            is_dir: false,
            hash: None,
            mod_time: String::new(),
        };
        let protected = evaluate_stat_pair(Some(&vdoc), Some(&vdoc), None);
        assert!(!protected.passed);
        assert_eq!(protected.method, "가상 문서 보호");
    }

    #[test]
    fn test_negotiate_common_hash_priority() {
        let local = vec!["md5".into(), "sha1".into(), "sha256".into(), "quickxor".into()];
        let gdrive = vec!["md5".into(), "sha1".into(), "sha256".into()];
        let onedrive_biz = vec!["quickxor".into()];
        assert_eq!(negotiate_common_hash(&local, &gdrive).as_deref(), Some("sha256"));
        assert_eq!(negotiate_common_hash(&local, &onedrive_biz).as_deref(), Some("quickxor"));
        assert_eq!(negotiate_common_hash(&gdrive, &onedrive_biz), None);
    }

    #[test]
    fn test_adaptive_disk_guard_scales_with_ssd_speed_and_workload() {
        let g = GB as u64;
        let m = MB as u64;

        let p1 = compute_adaptive_plan(120 * g, 512 * g, Some(40.0 * m as f64), 18 * g, 6, 1);
        assert!((20 * g..=21 * g).contains(&p1.reserve_bytes));
        assert!((5 * g..=7 * g).contains(&p1.batch_limit_bytes));
        assert!(p1.speed_measured);

        let p2 = compute_adaptive_plan(120 * g, 512 * g, Some(5.0 * m as f64), 10 * g, 2000, 1);
        assert!((280 * m..=330 * m).contains(&p2.batch_limit_bytes));
        assert_eq!(p2.max_files_per_batch, 150);

        let p3 = compute_adaptive_plan(12 * g, 256 * g, Some(30.0 * m as f64), 8 * g, 20, 2);
        assert!((7 * g..=8 * g).contains(&p3.reserve_bytes));
        assert!(p3.avail_buffer_bytes >= 2 * g);
        assert!((450 * m..=650 * m).contains(&p3.batch_limit_bytes));

        let p4 = compute_adaptive_plan((3.2 * GB) as u64, 256 * g, Some(50.0 * m as f64), 2 * g, 5, 1);
        assert_eq!(p4.reserve_bytes, 4 * g);
        assert_eq!(p4.avail_buffer_bytes, 0);
        assert_eq!(p4.batch_limit_bytes, 0);

        // P0-2: 여유 64.1 GB, 전체 228 GB (Mac 실측) + warmup 20 MB/s → 선택 없음/14 B/1 MB 모두 ~1.17 GB 유지 (0.25 GB 낙하 방지)
        let mac_idle = compute_adaptive_plan((64.1 * GB) as u64, 228 * g, None, 0, 0, 1);
        assert_eq!(mac_idle.reserve_bytes, 10 * g);
        assert!((1100 * m..=1250 * m).contains(&mac_idle.batch_limit_bytes));

        let mac_14b = compute_adaptive_plan((64.1 * GB) as u64, 228 * g, None, 14, 1, 1);
        assert_eq!(mac_14b.batch_limit_bytes, mac_idle.batch_limit_bytes);

        let mac_1mb = compute_adaptive_plan((64.1 * GB) as u64, 228 * g, None, m, 1, 1);
        assert_eq!(mac_1mb.batch_limit_bytes, mac_idle.batch_limit_bytes);

        // 대용량 디스크 + 고속 네트워크에서는 충분한 한도 유지
        let p5 = compute_adaptive_plan(400 * g, 1024 * g, Some(150.0 * m as f64), (2.5 * GB) as u64, 10, 1);
        assert_eq!(p5.reserve_bytes, 30 * g);
        assert!((8 * g..=10 * g).contains(&p5.batch_limit_bytes));
    }

    #[test]
    fn test_ewma_speed_updates_and_filters_tiny_noise() {
        let m = MB as u64;
        // 4 MB 미만 소용량 노이즈 및 2 MB/s 미만 비정상 저속 샘플은 EWMA에 반영하지 않음
        assert_eq!(update_ewma_speed(None, 50_000, 0.5), None);
        assert_eq!(update_ewma_speed(None, m, 2.0), None);
        assert_eq!(update_ewma_speed(None, 5 * m, 10.0), None); // 0.5 MB/s 저속 샘플 차단
        let v1 = update_ewma_speed(None, 50 * m, 1.0).unwrap();
        assert!((v1 - 50.0 * MB).abs() < 10.0);
        let v2 = update_ewma_speed(Some(v1), 100 * m, 1.0).unwrap();
        assert!((v2 - 70.0 * MB).abs() < 10.0);
    }

    #[test]
    fn test_report_counts_hash_and_size_both_and_separates_copy_mode() {
        let mut mv = TransferReport::new(true, true, Some("sha256".into()));
        assert_eq!(mv.report_kind, "verified_move");
        mv.push(VerificationItemRecord {
            src_rel: "a.txt".into(),
            dst_rel: "a.txt".into(),
            is_dir: false,
            size: 100,
            verified: true,
            method: "SHA256 일치".into(),
            hash_algo: Some("sha256".into()),
            hash_short: Some("abcdef1234".into()),
            source_action: "deleted".into(),
            cloud_sync_state: "na".into(),
            skipped: false,
            kept_local_after_evict: false,
            note: "ok".into(),
        });
        assert_eq!(mv.verified_count, 1);
        assert_eq!(mv.hash_verified_count, 1);
        assert_eq!(mv.size_verified_count, 1);
        assert_eq!(mv.deleted_count, 1);

        let mut cp = TransferReport::new(false, false, None);
        assert_eq!(cp.report_kind, "copy");
        cp.push(VerificationItemRecord {
            src_rel: "b.txt".into(),
            dst_rel: "b.txt".into(),
            is_dir: false,
            size: 29,
            verified: false,
            method: "클라우드 반영 확인 지연 (해시 검증 없음)".into(),
            hash_algo: None,
            hash_short: None,
            source_action: "kept".into(),
            cloud_sync_state: "delayed".into(),
            skipped: false,
            kept_local_after_evict: true,
            note: "delayed".into(),
        });
        assert_eq!(cp.verified_count, 0);
        // UI-8 & BE-6: 반영 지연 파일은 완료와 중복 집계하지 않고 cloud_delayed_count에만 집계
        assert_eq!(cp.completed_count, 0);
        assert_eq!(cp.cloud_delayed_count, 1);
        assert_eq!(cp.evict_kept_local_count, 1);
    }

    #[test]
    fn test_sync_gate_timeouts_never_3600s_for_small_files() {
        let (ic_copy_stall, ic_copy_hard) = sync_gate_timeouts(29, false, "icloud");
        let (od_copy_stall, od_copy_hard) = sync_gate_timeouts(29, false, "onedrive");
        let (ic_move_stall, ic_move_hard) = sync_gate_timeouts(29, true, "icloud");
        // BE-1: iCloud 소용량 복사가 12초에 성급히 끊기지 않고, 1시간 무한 대기하지도 않아야 함
        assert!((35.0..=90.0).contains(&ic_copy_stall));
        assert!((60.0..=180.0).contains(&ic_copy_hard));
        assert!((25.0..=75.0).contains(&od_copy_stall));
        assert!((45.0..=150.0).contains(&od_copy_hard));
        assert!((75.0..=300.0).contains(&ic_move_stall));
        assert!((150.0..=600.0).contains(&ic_move_hard));
    }

    #[test]
    fn test_format_bytes_human_units() {
        assert_eq!(format_bytes_human(24), "24 B");
        assert_eq!(format_bytes_human(1024), "1.0 KB");
        assert_eq!(format_bytes_human(1024 * 1024), "1.0 MB");
        assert_eq!(format_bytes_human((1.5 * GB) as u64), "1.5 GB");
    }

    #[tokio::test]
    async fn test_s09_cancelled_cleanup_requires_server_allowlist() {
        let ctrl = TransferController::new();
        // 기록 없이 임의 경로 삭제 시도 차단
        assert!(ctrl
            .authorize_cancelled_cleanup("gdrive:", &["important/file.pdf".into()])
            .await
            .is_err());

        // 취소 기록 등록 후, 허용된 파일만 1회 승인 + 새로 생성된 폴더만 반환(기존 부모/형제 폴더 제외)
        let mut files = HashSet::new();
        files.insert("parent/dest/partial.bin".to_string());
        let dirs = HashSet::new(); // 기존 dest에 파일만 복사했으므로 새로 만든 폴더 없음
        ctrl.record_cancelled_dst("gdrive:".into(), files, dirs).await;

        // 다른 드라이브나 미등록 경로 거부
        assert!(ctrl
            .authorize_cancelled_cleanup("onedrive:", &["parent/dest/partial.bin".into()])
            .await
            .is_err());
        assert!(ctrl
            .authorize_cancelled_cleanup("gdrive:", &["parent/src/keep.txt".into()])
            .await
            .is_err());

        // 정확한 경로는 1회 승인되고 즉시 소비되어 재사용(replay) 불가
        let (ok_files, ok_dirs) = ctrl
            .authorize_cancelled_cleanup("gdrive:", &["parent/dest/partial.bin".into()])
            .await
            .unwrap();
        assert_eq!(ok_files, vec!["parent/dest/partial.bin".to_string()]);
        assert!(ok_dirs.is_empty(), "기존 dest/parent/형제 src는 정리 대상 폴더에 절대 포함되면 안 됨");
        assert!(ctrl
            .authorize_cancelled_cleanup("gdrive:", &["parent/dest/partial.bin".into()])
            .await
            .is_err());
    }

    #[test]
    fn test_r2_bug1_committed_moved_dst_never_offered_for_cancel_cleanup() {
        let created = vec![
            CreatedDstRecord {
                rel_path: "dest/file1_already_moved.txt".into(),
                existed_before: false,
            },
            CreatedDstRecord {
                rel_path: "dest/file2_uncommitted.txt".into(),
                existed_before: false,
            },
            CreatedDstRecord {
                rel_path: "dest/file3_existed_before.txt".into(),
                existed_before: true,
            },
        ];
        let mut committed = HashSet::new();
        committed.insert("dest/file1_already_moved.txt".to_string());

        let safe = filter_safe_cancel_remnants(created, &committed);
        assert_eq!(safe.len(), 1);
        assert_eq!(safe[0].rel_path, "dest/file2_uncommitted.txt");
    }

    #[test]
    fn test_r2_bug4_ds_store_matcher_preserves_user_dotfiles() {
        assert!(is_macos_ds_store(".DS_Store"));
        assert!(is_macos_ds_store("sub/folder/.DS_Store"));
        assert!(!is_macos_ds_store(".env"));
        assert!(!is_macos_ds_store("sub/.gitignore"));
        assert!(!is_macos_ds_store("sub/.DS_Store_backup"));
    }

    #[test]
    fn test_r3_bug1_missing_hash_fails_when_algo_expected() {
        let with_hash = FileStat {
            size: 1024,
            is_dir: false,
            hash: Some("a87dd243d78f06b38ab1453e15e3abab".into()),
            mod_time: String::new(),
        };
        let without_hash = FileStat {
            size: 1024,
            is_dir: false,
            hash: None,
            mod_time: String::new(),
        };
        // 공통 해시(sha256)가 협상되었는데 한쪽이라도 해시 조회가 실패하면 절대 통과시켜서는 안 됨
        let o1 = evaluate_stat_pair(Some(&with_hash), Some(&without_hash), Some("sha256"));
        assert!(!o1.passed, "Missing dst hash must fail when sha256 is expected");
        assert!(o1.reason.contains("도착지"));

        let o2 = evaluate_stat_pair(Some(&without_hash), Some(&with_hash), Some("sha256"));
        assert!(!o2.passed, "Missing src hash must fail when sha256 is expected");
        assert!(o2.reason.contains("출발지"));

        let o3 = evaluate_stat_pair(Some(&without_hash), Some(&without_hash), Some("sha256"));
        assert!(!o3.passed, "Missing both hashes must fail when sha256 is expected");
        assert!(o3.reason.contains("출발지·도착지"));
    }

    #[test]
    fn test_r3_bug2_gdrive_bridge_fallback_path_mapping() {
        let gd_bridge = CloudEndpoint {
            key: "gdrive:local".into(),
            provider: "gdrive".into(),
            label: "Google Drive".into(),
            detail_name: None,
            fs: "/Users/test/Library/CloudStorage/GoogleDrive-a".into(),
            is_local_bridge: true,
            local_root: Some("/Users/test/Library/CloudStorage/GoogleDrive-a".into()),
            api_fallback_fs: Some("gdrive:".into()),
        };
        let (rel_en, pref_en) =
            map_bridge_rel_to_api_fallback(&gd_bridge, "My Drive/Work/big.iso").unwrap();
        assert_eq!(rel_en, "Work/big.iso");
        assert_eq!(pref_en.as_deref(), Some("My Drive"));

        let nfd_kr: String = "내 드라이브".nfd().collect();
        let (rel_kr, pref_kr) =
            map_bridge_rel_to_api_fallback(&gd_bridge, &format!("{nfd_kr}/백업/big.iso")).unwrap();
        assert_eq!(rel_kr, "백업/big.iso");
        assert_eq!(pref_kr.as_deref(), Some(nfd_kr.as_str()));

        // 공유 드라이브나 기타 루트는 gdrive: 내 드라이브 루트로 잘못 우회되면 안 됨
        assert!(map_bridge_rel_to_api_fallback(&gd_bridge, "Shared drives/Team/big.iso").is_none());
        assert!(map_bridge_rel_to_api_fallback(&gd_bridge, "공유 드라이브/팀/big.iso").is_none());
        assert!(map_bridge_rel_to_api_fallback(&gd_bridge, "Other computers/Mac/big.iso").is_none());

        // OneDrive / Mode A는 경로 그대로 매핑
        let gd_api = CloudEndpoint {
            key: "gdrive:api".into(),
            provider: "gdrive".into(),
            label: "Google Drive".into(),
            detail_name: None,
            fs: "gdrive:".into(),
            is_local_bridge: false,
            local_root: None,
            api_fallback_fs: Some("gdrive:".into()),
        };
        assert_eq!(
            map_bridge_rel_to_api_fallback(&gd_api, "Work/big.iso").unwrap(),
            ("Work/big.iso".to_string(), None)
        );
    }

    #[test]
    fn test_r3_bug7_hydration_timeout_scales_with_size() {
        assert!((hydration_timeout_secs(1024) - 180.0).abs() < 1.0);
        assert!(hydration_timeout_secs(500 * 1024 * 1024) > 900.0);
        assert_eq!(hydration_timeout_secs(10 * 1024 * 1024 * 1024), 1800.0);
    }

    #[test]
    fn test_r4_bug1_onedrive_move_sync_gate_requires_settle_and_double_confirm() {
        let (od_mv_settle, od_mv_streak) = sync_gate_settle_policy(true, false, "onedrive");
        assert!(od_mv_settle >= 4.5, "OneDrive move must wait past 3.5s optimistic false-positive window");
        assert_eq!(od_mv_streak, 2);

        let (ic_mv_settle, ic_mv_streak) = sync_gate_settle_policy(true, true, "icloud");
        assert!(ic_mv_settle >= 3.0, "iCloud overwrite move must settle past stale t=0.02s isUploaded=true");
        assert_eq!(ic_mv_streak, 2);

        let (cp_od_settle, cp_od_streak) = sync_gate_settle_policy(false, false, "onedrive");
        assert!(cp_od_settle >= 1.5, "OneDrive copy must settle past optimistic flash");
        assert_eq!(cp_od_streak, 2);

        let (cp_ow_settle, cp_ow_streak) = sync_gate_settle_policy(false, true, "icloud");
        assert!(cp_ow_settle >= 2.5, "Overwrite copy must settle past stale pre-overwrite flag");
        assert_eq!(cp_ow_streak, 2);
    }

    #[test]
    fn test_r4_bug2_toctou_source_freshness_guard_detects_edit() {
        let unchanged = FileStat {
            size: 100,
            is_dir: false,
            hash: None,
            mod_time: "2026-12-26T06:04:36.693Z".into(),
        };
        assert!(is_source_unchanged(Some(&unchanged), 100, "2026-12-26T06:04:36.693Z").is_ok());

        // 동일 크기 수정 (ModTime 변경) → 반드시 차단
        let edited_same_size = FileStat {
            size: 100,
            is_dir: false,
            hash: None,
            mod_time: "2026-12-26T06:04:41.094Z".into(),
        };
        assert!(is_source_unchanged(Some(&edited_same_size), 100, "2026-12-26T06:04:36.693Z").is_err());

        // 크기 변경 → 반드시 차단
        let resized = FileStat {
            size: 250,
            is_dir: false,
            hash: None,
            mod_time: "2026-12-26T06:04:36.693Z".into(),
        };
        assert!(is_source_unchanged(Some(&resized), 100, "2026-12-26T06:04:36.693Z").is_err());

        // 원본 소실 → 반드시 차단
        assert!(is_source_unchanged(None, 100, "2026-12-26T06:04:36.693Z").is_err());
    }

    #[test]
    fn test_r4_bug3_file_and_dir_same_name_collision_disambiguates() {
        let mut tasks = vec![
            FileTask {
                src_rel: "root/same_name".into(),
                dst_rel: "root/same_name".into(),
                size: 11,
                raw_size: 11,
                origin_dir: Some("root".into()),
                existed_before: false,
            },
            FileTask {
                src_rel: "root/same_name/child.txt".into(),
                dst_rel: "root/same_name/child.txt".into(),
                size: 22,
                raw_size: 22,
                origin_dir: Some("root".into()),
                existed_before: false,
            },
        ];
        let dir_tasks = vec![DirTask {
            origin_dir: "root".into(),
            src_rel: "root".into(),
            dst_rel: "root".into(),
            is_empty_dir: false,
            existed_before: false,
        }];
        let renamed = resolve_file_dir_path_collisions(&mut tasks, &dir_tasks, true);
        assert_eq!(renamed.len(), 1);
        assert_eq!(tasks[0].dst_rel, "root/same_name_fixed1");
        assert_eq!(tasks[1].dst_rel, "root/same_name/child.txt");
    }

    #[test]
    fn test_r4_bug6_filter_cleanable_cancel_dirs_excludes_committed_parents() {
        let mut dirs = HashSet::new();
        dirs.insert("parent".to_string());
        dirs.insert("parent/sub_committed".to_string());
        dirs.insert("parent/sub_empty".to_string());
        let mut committed = HashSet::new();
        committed.insert("parent/sub_committed/done.txt".to_string());

        let cleanable = filter_cleanable_cancel_dirs(&dirs, &committed);
        assert_eq!(cleanable, vec!["parent/sub_empty".to_string()]);
    }

    #[test]
    fn test_b4_empty_dir_separated_from_files_and_file_verify_counts() {
        let mut r = TransferReport::new(true, true, Some("sha256".into()));
        r.push(VerificationItemRecord {
            src_rel: "empty_dir".into(),
            dst_rel: "dest/empty_dir".into(),
            is_dir: true,
            size: 0,
            verified: true,
            method: "빈 폴더 생성·존재 확인".into(),
            hash_algo: None,
            hash_short: None,
            source_action: "deleted".into(),
            cloud_sync_state: "na".into(),
            skipped: false,
            kept_local_after_evict: false,
            note: "ok".into(),
        });
        assert_eq!(r.total_files, 0, "Empty dir must NOT be counted as a file");
        assert_eq!(r.total_dirs, 1);
        assert_eq!(r.deleted_count, 0, "Empty dir must NOT increment file deleted_count");
        assert_eq!(r.completed_count, 0, "Empty dir must NOT increment file completed_count");
        assert_eq!(r.dir_completed_count, 1);
        assert_eq!(r.dir_deleted_count, 1);
        assert_eq!(r.verified_count, 0, "Empty dir must NOT increment file verified_count");
        assert_eq!(r.hash_verified_count, 0);
        assert_eq!(r.size_verified_count, 0, "Empty dir must NOT increment file size_verified_count");
    }

    #[test]
    fn test_r5_bug1_case_insensitive_mode_a_endpoints() {
        let mk = |prov: &str, fs: &str, bridge: bool| CloudEndpoint {
            key: prov.into(),
            provider: prov.into(),
            label: prov.into(),
            detail_name: None,
            fs: fs.into(),
            is_local_bridge: bridge,
            local_root: if bridge { Some(fs.into()) } else { None },
            api_fallback_fs: None,
        };
        assert!(!is_case_insensitive_endpoint(&mk("gdrive", "gdrive:", false)));
        assert!(is_case_insensitive_endpoint(&mk("onedrive", "onedrive:", false)));
        assert!(is_case_insensitive_endpoint(&mk("icloud", "iclouddrive:", false)));
        assert!(is_case_insensitive_endpoint(&mk("gdrive", "/mock/gd", true)));

        // OneDrive Mode A에서 Report.txt와 report.txt가 서로 덮어쓰지 않고 자동 분리되어야 함
        let mut used = HashSet::new();
        let d1 = filename_fix::deduplicate_dst_path_ex("dest/Report.txt", &mut used, true);
        let d2 = filename_fix::deduplicate_dst_path_ex("dest/report.txt", &mut used, true);
        assert_eq!(d1, "dest/Report.txt");
        assert_eq!(d2, "dest/report_fixed1.txt");

        // 중첩 대소문자 충돌(Sub/A.txt vs sub/a.txt) 분리 + assert_unique_dst_paths 하드 불변식 검증
        let mut nested_used = HashSet::new();
        let n1 = filename_fix::deduplicate_dst_path_ex("dest/Sub/A.txt", &mut nested_used, true);
        let n2 = filename_fix::deduplicate_dst_path_ex("dest/sub/a.txt", &mut nested_used, true);
        assert_eq!(n1, "dest/Sub/A.txt");
        assert_eq!(n2, "dest/sub/a_fixed1.txt");

        let colliding_tasks = vec![
            FileTask {
                src_rel: "Report.txt".into(),
                dst_rel: "dest/Report.txt".into(),
                size: 10,
                raw_size: 10,
                origin_dir: None,
                existed_before: false,
            },
            FileTask {
                src_rel: "report.txt".into(),
                dst_rel: "dest/report.txt".into(),
                size: 20,
                raw_size: 20,
                origin_dir: None,
                existed_before: false,
            },
        ];
        assert!(
            assert_unique_dst_paths(&colliding_tasks, true).is_err(),
            "Hard invariant MUST reject any two tasks colliding on case-insensitive destination"
        );
        assert!(assert_unique_dst_paths(&colliding_tasks, false).is_ok());

        let safe_tasks = vec![
            colliding_tasks[0].clone(),
            FileTask {
                dst_rel: "dest/report_fixed1.txt".into(),
                ..colliding_tasks[1].clone()
            },
        ];
        assert!(assert_unique_dst_paths(&safe_tasks, true).is_ok());

        // 실제 macOS APFS 로컬 브리지 디렉터리에 이미 'report_fixed1.txt'가 존재할 때
        // Report.txt + report.txt 배치 충돌 시 자동 분리가 기존 'report_fixed1.txt'를 덮어쓰지 않고
        // '_fixed2' 빈 슬롯으로 회피하는지 검증
        let tmp_root = std::env::temp_dir().join(format!(
            "CloudBridge-TEST-CI-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let dest_dir = tmp_root.join("dest");
        std::fs::create_dir_all(&dest_dir).unwrap();
        std::fs::write(dest_dir.join("report_fixed1.txt"), b"PREEXISTING_UNRELATED").unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let rclone = crate::rclone::RcloneClient::new().unwrap();
            rclone.start().await.unwrap();
            let root_str = tmp_root.to_string_lossy().to_string();
            let dst_ref = FsRef {
                fs: &root_str,
                is_local_bridge: true,
                case_insensitive: true,
            };
            let mut used = HashSet::new();
            let out1 =
                find_free_deduped_dst(&rclone, dst_ref, "dest/Report.txt", true, &mut used)
                    .await
                    .unwrap();
            let out2 =
                find_free_deduped_dst(&rclone, dst_ref, "dest/report.txt", true, &mut used)
                    .await
                    .unwrap();
            rclone.shutdown().await;
            assert_eq!(out1, "dest/Report.txt");
            assert_eq!(
                out2, "dest/report_fixed2.txt",
                "Auto-dedup MUST skip pre-existing report_fixed1.txt on APFS!"
            );
        });
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn test_r5_bug2_cloud_error_separated_from_delayed_and_completed() {
        let mut cp = TransferReport::new(false, false, None);
        cp.push(VerificationItemRecord {
            src_rel: "CON.txt".into(),
            dst_rel: "CON.txt".into(),
            is_dir: false,
            size: 16,
            verified: false,
            method: "클라우드 업로드 오류".into(),
            hash_algo: None,
            hash_short: None,
            source_action: "kept".into(),
            cloud_sync_state: "error".into(),
            skipped: false,
            kept_local_after_evict: true,
            note: "OneDriveItemError".into(),
        });
        assert_eq!(cp.cloud_error_count, 1);
        assert_eq!(cp.cloud_delayed_count, 0);
        assert_eq!(cp.completed_count, 0);
    }

    #[test]
    fn test_r5_bug10_onedrive_invalid_segments_and_cancel_sentinel() {
        assert!(is_onedrive_invalid_segment("CON"));
        assert!(is_onedrive_invalid_segment("con.txt"));
        assert!(is_onedrive_invalid_segment("NUL"));
        assert!(is_onedrive_invalid_segment("trailing_dot."));
        assert!(is_onedrive_invalid_segment("trailing_space "));
        assert!(is_onedrive_invalid_segment(" leading_space"));
        assert!(!is_onedrive_invalid_segment("normal_folder"));
        assert!(!is_onedrive_invalid_segment("계약취소서.pdf"));

        // M-3: 파일명에 '취소'가 들어간 실제 오류 메시지는 취소 센티넬과 구별되어야 함
        let real_err = "도착 파일 크기가 일치하지 않습니다: 계약취소서.pdf (기대 1.0 MB ≠ 실제 0 B)";
        assert_ne!(real_err, CANCELLED_ERR_MSG);
    }

    #[test]
    fn test_p13_bridge_disk_multiplier_respects_local_vs_dataless() {
        assert_eq!(determine_bridge_disk_multiplier(false, true, false, true).0, 1);
        assert_eq!(determine_bridge_disk_multiplier(true, false, true, true).0, 1);
        // 양쪽 Mode B + 출발 파일이 이미 로컬 존재(동일 볼륨) → ×1
        assert_eq!(determine_bridge_disk_multiplier(true, true, false, true).0, 1);
        // 양쪽 Mode B + 출발 파일이 dataless → hydration + 쓰기 동시 확보 ×2
        assert_eq!(determine_bridge_disk_multiplier(true, true, true, true).0, 2);
        // 양쪽 Mode B + 서로 다른 볼륨 → ×2
        assert_eq!(determine_bridge_disk_multiplier(true, true, false, false).0, 2);
    }
}
