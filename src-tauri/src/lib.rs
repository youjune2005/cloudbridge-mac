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
    speed: u64,
    current_name: String,
    percentage: u64,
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
                endpoints.push(CloudEndpoint {
                    key: format!("{prov}:bridge:{}", b.name),
                    provider: prov.to_string(),
                    label: short_label,
                    detail_name: Some(b.name.clone()),
                    fs: b.root.clone(),
                    is_local_bridge: true,
                    local_root: Some(b.root.clone()),
                    api_fallback_fs: if has_api {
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
    // S-02: IPC로 전달된 엔드포인트 및 상대 경로 검증
    let clean_remote = security::validate_rel_path(&remote, true)?;
    let registered_remotes: HashSet<String> = state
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
    security::validate_endpoint(&req_ep, &registered_remotes, &bridges, false)?;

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
        visible.push((name, rel_path, is_dir, is_hidden, is_linked_folder, size, full_local));
    }

    let local_status_map: HashMap<String, bool> = if is_local_bridge && !local_paths.is_empty() {
        macos_bridge::is_downloaded_batch(&local_paths).await
    } else {
        HashMap::new()
    };

    let entries = visible
        .into_iter()
        .map(|(name, rel_path, is_dir, is_hidden, is_linked_folder, size, full_local)| {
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
                (
                    "api".to_string(),
                    "클라우드에만 있음".to_string(),
                    "클라우드 서버에만 저장된 상태입니다 (Mode A API 직접 접근 · Mac 저장 공간 미사용).".to_string(),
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
                status_kind,
                status_label,
                status_tooltip,
                needs_name_fix,
                fixed_name,
                fix_reason,
            }
        })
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

    // S-02 & S-07: 출발지/도착지 엔드포인트, 경로 순회, 동일 경로 자기 덮어쓰기 검증
    let registered_remotes: HashSet<String> = state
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
    security::validate_endpoint(&req.src, &registered_remotes, &bridges, true)?;
    security::validate_endpoint(&req.dst, &registered_remotes, &bridges, true)?;
    let clean_dst_dir = security::validate_rel_path(&req.dst_dir, true)?;
    for item in &req.items {
        security::validate_single_name(&item.name)?;
        let clean_src_rel = security::validate_rel_path(&item.rel_path, false)?;
        let candidate_dst = if clean_dst_dir.is_empty() {
            item.name.clone()
        } else {
            format!("{clean_dst_dir}/{}", item.name)
        };
        if security::is_same_destination(&req.src.fs, &clean_src_rel, &req.dst.fs, &candidate_dst) {
            return Err("출발지와 도착지 경로가 동일합니다. 다른 폴더나 다른 드라이브를 선택해 주세요.".to_string());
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
struct TransferPreflightResult {
    conflicts: Vec<String>,
    third_party_evict_notice: bool,
    total_items: usize,
    has_dirs: bool,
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
    let registered_remotes: HashSet<String> = state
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
    security::validate_endpoint(&src, &registered_remotes, &bridges, true)?;
    security::validate_endpoint(&dst, &registered_remotes, &bridges, true)?;
    let clean_dst_dir = security::validate_rel_path(&dst_dir, true)?;

    let existing_entries = state
        .rclone
        .list_dir(&dst.fs, &clean_dst_dir, false)
        .await
        .unwrap_or_default();
    let existing_names: HashSet<String> = existing_entries
        .iter()
        .filter_map(|e| e.get("Name").and_then(|v| v.as_str()))
        .map(|s| filename_fix::fix_segment(s).fixed)
        .collect();
    let existing_raw: HashSet<String> = existing_entries
        .iter()
        .filter_map(|e| e.get("Name").and_then(|v| v.as_str()).map(str::to_string))
        .collect();

    let mut conflicts = Vec::new();
    let mut has_dirs = false;
    for item in &items {
        if item.is_dir {
            has_dirs = true;
        }
        let target_name = if fix_korean_filenames {
            filename_fix::fix_segment(&item.name).fixed
        } else {
            item.name.clone()
        };
        if existing_raw.contains(&target_name)
            || existing_names.contains(&filename_fix::fix_segment(&target_name).fixed)
        {
            conflicts.push(target_name);
        }
    }

    let third_party_evict_notice = (src.is_local_bridge
        && (src.provider == "onedrive" || src.provider == "gdrive"))
        || (dst.is_local_bridge && (dst.provider == "onedrive" || dst.provider == "gdrive"));

    Ok(TransferPreflightResult {
        conflicts,
        third_party_evict_notice,
        total_items: items.len(),
        has_dirs,
    })
}

#[tauri::command]
async fn cleanup_cancelled_dst_files(
    dst: CloudEndpoint,
    rel_paths: Vec<String>,
    state: State<'_, AppState>,
) -> Result<usize, String> {
    let registered_remotes: HashSet<String> = state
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
    security::validate_endpoint(&dst, &registered_remotes, &bridges, true)?;

    let mut deleted = 0_usize;
    let mut parent_dirs: HashSet<String> = HashSet::new();
    for raw in &rel_paths {
        let clean = security::validate_rel_path(raw, false)?;
        if let Some((parent, _)) = clean.rsplit_once('/') {
            parent_dirs.insert(parent.to_string());
        }
        // 사용자가 명시적으로 취소된 도착지 파일 삭제를 요청한 경우이므로 Evict가 아니라 파일 삭제 API 호출
        if state.rclone.delete_file(&dst.fs, &clean).await.is_ok() {
            deleted += 1;
        }
    }
    // 새로 생긴 빈 상위 폴더만 정리 (기존 파일이 있는 폴더는 rmdirs가 건드리지 않음)
    let mut dirs_sorted: Vec<String> = parent_dirs.into_iter().collect();
    dirs_sorted.sort_by(|a, b| b.len().cmp(&a.len()));
    for d in dirs_sorted {
        let _ = state.rclone.rmdirs(&dst.fs, &d, false).await;
    }
    Ok(deleted)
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
    let registered_remotes: HashSet<String> = state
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
    security::validate_endpoint(&ep, &registered_remotes, &bridges, true)?;

    let mut total_bytes: u64 = 0;
    let mut file_count: usize = 0;
    let mut dir_count: usize = 0;

    for item in items {
        let clean_rel = security::validate_rel_path(&item.rel_path, false)?;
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

async fn wait_rclone_job_simple(rclone: &RcloneClient, jobid: i64) -> Result<(), String> {
    for _ in 0..240 {
        let status = rclone.job_status(jobid).await?;
        if status.get("finished").and_then(|v| v.as_bool()).unwrap_or(false) {
            if status.get("success").and_then(|v| v.as_bool()).unwrap_or(false) {
                return Ok(());
            }
            let err = status
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("작업 실패")
                .to_string();
            return Err(err);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err("작업 시간 초과".to_string())
}

#[tauri::command]
async fn create_folder(
    ep: CloudEndpoint,
    parent_dir: String,
    name: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let registered_remotes: HashSet<String> = state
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
    security::validate_endpoint(&ep, &registered_remotes, &bridges, true)?;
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
    state.rclone.mkdir(&eff_fs, &eff_rel).await
}

#[tauri::command]
async fn rename_item(
    ep: CloudEndpoint,
    rel_path: String,
    is_dir: bool,
    new_name: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let registered_remotes: HashSet<String> = state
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
    security::validate_endpoint(&ep, &registered_remotes, &bridges, true)?;
    let clean_src = security::validate_rel_path(&rel_path, false)?;
    let clean_new = security::validate_single_name(new_name.trim())?;
    let clean_dst = match clean_src.rsplit_once('/') {
        Some((parent, _)) => format!("{parent}/{clean_new}"),
        None => clean_new,
    };
    if clean_src == clean_dst {
        return Ok(());
    }
    if ep.is_local_bridge {
        if let Some(root) = ep.local_root.as_deref() {
            let _ = security::resolve_safe_local_path(root, &clean_src, false)?;
            let _ = security::resolve_safe_local_path(root, &clean_dst, false)?;
        }
    }
    let (eff_src_fs, eff_src_rel) =
        security::resolve_bridge_rclone_target(&ep.fs, ep.is_local_bridge, &clean_src);
    let (eff_dst_fs, eff_dst_rel) =
        security::resolve_bridge_rclone_target(&ep.fs, ep.is_local_bridge, &clean_dst);

    if state
        .rclone
        .stat_file(&eff_dst_fs, &eff_dst_rel, None)
        .await
        .ok()
        .flatten()
        .is_some()
    {
        return Err("같은 이름의 파일 또는 폴더가 이미 존재합니다.".to_string());
    }

    let jobid = if is_dir {
        let src_full = rclone::join_fs_path(&eff_src_fs, &eff_src_rel);
        let dst_full = rclone::join_fs_path(&eff_dst_fs, &eff_dst_rel);
        state.rclone.move_dir(&src_full, &dst_full).await?
    } else {
        state
            .rclone
            .move_file(&eff_src_fs, &eff_src_rel, &eff_dst_fs, &eff_dst_rel)
            .await?
    };
    wait_rclone_job_simple(&state.rclone, jobid).await
}

#[tauri::command]
async fn delete_items(
    ep: CloudEndpoint,
    items: Vec<TransferItem>,
    state: State<'_, AppState>,
) -> Result<usize, String> {
    if items.is_empty() {
        return Ok(0);
    }
    let registered_remotes: HashSet<String> = state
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
    security::validate_endpoint(&ep, &registered_remotes, &bridges, true)?;

    let mut deleted = 0_usize;
    for item in items {
        let clean_rel = security::validate_rel_path(&item.rel_path, false)?;
        // iCloud 공식 연결 폴더(Desktop/Documents) 자체는 실수로 삭제되지 않도록 보호
        if ep.is_local_bridge && (clean_rel == "Desktop" || clean_rel == "Documents") {
            return Err("iCloud 연결 폴더(Desktop/Documents) 자체는 삭제할 수 없습니다.".to_string());
        }
        if ep.is_local_bridge {
            if let Some(root) = ep.local_root.as_deref() {
                let _ = security::resolve_safe_local_path(root, &clean_rel, false)?;
            }
        }
        let (eff_fs, eff_rel) =
            security::resolve_bridge_rclone_target(&ep.fs, ep.is_local_bridge, &clean_rel);
        // 사용자가 명시적으로 삭제를 확인한 항목에 한해 rclone rcd API로 클라우드 항목 삭제 수행 (Evict와 명확히 구분)
        if item.is_dir {
            state.rclone.purge(&eff_fs, &eff_rel).await?;
        } else {
            state.rclone.delete_file(&eff_fs, &eff_rel).await?;
        }
        deleted += 1;
    }
    Ok(deleted)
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
                loop {
                    tokio::time::sleep(Duration::from_millis(900)).await;
                    tick = tick.wrapping_add(1);
                    let is_transferring = transfer_bg.running.load(Ordering::Relaxed);
                    let mut speed = 0_u64;
                    let mut current_name = String::new();
                    let mut percentage = 0_u64;

                    if is_transferring {
                        if let Ok(st) = rclone_bg.stats().await {
                            speed = st.get("speed").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0) as u64;
                            if speed >= 512 * 1024 {
                                let _ = transfer_bg.record_throughput(speed, 1.0).await;
                            }
                            if let Some(first) = st
                                .get("transferring")
                                .and_then(|v| v.as_array())
                                .and_then(|arr| arr.first())
                            {
                                percentage = first
                                    .get("percentage")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0);
                                let raw_name = first
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                current_name = std::path::Path::new(raw_name)
                                    .file_name()
                                    .map(|s| s.to_string_lossy().to_string())
                                    .unwrap_or_else(|| raw_name.to_string());
                            }
                        }
                    }

                    // 디스크 여유 용량은 전송 중 매 틱, 유휴 중 4틱마다 갱신
                    if is_transferring || tick % 4 == 1 {
                        let free_bytes = macos_bridge::get_free_disk_bytes(None).await;
                        let _ = handle.emit(
                            "live-stats",
                            LiveStatsEvent {
                                free_bytes,
                                transferring: is_transferring,
                                speed,
                                current_name,
                                percentage,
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
            rename_item,
            delete_items,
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
