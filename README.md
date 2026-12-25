# CloudBridge Mac

![macOS](https://img.shields.io/badge/Platform-macOS-0ea5e9?style=flat-square&logo=apple&logoColor=white)
![Rust](https://img.shields.io/badge/Core-Rust%20%2B%20Tauri%20v2-3b82f6?style=flat-square&logo=rust&logoColor=white)
![Swift](https://img.shields.io/badge/macOS%20Bridge-Apple%20Swift-60a5fa?style=flat-square&logo=swift&logoColor=white)
![License](https://img.shields.io/badge/License-MIT-2563eb?style=flat-square)

**CloudBridge Mac**은 **Google Drive · OneDrive · iCloud Drive** 간 대용량 파일 전송을 macOS 환경에서 안전하고 빠르게 수행하는 네이티브 데스크톱 GUI 앱입니다.

클라우드 API 직접 전송(**Mode A**)과 macOS File Provider 로컬 브리지(**Mode B**)를 하이브리드로 결합해, 조직 정책으로 OAuth가 차단되는 학교·기업 OneDrive나 macOS iCloud Drive에서도 **SSD 용량 고갈이나 파일 유실 없이** 전송할 수 있습니다.

---

## 스크린샷

### 메인 듀얼 팬 전송 화면
![CloudBridge Mac 메인 화면](docs/screenshot-main.png)

### 클라우드 연결 마법사 (원클릭 OAuth · 로컬 브리지 진단 · 연결 테스트)
![CloudBridge Mac 클라우드 연결 마법사](docs/screenshot-wizard.png)

---

## 핵심 기술 및 설계 포인트

- **하이브리드 전송 모드 (Mode A + Mode B)**
  - **Mode A (Rclone API):** 로컬 SSD 공간을 쓰지 않고 클라우드 간 직접 전송 (`gdrive:`, `onedrive:`, `iclouddrive:`)
  - **Mode B (macOS 로컬 브리지):** `~/Library/CloudStorage/*`(OneDrive·Google Drive) 및 `~/Library/Mobile Documents/com~apple~CloudDocs`(iCloud Drive) 자동 감지·연동
- **적응형 Disk Guard 자동 최적화 & Mode A 자동 우회**
  - 수동 입력 없이 **Mac SSD 여유/전체 용량 · 실측 인터넷 속도(EWMA) · 전송 파일 규모**를 수식으로 실시간 계산해 최적 배치 크기와 동적 SSD 최소 여유선(절대 하한 `4 GB` ~ `30 GB`)을 매 배치마다 자동 산출
  - 단일 파일이 실효 SSD 안전 버퍼를 초과할 때 Mode A API 리모트가 존재하면 자동으로 직접 전송으로 우회
- **Zero-Hydration 로컬 여부 판별**
  - `lstat`의 macOS APFS `SF_DATALESS`(`0x40000000`) 플래그와 `NSURLUbiquitousItemDownloadingStatusKey`를 조합해 클라우드 전용 파일을 강제 다운로드(Hydration)하지 않고 상태(`로컬` / `클라우드`) 표시
- **Sync Gate & 안전한 캐시 비우기(Evict)**
  - Mode B 쓰기 시 `NSURLUbiquitousItemIsUploadedKey`로 **클라우드 서버 업로드 완료를 확인(Sync Gate)하기 전에는 절대 Evict나 이동 원본 삭제를 수행하지 않음**
  - 로컬 캐시 정리는 절대 파일 삭제(`rm`/`unlink`)를 쓰지 않고 Apple 공식 `FileManager.evictUbiquitousItem(at:)`만 호출
- **4단계 무손실 검증 이동 (2-Phase Commit Verified Move & 검증 리포트)**
  - 드라이브 간 **이동(Move)** 시 절대 바로 이동·삭제하지 않고 **① 사전 해시 협상(`SHA-256` > `MD5` > `SHA-1` > `QuickXor`) → ② 복사 전용 전송 → ③ 해시·바이트 크기 무결성 검증(불일치 시 최대 2회 자동 재복사·재검증) + Mode B Sync Gate & 안정화 재확인 → ④ 검증 통과 파일만 원본 삭제 및 100% 성공 시 빈 폴더 정리** 순서로 처리
  - 공통 해시가 없는 API 조합은 **실용형(존재 + 바이트 크기 일치)** 검증으로 자동 적용하며, Google Docs 등 크기 미지원 가상 문서(`Size < 0`)나 검증 실패 파일은 **원본 자동 보호**
  - 실시간 **4단계 진행 스테퍼**와 이동 완료 후 자동 표시되는 **무결성 검증 리포트 모달**(전체/통과/원본 보호 필터 및 파일별 해시·처리 상태) 제공
- **한글 파일명 깨짐 자동 보정 (NFC · 모지바케 · URL 복구)**
  - 전송 시 macOS NFD 자소 분리(`한글` → `한글`), Windows ZIP/macOS 보관함 유틸리티 CP949 모지바케(`ÇÑ±Û`, `«—±€`), UTF-8↔Latin-1/CP1252 깨짐(`í•œê¸€`), URL 퍼센트 인코딩(`%ED%95%9C%EA%B8%80`), 호환 자모 분리를 자동 감지해 표준 유니코드 **NFC**로 보정 업로드
  - `Café`, `résumé`, `ㅋㅋㅋ`, `50%` 같은 정상 파일명은 오탐 없이 보존하며, 보정 후 동명 충돌 시 자동 고유 접미사 부여로 덮어쓰기 방지

---

## 아키텍처

```mermaid
flowchart LR
    UI["Pastel Sky Glass UI<br/>HTML / CSS / ES Modules<br/>(macOS WebKit · Tauri v2)"]
    Rust["Rust Core Engine<br/>(tokio · reqwest)<br/>Disk Guard · Batch · Sync Gate"]
    Swift["Apple Swift Native Bridge<br/>(cb-macos-bridge)<br/>Evict · SF_DATALESS · Upload Key"]
    Rclone["rclone rcd<br/>(Local JSON-RPC Daemon)"]
    API["Cloud APIs<br/>Google Drive · OneDrive"]
    FP["macOS File Provider<br/>iCloud · OneDrive · GDrive"]

    UI <-->|Tauri IPC & Events| Rust
    Rust <-->|JSON over Stdin/Stdout| Swift
    Rust <-->|HTTP JSON-RPC 127.0.0.1| Rclone
    Swift <-->|Foundation / NSFileManager| FP
    Rclone <-->|Mode A Direct| API
    Rclone <-->|Mode B Bridged| FP
```

| 계층 | 기술 스택 | 역할 |
| --- | --- | --- |
| **UI** | **Tauri v2 (macOS WebKit)** + HTML/CSS/ES Modules | Node.js 빌드 없이 가벼운 파스텔 하늘색~블루 글래스 UI |
| **코어 엔진** | **Rust (`tokio` + `reqwest`)** | `rclone rcd` 비동기 JSON-RPC 제어, 디스크 가드 배치 전송, 취소·실시간 상태 스트리밍 |
| **macOS 브리지** | **Apple Swift (`cb-macos-bridge`)** | `unsafe` 없이 공식 Cocoa/Foundation API로 Evict, Sync Gate, 로컬 여부 일괄 조회 |
| **전송 데이터플레인** | **Go (`rclone rcd`)** | 클라우드 프로토콜 통신, 청크 업로드, 자동 재시도 |

> 기존 Python(PySide6 + PyObjC) 프로토타입(`app.py`, `setup_wizard.py`, `macos_bridge.py`, `transfer_engine.py`)도 레거시·비교용으로 함께 보존되어 있습니다.

---

## 빠른 시작 (macOS 원클릭 설치 및 실행)

```bash
git clone https://github.com/youjune2005/cloudbridge-mac.git
cd cloudbridge-mac
./setup_mac.sh
```

`setup_mac.sh`가 자동으로 처리하는 항목:
1. Homebrew 및 `rclone` 설치 확인/자동 설치
2. Apple Swift 네이티브 브리지(`src-tauri/bin/cb-macos-bridge`) 컴파일
3. Rust 툴체인 확인/설치 및 Tauri v2 릴리즈 바이너리 빌드
4. `rclone.conf`가 비어 있으면 **클라우드 연결 마법사(`--setup`)** 자동 오픈, 이미 설정되어 있으면 바로 실행

### 실행 옵션

```bash
./setup_mac.sh            # 기본 실행 (Rust + Swift 네이티브 UI)
./setup_mac.sh --setup    # 클라우드 연결 마법사와 함께 실행
./setup_mac.sh --rebuild  # 코드 수정 후 Swift + Rust 재빌드 및 실행
./setup_mac.sh --python   # 레거시 Python(PySide6) UI 실행
```

---

## 보안 및 라이선스

- 인증 토큰이 저장되는 `rclone.conf`(`*.conf`), OAuth JSON(`client_secret*.json`), 빌드 산출물(`src-tauri/target/`, `.venv/`)은 `.gitignore`에 의해 Git 커밋에서 제외됩니다.
- 본 프로젝트는 **MIT License**로 배포됩니다. 자세한 내용은 [LICENSE](LICENSE)를 참고해 주세요.
