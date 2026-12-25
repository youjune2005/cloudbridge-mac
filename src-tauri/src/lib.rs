mod filename_fix;
mod macos_bridge;
mod rclone;
mod setup;
mod transfer;

use rclone::RcloneClient;
use serde::{Deserialize, Serialize};
use setup::{ICloudStepResponse, WizardController, WizardStatus};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, RunEvent, State};
use tokio::process::Command;
use transfer::{CloudEndpoint, TransferController, TransferRequest};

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
    size: u64,
    status_kind: String, // "folder" | "local" | "cloud" | "api"
    status_label: String,
    needs_name_fix: bool,
    fixed_name: Option<String>,
    fix_reason: Option<String>,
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
            for b in local_list {
                endpoints.push(CloudEndpoint {
                    key: format!("{prov}:bridge:{}", b.name),
                    provider: prov.to_string(),
                    label: format!("{} (Mode B: 브리지)", b.name),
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
    state: State<'_, AppState>,
) -> Result<Vec<DirEntryDto>, String> {
    let mut raw = state.rclone.list_dir(&fs, &remote, false).await?;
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

    let clean_remote = remote.trim_matches('/');
    let mut visible = Vec::new();
    let mut local_paths = Vec::new();

    for e in raw {
        let name = e
            .get("Name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if name.is_empty() || name.starts_with('.') {
            continue;
        }
        let is_dir = e.get("IsDir").and_then(|v| v.as_bool()).unwrap_or(false);
        let size = e.get("Size").and_then(|v| v.as_i64()).unwrap_or(0).max(0) as u64;
        let rel_path = if clean_remote.is_empty() {
            name.clone()
        } else {
            format!("{clean_remote}/{name}")
        };

        let full_local = if !is_dir && is_local_bridge {
            local_root
                .as_deref()
                .map(|root| PathBuf::from(root).join(&rel_path).to_string_lossy().to_string())
        } else {
            None
        };
        if let Some(p) = &full_local {
            local_paths.push(p.clone());
        }
        visible.push((name, rel_path, is_dir, size, full_local));
    }

    let local_status_map: HashMap<String, bool> = if is_local_bridge && !local_paths.is_empty() {
        macos_bridge::is_downloaded_batch(&local_paths).await
    } else {
        HashMap::new()
    };

    let entries = visible
        .into_iter()
        .map(|(name, rel_path, is_dir, size, full_local)| {
            let (status_kind, status_label) = if is_dir {
                ("folder".to_string(), "폴더".to_string())
            } else if let Some(lp) = full_local {
                if *local_status_map.get(&lp).unwrap_or(&false) {
                    ("local".to_string(), "로컬".to_string())
                } else {
                    ("cloud".to_string(), "클라우드".to_string())
                }
            } else {
                ("api".to_string(), "API 원격".to_string())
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
                size,
                status_kind,
                status_label,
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
async fn open_in_finder(path: String) -> Result<(), String> {
    macos_bridge::open_in_finder(&path).await
}

#[tauri::command]
async fn open_icloud_settings() -> Result<(), String> {
    macos_bridge::open_icloud_settings().await
}

#[tauri::command]
async fn open_external_url(url: String) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("허용되지 않은 URL 형식입니다.".to_string());
    }
    Command::new("/usr/bin/open")
        .arg(&url)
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
    let cid = client_id.unwrap_or_default().trim().to_string();
    let csec = client_secret.unwrap_or_default().trim().to_string();
    if cid.is_empty() != csec.is_empty() {
        return Err("개인 Client ID와 Client Secret은 둘 다 입력하거나 둘 다 비워 주세요.".to_string());
    }

    let mut args = vec![
        "config".into(),
        "create".into(),
        "gdrive".into(),
        "drive".into(),
        "scope=drive".into(),
        "team_drive=".into(),
        "config_is_local=true".into(),
    ];
    if !cid.is_empty() {
        args.push(format!("client_id={cid}"));
        args.push(format!("client_secret={csec}"));
    } else {
        // rclone v1.76+ 공용 client_id 프롬프트 기본값이 false이므로 명시적으로 true 전달
        args.push("config_shared_client_id=true".into());
    }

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
    setup::run_icloud_step(
        &app,
        &state.rclone,
        apple_id,
        password,
        continue_state,
        continue_result,
    )
    .await
}

#[tauri::command]
async fn wizard_test_all(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let rclone = state.rclone.clone();
    tokio::spawn(async move {
        setup::run_test_all(app, rclone).await;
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
            let transfer_bg = transfer_ctrl.clone();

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
            open_in_finder,
            open_icloud_settings,
            open_external_url,
            start_transfer,
            cancel_transfer,
            wizard_get_status,
            wizard_connect_gdrive,
            wizard_connect_onedrive,
            wizard_icloud_step,
            wizard_test_all,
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
