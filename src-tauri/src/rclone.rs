use crate::security;
use rand::distributions::Alphanumeric;
use rand::{thread_rng, Rng};
use serde_json::{json, Value};
use std::net::TcpListener;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::sync::RwLock;

#[derive(Debug, Clone)]
pub struct FileStat {
    pub size: i64,
    pub is_dir: bool,
    pub hash: Option<String>,
    #[allow(dead_code)]
    pub mod_time: String,
}

pub fn negotiate_common_hash(src_hashes: &[String], dst_hashes: &[String]) -> Option<String> {
    const PRIORITY: [&str; 4] = ["sha256", "md5", "sha1", "quickxor"];
    for algo in PRIORITY {
        let in_src = src_hashes.iter().any(|h| h.eq_ignore_ascii_case(algo));
        let in_dst = dst_hashes.iter().any(|h| h.eq_ignore_ascii_case(algo));
        if in_src && in_dst {
            return Some(algo.to_string());
        }
    }
    None
}

pub fn find_rclone() -> Result<String, String> {
    // S-06: PATH 하이재킹 방어를 위해 신뢰된 macOS 고정 설치 경로를 최우선 탐색
    for candidate in ["/opt/homebrew/bin/rclone", "/usr/local/bin/rclone"] {
        if Path::new(candidate).is_file() {
            return Ok(candidate.to_string());
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            // 상대 경로(.) 또는 공용 임시 디렉터리(/tmp) 제외
            if !dir.is_absolute() || dir.starts_with("/tmp") || dir.starts_with("/private/tmp") {
                continue;
            }
            let candidate = dir.join("rclone");
            if candidate.is_file() {
                return Ok(candidate.to_string_lossy().to_string());
            }
        }
    }
    Err("rclone 실행 파일을 찾을 수 없습니다. 'brew install rclone'으로 설치해 주세요.".to_string())
}

fn find_free_port() -> Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("사용 가능한 로컬 포트를 할당하지 못했습니다: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("로컬 포트 조회 실패: {e}"))?
        .port();
    Ok(port)
}

fn random_token(len: usize) -> String {
    thread_rng()
        .sample_iter(&Alphanumeric)
        .take(len)
        .map(char::from)
        .collect()
}

struct RcloneInner {
    rclone_bin: String,
    port: u16,
    user: String,
    password: String,
    base_url: String,
    http: reqwest::Client,
    proc: Option<Child>,
}

impl RcloneInner {
    fn new() -> Result<Self, String> {
        let rclone_bin = find_rclone()?;
        let port = find_free_port()?;
        let user = format!("cb_{}", random_token(8).to_lowercase());
        let password = random_token(22);
        let base_url = format!("http://127.0.0.1:{port}");
        // S-12: 로컬 루프백(127.0.0.1) rclone JSON-RPC 통신이 시스템 HTTP_PROXY/ALL_PROXY로 유출되지 않도록 프록시 완전 차단
        // R2-BUG-5: 요청별 타임아웃(call_with_timeout)을 적용해 대용량 해시 계산·대형 폴더 스캔이 60초에 끊기지 않도록 함
        let http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .map_err(|e| format!("HTTP 클라이언트 초기화 실패: {e}"))?;

        Ok(Self {
            rclone_bin,
            port,
            user,
            password,
            base_url,
            http,
            proc: None,
        })
    }

    async fn start(&mut self) -> Result<(), String> {
        // S-01: 자격증명을 CLI 인자(--rc-user/--rc-pass) 대신 환경변수로 전달해 ps 목록 노출 차단
        // R5-BUG-6 (M-5): 기본 1분 job 만료로 인해 Mac 절전·지연 후 job/status 404가 발생하지 않도록 24시간으로 연장
        let child = Command::new(&self.rclone_bin)
            .args([
                "rcd",
                "--rc-addr",
                &format!("127.0.0.1:{}", self.port),
                "--transfers",
                "4",
                "--rc-job-expire-duration",
                "24h",
            ])
            .env("RCLONE_RC_USER", &self.user)
            .env("RCLONE_RC_PASS", &self.password)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("rclone rcd 실행 실패: {e}"))?;

        self.proc = Some(child);

        let url = format!("{}/rc/noop", self.base_url);
        for _ in 0..50 {
            match self
                .http
                .post(&url)
                .basic_auth(&self.user, Some(&self.password))
                .json(&json!({}))
                .send()
                .await
            {
                Ok(res) if res.status().is_success() => return Ok(()),
                _ => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
        self.shutdown().await;
        Err("rclone rcd 데몬 시작에 실패했습니다.".to_string())
    }

    async fn shutdown(&mut self) {
        let url = format!("{}/core/quit", self.base_url);
        let _ = self
            .http
            .post(&url)
            .basic_auth(&self.user, Some(&self.password))
            .timeout(Duration::from_secs(2))
            .json(&json!({}))
            .send()
            .await;

        if let Some(mut child) = self.proc.take() {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        }
    }

    async fn restart(&mut self) -> Result<(), String> {
        self.shutdown().await;
        self.port = find_free_port()?;
        self.base_url = format!("http://127.0.0.1:{}", self.port);
        self.start().await
    }
}

#[derive(Clone)]
pub struct RcloneClient {
    inner: Arc<RwLock<RcloneInner>>,
}

impl RcloneClient {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            inner: Arc::new(RwLock::new(RcloneInner::new()?)),
        })
    }

    pub async fn start(&self) -> Result<(), String> {
        let mut guard = self.inner.write().await;
        guard.start().await
    }

    pub async fn shutdown(&self) {
        let mut guard = self.inner.write().await;
        guard.shutdown().await;
    }

    pub async fn reload_config(&self) -> Result<(), String> {
        if let Ok(cfg) = self.config_path().await {
            if !cfg.is_empty() {
                let _ = self.call("/config/setpath", json!({ "path": cfg })).await;
            }
        }
        let _ = self.call("/fscache/clear", json!({})).await;
        let mut guard = self.inner.write().await;
        guard.restart().await
    }

    pub async fn rclone_bin(&self) -> String {
        let guard = self.inner.read().await;
        guard.rclone_bin.clone()
    }

    pub async fn call(&self, endpoint: &str, payload: Value) -> Result<Value, String> {
        self.call_with_timeout(endpoint, payload, Duration::from_secs(60))
            .await
    }

    pub async fn call_with_timeout(
        &self,
        endpoint: &str,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let (url, user, password, http) = {
            let guard = self.inner.read().await;
            (
                format!("{}{endpoint}", guard.base_url),
                guard.user.clone(),
                guard.password.clone(),
                guard.http.clone(),
            )
        };

        let res = http
            .post(&url)
            .basic_auth(&user, Some(&password))
            .timeout(timeout)
            .json(&payload)
            .send()
            .await
            .map_err(|e| format!("Rclone 통신 오류 ({endpoint}): {e}"))?;

        let status = res.status();
        let text = res
            .text()
            .await
            .map_err(|e| format!("Rclone 응답 읽기 오류 ({endpoint}): {e}"))?;

        if !status.is_success() {
            let err_msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
                .unwrap_or(text);
            return Err(format!(
                "Rclone API 오류 ({endpoint}): {}",
                security::redact_secret_line(&err_msg)
            ));
        }

        if text.trim().is_empty() {
            Ok(json!({}))
        } else {
            serde_json::from_str(&text)
                .map_err(|e| format!("Rclone JSON 파싱 오류 ({endpoint}): {e}"))
        }
    }

    pub async fn config_path(&self) -> Result<String, String> {
        let data = self.call("/config/paths", json!({})).await?;
        Ok(data
            .get("config")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string())
    }

    pub async fn list_remotes(&self) -> Result<Vec<String>, String> {
        let data = self.call("/config/listremotes", json!({})).await?;
        let remotes = data
            .get("remotes")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        Ok(remotes)
    }

    pub async fn list_dir(&self, fs: &str, remote: &str, recurse: bool) -> Result<Vec<Value>, String> {
        let mut payload = json!({
            "fs": fs,
            "remote": remote.trim_matches('/'),
        });
        let timeout = if recurse {
            payload["opt"] = json!({ "recurse": true, "filesOnly": true });
            Duration::from_secs(600)
        } else {
            Duration::from_secs(60)
        };
        let data = self
            .call_with_timeout("/operations/list", payload, timeout)
            .await?;
        let entries = data
            .get("list")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(entries)
    }

    /// 파일과 빈 하위 폴더를 모두 포함해 재귀 조회합니다 (P0-3 빈 폴더 누락 방지 · R2-BUG-5 대용량 폴더 타임아웃 완화).
    pub async fn list_dir_recursive_all(&self, fs: &str, remote: &str) -> Result<Vec<Value>, String> {
        let payload = json!({
            "fs": fs,
            "remote": remote.trim_matches('/'),
            "opt": { "recurse": true }
        });
        let data = self
            .call_with_timeout("/operations/list", payload, Duration::from_secs(600))
            .await?;
        let entries = data
            .get("list")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(entries)
    }

    pub async fn copy_file(
        &self,
        src_fs: &str,
        src_remote: &str,
        dst_fs: &str,
        dst_remote: &str,
    ) -> Result<i64, String> {
        self.copy_file_opts(src_fs, src_remote, dst_fs, dst_remote, false)
            .await
    }

    /// BUG-5: 덮어쓰기 또는 무결성 재복사 시 `IgnoreTimes: true`로 크기·수정시각 동일 파일의 묵음 스킵을 방지합니다.
    pub async fn copy_file_opts(
        &self,
        src_fs: &str,
        src_remote: &str,
        dst_fs: &str,
        dst_remote: &str,
        ignore_times: bool,
    ) -> Result<i64, String> {
        let mut payload = json!({
            "srcFs": src_fs,
            "srcRemote": src_remote.trim_matches('/'),
            "dstFs": dst_fs,
            "dstRemote": dst_remote.trim_matches('/'),
            "_async": true,
        });
        if ignore_times {
            payload["_config"] = json!({ "IgnoreTimes": true });
        }
        let data = self.call("/operations/copyfile", payload).await?;
        data.get("jobid")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| "Rclone jobid 응답 누락".to_string())
    }

    pub async fn move_file_opts(
        &self,
        src_fs: &str,
        src_remote: &str,
        dst_fs: &str,
        dst_remote: &str,
        ignore_times: bool,
    ) -> Result<i64, String> {
        let mut payload = json!({
            "srcFs": src_fs,
            "srcRemote": src_remote.trim_matches('/'),
            "dstFs": dst_fs,
            "dstRemote": dst_remote.trim_matches('/'),
            "_async": true,
        });
        if ignore_times {
            payload["_config"] = json!({ "IgnoreTimes": true });
        }
        let data = self.call("/operations/movefile", payload).await?;
        data.get("jobid")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| "Rclone jobid 응답 누락".to_string())
    }

    pub async fn delete_file(&self, fs: &str, remote: &str) -> Result<(), String> {
        self.call(
            "/operations/deletefile",
            json!({
                "fs": fs,
                "remote": remote.trim_matches('/'),
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn rmdirs(&self, fs: &str, remote: &str, leave_root: bool) -> Result<(), String> {
        self.call(
            "/operations/rmdirs",
            json!({
                "fs": fs,
                "remote": remote.trim_matches('/'),
                "leaveRoot": leave_root,
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn mkdir(&self, fs: &str, remote: &str) -> Result<(), String> {
        self.call(
            "/operations/mkdir",
            json!({
                "fs": fs,
                "remote": remote.trim_matches('/'),
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn purge(&self, fs: &str, remote: &str) -> Result<(), String> {
        self.call(
            "/operations/purge",
            json!({
                "fs": fs,
                "remote": remote.trim_matches('/'),
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn fs_hashes(&self, fs: &str) -> Vec<String> {
        match self.call("/operations/fsinfo", json!({ "fs": fs })).await {
            Ok(data) => data
                .get("Hashes")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_lowercase()))
                        .collect()
                })
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    /// 파일 또는 디렉터리 존재 여부를 확인합니다 (`filesOnly` 미설정 — 폴더 이름 충돌 검출용).
    pub async fn stat_any(&self, fs: &str, remote: &str) -> Result<Option<FileStat>, String> {
        let data = self
            .call(
                "/operations/stat",
                json!({
                    "fs": fs,
                    "remote": remote.trim_matches('/'),
                }),
            )
            .await?;

        let Some(item) = data.get("item").filter(|v| v.is_object()) else {
            return Ok(None);
        };
        Ok(Some(FileStat {
            size: item.get("Size").and_then(|v| v.as_i64()).unwrap_or(-1),
            is_dir: item.get("IsDir").and_then(|v| v.as_bool()).unwrap_or(false),
            hash: None,
            mod_time: item
                .get("ModTime")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        }))
    }

    /// 단일 파일의 크기·수정시각 및 (요청 시) 지정 해시 1종만 효율적으로 조회합니다.
    pub async fn stat_file(
        &self,
        fs: &str,
        remote: &str,
        hash_type: Option<&str>,
    ) -> Result<Option<FileStat>, String> {
        let mut opt = json!({ "filesOnly": true });
        if let Some(ht) = hash_type {
            opt["showHash"] = json!(true);
            opt["hashTypes"] = json!([ht]);
        }
        // R2-BUG-5: 대용량(수~수십 GB) 파일 SHA-256 해시 계산이 60초를 넘겨도 중단되지 않도록 10분 타임아웃 적용
        let timeout = if hash_type.is_some() {
            Duration::from_secs(600)
        } else {
            Duration::from_secs(60)
        };
        let data = self
            .call_with_timeout(
                "/operations/stat",
                json!({
                    "fs": fs,
                    "remote": remote.trim_matches('/'),
                    "opt": opt,
                }),
                timeout,
            )
            .await?;

        let Some(item) = data.get("item").filter(|v| v.is_object()) else {
            return Ok(None);
        };

        let size = item.get("Size").and_then(|v| v.as_i64()).unwrap_or(-1);
        let is_dir = item.get("IsDir").and_then(|v| v.as_bool()).unwrap_or(false);
        let mod_time = item
            .get("ModTime")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let hash = hash_type.and_then(|ht| {
            item.get("Hashes")
                .and_then(|h| h.as_object())
                .and_then(|map| {
                    map.iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(ht))
                        .and_then(|(_, v)| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                })
        });

        Ok(Some(FileStat {
            size,
            is_dir,
            hash,
            mod_time,
        }))
    }

    pub async fn job_status(&self, jobid: i64) -> Result<Value, String> {
        self.call("/job/status", json!({ "jobid": jobid })).await
    }

    /// 취소 플래그가 필요 없는 단발성 rclone 비동기 작업(CRUD·마법사 쓰기 테스트 등)의 완료를 대기합니다.
    pub async fn wait_job_simple(&self, jobid: i64, timeout_secs: u64) -> Result<(), String> {
        let max_ticks = (timeout_secs.max(1) * 4) as usize;
        for _ in 0..max_ticks {
            let status = self.job_status(jobid).await?;
            if status
                .get("finished")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                if status
                    .get("success")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    return Ok(());
                }
                let err = status
                    .get("error")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("작업 실패")
                    .to_string();
                return Err(err);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err("작업 시간 초과".to_string())
    }

    pub async fn stop_job(&self, jobid: i64) {
        let _ = self.call("/job/stop", json!({ "jobid": jobid })).await;
    }

    pub async fn stats(&self) -> Result<Value, String> {
        self.call("/core/stats", json!({})).await
    }

    /// S-01: 인증된 로컬 JSON-RPC로 리모트를 생성해 비밀번호/client_secret이 ps 인자에 남지 않도록 처리
    pub async fn config_create(
        &self,
        name: &str,
        remote_type: &str,
        parameters: Value,
        opt: Value,
    ) -> Result<Value, String> {
        self.call(
            "/config/create",
            json!({
                "name": name,
                "type": remote_type,
                "parameters": parameters,
                "opt": opt,
            }),
        )
        .await
    }

    pub async fn config_update(
        &self,
        name: &str,
        parameters: Value,
        opt: Value,
    ) -> Result<Value, String> {
        self.call(
            "/config/update",
            json!({
                "name": name,
                "parameters": parameters,
                "opt": opt,
            }),
        )
        .await
    }
}
