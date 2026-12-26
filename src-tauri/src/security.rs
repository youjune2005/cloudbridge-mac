use crate::macos_bridge::DiscoverResponse;
use crate::transfer::CloudEndpoint;
use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

const ALLOWED_EXTERNAL_URLS: [&str; 2] = [
    "https://rclone.org/drive/#making-your-own-client-id",
    "https://www.microsoft.com/microsoft-365/onedrive/download",
];

const KNOWN_API_REMOTES: [&str; 3] = ["gdrive:", "onedrive:", "iclouddrive:"];

/// S-02: 상대 경로에서 경로 순회(`..`, `.`), 선행 `/`, `\`, 제어문자, NULL 바이트를 차단합니다.
pub fn validate_rel_path(path: &str, allow_empty: bool) -> Result<String, String> {
    if path.is_empty() {
        return if allow_empty {
            Ok(String::new())
        } else {
            Err("경로가 비어 있습니다.".to_string())
        };
    }

    if path.starts_with('/') || path.contains('\\') {
        return Err("허용되지 않은 절대 경로 또는 역슬래시가 포함되어 있습니다.".to_string());
    }

    if path
        .chars()
        .any(|c| c == '\0' || (c as u32) < 0x20 || c == '\u{007F}')
    {
        return Err("경로에 허용되지 않은 제어 문자가 포함되어 있습니다.".to_string());
    }

    let mut clean_segments = Vec::new();
    for seg in path.split('/') {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return Err(format!("경로 순회 시퀀스('{seg}')는 허용되지 않습니다."));
        }
        clean_segments.push(seg);
    }

    if clean_segments.is_empty() && !allow_empty {
        return Err("유효한 경로 세그먼트가 없습니다.".to_string());
    }

    Ok(clean_segments.join("/"))
}

/// S-02: 단일 파일/폴더명 검증 (경로 구분자 `/` 포함 금지)
pub fn validate_single_name(name: &str) -> Result<String, String> {
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return Err("파일 또는 폴더 이름에 경로 구분자를 포함할 수 없습니다.".to_string());
    }
    validate_rel_path(name, false)
}

/// S-03: 허용된 공식 안내 URL 화이트리스트만 열기 허용
pub fn validate_external_url(url: &str) -> Result<&'static str, String> {
    let trimmed = url.trim();
    ALLOWED_EXTERNAL_URLS
        .iter()
        .copied()
        .find(|&allowed| allowed == trimmed)
        .ok_or_else(|| "허용되지 않은 외부 URL입니다.".to_string())
}

/// S-03: 마법사 입력값에서 개행/제어문자 및 (옵션) 선행 하이픈 플래그 주입 차단
pub fn validate_wizard_input(
    value: &str,
    field_name: &str,
    disallow_leading_dash: bool,
) -> Result<String, String> {
    if value
        .chars()
        .any(|c| c == '\0' || c == '\r' || c == '\n' || (c as u32) < 0x20 || c == '\u{007F}')
    {
        return Err(format!("{field_name}에 허용되지 않은 제어 문자가 포함되어 있습니다."));
    }
    if disallow_leading_dash && value.trim_start().starts_with('-') {
        return Err(format!("{field_name}은 '-'로 시작할 수 없습니다."));
    }
    Ok(value.to_string())
}

/// 항목 7: iCloud Drive 루트의 Desktop / Documents 심볼릭 링크만 제한적으로 허용합니다.
/// 대상이 실제 `$HOME/Desktop` 또는 `$HOME/Documents`와 일치하는지 확인하며, 그 외 임의 심볼릭 링크는 모두 차단합니다.
pub fn resolve_icloud_linked_root(local_root: &Path, first_seg: &str) -> Option<PathBuf> {
    if first_seg != "Desktop" && first_seg != "Documents" {
        return None;
    }
    let home = PathBuf::from(std::env::var("HOME").ok()?);
    let icloud_root = home
        .join("Library")
        .join("Mobile Documents")
        .join("com~apple~CloudDocs");
    let canon_icloud = std::fs::canonicalize(&icloud_root).ok()?;
    let canon_local = std::fs::canonicalize(local_root).ok()?;
    if canon_local != canon_icloud {
        return None;
    }

    let link_path = canon_icloud.join(first_seg);
    let meta = std::fs::symlink_metadata(&link_path).ok()?;
    if !meta.file_type().is_symlink() {
        return None;
    }
    let expected_target = std::fs::canonicalize(home.join(first_seg)).ok()?;
    let actual_target = std::fs::canonicalize(&link_path).ok()?;
    if actual_target == expected_target && actual_target.is_dir() {
        Some(actual_target)
    } else {
        None
    }
}

/// iCloud Drive 루트의 Desktop/Documents 연결 폴더를 rclone이 전역 `-L` 없이 안전하게 탐색/전송하도록
/// `(실제 fs, 하위 상대 경로)` 쌍으로 해석합니다.
pub fn resolve_bridge_rclone_target(fs: &str, is_local_bridge: bool, rel_path: &str) -> (String, String) {
    let clean = rel_path.trim_matches('/');
    if !is_local_bridge || clean.is_empty() {
        return (fs.to_string(), clean.to_string());
    }
    let (first, rest) = match clean.split_once('/') {
        Some((f, r)) => (f, r),
        None => (clean, ""),
    };
    if let Some(linked_root) = resolve_icloud_linked_root(Path::new(fs), first) {
        return (linked_root.to_string_lossy().to_string(), rest.to_string());
    }
    (fs.to_string(), clean.to_string())
}

/// S-02 & S-05: 로컬 브리지 경로가 허용된 루트 하위에 존재하며 심볼릭 링크 탈출이 없는지 검증
/// (예외: iCloud Drive 루트의 공식 Desktop/Documents 링크만 허용)
pub fn resolve_safe_local_path(
    local_root: &str,
    rel_path: &str,
    allow_root: bool,
) -> Result<PathBuf, String> {
    let clean_rel = validate_rel_path(rel_path, allow_root)?;
    let root_path = Path::new(local_root);
    let canonical_root = std::fs::canonicalize(root_path)
        .map_err(|e| format!("로컬 브리지 루트 경로 확인 실패: {e}"))?;

    if clean_rel.is_empty() {
        return Ok(canonical_root);
    }

    let segments: Vec<&str> = clean_rel.split('/').filter(|s| !s.is_empty()).collect();
    let (effective_root, start_idx) = if let Some(&first) = segments.first() {
        if let Some(linked_target) = resolve_icloud_linked_root(&canonical_root, first) {
            (linked_target, 1_usize)
        } else {
            (canonical_root.clone(), 0_usize)
        }
    } else {
        (canonical_root.clone(), 0_usize)
    };

    let mut cur = effective_root.clone();
    for seg in &segments[start_idx..] {
        for comp in Path::new(seg).components() {
            match comp {
                Component::Normal(os_seg) => {
                    cur.push(os_seg);
                    if let Ok(meta) = std::fs::symlink_metadata(&cur) {
                        if meta.file_type().is_symlink() {
                            return Err(format!(
                                "보안상 심볼릭 링크 경로는 허용되지 않습니다: {}",
                                cur.display()
                            ));
                        }
                        if let Ok(canon) = std::fs::canonicalize(&cur) {
                            if !canon.starts_with(&effective_root) {
                                return Err("로컬 브리지 범위를 벗어난 경로가 감지되었습니다.".to_string());
                            }
                        }
                    }
                }
                _ => {
                    return Err("허용되지 않은 경로 구성요소가 포함되어 있습니다.".to_string());
                }
            }
        }
    }

    if !cur.starts_with(&effective_root) {
        return Err("로컬 브리지 범위를 벗어난 경로입니다.".to_string());
    }

    Ok(cur)
}

fn authorized_bridge_roots(bridges: &DiscoverResponse) -> Vec<PathBuf> {
    bridges
        .gdrive
        .iter()
        .chain(bridges.onedrive.iter())
        .chain(bridges.icloud.iter())
        .filter_map(|b| std::fs::canonicalize(&b.root).ok())
        .collect()
}

/// S-02: IPC로 전달된 엔드포인트가 실제 등록된 리모트 또는 탐지된 로컬 브리지인지 검증
pub fn validate_endpoint(
    ep: &CloudEndpoint,
    registered_remotes: &HashSet<String>,
    bridges: &DiscoverResponse,
    require_configured_remote: bool,
) -> Result<(), String> {
    if ep.is_local_bridge {
        let root_str = ep
            .local_root
            .as_deref()
            .ok_or_else(|| "로컬 브리지 루트 경로가 누락되었습니다.".to_string())?;
        if ep.fs != root_str {
            return Err("로컬 브리지 경로가 일치하지 않습니다.".to_string());
        }
        let canon = std::fs::canonicalize(root_str)
            .map_err(|_| "유효하지 않은 로컬 브리지 경로입니다.".to_string())?;
        let allowed = authorized_bridge_roots(bridges);
        if !allowed.iter().any(|r| r == &canon) {
            return Err("허용되지 않은 로컬 브리지 경로입니다.".to_string());
        }
        if let Some(fb) = &ep.api_fallback_fs {
            let clean = fb.trim_end_matches(':');
            if !fb.ends_with(':') || !registered_remotes.contains(clean) {
                return Err("유효하지 않은 Mode A 우회 리모트입니다.".to_string());
            }
        }
        Ok(())
    } else {
        if ep.local_root.is_some() {
            return Err("Mode A 엔드포인트에는 local_root를 지정할 수 없습니다.".to_string());
        }
        if !ep.fs.ends_with(':') || ep.fs.contains('/') || ep.fs.contains("..") {
            return Err("허용되지 않은 Rclone 리모트 형식입니다.".to_string());
        }
        let remote_name = ep.fs.trim_end_matches(':');
        if registered_remotes.contains(remote_name) {
            return Ok(());
        }
        if !require_configured_remote && KNOWN_API_REMOTES.contains(&ep.fs.as_str()) {
            return Ok(());
        }
        Err(format!("등록되지 않은 Rclone 리모트입니다: {}", ep.fs))
    }
}

/// S-02 & S-05: Finder 열기 대상을 허용된 로컬 브리지(또는 ~/Library/CloudStorage) 내부의 실제 디렉터리로 제한
pub fn validate_open_finder_target(
    path: &str,
    bridges: &DiscoverResponse,
) -> Result<PathBuf, String> {
    if path.trim().is_empty()
        || path
            .chars()
            .any(|c| c == '\0' || (c as u32) < 0x20 || c == '\u{007F}')
    {
        return Err("유효하지 않은 폴더 경로입니다.".to_string());
    }

    let raw_meta = std::fs::symlink_metadata(path)
        .map_err(|_| "존재하지 않는 폴더 경로입니다.".to_string())?;
    let is_icloud_special_link = if raw_meta.file_type().is_symlink() {
        let p = Path::new(path);
        match (p.parent(), p.file_name().and_then(|s| s.to_str())) {
            (Some(parent), Some(name)) => resolve_icloud_linked_root(parent, name).is_some(),
            _ => false,
        }
    } else {
        false
    };
    if raw_meta.file_type().is_symlink() && !is_icloud_special_link {
        return Err("보안상 심볼릭 링크는 Finder로 열 수 없습니다.".to_string());
    }
    let canon = std::fs::canonicalize(path)
        .map_err(|_| "폴더 경로 정규화에 실패했습니다.".to_string())?;
    if !canon.is_dir() {
        return Err("Finder 열기는 디렉터리만 허용됩니다.".to_string());
    }

    let mut allowed_roots = authorized_bridge_roots(bridges);
    if let Ok(home) = std::env::var("HOME") {
        let home_pb = PathBuf::from(&home);
        let cs = home_pb.join("Library").join("CloudStorage");
        if let Ok(cs_canon) = std::fs::canonicalize(cs) {
            allowed_roots.push(cs_canon);
        }
        let icloud_root = home_pb
            .join("Library")
            .join("Mobile Documents")
            .join("com~apple~CloudDocs");
        for linked in ["Desktop", "Documents"] {
            if let Some(target) = resolve_icloud_linked_root(&icloud_root, linked) {
                allowed_roots.push(target);
            }
        }
    }

    if allowed_roots.iter().any(|root| canon.starts_with(root)) {
        Ok(canon)
    } else {
        Err("허용된 클라우드 로컬 브리지 외부 경로는 열 수 없습니다.".to_string())
    }
}

fn normalize_cmp_rel(rel: &str, case_insensitive: bool) -> String {
    let nfc: String = rel.trim_matches('/').nfc().collect();
    if case_insensitive {
        nfc.to_lowercase()
    } else {
        nfc
    }
}

fn same_fs_root(src_fs: &str, dst_fs: &str, is_local_bridge: bool) -> bool {
    let s = src_fs.trim_end_matches('/');
    let d = dst_fs.trim_end_matches('/');
    if s == d {
        return true;
    }
    if is_local_bridge {
        if let (Ok(cs), Ok(cd)) = (std::fs::canonicalize(s), std::fs::canonicalize(d)) {
            return cs == cd;
        }
    }
    false
}

/// S-07: 동일 드라이브·동일 경로 자기 덮어쓰기/자기 이동 방지 (NFC 정규화 비교 포함)
#[allow(dead_code)]
pub fn is_same_destination(src_fs: &str, src_rel: &str, dst_fs: &str, dst_rel: &str) -> bool {
    is_same_destination_ex(src_fs, src_rel, dst_fs, dst_rel, false)
}

/// S-07 & BUG-2: 로컬 브리지(macOS APFS)에서는 NFD↔NFC 및 대소문자 미구분 동일 파일까지 함께 차단
pub fn is_same_destination_ex(
    src_fs: &str,
    src_rel: &str,
    dst_fs: &str,
    dst_rel: &str,
    both_local_bridge: bool,
) -> bool {
    let (eff_s_fs, eff_s_rel) = resolve_bridge_rclone_target(src_fs, both_local_bridge, src_rel);
    let (eff_d_fs, eff_d_rel) = resolve_bridge_rclone_target(dst_fs, both_local_bridge, dst_rel);
    same_fs_root(&eff_s_fs, &eff_d_fs, both_local_bridge)
        && normalize_cmp_rel(&eff_s_rel, both_local_bridge)
            == normalize_cmp_rel(&eff_d_rel, both_local_bridge)
}

/// BUG-1: 동일 드라이브에서 폴더를 자기 자신 또는 자신의 하위 폴더로 복사/이동하는 재귀·유실 위험 차단
pub fn is_same_or_descendant_dir(
    src_fs: &str,
    src_dir_rel: &str,
    dst_fs: &str,
    dst_dir_rel: &str,
    both_local_bridge: bool,
) -> bool {
    let (eff_s_fs, eff_s_rel) = resolve_bridge_rclone_target(src_fs, both_local_bridge, src_dir_rel);
    let (eff_d_fs, eff_d_rel) = resolve_bridge_rclone_target(dst_fs, both_local_bridge, dst_dir_rel);
    if !same_fs_root(&eff_s_fs, &eff_d_fs, both_local_bridge) {
        return false;
    }
    let s_norm = normalize_cmp_rel(&eff_s_rel, both_local_bridge);
    let d_norm = normalize_cmp_rel(&eff_d_rel, both_local_bridge);
    if s_norm.is_empty() {
        // iCloud Desktop/Documents 링크 루트 자체 → 같은 링크 루트 및 그 하위 전부 차단
        return true;
    }
    d_norm == s_norm || d_norm.starts_with(&format!("{s_norm}/"))
}

/// BUG-2: macOS APFS에서 서로 다른 경로 표기(NFD↔NFC, 대소문자 차이 등)가 실제 동일 inode를 가리키는지 확인
pub fn is_same_local_file(p1: &Path, p2: &Path) -> bool {
    if p1 == p2 {
        return true;
    }
    match (std::fs::symlink_metadata(p1), std::fs::symlink_metadata(p2)) {
        (Ok(m1), Ok(m2)) => m1.dev() == m2.dev() && m1.ino() == m2.ino(),
        _ => false,
    }
}

/// S-10: 허용된 충돌 정책 화이트리스트 검증
pub fn validate_conflict_policy(policy: &str) -> Result<&'static str, String> {
    match policy {
        "skip" => Ok("skip"),
        "overwrite" => Ok("overwrite"),
        "rename" => Ok("rename"),
        _ => Err("허용되지 않은 충돌 처리 정책입니다.".to_string()),
    }
}

/// S-01 & S-10: 로그/오류 출력에서 노출될 수 있는 비밀 값 패턴(CLI/환경변수/JSON/Bearer 토큰 전부)을 모두 마스킹
pub fn redact_secret_line(line: &str) -> String {
    let mut out = line.to_string();

    // 1) key=value 또는 --flag value 패턴 (모든 출현 마스킹)
    for key in [
        "password=",
        "client_secret=",
        "RCLONE_RC_PASS=",
        "--rc-pass ",
        "Authorization: Bearer ",
        "Bearer ",
    ] {
        let mut search_from = 0;
        while let Some(rel_pos) = out[search_from..].find(key) {
            let val_start = search_from + rel_pos + key.len();
            let val_end = out[val_start..]
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',' || c == '}')
                .map(|o| val_start + o)
                .unwrap_or(out.len());
            out.replace_range(val_start..val_end, "[REDACTED]");
            search_from = val_start + "[REDACTED]".len();
        }
    }

    // 2) JSON 키 ("password":"...", "client_secret":"...", "access_token":"...", "refresh_token":"...", "token":"...")
    for json_key in [
        "\"password\"",
        "\"client_secret\"",
        "\"access_token\"",
        "\"refresh_token\"",
        "\"token\"",
    ] {
        let mut search_from = 0;
        while let Some(rel_pos) = out[search_from..].find(json_key) {
            let after_key = search_from + rel_pos + json_key.len();
            let rest = &out[after_key..];
            let Some(colon_off) = rest.find(':') else {
                break;
            };
            let after_colon = &rest[colon_off + 1..];
            let trimmed_ws = after_colon.len() - after_colon.trim_start().len();
            let val_quote_idx = after_key + colon_off + 1 + trimmed_ws;
            if out[val_quote_idx..].starts_with('"') {
                let val_start = val_quote_idx + 1;
                if let Some(end_off) = out[val_start..].find('"') {
                    let val_end = val_start + end_off;
                    out.replace_range(val_start..val_end, "[REDACTED]");
                    search_from = val_start + "[REDACTED]".len() + 1;
                    continue;
                }
            }
            search_from = after_key;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn test_s02_blocks_path_traversal_and_absolute_paths() {
        assert!(validate_rel_path("../.zshrc", false).is_err());
        assert!(validate_rel_path("folder/../../etc/passwd", false).is_err());
        assert!(validate_rel_path("/etc/passwd", false).is_err());
        assert!(validate_rel_path("a\\b", false).is_err());
        assert!(validate_rel_path("foo/./bar", false).is_err());
        assert!(validate_rel_path("bad\0name", false).is_err());
        assert_eq!(validate_rel_path("정상폴더/파일.pdf", false).unwrap(), "정상폴더/파일.pdf");
        assert_eq!(validate_rel_path("", true).unwrap(), "");
        assert!(validate_single_name("a/b").is_err());
        assert!(validate_single_name("..").is_err());
    }

    #[test]
    fn test_s03_external_url_allowlist() {
        assert!(validate_external_url("https://rclone.org/drive/#making-your-own-client-id").is_ok());
        assert!(validate_external_url("https://www.microsoft.com/microsoft-365/onedrive/download").is_ok());
        assert!(validate_external_url("https://evil.example.com/phish").is_err());
        assert!(validate_external_url("file:///Applications/Calculator.app").is_err());
        assert!(validate_external_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn test_s03_wizard_input_validation() {
        assert!(validate_wizard_input("normal_client_id", "Client ID", true).is_ok());
        assert!(validate_wizard_input("--config=/tmp/evil", "Client ID", true).is_err());
        assert!(validate_wizard_input("id\n[evil]\ntype=local", "Client ID", true).is_err());
        assert!(validate_wizard_input("pass\r\nword", "비밀번호", false).is_err());
    }

    #[test]
    fn test_s05_blocks_symlink_escape() {
        let base = std::env::temp_dir().join(format!("cb_sec_test_{}", std::process::id()));
        let root = base.join("bridge");
        let outside = base.join("outside");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let link = root.join("evil_link");
        symlink(&outside, &link).unwrap();

        let res = resolve_safe_local_path(&root.to_string_lossy(), "evil_link/secret.txt", false);
        assert!(res.is_err(), "Symlink escape must be blocked");

        let ok = resolve_safe_local_path(&root.to_string_lossy(), "safe_dir/doc.txt", false);
        assert!(ok.is_ok());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_s02_endpoint_validation_blocks_arbitrary_fs() {
        let mut remotes = HashSet::new();
        remotes.insert("gdrive".to_string());
        let bridges = DiscoverResponse::default();

        let evil_local = CloudEndpoint {
            key: "evil".into(),
            provider: "icloud".into(),
            label: "Evil".into(),
            detail_name: None,
            fs: "/Users/someone/.ssh".into(),
            is_local_bridge: true,
            local_root: Some("/Users/someone/.ssh".into()),
            api_fallback_fs: None,
        };
        assert!(validate_endpoint(&evil_local, &remotes, &bridges, true).is_err());

        let evil_api = CloudEndpoint {
            key: "evil2".into(),
            provider: "gdrive".into(),
            label: "Evil2".into(),
            detail_name: None,
            fs: "/etc/".into(),
            is_local_bridge: false,
            local_root: None,
            api_fallback_fs: None,
        };
        assert!(validate_endpoint(&evil_api, &remotes, &bridges, true).is_err());

        let good_api = CloudEndpoint {
            key: "gdrive:api".into(),
            provider: "gdrive".into(),
            label: "Google Drive".into(),
            detail_name: None,
            fs: "gdrive:".into(),
            is_local_bridge: false,
            local_root: None,
            api_fallback_fs: Some("gdrive:".into()),
        };
        assert!(validate_endpoint(&good_api, &remotes, &bridges, true).is_ok());
    }

    #[test]
    fn test_s01_redact_secrets_in_logs() {
        let raw = "cmd failed: password=mySuperSecret123 client_secret=abc_xyz password=secondPw";
        let clean = redact_secret_line(raw);
        assert!(!clean.contains("mySuperSecret123"));
        assert!(!clean.contains("abc_xyz"));
        assert!(!clean.contains("secondPw"));
        assert!(clean.contains("[REDACTED]"));

        let json_raw = r#"{"access_token": "ya29.secret_tok", "refresh_token":"1//ref_tok", "client_secret":"GOCSPX-fake"}"#;
        let json_masked = redact_secret_line(json_raw);
        assert!(!json_masked.contains("ya29.secret_tok"));
        assert!(!json_masked.contains("1//ref_tok"));
        assert!(!json_masked.contains("GOCSPX-fake"));

        let bearer_raw = "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.secret";
        let bearer_masked = redact_secret_line(bearer_raw);
        assert!(!bearer_masked.contains("eyJhbGciOiJIUzI1NiJ9"));
    }

    #[test]
    fn test_s10_conflict_policy_allowlist() {
        assert_eq!(validate_conflict_policy("skip").unwrap(), "skip");
        assert_eq!(validate_conflict_policy("overwrite").unwrap(), "overwrite");
        assert_eq!(validate_conflict_policy("rename").unwrap(), "rename");
        assert!(validate_conflict_policy("delete_all").is_err());
        assert!(validate_conflict_policy("'; DROP TABLE users; --").is_err());
    }

    #[test]
    fn test_s07_same_destination_guard() {
        assert!(is_same_destination("gdrive:", "a/b.txt", "gdrive:", "/a/b.txt"));
        assert!(!is_same_destination("gdrive:", "a/b.txt", "gdrive:", "a/c.txt"));
        assert!(!is_same_destination("gdrive:", "a/b.txt", "onedrive:", "a/b.txt"));
        // BUG-2: NFD↔NFC 및 APFS 대소문자 미구분 동일 파일 차단
        let nfd: String = "한글파일.txt".nfd().collect();
        let nfc: String = "한글파일.txt".nfc().collect();
        assert!(is_same_destination_ex("/tmp/bridge", &nfd, "/tmp/bridge", &nfc, true));
        assert!(is_same_destination_ex("/tmp/bridge", "Case.txt", "/tmp/bridge", "case.txt", true));
        assert!(!is_same_destination_ex("gdrive:", "Case.txt", "gdrive:", "case.txt", false));
    }

    #[test]
    fn test_bug1_same_or_descendant_dir_guard() {
        assert!(is_same_or_descendant_dir("gdrive:", "A", "gdrive:", "A", false));
        assert!(is_same_or_descendant_dir("gdrive:", "A", "gdrive:", "A/sub", false));
        assert!(is_same_or_descendant_dir("gdrive:", "A", "gdrive:", "A/sub/deep", false));
        assert!(!is_same_or_descendant_dir("gdrive:", "A", "gdrive:", "AB", false));
        assert!(!is_same_or_descendant_dir("gdrive:", "A", "gdrive:", "B", false));
        assert!(!is_same_or_descendant_dir("gdrive:", "A", "onedrive:", "A/sub", false));
        // APFS 대소문자/NFD 하위 폴더 차단
        let nfd_dir: String = "과제폴더".nfd().collect();
        let nfc_sub: String = "과제폴더/하위".nfc().collect();
        assert!(is_same_or_descendant_dir("/tmp/b", &nfd_dir, "/tmp/b", &nfc_sub, true));
        assert!(is_same_or_descendant_dir("/tmp/b", "Docs", "/tmp/b", "docs/sub", true));
    }

    #[test]
    fn test_bug2_same_local_file_inode_guard() {
        let base = std::env::temp_dir().join(format!("cb_inode_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let p_upper = base.join("SameFile.txt");
        std::fs::write(&p_upper, b"hello").unwrap();
        let p_lower = base.join("samefile.txt");
        // macOS 기본 APFS(case-insensitive)에서는 동일 inode로 감지
        if p_lower.exists() {
            assert!(is_same_local_file(&p_upper, &p_lower));
        }
        let p_other = base.join("other.txt");
        std::fs::write(&p_other, b"hello").unwrap();
        assert!(!is_same_local_file(&p_upper, &p_other));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_icloud_link_exception_strictly_scoped() {
        let fake_root = std::env::temp_dir().join(format!("cb_not_icloud_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&fake_root);
        std::fs::create_dir_all(&fake_root).unwrap();
        // iCloud 루트가 아닌 곳의 Desktop/Documents는 절대 예외 허용되지 않아야 함
        assert!(resolve_icloud_linked_root(&fake_root, "Desktop").is_none());
        assert!(resolve_icloud_linked_root(&fake_root, "Documents").is_none());
        assert!(resolve_icloud_linked_root(&fake_root, "Other").is_none());
        let (fs_out, rel_out) =
            resolve_bridge_rclone_target(&fake_root.to_string_lossy(), true, "Desktop/file.txt");
        assert_eq!(fs_out, fake_root.to_string_lossy());
        assert_eq!(rel_out, "Desktop/file.txt");
        let _ = std::fs::remove_dir_all(&fake_root);
    }
}
