mod filename_fix;
mod macos_bridge;
mod rclone;
mod security;
mod setup;
mod transfer;

use rclone::RcloneClient;
use serde::{Deserialize, Serialize};
use setup::{ICloudStepResponse, WizardController, WizardStatus};
use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, RunEvent, State};
use tokio::process::Command;
use transfer::{AdaptiveDiskGuardPlan, CloudEndpoint, TransferController, TransferItem, TransferRequest};
use unicode_normalization::UnicodeNormalization;

struct AppState {
    rclone: RcloneClient,
    transfer: TransferController,
    wizard: WizardController,
    open_setup_on_start: bool,
}

#[derive(Debug, Clone, Serialize)]
struct InitialState {
    open_setup_on_start: bool,
    has_any_connection: bool,
    free_bytes: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct ModeSelection {
    gdrive: String,
    onedrive: String,
    icloud: String,
}

#[derive(Debug, Clone, Serialize)]
struct DirEntryDto {
    name: String,
    rel_path: String,
    is_dir: bool,
    is_hidden: bool,
    is_linked_folder: bool,
    size: u64,
    mod_time: String,
    status_kind: String, // "folder" | "local" | "cloud" | "api"
    status_label: String,
    status_tooltip: String,
    needs_name_fix: bool,
    fixed_name: Option<String>,
    fix_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct SelectionSizeResult {
    total_bytes: u64,
    file_count: usize,
    dir_count: usize,
}

#[derive(Debug, Clone, Serialize)]
struct LiveStatsEvent {
    free_bytes: u64,
    transferring: bool,
    active_copy: bool,
    speed: u64,
    current_name: String,
    percentage: u64,
    file_bytes: u64,
    file_size: u64,
}

#[tauri::command]
async fn get_initial_state(state: State<'_, AppState>) -> Result<InitialState, String> {
    let remotes = state.rclone.list_remotes().await.unwrap_or_default();
    let bridges = macos_bridge::discover_local_bridges()
        .await
        .unwrap_or_default();
    let has_any = !remotes.is_empty()
        || !bridges.gdrive.is_empty()
        || !bridges.onedrive.is_empty()
        || !bridges.icloud.is_empty();
    let free_bytes = macos_bridge::get_free_disk_bytes(None).await;

    Ok(InitialState {
        open_setup_on_start: state.open_setup_on_start || !has_any,
        has_any_connection: has_any,
        free_bytes,
    })
}

#[tauri::command]
async fn get_endpoints(
    modes: ModeSelection,
    state: State<'_, AppState>,
) -> Result<Vec<CloudEndpoint>, String> {
    let remotes: HashSet<String> = state
        .rclone
        .list_remotes()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| r.trim_end_matches(':').to_string())
        .collect();
    let bridges = macos_bridge::discover_local_bridges()
        .await
        .unwrap_or_default();

    let providers = [
        ("gdrive", "Google Drive", "gdrive:", modes.gdrive.as_str(), &bridges.gdrive),
        ("onedrive", "OneDrive", "onedrive:", modes.onedrive.as_str(), &bridges.onedrive),
        ("icloud", "iCloud Drive", "iclouddrive:", modes.icloud.as_str(), &bridges.icloud),
    ];

    let mut endpoints = Vec::new();
    for (prov, title, remote_fs, mode, local_list) in providers {
        let has_api = remotes.contains(remote_fs.trim_end_matches(':'));
        let has_local = !local_list.is_empty();

        let use_bridge = match mode {
            "auto" => {
                if prov == "icloud" {
                    has_local
                } else {
                    !has_api && has_local
                }
            }
            "bridge" => true,
            _ => false,
        };

        if use_bridge && has_local {
            let multi = local_list.len() > 1;
            for b in local_list {
                let short_label = if multi {
                    let suffix = b
                        .name
                        .trim_start_matches("OneDrive-")
                        .trim_start_matches("GoogleDrive-");
                    let trimmed: String = suffix.chars().take(16).collect();
                    format!("{title} · {trimmed} (Mode B: Bridge)")
                } else {
                    format!("{title} (Mode B: Bridge)")
                };
                // R5-BUG-4 (C-4): 동일 프로바이더의 복수 로컬 브리지 계정이 감지된 경우
                // 단일 전역 Mode A 리모트(gdrive:/onedrive:)로 잘못 우회해 다른 계정 파일을 덮어쓰거나 삭제하지 않도록 차단
                let allow_api_fallback = has_api && !multi;
                endpoints.push(CloudEndpoint {
                    key: format!("{prov}:bridge:{}", b.name),
                    provider: prov.to_string(),
                    label: short_label,
                    detail_name: Some(b.name.clone()),
                    fs: b.root.clone(),
                    is_local_bridge: true,
                    local_root: Some(b.root.clone()),
                    api_fallback_fs: if allow_api_fallback {
                        Some(remote_fs.to_string())
                    } else {
                        None
                    },
                });
            }
        } else {
            let tag = if has_api {
                "Mode A: API"
            } else {
                "Mode A: 미설정"
            };
            endpoints.push(CloudEndpoint {
                key: format!("{prov}:api"),
                provider: prov.to_string(),
                label: format!("{title} ({tag})"),
                detail_name: None,
                fs: remote_fs.to_string(),
                is_local_bridge: false,
                local_root: None,
                api_fallback_fs: if has_api {
                    Some(remote_fs.to_string())
                } else {
                    None
                },
            });
        }
    }

    Ok(endpoints)
}

/// S-02: IPC 커맨드 공통 엔드포인트 화이트리스트 검증 헬퍼 (중복 제거)
async fn validate_ipc_endpoints(
    rclone: &RcloneClient,
    checks: &[(&CloudEndpoint, bool)],
) -> Result<(), String> {
    let registered_remotes: HashSet<String> = rclone
        .list_remotes()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| r.trim_end_matches(':').to_string())
        .collect();
    let bridges = macos_bridge::discover_local_bridges()
        .await
        .unwrap_or_default();
    for (ep, require_configured) in checks {
        security::validate_endpoint(ep, &registered_remotes, &bridges, *require_configured)?;
    }
    Ok(())
}

#[tauri::command]
async fn list_directory(
    fs: String,
    remote: String,
    is_local_bridge: bool,
    local_root: Option<String>,
    show_hidden: Option<bool>,
    state: State<'_, AppState>,
) -> Result<Vec<DirEntryDto>, String> {
    let include_hidden = show_hidden.unwrap_or(false);
    let clean_remote = security::validate_rel_path(&remote, true)?;
    let req_ep = CloudEndpoint {
        key: String::new(),
        provider: String::new(),
        label: String::new(),
        detail_name: None,
        fs: fs.clone(),
        is_local_bridge,
        local_root: local_root.clone(),
        api_fallback_fs: None,
    };
    validate_ipc_endpoints(&state.rclone, &[(&req_ep, false)]).await?;

    // S-08: 로컬 브리지 탐색 시 임의 심볼릭 링크를 통한 브리지 외부 탈출 차단 (iCloud Desktop/Documents 예외만 허용)
    if is_local_bridge {
        if let Some(root) = local_root.as_deref() {
            let _ = security::resolve_safe_local_path(root, &clean_remote, true)?;
        }
    }

    // 항목 7: iCloud Drive 루트의 공식 Desktop/Documents 심볼릭 링크 진입 시 전역 -L 없이 안전하게 해석
    let (eff_fs, eff_remote) =
        security::resolve_bridge_rclone_target(&fs, is_local_bridge, &clean_remote);

    let mut raw = state.rclone.list_dir(&eff_fs, &eff_remote, false).await?;

    // iCloud Drive 루트에서 심볼릭 링크라 rclone이 건너뛴 Desktop/Documents를 안전하게 노출
    let mut injected_linked: HashSet<String> = HashSet::new();
    if is_local_bridge && clean_remote.is_empty() {
        let existing_names: HashSet<String> = raw
            .iter()
            .filter_map(|e| e.get("Name").and_then(|v| v.as_str()).map(str::to_string))
            .collect();
        let root_p = std::path::Path::new(&fs);
        for linked in ["Desktop", "Documents"] {
            if !existing_names.contains(linked)
                && security::resolve_icloud_linked_root(root_p, linked).is_some()
            {
                raw.push(serde_json::json!({
                    "Name": linked,
                    "IsDir": true,
                    "Size": 0
                }));
                injected_linked.insert(linked.to_string());
            }
        }
    }

    raw.sort_by(|a, b| {
        let a_dir = a.get("IsDir").and_then(|v| v.as_bool()).unwrap_or(false);
        let b_dir = b.get("IsDir").and_then(|v| v.as_bool()).unwrap_or(false);
        let a_name = a
            .get("Name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();
        let b_name = b
            .get("Name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_lowercase();
        (!a_dir, a_name).cmp(&(!b_dir, b_name))
    });

    let mut visible = Vec::new();
    let mut local_paths = Vec::new();

    for e in raw {
        let name = e
            .get("Name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let is_hidden = name.starts_with('.');
        if is_hidden && !include_hidden {
            continue;
        }
        if security::validate_single_name(&name).is_err() {
            continue;
        }
        let is_dir = e.get("IsDir").and_then(|v| v.as_bool()).unwrap_or(false);
        let size = e.get("Size").and_then(|v| v.as_i64()).unwrap_or(0).max(0) as u64;
        let mod_time = e
            .get("ModTime")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let rel_path = if clean_remote.is_empty() {
            name.clone()
        } else {
            format!("{clean_remote}/{name}")
        };
        let is_linked_folder = injected_linked.contains(&name);

        let full_local = if !is_dir && is_local_bridge {
            local_root.as_deref().and_then(|root| {
                security::resolve_safe_local_path(root, &rel_path, false)
                    .ok()
                    .map(|p| p.to_string_lossy().to_string())
            })
        } else {
            None
        };
        if let Some(p) = &full_local {
            local_paths.push(p.clone());
        }
        visible.push((
            name,
            rel_path,
            is_dir,
            is_hidden,
            is_linked_folder,
            size,
            mod_time,
            full_local,
        ));
    }

    let local_status_map: HashMap<String, bool> = if is_local_bridge && !local_paths.is_empty() {
        macos_bridge::is_downloaded_batch(&local_paths).await
    } else {
        HashMap::new()
    };

    let entries = visible
        .into_iter()
        .map(
            |(name, rel_path, is_dir, is_hidden, is_linked_folder, size, mod_time, full_local)| {
            // 항목 17: 초보자도 파일이 Mac에 있는지 바로 알 수 있는 상태 용어 + 툴팁
            let (status_kind, status_label, status_tooltip) = if is_dir {
                if is_linked_folder {
                    (
                        "folder".to_string(),
                        "iCloud 연결 폴더".to_string(),
                        "이 Mac의 바탕화면/문서 폴더와 연결된 iCloud 폴더입니다.".to_string(),
                    )
                } else {
                    ("folder".to_string(), "폴더".to_string(), "폴더".to_string())
                }
            } else if let Some(lp) = full_local {
                if *local_status_map.get(&lp).unwrap_or(&false) {
                    (
                        "local".to_string(),
                        "Mac에 있음".to_string(),
                        "Mac SSD에 로컬 사본이 저장된 상태입니다 (Mode B · 클라우드와 동기화).".to_string(),
                    )
                } else {
                    (
                        "cloud".to_string(),
                        "클라우드에만 있음".to_string(),
                        "클라우드 서버에만 저장된 상태입니다 (Mode B · 필요 시 Mac으로 임시 다운로드).".to_string(),
                    )
                }
            } else {
                // UI-3: Mode A 파일은 Mode B의 '클라우드에만 있음'/'Mac에 있음'과 구분되도록 'API로 접근' 표기
                (
                    "api".to_string(),
                    "API로 접근".to_string(),
                    "클라우드 서버에서 API로 직접 접근합니다 (Mode A · Mac 저장 공간 미사용).".to_string(),
                )
            };

            let fix = filename_fix::fix_segment(&name);
            let needs_name_fix = fix.changed;
            let fixed_name = if fix.changed { Some(fix.fixed) } else { None };
            let fix_reason = if fix.changed {
                Some(fix.reasons.join(", "))
            } else {
                None
            };

            DirEntryDto {
                name,
                rel_path,
                is_dir,
                is_hidden,
                is_linked_folder,
                size,
                mod_time,
                status_kind,
                status_label,
                status_tooltip,
                needs_name_fix,
                fixed_name,
                fix_reason,
            }
        },
        )
        .collect();

    Ok(entries)
}

#[tauri::command]
async fn get_disk_free() -> u64 {
    macos_bridge::get_free_disk_bytes(None).await
}

#[tauri::command]
async fn get_adaptive_guard_preview(
    remaining_bytes: Option<u64>,
    remaining_files: Option<usize>,
    disk_multiplier: Option<u64>,
    state: State<'_, AppState>,
) -> Result<AdaptiveDiskGuardPlan, String> {
    let space = macos_bridge::get_disk_space(None).await;
    let ewma = state.transfer.get_ewma_speed().await;
    Ok(transfer::compute_adaptive_plan(
        space.free_bytes,
        space.total_bytes,
        ewma,
        remaining_bytes.unwrap_or(0),
        remaining_files.unwrap_or(0),
        disk_multiplier.unwrap_or(1),
    ))
}

#[tauri::command]
async fn open_in_finder(path: String) -> Result<(), String> {
    // S-02 & S-05: 허용된 로컬 브리지 내부의 실제 디렉터리만 Finder로 열기 허용
    let bridges = macos_bridge::discover_local_bridges()
        .await
        .unwrap_or_default();
    let safe_dir = security::validate_open_finder_target(&path, &bridges)?;
    macos_bridge::open_in_finder(&safe_dir.to_string_lossy()).await
}

#[tauri::command]
async fn open_icloud_settings() -> Result<(), String> {
    macos_bridge::open_icloud_settings().await
}

#[tauri::command]
async fn open_external_url(url: String) -> Result<(), String> {
    // S-03: 허용된 공식 문서 URL 화이트리스트만 열기 허용 + '--'로 플래그 주입 차단
    let allowed = security::validate_external_url(&url)?;
    Command::new("/usr/bin/open")
        .args(["--", allowed])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("브라우저 열기 실패: {e}"))?;
    Ok(())
}

#[tauri::command]
async fn start_transfer(
    req: TransferRequest,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if req.items.is_empty() {
        return Err("전송할 파일 또는 폴더를 먼저 선택해 주세요.".to_string());
    }

    // S-02, S-07, S-10: 출발지/도착지 엔드포인트, 충돌 정책, 경로 순회, 동일 경로 자기 덮어쓰기 검증
    validate_ipc_endpoints(&state.rclone, &[(&req.src, true), (&req.dst, true)]).await?;
    let _ = security::validate_conflict_policy(&req.conflict_policy)?;
    let clean_dst_dir = security::validate_rel_path(&req.dst_dir, true)?;
    if req.dst.is_local_bridge {
        if let Some(root) = req.dst.local_root.as_deref() {
            let _ = security::resolve_safe_local_path(root, &clean_dst_dir, true)?;
        }
    }
    let both_local = req.src.is_local_bridge && req.dst.is_local_bridge;
    for item in &req.items {
        let clean_name = security::validate_single_name(&item.name)?;
        let clean_src_rel = security::validate_rel_path(&item.rel_path, false)?;
        if req.src.is_local_bridge {
            if let Some(root) = req.src.local_root.as_deref() {
                let _ = security::resolve_safe_local_path(root, &clean_src_rel, false)?;
            }
        }
        // BUG-1: 동일 드라이브에서 폴더를 자기 자신 또는 자신의 하위 폴더로 복사/이동하는 재귀·유실 차단
        if item.is_dir
            && security::is_same_or_descendant_dir(
                &req.src.fs,
                &clean_src_rel,
                &req.dst.fs,
                &clean_dst_dir,
                both_local,
            )
        {
            return Err(
                "폴더를 자기 자신 또는 자신의 하위 폴더로 전송할 수 없습니다. 다른 폴더나 다른 드라이브를 선택해 주세요."
                    .to_string(),
            );
        }
        let target_name = if req.guard.fix_korean_filenames {
            filename_fix::fix_segment(&clean_name).fixed
        } else {
            clean_name.clone()
        };
        let candidate_dst = if clean_dst_dir.is_empty() {
            target_name
        } else {
            format!("{clean_dst_dir}/{target_name}")
        };
        let raw_candidate_dst = if clean_dst_dir.is_empty() {
            clean_name
        } else {
            format!("{clean_dst_dir}/{clean_name}")
        };
        // BUG-2: APFS NFD↔NFC·대소문자 미구분·inode 동일 파일 자기 덮어쓰기/자기 삭제 차단
        if req.conflict_policy != "rename" {
            let same_logical = security::is_same_destination_ex(
                &req.src.fs,
                &clean_src_rel,
                &req.dst.fs,
                &candidate_dst,
                both_local,
            ) || security::is_same_destination_ex(
                &req.src.fs,
                &clean_src_rel,
                &req.dst.fs,
                &raw_candidate_dst,
                both_local,
            );
            let same_inode = if both_local {
                match (req.src.local_root.as_deref(), req.dst.local_root.as_deref()) {
                    (Some(sr), Some(dr)) => {
                        match (
                            security::resolve_safe_local_path(sr, &clean_src_rel, false),
                            security::resolve_safe_local_path(dr, &candidate_dst, false),
                        ) {
                            (Ok(sp), Ok(dp)) => security::is_same_local_file(&sp, &dp),
                            _ => false,
                        }
                    }
                    _ => false,
                }
            } else {
                false
            };
            if same_logical || same_inode {
                return Err(
                    "출발지와 도착지 경로가 동일합니다. 다른 폴더나 다른 드라이브를 선택해 주세요."
                        .to_string(),
                );
            }
        }
    }

    if state
        .transfer
        .running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("이미 다른 전송 작업이 진행 중입니다.".to_string());
    }

    let rclone = state.rclone.clone();
    let ctrl = state.transfer.clone();
    tokio::spawn(async move {
        transfer::execute_transfer(app, rclone, ctrl, req).await;
    });
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
struct ConflictDetail {
    name: String,
    is_dir: bool,
    existing_is_dir: bool,
    overlapping_files: usize,
    src_size: u64,
    src_mod_time: String,
    dst_size: u64,
    dst_mod_time: String,
}

#[derive(Debug, Clone, Serialize)]
struct PreflightItemPreview {
    name: String,
    fixed_name: Option<String>,
    fix_reason: Option<String>,
    is_dir: bool,
    size: u64,
    dir_file_count: Option<usize>,
    dir_total_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
struct TransferPreflightResult {
    conflicts: Vec<String>,
    conflict_details: Vec<ConflictDetail>,
    item_previews: Vec<PreflightItemPreview>,
    third_party_evict_notice: bool,
    third_party_dst_evict_notice: bool,
    icloud_bridge_notice: bool,
    icloud_src_notice: bool,
    icloud_dst_notice: bool,
    total_items: usize,
    total_files_estimate: usize,
    total_bytes_estimate: u64,
    has_dirs: bool,
    dir_scan_complete: bool,
}

#[derive(Debug, Clone, Serialize)]
struct CancelCleanupResult {
    deleted: usize,
    remaining: Vec<String>,
    removed_dirs: Vec<String>,
}

#[tauri::command]
async fn check_transfer_conflicts(
    src: CloudEndpoint,
    dst: CloudEndpoint,
    items: Vec<TransferItem>,
    dst_dir: String,
    fix_korean_filenames: bool,
    state: State<'_, AppState>,
) -> Result<TransferPreflightResult, String> {
    validate_ipc_endpoints(&state.rclone, &[(&src, true), (&dst, true)]).await?;
    let clean_dst_dir = security::validate_rel_path(&dst_dir, true)?;
    // S-08: 사전 충돌 점검 시에도 로컬 브리지 심볼릭 링크 탈출 차단
    if dst.is_local_bridge {
        if let Some(root) = dst.local_root.as_deref() {
            let _ = security::resolve_safe_local_path(root, &clean_dst_dir, true)?;
        }
    }
    let (eff_dst_fs, eff_dst_dir) =
        security::resolve_bridge_rclone_target(&dst.fs, dst.is_local_bridge, &clean_dst_dir);

    // BUG-1: 확인 창을 열기 전에 자기 자신/하위 폴더 전송을 즉시 안내
    // R5-BUG-1 (C-1): 로컬 브리지(APFS)뿐 아니라 OneDrive/iCloud Mode A도 대소문자 미구분으로 일관 처리
    let same_ci = transfer::is_case_insensitive_endpoint(&src)
        && transfer::is_case_insensitive_endpoint(&dst);
    let dst_ci = transfer::is_case_insensitive_endpoint(&dst);
    for item in &items {
        if item.is_dir {
            if let Ok(clean_rel) = security::validate_rel_path(&item.rel_path, false) {
                if security::is_same_or_descendant_dir(
                    &src.fs,
                    &clean_rel,
                    &dst.fs,
                    &clean_dst_dir,
                    same_ci,
                ) {
                    return Err(
                        "폴더를 자기 자신 또는 자신의 하위 폴더로 전송할 수 없습니다. 다른 폴더나 다른 드라이브를 선택해 주세요."
                            .to_string(),
                    );
                }
            }
        }
    }

    let existing_entries = state
        .rclone
        .list_dir(&eff_dst_fs, &eff_dst_dir, false)
        .await
        .unwrap_or_default();

    // R3-BUG-5 & R5-BUG-1: APFS 로컬 브리지 + OneDrive/iCloud Mode A 모두 NFC + 대소문자 미구분 키로 충돌 감지
    let make_conflict_key = |s: &str| -> String {
        let base = if fix_korean_filenames {
            filename_fix::fix_segment(s).fixed
        } else {
            s.to_string()
        };
        let nfc: String = base.nfc().collect();
        if dst_ci {
            nfc.to_lowercase()
        } else {
            nfc
        }
    };
    let make_sub_key = |sub: &str| -> String {
        let base = if fix_korean_filenames {
            filename_fix::fix_rel_path(sub).fixed
        } else {
            sub.to_string()
        };
        let nfc: String = base.nfc().collect();
        if dst_ci {
            nfc.to_lowercase()
        } else {
            nfc
        }
    };

    // 도착 폴더 내 기존 항목 이름 → (원래 이름, is_dir, size, mod_time) 매핑
    let mut existing_by_fixed: HashMap<String, (String, bool, u64, String)> = HashMap::new();
    let mut existing_by_raw: HashMap<String, (bool, u64, String)> = HashMap::new();
    for e in &existing_entries {
        if let Some(name) = e.get("Name").and_then(|v| v.as_str()) {
            let is_dir = e.get("IsDir").and_then(|v| v.as_bool()).unwrap_or(false);
            let sz = e.get("Size").and_then(|v| v.as_i64()).unwrap_or(0).max(0) as u64;
            let mt = e
                .get("ModTime")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            existing_by_raw.insert(name.to_string(), (is_dir, sz, mt.clone()));
            let key = make_conflict_key(name);
            existing_by_fixed.insert(key, (name.to_string(), is_dir, sz, mt));
        }
    }

    let mut conflicts = Vec::new();
    let mut conflict_details = Vec::new();
    let mut item_previews = Vec::new();
    let mut has_dirs = false;
    let mut dir_scan_complete = true;
    let mut scanned_dirs = 0_usize;
    let mut total_files_estimate = 0_usize;
    let mut total_bytes_estimate = 0_u64;
    // R5-BUG-10 (M-4): 동일 전송 내 대소문자/한글 보정 중복 분리(_fixed1 등) 결과도 사전 충돌 검사에 반영
    let mut preflight_used_file_keys: HashSet<String> = HashSet::new();

    for item in &items {
        let fix = if fix_korean_filenames {
            filename_fix::fix_segment(&item.name)
        } else {
            filename_fix::NameFixResult {
                fixed: item.name.clone(),
                changed: false,
                reasons: Vec::new(),
            }
        };
        let target_name = if !item.is_dir {
            filename_fix::deduplicate_dst_path_ex(&fix.fixed, &mut preflight_used_file_keys, dst_ci)
        } else {
            fix.fixed.clone()
        };
        let target_fixed_key = make_conflict_key(&target_name);

        let matched_existing = existing_by_raw
            .get(&target_name)
            .map(|(is_d, sz, mt)| (target_name.clone(), *is_d, *sz, mt.clone()))
            .or_else(|| existing_by_fixed.get(&target_fixed_key).cloned());

        let mut dir_file_count: Option<usize> = None;
        let mut dir_total_bytes: Option<u64> = None;
        let mut src_sub_fixed_files: HashSet<String> = HashSet::new();

        if item.is_dir {
            has_dirs = true;
            if scanned_dirs < 5 {
                scanned_dirs += 1;
                if let Ok(clean_rel) = security::validate_rel_path(&item.rel_path, false) {
                    if src.is_local_bridge {
                        if let Some(root) = src.local_root.as_deref() {
                            if security::resolve_safe_local_path(root, &clean_rel, false).is_err() {
                                dir_scan_complete = false;
                                continue;
                            }
                        }
                    }
                    let (eff_src_fs, eff_src_rel) = security::resolve_bridge_rclone_target(
                        &src.fs,
                        src.is_local_bridge,
                        &clean_rel,
                    );
                    if let Ok(src_entries) =
                        state.rclone.list_dir(&eff_src_fs, &eff_src_rel, true).await
                    {
                        let mut f_cnt = 0_usize;
                        let mut f_bytes = 0_u64;
                        let base = eff_src_rel.as_str();
                        for e in &src_entries {
                            if e.get("IsDir").and_then(|v| v.as_bool()).unwrap_or(false) {
                                continue;
                            }
                            if let Some(p) = e.get("Path").and_then(|v| v.as_str()) {
                                let trimmed = p.trim_matches('/');
                                let sub = if !base.is_empty() {
                                    trimmed.strip_prefix(&format!("{base}/")).unwrap_or(trimmed)
                                } else {
                                    trimmed
                                };
                                // R2-BUG-4: macOS 로컬 브리지 폴더 내부의 .DS_Store 메타 파일은 전송 대상·파일 수 집계에서 제외
                                if src.is_local_bridge
                                    && std::path::Path::new(sub)
                                        .file_name()
                                        .and_then(|s| s.to_str())
                                        == Some(".DS_Store")
                                {
                                    continue;
                                }
                                let key = make_sub_key(sub);
                                src_sub_fixed_files.insert(key);
                            }
                            f_cnt += 1;
                            let sz = e.get("Size").and_then(|v| v.as_i64()).unwrap_or(0).max(0) as u64;
                            f_bytes = f_bytes.saturating_add(sz);
                        }
                        dir_file_count = Some(f_cnt);
                        dir_total_bytes = Some(f_bytes);
                        total_files_estimate += f_cnt;
                        total_bytes_estimate = total_bytes_estimate.saturating_add(f_bytes);
                    } else {
                        dir_scan_complete = false;
                    }
                }
            } else {
                dir_scan_complete = false;
            }
        } else {
            total_files_estimate += 1;
            total_bytes_estimate = total_bytes_estimate.saturating_add(item.size);
        }

        if let Some((existing_name, existing_is_dir, existing_size, existing_mod_time)) =
            matched_existing
        {
            let mut overlapping_files = 0_usize;
            // BE-3: 출발지·도착지 모두 폴더일 때 내부 겹치는 파일 수를 계산
            if item.is_dir && existing_is_dir && !src_sub_fixed_files.is_empty() {
                let dst_sub_rel = if clean_dst_dir.is_empty() {
                    existing_name.clone()
                } else {
                    format!("{clean_dst_dir}/{existing_name}")
                };
                let (d_fs, d_dir) = security::resolve_bridge_rclone_target(
                    &dst.fs,
                    dst.is_local_bridge,
                    &dst_sub_rel,
                );
                if let Ok(dst_entries) = state.rclone.list_dir(&d_fs, &d_dir, true).await {
                    let d_base = d_dir.as_str();
                    for e in &dst_entries {
                        if e.get("IsDir").and_then(|v| v.as_bool()).unwrap_or(false) {
                            continue;
                        }
                        if let Some(p) = e.get("Path").and_then(|v| v.as_str()) {
                            let trimmed = p.trim_matches('/');
                            let sub = if !d_base.is_empty() {
                                trimmed.strip_prefix(&format!("{d_base}/")).unwrap_or(trimmed)
                            } else {
                                trimmed
                            };
                            let key = make_sub_key(sub);
                            if src_sub_fixed_files.contains(&key) {
                                overlapping_files += 1;
                            }
                        }
                    }
                }
            }
            conflicts.push(target_name.clone());
            conflict_details.push(ConflictDetail {
                name: target_name,
                is_dir: item.is_dir,
                existing_is_dir,
                overlapping_files,
                src_size: item.size,
                src_mod_time: item.mod_time.clone().unwrap_or_default(),
                dst_size: existing_size,
                dst_mod_time: existing_mod_time,
            });
        }

        item_previews.push(PreflightItemPreview {
            name: item.name.clone(),
            fixed_name: if fix.changed { Some(fix.fixed) } else { None },
            fix_reason: if fix.changed {
                Some(fix.reasons.join(", "))
            } else {
                None
            },
            is_dir: item.is_dir,
            size: item.size,
            dir_file_count,
            dir_total_bytes,
        });
    }

    let third_party_dst_evict_notice =
        dst.is_local_bridge && (dst.provider == "onedrive" || dst.provider == "gdrive");
    let third_party_evict_notice = third_party_dst_evict_notice
        || (src.is_local_bridge && (src.provider == "onedrive" || src.provider == "gdrive"));
    // UI-7: 출발지/도착지 방향에 맞게 iCloud 안내를 분리 (iCloud → Google 복사 시 도착 업로드 안내 오표기 방지)
    let icloud_src_notice = src.is_local_bridge && src.provider == "icloud";
    let icloud_dst_notice = dst.is_local_bridge && dst.provider == "icloud";
    let icloud_bridge_notice = icloud_src_notice || icloud_dst_notice;

    Ok(TransferPreflightResult {
        conflicts,
        conflict_details,
        item_previews,
        third_party_evict_notice,
        third_party_dst_evict_notice,
        icloud_bridge_notice,
        icloud_src_notice,
        icloud_dst_notice,
        total_items: items.len(),
        total_files_estimate,
        total_bytes_estimate,
        has_dirs,
        dir_scan_complete,
    })
}

#[tauri::command]
async fn cleanup_cancelled_dst_files(
    dst: CloudEndpoint,
    rel_paths: Vec<String>,
    state: State<'_, AppState>,
) -> Result<CancelCleanupResult, String> {
    validate_ipc_endpoints(&state.rclone, &[(&dst, true)]).await?;
    // S-09 & P0-1: 백엔드가 직전 취소 전송에서 실제로 새로 만든 파일과 새 폴더만 1회 승인
    // (기존 dest, 상위 폴더, 형제 src 폴더는 절대 삭제 대상에 포함되지 않음)
    let (authorized_files, authorized_created_dirs) = state
        .transfer
        .authorize_cancelled_cleanup(&dst.fs, &rel_paths)
        .await?;

    let mut deleted = 0_usize;
    let mut clean_paths: Vec<String> = Vec::new();
    for clean in &authorized_files {
        if dst.is_local_bridge && (clean == "Desktop" || clean == "Documents") {
            continue;
        }
        // S-08: 로컬 브리지 심볼릭 링크 탈출 차단
        if dst.is_local_bridge {
            if let Some(root) = dst.local_root.as_deref() {
                let _ = security::resolve_safe_local_path(root, clean, false)?;
            }
        }
        let (eff_fs, eff_rel) =
            security::resolve_bridge_rclone_target(&dst.fs, dst.is_local_bridge, clean);
        // 사용자가 명시적으로 취소된 도착지 파일 삭제를 요청한 경우이므로 Evict가 아니라 파일 삭제 API 호출
        if state.rclone.delete_file(&eff_fs, &eff_rel).await.is_ok() {
            deleted += 1;
        }
        clean_paths.push(clean.clone());
    }

    // BE-5: File Provider 동기화 지연으로 잔여 파일이 잠시 남아 있을 수 있으므로 재조회 후 1회 재시도
    let mut remaining: Vec<String> = Vec::new();
    for clean in &clean_paths {
        let (eff_fs, eff_rel) =
            security::resolve_bridge_rclone_target(&dst.fs, dst.is_local_bridge, clean);
        let still_exists = state
            .rclone
            .stat_any(&eff_fs, &eff_rel)
            .await
            .ok()
            .flatten()
            .is_some();
        if still_exists {
            tokio::time::sleep(Duration::from_millis(600)).await;
            let _ = state.rclone.delete_file(&eff_fs, &eff_rel).await;
            let exists_after_retry = state
                .rclone
                .stat_any(&eff_fs, &eff_rel)
                .await
                .ok()
                .flatten()
                .is_some();
            if exists_after_retry {
                remaining.push(clean.clone());
            } else {
                deleted += 1;
            }
        }
    }

    // P0-1 & BE-5: 잔여 파일이 모두 지워진 경우에만, 이번 취소 전송이 '새로 만든 폴더' 중 실제로 비어 있는 폴더만 정확히 정리
    // (상위 경로로 거슬러 올라가지 않으므로 기존 dest, 루트, 형제 src 폴더는 절대 건드리지 않음)
    let mut removed_dirs: Vec<String> = Vec::new();
    if remaining.is_empty() {
        for d in &authorized_created_dirs {
            if dst.is_local_bridge && (d == "Desktop" || d == "Documents") {
                continue;
            }
            if dst.is_local_bridge {
                if let Some(root) = dst.local_root.as_deref() {
                    if security::resolve_safe_local_path(root, d, false).is_err() {
                        continue;
                    }
                }
            }
            let (eff_fs, eff_dir) =
                security::resolve_bridge_rclone_target(&dst.fs, dst.is_local_bridge, d);
            if eff_dir.is_empty() {
                continue;
            }
            // 하위 항목이 0개일 때만 안전하게 제거 (R3-BUG-8: 로컬 브리지 File Provider 삭제 전파 지연 시 1회 재시도)
            if let Ok(entries) = state.rclone.list_dir(&eff_fs, &eff_dir, false).await {
                if entries.is_empty() {
                    if state.rclone.rmdirs(&eff_fs, &eff_dir, false).await.is_ok() {
                        removed_dirs.push(d.clone());
                    } else if dst.is_local_bridge {
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        if let Ok(re_entries) = state.rclone.list_dir(&eff_fs, &eff_dir, false).await {
                            if re_entries.is_empty()
                                && state.rclone.rmdirs(&eff_fs, &eff_dir, false).await.is_ok()
                            {
                                removed_dirs.push(d.clone());
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(CancelCleanupResult {
        deleted,
        remaining,
        removed_dirs,
    })
}

#[tauri::command]
async fn cancel_transfer(state: State<'_, AppState>) -> Result<(), String> {
    state.transfer.cancel(&state.rclone).await;
    Ok(())
}

#[tauri::command]
async fn wizard_get_status(state: State<'_, AppState>) -> Result<WizardStatus, String> {
    setup::get_status(&state.rclone).await
}

#[tauri::command]
async fn wizard_connect_gdrive(
    client_id: Option<String>,
    client_secret: Option<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let cid = security::validate_wizard_input(
        client_id.unwrap_or_default().trim(),
        "Client ID",
        true,
    )?;
    let csec = security::validate_wizard_input(
        client_secret.unwrap_or_default().trim(),
        "Client Secret",
        false,
    )?;
    if cid.is_empty() != csec.is_empty() {
        return Err("개인 Client ID와 Client Secret은 둘 다 입력하거나 둘 다 비워 주세요.".to_string());
    }

    // S-06: 마법사 동시 실행 잠금
    state.wizard.try_acquire()?;

    let args: Vec<String> = if !cid.is_empty() {
        // S-01: client_secret이 ps 인자에 노출되지 않도록 JSON-RPC로 선저장 후 OAuth만 갱신
        if let Err(e) = setup::prepare_gdrive_credentials(&state.rclone, &cid, &csec).await {
            state.wizard.release();
            return Err(e);
        }
        vec![
            "config".into(),
            "update".into(),
            "gdrive".into(),
            "config_is_local=true".into(),
        ]
    } else {
        vec![
            "config".into(),
            "create".into(),
            "gdrive".into(),
            "drive".into(),
            "scope=drive".into(),
            "team_drive=".into(),
            "config_is_local=true".into(),
            // rclone v1.76+ 공용 client_id 프롬프트 기본값이 false이므로 명시적으로 true 전달
            "config_shared_client_id=true".into(),
        ]
    };

    let rclone = state.rclone.clone();
    let ctrl = state.wizard.clone();
    tokio::spawn(async move {
        setup::run_oauth_command(
            app,
            rclone,
            ctrl,
            args,
            "Google Drive (Mode A) OAuth 연결".to_string(),
        )
        .await;
    });
    Ok(())
}

#[tauri::command]
async fn wizard_connect_onedrive(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.wizard.try_acquire()?;
    let args = vec![
        "config".into(),
        "create".into(),
        "onedrive".into(),
        "onedrive".into(),
        "config_is_local=true".into(),
    ];
    let rclone = state.rclone.clone();
    let ctrl = state.wizard.clone();
    tokio::spawn(async move {
        setup::run_oauth_command(
            app,
            rclone,
            ctrl,
            args,
            "OneDrive 개인 계정 (Mode A) OAuth 연결".to_string(),
        )
        .await;
    });
    Ok(())
}

#[tauri::command]
async fn wizard_icloud_step(
    apple_id: Option<String>,
    password: Option<String>,
    continue_state: Option<String>,
    continue_result: Option<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<ICloudStepResponse, String> {
    state.wizard.try_acquire()?;
    let res = setup::run_icloud_step(
        &app,
        &state.rclone,
        apple_id,
        password,
        continue_state,
        continue_result,
    )
    .await;
    state.wizard.release();
    res
}

#[tauri::command]
async fn wizard_test_all(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.wizard.try_acquire()?;
    let rclone = state.rclone.clone();
    let ctrl = state.wizard.clone();
    tokio::spawn(async move {
        setup::run_test_all(app, rclone, ctrl).await;
    });
    Ok(())
}

#[tauri::command]
async fn calculate_selection_size(
    ep: CloudEndpoint,
    items: Vec<TransferItem>,
    state: State<'_, AppState>,
) -> Result<SelectionSizeResult, String> {
    validate_ipc_endpoints(&state.rclone, &[(&ep, true)]).await?;

    let mut total_bytes: u64 = 0;
    let mut file_count: usize = 0;
    let mut dir_count: usize = 0;

    for item in items {
        let clean_rel = security::validate_rel_path(&item.rel_path, false)?;
        // S-08: 용량 계산 재귀 스캔에서도 로컬 브리지 심볼릭 링크 탈출 차단
        if ep.is_local_bridge {
            if let Some(root) = ep.local_root.as_deref() {
                let _ = security::resolve_safe_local_path(root, &clean_rel, false)?;
            }
        }
        if !item.is_dir {
            total_bytes = total_bytes.saturating_add(item.size);
            file_count += 1;
        } else {
            dir_count += 1;
            let (eff_fs, eff_rel) =
                security::resolve_bridge_rclone_target(&ep.fs, ep.is_local_bridge, &clean_rel);
            let entries = state.rclone.list_dir(&eff_fs, &eff_rel, true).await?;
            for e in entries {
                if !e.get("IsDir").and_then(|v| v.as_bool()).unwrap_or(false) {
                    if ep.is_local_bridge
                        && e.get("Path")
                            .and_then(|v| v.as_str())
                            .and_then(|p| std::path::Path::new(p).file_name())
                            .and_then(|s| s.to_str())
                            == Some(".DS_Store")
                    {
                        continue;
                    }
                    let sz = e.get("Size").and_then(|v| v.as_i64()).unwrap_or(0).max(0) as u64;
                    total_bytes = total_bytes.saturating_add(sz);
                    file_count += 1;
                }
            }
        }
    }

    Ok(SelectionSizeResult {
        total_bytes,
        file_count,
        dir_count,
    })
}

#[tauri::command]
async fn create_folder(
    ep: CloudEndpoint,
    parent_dir: String,
    name: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    validate_ipc_endpoints(&state.rclone, &[(&ep, true)]).await?;
    let clean_parent = security::validate_rel_path(&parent_dir, true)?;
    let clean_name = security::validate_single_name(name.trim())?;
    let rel = if clean_parent.is_empty() {
        clean_name
    } else {
        format!("{clean_parent}/{clean_name}")
    };
    if ep.is_local_bridge {
        if let Some(root) = ep.local_root.as_deref() {
            let _ = security::resolve_safe_local_path(root, &rel, false)?;
        }
    }
    let (eff_fs, eff_rel) = security::resolve_bridge_rclone_target(&ep.fs, ep.is_local_bridge, &rel);
    if state
        .rclone
        .stat_any(&eff_fs, &eff_rel)
        .await
        .ok()
        .flatten()
        .is_some()
    {
        return Err("같은 이름의 파일 또는 폴더가 이미 존재합니다.".to_string());
    }
    state.rclone.mkdir(&eff_fs, &eff_rel).await
}

#[tauri::command]
async fn wizard_test_write(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.wizard.try_acquire()?;
    let rclone = state.rclone.clone();
    let ctrl = state.wizard.clone();
    tokio::spawn(async move {
        setup::run_write_test(app, rclone, ctrl).await;
    });
    Ok(())
}

#[tauri::command]
async fn wizard_cancel(state: State<'_, AppState>) -> Result<(), String> {
    state.wizard.cancel().await;
    Ok(())
}

pub fn run() {
    let open_setup_on_start = std::env::args().any(|a| a == "--setup");

    let rclone = match RcloneClient::new() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("초기화 실패: {e}");
            std::process::exit(1);
        }
    };

    // 앱 시작 전에 rclone rcd 데몬 기동
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime 생성 실패");
    if let Err(e) = rt.block_on(rclone.start()) {
        eprintln!("초기화 실패: {e}");
        std::process::exit(1);
    }
    drop(rt);

    let rclone_for_exit = rclone.clone();
    let transfer_ctrl = TransferController::new();
    let wizard_ctrl = WizardController::new();

    let app = tauri::Builder::default()
        .manage(AppState {
            rclone: rclone.clone(),
            transfer: transfer_ctrl.clone(),
            wizard: wizard_ctrl,
            open_setup_on_start,
        })
        .setup(move |app| {
            let handle = app.handle().clone();
            let rclone_bg = rclone.clone();
            let rclone_sig = rclone.clone();
            let transfer_bg = transfer_ctrl.clone();

            // S-01: SIGTERM/SIGINT 수신 시 rclone rcd를 정상 종료해 고아 데몬 잔존 방지
            tauri::async_runtime::spawn(async move {
                use tokio::signal::unix::{signal, SignalKind};
                let mut sigterm = match signal(SignalKind::terminate()) {
                    Ok(s) => s,
                    Err(_) => return,
                };
                let mut sigint = match signal(SignalKind::interrupt()) {
                    Ok(s) => s,
                    Err(_) => return,
                };
                tokio::select! {
                    _ = sigterm.recv() => {},
                    _ = sigint.recv() => {},
                }
                rclone_sig.shutdown().await;
                std::process::exit(0);
            });

            tauri::async_runtime::spawn(async move {
                let mut tick: u64 = 0;
                // B1: 그룹 누적 평균 speed 대신 최근 구간 bytes 증가량으로 실제 현재 속도를 계산
                let mut prev_total_bytes: Option<u64> = None;
                let mut prev_sample_at: Option<std::time::Instant> = None;
                loop {
                    tokio::time::sleep(Duration::from_millis(900)).await;
                    tick = tick.wrapping_add(1);
                    let is_transferring = transfer_bg.running.load(Ordering::Relaxed);
                    let mut active_copy = false;
                    let mut speed = 0_u64;
                    let mut current_name = String::new();
                    let mut percentage = 0_u64;
                    let mut file_bytes = 0_u64;
                    let mut file_size = 0_u64;

                    if is_transferring {
                        if let Ok(st) = rclone_bg.stats().await {
                            let now = std::time::Instant::now();
                            let total_bytes = st.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
                            let interval_speed = match (prev_total_bytes, prev_sample_at) {
                                (Some(pb), Some(pt)) if total_bytes >= pb => {
                                    let dt = now.duration_since(pt).as_secs_f64();
                                    if dt >= 0.2 {
                                        ((total_bytes - pb) as f64 / dt).round().max(0.0) as u64
                                    } else {
                                        0
                                    }
                                }
                                _ => 0,
                            };
                            prev_total_bytes = Some(total_bytes);
                            prev_sample_at = Some(now);

                            let active_list = st.get("transferring").and_then(|v| v.as_array());
                            let has_active_copy = active_list.map(|a| !a.is_empty()).unwrap_or(false);
                            if let Some(first) = active_list.and_then(|arr| arr.first()) {
                                active_copy = true;
                                file_bytes = first.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
                                file_size = first.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                                // B1: rclone percentage만 믿지 않고 size > 0이면 bytes/size로 정확한 백분율 산출
                                percentage = if file_size > 0 {
                                    ((file_bytes as f64 / file_size as f64) * 100.0)
                                        .round()
                                        .clamp(0.0, 100.0) as u64
                                } else {
                                    first
                                        .get("percentage")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(0)
                                        .min(100)
                                };
                                let item_speed = first
                                    .get("speed")
                                    .and_then(|v| v.as_f64())
                                    .unwrap_or(0.0)
                                    .max(0.0) as u64;
                                // B1: 최근 구간 증가 속도를 최우선 사용하고, 0일 때만 현재 파일의 개별 속도 폴백 (그룹 누적 평균 speed 배제)
                                speed = if interval_speed > 0 {
                                    interval_speed
                                } else {
                                    item_speed
                                };
                                let raw_name = first
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                current_name = std::path::Path::new(raw_name)
                                    .file_name()
                                    .map(|s| s.to_string_lossy().to_string())
                                    .unwrap_or_else(|| raw_name.to_string());
                            }
                            // P12: Disk Guard EWMA 학습은 실제 복사 중 + 취소 아님 + 충분한 구간 속도(>= 4 MB/s)일 때만 반영
                            if has_active_copy
                                && !transfer_bg.cancel_flag.load(Ordering::Relaxed)
                                && interval_speed >= 4 * 1024 * 1024
                            {
                                let _ = transfer_bg.record_throughput(interval_speed, 1.0).await;
                            }
                        }
                    } else {
                        prev_total_bytes = None;
                        prev_sample_at = None;
                    }

                    // 디스크 여유 용량은 전송 중 매 틱, 유휴 중 4틱마다 갱신
                    if is_transferring || tick % 4 == 1 {
                        let free_bytes = macos_bridge::get_free_disk_bytes(None).await;
                        let _ = handle.emit(
                            "live-stats",
                            LiveStatsEvent {
                                free_bytes,
                                transferring: is_transferring,
                                active_copy,
                                speed,
                                current_name,
                                percentage,
                                file_bytes,
                                file_size,
                            },
                        );
                    }
                }
            });

            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_initial_state,
            get_endpoints,
            list_directory,
            get_disk_free,
            get_adaptive_guard_preview,
            calculate_selection_size,
            create_folder,
            open_in_finder,
            open_icloud_settings,
            open_external_url,
            start_transfer,
            check_transfer_conflicts,
            cleanup_cancelled_dst_files,
            cancel_transfer,
            wizard_get_status,
            wizard_connect_gdrive,
            wizard_connect_onedrive,
            wizard_icloud_step,
            wizard_test_all,
            wizard_test_write,
            wizard_cancel,
        ])
        .build(tauri::generate_context!())
        .expect("CloudBridge Mac Tauri 앱 초기화 실패");

    app.run(move |_app_handle, event| {
        if let RunEvent::Exit = event {
            tauri::async_runtime::block_on(async {
                rclone_for_exit.shutdown().await;
            });
        }
    });
}
