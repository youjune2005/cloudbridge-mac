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

    // 1) 동적 SSD 최소 여유선 R(F, T):
    //    - 기본 목표: 전체 SSD의 4% (10~30 GB 클램프)
    //    - 여유 부족 시: 현재 여유의 65%와 절대 하한 4 GB 중 큰 값으로 탄력 조정해 작은 디스크에서도 전송 가능하게 유지
    let r_base = (total_f * BASE_RESERVE_RATIO).clamp(BASE_RESERVE_MIN_GB * GB, BASE_RESERVE_MAX_GB * GB);
    let r_tight = (free_f * TIGHT_DISK_RESERVE_RATIO).max(HARD_MIN_RESERVE_GB * GB);
    let reserve_bytes = r_base.min(r_tight).round().max(0.0) as u64;

    // 2) 실효 가용 SSD 버퍼 A = max(0, F - R) / M
    let avail_buffer_bytes = free_bytes.saturating_sub(reserve_bytes) / mult;
    let avail_f = avail_buffer_bytes as f64;

    // 3) 디스크 안전 상한 B_disk = 0.25 * A (배치 중 macOS 스왑/동시 쓰기 대비)
    let b_disk = avail_f * DISK_BATCH_FRACTION;

    // 4) 인터넷 속도 기반 60초 Sync Gate 순환 주기 배치 B_net = clamp(v * 60s, 0.25 GB, 16 GB)
    let (speed_bps, speed_measured) = match measured_speed_bps {
        Some(v) if v >= 0.25 * MB => (v, true),
        _ => (WARMUP_SPEED_BPS, false),
    };
    let b_net = (speed_bps * TARGET_CYCLE_SECS).clamp(MIN_BATCH_GB * GB, MAX_BATCH_GB * GB);

    // 5) 전송 파일 규모/평균 크기 보정
    let avg_file = if remaining_files > 0 {
        remaining_bytes as f64 / remaining_files as f64
    } else {
        0.0
    };
    let target_with_avg = b_net.max((avg_file * 2.0).min(b_disk));
    let mut b_opt = b_disk.min(target_with_avg);

    // 남은 전체 작업이 한 번의 안전한 사이클 안에 들어오면 불필요하게 쪼개지 않고 단일 배치 처리
    if remaining_bytes > 0 {
        let rem_f = remaining_bytes as f64;
        let single_shot_cap = b_disk.min(b_net * 1.5).min(MAX_BATCH_GB * GB);
        if rem_f <= single_shot_cap {
            b_opt = rem_f;
        }
    }

    // 6) 최종 안전 클램프
    let batch_limit_bytes = if avail_buffer_bytes == 0 {
        0
    } else {
        let lo = (MIN_BATCH_GB * GB).min(avail_f);
        let hi = (MAX_BATCH_GB * GB).min(avail_f);
        b_opt.clamp(lo, hi).round() as u64
    };

    AdaptiveDiskGuardPlan {
        free_bytes,
        total_bytes: if total_bytes > 0 { total_bytes } else { total_f as u64 },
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

#[derive(Debug, Clone, Deserialize)]
pub struct TransferRequest {
    pub src: CloudEndpoint,
    pub dst: CloudEndpoint,
    pub items: Vec<TransferItem>,
    pub dst_dir: String,
    pub move_mode: bool,
    pub guard: DiskGuardConfig,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransferProgressEvent {
    pub done: usize,
    pub total: usize,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransferStageEvent {
    pub stage: String, // "copy" | "verify" | "sync_gate" | "commit" | "done" | "idle"
    pub detail: String,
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
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransferReport {
    pub move_mode: bool,
    pub verified_move_enabled: bool,
    pub hash_algo: Option<String>,
    pub total_files: usize,
    pub verified_count: usize,
    pub hash_verified_count: usize,
    pub size_verified_count: usize,
    pub deleted_count: usize,
    pub protected_count: usize,
    pub total_bytes: u64,
    pub items: Vec<VerificationItemRecord>,
}

impl TransferReport {
    fn new(move_mode: bool, verified_move_enabled: bool, hash_algo: Option<String>) -> Self {
        Self {
            move_mode,
            verified_move_enabled,
            hash_algo,
            total_files: 0,
            verified_count: 0,
            hash_verified_count: 0,
            size_verified_count: 0,
            deleted_count: 0,
            protected_count: 0,
            total_bytes: 0,
            items: Vec::new(),
        }
    }

    fn push(&mut self, rec: VerificationItemRecord) {
        self.total_files += 1;
        if rec.size > 0 {
            self.total_bytes = self.total_bytes.saturating_add(rec.size as u64);
        }
        if rec.verified {
            self.verified_count += 1;
            if rec.hash_short.is_some() {
                self.hash_verified_count += 1;
            } else {
                self.size_verified_count += 1;
            }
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
    pub message: String,
    pub report: Option<TransferReport>,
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

fn emit_progress(app: &AppHandle, done: usize, total: usize, msg: impl Into<String>) {
    let _ = app.emit(
        "transfer-progress",
        TransferProgressEvent {
            done,
            total,
            message: msg.into(),
        },
    );
}

fn emit_stage(app: &AppHandle, stage: &str, detail: impl Into<String>) {
    let _ = app.emit(
        "transfer-stage",
        TransferStageEvent {
            stage: stage.to_string(),
            detail: detail.into(),
        },
    );
}

fn emit_disk_guard_plan(app: &AppHandle, plan: &AdaptiveDiskGuardPlan) {
    let _ = app.emit("disk-guard-plan", plan.clone());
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

    // 실용형(Practical) 정책: 공통 해시가 없는 API 조합은 존재 + 바이트 크기 일치로 검증 통과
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
        if status.get("finished").and_then(|v| v.as_bool()).unwrap_or(false) {
            let ok = status.get("success").and_then(|v| v.as_bool()).unwrap_or(false);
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
            let entries = rclone.list_dir(&src.fs, &clean_item_rel, true).await?;
            let src_base = clean_item_rel.as_str();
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
                let (src_rel, inner_sub) = if !src_base.is_empty() {
                    if let Some(stripped) = safe_raw.strip_prefix(&format!("{src_base}/")) {
                        (safe_raw.clone(), stripped.to_string())
                    } else {
                        (format!("{src_base}/{safe_raw}"), safe_raw)
                    }
                } else {
                    (safe_raw.clone(), safe_raw)
                };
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
        (plan.avail_buffer_bytes, plan.batch_limit_bytes, plan.max_files_per_batch)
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
        if !batch.is_empty() && (acc.saturating_add(nxt.size) > batch_limit || batch.len() >= max_files) {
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

async fn try_evict(app: &AppHandle, path: &Path, provider: &str) {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string_lossy().to_string());

    let (ok, err) = macos_bridge::evict_local_copy(&path.to_string_lossy()).await;
    if ok {
        emit_log(app, format!("  🧹 캐시 비우기(Evict) 완료: {name}"));
    } else if provider == "onedrive" || provider == "gdrive" {
        emit_log(
            app,
            format!(
                "  ℹ️ [{name}] 서드파티 클라우드는 macOS 정책상 자동 Evict가 제한됩니다 (필요 시 Finder에서 '공간 확보' 클릭)"
            ),
        );
    } else {
        emit_log(app, format!("  ℹ️ Evict 생략({name}): {err}"));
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

    // 가상 문서(Size < 0)는 재시도 불필요 — 즉시 안전 보호 판정 반환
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
                format!("  🛡️ 폴더 '{dir}' 내 미검증/보호 파일({protected}건)이 있어 원본 폴더를 유지합니다."),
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

/// Mode A ↔ Mode A 2-Phase Commit 무손실 검증 이동:
/// 1단계: 전체 복사 (원본 무변경) → 2단계: 전체 크기/해시 검증 (재시도 포함) → 3단계: 검증 통과 파일만 원본 삭제 + 빈 폴더 정리
async fn run_verified_direct_move(
    app: &AppHandle,
    rclone: &RcloneClient,
    ctrl: &TransferController,
    req: &TransferRequest,
    common_hash: Option<String>,
    report: &mut TransferReport,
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

    // Phase 1: Copy-Only (절대 삭제하지 않고 전체 복사)
    emit_stage(app, "copy", format!("1단계: 전체 파일 복사 중 (0/{total})"));
    let mut copied_tasks: Vec<(FileTask, Option<FileStat>)> = Vec::with_capacity(total);
    for (idx, task) in tasks.into_iter().enumerate() {
        if ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err("사용자가 전송을 취소했습니다. (원본 파일은 삭제되지 않았습니다.)".to_string());
        }
        if security::is_same_destination(&req.src.fs, &task.src_rel, &req.dst.fs, &task.dst_rel) {
            return Err("출발지와 도착지 경로가 동일합니다.".to_string());
        }
        let fname = Path::new(&task.dst_rel)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| task.dst_rel.clone());
        emit_progress(app, idx, total, format!("[1/3 복사] {fname}"));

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
        copied_tasks.push((task, src_stat));
    }
    emit_log(app, format!("  ✓ 1단계 복사 완료 ({total}/{total}개)"));

    // Phase 2: Full Integrity Verification Gate
    emit_stage(app, "verify", format!("2단계: 도착지 무결성 검증 중 (0/{total})"));
    let mut verified_list: Vec<(FileTask, VerifyOutcome)> = Vec::with_capacity(total);
    let mut dir_protected_counts: HashMap<String, usize> = HashMap::new();

    for (idx, (task, src_stat)) in copied_tasks.into_iter().enumerate() {
        if ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err("검증 중 사용자가 취소했습니다. (원본 파일은 안전하게 보존되었습니다.)".to_string());
        }
        let fname = Path::new(&task.dst_rel)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| task.dst_rel.clone());
        emit_progress(app, idx, total, format!("[2/3 무결성 검증] {fname}"));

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

    // Phase 3: Safe Commit (검증 통과 파일만 원본 삭제)
    emit_stage(app, "commit", "3단계: 검증 통과 파일의 원본 정리 중...");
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
                    note: "취소 요청으로 원본 삭제 생략".into(),
                });
                continue;
            }
            emit_progress(app, idx, total, format!("[3/3 원본 정리] {fname}"));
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
                note: outcome.reason,
            });
        }
        emit_progress(app, idx + 1, total, format!("완료: {fname}"));
    }

    cleanup_empty_source_dirs(app, rclone, &req.src.fs, &origin_dirs, &dir_protected_counts).await;
    Ok(())
}

/// 복사 모드 또는 같은 드라이브 직접 전송
async fn run_direct(
    app: &AppHandle,
    rclone: &RcloneClient,
    ctrl: &TransferController,
    req: &TransferRequest,
    report: &mut TransferReport,
) -> Result<(), String> {
    let total = req.items.len();
    let dst_prefix = security::validate_rel_path(&req.dst_dir, true)?;
    let fix_enabled = req.guard.fix_korean_filenames;
    let mut used_dsts: HashSet<String> = HashSet::new();

    emit_stage(app, "copy", "직접 전송 진행 중...");

    for (idx, item) in req.items.iter().enumerate() {
        if ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err("사용자가 전송을 취소했습니다.".to_string());
        }
        let clean_name = security::validate_single_name(&item.name)?;
        let clean_item_rel = security::validate_rel_path(&item.rel_path, false)?;
        emit_progress(app, idx, total, format!("직접 전송 중: {clean_name}"));

        if item.is_dir {
            let mut inner_needs_fix = false;
            let mut inner_entries: Vec<(String, String, u64)> = Vec::new();
            if fix_enabled {
                if let Ok(entries) = rclone.list_dir(&req.src.fs, &clean_item_rel, true).await {
                    let src_base = clean_item_rel.as_str();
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
                        let (src_rel, inner_sub) = if !src_base.is_empty() {
                            if let Some(stripped) = safe_raw.strip_prefix(&format!("{src_base}/")) {
                                (safe_raw.clone(), stripped.to_string())
                            } else {
                                (format!("{src_base}/{safe_raw}"), safe_raw)
                            }
                        } else {
                            (safe_raw.clone(), safe_raw)
                        };
                        if filename_fix::fix_rel_path(&inner_sub).changed {
                            inner_needs_fix = true;
                        }
                        let sz = e.get("Size").and_then(|v| v.as_i64()).unwrap_or(0).max(0) as u64;
                        inner_entries.push((src_rel, inner_sub, sz));
                    }
                }
            }

            if inner_needs_fix && !inner_entries.is_empty() {
                emit_log(
                    app,
                    format!(
                        "✨ 폴더 '{clean_name}' 내부에서 깨진/NFD 한글 파일명이 감지되어 파일 단위로 보정 전송합니다 ({}개 파일).",
                        inner_entries.len()
                    ),
                );
                for (f_idx, (src_rel, sub, sz)) in inner_entries.iter().enumerate() {
                    if ctrl.cancel_flag.load(Ordering::Relaxed) {
                        return Err("사용자가 전송을 취소했습니다.".to_string());
                    }
                    let raw_dst_sub = format!("{clean_name}/{sub}");
                    let dst_rel = resolve_repaired_dst(
                        app,
                        &dst_prefix,
                        &raw_dst_sub,
                        true,
                        &mut used_dsts,
                    )?;
                    if security::is_same_destination(&req.src.fs, src_rel, &req.dst.fs, &dst_rel) {
                        continue;
                    }
                    let fname = Path::new(&dst_rel)
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| dst_rel.clone());
                    emit_progress(
                        app,
                        f_idx,
                        inner_entries.len(),
                        format!("보정 직접 전송 중: {fname}"),
                    );
                    let jobid = if req.move_mode {
                        rclone
                            .move_file(&req.src.fs, src_rel, &req.dst.fs, &dst_rel)
                            .await?
                    } else {
                        rclone
                            .copy_file(&req.src.fs, src_rel, &req.dst.fs, &dst_rel)
                            .await?
                    };
                    wait_job(rclone, ctrl, jobid).await?;
                    report.push(VerificationItemRecord {
                        src_rel: src_rel.clone(),
                        dst_rel,
                        size: *sz as i64,
                        verified: true,
                        method: "전송 완료".into(),
                        hash_algo: None,
                        hash_short: None,
                        source_action: if req.move_mode { "deleted".into() } else { "kept".into() },
                        note: "직접 전송 완료".into(),
                    });
                }
                emit_log(app, format!("  ✓ 폴더 보정 전송 완료: {clean_name}"));
                emit_progress(app, idx + 1, total, format!("완료: {clean_name}"));
                continue;
            }

            let dst_rel = resolve_repaired_dst(
                app,
                &dst_prefix,
                &clean_name,
                fix_enabled,
                &mut used_dsts,
            )?;
            if security::is_same_destination(&req.src.fs, &clean_item_rel, &req.dst.fs, &dst_rel) {
                return Err("출발지와 도착지 폴더가 동일합니다.".to_string());
            }
            let src_full = join_fs_path(&req.src.fs, &clean_item_rel);
            let dst_full = join_fs_path(&req.dst.fs, &dst_rel);
            let jobid = if req.move_mode {
                rclone.move_dir(&src_full, &dst_full).await?
            } else {
                rclone.copy_dir(&src_full, &dst_full).await?
            };
            wait_job(rclone, ctrl, jobid).await?;
            report.push(VerificationItemRecord {
                src_rel: clean_item_rel,
                dst_rel,
                size: item.size as i64,
                verified: true,
                method: "폴더 전송 완료".into(),
                hash_algo: None,
                hash_short: None,
                source_action: if req.move_mode { "deleted".into() } else { "kept".into() },
                note: "직접 폴더 전송 완료".into(),
            });
        } else {
            let dst_rel = resolve_repaired_dst(
                app,
                &dst_prefix,
                &clean_name,
                fix_enabled,
                &mut used_dsts,
            )?;
            if security::is_same_destination(&req.src.fs, &clean_item_rel, &req.dst.fs, &dst_rel) {
                return Err("출발지와 도착지 파일 경로가 동일합니다.".to_string());
            }
            let jobid = if req.move_mode {
                rclone
                    .move_file(&req.src.fs, &clean_item_rel, &req.dst.fs, &dst_rel)
                    .await?
            } else {
                rclone
                    .copy_file(&req.src.fs, &clean_item_rel, &req.dst.fs, &dst_rel)
                    .await?
            };
            wait_job(rclone, ctrl, jobid).await?;
            report.push(VerificationItemRecord {
                src_rel: clean_item_rel,
                dst_rel,
                size: item.size as i64,
                verified: true,
                method: "전송 완료".into(),
                hash_algo: None,
                hash_short: None,
                source_action: if req.move_mode { "deleted".into() } else { "kept".into() },
                note: "직접 전송 완료".into(),
            });
        }

        emit_log(app, format!("  ✓ 완료: {clean_name}"));
        emit_progress(app, idx + 1, total, format!("완료: {clean_name}"));
    }

    Ok(())
}

async fn run_bridged(
    app: &AppHandle,
    rclone: &RcloneClient,
    ctrl: &TransferController,
    req: &TransferRequest,
    tasks: Vec<FileTask>,
    origin_dirs: Vec<String>,
    common_hash: Option<String>,
    report: &mut TransferReport,
) -> Result<(), String> {
    let mut queue: VecDeque<FileTask> = tasks.into();
    let total = queue.len();
    let mut done: usize = 0;
    let disk_multiplier: u64 = if req.src.is_local_bridge && req.dst.is_local_bridge {
        2
    } else {
        1
    };
    let verify_move = req.move_mode && req.guard.verify_before_delete;
    let mut dir_protected_counts: HashMap<String, usize> = HashMap::new();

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

        let (batch, oversized) = make_next_batch(app, ctrl, &mut queue, &req.guard, disk_multiplier).await;

        if let Some(ov) = oversized {
            let fb_src = resolve_fallback_fs(&req.src, &remotes, &req.guard);
            let fb_dst = resolve_fallback_fs(&req.dst, &remotes, &req.guard);
            if let (Some(fs_s), Some(fs_d)) = (fb_src, fb_dst) {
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
                emit_stage(app, "copy", format!("Mode A 자동 우회 복사: {ov_name}"));
                if verify_move {
                    let fb_hashes_src = rclone.fs_hashes(&fs_s).await;
                    let fb_hashes_dst = rclone.fs_hashes(&fs_d).await;
                    let fb_hash = negotiate_common_hash(&fb_hashes_src, &fb_hashes_dst);
                    let src_stat = rclone
                        .stat_file(&fs_s, &ov.src_rel, fb_hash.as_deref())
                        .await
                        .ok()
                        .flatten();
                    let jobid = rclone.copy_file(&fs_s, &ov.src_rel, &fs_d, &ov.dst_rel).await?;
                    wait_job(rclone, ctrl, jobid).await?;

                    emit_stage(app, "verify", format!("Mode A 우회 무결성 검증: {ov_name}"));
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
                        emit_stage(app, "commit", format!("검증 통과 후 원본 삭제: {ov_name}"));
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
                                    note: format!("Mode A 우회 원본 삭제 오류: {e}"),
                                });
                            }
                        }
                    } else {
                        if let Some(dir) = &ov.origin_dir {
                            *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                        }
                        emit_log(
                            app,
                            format!("  🛡️ [원본 보호] {ov_name} — {}", outcome.reason),
                        );
                        report.push(VerificationItemRecord {
                            src_rel: ov.src_rel,
                            dst_rel: ov.dst_rel,
                            size: ov.size as i64,
                            verified: false,
                            method: outcome.method,
                            hash_algo: outcome.hash_algo,
                            hash_short: None,
                            source_action: "protected".into(),
                            note: outcome.reason,
                        });
                    }
                } else {
                    let jobid = if req.move_mode {
                        rclone.move_file(&fs_s, &ov.src_rel, &fs_d, &ov.dst_rel).await?
                    } else {
                        rclone.copy_file(&fs_s, &ov.src_rel, &fs_d, &ov.dst_rel).await?
                    };
                    wait_job(rclone, ctrl, jobid).await?;
                    report.push(VerificationItemRecord {
                        src_rel: ov.src_rel,
                        dst_rel: ov.dst_rel,
                        size: ov.size as i64,
                        verified: true,
                        method: "Mode A 우회 완료".into(),
                        hash_algo: None,
                        hash_short: None,
                        source_action: if req.move_mode { "deleted".into() } else { "kept".into() },
                        note: "초대용량 Mode A 우회".into(),
                    });
                }
                done += 1;
                emit_progress(app, done, total, format!("Mode A 우회 완료: {ov_name}"));
                continue;
            }

            return Err(format!(
                "파일 '{}'({:.2} GB)이 남은 SSD 안전 버퍼를 초과하며, 우회할 Mode A(Rclone API) 리모트가 없습니다. SSD 여유 공간을 확보하거나 'SSD 최소 여유' 설정을 조정해 주세요.",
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

            for task in batch {
                let src_local = security::resolve_safe_local_path(src_root, &task.src_rel, false)?;
                let fname = Path::new(&task.dst_rel)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| task.dst_rel.clone());
                let was_local =
                    macos_bridge::is_downloaded_locally(&src_local.to_string_lossy()).await;

                emit_stage(app, "copy", format!("원격 업로드 중: {fname}"));
                emit_progress(app, done, total, format!("업로드 중: {fname}"));

                if verify_move {
                    // 1) 복사 전용 실행 (이 과정에서 dataless 파일이 자연스럽게 로컬에 Hydrate됨)
                    let file_t0 = Instant::now();
                    let jobid = rclone
                        .copy_file(&req.src.fs, &task.src_rel, &req.dst.fs, &task.dst_rel)
                        .await?;
                    wait_job(rclone, ctrl, jobid).await?;
                    batch_transferred_bytes = batch_transferred_bytes.saturating_add(task.size);
                    let _ = ctrl
                        .record_throughput(task.size, file_t0.elapsed().as_secs_f64())
                        .await;

                    // 2) Evict 전에 로컬 SSD에서 직접 해시 계산 + 원격 서버 stat 해시 대조 (재다운로드 0!)
                    emit_stage(app, "verify", format!("로컬↔원격 해시 검증 중: {fname}"));
                    emit_progress(app, done, total, format!("해시 무결성 검증 중: {fname}"));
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
                        emit_stage(app, "commit", format!("검증 완료 후 원본 삭제: {fname}"));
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
                        if !was_local || req.guard.force_evict_after_read {
                            try_evict(app, &src_local, &req.src.provider).await;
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

                    if !req.move_mode && (!was_local || req.guard.force_evict_after_read) {
                        try_evict(app, &src_local, &req.src.provider).await;
                    }
                    report.push(VerificationItemRecord {
                        src_rel: task.src_rel,
                        dst_rel: task.dst_rel,
                        size: task.size as i64,
                        verified: true,
                        method: "업로드 완료".into(),
                        hash_algo: None,
                        hash_short: None,
                        source_action: if req.move_mode { "deleted".into() } else { "kept".into() },
                        note: "로컬 브리지 → 원격 전송 완료".into(),
                    });
                }

                done += 1;
                emit_progress(app, done, total, format!("완료: {fname}"));
            }
            let _ = ctrl
                .record_throughput(batch_transferred_bytes, batch_copy_started.elapsed().as_secs_f64())
                .await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }

        // Case 2: 타 클라우드(또는 브리지) → 로컬 브리지 (Mode B 쓰기 + 로컬 해시 검증 + Sync Gate + 안정화 재확인)
        let dst_root = req
            .dst
            .local_root
            .as_deref()
            .ok_or_else(|| "도착지 로컬 브리지 경로가 없습니다.".to_string())?;

        let mut written_records: Vec<(FileTask, std::path::PathBuf, Option<VerifyOutcome>)> =
            Vec::new();
        let case2_copy_started = Instant::now();
        let mut case2_transferred_bytes: u64 = 0;

        for task in batch {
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

            // 출발지가 Mode A면 복사 전 메타데이터 확보 (Mode B면 복사 직후 Hydrate 상태에서 해시 계산)
            let pre_src_stat = if verify_move && !req.src.is_local_bridge {
                rclone
                    .stat_file(&req.src.fs, &task.src_rel, common_hash.as_deref())
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };

            emit_stage(app, "copy", format!("로컬 브리지 수신 중: {dst_name}"));
            emit_progress(app, done, total, format!("로컬 브리지 수신 중: {dst_name}"));
            let file_t0 = Instant::now();
            let jobid = rclone
                .copy_file(&req.src.fs, &task.src_rel, &req.dst.fs, &task.dst_rel)
                .await?;
            wait_job(rclone, ctrl, jobid).await?;
            case2_transferred_bytes = case2_transferred_bytes.saturating_add(task.size);
            let _ = ctrl
                .record_throughput(task.size, file_t0.elapsed().as_secs_f64())
                .await;

            // 로컬 브리지 쓰기 직후(Sync Gate 전!) 로컬 SSD에서 해시·크기 즉시 대조
            let local_verify = if verify_move {
                emit_stage(app, "verify", format!("로컬 사본 해시 검증 중: {dst_name}"));
                emit_progress(app, done, total, format!("로컬 사본 무결성 검증 중: {dst_name}"));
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

            // 출발지 Evict는 해시 검증이 끝난 뒤에만 수행 (조기 Evict 방지!)
            if let Some(sp) = &src_local {
                if !req.move_mode && (!was_src_local || req.guard.force_evict_after_read) {
                    try_evict(app, sp, &req.src.provider).await;
                }
            }

            written_records.push((task, dst_local, local_verify));
        }

        let _ = ctrl
            .record_throughput(case2_transferred_bytes, case2_copy_started.elapsed().as_secs_f64())
            .await;

        emit_stage(
            app,
            "sync_gate",
            format!("[{}] 클라우드 서버 업로드 완료 대기 중...", req.dst.label),
        );
        emit_log(
            app,
            format!(
                "🔒 Sync Gate: [{}] 클라우드 서버 업로드 완료 대기 중...",
                req.dst.label
            ),
        );

        for (task, dst_local, local_verify) in written_records {
            let dst_name = dst_local
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| task.dst_rel.clone());
            emit_progress(app, done, total, format!("클라우드 업로드 확인 중: {dst_name}"));

            let res = macos_bridge::wait_until_uploaded(
                &dst_local.to_string_lossy(),
                &ctrl.cancel_flag,
                3600.0,
                |msg| emit_log(app, msg),
            )
            .await;

            match res {
                SyncGateResult::Cancelled => {
                    return Err("사용자가 전송을 취소했습니다.".to_string());
                }
                SyncGateResult::Timeout => {
                    return Err(format!("클라우드 업로드 확인 시간 초과: {dst_name}"));
                }
                SyncGateResult::Uploaded => {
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
                                note: v.reason,
                            });
                            done += 1;
                            emit_progress(app, done, total, format!("원본 보호: {dst_name}"));
                            continue;
                        }

                        // Sync Gate 통과 후 안정화 재확인(1초 후 파일 존재 및 크기 불변 검증)
                        let mut stability_ok = true;
                        if verify_move {
                            tokio::time::sleep(Duration::from_millis(800)).await;
                            let expected_sz = local_verify
                                .as_ref()
                                .map(|v| v.verified_size)
                                .unwrap_or(task.size as i64);
                            match rclone.stat_file(&req.dst.fs, &task.dst_rel, None).await {
                                Ok(Some(st)) if !st.is_dir && (expected_sz < 0 || st.size == expected_sz) => {}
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
                                format!("  🛡️ [원본 보호] {dst_name} 업로드 직후 안정화 재확인 실패 → 원본 보존"),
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
                                note: "Sync Gate 이후 파일 상태 변동 감지".into(),
                            });
                        } else {
                            emit_stage(app, "commit", format!("검증·업로드 완료 후 원본 삭제: {dst_name}"));
                            let (method, algo, short_h, size_val, note) = match local_verify {
                                Some(v) => (
                                    format!("{} + Sync Gate", v.method),
                                    v.hash_algo,
                                    v.hash_short,
                                    v.verified_size,
                                    format!("{} · 클라우드 서버 업로드 확정", v.reason),
                                ),
                                None => (
                                    "Sync Gate 완료".into(),
                                    None,
                                    None,
                                    task.size as i64,
                                    "클라우드 서버 업로드 확인 완료".into(),
                                ),
                            };
                            match rclone.delete_file(&req.src.fs, &task.src_rel).await {
                                Ok(()) => {
                                    emit_log(
                                        app,
                                        format!("  🗑️ 검증·업로드 확인 후 원본 삭제 완료: {}", task.src_rel),
                                    );
                                    report.push(VerificationItemRecord {
                                        src_rel: task.src_rel,
                                        dst_rel: task.dst_rel,
                                        size: size_val,
                                        verified: true,
                                        method,
                                        hash_algo: algo,
                                        hash_short: short_h,
                                        source_action: "deleted".into(),
                                        note,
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
                                        size: size_val,
                                        verified: true,
                                        method,
                                        hash_algo: algo,
                                        hash_short: short_h,
                                        source_action: "protected".into(),
                                        note: format!("원본 삭제 오류: {e}"),
                                    });
                                }
                            }
                            try_evict(app, &dst_local, &req.dst.provider).await;
                        }
                    } else {
                        try_evict(app, &dst_local, &req.dst.provider).await;
                        report.push(VerificationItemRecord {
                            src_rel: task.src_rel,
                            dst_rel: task.dst_rel,
                            size: task.size as i64,
                            verified: true,
                            method: "Sync Gate 완료".into(),
                            hash_algo: None,
                            hash_short: None,
                            source_action: "kept".into(),
                            note: "로컬 브리지 동기화 완료".into(),
                        });
                    }
                }
                SyncGateResult::Unsupported => {
                    if req.move_mode {
                        if let Some(dir) = &task.origin_dir {
                            *dir_protected_counts.entry(dir.clone()).or_insert(0) += 1;
                        }
                    }
                    emit_log(
                        app,
                        format!(
                            "  ⚠️ [{dst_name}] 자동 업로드 상태 조회 미지원 — 백그라운드 동기화는 진행 중이며, 안전을 위해 Evict 및 이동 원본 삭제는 건너뜁니다."
                        ),
                    );
                    let (verified_flag, method, algo, short_h) = match local_verify {
                        Some(v) => (v.passed, format!("{} (Sync Gate 미지원)", v.method), v.hash_algo, v.hash_short),
                        None => (false, "Sync Gate 미지원".into(), None, None),
                    };
                    report.push(VerificationItemRecord {
                        src_rel: task.src_rel,
                        dst_rel: task.dst_rel,
                        size: task.size as i64,
                        verified: verified_flag,
                        method,
                        hash_algo: algo,
                        hash_short: short_h,
                        source_action: if req.move_mode { "protected".into() } else { "kept".into() },
                        note: "자동 업로드 확인 미지원으로 안전을 위해 원본 보존".into(),
                    });
                }
            }

            done += 1;
            emit_progress(app, done, total, format!("완료: {dst_name}"));
        }

        tokio::time::sleep(Duration::from_millis(1500)).await;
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

    emit_log(
        &app,
        format!(
            "🚀 [{} → {}] {}개 항목 {}{} 시작",
            req.src.label,
            req.dst.label,
            req.items.len(),
            if verified_move { "무손실 검증 " } else { "" },
            op_name
        ),
    );

    // 1단계: 사전 해시 협상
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

    let outcome: Result<(), String> = async {
        let same_local_root = req.src.is_local_bridge
            && req.dst.is_local_bridge
            && req.src.local_root.is_some()
            && req.src.local_root == req.dst.local_root;

        if (!req.src.is_local_bridge && !req.dst.is_local_bridge) || same_local_root {
            if verified_move && !same_local_root {
                run_verified_direct_move(&app, &rclone, &ctrl, &req, common_hash, &mut report)
                    .await?;
            } else {
                run_direct(&app, &rclone, &ctrl, &req, &mut report).await?;
            }
            emit_log(&app, format!("✅ 모든 {op_name} 작업이 완료되었습니다."));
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
            &mut report,
        )
        .await?;
        emit_log(&app, format!("✅ 모든 {op_name} 작업이 완료되었습니다."));
        Ok(())
    }
    .await;

    ctrl.running.store(false, Ordering::Relaxed);
    emit_stage(&app, "done", "작업 완료");

    match outcome {
        Ok(()) => {
            let summary_msg = if verified_move {
                if report.protected_count > 0 {
                    format!(
                        "검증 이동 완료: {}/{}개 검증·삭제 완료, {}개 원본 안전 보존 (검증 리포트를 확인해 주세요)",
                        report.deleted_count, report.total_files, report.protected_count
                    )
                } else {
                    format!(
                        "무손실 검증 이동 완료: 총 {}개 파일 100% 검증 후 원본 정리 완료",
                        report.deleted_count
                    )
                }
            } else {
                "전송이 성공적으로 완료되었습니다.".to_string()
            };
            let _ = app.emit(
                "transfer-finished",
                TransferFinishedEvent {
                    ok: true,
                    message: summary_msg,
                    report: Some(report),
                },
            );
        }
        Err(msg) => {
            emit_log(&app, format!("⚠️ {msg}"));
            let _ = app.emit(
                "transfer-finished",
                TransferFinishedEvent {
                    ok: false,
                    message: msg,
                    report: if report.total_files > 0 {
                        Some(report)
                    } else {
                        None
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
        // 공통 해시 없는 API 조합 (실용형): 크기 일치 시 통과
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

        // Google Docs 가상 문서(Size == -1): 원본 절대 보호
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

        // 1) 512GB Mac, 120GB 여유, 40 MB/s Wi-Fi, 18GB 대용량 영상 6개(평균 3GB), M=1
        let p1 = compute_adaptive_plan(120 * g, 512 * g, Some(40.0 * m as f64), 18 * g, 6, 1);
        assert!(p1.reserve_bytes >= 20 * g && p1.reserve_bytes <= 21 * g);
        assert!(p1.batch_limit_bytes >= 5 * g && p1.batch_limit_bytes <= 7 * g);
        assert!(p1.speed_measured);

        // 2) 느린 카페 Wi-Fi (5 MB/s), 사진 2000장 (10GB), M=1 -> 약 300MB 배치
        let p2 = compute_adaptive_plan(120 * g, 512 * g, Some(5.0 * m as f64), 10 * g, 2000, 1);
        assert!(p2.batch_limit_bytes >= 280 * m && p2.batch_limit_bytes <= 330 * m);
        assert_eq!(p2.max_files_per_batch, 150);

        // 3) 여유 빡빡한 256GB Mac (12GB 여유), Mode B <-> Mode B (M=2)
        //    기존 고정 15GB였다면 0GB 버퍼로 실패했지만, 탄력 여유(7.8GB)로 안전하게 동작!
        let p3 = compute_adaptive_plan(12 * g, 256 * g, Some(30.0 * m as f64), 8 * g, 20, 2);
        assert!(p3.reserve_bytes >= 7 * g && p3.reserve_bytes <= 8 * g);
        assert!(p3.avail_buffer_bytes >= 2 * g);
        assert!(p3.batch_limit_bytes >= 450 * m && p3.batch_limit_bytes <= 650 * m);

        // 4) 위험 수준 디스크 (3.2GB 여유) -> 절대 하한 4GB 보호로 로컬 브리지 차단 (avail=0)
        let p4 = compute_adaptive_plan((3.2 * GB) as u64, 256 * g, Some(50.0 * m as f64), 2 * g, 5, 1);
        assert_eq!(p4.reserve_bytes, 4 * g);
        assert_eq!(p4.avail_buffer_bytes, 0);
        assert_eq!(p4.batch_limit_bytes, 0);

        // 5) 넉넉한 1TB Mac (400GB 여유), 빠른 회선(150 MB/s), 2.5GB 소규모 작업 -> 단일 배치 단축
        let p5 = compute_adaptive_plan(400 * g, 1024 * g, Some(150.0 * m as f64), (2.5 * GB) as u64, 10, 1);
        assert_eq!(p5.reserve_bytes, 30 * g);
        assert_eq!(p5.batch_limit_bytes, (2.5 * GB) as u64);
    }

    #[test]
    fn test_ewma_speed_updates_and_filters_tiny_noise() {
        let m = MB as u64;
        // 1MB 미만 노이즈 무시
        assert_eq!(update_ewma_speed(None, 50_000, 0.5), None);
        // 첫 정상 샘플: 50 MB / 1.0s = 50 MB/s
        let v1 = update_ewma_speed(None, 50 * m, 1.0).unwrap();
        assert!((v1 - 50.0 * MB).abs() < 10.0);
        // 두 번째 샘플: 100 MB/s -> 0.4*100 + 0.6*50 = 70 MB/s
        let v2 = update_ewma_speed(Some(v1), 100 * m, 1.0).unwrap();
        assert!((v2 - 70.0 * MB).abs() < 10.0);
    }
}
