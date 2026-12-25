use crate::macos_bridge::{self, DiscoverResponse};
use crate::rclone::RcloneClient;
use crate::security;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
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
    for b in bridges
        .gdrive
        .into_iter()
        .chain(bridges.onedrive.into_iter())
        .chain(bridges.icloud.into_iter())
    {
        if seen.insert(b.root.clone()) {
            targets.push((format!("{} (Mode B: Bridge)", b.name), b.root));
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
            "🧪 총 {}개 엔드포인트 읽기 전용 연결 테스트 시작...",
            targets.len()
        ),
    );
    let mut ok_count = 0_usize;
    let mut fail_count = 0_usize;

    for (label, fs) in targets {
        match rclone.list_dir(&fs, "", false).await {
            Ok(entries) => {
                let visible = entries
                    .iter()
                    .filter(|e| {
                        !e.get("Name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .starts_with('.')
                    })
                    .count();
                emit_wizard_log(
                    &app,
                    format!("  ✅ {label} — 정상 (최상위 항목 {visible}개)"),
                );
                ok_count += 1;
            }
            Err(e) => {
                emit_wizard_log(&app, format!("  ❌ {label} — 실패: {e}"));
                fail_count += 1;
            }
        }
    }

    let summary = format!("테스트 완료: 성공 {ok_count}건 / 실패 {fail_count}건");
    ctrl.release();
    let _ = app.emit(
        "wizard-finished",
        WizardFinishedEvent {
            ok: fail_count == 0,
            message: summary,
        },
    );
}
