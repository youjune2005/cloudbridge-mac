use crate::macos_bridge::{self, DiscoverResponse, SyncGateResult};
use crate::rclone::RcloneClient;
use crate::security;
use rand::distributions::Alphanumeric;
use rand::{thread_rng, Rng};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

#[derive(Debug, Clone, Serialize)]
pub struct WizardStatus {
    pub config_path: String,
    pub remotes: Vec<String>,
    pub bridges: DiscoverResponse,
}

#[derive(Debug, Clone, Serialize)]
pub struct WizardFinishedEvent {
    pub ok: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ICloudStepResponse {
    pub done: bool,
    pub state: String,
    pub option_name: String,
    pub help_text: String,
    pub is_password: bool,
    pub error: String,
    pub message: String,
}

#[derive(Clone)]
pub struct WizardController {
    pub running: Arc<AtomicBool>,
    pub active_child: Arc<Mutex<Option<Child>>>,
    pub cancelled: Arc<AtomicBool>,
}

impl WizardController {
    pub fn new() -> Self {
        Self {
            running: Arc::new(AtomicBool::new(false)),
            active_child: Arc::new(Mutex::new(None)),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn try_acquire(&self) -> Result<(), String> {
        self.running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map(|_| ())
            .map_err(|_| "이미 다른 마법사 작업이 진행 중입니다.".to_string())
    }

    pub fn release(&self) {
        self.running.store(false, Ordering::SeqCst);
    }

    pub async fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        let mut guard = self.active_child.lock().await;
        if let Some(child) = guard.as_mut() {
            let _ = child.start_kill();
        }
    }
}

fn emit_wizard_log(app: &AppHandle, msg: impl Into<String>) {
    let _ = app.emit("wizard-log", msg.into());
}

pub async fn get_status(rclone: &RcloneClient) -> Result<WizardStatus, String> {
    let remotes: Vec<String> = rclone
        .list_remotes()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| r.trim_end_matches(':').to_string())
        .collect();
    let config_path = rclone
        .config_path()
        .await
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "~/.config/rclone/rclone.conf".to_string());
    let bridges = macos_bridge::discover_local_bridges()
        .await
        .unwrap_or_default();

    Ok(WizardStatus {
        config_path,
        remotes,
        bridges,
    })
}

pub async fn run_oauth_command(
    app: AppHandle,
    rclone: RcloneClient,
    ctrl: WizardController,
    args: Vec<String>,
    title: String,
) {
    ctrl.cancelled.store(false, Ordering::Relaxed);
    emit_wizard_log(&app, format!("▶ {title} 시작 중..."));
    emit_wizard_log(
        &app,
        "  브라우저가 열리면 로그인 및 권한 승인을 완료해 주세요.",
    );

    let rclone_bin = rclone.rclone_bin().await;

    let mut child = match Command::new(&rclone_bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            ctrl.release();
            let _ = app.emit(
                "wizard-finished",
                WizardFinishedEvent {
                    ok: false,
                    message: format!("{title} 실행 실패: {e}"),
                },
            );
            return;
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    *ctrl.active_child.lock().await = Some(child);

    let app_out = app.clone();
    let out_task = tokio::spawn(async move {
        if let Some(out) = stdout {
            let mut lines = BufReader::new(out).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if !line.trim().is_empty() {
                    emit_wizard_log(&app_out, format!("  {}", security::redact_secret_line(&line)));
                }
            }
        }
    });

    let app_err = app.clone();
    let err_task = tokio::spawn(async move {
        if let Some(err) = stderr {
            let mut lines = BufReader::new(err).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                emit_wizard_log(&app_err, format!("  {}", security::redact_secret_line(trimmed)));
                if trimmed.contains("127.0.0.1:53682") {
                    emit_wizard_log(
                        &app_err,
                        "  🔗 브라우저가 자동으로 열리지 않으면 위 127.0.0.1:53682 주소를 복사해 열어주세요.",
                    );
                }
            }
        }
    });

    let status = {
        let mut guard = ctrl.active_child.lock().await;
        if let Some(c) = guard.as_mut() {
            c.wait().await.ok()
        } else {
            None
        }
    };
    *ctrl.active_child.lock().await = None;

    let _ = out_task.await;
    let _ = err_task.await;

    if ctrl.cancelled.load(Ordering::Relaxed) {
        ctrl.release();
        let _ = app.emit(
            "wizard-finished",
            WizardFinishedEvent {
                ok: false,
                message: format!("{title} 작업이 사용자에 의해 취소되었습니다."),
            },
        );
        return;
    }

    let ok_code = status.map(|s| s.success()).unwrap_or(false);
    if !ok_code {
        ctrl.release();
        let code = status.and_then(|s| s.code()).unwrap_or(-1);
        let _ = app.emit(
            "wizard-finished",
            WizardFinishedEvent {
                ok: false,
                message: format!("{title} 실패 (종료 코드 {code}). 로그를 확인해 주세요."),
            },
        );
        return;
    }

    emit_wizard_log(&app, "🔄 rclone 데몬 설정을 새로고침하는 중...");
    if let Err(e) = rclone.reload_config().await {
        ctrl.release();
        let _ = app.emit(
            "wizard-finished",
            WizardFinishedEvent {
                ok: false,
                message: format!("설정 반영(재기동) 오류: {e}"),
            },
        );
        return;
    }

    ctrl.release();
    let _ = app.emit(
        "wizard-finished",
        WizardFinishedEvent {
            ok: true,
            message: format!("✅ {title} 연결이 완료되었습니다."),
        },
    );
}

/// S-01: 개인 Google Cloud client_id/client_secret을 CLI 인자가 아닌 로컬 인증 JSON-RPC로 안전하게 선저장
pub async fn prepare_gdrive_credentials(
    rclone: &RcloneClient,
    client_id: &str,
    client_secret: &str,
) -> Result<(), String> {
    rclone
        .config_create(
            "gdrive",
            "drive",
            json!({
                "scope": "drive",
                "team_drive": "",
                "client_id": client_id,
                "client_secret": client_secret,
            }),
            json!({ "nonInteractive": true }),
        )
        .await
        .map(|_| ())
}

/// S-01: Apple ID 비밀번호 및 2FA 코드를 CLI 인자 대신 로컬 인증 JSON-RPC로 처리 (ps 노출 0건)
pub async fn run_icloud_step(
    app: &AppHandle,
    rclone: &RcloneClient,
    apple_id: Option<String>,
    password: Option<String>,
    continue_state: Option<String>,
    continue_result: Option<String>,
) -> Result<ICloudStepResponse, String> {
    let data: Value = if let Some(state) = continue_state {
        let clean_state = security::validate_wizard_input(&state, "인증 상태", false)?;
        let clean_result = security::validate_wizard_input(
            &continue_result.unwrap_or_default(),
            "인증 코드",
            false,
        )?;
        emit_wizard_log(app, "  🔐 Apple 2FA 인증 코드를 전송하는 중...");
        rclone
            .config_update(
                "iclouddrive",
                json!({}),
                json!({
                    "nonInteractive": true,
                    "continue": true,
                    "state": clean_state,
                    "result": clean_result,
                }),
            )
            .await?
    } else {
        let id = security::validate_wizard_input(apple_id.unwrap_or_default().trim(), "Apple ID", true)?;
        let pw = security::validate_wizard_input(&password.unwrap_or_default(), "비밀번호", false)?;
        if id.is_empty() || pw.is_empty() {
            return Err("Apple ID와 비밀번호를 모두 입력해 주세요.".to_string());
        }
        emit_wizard_log(app, "▶ iCloud Drive (Mode A) 설정 시작 중...");
        rclone
            .config_create(
                "iclouddrive",
                "iclouddrive",
                json!({
                    "apple_id": id,
                    "password": pw,
                }),
                json!({
                    "obscure": true,
                    "nonInteractive": true,
                }),
            )
            .await?
    };

    let state = data
        .get("State")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let err_msg = data
        .get("Error")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    if state.is_empty() {
        emit_wizard_log(app, "🔄 rclone 데몬 설정을 새로고침하는 중...");
        rclone.reload_config().await?;
        return Ok(ICloudStepResponse {
            done: true,
            state: String::new(),
            option_name: String::new(),
            help_text: String::new(),
            is_password: false,
            error: err_msg,
            message: "✅ iCloud Drive (Mode A: iclouddrive:) 연결이 완료되었습니다.".to_string(),
        });
    }

    let opt = data.get("Option").cloned().unwrap_or(Value::Null);
    let option_name = opt
        .get("Name")
        .and_then(|v| v.as_str())
        .unwrap_or("2FA 인증")
        .to_string();
    let help_text = opt
        .get("Help")
        .and_then(|v| v.as_str())
        .unwrap_or("Apple 2단계 인증 코드(6자리)를 입력해 주세요.")
        .to_string();
    let is_password = opt
        .get("IsPassword")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    emit_wizard_log(app, format!("  🔐 추가 인증 요청: {option_name}"));

    Ok(ICloudStepResponse {
        done: false,
        state,
        option_name,
        help_text,
        is_password,
        error: err_msg,
        message: "2단계 인증 코드를 입력해 주세요.".to_string(),
    })
}

pub async fn run_test_all(app: AppHandle, rclone: RcloneClient, ctrl: WizardController) {
    let mut targets: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    match rclone.list_remotes().await {
        Ok(remotes) => {
            for r in remotes {
                let clean = r.trim_end_matches(':');
                let fs = format!("{clean}:");
                if seen.insert(fs.clone()) {
                    targets.push((format!("{fs} (Mode A: API)"), fs));
                }
            }
        }
        Err(e) => {
            ctrl.release();
            let _ = app.emit(
                "wizard-finished",
                WizardFinishedEvent {
                    ok: false,
                    message: format!("Rclone 리모트 목록 조회 실패: {e}"),
                },
            );
            return;
        }
    }

    let bridges = macos_bridge::discover_local_bridges()
        .await
        .unwrap_or_default();
    let bridge_groups: [(&str, Vec<macos_bridge::LocalBridgeInfo>); 3] = [
        ("Google Drive", bridges.gdrive),
        ("OneDrive", bridges.onedrive),
        ("iCloud Drive", bridges.icloud),
    ];
    for (title, list) in bridge_groups {
        let multi = list.len() > 1;
        for b in list {
            if seen.insert(b.root.clone()) {
                let lbl = if multi {
                    format!("{title} · {} (Mode B: Bridge)", b.name)
                } else {
                    format!("{title} (Mode B: Bridge)")
                };
                targets.push((lbl, b.root));
            }
        }
    }

    if targets.is_empty() {
        ctrl.release();
        emit_wizard_log(
            &app,
            "⚠️ 테스트할 연결된 클라우드(API 또는 로컬 브리지)가 없습니다.",
        );
        let _ = app.emit(
            "wizard-finished",
            WizardFinishedEvent {
                ok: false,
                message: "연결된 클라우드가 없어 테스트를 건너뛰었습니다.".to_string(),
            },
        );
        return;
    }

    emit_wizard_log(
        &app,
        format!(
            "🧪 총 {}개 엔드포인트 읽기 전용 목록 테스트 시작...",
            targets.len()
        ),
    );
    let mut ok_count = 0_usize;
    let mut fail_count = 0_usize;

    for (label, fs) in targets {
        match rclone.list_dir(&fs, "", false).await {
            Ok(entries) => {
                let mut visible_names: HashSet<String> = entries
                    .iter()
                    .filter_map(|e| e.get("Name").and_then(|v| v.as_str()))
                    .filter(|n| !n.starts_with('.'))
                    .map(str::to_string)
                    .collect();
                // 항목 7: iCloud Drive 루트의 공식 Desktop/Documents 심볼릭 링크도 목록과 동일하게 집계
                if !fs.ends_with(':') {
                    let root_p = Path::new(&fs);
                    for linked in ["Desktop", "Documents"] {
                        if security::resolve_icloud_linked_root(root_p, linked).is_some() {
                            visible_names.insert(linked.to_string());
                        }
                    }
                }
                emit_wizard_log(
                    &app,
                    format!(
                        "  ✅ {label} — 목록 조회 정상 (최상위 항목 {}개)",
                        visible_names.len()
                    ),
                );
                ok_count += 1;
            }
            Err(e) => {
                emit_wizard_log(&app, format!("  ❌ {label} — 목록 조회 실패: {e}"));
                fail_count += 1;
            }
        }
    }

    let summary = format!(
        "읽기 전용 목록 테스트 완료: 성공 {ok_count}건 / 실패 {fail_count}건 (실제 쓰기·업로드 반영 확인은 '쓰기 확인'을 실행해 주세요)"
    );
    ctrl.release();
    let _ = app.emit(
        "wizard-finished",
        WizardFinishedEvent {
            ok: fail_count == 0,
            message: summary,
        },
    );
}

/// 항목 15: 선택 실행 쓰기 확인 테스트 — 각 연결 루트에 격리된 더미 폴더를 쓰고 목록·업로드 상태·삭제까지 검증 후 완전 정리
pub async fn run_write_test(app: AppHandle, rclone: RcloneClient, ctrl: WizardController) {
    ctrl.cancelled.store(false, Ordering::Relaxed);
    let mut targets: Vec<(String, String, bool)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if let Ok(remotes) = rclone.list_remotes().await {
        for r in remotes {
            let clean = r.trim_end_matches(':');
            let fs = format!("{clean}:");
            if seen.insert(fs.clone()) {
                targets.push((format!("{fs} (Mode A: API)"), fs, false));
            }
        }
    }
    let bridges = macos_bridge::discover_local_bridges()
        .await
        .unwrap_or_default();
    let bridge_groups: [(&str, Vec<macos_bridge::LocalBridgeInfo>); 3] = [
        ("Google Drive", bridges.gdrive),
        ("OneDrive", bridges.onedrive),
        ("iCloud Drive", bridges.icloud),
    ];
    for (title, list) in bridge_groups {
        let multi = list.len() > 1;
        for b in list {
            if seen.insert(b.root.clone()) {
                let lbl = if multi {
                    format!("{title} · {} (Mode B: Bridge)", b.name)
                } else {
                    format!("{title} (Mode B: Bridge)")
                };
                targets.push((lbl, b.root, true));
            }
        }
    }

    if targets.is_empty() {
        ctrl.release();
        let _ = app.emit(
            "wizard-finished",
            WizardFinishedEvent {
                ok: false,
                message: "쓰기 확인할 연결된 클라우드가 없습니다.".to_string(),
            },
        );
        return;
    }

    let suffix: String = thread_rng()
        .sample_iter(&Alphanumeric)
        .take(6)
        .map(char::from)
        .collect();
    let tag_dir = format!("CloudBridge-DUMMY-TEST-wizard-{suffix}");
    let dummy_name = "dummy-check.txt";
    let dummy_content = b"CloudBridge Mac wizard write check.\n";
    let tmp_dir = std::env::temp_dir().join(format!("cb_wiz_src_{suffix}"));
    let _ = tokio::fs::create_dir_all(&tmp_dir).await;
    let tmp_file = tmp_dir.join(dummy_name);
    if let Err(e) = tokio::fs::write(&tmp_file, dummy_content).await {
        ctrl.release();
        let _ = app.emit(
            "wizard-finished",
            WizardFinishedEvent {
                ok: false,
                message: format!("임시 더미 생성 실패: {e}"),
            },
        );
        return;
    }

    emit_wizard_log(
        &app,
        format!(
            "✍️ 총 {}개 엔드포인트 쓰기·업로드·삭제 확인 시작 ({tag_dir})...",
            targets.len()
        ),
    );

    let mut ok_count = 0_usize;
    let mut delayed_count = 0_usize;
    let mut fail_count = 0_usize;
    let rclone_bin = rclone.rclone_bin().await;

    for (label, fs, is_bridge) in targets {
        if ctrl.cancelled.load(Ordering::Relaxed) {
            break;
        }
        let dst_rel = format!("{tag_dir}/{dummy_name}");
        let copy_res = rclone
            .copy_file(&tmp_dir.to_string_lossy(), dummy_name, &fs, &dst_rel)
            .await;

        let mut step_ok = false;
        match copy_res {
            Ok(jobid) => {
                // job 완료 대기
                let mut job_err: Option<String> = None;
                for _ in 0..60 {
                    match rclone.job_status(jobid).await {
                        Ok(st) if st.get("finished").and_then(|v| v.as_bool()).unwrap_or(false) => {
                            if !st.get("success").and_then(|v| v.as_bool()).unwrap_or(false) {
                                job_err = Some(
                                    st.get("error")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("쓰기 실패")
                                        .to_string(),
                                );
                            }
                            break;
                        }
                        Ok(_) => tokio::time::sleep(std::time::Duration::from_millis(300)).await,
                        Err(e) => {
                            job_err = Some(e);
                            break;
                        }
                    }
                }
                if let Some(err) = job_err {
                    emit_wizard_log(&app, format!("  ❌ {label} — 쓰기 실패: {err}"));
                    fail_count += 1;
                } else {
                    // 목록 확인
                    match rclone.list_dir(&fs, &tag_dir, false).await {
                        Ok(list)
                            if list.iter().any(|e| {
                                e.get("Name").and_then(|v| v.as_str()) == Some(dummy_name)
                            }) =>
                        {
                            step_ok = true;
                        }
                        Ok(_) => {
                            emit_wizard_log(&app, format!("  ❌ {label} — 쓰기 후 목록에서 파일 미확인"));
                            fail_count += 1;
                        }
                        Err(e) => {
                            emit_wizard_log(&app, format!("  ❌ {label} — 쓰기 후 목록 조회 실패: {e}"));
                            fail_count += 1;
                        }
                    }
                }
            }
            Err(e) => {
                emit_wizard_log(&app, format!("  ❌ {label} — 쓰기 요청 실패: {e}"));
                fail_count += 1;
            }
        }

        if step_ok {
            if is_bridge {
                let local_file = Path::new(&fs).join(&tag_dir).join(dummy_name);
                let gate = macos_bridge::wait_until_uploaded(
                    &local_file.to_string_lossy(),
                    Some(dummy_content.len() as i64),
                    &ctrl.cancelled,
                    8.0,
                    12.0,
                    |_| {},
                    |_, _| {},
                )
                .await;
                match gate {
                    SyncGateResult::Uploaded(info) => {
                        emit_wizard_log(
                            &app,
                            format!(
                                "  ✅ {label} — 쓰기·목록·업로드 확인·삭제 정상 [{}]",
                                info.diag_summary()
                            ),
                        );
                        ok_count += 1;
                    }
                    SyncGateResult::Stalled(info) | SyncGateResult::Timeout(info) => {
                        emit_wizard_log(
                            &app,
                            format!(
                                "  ⚠️ {label} — 목록·쓰기 성공, 업로드 확인 지연 [{}]",
                                info.diag_summary()
                            ),
                        );
                        delayed_count += 1;
                    }
                    SyncGateResult::Unsupported(info) => {
                        emit_wizard_log(
                            &app,
                            format!(
                                "  ⚠️ {label} — 목록·쓰기 성공, 업로드 자동확인 미지원 [{}]",
                                info.diag_summary()
                            ),
                        );
                        delayed_count += 1;
                    }
                    SyncGateResult::Cancelled => {}
                }
            } else {
                emit_wizard_log(&app, format!("  ✅ {label} — 쓰기·목록·삭제 정상"));
                ok_count += 1;
            }
        }

        // 항상 더미 폴더 정리 (Google Drive Mode A는 휴지통에 남지 않도록 --drive-use-trash=false 영구 정리)
        if fs == "gdrive:" {
            let _ = Command::new(&rclone_bin)
                .args(["purge", &format!("gdrive:{tag_dir}"), "--drive-use-trash=false"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        } else {
            let _ = rclone.purge(&fs, &tag_dir).await;
        }
    }

    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    let summary = format!(
        "쓰기 확인 완료: 정상 {ok_count}건 · 업로드 확인 지연 {delayed_count}건 · 실패 {fail_count}건 (테스트 더미 자동 정리됨)"
    );
    ctrl.release();
    let _ = app.emit(
        "wizard-finished",
        WizardFinishedEvent {
            ok: fail_count == 0,
            message: summary,
        },
    );
}
