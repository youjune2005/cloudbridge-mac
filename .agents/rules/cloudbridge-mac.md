# CloudBridge Mac 개발 규칙
- 타겟 OS는 macOS 전용이다. Windows/Linux 호환성 코드를 임의로 추가하지 않는다.
- 모든 로컬 브리지 경로(iCloud Drive, `~/Library/CloudStorage/*`의 OneDrive·Google Drive)에서 로컬 캐시를 비울 때는 절대 `os.remove()`, `Path.unlink()`, `rm`을 사용하지 않는다. 반드시 `NSFileManager.evictUbiquitousItemAtURL_error_`만 사용한다.
- 타 클라우드 → 로컬 브리지(Mode B) 쓰기 작업에서는 `NSURLUbiquitousItemIsUploadedKey`로 클라우드 서버 업로드 완료를 확인(Sync Gate)하기 전에 절대 Evict나 출발지 원본 삭제를 수행하지 않는다.
- Rclone 제어는 터미널 stdout 파싱 대신 `rclone rcd` HTTP JSON-RPC API를 사용한다.
- 보안 규칙:
  - 모든 외부/IPC 입력(경로, 파일명, URL, 충돌 정책, 마법사 입력)은 화이트리스트·경로 정규화 검증을 통과해야 하며, 로컬 브리지 경로는 심볼릭 링크 탈출(`resolve_safe_local_path`)을 차단한다.
  - 추후 로컬 이력/캐시 저장을 위해 SQLite 등 SQL DB를 도입할 경우 문자열 조합 쿼리를 절대 금지하고 반드시 파라미터 바인딩(Prepared Statement)만 사용해 SQL 인젝션을 원천 차단한다.
  - OAuth `client_secret`, 비밀번호, 토큰, `rclone.conf` 내용은 CLI 인자·로그·UI·Git 커밋에 절대 노출하지 않는다.
