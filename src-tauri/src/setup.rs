use crate::macos_bridge::{self, DiscoverResponse};
use crate::rclone::RcloneClient;
use serde::{Deserialize, Serialize};
use serde_json::Value;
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
    pub active_child: Arc<Mutex<Option<Child>>>,
    pub cancelled: Arc<AtomicBool>,
}

impl WizardController {
    pub fn new() -> Self {
        Self {
            active_child: Arc::new(Mutex::new(None)),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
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
                    emit_wizard_log(&app_out, format!("  {line}"));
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
                emit_wizard_log(&app_err, format!("  {trimmed}"));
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
        let _ = app.emit(
            "wizard-finished",
            WizardFinishedEvent {
                ok: false,
                message: format!("설정 반영(재기동) 오류: {e}"),
            },
        );
        return;
    }

    let _ = app.emit(
        "wizard-finished",
        WizardFinishedEvent {
            ok: true,
            message: format!("✅ {title} 연결이 완료되었습니다."),
        },
    );
}

pub async fn run_icloud_step(
    app: &AppHandle,
    rclone: &RcloneClient,
    apple_id: Option<String>,
    password: Option<String>,
    continue_state: Option<String>,
    continue_result: Option<String>,
) -> Result<ICloudStepResponse, String> {
    let rclone_bin = rclone.rclone_bin().await;

    let args: Vec<String> = if let Some(state) = continue_state {
        emit_wizard_log(app, "  🔐 Apple 2FA 인증 코드를 전송하는 중...");
        vec![
            "config".into(),
            "update".into(),
            "iclouddrive".into(),
            "--non-interactive".into(),
            "--continue".into(),
            "--state".into(),
            state,
            "--result".into(),
            continue_result.unwrap_or_default(),
        ]
    } else {
        let id = apple_id.unwrap_or_default();
        let pw = password.unwrap_or_default();
        if id.trim().is_empty() || pw.is_empty() {
            return Err("Apple ID와 비밀번호를 모두 입력해 주세요.".to_string());
        }
        emit_wizard_log(app, "▶ iCloud Drive (Mode A) 설정 시작 중...");
        vec![
            "config".into(),
            "create".into(),
            "iclouddrive".into(),
            "iclouddrive".into(),
            format!("apple_id={}", id.trim()),
            format!("password={pw}"),
            "--obscure".into(),
            "--non-interactive".into(),
        ]
    };

    let output = Command::new(&rclone_bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| format!("iCloud 설정 실행 실패: {e}"))?;

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !stderr.is_empty() {
        for line in stderr.lines() {
            emit_wizard_log(app, format!("  {line}"));
        }
    }

    if !output.status.success() {
        return Err(format!(
            "iCloud Mode A 설정 실패 (종료 코드 {}). Apple ID/비밀번호 또는 2FA 코드를 확인해 주세요.",
            output.status.code().unwrap_or(-1)
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stdout.is_empty() {
        emit_wizard_log(app, "🔄 rclone 데몬 설정을 새로고침하는 중...");
        rclone.reload_config().await?;
        return Ok(ICloudStepResponse {
            done: true,
            state: String::new(),
            option_name: String::new(),
            help_text: String::new(),
            is_password: false,
            error: String::new(),
            message: "✅ iCloud Drive (Mode A: iclouddrive:) 연결이 완료되었습니다.".to_string(),
        });
    }

    let data: Value = match serde_json::from_str(&stdout) {
        Ok(v) => v,
        Err(_) => {
            emit_wizard_log(app, format!("  {stdout}"));
            rclone.reload_config().await?;
            return Ok(ICloudStepResponse {
                done: true,
                state: String::new(),
                option_name: String::new(),
                help_text: String::new(),
                is_password: false,
                error: String::new(),
                message: "✅ iCloud Drive (Mode A) 설정이 완료되었습니다.".to_string(),
            });
        }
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

pub async fn run_test_all(app: AppHandle, rclone: RcloneClient) {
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
            targets.push((format!("{} (Mode B: 로컬 브리지)", b.name), b.root));
        }
    }

    if targets.is_empty() {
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
    let _ = app.emit(
        "wizard-finished",
        WizardFinishedEvent {
            ok: fail_count == 0,
            message: summary,
        },
    );
}
