import html
import json
import re
import subprocess
import threading
from typing import Optional

from PySide6.QtCore import Qt, QThread, QUrl, Signal
from PySide6.QtGui import QColor, QDesktopServices
from PySide6.QtWidgets import (
    QDialog,
    QFormLayout,
    QGroupBox,
    QHBoxLayout,
    QHeaderView,
    QInputDialog,
    QLabel,
    QLineEdit,
    QMessageBox,
    QPlainTextEdit,
    QPushButton,
    QTableWidget,
    QTableWidgetItem,
    QTabWidget,
    QVBoxLayout,
    QWidget,
)

import macos_bridge
from rclone_client import RcloneClient

AUTH_URL_RE = re.compile(r"https?://\S+")
SECRET_KV_RE = re.compile(
    r"(password=|client_secret=|RCLONE_RC_PASS=|--rc-pass\s+|Bearer\s+)[^\s\"',}]+",
    re.IGNORECASE,
)
SECRET_JSON_RE = re.compile(
    r'("(?:password|client_secret|access_token|refresh_token|token)"\s*:\s*")[^"]+(")',
    re.IGNORECASE,
)


def _redact_secret_line(line: str) -> str:
    masked = SECRET_KV_RE.sub(r"\1[REDACTED]", line)
    return SECRET_JSON_RE.sub(r"\1[REDACTED]\2", masked)


def _validate_wizard_input(value: str, field_name: str, disallow_leading_dash: bool) -> str:
    if any(ch in ("\0", "\r", "\n") or ord(ch) < 0x20 or ord(ch) == 0x7F for ch in value):
        raise ValueError(f"{field_name}에 허용되지 않은 제어 문자가 포함되어 있습니다.")
    if disallow_leading_dash and value.lstrip().startswith("-"):
        raise ValueError(f"{field_name}은 '-'로 시작할 수 없습니다.")
    return value


class RcloneConfigWorker(QThread):
    """rclone config create 명령을 비동기로 실행해 OAuth 브라우저 로그인 중 UI 멈춤을 방지합니다."""

    log_signal = Signal(str)
    finished_signal = Signal(bool, str)

    def __init__(self, rclone: RcloneClient, cmd: list[str], title: str) -> None:
        super().__init__()
        self.rclone = rclone
        self.cmd = cmd
        self.title = title
        self._proc: Optional[subprocess.Popen[str]] = None
        self._cancelled = False

    def cancel(self) -> None:
        self._cancelled = True
        proc = self._proc
        if proc and proc.poll() is None:
            try:
                proc.terminate()
            except Exception:
                pass

    def run(self) -> None:
        self.log_signal.emit(f"▶ {self.title} 시작 중...")
        self.log_signal.emit("  브라우저가 열리면 로그인 및 권한 승인을 완료해 주세요.")
        try:
            self._proc = subprocess.Popen(
                self.cmd,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                bufsize=1,
            )
            assert self._proc.stdout is not None
            for raw_line in self._proc.stdout:
                line = raw_line.rstrip()
                if not line:
                    continue
                self.log_signal.emit(f"  {_redact_secret_line(line)}")
                match = AUTH_URL_RE.search(line)
                if match and "127.0.0.1:53682" in match.group(0):
                    self.log_signal.emit(
                        f"  🔗 브라우저가 자동으로 열리지 않으면 이 주소를 복사해 열어주세요: {match.group(0)}"
                    )
            rc = self._proc.wait()
            if self._cancelled:
                self.finished_signal.emit(False, f"{self.title} 작업이 사용자에 의해 취소되었습니다.")
                return
            if rc != 0:
                self.finished_signal.emit(
                    False,
                    f"{self.title} 실패 (종료 코드 {rc}). 로그를 확인해 주세요.",
                )
                return

            self.log_signal.emit("🔄 rclone 데몬 설정을 새로고침하는 중...")
            self.rclone.reload_config()
            self.finished_signal.emit(True, f"✅ {self.title} 연결이 완료되었습니다.")
        except Exception as e:
            self.finished_signal.emit(False, f"{self.title} 중 오류 발생: {e}")
        finally:
            if self._proc and self._proc.poll() is None:
                try:
                    self._proc.kill()
                except Exception:
                    pass
            self._proc = None


class ICloudConfigWorker(QThread):
    """rclone --non-interactive 상태 머신으로 iCloud Drive Mode A 및 2FA 설정을 처리합니다."""

    log_signal = Signal(str)
    prompt_signal = Signal(str, str, bool)  # (title, help_text, is_password)
    finished_signal = Signal(bool, str)

    def __init__(self, rclone: RcloneClient, apple_id: str, password: str) -> None:
        super().__init__()
        self.rclone = rclone
        self.apple_id = apple_id
        self.password = password
        self._cancelled = False
        self._prompt_event = threading.Event()
        self._prompt_answer: Optional[str] = None
        self._prompt_accepted = False
        self._proc: Optional[subprocess.Popen[str]] = None

    def provide_answer(self, accepted: bool, answer: str) -> None:
        self._prompt_accepted = accepted
        self._prompt_answer = answer
        self._prompt_event.set()

    def cancel(self) -> None:
        self._cancelled = True
        self._prompt_accepted = False
        self._prompt_event.set()
        proc = self._proc
        if proc and proc.poll() is None:
            try:
                proc.terminate()
            except Exception:
                pass

    def _run_step(self, cmd: list[str]) -> tuple[int, str, str]:
        self._proc = subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        out, err = self._proc.communicate()
        rc = self._proc.returncode
        self._proc = None
        return rc, out, err

    def run(self) -> None:
        self.log_signal.emit("▶ iCloud Drive (Mode A) 설정 시작 중...")
        try:
            # S-01: 비밀번호 및 2FA 코드를 CLI 인자 대신 로컬 인증 JSON-RPC로 전달 (ps 노출 차단)
            data = self.rclone.config_create(
                "iclouddrive",
                "iclouddrive",
                {"apple_id": self.apple_id, "password": self.password},
                {"obscure": True, "nonInteractive": True},
            )
            step_count = 0
            while not self._cancelled and step_count < 10:
                step_count += 1
                state = str(data.get("State") or "")
                err_msg = str(data.get("Error") or "")
                if err_msg:
                    self.log_signal.emit(f"  ⚠️ {err_msg}")
                if not state:
                    break

                opt = data.get("Option") or {}
                opt_name = str(opt.get("Name") or "인증 입력")
                help_text = str(opt.get("Help") or "Apple 2단계 인증 코드(6자리)를 입력해 주세요.")
                is_password = bool(opt.get("IsPassword", False))

                self.log_signal.emit(f"  🔐 추가 입력 요청: {opt_name}")
                self._prompt_event.clear()
                self.prompt_signal.emit(f"iCloud 인증 ({opt_name})", help_text, is_password)
                self._prompt_event.wait()

                if self._cancelled or not self._prompt_accepted:
                    self.finished_signal.emit(False, "iCloud Mode A 추가 인증이 취소되었습니다.")
                    return

                answer = self._prompt_answer or ""
                data = self.rclone.config_update(
                    "iclouddrive",
                    {},
                    {
                        "nonInteractive": True,
                        "continue": True,
                        "state": state,
                        "result": answer,
                    },
                )

            self.log_signal.emit("🔄 rclone 데몬 설정을 새로고침하는 중...")
            self.rclone.reload_config()
            self.finished_signal.emit(True, "✅ iCloud Drive (Mode A: iclouddrive:) 연결이 완료되었습니다.")
        except Exception as e:
            self.finished_signal.emit(False, f"iCloud Mode A 설정 중 오류 발생: {e}")


class ConnectionTestWorker(QThread):
    """등록된 모든 Mode A 리모트 및 Mode B 로컬 브리지에 대해 읽기 전용 목록 조회 테스트를 수행합니다."""

    log_signal = Signal(str)
    finished_signal = Signal(bool, str)

    def __init__(self, rclone: RcloneClient) -> None:
        super().__init__()
        self.rclone = rclone

    def run(self) -> None:
        targets: list[tuple[str, str]] = []
        try:
            remotes = [r.rstrip(":") for r in self.rclone.list_remotes()]
        except Exception as e:
            self.finished_signal.emit(False, f"Rclone 리모트 목록 조회 실패: {e}")
            return

        for r in remotes:
            targets.append((f"{r}: (Mode A: API)", f"{r}:"))

        bridges = macos_bridge.discover_local_bridges()
        for prov in ("gdrive", "onedrive", "icloud"):
            for b in bridges.get(prov, []):
                targets.append((f"{b.name} (Mode B: 로컬 브리지)", str(b.root)))

        if not targets:
            self.log_signal.emit("⚠️ 테스트할 연결된 클라우드(API 또는 로컬 브리지)가 없습니다.")
            self.finished_signal.emit(False, "연결된 클라우드가 없어 테스트를 건너뛰었습니다.")
            return

        self.log_signal.emit(f"🧪 총 {len(targets)}개 엔드포인트 읽기 전용 연결 테스트 시작...")
        ok_count = 0
        fail_count = 0
        for label, fs in targets:
            try:
                entries = self.rclone.list_dir(fs, "")
                visible = [e for e in entries if not str(e.get("Name", "")).startswith(".")]
                self.log_signal.emit(f"  ✅ {label} — 정상 (최상위 항목 {len(visible)}개)")
                ok_count += 1
            except Exception as e:
                self.log_signal.emit(f"  ❌ {label} — 실패: {e}")
                fail_count += 1

        summary = f"테스트 완료: 성공 {ok_count}건 / 실패 {fail_count}건"
        self.finished_signal.emit(fail_count == 0, summary)


class SetupWizardDialog(QDialog):
    """최초 실행 및 계정 연결·진단을 지원하는 CloudBridge Mac 클라우드 연결 마법사."""

    def __init__(self, rclone: RcloneClient, parent: Optional[QWidget] = None) -> None:
        super().__init__(parent)
        self.rclone = rclone
        self.active_worker: Optional[QThread] = None
        self._remotes: set[str] = set()
        self._bridges: dict[str, list[macos_bridge.LocalBridgeInfo]] = {}

        self.setWindowTitle("⚙️ CloudBridge Mac — 클라우드 연결 마법사")
        self.resize(840, 680)
        self.setModal(True)

        main_layout = QVBoxLayout(self)

        # 1. 실시간 연결 상태 대시보드
        dash_group = QGroupBox("1. 실시간 연결 상태 대시보드")
        dash_layout = QVBoxLayout(dash_group)

        cfg_row = QHBoxLayout()
        self.cfg_path_label = QLabel("Rclone 설정 파일: 확인 중...")
        self.cfg_path_label.setStyleSheet("color: #555;")
        cfg_row.addWidget(self.cfg_path_label, 1)

        self.btn_refresh_status = QPushButton("🔄 상태 새로고침")
        self.btn_refresh_status.clicked.connect(self.refresh_dashboard)
        cfg_row.addWidget(self.btn_refresh_status)
        dash_layout.addLayout(cfg_row)

        self.status_table = QTableWidget(3, 4)
        self.status_table.setHorizontalHeaderLabels(
            ["클라우드", "Mode A (API)", "Mode B (로컬 브리지)", "자동 모드 적용"]
        )
        self.status_table.verticalHeader().setVisible(False)
        self.status_table.setEditTriggers(QTableWidget.EditTrigger.NoEditTriggers)
        self.status_table.setSelectionMode(QTableWidget.SelectionMode.NoSelection)
        self.status_table.horizontalHeader().setSectionResizeMode(0, QHeaderView.ResizeMode.ResizeToContents)
        self.status_table.horizontalHeader().setSectionResizeMode(1, QHeaderView.ResizeMode.Stretch)
        self.status_table.horizontalHeader().setSectionResizeMode(2, QHeaderView.ResizeMode.Stretch)
        self.status_table.horizontalHeader().setSectionResizeMode(3, QHeaderView.ResizeMode.ResizeToContents)
        self.status_table.setFixedHeight(124)
        dash_layout.addWidget(self.status_table)
        main_layout.addWidget(dash_group)

        # 2. 클라우드별 설정 탭
        self.tabs = QTabWidget()
        self.tabs.addTab(self._build_gdrive_tab(), "Google Drive")
        self.tabs.addTab(self._build_onedrive_tab(), "OneDrive")
        self.tabs.addTab(self._build_icloud_tab(), "iCloud Drive")
        main_layout.addWidget(self.tabs, 1)

        # 3. 전체 테스트 & 로그 & 하단 버튼
        action_row = QHBoxLayout()
        self.btn_test_all = QPushButton("🧪 전체 연결 테스트 (읽기 전용)")
        self.btn_test_all.clicked.connect(self.run_connection_test)
        action_row.addWidget(self.btn_test_all)

        self.btn_cancel_op = QPushButton("⛔ 진행 중인 작업 취소")
        self.btn_cancel_op.setEnabled(False)
        self.btn_cancel_op.clicked.connect(self.cancel_active_worker)
        action_row.addWidget(self.btn_cancel_op)

        action_row.addStretch()

        self.btn_close = QPushButton("닫기 (메인 화면에 반영)")
        self.btn_close.clicked.connect(self.accept)
        action_row.addWidget(self.btn_close)
        main_layout.addLayout(action_row)

        self.log_box = QPlainTextEdit()
        self.log_box.setReadOnly(True)
        self.log_box.setMaximumHeight(155)
        self.log_box.setPlaceholderText("연결 진행 상황 및 테스트 결과가 여기에 표시됩니다.")
        main_layout.addWidget(self.log_box)

        self.refresh_dashboard()

    def _build_gdrive_tab(self) -> QWidget:
        tab = QWidget()
        layout = QVBoxLayout(tab)

        api_box = QGroupBox("Mode A (API) — 원클릭 Google Drive 연결 (권장)")
        api_layout = QVBoxLayout(api_box)

        info = QLabel(
            "복잡한 터미널 질문 없이 <b>브라우저 Google OAuth 로그인</b>만으로 <code>gdrive:</code> 리모트를 바로 연결합니다.\n"
            "• 참고: rclone 공용 Client ID는 2027년 4월부터 속도 제한이 강화될 예정입니다. "
            "개인 Google Cloud OAuth Client ID가 있다면 아래 선택 항목에 입력해 함께 등록할 수 있습니다."
        )
        info.setWordWrap(True)
        api_layout.addWidget(info)

        form = QFormLayout()
        self.input_gd_client_id = QLineEdit()
        self.input_gd_client_id.setPlaceholderText("(선택) 개인 Google Cloud Client ID — 비워두면 공용 ID 사용")
        self.input_gd_client_secret = QLineEdit()
        self.input_gd_client_secret.setEchoMode(QLineEdit.EchoMode.Password)
        self.input_gd_client_secret.setPlaceholderText("(선택) 개인 Google Cloud Client Secret")
        form.addRow("Client ID (선택):", self.input_gd_client_id)
        form.addRow("Client Secret (선택):", self.input_gd_client_secret)
        api_layout.addLayout(form)

        btn_row = QHBoxLayout()
        self.btn_connect_gdrive = QPushButton("🌐 Google Drive 원클릭 API 연결 (브라우저 로그인)")
        self.btn_connect_gdrive.clicked.connect(self.connect_gdrive)
        btn_row.addWidget(self.btn_connect_gdrive)

        btn_client_guide = QPushButton("📖 개인 Client ID 발급 안내")
        btn_client_guide.clicked.connect(
            lambda: QDesktopServices.openUrl(QUrl("https://rclone.org/drive/#making-your-own-client-id"))
        )
        btn_row.addWidget(btn_client_guide)
        btn_row.addStretch()
        api_layout.addLayout(btn_row)
        layout.addWidget(api_box)

        bridge_box = QGroupBox("Mode B (로컬 브리지) — Google Drive for Desktop (선택)")
        bridge_layout = QVBoxLayout(bridge_box)
        self.lbl_gdrive_bridge = QLabel()
        self.lbl_gdrive_bridge.setWordWrap(True)
        bridge_layout.addWidget(self.lbl_gdrive_bridge)

        b_row = QHBoxLayout()
        btn_rescan_gd = QPushButton("🔄 다시 탐색")
        btn_rescan_gd.clicked.connect(self.refresh_dashboard)
        b_row.addWidget(btn_rescan_gd)
        b_row.addStretch()
        bridge_layout.addLayout(b_row)
        layout.addWidget(bridge_box)
        layout.addStretch()
        return tab

    def _build_onedrive_tab(self) -> QWidget:
        tab = QWidget()
        layout = QVBoxLayout(tab)

        # 옵션 1: 개인 계정 (Mode A API)
        personal_box = QGroupBox("옵션 1. 개인 계정 — Mode A (API 직접 연결)")
        p_layout = QVBoxLayout(personal_box)
        p_info = QLabel(
            "개인 Microsoft 계정(outlook.com, hotmail.com 등)은 <code>rclone config create onedrive onedrive</code>로 "
            "브라우저 로그인만 거치면 SSD 용량을 쓰지 않고 클라우드 간 직접 전송할 수 있습니다."
        )
        p_info.setWordWrap(True)
        p_layout.addWidget(p_info)

        p_row = QHBoxLayout()
        self.btn_connect_onedrive = QPushButton("🌐 OneDrive 개인 계정 API 연결 (브라우저 로그인)")
        self.btn_connect_onedrive.clicked.connect(self.connect_onedrive_personal)
        p_row.addWidget(self.btn_connect_onedrive)
        p_row.addStretch()
        p_layout.addLayout(p_row)
        layout.addWidget(personal_box)

        # 옵션 2: 학교/기업 계정 (Mode B 로컬 브리지)
        org_box = QGroupBox("옵션 2. 학교 / 기업 계정 — Mode B (macOS 로컬 브리지 권장)")
        o_layout = QVBoxLayout(org_box)
        o_info = QLabel(
            "학교·기업용 Microsoft 365 계정은 조직 보안 정책으로 rclone OAuth가 <b>'관리자 승인 필요'</b>로 차단되는 경우가 많습니다.\n"
            "이 경우 macOS용 <b>OneDrive 앱</b>에 로그인해 <code>~/Library/CloudStorage/OneDrive-*</code> 로컬 브리지로 연동하는 것이 가장 안전합니다."
        )
        o_info.setWordWrap(True)
        o_layout.addWidget(o_info)

        self.lbl_onedrive_bridge = QLabel()
        self.lbl_onedrive_bridge.setWordWrap(True)
        o_layout.addWidget(self.lbl_onedrive_bridge)

        o_row = QHBoxLayout()
        btn_rescan_od = QPushButton("🔄 다시 탐색")
        btn_rescan_od.clicked.connect(self.refresh_dashboard)
        o_row.addWidget(btn_rescan_od)

        btn_open_cs = QPushButton("📂 CloudStorage 폴더 열기")
        btn_open_cs.clicked.connect(self.open_cloud_storage_folder)
        o_row.addWidget(btn_open_cs)

        btn_od_download = QPushButton("⬇️ OneDrive for Mac 안내")
        btn_od_download.clicked.connect(
            lambda: QDesktopServices.openUrl(
                QUrl("https://www.microsoft.com/microsoft-365/onedrive/download")
            )
        )
        o_row.addWidget(btn_od_download)
        o_row.addStretch()
        o_layout.addLayout(o_row)
        layout.addWidget(org_box)
        layout.addStretch()
        return tab

    def _build_icloud_tab(self) -> QWidget:
        tab = QWidget()
        layout = QVBoxLayout(tab)

        # Mode B 로컬 브리지
        b_box = QGroupBox("Mode B (로컬 브리지) — macOS 기본 iCloud Drive (권장)")
        b_layout = QVBoxLayout(b_box)

        self.lbl_icloud_bridge = QLabel()
        self.lbl_icloud_bridge.setWordWrap(True)
        b_layout.addWidget(self.lbl_icloud_bridge)

        guide = QLabel(
            "<b>권장 설정:</b> macOS <b>시스템 설정 → [Apple 계정] → iCloud → Drive → 이 Mac 동기화 켜기</b> 및 "
            "<b>시스템 설정 → iCloud → Mac 저장 공간 최적화</b>를 켜 두면 대용량 전송 시 SSD 캐시 자동 비우기(Evict)가 정상 동작합니다."
        )
        guide.setWordWrap(True)
        b_layout.addWidget(guide)

        b_row = QHBoxLayout()
        btn_sys_icloud = QPushButton("⚙️ iCloud 시스템 설정 열기")
        btn_sys_icloud.clicked.connect(self.open_icloud_settings)
        b_row.addWidget(btn_sys_icloud)

        btn_open_icloud = QPushButton("📂 iCloud Drive 폴더 열기")
        btn_open_icloud.clicked.connect(self.open_icloud_folder)
        b_row.addWidget(btn_open_icloud)

        btn_rescan_ic = QPushButton("🔄 다시 탐색")
        btn_rescan_ic.clicked.connect(self.refresh_dashboard)
        b_row.addWidget(btn_rescan_ic)
        b_row.addStretch()
        b_layout.addLayout(b_row)
        layout.addWidget(b_box)

        # Mode A (선택)
        a_box = QGroupBox("(선택) Mode A — iCloud Drive API (iclouddrive:) 직접 연동")
        a_layout = QVBoxLayout(a_box)
        a_info = QLabel(
            "macOS에서는 Mode B 사용을 권장하지만, API 방식(<code>iclouddrive:</code>)이 필요할 때 Apple ID·비밀번호 및 "
            "2단계 인증(2FA)으로 연결할 수 있습니다. (Apple 보안 정책상 세션 쿠키 만료 시 주기적 재인증이 필요할 수 있습니다.)"
        )
        a_info.setWordWrap(True)
        a_layout.addWidget(a_info)

        form = QFormLayout()
        self.input_icloud_id = QLineEdit()
        self.input_icloud_id.setPlaceholderText("Apple ID (예: user@icloud.com)")
        self.input_icloud_pw = QLineEdit()
        self.input_icloud_pw.setEchoMode(QLineEdit.EchoMode.Password)
        self.input_icloud_pw.setPlaceholderText("Apple 계정 비밀번호")
        form.addRow("Apple ID:", self.input_icloud_id)
        form.addRow("비밀번호:", self.input_icloud_pw)
        a_layout.addLayout(form)

        a_row = QHBoxLayout()
        self.btn_connect_icloud = QPushButton("🔐 iCloud Mode A 연결 (2FA 지원)")
        self.btn_connect_icloud.clicked.connect(self.connect_icloud_api)
        a_row.addWidget(self.btn_connect_icloud)
        a_row.addStretch()
        a_layout.addLayout(a_row)
        layout.addWidget(a_box)
        layout.addStretch()
        return tab

    def append_log(self, msg: str) -> None:
        self.log_box.appendPlainText(msg)

    def _set_busy(self, busy: bool) -> None:
        for btn in (
            self.btn_connect_gdrive,
            self.btn_connect_onedrive,
            self.btn_connect_icloud,
            self.btn_test_all,
            self.btn_refresh_status,
        ):
            btn.setEnabled(not busy)
        self.btn_cancel_op.setEnabled(busy)

    def refresh_dashboard(self) -> None:
        try:
            self._remotes = {r.rstrip(":") for r in self.rclone.list_remotes()}
        except Exception as e:
            self._remotes = set()
            self.append_log(f"⚠️ Rclone 리모트 목록 조회 오류: {e}")

        self._bridges = macos_bridge.discover_local_bridges()
        cfg = self.rclone.config_path() or "~/.config/rclone/rclone.conf"
        self.cfg_path_label.setText(f"Rclone 설정 파일: <code>{cfg}</code>")

        rows = [
            ("Google Drive", "gdrive", "gdrive"),
            ("OneDrive", "onedrive", "onedrive"),
            ("iCloud Drive", "icloud", "iclouddrive"),
        ]

        for row_idx, (title, prov, remote_name) in enumerate(rows):
            has_api = remote_name in self._remotes
            local_list = self._bridges.get(prov, [])
            has_bridge = bool(local_list)

            api_text = f"✅ 연결됨 ({remote_name}:)" if has_api else "⚠️ 미연결"
            if has_bridge:
                names = ", ".join(b.name for b in local_list)
                bridge_text = f"✅ 감지됨 ({names})"
            else:
                bridge_text = "⚠️ 미감지"

            if prov == "icloud":
                if has_bridge:
                    auto_text = "Mode B (로컬 브리지)"
                elif has_api:
                    auto_text = "Mode A (API)"
                else:
                    auto_text = "⚠️ 연결 필요"
            else:
                if has_api:
                    auto_text = "Mode A (API)"
                elif has_bridge:
                    auto_text = "Mode B (로컬 브리지)"
                else:
                    auto_text = "⚠️ 연결 필요"

            items = [
                QTableWidgetItem(title),
                QTableWidgetItem(api_text),
                QTableWidgetItem(bridge_text),
                QTableWidgetItem(auto_text),
            ]
            color_ok = QColor("#2e9e5b")
            color_warn = QColor("#d97706")
            color_err = QColor("#dc2626")
            items[1].setForeground(color_ok if has_api else color_warn)
            items[2].setForeground(color_ok if has_bridge else color_warn)
            items[3].setForeground(color_ok if (has_api or has_bridge) else color_err)

            for col_idx, it in enumerate(items):
                self.status_table.setItem(row_idx, col_idx, it)

        # 각 탭의 로컬 브리지 안내문 업데이트 (S-11: Qt RichText HTML 인젝션 방지)
        gd_bridges = self._bridges.get("gdrive", [])
        if gd_bridges:
            names = ", ".join(html.escape(b.name) for b in gd_bridges)
            self.lbl_gdrive_bridge.setText(f"✅ Google Drive 로컬 브리지 감지됨: <b>{names}</b>")
        else:
            self.lbl_gdrive_bridge.setText(
                "ℹ️ Google Drive for Desktop 로컬 브리지(<code>~/Library/CloudStorage/GoogleDrive-*</code>)가 감지되지 않았습니다. "
                "(Mode A API를 사용 중이라면 설치하지 않아도 됩니다.)"
            )

        od_bridges = self._bridges.get("onedrive", [])
        if od_bridges:
            paths_html = "<br>".join(
                f"• <b>{html.escape(b.name)}</b> (<code>{html.escape(str(b.root))}</code>)"
                for b in od_bridges
            )
            self.lbl_onedrive_bridge.setText(f"✅ OneDrive 로컬 브리지 감지됨:<br>{paths_html}")
        else:
            self.lbl_onedrive_bridge.setText(
                "⚠️ <code>~/Library/CloudStorage/OneDrive-*</code> 경로가 감지되지 않았습니다.<br>"
                "1) Mac App Store 또는 Microsoft 공식 사이트에서 <b>OneDrive for Mac</b> 설치 및 실행<br>"
                "2) 학교/기업 계정 로그인 후 Finder 사이드바에 OneDrive 폴더가 나타나면 <b>[🔄 다시 탐색]</b> 클릭"
            )

        ic_bridges = self._bridges.get("icloud", [])
        if ic_bridges:
            self.lbl_icloud_bridge.setText(
                f"✅ iCloud Drive 로컬 브리지 감지됨: <code>{html.escape(str(ic_bridges[0].root))}</code>"
            )
        else:
            self.lbl_icloud_bridge.setText(
                f"⚠️ iCloud Drive 경로(<code>{html.escape(str(macos_bridge.ICLOUD_DRIVE_ROOT))}</code>)를 찾을 수 없습니다. "
                "시스템 설정에서 iCloud Drive 동기화를 활성화한 뒤 <b>[🔄 다시 탐색]</b>을 눌러주세요."
            )

    def _confirm_overwrite(self, remote_name: str, label: str) -> bool:
        if remote_name not in self._remotes:
            return True
        ans = QMessageBox.question(
            self,
            "기존 연결 덮어쓰기",
            f"이미 '{remote_name}:' ({label}) 리모트가 등록되어 있습니다.\n"
            "새 계정 로그인으로 기존 설정을 덮어쓸까요?",
            QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.No,
            QMessageBox.StandardButton.No,
        )
        return ans == QMessageBox.StandardButton.Yes

    def _start_config_worker(self, cmd: list[str], title: str) -> None:
        self._set_busy(True)
        worker = RcloneConfigWorker(self.rclone, cmd, title)
        worker.log_signal.connect(self.append_log)
        worker.finished_signal.connect(self._on_worker_finished)
        self.active_worker = worker
        worker.start()

    def connect_gdrive(self) -> None:
        if not self._confirm_overwrite("gdrive", "Google Drive"):
            return
        try:
            client_id = _validate_wizard_input(
                self.input_gd_client_id.text().strip(), "Client ID", True
            )
            client_secret = _validate_wizard_input(
                self.input_gd_client_secret.text().strip(), "Client Secret", False
            )
        except ValueError as e:
            QMessageBox.warning(self, "입력 확인", str(e))
            return
        if bool(client_id) != bool(client_secret):
            QMessageBox.warning(
                self,
                "입력 확인",
                "개인 Client ID와 Client Secret은 둘 다 입력하거나 둘 다 비워 주세요.",
            )
            return

        if client_id and client_secret:
            # S-01: client_secret을 CLI 인자에 넣지 않고 JSON-RPC로 선저장 후 OAuth만 갱신
            try:
                self.rclone.config_create(
                    "gdrive",
                    "drive",
                    {
                        "scope": "drive",
                        "team_drive": "",
                        "client_id": client_id,
                        "client_secret": client_secret,
                    },
                    {"nonInteractive": True},
                )
            except Exception as e:
                QMessageBox.warning(self, "설정 오류", f"Client ID/Secret 저장 실패: {e}")
                return
            cmd = [
                self.rclone.rclone_bin,
                "config",
                "update",
                "gdrive",
                "config_is_local=true",
            ]
        else:
            cmd = [
                self.rclone.rclone_bin,
                "config",
                "create",
                "gdrive",
                "drive",
                "scope=drive",
                "team_drive=",
                "config_is_local=true",
                # rclone v1.76+에서 공용 client_id 경고 기본값이 false이므로 명시적으로 true 전달
                "config_shared_client_id=true",
            ]

        self._start_config_worker(cmd, "Google Drive (Mode A) OAuth 연결")

    def connect_onedrive_personal(self) -> None:
        if not self._confirm_overwrite("onedrive", "OneDrive"):
            return
        cmd = [
            self.rclone.rclone_bin,
            "config",
            "create",
            "onedrive",
            "onedrive",
            "config_is_local=true",
        ]
        self._start_config_worker(cmd, "OneDrive 개인 계정 (Mode A) OAuth 연결")

    def connect_icloud_api(self) -> None:
        apple_id = self.input_icloud_id.text().strip()
        password = self.input_icloud_pw.text()
        if not apple_id or not password:
            QMessageBox.information(self, "입력 필요", "Apple ID와 비밀번호를 모두 입력해 주세요.")
            return
        if not self._confirm_overwrite("iclouddrive", "iCloud Drive"):
            return

        self._set_busy(True)
        worker = ICloudConfigWorker(self.rclone, apple_id, password)
        worker.log_signal.connect(self.append_log)
        worker.prompt_signal.connect(self._on_icloud_prompt)
        worker.finished_signal.connect(self._on_worker_finished)
        self.active_worker = worker
        worker.start()

    def _on_icloud_prompt(self, title: str, help_text: str, is_password: bool) -> None:
        echo = QLineEdit.EchoMode.Password if is_password else QLineEdit.EchoMode.Normal
        text, ok = QInputDialog.getText(self, title, help_text, echo)
        if isinstance(self.active_worker, ICloudConfigWorker):
            self.active_worker.provide_answer(ok, text.strip())

    def run_connection_test(self) -> None:
        self._set_busy(True)
        worker = ConnectionTestWorker(self.rclone)
        worker.log_signal.connect(self.append_log)
        worker.finished_signal.connect(self._on_test_finished)
        self.active_worker = worker
        worker.start()

    def _on_worker_finished(self, ok: bool, msg: str) -> None:
        self.active_worker = None
        self._set_busy(False)
        self.append_log(msg)
        self.refresh_dashboard()
        if ok:
            self.input_icloud_pw.clear()
            QMessageBox.information(self, "연결 완료", msg)
        else:
            QMessageBox.warning(self, "연결 결과", msg)

    def _on_test_finished(self, ok: bool, msg: str) -> None:
        self.active_worker = None
        self._set_busy(False)
        self.append_log(f"{'✅' if ok else '⚠️'} {msg}")
        self.refresh_dashboard()

    def cancel_active_worker(self) -> None:
        worker = self.active_worker
        if worker and hasattr(worker, "cancel"):
            self.append_log("⏹ 작업 취소를 요청했습니다...")
            worker.cancel()

    def open_cloud_storage_folder(self) -> None:
        target = macos_bridge.CLOUD_STORAGE_ROOT
        if target.exists():
            macos_bridge.open_in_finder(target)
        else:
            QMessageBox.information(
                self,
                "폴더 없음",
                f"아직 '{target}' 폴더가 생성되지 않았습니다.\nOneDrive for Mac 또는 Google Drive 앱을 먼저 설치해 주세요.",
            )

    def open_icloud_folder(self) -> None:
        target = macos_bridge.ICLOUD_DRIVE_ROOT
        if target.exists():
            macos_bridge.open_in_finder(target)
        else:
            QMessageBox.information(
                self,
                "폴더 없음",
                f"iCloud Drive 폴더({target})가 아직 활성화되지 않았습니다.\n시스템 설정에서 iCloud Drive를 켜 주세요.",
            )

    def open_icloud_settings(self) -> None:
        subprocess.Popen(["/usr/bin/open", "--", "x-apple.systempreferences:com.apple.preferences.AppleIDPrefPane"])

    def _cleanup_worker(self) -> None:
        worker = self.active_worker
        if worker and worker.isRunning():
            if hasattr(worker, "cancel"):
                worker.cancel()
            worker.wait(3000)

    def done(self, result: int) -> None:
        self._cleanup_worker()
        super().done(result)

    def closeEvent(self, event) -> None:
        self._cleanup_worker()
        event.accept()
