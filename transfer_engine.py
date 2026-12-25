import threading
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable, Optional

import filename_fix
import macos_bridge
from rclone_client import FileStat, RcloneClient, join_fs_path, negotiate_common_hash

GB = 1024 ** 3
MB = 1024 ** 2
MAX_VERIFY_RETRIES = 2

HARD_MIN_RESERVE_GB = 4.0
BASE_RESERVE_RATIO = 0.04
BASE_RESERVE_MIN_GB = 10.0
BASE_RESERVE_MAX_GB = 30.0
TIGHT_DISK_RESERVE_RATIO = 0.65
DISK_BATCH_FRACTION = 0.25
TARGET_CYCLE_SECS = 60.0
WARMUP_SPEED_BPS = 20.0 * MB
MIN_EWMA_SAMPLE_BYTES = 4 * MB
MIN_VALID_SPEED_BPS = 2.0 * MB
EWMA_ALPHA = 0.4
MIN_BATCH_GB = 0.25
MAX_BATCH_GB = 16.0
MAX_FILES_PER_BRIDGE_BATCH = 150


def _validate_rel_path(path: str, allow_empty: bool = False) -> str:
    if not path:
        if allow_empty:
            return ""
        raise ValueError("경로가 비어 있습니다.")
    if path.startswith("/") or "\\" in path:
        raise ValueError("허용되지 않은 절대 경로 또는 역슬래시가 포함되어 있습니다.")
    if any(ord(c) < 0x20 or ord(c) == 0x7F for c in path):
        raise ValueError("경로에 허용되지 않은 제어 문자가 포함되어 있습니다.")
    parts = [p for p in path.split("/") if p]
    if any(p in (".", "..") for p in parts):
        raise ValueError(f"경로 순회 시퀀스가 차단되었습니다: {path}")
    if not parts and not allow_empty:
        raise ValueError("유효한 경로가 아닙니다.")
    return "/".join(parts)


def _safe_local_path(local_root: Path, rel_path: str) -> Path:
    clean = _validate_rel_path(rel_path, allow_empty=False)
    root_real = local_root.resolve()
    cur = root_real
    for seg in clean.split("/"):
        cur = cur / seg
        if cur.is_symlink():
            raise ValueError(f"보안상 심볼릭 링크 경로는 허용되지 않습니다: {cur}")
    try:
        cur.resolve(strict=False).relative_to(root_real)
    except ValueError as e:
        raise ValueError("로컬 브리지 범위를 벗어난 경로가 차단되었습니다.") from e
    return cur


@dataclass
class CloudEndpoint:
    key: str
    provider: str                     # "gdrive" | "onedrive" | "icloud"
    label: str
    fs: str
    is_local_bridge: bool = False
    local_root: Optional[Path] = None
    api_fallback_fs: Optional[str] = None


@dataclass
class TransferItem:
    name: str
    rel_path: str
    is_dir: bool
    size: int


@dataclass
class DiskGuardConfig:
    reserve_gb: float = 15.0
    batch_gb: float = 4.0
    force_evict_after_read: bool = False
    auto_fallback_mode_a: bool = True
    fix_korean_filenames: bool = True
    verify_before_delete: bool = True
    auto_tune: bool = True


@dataclass
class AdaptiveDiskGuardPlan:
    free_bytes: int
    total_bytes: int
    reserve_bytes: int
    avail_buffer_bytes: int
    batch_limit_bytes: int
    max_files_per_batch: int
    speed_bps: float
    speed_measured: bool
    disk_multiplier: int
    remaining_bytes: int
    remaining_files: int


def update_ewma_speed(prev_bps: Optional[float], num_bytes: int, elapsed_secs: float) -> Optional[float]:
    """실시간 EWMA(지수이동평균) 네트워크 처리량 갱신기 (P0-2 & BE-1: 소용량·비정상 저속 샘플 제외)."""
    if num_bytes < MIN_EWMA_SAMPLE_BYTES or elapsed_secs < 0.25:
        return prev_bps
    raw_speed = num_bytes / elapsed_secs
    if raw_speed < MIN_VALID_SPEED_BPS:
        return prev_bps
    sample = max(MIN_VALID_SPEED_BPS, min(2000.0 * MB, raw_speed))
    if prev_bps is not None and prev_bps >= MIN_VALID_SPEED_BPS:
        return EWMA_ALPHA * sample + (1.0 - EWMA_ALPHA) * prev_bps
    return sample


def compute_adaptive_plan(
    free_bytes: int,
    total_bytes: int,
    measured_speed_bps: Optional[float],
    remaining_bytes: int,
    remaining_files: int,
    disk_multiplier: int = 1,
) -> AdaptiveDiskGuardPlan:
    """Mac SSD 여유/전체 용량 + 실측 인터넷 속도(EWMA)로 최대 배치 한도·최소여유를 자동 산출합니다 (P0-2)."""
    mult = max(1, disk_multiplier)
    free_f = float(max(0, free_bytes))
    total_f = float(total_bytes) if total_bytes > 0 else max(free_f, 256.0 * GB)

    r_base = max(BASE_RESERVE_MIN_GB * GB, min(BASE_RESERVE_MAX_GB * GB, total_f * BASE_RESERVE_RATIO))
    r_tight = max(HARD_MIN_RESERVE_GB * GB, free_f * TIGHT_DISK_RESERVE_RATIO)
    reserve_bytes = int(round(max(0.0, min(r_base, r_tight))))

    avail_buffer_bytes = max(0, free_bytes - reserve_bytes) // mult
    avail_f = float(avail_buffer_bytes)
    b_disk = avail_f * DISK_BATCH_FRACTION

    if measured_speed_bps is not None and measured_speed_bps >= MIN_VALID_SPEED_BPS:
        speed_bps = measured_speed_bps
        speed_measured = True
    else:
        speed_bps = WARMUP_SPEED_BPS
        speed_measured = False

    b_net = max(MIN_BATCH_GB * GB, min(MAX_BATCH_GB * GB, speed_bps * TARGET_CYCLE_SECS))
    avg_file = (remaining_bytes / remaining_files) if (remaining_files > 0 and remaining_bytes > 0) else 0.0
    target_with_avg = max(b_net, min(avg_file * 2.0, b_disk))
    b_opt = min(b_disk, target_with_avg)

    if avail_buffer_bytes == 0:
        batch_limit_bytes = 0
    else:
        lo = min(MIN_BATCH_GB * GB, avail_f)
        hi = min(MAX_BATCH_GB * GB, avail_f)
        batch_limit_bytes = int(round(max(lo, min(hi, b_opt))))

    return AdaptiveDiskGuardPlan(
        free_bytes=free_bytes,
        total_bytes=total_bytes if total_bytes > 0 else int(total_f),
        reserve_bytes=reserve_bytes,
        avail_buffer_bytes=avail_buffer_bytes,
        batch_limit_bytes=batch_limit_bytes,
        max_files_per_batch=MAX_FILES_PER_BRIDGE_BATCH,
        speed_bps=speed_bps,
        speed_measured=speed_measured,
        disk_multiplier=mult,
        remaining_bytes=remaining_bytes,
        remaining_files=remaining_files,
    )


@dataclass
class FileTask:
    src_rel: str
    dst_rel: str
    size: int
    origin_dir: Optional[str] = None


@dataclass
class VerificationItemRecord:
    src_rel: str
    dst_rel: str
    size: int
    verified: bool
    method: str
    hash_algo: Optional[str]
    hash_short: Optional[str]
    source_action: str  # "deleted" | "protected" | "kept"
    note: str


@dataclass
class TransferReport:
    move_mode: bool
    verified_move_enabled: bool
    hash_algo: Optional[str] = None
    total_files: int = 0
    verified_count: int = 0
    hash_verified_count: int = 0
    size_verified_count: int = 0
    deleted_count: int = 0
    protected_count: int = 0
    total_bytes: int = 0
    items: list[VerificationItemRecord] = field(default_factory=list)

    def push(self, rec: VerificationItemRecord) -> None:
        self.total_files += 1
        if rec.size > 0:
            self.total_bytes += rec.size
        if rec.verified:
            self.verified_count += 1
            if rec.hash_short:
                self.hash_verified_count += 1
            else:
                self.size_verified_count += 1
        if rec.source_action == "deleted":
            self.deleted_count += 1
        elif rec.source_action == "protected":
            self.protected_count += 1
        self.items.append(rec)


@dataclass
class VerifyOutcome:
    passed: bool
    method: str
    hash_algo: Optional[str]
    hash_short: Optional[str]
    verified_size: int
    reason: str


def _short_hash(val: str) -> str:
    return val[:10]


def evaluate_stat_pair(
    src_stat: Optional[FileStat],
    dst_stat: Optional[FileStat],
    expected_algo: Optional[str],
) -> VerifyOutcome:
    """출발지·도착지 FileStat 비교 판정기 (실용형 정책: 공통 해시 있으면 해시·크기 대조, 없으면 존재·크기 검증; 가상 문서 Size<0 원본 보호)."""
    if src_stat is None:
        return VerifyOutcome(
            passed=False,
            method="검증 실패",
            hash_algo=expected_algo,
            hash_short=None,
            verified_size=-1,
            reason="출발지 파일 메타데이터 조회 실패",
        )

    if src_stat.size < 0:
        return VerifyOutcome(
            passed=False,
            method="가상 문서 보호",
            hash_algo=None,
            hash_short=None,
            verified_size=src_stat.size,
            reason="Google Docs 등 크기 미지원 가상 문서는 안전을 위해 원본을 유지합니다.",
        )

    if dst_stat is None:
        return VerifyOutcome(
            passed=False,
            method="검증 실패",
            hash_algo=expected_algo,
            hash_short=None,
            verified_size=-1,
            reason="도착지에서 파일을 찾을 수 없습니다.",
        )

    if dst_stat.is_dir:
        return VerifyOutcome(
            passed=False,
            method="검증 실패",
            hash_algo=expected_algo,
            hash_short=None,
            verified_size=-1,
            reason="도착지 경로가 파일이 아니라 디렉터리입니다.",
        )

    if dst_stat.size != src_stat.size:
        return VerifyOutcome(
            passed=False,
            method="검증 실패",
            hash_algo=expected_algo,
            hash_short=None,
            verified_size=dst_stat.size,
            reason=f"바이트 크기 불일치 (출발지 {src_stat.size} B ≠ 도착지 {dst_stat.size} B)",
        )

    if expected_algo and src_stat.hash_value and dst_stat.hash_value:
        if src_stat.hash_value.lower() == dst_stat.hash_value.lower():
            return VerifyOutcome(
                passed=True,
                method=f"{expected_algo.upper()} 일치",
                hash_algo=expected_algo,
                hash_short=_short_hash(dst_stat.hash_value),
                verified_size=dst_stat.size,
                reason=f"크기({dst_stat.size} B) 및 {expected_algo.upper()} 해시 일치",
            )
        return VerifyOutcome(
            passed=False,
            method="검증 실패",
            hash_algo=expected_algo,
            hash_short=None,
            verified_size=dst_stat.size,
            reason=(
                f"{expected_algo.upper()} 해시 불일치 "
                f"({_short_hash(src_stat.hash_value)}… ≠ {_short_hash(dst_stat.hash_value)}…)"
            ),
        )

    return VerifyOutcome(
        passed=True,
        method="크기·존재 일치 (실용형)",
        hash_algo=None,
        hash_short=None,
        verified_size=dst_stat.size,
        reason=f"파일 존재 및 바이트 크기({dst_stat.size} B) 일치 (공통 해시 미지원 조합)",
    )


class TransferEngine:
    def __init__(
        self,
        rclone: RcloneClient,
        log_cb: Callable[[str], None],
        progress_cb: Callable[[int, int, str], None],
        stage_cb: Optional[Callable[[str, str], None]] = None,
        plan_cb: Optional[Callable[[AdaptiveDiskGuardPlan], None]] = None,
        initial_speed_bps: Optional[float] = None,
    ) -> None:
        self.rclone = rclone
        self.log = log_cb
        self.progress = progress_cb
        self.stage_cb = stage_cb
        self.plan_cb = plan_cb
        self.cancel_event = threading.Event()
        self._active_jobid: Optional[int] = None
        self.last_report: Optional[TransferReport] = None
        self.ewma_speed_bps: Optional[float] = initial_speed_bps

    def _record_throughput(self, num_bytes: int, elapsed_secs: float) -> None:
        if self.cancel_event.is_set():
            return
        self.ewma_speed_bps = update_ewma_speed(self.ewma_speed_bps, num_bytes, elapsed_secs)

    def _emit_stage(self, stage: str, detail: str) -> None:
        if self.stage_cb:
            self.stage_cb(stage, detail)

    def cancel(self) -> None:
        self.cancel_event.set()
        if self._active_jobid is not None:
            self.rclone.stop_job(self._active_jobid)

    def _wait_job(self, jobid: int) -> None:
        self._active_jobid = jobid
        try:
            while not self.cancel_event.is_set():
                status = self.rclone.job_status(jobid)
                if status.get("finished"):
                    if not status.get("success", False):
                        raise RuntimeError(status.get("error") or "알 수 없는 전송 오류")
                    return
                time.sleep(0.5)
            self.rclone.stop_job(jobid)
            raise InterruptedError("사용자가 전송을 취소했습니다.")
        finally:
            self._active_jobid = None

    def _available_remotes(self) -> set[str]:
        return {r.rstrip(":") for r in self.rclone.list_remotes()}

    def _resolve_fallback_fs(
        self, ep: CloudEndpoint, remotes: set[str], guard: DiskGuardConfig
    ) -> Optional[str]:
        if not ep.is_local_bridge:
            return ep.fs
        if guard.auto_fallback_mode_a and ep.api_fallback_fs:
            if ep.api_fallback_fs.rstrip(":") in remotes:
                return ep.api_fallback_fs
        return None

    def _resolve_repaired_dst(
        self, dst_prefix: str, raw_sub: str, fix_enabled: bool, used_dsts: set[str]
    ) -> str:
        clean_sub = _validate_rel_path(raw_sub, allow_empty=False)
        if fix_enabled:
            res = filename_fix.fix_rel_path(clean_sub)
            if res.changed:
                self.log(
                    f"  ✨ 파일명 자동 보정: '{clean_sub}' → '{res.fixed}' ({', '.join(res.reasons)})"
                )
            final_sub = _validate_rel_path(res.fixed, allow_empty=False)
        else:
            final_sub = clean_sub
        combined = f"{dst_prefix}/{final_sub}".strip("/") if dst_prefix else final_sub
        deduped = filename_fix.deduplicate_dst_path(combined, used_dsts)
        if deduped != combined:
            self.log(f"  ℹ️ 보정 후 이름 충돌 방지: '{combined}' → '{deduped}'")
        return deduped

    def _expand_items(
        self,
        src: CloudEndpoint,
        items: list[TransferItem],
        dst_dir: str,
        fix_korean_filenames: bool = True,
    ) -> tuple[list[FileTask], list[str]]:
        tasks: list[FileTask] = []
        origin_dirs: list[str] = []
        used_dsts: set[str] = set()
        dst_prefix = dst_dir.strip("/")

        for item in items:
            if not item.is_dir:
                dst_rel = self._resolve_repaired_dst(
                    dst_prefix, item.name, fix_korean_filenames, used_dsts
                )
                tasks.append(
                    FileTask(
                        src_rel=item.rel_path,
                        dst_rel=dst_rel,
                        size=max(0, item.size),
                        origin_dir=None,
                    )
                )
            else:
                clean_dir = _validate_rel_path(item.rel_path, allow_empty=False)
                origin_dirs.append(clean_dir)
                self.log(f"📂 폴더 스캔 중: {clean_dir}")
                entries = self.rclone.list_dir(src.fs, clean_dir, recurse=True)
                src_base = clean_dir.strip("/")
                for e in entries:
                    if e.get("IsDir"):
                        continue
                    raw_path = e["Path"].strip("/")
                    if not raw_path:
                        continue
                    if src_base and raw_path.startswith(f"{src_base}/"):
                        src_rel = raw_path
                        inner_sub = raw_path[len(src_base) + 1 :]
                    elif src_base:
                        src_rel = f"{src_base}/{raw_path}"
                        inner_sub = raw_path
                    else:
                        src_rel = raw_path
                        inner_sub = raw_path
                    dst_rel = self._resolve_repaired_dst(
                        dst_prefix, f"{item.name}/{inner_sub}", fix_korean_filenames, used_dsts
                    )
                    tasks.append(
                        FileTask(
                            src_rel=src_rel,
                            dst_rel=dst_rel,
                            size=max(0, int(e.get("Size", 0))),
                            origin_dir=clean_dir,
                        )
                    )
        return tasks, origin_dirs

    def _verify_with_retries(
        self,
        src_fs: str,
        src_rel: str,
        dst_fs: str,
        dst_rel: str,
        common_hash: Optional[str],
        precomputed_src_stat: Optional[FileStat] = None,
    ) -> VerifyOutcome:
        src_stat = (
            precomputed_src_stat
            if precomputed_src_stat is not None
            else self.rclone.stat_file(src_fs, src_rel, common_hash)
        )
        dst_stat = self.rclone.stat_file(dst_fs, dst_rel, common_hash)
        last_outcome = evaluate_stat_pair(src_stat, dst_stat, common_hash)

        if last_outcome.passed or last_outcome.method == "가상 문서 보호":
            return last_outcome

        fname = Path(dst_rel).name
        for attempt in range(1, MAX_VERIFY_RETRIES + 1):
            if self.cancel_event.is_set():
                raise InterruptedError("사용자가 전송을 취소했습니다.")
            self.log(
                f"  🔁 [{fname}] 검증 불일치({last_outcome.reason}) — "
                f"재복사 및 재검증 ({attempt}/{MAX_VERIFY_RETRIES})..."
            )
            jobid = self.rclone.copy_file(src_fs, src_rel, dst_fs, dst_rel)
            self._wait_job(jobid)
            dst_stat = self.rclone.stat_file(dst_fs, dst_rel, common_hash)
            last_outcome = evaluate_stat_pair(src_stat, dst_stat, common_hash)
            if last_outcome.passed:
                break

        return last_outcome

    def _cleanup_empty_source_dirs(
        self,
        src_fs: str,
        origin_dirs: list[str],
        dir_protected_counts: dict[str, int],
    ) -> None:
        for d in origin_dirs:
            protected = dir_protected_counts.get(d, 0)
            if protected > 0:
                self.log(
                    f"  🛡️ 폴더 '{d}' 내 미검증/보호 파일({protected}건)이 있어 원본 폴더를 유지합니다."
                )
                continue
            try:
                self.rclone.rmdirs(src_fs, d, leave_root=False)
                self.log(f"  🧹 빈 원본 폴더 정리 완료: {d}")
            except Exception as e:
                self.log(f"  ℹ️ 빈 원본 폴더 정리 생략({d}): {e}")

    def run(
        self,
        src: CloudEndpoint,
        dst: CloudEndpoint,
        items: list[TransferItem],
        dst_dir: str,
        move: bool,
        guard: DiskGuardConfig,
    ) -> TransferReport:
        self.cancel_event.clear()
        op_name = "이동" if move else "복사"
        dst_prefix = _validate_rel_path(dst_dir, allow_empty=True)
        for item in items:
            if "/" in item.name or "\\" in item.name:
                raise ValueError(f"허용되지 않은 파일명입니다: {item.name}")
            clean_src = _validate_rel_path(item.rel_path, allow_empty=False)
            cand_dst = f"{dst_prefix}/{item.name}" if dst_prefix else item.name
            if src.fs.rstrip("/") == dst.fs.rstrip("/") and clean_src == cand_dst.strip("/"):
                raise ValueError("출발지와 도착지 경로가 동일합니다. 다른 폴더나 드라이브를 선택해 주세요.")

        ewma_before_run = self.ewma_speed_bps
        verified_move = move and guard.verify_before_delete

        self.log(
            f"🚀 [{src.label} → {dst.label}] {len(items)}개 항목 "
            f"{'무손실 검증 ' if verified_move else ''}{op_name} 시작"
        )

        common_hash: Optional[str] = None
        if verified_move:
            src_h = self.rclone.fs_hashes(src.fs)
            dst_h = self.rclone.fs_hashes(dst.fs)
            common_hash = negotiate_common_hash(src_h, dst_h)
            if common_hash:
                self.log(
                    f"🔎 [사전 점검] 공통 해시 알고리즘 선택: {common_hash.upper()} (바이트 무결성 검증 활성)"
                )
            else:
                self.log(
                    "🔎 [사전 점검] 공통 해시 미지원 API 조합 → 크기·존재 실용형 무결성 검증 모드 적용"
                )

        report = TransferReport(
            move_mode=move,
            verified_move_enabled=verified_move,
            hash_algo=common_hash,
        )
        self.last_report = report

        try:
            # P0-4 & BE-7: 로컬 브리지(같은 iCloud 포함)가 관여하면 항상 _run_bridged 경로로 검증·Sync Gate·Evict 수행
            if not src.is_local_bridge and not dst.is_local_bridge:
                if verified_move:
                    self._run_verified_direct_move(
                        src, dst, items, dst_dir, guard.fix_korean_filenames, common_hash, report
                    )
                else:
                    self._run_direct(
                        src, dst, items, dst_dir, move, guard.fix_korean_filenames, report
                    )
                self.log(f"✅ 모든 {op_name} 작업이 완료되었습니다.")
                return report

            tasks, origin_dirs = self._expand_items(src, items, dst_dir, guard.fix_korean_filenames)
            empty_dirs = [it for it in items if it.is_dir]
            if not tasks and not empty_dirs:
                raise RuntimeError("전송할 파일 또는 폴더가 없습니다.")

            # P0-3 & BE-7: 빈 폴더 생성 및 도착지 확인
            dst_prefix_clean = dst_dir.strip("/")
            for it in empty_dirs:
                target_name = (
                    filename_fix.fix_segment(it.name).fixed if guard.fix_korean_filenames else it.name
                )
                target_rel = f"{dst_prefix_clean}/{target_name}".strip("/") if dst_prefix_clean else target_name
                if dst.is_local_bridge and dst.local_root:
                    _safe_local_path(dst.local_root, target_rel).mkdir(parents=True, exist_ok=True)
                self.rclone.mkdir(dst.fs, target_rel)
                st = self.rclone.stat_any(dst.fs, target_rel)
                if st is None or not st.is_dir:
                    raise RuntimeError(f"도착지 빈 폴더 생성 확인 실패: {target_rel}")
                if not any(t.origin_dir == it.rel_path for t in tasks):
                    report.push(
                        VerificationItemRecord(
                            src_rel=it.rel_path,
                            dst_rel=target_rel,
                            size=0,
                            verified=verified_move,
                            method="빈 폴더 생성 완료",
                            hash_algo=None,
                            hash_short=None,
                            source_action="deleted" if move else "kept",
                            note="도착지 빈 폴더 생성 및 존재 확인 완료",
                        )
                    )

            if not tasks:
                if move:
                    self._cleanup_empty_source_dirs(src.fs, origin_dirs, {})
                self.log(f"✅ 모든 {op_name} 작업이 완료되었습니다.")
                return report

            total_bytes = sum(t.size for t in tasks)
            self.log(f"총 {len(tasks)}개 파일 ({total_bytes / GB:.2f} GB) 감지됨")
            self._run_bridged(src, dst, tasks, origin_dirs, move, guard, common_hash, report)
            self.log(f"✅ 모든 {op_name} 작업이 완료되었습니다.")
            return report
        except BaseException:
            # BE-1 & BE-7: 취소·실패 시 속도 샘플 오염 복구
            self.ewma_speed_bps = ewma_before_run
            raise
        finally:
            self._emit_stage("done", "작업 완료")

    def _run_verified_direct_move(
        self,
        src: CloudEndpoint,
        dst: CloudEndpoint,
        items: list[TransferItem],
        dst_dir: str,
        fix_korean_filenames: bool,
        common_hash: Optional[str],
        report: TransferReport,
    ) -> None:
        tasks, origin_dirs = self._expand_items(src, items, dst_dir, fix_korean_filenames)
        if not tasks:
            self.log("이동할 파일이 없습니다.")
            return

        total = len(tasks)
        total_bytes = sum(t.size for t in tasks)
        self.log(
            f"📋 [무손실 검증 이동] 총 {total}개 파일 ({total_bytes / GB:.2f} GB) — 2-Phase Commit 시작"
        )

        # Phase 1: Copy-Only
        self._emit_stage("copy", f"1단계: 전체 파일 복사 중 (0/{total})")
        copied_tasks: list[tuple[FileTask, Optional[FileStat]]] = []
        for idx, task in enumerate(tasks):
            if self.cancel_event.is_set():
                raise InterruptedError("사용자가 전송을 취소했습니다. (원본 파일은 삭제되지 않았습니다.)")
            fname = Path(task.dst_rel).name
            self.progress(idx, total, f"[1/3 복사] {fname}")
            try:
                src_stat = self.rclone.stat_file(src.fs, task.src_rel, common_hash)
            except Exception:
                src_stat = None
            t0 = time.monotonic()
            jobid = self.rclone.copy_file(src.fs, task.src_rel, dst.fs, task.dst_rel)
            self._wait_job(jobid)
            self._record_throughput(task.size, time.monotonic() - t0)
            copied_tasks.append((task, src_stat))
        self.log(f"  ✓ 1단계 복사 완료 ({total}/{total}개)")

        # Phase 2: Full Integrity Verification Gate
        self._emit_stage("verify", f"2단계: 도착지 무결성 검증 중 (0/{total})")
        verified_list: list[tuple[FileTask, VerifyOutcome]] = []
        dir_protected_counts: dict[str, int] = {}

        for idx, (task, src_stat) in enumerate(copied_tasks):
            if self.cancel_event.is_set():
                raise InterruptedError("검증 중 사용자가 취소했습니다. (원본 파일은 안전하게 보존되었습니다.)")
            fname = Path(task.dst_rel).name
            self.progress(idx, total, f"[2/3 무결성 검증] {fname}")
            outcome = self._verify_with_retries(
                src.fs, task.src_rel, dst.fs, task.dst_rel, common_hash, precomputed_src_stat=src_stat
            )
            if outcome.passed:
                h_disp = f" ({outcome.hash_short}…)" if outcome.hash_short else ""
                self.log(f"  🔍 [검증 통과] {fname} — {outcome.method}{h_disp}")
            else:
                if task.origin_dir:
                    dir_protected_counts[task.origin_dir] = dir_protected_counts.get(task.origin_dir, 0) + 1
                self.log(
                    f"  🛡️ [원본 보호] {fname} — {outcome.method} ({outcome.reason}) → 출발지 원본을 삭제하지 않습니다."
                )
            verified_list.append((task, outcome))

        # Phase 3: Safe Commit (검증 통과 파일만 원본 삭제)
        self._emit_stage("commit", "3단계: 검증 통과 파일의 원본 정리 중...")
        for idx, (task, outcome) in enumerate(verified_list):
            fname = Path(task.dst_rel).name
            if outcome.passed:
                if self.cancel_event.is_set():
                    if task.origin_dir:
                        dir_protected_counts[task.origin_dir] = dir_protected_counts.get(task.origin_dir, 0) + 1
                    report.push(
                        VerificationItemRecord(
                            src_rel=task.src_rel,
                            dst_rel=task.dst_rel,
                            size=outcome.verified_size,
                            verified=True,
                            method=outcome.method,
                            hash_algo=outcome.hash_algo,
                            hash_short=outcome.hash_short,
                            source_action="protected",
                            note="취소 요청으로 원본 삭제 생략",
                        )
                    )
                    continue
                self.progress(idx, total, f"[3/3 원본 정리] {fname}")
                try:
                    self.rclone.delete_file(src.fs, task.src_rel)
                    self.log(f"  🗑️ 검증 확인 후 원본 삭제 완료: {task.src_rel}")
                    report.push(
                        VerificationItemRecord(
                            src_rel=task.src_rel,
                            dst_rel=task.dst_rel,
                            size=outcome.verified_size,
                            verified=True,
                            method=outcome.method,
                            hash_algo=outcome.hash_algo,
                            hash_short=outcome.hash_short,
                            source_action="deleted",
                            note=outcome.reason,
                        )
                    )
                except Exception as e:
                    if task.origin_dir:
                        dir_protected_counts[task.origin_dir] = dir_protected_counts.get(task.origin_dir, 0) + 1
                    self.log(f"  ⚠️ 원본 삭제 실패(도착지 사본은 안전): {task.src_rel} ({e})")
                    report.push(
                        VerificationItemRecord(
                            src_rel=task.src_rel,
                            dst_rel=task.dst_rel,
                            size=outcome.verified_size,
                            verified=True,
                            method=outcome.method,
                            hash_algo=outcome.hash_algo,
                            hash_short=outcome.hash_short,
                            source_action="protected",
                            note=f"원본 삭제 오류: {e}",
                        )
                    )
            else:
                report.push(
                    VerificationItemRecord(
                        src_rel=task.src_rel,
                        dst_rel=task.dst_rel,
                        size=max(outcome.verified_size, task.size),
                        verified=False,
                        method=outcome.method,
                        hash_algo=outcome.hash_algo,
                        hash_short=None,
                        source_action="protected",
                        note=outcome.reason,
                    )
                )
            self.progress(idx + 1, total, f"완료: {fname}")

        self._cleanup_empty_source_dirs(src.fs, origin_dirs, dir_protected_counts)

    def _run_direct(
        self,
        src: CloudEndpoint,
        dst: CloudEndpoint,
        items: list[TransferItem],
        dst_dir: str,
        move: bool,
        fix_korean_filenames: bool = True,
        report: Optional[TransferReport] = None,
    ) -> None:
        total = len(items)
        dst_prefix = dst_dir.strip("/")
        used_dsts: set[str] = set()
        self._emit_stage("copy", "직접 전송 진행 중...")

        for idx, item in enumerate(items, 1):
            if self.cancel_event.is_set():
                raise InterruptedError("사용자 취소")
            self.progress(idx - 1, total, f"직접 전송 중: {item.name}")
            if item.is_dir:
                inner_entries: list[tuple[str, str, int]] = []
                inner_needs_fix = False
                if fix_korean_filenames:
                    try:
                        entries = self.rclone.list_dir(src.fs, item.rel_path, recurse=True)
                        src_base = item.rel_path.strip("/")
                        for e in entries:
                            if e.get("IsDir"):
                                continue
                            raw_path = e["Path"].strip("/")
                            if not raw_path:
                                continue
                            if src_base and raw_path.startswith(f"{src_base}/"):
                                src_rel = raw_path
                                inner_sub = raw_path[len(src_base) + 1 :]
                            elif src_base:
                                src_rel = f"{src_base}/{raw_path}"
                                inner_sub = raw_path
                            else:
                                src_rel = raw_path
                                inner_sub = raw_path
                            if filename_fix.fix_rel_path(inner_sub).changed:
                                inner_needs_fix = True
                            inner_entries.append((src_rel, inner_sub, max(0, int(e.get("Size", 0)))))
                    except Exception:
                        pass

                if inner_needs_fix and inner_entries:
                    self.log(
                        f"✨ 폴더 '{item.name}' 내부에 깨진/NFD 파일명이 있어 파일 단위로 보정 전송합니다 ({len(inner_entries)}개)."
                    )
                    for f_idx, (src_rel, sub, sz) in enumerate(inner_entries, 1):
                        if self.cancel_event.is_set():
                            raise InterruptedError("사용자 취소")
                        dst_rel = self._resolve_repaired_dst(
                            dst_prefix, f"{item.name}/{sub}", True, used_dsts
                        )
                        self.progress(f_idx - 1, len(inner_entries), f"보정 직접 전송 중: {Path(dst_rel).name}")
                        jobid = (
                            self.rclone.move_file(src.fs, src_rel, dst.fs, dst_rel)
                            if move
                            else self.rclone.copy_file(src.fs, src_rel, dst.fs, dst_rel)
                        )
                        self._wait_job(jobid)
                        if report:
                            report.push(
                                VerificationItemRecord(
                                    src_rel=src_rel,
                                    dst_rel=dst_rel,
                                    size=sz,
                                    verified=True,
                                    method="전송 완료",
                                    hash_algo=None,
                                    hash_short=None,
                                    source_action="deleted" if move else "kept",
                                    note="직접 전송 완료",
                                )
                            )
                    self.log(f"  ✓ 폴더 보정 전송 완료: {item.name}")
                    self.progress(idx, total, f"완료: {item.name}")
                    continue

                dst_rel = self._resolve_repaired_dst(
                    dst_prefix, item.name, fix_korean_filenames, used_dsts
                )
                src_full = join_fs_path(src.fs, item.rel_path)
                dst_full = join_fs_path(dst.fs, dst_rel)
                if not inner_entries:
                    self.rclone.mkdir(dst.fs, dst_rel)
                    st = self.rclone.stat_any(dst.fs, dst_rel)
                    if st is None or not st.is_dir:
                        raise RuntimeError(f"도착지 빈 폴더 생성 확인 실패: {dst_rel}")
                    if move:
                        self._cleanup_empty_source_dirs(src.fs, [item.rel_path], {})
                else:
                    jobid = (
                        self.rclone.move_dir(src_full, dst_full)
                        if move
                        else self.rclone.copy_dir(src_full, dst_full)
                    )
                    self._wait_job(jobid)
                if report:
                    report.push(
                        VerificationItemRecord(
                            src_rel=item.rel_path,
                            dst_rel=dst_rel,
                            size=item.size,
                            verified=True,
                            method="빈 폴더 생성 완료" if not inner_entries else "폴더 전송 완료",
                            hash_algo=None,
                            hash_short=None,
                            source_action="deleted" if move else "kept",
                            note="직접 폴더 전송 및 존재 확인 완료",
                        )
                    )
            else:
                dst_rel = self._resolve_repaired_dst(
                    dst_prefix, item.name, fix_korean_filenames, used_dsts
                )
                jobid = (
                    self.rclone.move_file(src.fs, item.rel_path, dst.fs, dst_rel)
                    if move
                    else self.rclone.copy_file(src.fs, item.rel_path, dst.fs, dst_rel)
                )
                self._wait_job(jobid)
                st = self.rclone.stat_file(dst.fs, dst_rel, None)
                if st is None or st.is_dir or (st.size >= 0 and st.size != item.size):
                    raise RuntimeError(f"도착 파일 크기 확인 실패: {dst_rel}")
                if report:
                    report.push(
                        VerificationItemRecord(
                            src_rel=item.rel_path,
                            dst_rel=dst_rel,
                            size=item.size,
                            verified=True,
                            method="전송 완료 · 크기 확인",
                            hash_algo=None,
                            hash_short=None,
                            source_action="deleted" if move else "kept",
                            note="직접 전송 및 크기 확인 완료",
                        )
                    )
            self.log(f"  ✓ 완료: {item.name}")
            self.progress(idx, total, f"완료: {item.name}")

    def _make_next_batch(
        self, queue: list[FileTask], guard: DiskGuardConfig, disk_multiplier: int
    ) -> tuple[list[FileTask], Optional[FileTask]]:
        free_bytes, total_bytes = macos_bridge.get_disk_space_bytes()
        remaining_bytes = sum(t.size for t in queue)
        remaining_files = len(queue)

        if guard.auto_tune:
            plan = compute_adaptive_plan(
                free_bytes=free_bytes,
                total_bytes=total_bytes,
                measured_speed_bps=self.ewma_speed_bps,
                remaining_bytes=remaining_bytes,
                remaining_files=remaining_files,
                disk_multiplier=disk_multiplier,
            )
            if self.plan_cb:
                self.plan_cb(plan)
            speed_tag = (
                f"실측 {plan.speed_bps / MB:.1f} MB/s"
                if plan.speed_measured
                else f"초기 탐색 {plan.speed_bps / MB:.0f} MB/s"
            )
            self.log(
                f"🧠 [자동 Disk Guard] SSD {plan.free_bytes / GB:.1f}/{plan.total_bytes / GB:.0f} GB · "
                f"{speed_tag} · 잔여 {plan.remaining_bytes / GB:.2f} GB ({plan.remaining_files}개, ×{plan.disk_multiplier}) "
                f"→ 최적 배치 {plan.batch_limit_bytes / GB:.2f} GB | 최소여유 {plan.reserve_bytes / GB:.1f} GB"
            )
            avail_buffer = plan.avail_buffer_bytes
            batch_limit = plan.batch_limit_bytes
            max_files = plan.max_files_per_batch
        else:
            reserve_bytes = int(guard.reserve_gb * GB)
            avail_buffer = max(0, free_bytes - reserve_bytes) // disk_multiplier
            batch_limit = min(int(guard.batch_gb * GB), avail_buffer)
            max_files = MAX_FILES_PER_BRIDGE_BATCH
            self.log(
                f"💾 SSD 여유: {free_bytes / GB:.2f} GB | "
                f"실효 배치 한도(×{disk_multiplier}): {batch_limit / GB:.2f} GB"
            )

        if not queue:
            return [], None

        if queue[0].size > avail_buffer:
            return [], queue.pop(0)

        batch: list[FileTask] = []
        acc = 0
        while queue:
            nxt = queue[0]
            if batch and (acc + nxt.size > batch_limit or len(batch) >= max_files):
                break
            batch.append(queue.pop(0))
            acc += nxt.size
            if acc >= batch_limit or len(batch) >= max_files:
                break
        return batch, None

    def _try_evict(self, path: Path, provider: str, role: str = "도착지") -> None:
        ok, err = macos_bridge.evict_local_copy(path)
        if ok:
            self.log(f"  🧹 {role} Mac 로컬 사본 비우기 완료: {path.name}")
        elif provider in ("onedrive", "gdrive"):
            self.log(
                f"  ℹ️ [{path.name}] 서드파티 클라우드는 macOS 정책상 자동 Mac 로컬 사본 비우기가 제한됩니다 "
                "(필요 시 Finder에서 '공간 확보' 클릭)"
            )
        else:
            self.log(f"  ℹ️ {role} Mac 로컬 사본 비우기 생략({path.name}): {err}")

    def _run_bridged(
        self,
        src: CloudEndpoint,
        dst: CloudEndpoint,
        tasks: list[FileTask],
        origin_dirs: list[str],
        move: bool,
        guard: DiskGuardConfig,
        common_hash: Optional[str],
        report: TransferReport,
    ) -> None:
        queue = list(tasks)
        total = len(tasks)
        done = 0
        disk_multiplier = 2 if (src.is_local_bridge and dst.is_local_bridge) else 1
        verify_move = move and guard.verify_before_delete
        dir_protected_counts: dict[str, int] = {}
        remotes = self._available_remotes()

        while queue:
            if self.cancel_event.is_set():
                raise InterruptedError("사용자 취소")

            batch, oversized = self._make_next_batch(queue, guard, disk_multiplier)

            if oversized is not None:
                fb_src = self._resolve_fallback_fs(src, remotes, guard)
                fb_dst = self._resolve_fallback_fs(dst, remotes, guard)
                if fb_src and fb_dst:
                    ov_name = Path(oversized.dst_rel).name
                    self.log(
                        f"⚠️ [{oversized.src_rel}] ({oversized.size / GB:.2f} GB) SSD 버퍼 초과 "
                        f"→ Mode A({fb_src} → {fb_dst}) 자동 우회"
                    )
                    self._emit_stage("copy", f"Mode A 자동 우회 복사: {ov_name}")
                    if verify_move:
                        fb_hash = negotiate_common_hash(
                            self.rclone.fs_hashes(fb_src), self.rclone.fs_hashes(fb_dst)
                        )
                        try:
                            src_stat = self.rclone.stat_file(fb_src, oversized.src_rel, fb_hash)
                        except Exception:
                            src_stat = None
                        jobid = self.rclone.copy_file(fb_src, oversized.src_rel, fb_dst, oversized.dst_rel)
                        self._wait_job(jobid)

                        self._emit_stage("verify", f"Mode A 우회 무결성 검증: {ov_name}")
                        outcome = self._verify_with_retries(
                            fb_src,
                            oversized.src_rel,
                            fb_dst,
                            oversized.dst_rel,
                            fb_hash,
                            precomputed_src_stat=src_stat,
                        )
                        if outcome.passed:
                            self._emit_stage("commit", f"검증 통과 후 원본 삭제: {ov_name}")
                            try:
                                self.rclone.delete_file(fb_src, oversized.src_rel)
                                self.log(f"  🔍 [검증 통과·삭제] {ov_name} — {outcome.method}")
                                report.push(
                                    VerificationItemRecord(
                                        src_rel=oversized.src_rel,
                                        dst_rel=oversized.dst_rel,
                                        size=outcome.verified_size,
                                        verified=True,
                                        method=outcome.method,
                                        hash_algo=outcome.hash_algo,
                                        hash_short=outcome.hash_short,
                                        source_action="deleted",
                                        note=f"Mode A 우회 — {outcome.reason}",
                                    )
                                )
                            except Exception as e:
                                if oversized.origin_dir:
                                    dir_protected_counts[oversized.origin_dir] = (
                                        dir_protected_counts.get(oversized.origin_dir, 0) + 1
                                    )
                                self.log(f"  ⚠️ 원본 삭제 실패(도착지 사본은 안전): {oversized.src_rel} ({e})")
                                report.push(
                                    VerificationItemRecord(
                                        src_rel=oversized.src_rel,
                                        dst_rel=oversized.dst_rel,
                                        size=outcome.verified_size,
                                        verified=True,
                                        method=outcome.method,
                                        hash_algo=outcome.hash_algo,
                                        hash_short=outcome.hash_short,
                                        source_action="protected",
                                        note=f"Mode A 우회 원본 삭제 오류: {e}",
                                    )
                                )
                        else:
                            if oversized.origin_dir:
                                dir_protected_counts[oversized.origin_dir] = (
                                    dir_protected_counts.get(oversized.origin_dir, 0) + 1
                                )
                            self.log(f"  🛡️ [원본 보호] {ov_name} — {outcome.reason}")
                            report.push(
                                VerificationItemRecord(
                                    src_rel=oversized.src_rel,
                                    dst_rel=oversized.dst_rel,
                                    size=oversized.size,
                                    verified=False,
                                    method=outcome.method,
                                    hash_algo=outcome.hash_algo,
                                    hash_short=None,
                                    source_action="protected",
                                    note=outcome.reason,
                                )
                            )
                    else:
                        jobid = (
                            self.rclone.move_file(fb_src, oversized.src_rel, fb_dst, oversized.dst_rel)
                            if move
                            else self.rclone.copy_file(fb_src, oversized.src_rel, fb_dst, oversized.dst_rel)
                        )
                        self._wait_job(jobid)
                        report.push(
                            VerificationItemRecord(
                                src_rel=oversized.src_rel,
                                dst_rel=oversized.dst_rel,
                                size=oversized.size,
                                verified=True,
                                method="Mode A 우회 완료",
                                hash_algo=None,
                                hash_short=None,
                                source_action="deleted" if move else "kept",
                                note="초대용량 Mode A 우회",
                            )
                        )
                    done += 1
                    self.progress(done, total, f"Mode A 우회 완료: {ov_name}")
                    continue

                raise RuntimeError(
                    f"파일 '{oversized.src_rel}'({oversized.size / GB:.2f} GB)이 남은 SSD 안전 버퍼를 초과하며, "
                    "우회할 Mode A(Rclone API) 리모트가 없습니다. SSD 여유 공간을 확보하거나 "
                    "'SSD 최소 여유' 설정을 조정해 주세요."
                )

            self.log(f"📦 배치 시작: {len(batch)}개 파일 ({sum(t.size for t in batch) / GB:.2f} GB)")

            # Case 1: 로컬 브리지(Mode B) → 원격 API(Mode A)
            if src.is_local_bridge and not dst.is_local_bridge:
                assert src.local_root is not None
                batch_t0 = time.monotonic()
                batch_bytes_done = 0
                for task in batch:
                    src_local = _safe_local_path(src.local_root, task.src_rel)
                    fname = Path(task.dst_rel).name
                    was_local = macos_bridge.is_downloaded_locally(src_local)

                    self._emit_stage("copy", f"원격 업로드 중: {fname}")
                    self.progress(done, total, f"업로드 중: {fname}")

                    if verify_move:
                        # 1) 복사 전용 (이 과정에서 dataless 파일이 자연스럽게 로컬에 Hydrate됨)
                        ft0 = time.monotonic()
                        jobid = self.rclone.copy_file(src.fs, task.src_rel, dst.fs, task.dst_rel)
                        self._wait_job(jobid)
                        batch_bytes_done += task.size
                        self._record_throughput(task.size, time.monotonic() - ft0)

                        # 2) Evict 전에 로컬 SSD 해시 + 원격 서버 stat 해시 대조 (재다운로드 0!)
                        self._emit_stage("verify", f"로컬↔원격 해시 검증 중: {fname}")
                        self.progress(done, total, f"해시 무결성 검증 중: {fname}")
                        outcome = self._verify_with_retries(
                            src.fs, task.src_rel, dst.fs, task.dst_rel, common_hash
                        )

                        if outcome.passed:
                            h_disp = f" ({outcome.hash_short}…)" if outcome.hash_short else ""
                            self.log(f"  🔍 [검증 통과] {fname} — {outcome.method}{h_disp}")
                            self._emit_stage("commit", f"검증 완료 후 원본 삭제: {fname}")
                            try:
                                self.rclone.delete_file(src.fs, task.src_rel)
                                self.log(f"  🗑️ 검증 확인 후 원본 삭제 완료: {task.src_rel}")
                                report.push(
                                    VerificationItemRecord(
                                        src_rel=task.src_rel,
                                        dst_rel=task.dst_rel,
                                        size=outcome.verified_size,
                                        verified=True,
                                        method=outcome.method,
                                        hash_algo=outcome.hash_algo,
                                        hash_short=outcome.hash_short,
                                        source_action="deleted",
                                        note=outcome.reason,
                                    )
                                )
                            except Exception as e:
                                if task.origin_dir:
                                    dir_protected_counts[task.origin_dir] = (
                                        dir_protected_counts.get(task.origin_dir, 0) + 1
                                    )
                                self.log(f"  ⚠️ 원본 삭제 실패(도착지 사본은 안전): {task.src_rel} ({e})")
                                report.push(
                                    VerificationItemRecord(
                                        src_rel=task.src_rel,
                                        dst_rel=task.dst_rel,
                                        size=outcome.verified_size,
                                        verified=True,
                                        method=outcome.method,
                                        hash_algo=outcome.hash_algo,
                                        hash_short=outcome.hash_short,
                                        source_action="protected",
                                        note=f"원본 삭제 오류: {e}",
                                    )
                                )
                        else:
                            if task.origin_dir:
                                dir_protected_counts[task.origin_dir] = (
                                    dir_protected_counts.get(task.origin_dir, 0) + 1
                                )
                            self.log(
                                f"  🛡️ [원본 보호] {fname} — {outcome.method} ({outcome.reason}) → 출발지 원본 보존"
                            )
                            if (not was_local) or guard.force_evict_after_read:
                                self._try_evict(src_local, src.provider, "출발지")
                            report.push(
                                VerificationItemRecord(
                                    src_rel=task.src_rel,
                                    dst_rel=task.dst_rel,
                                    size=max(outcome.verified_size, task.size),
                                    verified=False,
                                    method=outcome.method,
                                    hash_algo=outcome.hash_algo,
                                    hash_short=None,
                                    source_action="protected",
                                    note=outcome.reason,
                                )
                            )
                    else:
                        ft0 = time.monotonic()
                        jobid = (
                            self.rclone.move_file(src.fs, task.src_rel, dst.fs, task.dst_rel)
                            if move
                            else self.rclone.copy_file(src.fs, task.src_rel, dst.fs, task.dst_rel)
                        )
                        self._wait_job(jobid)
                        batch_bytes_done += task.size
                        self._record_throughput(task.size, time.monotonic() - ft0)

                        if (not move) and (not was_local or guard.force_evict_after_read):
                            self._try_evict(src_local, src.provider, "출발지")

                        report.push(
                            VerificationItemRecord(
                                src_rel=task.src_rel,
                                dst_rel=task.dst_rel,
                                size=task.size,
                                verified=True,
                                method="업로드 완료",
                                hash_algo=None,
                                hash_short=None,
                                source_action="deleted" if move else "kept",
                                note="로컬 브리지 → 원격 전송 완료",
                            )
                        )

                    done += 1
                    self.progress(done, total, f"완료: {fname}")
                self._record_throughput(batch_bytes_done, time.monotonic() - batch_t0)
                time.sleep(0.5)
                continue

            # Case 2: 타 클라우드(또는 브리지) → 로컬 브리지 (로컬 해시 검증 + Sync Gate + 안정화 재확인)
            assert dst.local_root is not None
            written_records: list[tuple[FileTask, Path, Optional[VerifyOutcome]]] = []
            c2_t0 = time.monotonic()
            c2_bytes_done = 0

            for task in batch:
                src_local = (
                    _safe_local_path(src.local_root, task.src_rel)
                    if (src.is_local_bridge and src.local_root)
                    else None
                )
                was_src_local = macos_bridge.is_downloaded_locally(src_local) if src_local else True

                dst_local = _safe_local_path(dst.local_root, task.dst_rel)
                dst_local.parent.mkdir(parents=True, exist_ok=True)
                dst_name = dst_local.name

                pre_src_stat: Optional[FileStat] = None
                if verify_move and not src.is_local_bridge:
                    try:
                        pre_src_stat = self.rclone.stat_file(src.fs, task.src_rel, common_hash)
                    except Exception:
                        pre_src_stat = None

                self._emit_stage("copy", f"로컬 브리지 수신 중: {dst_name}")
                self.progress(done, total, f"로컬 브리지 수신 중: {dst_name}")
                ft0 = time.monotonic()
                jobid = self.rclone.copy_file(src.fs, task.src_rel, dst.fs, task.dst_rel)
                self._wait_job(jobid)
                c2_bytes_done += task.size
                self._record_throughput(task.size, time.monotonic() - ft0)

                local_verify: Optional[VerifyOutcome] = None
                if verify_move:
                    self._emit_stage("verify", f"로컬 사본 해시 검증 중: {dst_name}")
                    self.progress(done, total, f"로컬 사본 무결성 검증 중: {dst_name}")
                    outcome = self._verify_with_retries(
                        src.fs,
                        task.src_rel,
                        dst.fs,
                        task.dst_rel,
                        common_hash,
                        precomputed_src_stat=pre_src_stat,
                    )
                    if outcome.passed:
                        h_disp = f" ({outcome.hash_short}…)" if outcome.hash_short else ""
                        self.log(f"  🔍 [로컬 검증 통과] {dst_name} — {outcome.method}{h_disp}")
                    else:
                        self.log(
                            f"  🛡️ [원본 보호] {dst_name} 로컬 사본 검증 실패({outcome.reason}) → 원본 삭제를 차단합니다."
                        )
                    local_verify = outcome

                # 출발지 Evict는 해시 검증이 끝난 뒤에만 수행
                if src_local and (not move) and (not was_src_local or guard.force_evict_after_read):
                    self._try_evict(src_local, src.provider, "출발지")

                written_records.append((task, dst_local, local_verify))

            self._record_throughput(c2_bytes_done, time.monotonic() - c2_t0)
            self._emit_stage("sync_gate", f"[{dst.label}] 클라우드 서버 업로드 완료 대기 중...")
            self.log(f"🔒 Sync Gate: [{dst.label}] 클라우드 서버 업로드 완료 대기 중...")
            for task, dst_local, local_verify in written_records:
                dst_name = dst_local.name
                self.progress(done, total, f"클라우드 업로드 확인 중: {dst_name}")
                result = macos_bridge.wait_until_uploaded(
                    dst_local, self.cancel_event, log_cb=self.log
                )
                if result == "cancelled":
                    raise InterruptedError("사용자 취소")
                if result == "timeout":
                    raise RuntimeError(f"클라우드 업로드 확인 시간 초과: {dst_name}")

                if result == "uploaded":
                    if move:
                        if local_verify is not None and not local_verify.passed:
                            if task.origin_dir:
                                dir_protected_counts[task.origin_dir] = (
                                    dir_protected_counts.get(task.origin_dir, 0) + 1
                                )
                            report.push(
                                VerificationItemRecord(
                                    src_rel=task.src_rel,
                                    dst_rel=task.dst_rel,
                                    size=max(local_verify.verified_size, task.size),
                                    verified=False,
                                    method=local_verify.method,
                                    hash_algo=local_verify.hash_algo,
                                    hash_short=None,
                                    source_action="protected",
                                    note=local_verify.reason,
                                )
                            )
                            done += 1
                            self.progress(done, total, f"원본 보호: {dst_name}")
                            continue

                        stability_ok = True
                        if verify_move:
                            time.sleep(0.8)
                            expected_sz = (
                                local_verify.verified_size if local_verify is not None else task.size
                            )
                            try:
                                st = self.rclone.stat_file(dst.fs, task.dst_rel, None)
                                if st is None or st.is_dir or (expected_sz >= 0 and st.size != expected_sz):
                                    stability_ok = False
                            except Exception:
                                stability_ok = False

                        if not stability_ok:
                            if task.origin_dir:
                                dir_protected_counts[task.origin_dir] = (
                                    dir_protected_counts.get(task.origin_dir, 0) + 1
                                )
                            self.log(
                                f"  🛡️ [원본 보호] {dst_name} 업로드 직후 안정화 재확인 실패 → 원본 보존"
                            )
                            report.push(
                                VerificationItemRecord(
                                    src_rel=task.src_rel,
                                    dst_rel=task.dst_rel,
                                    size=task.size,
                                    verified=False,
                                    method="안정화 재확인 실패",
                                    hash_algo=common_hash,
                                    hash_short=None,
                                    source_action="protected",
                                    note="Sync Gate 이후 파일 상태 변동 감지",
                                )
                            )
                        else:
                            self._emit_stage("commit", f"검증·업로드 완료 후 원본 삭제: {dst_name}")
                            if local_verify is not None:
                                method = f"{local_verify.method} + Sync Gate"
                                algo = local_verify.hash_algo
                                short_h = local_verify.hash_short
                                size_val = local_verify.verified_size
                                note = f"{local_verify.reason} · 클라우드 서버 업로드 확정"
                            else:
                                method = "Sync Gate 완료"
                                algo = None
                                short_h = None
                                size_val = task.size
                                note = "클라우드 서버 업로드 확인 완료"

                            try:
                                self.rclone.delete_file(src.fs, task.src_rel)
                                self.log(f"  🗑️ 검증·업로드 확인 후 원본 삭제 완료: {task.src_rel}")
                                report.push(
                                    VerificationItemRecord(
                                        src_rel=task.src_rel,
                                        dst_rel=task.dst_rel,
                                        size=size_val,
                                        verified=True,
                                        method=method,
                                        hash_algo=algo,
                                        hash_short=short_h,
                                        source_action="deleted",
                                        note=note,
                                    )
                                )
                            except Exception as e:
                                if task.origin_dir:
                                    dir_protected_counts[task.origin_dir] = (
                                        dir_protected_counts.get(task.origin_dir, 0) + 1
                                    )
                                self.log(f"  ⚠️ 원본 삭제 실패(도착지 사본은 안전): {task.src_rel} ({e})")
                                report.push(
                                    VerificationItemRecord(
                                        src_rel=task.src_rel,
                                        dst_rel=task.dst_rel,
                                        size=size_val,
                                        verified=True,
                                        method=method,
                                        hash_algo=algo,
                                        hash_short=short_h,
                                        source_action="protected",
                                        note=f"원본 삭제 오류: {e}",
                                    )
                                )
                            self._try_evict(dst_local, dst.provider)
                    else:
                        self._try_evict(dst_local, dst.provider)
                        report.push(
                            VerificationItemRecord(
                                src_rel=task.src_rel,
                                dst_rel=task.dst_rel,
                                size=task.size,
                                verified=True,
                                method="Sync Gate 완료",
                                hash_algo=None,
                                hash_short=None,
                                source_action="kept",
                                note="로컬 브리지 동기화 완료",
                            )
                        )
                else:
                    if move and task.origin_dir:
                        dir_protected_counts[task.origin_dir] = (
                            dir_protected_counts.get(task.origin_dir, 0) + 1
                        )
                    self.log(
                        f"  ⚠️ [{dst_name}] 자동 업로드 상태 조회 미지원 — "
                        "백그라운드 동기화는 진행 중이며, 안전을 위해 Evict 및 이동 원본 삭제는 건너뜁니다."
                    )
                    if local_verify is not None:
                        v_flag = local_verify.passed
                        method = f"{local_verify.method} (Sync Gate 미지원)"
                        algo = local_verify.hash_algo
                        short_h = local_verify.hash_short
                    else:
                        v_flag = False
                        method = "Sync Gate 미지원"
                        algo = None
                        short_h = None
                    report.push(
                        VerificationItemRecord(
                            src_rel=task.src_rel,
                            dst_rel=task.dst_rel,
                            size=task.size,
                            verified=v_flag,
                            method=method,
                            hash_algo=algo,
                            hash_short=short_h,
                            source_action="protected" if move else "kept",
                            note="자동 업로드 확인 미지원으로 안전을 위해 원본 보존",
                        )
                    )

                done += 1
                self.progress(done, total, f"완료: {dst_name}")

            time.sleep(1.5)

        if verify_move:
            self._cleanup_empty_source_dirs(src.fs, origin_dirs, dir_protected_counts)
