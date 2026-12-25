import argparse
import sys
from pathlib import Path
from typing import Optional

from PySide6.QtCore import Qt, QThread, QTimer, Signal
from PySide6.QtWidgets import (
    QAbstractItemView,
    QApplication,
    QCheckBox,
    QComboBox,
    QDialog,
    QHBoxLayout,
    QHeaderView,
    QLabel,
    QMainWindow,
    QMessageBox,
    QPlainTextEdit,
    QProgressBar,
    QPushButton,
    QSplitter,
    QTreeWidget,
    QTreeWidgetItem,
    QVBoxLayout,
    QWidget,
)

import filename_fix
import macos_bridge
from rclone_client import RcloneClient
from setup_wizard import SetupWizardDialog
from transfer_engine import (
    AdaptiveDiskGuardPlan,
    CloudEndpoint,
    DiskGuardConfig,
    TransferEngine,
    TransferItem,
    TransferReport,
    compute_adaptive_plan,
)

REMOTE_MAP = {
    "gdrive": "gdrive:",
    "onedrive": "onedrive:",
    "icloud": "iclouddrive:",
}


def format_bytes(num: int) -> str:
    if num < 0:
        return "-"
    for unit in ("B", "KB", "MB", "GB", "TB"):
        if num < 1024:
            return f"{num:.1f} {unit}" if unit != "B" else f"{num} B"
        num /= 1024
    return f"{num:.1f} PB"


class VerificationReportDialog(QDialog):
    def __init__(self, report: TransferReport, parent: Optional[QWidget] = None) -> None:
        super().__init__(parent)
        self.report = report
        self.setWindowTitle("무결성 검증 이동 리포트")
        self.resize(860, 520)

        layout = QVBoxLayout(self)

        algo_txt = report.hash_algo.upper() if report.hash_algo else "크기·존재(실용형)"
        if report.protected_count > 0:
            banner = (
                f"🛡️ <b>일부 원본 보호됨</b> — 총 {report.total_files}개 중 "
                f"<b>{report.deleted_count}개</b> 검증·삭제 완료, "
                f"<b style='color:#c2410c;'>{report.protected_count}개</b> 원본 안전 보존 "
                f"(해시: {report.hash_verified_count} · 크기: {report.size_verified_count} · 알고리즘: {algo_txt})"
            )
        else:
            banner = (
                f"✅ <b>무결성 검증 통과</b> — 총 {report.total_files}개 ({format_bytes(report.total_bytes)}) "
                f"· 검증 통과 <b>{report.verified_count}</b>개 "
                f"(해시 {report.hash_verified_count} / 크기 {report.size_verified_count}) "
                f"· 원본 삭제 <b>{report.deleted_count}</b>개 · 알고리즘: {algo_txt}"
            )
        summary_label = QLabel(banner)
        summary_label.setWordWrap(True)
        summary_label.setStyleSheet("padding: 8px; background: #eff8ff; border-radius: 6px;")
        layout.addWidget(summary_label)

        filter_row = QHBoxLayout()
        filter_row.addWidget(QLabel("필터:"))
        self.filter_combo = QComboBox()
        self.filter_combo.addItem(f"전체 ({report.total_files})", "all")
        self.filter_combo.addItem(f"검증 통과 ({report.verified_count})", "verified")
        self.filter_combo.addItem(f"원본 보호 ({report.protected_count})", "protected")
        self.filter_combo.currentIndexChanged.connect(self._populate)
        filter_row.addWidget(self.filter_combo)
        filter_row.addStretch()
        layout.addLayout(filter_row)

        self.tree = QTreeWidget()
        self.tree.setHeaderLabels(["파일 (원본 → 도착)", "크기", "검증 방식", "해시", "원본 처리", "비고"])
        self.tree.header().setSectionResizeMode(0, QHeaderView.ResizeMode.Stretch)
        layout.addWidget(self.tree, 1)

        btn_row = QHBoxLayout()
        btn_row.addStretch()
        btn_close = QPushButton("닫기")
        btn_close.clicked.connect(self.accept)
        btn_row.addWidget(btn_close)
        layout.addLayout(btn_row)

        self._populate()

    def _populate(self) -> None:
        self.tree.clear()
        mode = self.filter_combo.currentData()
        action_labels = {
            "deleted": "🗑️ 안전 삭제",
            "protected": "🛡️ 원본 보호",
            "kept": "📋 유지 (복사)",
        }
        for rec in self.report.items:
            if mode == "verified" and not rec.verified:
                continue
            if mode == "protected" and rec.source_action != "protected":
                continue
            name_disp = rec.dst_rel if rec.src_rel == rec.dst_rel else f"{rec.src_rel} → {rec.dst_rel}"
            hash_disp = (
                f"{rec.hash_algo.upper()}:{rec.hash_short}…"
                if (rec.hash_algo and rec.hash_short)
                else "-"
            )
            row = QTreeWidgetItem(
                self.tree,
                [
                    name_disp,
                    format_bytes(rec.size),
                    rec.method,
                    hash_disp,
                    action_labels.get(rec.source_action, rec.source_action),
                    rec.note,
                ],
            )
            row.setToolTip(0, name_disp)
            row.setToolTip(5, rec.note)


class TransferWorker(QThread):
    log_signal = Signal(str)
    progress_signal = Signal(int, int, str)
    stage_signal = Signal(str, str)
    plan_signal = Signal(object)
    finished_signal = Signal(bool, str, object)

    def __init__(
        self,
        rclone: RcloneClient,
        src: CloudEndpoint,
        dst: CloudEndpoint,
        items: list[TransferItem],
        dst_dir: str,
        move: bool,
        guard: DiskGuardConfig,
        initial_speed_bps: Optional[float] = None,
    ) -> None:
        super().__init__()
        self.engine = TransferEngine(
            rclone=rclone,
            log_cb=self.log_signal.emit,
            progress_cb=self.progress_signal.emit,
            stage_cb=self.stage_signal.emit,
            plan_cb=self.plan_signal.emit,
            initial_speed_bps=initial_speed_bps,
        )
        self.args = (src, dst, items, dst_dir, move, guard)

    def cancel(self) -> None:
        self.engine.cancel()

    def run(self) -> None:
        try:
            report = self.engine.run(*self.args)
            if report.verified_move_enabled:
                if report.protected_count > 0:
                    msg = (
                        f"검증 이동 완료: {report.deleted_count}/{report.total_files}개 검증·삭제 완료, "
                        f"{report.protected_count}개 원본 안전 보존 (검증 리포트를 확인해 주세요)"
                    )
                else:
                    msg = f"무손실 검증 이동 완료: 총 {report.deleted_count}개 파일 100% 검증 후 원본 정리 완료"
            else:
                msg = "전송이 성공적으로 완료되었습니다."
            self.finished_signal.emit(True, msg, report)
        except InterruptedError as e:
            rep = self.engine.last_report
            self.finished_signal.emit(False, str(e), rep if (rep and rep.total_files > 0) else None)
        except Exception as e:
            rep = self.engine.last_report
            self.finished_signal.emit(
                False, f"오류 발생: {e}", rep if (rep and rep.total_files > 0) else None
            )


class CloudPane(QWidget):
    def __init__(self, title: str, rclone: RcloneClient, get_endpoints_cb) -> None:
        super().__init__()
        self.rclone = rclone
        self.get_endpoints_cb = get_endpoints_cb
        self.current_path = ""
        self.current_endpoint: Optional[CloudEndpoint] = None

        layout = QVBoxLayout(self)
        layout.setContentsMargins(6, 6, 6, 6)

        top_row = QHBoxLayout()
        top_row.addWidget(QLabel(f"<b>{title}</b>"))
        self.combo = QComboBox()
        self.combo.currentIndexChanged.connect(self.on_cloud_changed)
        top_row.addWidget(self.combo, 1)

        self.btn_up = QPushButton("↑ 상위")
        self.btn_up.clicked.connect(self.go_up)
        top_row.addWidget(self.btn_up)

        self.btn_refresh = QPushButton("새로고침")
        self.btn_refresh.clicked.connect(self.refresh)
        top_row.addWidget(self.btn_refresh)

        self.btn_finder = QPushButton("Finder")
        self.btn_finder.setToolTip("로컬 브리지 폴더를 Finder에서 열기 (공간 확보 용도)")
        self.btn_finder.clicked.connect(self.open_current_in_finder)
        top_row.addWidget(self.btn_finder)
        layout.addLayout(top_row)

        self.path_label = QLabel("/")
        self.path_label.setStyleSheet("color: #666; padding: 2px 4px;")
        layout.addWidget(self.path_label)

        self.tree = QTreeWidget()
        self.tree.setHeaderLabels(["이름", "크기", "상태/종류"])
        self.tree.setSelectionMode(QAbstractItemView.SelectionMode.ExtendedSelection)
        self.tree.header().setSectionResizeMode(0, QHeaderView.ResizeMode.Stretch)
        self.tree.itemDoubleClicked.connect(self.on_double_click)
        layout.addWidget(self.tree)

    def reload_endpoints(self, prefer_provider: Optional[str] = None) -> None:
        endpoints: list[CloudEndpoint] = self.get_endpoints_cb()
        prev_key = self.current_endpoint.key if self.current_endpoint else None
        prev_provider = prefer_provider or (self.current_endpoint.provider if self.current_endpoint else None)

        self.combo.blockSignals(True)
        self.combo.clear()
        target_idx = 0
        key_matched = False
        provider_matched = False

        for i, ep in enumerate(endpoints):
            self.combo.addItem(ep.label, ep)
            if prev_key and ep.key == prev_key:
                target_idx = i
                key_matched = True
            elif (not key_matched) and (not provider_matched) and prev_provider and ep.provider == prev_provider:
                target_idx = i
                provider_matched = True

        if endpoints:
            self.combo.setCurrentIndex(target_idx)
        self.combo.blockSignals(False)
        if endpoints:
            self.on_cloud_changed(target_idx)

    def on_cloud_changed(self, index: int) -> None:
        ep = self.combo.itemData(index)
        if ep is None:
            return
        self.current_endpoint = ep
        self.current_path = ""
        self.btn_finder.setEnabled(ep.is_local_bridge)
        self.refresh()

    def open_current_in_finder(self) -> None:
        ep = self.current_endpoint
        if ep and ep.is_local_bridge and ep.local_root:
            target = ep.local_root / self.current_path if self.current_path else ep.local_root
            macos_bridge.open_in_finder(target)

    def go_up(self) -> None:
        if not self.current_path:
            return
        parts = self.current_path.strip("/").split("/")
        self.current_path = "/".join(parts[:-1])
        self.refresh()

    def on_double_click(self, item: QTreeWidgetItem, _col: int) -> None:
        meta: TransferItem = item.data(0, Qt.ItemDataRole.UserRole)
        if meta and meta.is_dir:
            self.current_path = meta.rel_path
            self.refresh()

    def refresh(self) -> None:
        self.tree.clear()
        if not self.current_endpoint:
            return
        self.path_label.setText(f"{self.current_endpoint.label}  /{self.current_path}")
        try:
            entries = self.rclone.list_dir(self.current_endpoint.fs, self.current_path)
        except Exception as e:
            QTreeWidgetItem(self.tree, [f"[불러오기 실패] {e}", "", ""])
            return

        entries.sort(key=lambda x: (not x.get("IsDir", False), x.get("Name", "").lower()))

        for e in entries:
            name = e.get("Name", "")
            if name.startswith("."):
                continue
            is_dir = bool(e.get("IsDir", False))
            size = int(e.get("Size", 0))
            rel_path = f"{self.current_path}/{name}".strip("/")

            fix = filename_fix.fix_segment(name)
            if is_dir:
                display_name = f"📁 {name}" + (" ✨" if fix.changed else "")
                size_str = "-"
                status_str = "폴더 (보정 예정)" if fix.changed else "폴더"
            else:
                display_name = f"📄 {name}" + (" ✨" if fix.changed else "")
                size_str = format_bytes(size)
                if self.current_endpoint.is_local_bridge and self.current_endpoint.local_root:
                    local_p = self.current_endpoint.local_root / rel_path
                    status_str = "💾 로컬" if macos_bridge.is_downloaded_locally(local_p) else "☁️ 클라우드"
                else:
                    status_str = "API 원격"
                if fix.changed:
                    status_str = f"{status_str} · 보정예정"

            row = QTreeWidgetItem(self.tree, [display_name, size_str, status_str])
            if fix.changed:
                row.setToolTip(0, f"전송 시 자동 보정: {fix.fixed} ({', '.join(fix.reasons)})")
            row.setData(
                0,
                Qt.ItemDataRole.UserRole,
                TransferItem(name=name, rel_path=rel_path, is_dir=is_dir, size=size),
            )

    def selected_items(self) -> list[TransferItem]:
        result: list[TransferItem] = []
        for item in self.tree.selectedItems():
            meta = item.data(0, Qt.ItemDataRole.UserRole)
            if isinstance(meta, TransferItem):
                result.append(meta)
        return result


class MainWindow(QMainWindow):
    def __init__(self, rclone: RcloneClient, open_wizard_on_start: bool = False) -> None:
        super().__init__()
        self.rclone = rclone
        self.worker: Optional[TransferWorker] = None
        self.last_report: Optional[TransferReport] = None
        self.ewma_speed_bps: Optional[float] = None

        self.setWindowTitle("CloudBridge Mac — GDrive · OneDrive · iCloud (API + Local Bridge)")
        self.resize(1240, 780)

        root = QWidget()
        self.setCentralWidget(root)
        main_layout = QVBoxLayout(root)

        mode_row = QHBoxLayout()
        mode_row.addWidget(QLabel("<b>연동 모드:</b>"))

        self.mode_combos: dict[str, QComboBox] = {}
        for prov, title in (("gdrive", "Google Drive"), ("onedrive", "OneDrive"), ("icloud", "iCloud")):
            mode_row.addWidget(QLabel(f"{title}:"))
            cb = QComboBox()
            cb.addItem("자동(권장)", "auto")
            cb.addItem("Mode A (API)", "api")
            cb.addItem("Mode B (Bridge)", "bridge")
            cb.currentIndexChanged.connect(self.on_modes_changed)
            self.mode_combos[prov] = cb
            mode_row.addWidget(cb)

        btn_rescan = QPushButton("🔄 브리지 재탐색")
        btn_rescan.clicked.connect(self.on_modes_changed)
        mode_row.addWidget(btn_rescan)

        self.btn_wizard = QPushButton("⚙️ 클라우드 연결 마법사")
        self.btn_wizard.clicked.connect(self.open_setup_wizard)
        mode_row.addWidget(self.btn_wizard)

        mode_row.addStretch()
        main_layout.addLayout(mode_row)

        guard_row = QHBoxLayout()
        self.chk_fallback = QCheckBox("초대용량 시 Mode A 자동 우회")
        self.chk_fallback.setChecked(True)
        guard_row.addWidget(self.chk_fallback)

        self.chk_force_evict = QCheckBox("Mac에 받아둔 파일도 전송 후 비우기")
        self.chk_force_evict.setToolTip(
            "iCloud처럼 Mac에 이미 받아 둔 파일도 전송이 끝난 뒤 Mac에서 비웁니다. "
            "클라우드 원본은 남고, 파일은 클라우드에만 있는 상태가 됩니다. 기본값은 꺼짐입니다."
        )
        self.chk_force_evict.setChecked(False)
        guard_row.addWidget(self.chk_force_evict)

        self.chk_fix_korean = QCheckBox("한글 파일명 자동 보정")
        self.chk_fix_korean.setChecked(True)
        guard_row.addWidget(self.chk_fix_korean)

        self.chk_verify_move = QCheckBox("무결성 검증 이동")
        self.chk_verify_move.setToolTip(
            "드라이브 간 이동 시 먼저 복사한 뒤 해시·크기 무결성 및 업로드 완료(Sync Gate)를 검증하고 "
            "통과한 파일만 원본을 삭제합니다. 실패한 파일은 원본을 자동 보호합니다."
        )
        self.chk_verify_move.setChecked(True)
        guard_row.addWidget(self.chk_verify_move)

        guard_row.addSpacing(12)
        self.auto_guard_label = QLabel("✨ 자동 최적화 계산 중...")
        self.auto_guard_label.setStyleSheet(
            "padding: 3px 10px; border-radius: 10px; background: #eff8ff; color: #1d4ed8; font-weight: bold;"
        )
        self.auto_guard_label.setToolTip(
            "Mac SSD 여유·전체 용량, 실측 인터넷 속도(EWMA), 전송 파일 규모를 수식으로 실시간 계산해 "
            "배치 크기와 SSD 최소 여유를 자동 최적화합니다."
        )
        guard_row.addWidget(self.auto_guard_label)

        guard_row.addStretch()
        self.disk_label = QLabel()
        guard_row.addWidget(self.disk_label)
        main_layout.addLayout(guard_row)

        splitter = QSplitter(Qt.Orientation.Horizontal)
        self.left_pane = CloudPane("좌측 드라이브", self.rclone, self.build_endpoints)
        self.right_pane = CloudPane("우측 드라이브", self.rclone, self.build_endpoints)
        splitter.addWidget(self.left_pane)
        splitter.addWidget(self.right_pane)
        main_layout.addWidget(splitter, 4)

        btn_row = QHBoxLayout()
        self.btn_l2r_copy = QPushButton("좌 → 우 복사")
        self.btn_l2r_move = QPushButton("좌 → 우 이동")
        self.btn_r2l_copy = QPushButton("우 → 좌 복사")
        self.btn_r2l_move = QPushButton("우 → 좌 이동")
        self.btn_cancel = QPushButton("⛔ 전송 취소")
        self.btn_cancel.setEnabled(False)

        self.btn_l2r_copy.clicked.connect(lambda: self.start_transfer(self.left_pane, self.right_pane, False))
        self.btn_l2r_move.clicked.connect(lambda: self.start_transfer(self.left_pane, self.right_pane, True))
        self.btn_r2l_copy.clicked.connect(lambda: self.start_transfer(self.right_pane, self.left_pane, False))
        self.btn_r2l_move.clicked.connect(lambda: self.start_transfer(self.right_pane, self.left_pane, True))
        self.btn_cancel.clicked.connect(self.cancel_transfer)

        for b in (self.btn_l2r_copy, self.btn_l2r_move, self.btn_r2l_copy, self.btn_r2l_move):
            btn_row.addWidget(b)
        btn_row.addStretch()
        btn_row.addWidget(self.btn_cancel)
        main_layout.addLayout(btn_row)

        prog_row = QHBoxLayout()
        self.stage_label = QLabel("대기")
        self.stage_label.setStyleSheet(
            "padding: 2px 8px; border-radius: 10px; background: #e8f4fd; color: #1d4ed8; font-weight: bold;"
        )
        self.progress_bar = QProgressBar()
        self.status_label = QLabel("대기 중")
        self.btn_report = QPushButton("📋 검증 리포트")
        self.btn_report.setEnabled(False)
        self.btn_report.clicked.connect(self.open_report_dialog)
        prog_row.addWidget(self.stage_label)
        prog_row.addWidget(self.progress_bar, 2)
        prog_row.addWidget(self.status_label, 3)
        prog_row.addWidget(self.btn_report)
        main_layout.addLayout(prog_row)

        self.log_box = QPlainTextEdit()
        self.log_box.setReadOnly(True)
        self.log_box.setMaximumHeight(160)
        main_layout.addWidget(self.log_box, 1)

        self.left_pane.reload_endpoints(prefer_provider="gdrive")
        self.right_pane.reload_endpoints(prefer_provider="onedrive")
        self.update_disk_label()

        self.stats_timer = QTimer(self)
        self.stats_timer.timeout.connect(self.poll_stats)
        self.stats_timer.start(800)

        if open_wizard_on_start or not self.has_any_connection():
            QTimer.singleShot(150, self.open_setup_wizard)

    def has_any_connection(self) -> bool:
        try:
            remotes = {r.rstrip(":") for r in self.rclone.list_remotes()}
        except Exception:
            remotes = set()
        if remotes:
            return True
        bridges = macos_bridge.discover_local_bridges()
        return any(bridges.get(p) for p in ("gdrive", "onedrive", "icloud"))

    def open_setup_wizard(self) -> None:
        dlg = SetupWizardDialog(self.rclone, self)
        dlg.exec()
        self.on_modes_changed()
        self.update_disk_label()

    def build_endpoints(self) -> list[CloudEndpoint]:
        remotes = {r.rstrip(":") for r in self.rclone.list_remotes()}
        bridges = macos_bridge.discover_local_bridges()
        endpoints: list[CloudEndpoint] = []

        provider_titles = {
            "gdrive": "Google Drive",
            "onedrive": "OneDrive",
            "icloud": "iCloud Drive",
        }

        for prov in ("gdrive", "onedrive", "icloud"):
            mode = self.mode_combos[prov].currentData()
            remote_fs = REMOTE_MAP[prov]
            has_api = remote_fs.rstrip(":") in remotes
            local_list = bridges.get(prov, [])

            if mode == "auto":
                if prov == "icloud":
                    use_bridge = bool(local_list)
                else:
                    use_bridge = (not has_api) and bool(local_list)
            elif mode == "bridge":
                use_bridge = True
            else:
                use_bridge = False

            if use_bridge and local_list:
                for b in local_list:
                    endpoints.append(
                        CloudEndpoint(
                            key=f"{prov}:bridge:{b.name}",
                            provider=prov,
                            label=f"{b.name} (Mode B: Bridge)",
                            fs=str(b.root),
                            is_local_bridge=True,
                            local_root=b.root,
                            api_fallback_fs=remote_fs if has_api else None,
                        )
                    )
            else:
                tag = "Mode A: API" if has_api else "Mode A: 미설정"
                endpoints.append(
                    CloudEndpoint(
                        key=f"{prov}:api",
                        provider=prov,
                        label=f"{provider_titles[prov]} ({tag})",
                        fs=remote_fs,
                        is_local_bridge=False,
                        local_root=None,
                        api_fallback_fs=remote_fs if has_api else None,
                    )
                )

        return endpoints

    def on_modes_changed(self) -> None:
        self.left_pane.reload_endpoints()
        self.right_pane.reload_endpoints()

    def update_disk_label(self) -> None:
        free_bytes, total_bytes = macos_bridge.get_disk_space_bytes()
        free_gb = free_bytes / (1024 ** 3)
        self.disk_label.setText(f"Mac SSD 여유: <b>{free_gb:.1f} GB</b>")
        if not self.worker or not self.worker.isRunning():
            plan = compute_adaptive_plan(
                free_bytes=free_bytes,
                total_bytes=total_bytes,
                measured_speed_bps=self.ewma_speed_bps,
                remaining_bytes=0,
                remaining_files=0,
                disk_multiplier=1,
            )
            self.on_disk_guard_plan(plan)

    def on_disk_guard_plan(self, plan: AdaptiveDiskGuardPlan) -> None:
        batch_gb = plan.batch_limit_bytes / (1024 ** 3)
        res_gb = plan.reserve_bytes / (1024 ** 3)
        speed_txt = (
            f" · {plan.speed_bps / (1024 ** 2):.1f} MB/s" if plan.speed_measured else ""
        )
        self.auto_guard_label.setText(
            f"✨ 자동 최적화 · 배치 {batch_gb:.2f} GB · 최소여유 {res_gb:.1f} GB{speed_txt}"
        )

    def append_log(self, msg: str) -> None:
        self.log_box.appendPlainText(msg)

    def set_busy(self, busy: bool) -> None:
        for b in (self.btn_l2r_copy, self.btn_l2r_move, self.btn_r2l_copy, self.btn_r2l_move):
            b.setEnabled(not busy)
        self.btn_cancel.setEnabled(busy)
        for cb in self.mode_combos.values():
            cb.setEnabled(not busy)
        self.btn_wizard.setEnabled(not busy)

    def start_transfer(self, src_pane: CloudPane, dst_pane: CloudPane, move: bool) -> None:
        items = src_pane.selected_items()
        if not items:
            QMessageBox.information(self, "알림", "전송할 파일 또는 폴더를 먼저 선택해 주세요.")
            return
        if not src_pane.current_endpoint or not dst_pane.current_endpoint:
            return

        guard = DiskGuardConfig(
            force_evict_after_read=self.chk_force_evict.isChecked(),
            auto_fallback_mode_a=self.chk_fallback.isChecked(),
            fix_korean_filenames=self.chk_fix_korean.isChecked(),
            verify_before_delete=self.chk_verify_move.isChecked(),
            auto_tune=True,
        )

        self.set_busy(True)
        self.progress_bar.setValue(0)
        self.stage_label.setText("준비 중")
        self.worker = TransferWorker(
            rclone=self.rclone,
            src=src_pane.current_endpoint,
            dst=dst_pane.current_endpoint,
            items=items,
            dst_dir=dst_pane.current_path,
            move=move,
            guard=guard,
            initial_speed_bps=self.ewma_speed_bps,
        )
        self.worker.log_signal.connect(self.append_log)
        self.worker.progress_signal.connect(self.on_progress)
        self.worker.stage_signal.connect(self.on_stage)
        self.worker.plan_signal.connect(self.on_disk_guard_plan)
        self.worker.finished_signal.connect(self.on_finished)
        self.worker.start()

    def on_stage(self, stage: str, _detail: str) -> None:
        labels = {
            "copy": "1/4 복사 중",
            "verify": "2/4 무결성 검증",
            "sync_gate": "3/4 업로드 확인",
            "commit": "4/4 원본 정리",
            "done": "완료",
            "idle": "대기",
        }
        self.stage_label.setText(labels.get(stage, stage))

    def open_report_dialog(self) -> None:
        if not self.last_report:
            return
        dlg = VerificationReportDialog(self.last_report, self)
        dlg.exec()

    def cancel_transfer(self) -> None:
        if self.worker:
            self.append_log("⏹ 전송 취소를 요청했습니다...")
            self.worker.cancel()

    def on_progress(self, done: int, total: int, msg: str) -> None:
        self.progress_bar.setMaximum(max(1, total))
        self.progress_bar.setValue(done)
        self.status_label.setText(f"[{done}/{total}] {msg}")

    def on_finished(self, ok: bool, msg: str, report: Optional[TransferReport]) -> None:
        if self.worker and self.worker.engine.ewma_speed_bps:
            self.ewma_speed_bps = self.worker.engine.ewma_speed_bps
        self.set_busy(False)
        self.append_log(msg)
        self.status_label.setText("완료" if ok else "중단됨")
        self.left_pane.refresh()
        self.right_pane.refresh()
        self.update_disk_label()
        if report is not None and report.total_files > 0:
            self.last_report = report
            self.btn_report.setEnabled(True)
            if report.protected_count > 0:
                self.btn_report.setText(f"🛡️ 검증 리포트 (보호 {report.protected_count})")
            else:
                self.btn_report.setText(f"📋 검증 리포트 ({report.verified_count}/{report.total_files})")
            if report.verified_move_enabled or report.protected_count > 0:
                self.open_report_dialog()
        if not ok:
            QMessageBox.warning(self, "전송 결과", msg)

    def poll_stats(self) -> None:
        self.update_disk_label()
        if not self.worker or not self.worker.isRunning():
            return
        try:
            st = self.rclone.stats()
            speed = int(st.get("speed", 0))
            transferring = st.get("transferring") or []
            if transferring:
                cur = transferring[0]
                pct = cur.get("percentage", 0)
                name = Path(cur.get("name", "")).name
                self.status_label.setText(f"{name} ({pct}%) · {format_bytes(speed)}/s")
        except Exception:
            pass

    def closeEvent(self, event) -> None:
        if self.worker and self.worker.isRunning():
            self.worker.cancel()
            self.worker.wait(3000)
        self.rclone.shutdown()
        event.accept()


def main() -> None:
    parser = argparse.ArgumentParser(description="CloudBridge Mac — macOS 클라우드 간 파일 전송 앱")
    parser.add_argument(
        "--setup",
        action="store_true",
        help="실행 시 클라우드 연결 마법사 창을 자동으로 엽니다.",
    )
    args, qt_args = parser.parse_known_args(sys.argv[1:])

    rclone = RcloneClient()
    try:
        rclone.start()
    except Exception as e:
        print(f"초기화 실패: {e}")
        sys.exit(1)

    app = QApplication([sys.argv[0], *qt_args])
    app.setStyle("Fusion")
    win = MainWindow(rclone, open_wizard_on_start=args.setup)
    win.show()
    sys.exit(app.exec())


if __name__ == "__main__":
    main()
