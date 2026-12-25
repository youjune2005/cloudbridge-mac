# CloudBridge Mac 개발 규칙
- 타겟 OS는 macOS 전용이다. Windows/Linux 호환성 코드를 임의로 추가하지 않는다.
- 모든 로컬 브리지 경로(iCloud Drive, `~/Library/CloudStorage/*`의 OneDrive·Google Drive)에서 로컬 캐시를 비울 때는 절대 `os.remove()`, `Path.unlink()`, `rm`을 사용하지 않는다. 반드시 `NSFileManager.evictUbiquitousItemAtURL_error_`만 사용한다.
- 타 클라우드 → 로컬 브리지(Mode B) 쓰기 작업에서는 `NSURLUbiquitousItemIsUploadedKey`로 클라우드 서버 업로드 완료를 확인(Sync Gate)하기 전에 절대 Evict나 출발지 원본 삭제를 수행하지 않는다.
- Rclone 제어는 터미널 stdout 파싱 대신 `rclone rcd` HTTP JSON-RPC API를 사용한다.
