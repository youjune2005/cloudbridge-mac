use crate::filename_fix;
use crate::macos_bridge::{self, SyncGateResult};
use crate::rclone::{join_fs_path, negotiate_common_hash, FileStat, RcloneClient};
use crate::security;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio::sync::Mutex;

const GB: f64 = 1024.0 * 1024.0 * 1024.0;
const MB: f64 = 1024.0 * 1024.0;
const MAX_VERIFY_RETRIES: usize = 2;

// 적응형 Disk Guard 제어 상수
const HARD_MIN_RESERVE_GB: f64 = 4.0;
const BASE_RESERVE_RATIO: f64 = 0.04;
const BASE_RESERVE_MIN_GB: f64 = 10.0;
const BASE_RESERVE_MAX_GB: f64 = 30.0;
const TIGHT_DISK_RESERVE_RATIO: f64 = 0.65;
const DISK_BATCH_FRACTION: f64 = 0.25;
const TARGET_CYCLE_SECS: f64 = 60.0;
const WARMUP_SPEED_BPS: f64 = 20.0 * MB; // 실측 전 초기 탐색 속도 (20 MB/s ≈ 160 Mbps)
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

/// 실시간 EWMA(지수이동평균) 네트워크 처리량 갱신기 (작은 노이즈 파일 왜곡 방지)
pub fn update_ewma_speed(prev_bps: Option<f64>, bytes: u64, elapsed_secs: f64) -> Option<f64> {
    if bytes < (MB as u64) || elapsed_secs < 0.25 {
        return prev_bps;
    }
    let sample = (bytes as f64 / elapsed_secs).clamp(0.5 * MB, 2000.0 * MB);
    let next = match prev_bps {
        Some(prev) if prev > 0.0 => EWMA_ALPHA * sample + (1.0 - EWMA_ALPHA) * prev,
        _ => sample,
    };
    Some(next)
}

/// Mac SSD 여유/전체 용량 + 실측 인터넷 속도(EWMA) + 전송 파일 규모를 수식으로 종합해
/// 최적의 SSD 최소 여유(reserve)와 배치 크기(batch)를 자동 산출합니다.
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
        Some(v) if v >= 0.25 * MB => (v, true),
        _ => (WARMUP_SPEED_BPS, false),
    };
    let b_net = (speed_bps * TARGET_CYCLE_SECS).clamp(MIN_BATCH_GB * GB, MAX_BATCH_GB * GB);

    let avg_file = if remaining_files > 0 {
        remaining_bytes as f64 / remaining_files as f64
    } else {
        0.0
    };
    let target_with_avg = b_net.max((avg_file * 2.0).min(b_disk));
    let mut b_opt = b_disk.min(target_with_avg);

    if remaining_bytes > 0 {
        let rem_f = remaining_bytes as f64;
        let single_shot_cap = b_disk.min(b_net * 1.5).min(MAX_BATCH_GB * GB);
        if rem_f <= single_shot_cap {
            b_opt = rem_f;
        }
    }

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

/// Sync Gate 대기 임계값 계산:
/// - 복사: 로컬 쓰기 완료 후 짧은 반영 확인 창(소용량 12초~최대 45초). 지연 시 Evict 생략 후 성공 완료.
/// - 이동: 원본 보호를 위해 충분한 반영 대기(소용량 60초~최대 300초). 3600초 무한 대기 금지, 지연 시 원본 보존.
pub fn sync_gate_timeouts(file_size: u64, move_mode: bool) -> (f64, f64) {
    let size_mb = file_size as f64 / MB;
    if move_mode {
        let stall = (60.0 + size_mb * 1.5).clamp(60.0, 300.0);
        let hard = (stall * 2.0).clamp(120.0, 600.0);
        (stall, hard)
    } else {
        let stall = (12.0 + size_mb * 0.4).clamp(12.0, 45.0);
        let hard = stall + 20.0;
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreatedDstRecord {
    pub rel_path: String,
    pub existed_before: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerificationItemRecord {
    pub src_rel: String,
    pub dst_rel: String,
    pub size: i64,
    pub verified: bool,
    pub method: String,
    pub hash_algo: Option<String>,
    pub hash_short: Option<String>,
    pub source_action: String, // "deleted" | "protected" | "kept"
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
    pub completed_count: usize,
    pub verified_count: usize,
    pub hash_verified_count: usize,
    pub size_verified_count: usize,
    pub cloud_confirmed_count: usize,
    pub cloud_delayed_count: usize,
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
            completed_count: 0,
            verified_count: 0,
            hash_verified_count: 0,
            size_verified_count: 0,
            cloud_confirmed_count: 0,
            cloud_delayed_count: 0,
            skipped_count: 0,
            deleted_count: 0,
            protected_count: 0,
            evict_kept_local_count: 0,
            total_bytes: 0,
            items: Vec::new(),
        }
    }

    fn push(&mut self, rec: VerificationItemRecord) {
        self.total_files += 1;
        if rec.size > 0 {
            self.total_bytes = self.total_bytes.saturating_add(rec.size as u64);
        }
        if rec.skipped {
            self.skipped_count += 1;
        } else if rec.verified || !self.verified_move_enabled {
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
    pub message: String,
    pub report: Option<TransferReport>,
    pub dst_endpoint: Option<CloudEndpoint>,
    pub created_dst_paths: Vec<CreatedDstRecord>,
}

#[derive(Debug, Clone)]
struct FileTask {
    src_rel: String,
    dst_rel: String,
    size: u64,
    origin_dir: Option<String>,
}

#[derive(Debug, Clone)]
pub struct VerifyOutcome {
    pub passed: bool,
    pub method: String,
    pub hash_algo: Option<String>,
    pub hash_short: Option<String>,
    pub verified_size: i64,
    pub reason: String,
}

#[derive(Clone)]
pub struct TransferController {
    pub running: Arc<AtomicBool>,
    pub cancel_flag: Arc<AtomicBool>,
    pub active_job_id: Arc<Mutex<Option<i64>>>,
    pub ewma_speed_bps: Arc<Mutex<Option<f64>>>,
}

impl TransferController {
    pub fn new() -> Self {
        Self {
            running: Arc::new(AtomicBool::new(false)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            active_job_id: Arc::new(Mutex::new(None)),
            ewma_speed_bps: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn get_ewma_speed(&self) -> Option<f64> {
        *self.ewma_speed_bps.lock().await
    }

    pub async fn record_throughput(&self, bytes: u64, elapsed_secs: f64) -> Option<f64> {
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
                    reason: format!("크기({} B) 및 {} 해시 일치", dst.size, algo.to_uppercase()),
                };
            } else {
                return VerifyOutcome {
                    passed: false,
                    method: "검증 실패".into(),
                    hash_algo: Some(algo.to_string()),
                    hash_short: None,
                    verified_size: dst.size,
                    reason: format!(
                        "{} 해시 불일치 ({}… ≠ {}…)",
                        algo.to_uppercase(),
                        short_hash(sh),
                        short_hash(dh)
                    ),
                };
            }
        }
    }

    VerifyOutcome {
        passed: true,
        method: "크기·존재 일치 (실용형)".into(),
        hash_algo: None,
        hash_short: None,
        verified_size: dst.size,
        reason: format!(
            "파일 존재 및 바이트 크기({} B) 일치 (공통 해시 미지원 조합)",
            dst.size
        ),
    }
}

/// 도착지 충돌 정책("skip" | "overwrite" | "rename")을 적용해 실제 쓸 목적지 경로와 기존 존재 여부를 결정합니다.
async fn resolve_conflict_target(
    rclone: &RcloneClient,
    dst_fs: &str,
    dst_rel: &str,
    policy: &str,
    used_dsts: &mut HashSet<String>,
) -> Result<Option<(String, bool)>, String> {
    let exists = rclone
        .stat_file(dst_fs, dst_rel, None)
        .await
        .ok()
        .flatten()
        .is_some();

    if !exists {
        used_dsts.insert(dst_rel.to_string());
        return Ok(Some((dst_rel.to_string(), false)));
    }

    match policy {
        "overwrite" => {
            used_dsts.insert(dst_rel.to_string());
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
                if used_dsts.contains(&cand) {
                    continue;
                }
                let cand_exists = rclone
                    .stat_file(dst_fs, &cand, None)
                    .await
                    .ok()
                    .flatten()
                    .is_some();
                if !cand_exists {
                    used_dsts.insert(cand.clone());
                    return Ok(Some((cand, false)));
                }
            }
            Err(format!("충돌 회피 이름을 생성하지 못했습니다: {dst_rel}"))
        }
        // 기본값 "skip": 확인 없는 덮어쓰기 절대 금지
        _ => Ok(None),
    }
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
            break Err("사용자가 전송을 취소했습니다.".to_string());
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

fn resolve_repaired_dst(
    app: &AppHandle,
    dst_prefix: &str,
    raw_target_subpath: &str,
    fix_enabled: bool,
    used_dsts: &mut HashSet<String>,
) -> Result<String, String> {
    let clean_sub = security::validate_rel_path(raw_target_subpath, false)?;
    let final_sub = if fix_enabled {
        let fix = filename_fix::fix_rel_path(&clean_sub);
        if fix.changed {
            emit_log(
                app,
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
    let deduped = filename_fix::deduplicate_dst_path(&combined, used_dsts);
    if deduped != combined {
        emit_log(
            app,
            format!("  ℹ️ 보정 후 이름 충돌 방지: '{combined}' → '{deduped}'"),
        );
    }
    Ok(deduped)
}

async fn expand_items(
    app: &AppHandle,
    rclone: &RcloneClient,
    src: &CloudEndpoint,
    items: &[TransferItem],
    dst_dir: &str,
    fix_korean_filenames: bool,
) -> Result<(Vec<FileTask>, Vec<String>), String> {
    let mut tasks = Vec::new();
    let mut origin_dirs = Vec::new();
    let mut used_dsts: HashSet<String> = HashSet::new();
    let dst_prefix = security::validate_rel_path(dst_dir, true)?;

    for item in items {
        let clean_name = security::validate_single_name(&item.name)?;
        let clean_item_rel = security::validate_rel_path(&item.rel_path, false)?;
        if !item.is_dir {
            let dst_rel = resolve_repaired_dst(
                app,
                &dst_prefix,
                &clean_name,
                fix_korean_filenames,
                &mut used_dsts,
            )?;
            tasks.push(FileTask {
                src_rel: clean_item_rel,
                dst_rel,
                size: item.size,
                origin_dir: None,
            });
        } else {
            origin_dirs.push(clean_item_rel.clone());
            emit_log(app, format!("📂 폴더 스캔 중: {clean_item_rel}"));
            let (eff_fs, eff_dir) =
                security::resolve_bridge_rclone_target(&src.fs, src.is_local_bridge, &clean_item_rel);
            let entries = rclone.list_dir(&eff_fs, &eff_dir, true).await?;
            let src_base = eff_dir.as_str();
            for e in entries {
                if e.get("IsDir").and_then(|v| v.as_bool()).unwrap_or(false) {
                    continue;
                }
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
                let src_rel = format!("{clean_item_rel}/{inner_sub}");
                let raw_dst_sub = format!("{clean_name}/{inner_sub}");
                let dst_rel = resolve_repaired_dst(
                    app,
                    &dst_prefix,
                    &raw_dst_sub,
                    fix_korean_filenames,
                    &mut used_dsts,
                )?;
                let size = e.get("Size").and_then(|v| v.as_i64()).unwrap_or(0).max(0) as u64;
                tasks.push(FileTask {
                    src_rel,
                    dst_rel,
                    size,
                    origin_dir: Some(clean_item_rel.clone()),
                });
            }
        }
    }

    Ok((tasks, origin_dirs))
}

async fn make_next_batch(
    app: &AppHandle,
    ctrl: &TransferController,
    queue: &mut VecDeque<FileTask>,
    guard: &DiskGuardConfig,
    disk_multiplier: u64,
) -> (Vec<FileTask>, Option<FileTask>) {
    let space = macos_bridge::get_disk_space(None).await;
    let remaining_bytes: u64 = queue.iter().map(|t| t.size).sum();
    let remaining_files = queue.len();

    let (avail_buffer, batch_limit, max_files) = if guard.auto_tune {
        let ewma = ctrl.get_ewma_speed().await;
        let plan = compute_adaptive_plan(
            space.free_bytes,
            space.total_bytes,
            ewma,
            remaining_bytes,
            remaining_files,
            disk_multiplier,
        );
        emit_disk_guard_plan(app, &plan);
        let speed_tag = if plan.speed_measured {
            format!("실측 {:.1} MB/s", plan.speed_bps / MB)
        } else {
            format!("초기 탐색 {:.0} MB/s", plan.speed_bps / MB)
        };
        emit_log(
            app,
            format!(
                "🧠 [자동 Disk Guard] SSD {:.1}/{:.0} GB · {} · 잔여 {:.2} GB ({}개, ×{}) → 최적 배치 {:.2} GB | 최소여유 {:.1} GB",
                plan.free_bytes as f64 / GB,
                plan.total_bytes as f64 / GB,
                speed_tag,
                plan.remaining_bytes as f64 / GB,
                plan.remaining_files,
                plan.disk_multiplier,
                plan.batch_limit_bytes as f64 / GB,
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
            app,
            format!(
                "💾 SSD 여유: {:.2} GB | 실효 배치 한도(×{}): {:.2} GB",
                space.free_bytes as f64 / GB,
                disk_multiplier,
                batch_limit as f64 / GB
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

/// Evict 시도 후 성공 여부 반환 (false면 로컬 사본 유지)
async fn try_evict(app: &AppHandle, path: &Path, provider: &str) -> bool {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string_lossy().to_string());

    let (ok, err) = macos_bridge::evict_local_copy(&path.to_string_lossy()).await;
    if ok {
        emit_log(app, format!("  🧹 캐시 비우기(Evict) 완료: {name}"));
        true
    } else if provider == "onedrive" || provider == "gdrive" {
        emit_log(
            app,
            format!(
                "  ℹ️ [{name}] 서드파티 클라우드는 macOS 정책상 자동 Evict가 제한되어 로컬 사본 유지 (필요 시 Finder에서 '공간 확보' 클릭)"
            ),
        );
        false
    } else {
        emit_log(app, format!("  ℹ️ Evict 생략 — 로컬 사본 유지({name}): {err}"));
        false
    }
}

/// 단일 파일을 복사 후 무결성 검증(크기·해시)하며, 불일치 시 최대 MAX_VERIFY_RETRIES회 자동 재시도합니다.
async fn verify_with_retries(
    app: &AppHandle,
    rclone: &RcloneClient,
    ctrl: &TransferController,
    src_fs: &str,
    src_rel: &str,
    dst_fs: &str,
    dst_rel: &str,
    common_hash: Option<&str>,
    precomputed_src_stat: Option<FileStat>,
) -> Result<VerifyOutcome, String> {
    let src_stat = match precomputed_src_stat {
        Some(s) => Some(s),
        None => rclone.stat_file(src_fs, src_rel, common_hash).await?,
    };

    let mut last_outcome = {
        let dst_stat = rclone.stat_file(dst_fs, dst_rel, common_hash).await?;
        evaluate_stat_pair(src_stat.as_ref(), dst_stat.as_ref(), common_hash)
    };

    if last_outcome.passed || last_outcome.method == "가상 문서 보호" {
        return Ok(last_outcome);
    }

    let fname = Path::new(dst_rel)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| dst_rel.to_string());

    for attempt in 1..=MAX_VERIFY_RETRIES {
        if ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err("사용자가 전송을 취소했습니다.".to_string());
        }
        emit_log(
            app,
            format!(
                "  🔁 [{fname}] 검증 불일치({}) — 재복사 및 재검증 ({attempt}/{MAX_VERIFY_RETRIES})...",
                last_outcome.reason
            ),
        );
        let jobid = rclone.copy_file(src_fs, src_rel, dst_fs, dst_rel).await?;
        wait_job(rclone, ctrl, jobid).await?;
        let dst_stat = rclone.stat_file(dst_fs, dst_rel, common_hash).await?;
        last_outcome = evaluate_stat_pair(src_stat.as_ref(), dst_stat.as_ref(), common_hash);
        if last_outcome.passed {
            break;
        }
    }

    Ok(last_outcome)
}

async fn cleanup_empty_source_dirs(
    app: &AppHandle,
    rclone: &RcloneClient,
    src_fs: &str,
    origin_dirs: &[String],
    dir_protected_counts: &HashMap<String, usize>,
) {
    for dir in origin_dirs {
        let protected = dir_protected_counts.get(dir).copied().unwrap_or(0);
        if protected > 0 {
            emit_log(
                app,
                format!("  🛡️ 폴더 '{dir}' 내 미검증/보호/건너뜀 파일({protected}건)이 있어 원본 폴더를 유지합니다."),
            );
            continue;
        }
        if let Err(e) = rclone.rmdirs(src_fs, dir, false).await {
            emit_log(app, format!("  ℹ️ 빈 원본 폴더 정리 생략({dir}): {e}"));
        } else {
            emit_log(app, format!("  🧹 빈 원본 폴더 정리 완료: {dir}"));
        }
    }
}

/// Mode A ↔ Mode A 2-Phase Commit 무손실 검증 이동
async fn run_verified_direct_move(
    app: &AppHandle,
    rclone: &RcloneClient,
    ctrl: &TransferController,
    req: &TransferRequest,
    common_hash: Option<String>,
    skipped_stages: &[String],
    report: &mut TransferReport,
    created_dsts: &mut Vec<CreatedDstRecord>,
) -> Result<(), String> {
    let (tasks, origin_dirs) = expand_items(
        app,
        rclone,
        &req.src,
        &req.items,
        &req.dst_dir,
        req.guard.fix_korean_filenames,
    )
    .await?;

    if tasks.is_empty() {
        emit_log(app, "이동할 파일이 없습니다.");
        return Ok(());
    }

    let total = tasks.len();
    let total_bytes: u64 = tasks.iter().map(|t| t.size).sum();
    emit_log(
        app,
        format!(
            "📋 [무손실 검증 이동] 총 {total}개 파일 ({:.2} GB) — 2-Phase Commit 시작",
            total_bytes as f64 / GB
        ),
    );

    // Phase 1: Copy-Only
    emit_stage(
        app,
        "copy",
        format!("1단계: 전체 파일 복사 중 (0/{total})"),
        skipped_stages,
    );
    let mut copied_tasks: Vec<(FileTask, Option<FileStat>)> = Vec::with_capacity(total);
    let mut dir_protected_counts: HashMap<String, usize> = HashMap::new();
    let mut conflict_used: HashSet<String> = HashSet::new();

    for (idx, mut task) in tasks.into_iter().enumerate() {
        if ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err("사용자가 전송을 취소했습니다.".to_string());
        }
        let Some((resolved_dst, existed_before)) = resolve_conflict_target(
            rclone,
            &req.dst.fs,
            &task.dst_rel,
            &req.conflict_policy,
            &mut conflict_used,
        )
        .await?
        else {
            if let Some(dir) = &task.origin_dir {
                *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
            }
            emit_log(
                app,
                format!("  ⏭️ [충돌 건너뛰기] 이미 존재하는 도착지 파일 유지: {}", task.dst_rel),
            );
            report.push(VerificationItemRecord {
                src_rel: task.src_rel,
                dst_rel: task.dst_rel,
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
            continue;
        };
        task.dst_rel = resolved_dst;

        if security::is_same_destination(&req.src.fs, &task.src_rel, &req.dst.fs, &task.dst_rel) {
            return Err("출발지와 도착지 경로가 동일합니다.".to_string());
        }
        let fname = Path::new(&task.dst_rel)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| task.dst_rel.clone());
        emit_progress(
            app,
            idx,
            total,
            calc_percent(idx, total, 0.25),
            format!("{}/{total} 복사 중 · {fname}", idx + 1),
        );

        let src_stat = rclone
            .stat_file(&req.src.fs, &task.src_rel, common_hash.as_deref())
            .await
            .ok()
            .flatten();

        let copy_started = Instant::now();
        let jobid = rclone
            .copy_file(&req.src.fs, &task.src_rel, &req.dst.fs, &task.dst_rel)
            .await?;
        wait_job(rclone, ctrl, jobid).await?;
        let _ = ctrl
            .record_throughput(task.size, copy_started.elapsed().as_secs_f64())
            .await;

        created_dsts.push(CreatedDstRecord {
            rel_path: task.dst_rel.clone(),
            existed_before,
        });
        emit_dst_updated(app, &req.dst.fs, &req.dst_dir);
        copied_tasks.push((task, src_stat));
    }

    if copied_tasks.is_empty() {
        return Ok(());
    }
    emit_log(
        app,
        format!("  ✓ 1단계 복사 완료 ({}/{total}개)", copied_tasks.len()),
    );

    // Phase 2: Integrity Verification Gate
    let active_total = copied_tasks.len();
    emit_stage(
        app,
        "verify",
        format!("2단계: 도착지 무결성 검증 중 (0/{active_total})"),
        skipped_stages,
    );
    let mut verified_list: Vec<(FileTask, VerifyOutcome)> = Vec::with_capacity(active_total);

    for (idx, (task, src_stat)) in copied_tasks.into_iter().enumerate() {
        if ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err("사용자가 전송을 취소했습니다.".to_string());
        }
        let fname = Path::new(&task.dst_rel)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| task.dst_rel.clone());
        emit_progress(
            app,
            idx,
            active_total,
            calc_percent(idx, active_total, 0.60),
            format!("{}/{active_total} 무결성 검증 중 · {fname}", idx + 1),
        );

        let outcome = verify_with_retries(
            app,
            rclone,
            ctrl,
            &req.src.fs,
            &task.src_rel,
            &req.dst.fs,
            &task.dst_rel,
            common_hash.as_deref(),
            src_stat,
        )
        .await?;

        if outcome.passed {
            let hash_disp = outcome
                .hash_short
                .as_deref()
                .map(|h| format!(" ({h}…)"))
                .unwrap_or_default();
            emit_log(
                app,
                format!("  🔍 [검증 통과] {fname} — {}{hash_disp}", outcome.method),
            );
        } else {
            if let Some(dir) = &task.origin_dir {
                *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
            }
            emit_log(
                app,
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
        app,
        "commit",
        "3단계: 검증 통과 파일의 원본 정리 중...",
        skipped_stages,
    );
    for (idx, (task, outcome)) in verified_list.into_iter().enumerate() {
        let fname = Path::new(&task.dst_rel)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| task.dst_rel.clone());

        if outcome.passed {
            if ctrl.cancel_flag.load(Ordering::Relaxed) {
                if let Some(dir) = &task.origin_dir {
                    *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                }
                report.push(VerificationItemRecord {
                    src_rel: task.src_rel,
                    dst_rel: task.dst_rel,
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
                app,
                idx,
                active_total,
                calc_percent(idx, active_total, 0.88),
                format!("{}/{active_total} 원본 정리 중 · {fname}", idx + 1),
            );
            match rclone.delete_file(&req.src.fs, &task.src_rel).await {
                Ok(()) => {
                    emit_log(app, format!("  🗑️ 검증 확인 후 원본 삭제 완료: {}", task.src_rel));
                    report.push(VerificationItemRecord {
                        src_rel: task.src_rel,
                        dst_rel: task.dst_rel,
                        size: outcome.verified_size,
                        verified: true,
                        method: outcome.method,
                        hash_algo: outcome.hash_algo,
                        hash_short: outcome.hash_short,
                        source_action: "deleted".into(),
                        cloud_sync_state: "na".into(),
                        skipped: false,
                        kept_local_after_evict: false,
                        note: outcome.reason,
                    });
                }
                Err(e) => {
                    if let Some(dir) = &task.origin_dir {
                        *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                    }
                    emit_log(
                        app,
                        format!("  ⚠️ 원본 삭제 실패(도착지 사본은 안전): {} ({e})", task.src_rel),
                    );
                    report.push(VerificationItemRecord {
                        src_rel: task.src_rel,
                        dst_rel: task.dst_rel,
                        size: outcome.verified_size,
                        verified: true,
                        method: outcome.method,
                        hash_algo: outcome.hash_algo,
                        hash_short: outcome.hash_short,
                        source_action: "protected".into(),
                        cloud_sync_state: "na".into(),
                        skipped: false,
                        kept_local_after_evict: false,
                        note: format!("원본 삭제 오류: {e}"),
                    });
                }
            }
        } else {
            report.push(VerificationItemRecord {
                src_rel: task.src_rel,
                dst_rel: task.dst_rel,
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
        emit_progress(app, idx + 1, active_total, pct, format!("완료: {fname}"));
    }

    cleanup_empty_source_dirs(app, rclone, &req.src.fs, &origin_dirs, &dir_protected_counts).await;
    Ok(())
}

/// 복사 모드 또는 같은 드라이브 직접 전송 (파일 단위로 충돌 정책 및 한글 보정 적용)
async fn run_direct(
    app: &AppHandle,
    rclone: &RcloneClient,
    ctrl: &TransferController,
    req: &TransferRequest,
    skipped_stages: &[String],
    report: &mut TransferReport,
    created_dsts: &mut Vec<CreatedDstRecord>,
) -> Result<(), String> {
    let (tasks, origin_dirs) = expand_items(
        app,
        rclone,
        &req.src,
        &req.items,
        &req.dst_dir,
        req.guard.fix_korean_filenames,
    )
    .await?;

    if tasks.is_empty() {
        // 빈 폴더만 선택된 경우 직접 복사/이동 처리
        let dst_prefix = security::validate_rel_path(&req.dst_dir, true)?;
        let mut used = HashSet::new();
        for item in &req.items {
            if item.is_dir {
                let clean_name = security::validate_single_name(&item.name)?;
                let clean_rel = security::validate_rel_path(&item.rel_path, false)?;
                let dst_rel = resolve_repaired_dst(
                    app,
                    &dst_prefix,
                    &clean_name,
                    req.guard.fix_korean_filenames,
                    &mut used,
                )?;
                let src_full = join_fs_path(&req.src.fs, &clean_rel);
                let dst_full = join_fs_path(&req.dst.fs, &dst_rel);
                let jobid = if req.move_mode {
                    rclone.move_dir(&src_full, &dst_full).await?
                } else {
                    rclone.copy_dir(&src_full, &dst_full).await?
                };
                wait_job(rclone, ctrl, jobid).await?;
                emit_dst_updated(app, &req.dst.fs, &req.dst_dir);
            }
        }
        return Ok(());
    }

    let total = tasks.len();
    let mut conflict_used: HashSet<String> = HashSet::new();
    let mut dir_protected_counts: HashMap<String, usize> = HashMap::new();

    emit_stage(app, "copy", "직접 전송 진행 중...", skipped_stages);

    for (idx, mut task) in tasks.into_iter().enumerate() {
        if ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err("사용자가 전송을 취소했습니다.".to_string());
        }

        let Some((resolved_dst, existed_before)) = resolve_conflict_target(
            rclone,
            &req.dst.fs,
            &task.dst_rel,
            &req.conflict_policy,
            &mut conflict_used,
        )
        .await?
        else {
            if let Some(dir) = &task.origin_dir {
                *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
            }
            emit_log(
                app,
                format!("  ⏭️ [충돌 건너뛰기] 이미 존재하는 도착지 파일 유지: {}", task.dst_rel),
            );
            report.push(VerificationItemRecord {
                src_rel: task.src_rel,
                dst_rel: task.dst_rel,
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
            emit_progress(
                app,
                idx + 1,
                total,
                calc_percent(idx + 1, total, 0.0),
                format!("{}/{total} 건너뜀", idx + 1),
            );
            continue;
        };
        task.dst_rel = resolved_dst;

        if security::is_same_destination(&req.src.fs, &task.src_rel, &req.dst.fs, &task.dst_rel) {
            return Err("출발지와 도착지 경로가 동일합니다.".to_string());
        }

        let fname = Path::new(&task.dst_rel)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| task.dst_rel.clone());

        emit_progress(
            app,
            idx,
            total,
            calc_percent(idx, total, 0.45),
            format!("{}/{total} 전송 중 · {fname}", idx + 1),
        );

        let t0 = Instant::now();
        let jobid = if req.move_mode {
            rclone
                .move_file(&req.src.fs, &task.src_rel, &req.dst.fs, &task.dst_rel)
                .await?
        } else {
            rclone
                .copy_file(&req.src.fs, &task.src_rel, &req.dst.fs, &task.dst_rel)
                .await?
        };
        wait_job(rclone, ctrl, jobid).await?;
        let _ = ctrl
            .record_throughput(task.size, t0.elapsed().as_secs_f64())
            .await;

        created_dsts.push(CreatedDstRecord {
            rel_path: task.dst_rel.clone(),
            existed_before,
        });
        emit_dst_updated(app, &req.dst.fs, &req.dst_dir);

        report.push(VerificationItemRecord {
            src_rel: task.src_rel,
            dst_rel: task.dst_rel,
            size: task.size as i64,
            verified: false,
            method: if req.move_mode {
                "이동 완료 (해시 검증 없음)".into()
            } else {
                "복사 완료 (해시 검증 없음)".into()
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
            note: "직접 전송 완료".into(),
        });

        emit_log(app, format!("  ✓ 완료: {fname}"));
        let pct = if idx + 1 == total {
            99
        } else {
            calc_percent(idx + 1, total, 0.0)
        };
        emit_progress(app, idx + 1, total, pct, format!("{}/{total} 완료 · {fname}", idx + 1));
    }

    if req.move_mode {
        cleanup_empty_source_dirs(app, rclone, &req.src.fs, &origin_dirs, &dir_protected_counts)
            .await;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_bridged(
    app: &AppHandle,
    rclone: &RcloneClient,
    ctrl: &TransferController,
    req: &TransferRequest,
    tasks: Vec<FileTask>,
    origin_dirs: Vec<String>,
    common_hash: Option<String>,
    skipped_stages: &[String],
    report: &mut TransferReport,
    created_dsts: &mut Vec<CreatedDstRecord>,
) -> Result<(), String> {
    let mut queue: VecDeque<FileTask> = tasks.into();
    let total = queue.len();
    let mut done: usize = 0;
    let mut written_total: usize = 0;
    let disk_multiplier: u64 = if req.src.is_local_bridge && req.dst.is_local_bridge {
        2
    } else {
        1
    };
    let verify_move = req.move_mode && req.guard.verify_before_delete;
    let mut dir_protected_counts: HashMap<String, usize> = HashMap::new();
    let mut conflict_used: HashSet<String> = HashSet::new();

    let remotes: HashSet<String> = rclone
        .list_remotes()
        .await?
        .into_iter()
        .map(|r| r.trim_end_matches(':').to_string())
        .collect();

    while !queue.is_empty() {
        if ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err("사용자가 전송을 취소했습니다.".to_string());
        }

        let (batch, oversized) =
            make_next_batch(app, ctrl, &mut queue, &req.guard, disk_multiplier).await;

        if let Some(mut ov) = oversized {
            let fb_src = resolve_fallback_fs(&req.src, &remotes, &req.guard);
            let fb_dst = resolve_fallback_fs(&req.dst, &remotes, &req.guard);
            if let (Some(fs_s), Some(fs_d)) = (fb_src, fb_dst) {
                let Some((resolved_dst, existed_before)) = resolve_conflict_target(
                    rclone,
                    &fs_d,
                    &ov.dst_rel,
                    &req.conflict_policy,
                    &mut conflict_used,
                )
                .await?
                else {
                    if let Some(dir) = &ov.origin_dir {
                        *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                    }
                    emit_log(
                        app,
                        format!("  ⏭️ [충돌 건너뛰기] 이미 존재하는 파일 유지: {}", ov.dst_rel),
                    );
                    report.push(VerificationItemRecord {
                        src_rel: ov.src_rel,
                        dst_rel: ov.dst_rel,
                        size: ov.size as i64,
                        verified: false,
                        method: "충돌 건너뛰기".into(),
                        hash_algo: None,
                        hash_short: None,
                        source_action: "kept".into(),
                        cloud_sync_state: "na".into(),
                        skipped: true,
                        kept_local_after_evict: false,
                        note: "도착지에 동일 파일이 있어 건너뜀".into(),
                    });
                    done += 1;
                    continue;
                };
                ov.dst_rel = resolved_dst;

                let ov_name = Path::new(&ov.dst_rel)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| ov.dst_rel.clone());
                emit_log(
                    app,
                    format!(
                        "⚠️ [{}] ({:.2} GB) SSD 버퍼 초과 → Mode A({fs_s} → {fs_d}) 자동 우회",
                        ov.src_rel,
                        ov.size as f64 / GB
                    ),
                );
                emit_stage(app, "copy", format!("Mode A 자동 우회 복사: {ov_name}"), skipped_stages);
                if verify_move {
                    let fb_hashes_src = rclone.fs_hashes(&fs_s).await;
                    let fb_hashes_dst = rclone.fs_hashes(&fs_d).await;
                    let fb_hash = negotiate_common_hash(&fb_hashes_src, &fb_hashes_dst);
                    let src_stat = rclone
                        .stat_file(&fs_s, &ov.src_rel, fb_hash.as_deref())
                        .await
                        .ok()
                        .flatten();
                    let jobid = rclone
                        .copy_file(&fs_s, &ov.src_rel, &fs_d, &ov.dst_rel)
                        .await?;
                    wait_job(rclone, ctrl, jobid).await?;
                    created_dsts.push(CreatedDstRecord {
                        rel_path: ov.dst_rel.clone(),
                        existed_before,
                    });
                    emit_dst_updated(app, &req.dst.fs, &req.dst_dir);

                    emit_stage(app, "verify", format!("Mode A 우회 무결성 검증: {ov_name}"), skipped_stages);
                    let outcome = verify_with_retries(
                        app,
                        rclone,
                        ctrl,
                        &fs_s,
                        &ov.src_rel,
                        &fs_d,
                        &ov.dst_rel,
                        fb_hash.as_deref(),
                        src_stat,
                    )
                    .await?;

                    if outcome.passed {
                        emit_stage(app, "commit", format!("검증 통과 후 원본 삭제: {ov_name}"), skipped_stages);
                        match rclone.delete_file(&fs_s, &ov.src_rel).await {
                            Ok(()) => {
                                emit_log(
                                    app,
                                    format!("  🔍 [검증 통과·삭제] {ov_name} — {}", outcome.method),
                                );
                                report.push(VerificationItemRecord {
                                    src_rel: ov.src_rel,
                                    dst_rel: ov.dst_rel,
                                    size: outcome.verified_size,
                                    verified: true,
                                    method: outcome.method,
                                    hash_algo: outcome.hash_algo,
                                    hash_short: outcome.hash_short,
                                    source_action: "deleted".into(),
                                    cloud_sync_state: "na".into(),
                                    skipped: false,
                                    kept_local_after_evict: false,
                                    note: format!("Mode A 우회 — {}", outcome.reason),
                                });
                            }
                            Err(e) => {
                                if let Some(dir) = &ov.origin_dir {
                                    *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                                }
                                emit_log(
                                    app,
                                    format!("  ⚠️ 원본 삭제 실패(도착지 사본은 안전): {} ({e})", ov.src_rel),
                                );
                                report.push(VerificationItemRecord {
                                    src_rel: ov.src_rel,
                                    dst_rel: ov.dst_rel,
                                    size: outcome.verified_size,
                                    verified: true,
                                    method: outcome.method,
                                    hash_algo: outcome.hash_algo,
                                    hash_short: outcome.hash_short,
                                    source_action: "protected".into(),
                                    cloud_sync_state: "na".into(),
                                    skipped: false,
                                    kept_local_after_evict: false,
                                    note: format!("Mode A 우회 원본 삭제 오류: {e}"),
                                });
                            }
                        }
                    } else {
                        if let Some(dir) = &ov.origin_dir {
                            *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                        }
                        emit_log(app, format!("  🛡️ [원본 보호] {ov_name} — {}", outcome.reason));
                        report.push(VerificationItemRecord {
                            src_rel: ov.src_rel,
                            dst_rel: ov.dst_rel,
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
                    let jobid = if req.move_mode {
                        rclone
                            .move_file(&fs_s, &ov.src_rel, &fs_d, &ov.dst_rel)
                            .await?
                    } else {
                        rclone
                            .copy_file(&fs_s, &ov.src_rel, &fs_d, &ov.dst_rel)
                            .await?
                    };
                    wait_job(rclone, ctrl, jobid).await?;
                    created_dsts.push(CreatedDstRecord {
                        rel_path: ov.dst_rel.clone(),
                        existed_before,
                    });
                    emit_dst_updated(app, &req.dst.fs, &req.dst_dir);
                    report.push(VerificationItemRecord {
                        src_rel: ov.src_rel,
                        dst_rel: ov.dst_rel,
                        size: ov.size as i64,
                        verified: false,
                        method: "Mode A 우회 완료 (해시 검증 없음)".into(),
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
                        note: "초대용량 Mode A 우회".into(),
                    });
                }
                done += 1;
                emit_progress(
                    app,
                    done,
                    total,
                    calc_percent(done, total, 0.0),
                    format!("{done}/{total} Mode A 우회 완료 · {ov_name}"),
                );
                continue;
            }

            return Err(format!(
                "파일 '{}'({:.2} GB)이 남은 SSD 안전 버퍼를 초과하며, 우회할 Mode A(Rclone API) 리모트가 없습니다. SSD 여유 공간을 확보해 주세요.",
                ov.src_rel,
                ov.size as f64 / GB
            ));
        }

        let batch_bytes: u64 = batch.iter().map(|t| t.size).sum();
        emit_log(
            app,
            format!(
                "📦 배치 시작: {}개 파일 ({:.2} GB)",
                batch.len(),
                batch_bytes as f64 / GB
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

            for mut task in batch {
                let Some((resolved_dst, existed_before)) = resolve_conflict_target(
                    rclone,
                    &req.dst.fs,
                    &task.dst_rel,
                    &req.conflict_policy,
                    &mut conflict_used,
                )
                .await?
                else {
                    if let Some(dir) = &task.origin_dir {
                        *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                    }
                    emit_log(
                        app,
                        format!("  ⏭️ [충돌 건너뛰기] 이미 존재하는 파일 유지: {}", task.dst_rel),
                    );
                    report.push(VerificationItemRecord {
                        src_rel: task.src_rel,
                        dst_rel: task.dst_rel,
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
                    done += 1;
                    emit_progress(
                        app,
                        done,
                        total,
                        calc_percent(done, total, 0.0),
                        format!("{done}/{total} 건너뜀"),
                    );
                    continue;
                };
                task.dst_rel = resolved_dst;

                let src_local = security::resolve_safe_local_path(src_root, &task.src_rel, false)?;
                let fname = Path::new(&task.dst_rel)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| task.dst_rel.clone());
                let was_local =
                    macos_bridge::is_downloaded_locally(&src_local.to_string_lossy()).await;

                emit_stage(app, "copy", format!("원격 업로드 중: {fname}"), skipped_stages);
                emit_progress(
                    app,
                    done,
                    total,
                    calc_percent(done, total, 0.30),
                    format!("{}/{total} 업로드 중 · {fname}", done + 1),
                );

                if verify_move {
                    let file_t0 = Instant::now();
                    let jobid = rclone
                        .copy_file(&req.src.fs, &task.src_rel, &req.dst.fs, &task.dst_rel)
                        .await?;
                    wait_job(rclone, ctrl, jobid).await?;
                    batch_transferred_bytes = batch_transferred_bytes.saturating_add(task.size);
                    let _ = ctrl
                        .record_throughput(task.size, file_t0.elapsed().as_secs_f64())
                        .await;
                    created_dsts.push(CreatedDstRecord {
                        rel_path: task.dst_rel.clone(),
                        existed_before,
                    });
                    emit_dst_updated(app, &req.dst.fs, &req.dst_dir);

                    emit_stage(
                        app,
                        "verify",
                        format!("로컬↔원격 해시 검증 중: {fname}"),
                        skipped_stages,
                    );
                    emit_progress(
                        app,
                        done,
                        total,
                        calc_percent(done, total, 0.65),
                        format!("{}/{total} 해시 무결성 검증 중 · {fname}", done + 1),
                    );
                    let outcome = verify_with_retries(
                        app,
                        rclone,
                        ctrl,
                        &req.src.fs,
                        &task.src_rel,
                        &req.dst.fs,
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
                            app,
                            format!("  🔍 [검증 통과] {fname} — {}{hash_disp}", outcome.method),
                        );
                        emit_stage(
                            app,
                            "commit",
                            format!("검증 완료 후 원본 삭제: {fname}"),
                            skipped_stages,
                        );
                        emit_progress(
                            app,
                            done,
                            total,
                            calc_percent(done, total, 0.88),
                            format!("{}/{total} 원본 정리 중 · {fname}", done + 1),
                        );
                        match rclone.delete_file(&req.src.fs, &task.src_rel).await {
                            Ok(()) => {
                                emit_log(
                                    app,
                                    format!("  🗑️ 검증 확인 후 원본 삭제 완료: {}", task.src_rel),
                                );
                                report.push(VerificationItemRecord {
                                    src_rel: task.src_rel,
                                    dst_rel: task.dst_rel,
                                    size: outcome.verified_size,
                                    verified: true,
                                    method: outcome.method,
                                    hash_algo: outcome.hash_algo,
                                    hash_short: outcome.hash_short,
                                    source_action: "deleted".into(),
                                    cloud_sync_state: "na".into(),
                                    skipped: false,
                                    kept_local_after_evict: false,
                                    note: outcome.reason,
                                });
                            }
                            Err(e) => {
                                if let Some(dir) = &task.origin_dir {
                                    *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                                }
                                emit_log(
                                    app,
                                    format!("  ⚠️ 원본 삭제 실패(도착지 사본은 안전): {} ({e})", task.src_rel),
                                );
                                report.push(VerificationItemRecord {
                                    src_rel: task.src_rel,
                                    dst_rel: task.dst_rel,
                                    size: outcome.verified_size,
                                    verified: true,
                                    method: outcome.method,
                                    hash_algo: outcome.hash_algo,
                                    hash_short: outcome.hash_short,
                                    source_action: "protected".into(),
                                    cloud_sync_state: "na".into(),
                                    skipped: false,
                                    kept_local_after_evict: false,
                                    note: format!("원본 삭제 오류: {e}"),
                                });
                            }
                        }
                    } else {
                        if let Some(dir) = &task.origin_dir {
                            *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                        }
                        emit_log(
                            app,
                            format!(
                                "  🛡️ [원본 보호] {fname} — {} ({}) → 출발지 원본 보존",
                                outcome.method, outcome.reason
                            ),
                        );
                        let mut kept_local = false;
                        if !was_local || req.guard.force_evict_after_read {
                            if !try_evict(app, &src_local, &req.src.provider).await {
                                kept_local = true;
                            }
                        }
                        report.push(VerificationItemRecord {
                            src_rel: task.src_rel,
                            dst_rel: task.dst_rel,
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
                    let jobid = if req.move_mode {
                        rclone
                            .move_file(&req.src.fs, &task.src_rel, &req.dst.fs, &task.dst_rel)
                            .await?
                    } else {
                        rclone
                            .copy_file(&req.src.fs, &task.src_rel, &req.dst.fs, &task.dst_rel)
                            .await?
                    };
                    wait_job(rclone, ctrl, jobid).await?;
                    batch_transferred_bytes = batch_transferred_bytes.saturating_add(task.size);
                    let _ = ctrl
                        .record_throughput(task.size, file_t0.elapsed().as_secs_f64())
                        .await;
                    created_dsts.push(CreatedDstRecord {
                        rel_path: task.dst_rel.clone(),
                        existed_before,
                    });
                    emit_dst_updated(app, &req.dst.fs, &req.dst_dir);

                    let mut kept_local = false;
                    if !req.move_mode && (!was_local || req.guard.force_evict_after_read) {
                        if !try_evict(app, &src_local, &req.src.provider).await {
                            kept_local = true;
                        }
                    }
                    report.push(VerificationItemRecord {
                        src_rel: task.src_rel,
                        dst_rel: task.dst_rel,
                        size: task.size as i64,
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
                emit_progress(app, done, total, pct, format!("{done}/{total} 완료 · {fname}"));
            }
            let _ = ctrl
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

        let mut written_records: Vec<(FileTask, std::path::PathBuf, Option<VerifyOutcome>)> =
            Vec::new();
        let case2_copy_started = Instant::now();
        let mut case2_transferred_bytes: u64 = 0;

        for mut task in batch {
            let Some((resolved_dst, existed_before)) = resolve_conflict_target(
                rclone,
                &req.dst.fs,
                &task.dst_rel,
                &req.conflict_policy,
                &mut conflict_used,
            )
            .await?
            else {
                if let Some(dir) = &task.origin_dir {
                    *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                }
                emit_log(
                    app,
                    format!("  ⏭️ [충돌 건너뛰기] 이미 존재하는 파일 유지: {}", task.dst_rel),
                );
                report.push(VerificationItemRecord {
                    src_rel: task.src_rel,
                    dst_rel: task.dst_rel,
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
                done += 1;
                written_total += 1;
                emit_progress(
                    app,
                    done,
                    total,
                    calc_percent(done, total, 0.0),
                    format!("{done}/{total} 건너뜀"),
                );
                continue;
            };
            task.dst_rel = resolved_dst;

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
            if let Some(parent) = dst_local.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| format!("대상 폴더 생성 실패: {e}"))?;
            }
            let dst_name = dst_local
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| task.dst_rel.clone());

            let pre_src_stat = if verify_move && !req.src.is_local_bridge {
                rclone
                    .stat_file(&req.src.fs, &task.src_rel, common_hash.as_deref())
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };

            emit_stage(app, "copy", format!("로컬 브리지 수신 중: {dst_name}"), skipped_stages);
            emit_progress(
                app,
                done,
                total,
                calc_percent(written_total, total, 0.25),
                format!("{}/{total} 로컬 쓰기 중 · {dst_name}", written_total + 1),
            );
            let file_t0 = Instant::now();
            let jobid = rclone
                .copy_file(&req.src.fs, &task.src_rel, &req.dst.fs, &task.dst_rel)
                .await?;
            wait_job(rclone, ctrl, jobid).await?;
            case2_transferred_bytes = case2_transferred_bytes.saturating_add(task.size);
            let _ = ctrl
                .record_throughput(task.size, file_t0.elapsed().as_secs_f64())
                .await;

            written_total += 1;
            created_dsts.push(CreatedDstRecord {
                rel_path: task.dst_rel.clone(),
                existed_before,
            });
            emit_dst_updated(app, &req.dst.fs, &req.dst_dir);
            emit_progress(
                app,
                done,
                total,
                calc_percent(written_total.saturating_sub(1), total, 0.50),
                format!("{written_total}/{total} 로컬 쓰기 완료 · {dst_name}"),
            );

            // 이동 시: 로컬 쓰기 직후(Sync Gate 전) 해시·크기 검증
            let local_verify = if verify_move {
                emit_stage(
                    app,
                    "verify",
                    format!("로컬 사본 해시 검증 중: {dst_name}"),
                    skipped_stages,
                );
                emit_progress(
                    app,
                    done,
                    total,
                    calc_percent(written_total.saturating_sub(1), total, 0.62),
                    format!("{written_total}/{total} 로컬 쓰기 완료 · 무결성 검증 중 · {dst_name}"),
                );
                let outcome = verify_with_retries(
                    app,
                    rclone,
                    ctrl,
                    &req.src.fs,
                    &task.src_rel,
                    &req.dst.fs,
                    &task.dst_rel,
                    common_hash.as_deref(),
                    pre_src_stat,
                )
                .await?;
                if outcome.passed {
                    let hash_disp = outcome
                        .hash_short
                        .as_deref()
                        .map(|h| format!(" ({h}…)"))
                        .unwrap_or_default();
                    emit_log(
                        app,
                        format!("  🔍 [로컬 검증 통과] {dst_name} — {}{hash_disp}", outcome.method),
                    );
                } else {
                    emit_log(
                        app,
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
                    let _ = try_evict(app, sp, &req.src.provider).await;
                }
            }

            written_records.push((task, dst_local, local_verify));
        }

        let _ = ctrl
            .record_throughput(
                case2_transferred_bytes,
                case2_copy_started.elapsed().as_secs_f64(),
            )
            .await;

        if written_records.is_empty() {
            continue;
        }

        emit_stage(
            app,
            "sync_gate",
            format!("[{}] 클라우드 반영 확인 중...", req.dst.label),
            skipped_stages,
        );
        emit_log(
            app,
            format!(
                "🔒 Sync Gate: [{}] 클라우드 반영 확인 중 ({}개 파일)...",
                req.dst.label,
                written_records.len()
            ),
        );

        for (task, dst_local, local_verify) in written_records {
            let dst_name = dst_local
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| task.dst_rel.clone());
            let expected_sz = local_verify
                .as_ref()
                .map(|v| v.verified_size)
                .unwrap_or(task.size as i64);
            let (stall_secs, hard_timeout_secs) = sync_gate_timeouts(task.size, req.move_mode);

            let res = macos_bridge::wait_until_uploaded(
                &dst_local.to_string_lossy(),
                if expected_sz >= 0 {
                    Some(expected_sz)
                } else {
                    None
                },
                &ctrl.cancel_flag,
                stall_secs,
                hard_timeout_secs,
                |msg| emit_log(app, msg),
                |elapsed_sec, _info| {
                    emit_progress(
                        app,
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
                        app,
                        format!(
                            "  ☁️ 클라우드 반영 확인 완료: {dst_name} [{}]",
                            info.diag_summary()
                        ),
                    );
                    if req.move_mode {
                        let local_ok = local_verify.as_ref().map(|v| v.passed).unwrap_or(true);
                        if !local_ok {
                            let v = local_verify.unwrap();
                            if let Some(dir) = &task.origin_dir {
                                *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                            }
                            report.push(VerificationItemRecord {
                                src_rel: task.src_rel,
                                dst_rel: task.dst_rel,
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
                                app,
                                done,
                                total,
                                calc_percent(done, total, 0.0),
                                format!("{done}/{total} 원본 보호 · {dst_name}"),
                            );
                            continue;
                        }

                        // Sync Gate 통과 후 안정화 재확인
                        let mut stability_ok = true;
                        if verify_move {
                            tokio::time::sleep(Duration::from_millis(800)).await;
                            match rclone.stat_file(&req.dst.fs, &task.dst_rel, None).await {
                                Ok(Some(st))
                                    if !st.is_dir
                                        && (expected_sz < 0 || st.size == expected_sz) => {}
                                _ => {
                                    stability_ok = false;
                                }
                            }
                        }

                        if !stability_ok {
                            if let Some(dir) = &task.origin_dir {
                                *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                            }
                            emit_log(
                                app,
                                format!(
                                    "  🛡️ [원본 보호] {dst_name} 업로드 직후 안정화 재확인 실패 → 원본 보존"
                                ),
                            );
                            report.push(VerificationItemRecord {
                                src_rel: task.src_rel,
                                dst_rel: task.dst_rel,
                                size: task.size as i64,
                                verified: false,
                                method: "안정화 재확인 실패".into(),
                                hash_algo: common_hash.clone(),
                                hash_short: None,
                                source_action: "protected".into(),
                                cloud_sync_state: "confirmed".into(),
                                skipped: false,
                                kept_local_after_evict: true,
                                note: "Sync Gate 이후 파일 상태 변동 감지".into(),
                            });
                        } else {
                            emit_stage(
                                app,
                                "commit",
                                format!("검증·업로드 완료 후 원본 삭제: {dst_name}"),
                                skipped_stages,
                            );
                            emit_progress(
                                app,
                                done,
                                total,
                                calc_percent(done, total, 0.90),
                                format!("{}/{total} 원본 정리 중 · {dst_name}", done + 1),
                            );
                            let (method, algo, short_h, size_val, note) = match local_verify {
                                Some(v) => (
                                    format!("{} + Sync Gate", v.method),
                                    v.hash_algo,
                                    v.hash_short,
                                    v.verified_size,
                                    format!("{} · 클라우드 서버 업로드 확정", v.reason),
                                ),
                                None => (
                                    "Sync Gate 완료 (해시 검증 없음)".into(),
                                    None,
                                    None,
                                    task.size as i64,
                                    "클라우드 서버 업로드 확인 완료".into(),
                                ),
                            };
                            let evicted = try_evict(app, &dst_local, &req.dst.provider).await;
                            let kept_local = !evicted;
                            let final_note = if kept_local {
                                format!("{note} · 로컬 사본 유지")
                            } else {
                                note
                            };
                            match rclone.delete_file(&req.src.fs, &task.src_rel).await {
                                Ok(()) => {
                                    emit_log(
                                        app,
                                        format!(
                                            "  🗑️ 검증·업로드 확인 후 원본 삭제 완료: {}",
                                            task.src_rel
                                        ),
                                    );
                                    report.push(VerificationItemRecord {
                                        src_rel: task.src_rel,
                                        dst_rel: task.dst_rel,
                                        size: size_val,
                                        verified: verify_move,
                                        method,
                                        hash_algo: algo,
                                        hash_short: short_h,
                                        source_action: "deleted".into(),
                                        cloud_sync_state: "confirmed".into(),
                                        skipped: false,
                                        kept_local_after_evict: kept_local,
                                        note: final_note,
                                    });
                                }
                                Err(e) => {
                                    if let Some(dir) = &task.origin_dir {
                                        *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                                    }
                                    emit_log(
                                        app,
                                        format!(
                                            "  ⚠️ 원본 삭제 실패(도착지 사본은 안전): {} ({e})",
                                            task.src_rel
                                        ),
                                    );
                                    report.push(VerificationItemRecord {
                                        src_rel: task.src_rel,
                                        dst_rel: task.dst_rel,
                                        size: size_val,
                                        verified: verify_move,
                                        method,
                                        hash_algo: algo,
                                        hash_short: short_h,
                                        source_action: "protected".into(),
                                        cloud_sync_state: "confirmed".into(),
                                        skipped: false,
                                        kept_local_after_evict: kept_local,
                                        note: format!("원본 삭제 오류: {e}"),
                                    });
                                }
                            }
                        }
                    } else {
                        // 복사 모드: 업로드 확인 완료 후에만 Evict 시도 (실패해도 복사 성공 유지)
                        let evicted = try_evict(app, &dst_local, &req.dst.provider).await;
                        let kept_local = !evicted;
                        report.push(VerificationItemRecord {
                            src_rel: task.src_rel,
                            dst_rel: task.dst_rel,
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
                    // 규칙 준수: 업로드 미확정 시 Evict와 이동 원본 삭제 절대 금지!
                    if req.move_mode {
                        if let Some(dir) = &task.origin_dir {
                            *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                        }
                        emit_log(
                            app,
                            format!(
                                "  🛡️ [원본 보존] {dst_name} — 클라우드 반영 확인 지연으로 Evict 및 출발지 원본 삭제를 건너뜁니다. [{}]",
                                info.diag_summary()
                            ),
                        );
                        let (algo, short_h) = match &local_verify {
                            Some(v) => (v.hash_algo.clone(), v.hash_short.clone()),
                            None => (None, None),
                        };
                        report.push(VerificationItemRecord {
                            src_rel: task.src_rel,
                            dst_rel: task.dst_rel,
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
                                info.diag_summary()
                            ),
                        });
                    } else {
                        // 복사 모드: 로컬 쓰기·크기 확인 완료로 전송은 성공 처리, Evict 생략, 지연 명시
                        emit_log(
                            app,
                            format!(
                                "  ℹ️ [{dst_name}] 로컬 쓰기 완료 — 클라우드 반영 확인 지연으로 Evict를 생략하고 로컬 사본을 유지합니다. [{}]",
                                info.diag_summary()
                            ),
                        );
                        report.push(VerificationItemRecord {
                            src_rel: task.src_rel,
                            dst_rel: task.dst_rel,
                            size: task.size as i64,
                            verified: false,
                            method: "클라우드 반영 확인 지연 (해시 검증 없음)".into(),
                            hash_algo: None,
                            hash_short: None,
                            source_action: "kept".into(),
                            cloud_sync_state: "delayed".into(),
                            skipped: false,
                            kept_local_after_evict: true,
                            note: format!(
                                "로컬 쓰기·크기 확인 완료 · 백그라운드 동기화 진행 중(로컬 사본 유지, {})",
                                info.diag_summary()
                            ),
                        });
                    }
                }
                SyncGateResult::Unsupported(info) => {
                    if req.move_mode {
                        if let Some(dir) = &task.origin_dir {
                            *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                        }
                    }
                    emit_log(
                        app,
                        format!(
                            "  ⚠️ [{dst_name}] 자동 업로드 상태 조회 미지원 — 안전을 위해 Evict 및 이동 원본 삭제는 건너뜁니다. [{}]",
                            info.diag_summary()
                        ),
                    );
                    let (method, algo, short_h) = match local_verify {
                        Some(v) => (
                            format!("{} (Sync Gate 미지원)", v.method),
                            v.hash_algo,
                            v.hash_short,
                        ),
                        None => (
                            "반영 자동확인 미지원 (해시 검증 없음)".into(),
                            None,
                            None,
                        ),
                    };
                    report.push(VerificationItemRecord {
                        src_rel: task.src_rel,
                        dst_rel: task.dst_rel,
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
                            info.diag_summary()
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
            emit_progress(app, done, total, pct, format!("{done}/{total} 완료 · {dst_name}"));
        }

        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    if verify_move {
        cleanup_empty_source_dirs(app, rclone, &req.src.fs, &origin_dirs, &dir_protected_counts)
            .await;
    }

    Ok(())
}

pub async fn execute_transfer(
    app: AppHandle,
    rclone: RcloneClient,
    ctrl: TransferController,
    req: TransferRequest,
) {
    ctrl.cancel_flag.store(false, Ordering::Relaxed);
    let op_name = if req.move_mode { "이동" } else { "복사" };
    let same_fs = req.src.fs.trim_end_matches('/') == req.dst.fs.trim_end_matches('/');
    let verified_move = req.move_mode && req.guard.verify_before_delete && !same_fs;

    let mut skipped_stages: Vec<String> = Vec::new();
    if !verified_move {
        skipped_stages.push("verify".to_string());
        skipped_stages.push("commit".to_string());
    }
    if !req.dst.is_local_bridge {
        skipped_stages.push("sync_gate".to_string());
    }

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

    let outcome: Result<(), String> = async {
        let same_local_root = req.src.is_local_bridge
            && req.dst.is_local_bridge
            && req.src.local_root.is_some()
            && req.src.local_root == req.dst.local_root;

        if (!req.src.is_local_bridge && !req.dst.is_local_bridge) || same_local_root {
            if verified_move && !same_local_root {
                run_verified_direct_move(
                    &app,
                    &rclone,
                    &ctrl,
                    &req,
                    common_hash,
                    &skipped_stages,
                    &mut report,
                    &mut created_dsts,
                )
                .await?;
            } else {
                run_direct(
                    &app,
                    &rclone,
                    &ctrl,
                    &req,
                    &skipped_stages,
                    &mut report,
                    &mut created_dsts,
                )
                .await?;
            }
            return Ok(());
        }

        let (tasks, origin_dirs) = expand_items(
            &app,
            &rclone,
            &req.src,
            &req.items,
            &req.dst_dir,
            req.guard.fix_korean_filenames,
        )
        .await?;
        if tasks.is_empty() {
            emit_log(&app, "전송할 파일이 없습니다.");
            return Ok(());
        }

        let total_bytes: u64 = tasks.iter().map(|t| t.size).sum();
        emit_log(
            &app,
            format!(
                "총 {}개 파일 ({:.2} GB) 감지됨",
                tasks.len(),
                total_bytes as f64 / GB
            ),
        );
        run_bridged(
            &app,
            &rclone,
            &ctrl,
            &req,
            tasks,
            origin_dirs,
            common_hash,
            &skipped_stages,
            &mut report,
            &mut created_dsts,
        )
        .await?;
        Ok(())
    }
    .await;

    ctrl.running.store(false, Ordering::Relaxed);
    let was_cancelled = ctrl.cancel_flag.load(Ordering::Relaxed);

    match outcome {
        Ok(()) => {
            emit_stage(&app, "done", "작업 완료", &skipped_stages);
            let summary_msg = if verified_move {
                if report.protected_count > 0 {
                    format!(
                        "검증 이동 완료: {}/{}개 검증·삭제 완료, {}개 원본 안전 보존 (검증 리포트를 확인해 주세요)",
                        report.deleted_count, report.total_files, report.protected_count
                    )
                } else if report.skipped_count > 0 {
                    format!(
                        "검증 이동 완료: {}개 삭제 · {}개 충돌 건너뜀",
                        report.deleted_count, report.skipped_count
                    )
                } else {
                    format!(
                        "무손실 검증 이동 완료: 총 {}개 파일 100% 검증 후 원본 정리 완료",
                        report.deleted_count
                    )
                }
            } else if report.cloud_delayed_count > 0 {
                format!(
                    "복사 완료 ({}개): 로컬 쓰기 완료, {}개는 클라우드 반영 확인 지연(로컬 사본 유지)",
                    report.completed_count, report.cloud_delayed_count
                )
            } else if report.skipped_count > 0 {
                format!(
                    "전송 완료: {}개 처리 · {}개 충돌 건너뜀",
                    report.completed_count, report.skipped_count
                )
            } else {
                format!("✅ 모든 {op_name} 작업이 완료되었습니다.")
            };
            let _ = app.emit(
                "transfer-finished",
                TransferFinishedEvent {
                    ok: true,
                    cancelled: false,
                    move_mode: req.move_mode,
                    message: summary_msg,
                    report: Some(report),
                    dst_endpoint: Some(req.dst),
                    created_dst_paths: Vec::new(),
                },
            );
        }
        Err(msg) => {
            let is_cancel = was_cancelled || msg.contains("취소");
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
            let _ = app.emit(
                "transfer-finished",
                TransferFinishedEvent {
                    ok: false,
                    cancelled: is_cancel,
                    move_mode: req.move_mode,
                    message: final_msg,
                    report: if report.total_files > 0 {
                        Some(report)
                    } else {
                        None
                    },
                    dst_endpoint: Some(req.dst),
                    created_dst_paths: if is_cancel {
                        created_dsts
                            .into_iter()
                            .filter(|c| !c.existed_before)
                            .collect()
                    } else {
                        Vec::new()
                    },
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
        assert!(p1.reserve_bytes >= 20 * g && p1.reserve_bytes <= 21 * g);
        assert!(p1.batch_limit_bytes >= 5 * g && p1.batch_limit_bytes <= 7 * g);
        assert!(p1.speed_measured);

        let p2 = compute_adaptive_plan(120 * g, 512 * g, Some(5.0 * m as f64), 10 * g, 2000, 1);
        assert!(p2.batch_limit_bytes >= 280 * m && p2.batch_limit_bytes <= 330 * m);
        assert_eq!(p2.max_files_per_batch, 150);

        let p3 = compute_adaptive_plan(12 * g, 256 * g, Some(30.0 * m as f64), 8 * g, 20, 2);
        assert!(p3.reserve_bytes >= 7 * g && p3.reserve_bytes <= 8 * g);
        assert!(p3.avail_buffer_bytes >= 2 * g);
        assert!(p3.batch_limit_bytes >= 450 * m && p3.batch_limit_bytes <= 650 * m);

        let p4 = compute_adaptive_plan((3.2 * GB) as u64, 256 * g, Some(50.0 * m as f64), 2 * g, 5, 1);
        assert_eq!(p4.reserve_bytes, 4 * g);
        assert_eq!(p4.avail_buffer_bytes, 0);
        assert_eq!(p4.batch_limit_bytes, 0);

        let p5 = compute_adaptive_plan(400 * g, 1024 * g, Some(150.0 * m as f64), (2.5 * GB) as u64, 10, 1);
        assert_eq!(p5.reserve_bytes, 30 * g);
        assert_eq!(p5.batch_limit_bytes, (2.5 * GB) as u64);
    }

    #[test]
    fn test_ewma_speed_updates_and_filters_tiny_noise() {
        let m = MB as u64;
        assert_eq!(update_ewma_speed(None, 50_000, 0.5), None);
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
        assert_eq!(cp.completed_count, 1);
        assert_eq!(cp.cloud_delayed_count, 1);
        assert_eq!(cp.evict_kept_local_count, 1);
    }

    #[test]
    fn test_sync_gate_timeouts_never_3600s_for_small_files() {
        let (copy_stall, _) = sync_gate_timeouts(29, false);
        let (move_stall, _) = sync_gate_timeouts(29, true);
        assert!(copy_stall >= 10.0 && copy_stall <= 20.0);
        assert!(move_stall >= 45.0 && move_stall <= 90.0);
    }
}
