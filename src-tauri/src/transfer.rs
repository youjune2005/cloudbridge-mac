use crate::filename_fix;
use crate::macos_bridge::{self, SyncGateResult};
use crate::rclone::{join_fs_path, RcloneClient};
use crate::security;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::sync::Mutex;

const GB: f64 = 1024.0 * 1024.0 * 1024.0;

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskGuardConfig {
    pub reserve_gb: f64,
    pub batch_gb: f64,
    pub force_evict_after_read: bool,
    pub auto_fallback_mode_a: bool,
    #[serde(default = "default_true")]
    pub fix_korean_filenames: bool,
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
pub struct TransferFinishedEvent {
    pub ok: bool,
    pub message: String,
}

#[derive(Debug, Clone)]
struct FileTask {
    src_rel: String,
    dst_rel: String,
    size: u64,
}

#[derive(Clone)]
pub struct TransferController {
    pub running: Arc<AtomicBool>,
    pub cancel_flag: Arc<AtomicBool>,
    pub active_job_id: Arc<Mutex<Option<i64>>>,
}

impl TransferController {
    pub fn new() -> Self {
        Self {
            running: Arc::new(AtomicBool::new(false)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            active_job_id: Arc::new(Mutex::new(None)),
        }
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
) -> Result<Vec<FileTask>, String> {
    let mut tasks = Vec::new();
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
            });
        } else {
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
                // S-02: 원격 클라우드 목록에 악성 경로 순회(../)가 포함된 경우 차단
                let safe_raw = security::validate_rel_path(raw_path, false)?;
                // rclone /operations/list의 Path는 fs 기준 전체 상대 경로를 반환하므로 중복 접두어를 제거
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
                });
            }
        }
    }

    Ok(tasks)
}

async fn make_next_batch(
    app: &AppHandle,
    queue: &mut VecDeque<FileTask>,
    guard: &DiskGuardConfig,
    disk_multiplier: u64,
) -> (Vec<FileTask>, Option<FileTask>) {
    let free_bytes = macos_bridge::get_free_disk_bytes(None).await;
    let reserve_bytes = (guard.reserve_gb.max(0.0) * GB) as u64;
    let avail_buffer = free_bytes.saturating_sub(reserve_bytes) / disk_multiplier.max(1);
    let batch_cap = (guard.batch_gb.max(0.1) * GB) as u64;
    let batch_limit = batch_cap.min(avail_buffer);

    emit_log(
        app,
        format!(
            "💾 SSD 여유: {:.2} GB | 실효 배치 한도(x{}): {:.2} GB",
            free_bytes as f64 / GB,
            disk_multiplier,
            batch_limit as f64 / GB
        ),
    );

    let Some(first) = queue.front() else {
        return (Vec::new(), None);
    };

    if first.size > avail_buffer {
        return (Vec::new(), queue.pop_front());
    }

    let mut batch = Vec::new();
    let mut acc: u64 = 0;
    while let Some(nxt) = queue.front() {
        if !batch.is_empty() && acc.saturating_add(nxt.size) > batch_limit {
            break;
        }
        if let Some(task) = queue.pop_front() {
            acc = acc.saturating_add(task.size);
            batch.push(task);
        }
        if acc >= batch_limit {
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

async fn run_direct(
    app: &AppHandle,
    rclone: &RcloneClient,
    ctrl: &TransferController,
    req: &TransferRequest,
) -> Result<(), String> {
    let total = req.items.len();
    let dst_prefix = security::validate_rel_path(&req.dst_dir, true)?;
    let fix_enabled = req.guard.fix_korean_filenames;
    let mut used_dsts: HashSet<String> = HashSet::new();

    for (idx, item) in req.items.iter().enumerate() {
        if ctrl.cancel_flag.load(Ordering::Relaxed) {
            return Err("사용자가 전송을 취소했습니다.".to_string());
        }
        let clean_name = security::validate_single_name(&item.name)?;
        let clean_item_rel = security::validate_rel_path(&item.rel_path, false)?;
        emit_progress(app, idx, total, format!("직접 전송 중: {clean_name}"));

        if item.is_dir {
            // 폴더 내부에 깨진 한글/NFD 파일명이 포함되어 있는지 먼저 점검
            let mut inner_needs_fix = false;
            let mut inner_entries: Vec<(String, String)> = Vec::new();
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
                        inner_entries.push((src_rel, inner_sub));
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
                for (f_idx, (src_rel, sub)) in inner_entries.iter().enumerate() {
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
) -> Result<(), String> {
    let mut queue: VecDeque<FileTask> = tasks.into();
    let total = queue.len();
    let mut done: usize = 0;
    let disk_multiplier: u64 = if req.src.is_local_bridge && req.dst.is_local_bridge {
        2
    } else {
        1
    };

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

        let (batch, oversized) = make_next_batch(app, &mut queue, &req.guard, disk_multiplier).await;

        if let Some(ov) = oversized {
            let fb_src = resolve_fallback_fs(&req.src, &remotes, &req.guard);
            let fb_dst = resolve_fallback_fs(&req.dst, &remotes, &req.guard);
            if let (Some(fs_s), Some(fs_d)) = (fb_src, fb_dst) {
                emit_log(
                    app,
                    format!(
                        "⚠️ [{}] ({:.2} GB) SSD 버퍼 초과 → Mode A({fs_s} → {fs_d}) 자동 우회",
                        ov.src_rel,
                        ov.size as f64 / GB
                    ),
                );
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
                done += 1;
                let fname = Path::new(&ov.src_rel)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| ov.src_rel.clone());
                emit_progress(app, done, total, format!("Mode A 우회 완료: {fname}"));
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

        // Case 1: 로컬 브리지 → 원격 API
        if req.src.is_local_bridge && !req.dst.is_local_bridge {
            let src_root = req
                .src
                .local_root
                .as_deref()
                .ok_or_else(|| "출발지 로컬 브리지 경로가 없습니다.".to_string())?;

            for task in batch {
                let src_local = security::resolve_safe_local_path(src_root, &task.src_rel, false)?;
                let fname = src_local
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| task.src_rel.clone());
                let was_local =
                    macos_bridge::is_downloaded_locally(&src_local.to_string_lossy()).await;

                emit_progress(app, done, total, format!("업로드 중: {fname}"));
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

                if !req.move_mode && (!was_local || req.guard.force_evict_after_read) {
                    try_evict(app, &src_local, &req.src.provider).await;
                }

                done += 1;
                emit_progress(app, done, total, format!("완료: {fname}"));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }

        // Case 2: 타 클라우드(또는 브리지) → 로컬 브리지 (Mode B 쓰기 + Sync Gate 필수)
        let dst_root = req
            .dst
            .local_root
            .as_deref()
            .ok_or_else(|| "도착지 로컬 브리지 경로가 없습니다.".to_string())?;

        let mut written_records: Vec<(FileTask, PathBuf)> = Vec::new();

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

            emit_progress(app, done, total, format!("로컬 브리지 수신 중: {dst_name}"));
            let jobid = rclone
                .copy_file(&req.src.fs, &task.src_rel, &req.dst.fs, &task.dst_rel)
                .await?;
            wait_job(rclone, ctrl, jobid).await?;

            if let Some(sp) = &src_local {
                if !req.move_mode && (!was_src_local || req.guard.force_evict_after_read) {
                    try_evict(app, sp, &req.src.provider).await;
                }
            }

            written_records.push((task, dst_local));
        }

        emit_log(
            app,
            format!(
                "🔒 Sync Gate: [{}] 클라우드 서버 업로드 완료 대기 중...",
                req.dst.label
            ),
        );

        for (task, dst_local) in written_records {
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
                        rclone.delete_file(&req.src.fs, &task.src_rel).await?;
                        emit_log(
                            app,
                            format!("  🗑️ 업로드 확인 후 원본 삭제 완료: {}", task.src_rel),
                        );
                    }
                    try_evict(app, &dst_local, &req.dst.provider).await;
                }
                SyncGateResult::Unsupported => {
                    emit_log(
                        app,
                        format!(
                            "  ⚠️ [{dst_name}] 자동 업로드 상태 조회 미지원 — 백그라운드 동기화는 진행 중이며, 안전을 위해 Evict 및 이동 원본 삭제는 건너뜁니다."
                        ),
                    );
                }
            }

            done += 1;
            emit_progress(app, done, total, format!("완료: {dst_name}"));
        }

        tokio::time::sleep(Duration::from_millis(1500)).await;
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
    emit_log(
        &app,
        format!(
            "🚀 [{} → {}] {}개 항목 {op_name} 시작",
            req.src.label,
            req.dst.label,
            req.items.len()
        ),
    );

    let outcome: Result<(), String> = async {
        let same_local_root = req.src.is_local_bridge
            && req.dst.is_local_bridge
            && req.src.local_root.is_some()
            && req.src.local_root == req.dst.local_root;

        if (!req.src.is_local_bridge && !req.dst.is_local_bridge) || same_local_root {
            run_direct(&app, &rclone, &ctrl, &req).await?;
            emit_log(&app, format!("✅ 모든 {op_name} 작업이 완료되었습니다."));
            return Ok(());
        }

        let tasks = expand_items(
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
        run_bridged(&app, &rclone, &ctrl, &req, tasks).await?;
        emit_log(&app, format!("✅ 모든 {op_name} 작업이 완료되었습니다."));
        Ok(())
    }
    .await;

    ctrl.running.store(false, Ordering::Relaxed);

    match outcome {
        Ok(()) => {
            let _ = app.emit(
                "transfer-finished",
                TransferFinishedEvent {
                    ok: true,
                    message: "전송이 성공적으로 완료되었습니다.".to_string(),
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
                },
            );
        }
    }
}
