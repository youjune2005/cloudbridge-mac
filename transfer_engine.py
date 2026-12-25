import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Optional

import filename_fix
import macos_bridge
from rclone_client import RcloneClient, join_fs_path

GB = 1024 ** 3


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


@dataclass
class FileTask:
    src_rel: str
    dst_rel: str
    size: int


class TransferEngine:
    def __init__(
        self,
        rclone: RcloneClient,
        log_cb: Callable[[str], None],
        progress_cb: Callable[[int, int, str], None],
    ) -> None:
        self.rclone = rclone
        self.log = log_cb
        self.progress = progress_cb
        self.cancel_event = threading.Event()
        self._active_jobid: Optional[int] = None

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
    ) -> list[FileTask]:
        tasks: list[FileTask] = []
        used_dsts: set[str] = set()
        dst_prefix = dst_dir.strip("/")

        for item in items:
            if not item.is_dir:
                dst_rel = self._resolve_repaired_dst(
                    dst_prefix, item.name, fix_korean_filenames, used_dsts
                )
                tasks.append(FileTask(src_rel=item.rel_path, dst_rel=dst_rel, size=max(0, item.size)))
            else:
                self.log(f"📂 폴더 스캔 중: {item.rel_path}")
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
                    dst_rel = self._resolve_repaired_dst(
                        dst_prefix, f"{item.name}/{inner_sub}", fix_korean_filenames, used_dsts
                    )
                    tasks.append(
                        FileTask(src_rel=src_rel, dst_rel=dst_rel, size=max(0, int(e.get("Size", 0))))
                    )
        return tasks

    def run(
        self,
        src: CloudEndpoint,
        dst: CloudEndpoint,
        items: list[TransferItem],
        dst_dir: str,
        move: bool,
        guard: DiskGuardConfig,
    ) -> None:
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
        self.log(f"🚀 [{src.label} → {dst.label}] {len(items)}개 항목 {op_name} 시작")

        if (not src.is_local_bridge and not dst.is_local_bridge) or (
            src.is_local_bridge and dst.is_local_bridge and src.local_root == dst.local_root
        ):
            self._run_direct(src, dst, items, dst_dir, move, guard.fix_korean_filenames)
            self.log(f"✅ 모든 {op_name} 작업이 완료되었습니다.")
            return

        tasks = self._expand_items(src, items, dst_dir, guard.fix_korean_filenames)
        if not tasks:
            self.log("전송할 파일이 없습니다.")
            return

        total_bytes = sum(t.size for t in tasks)
        self.log(f"총 {len(tasks)}개 파일 ({total_bytes / GB:.2f} GB) 감지됨")
        self._run_bridged(src, dst, tasks, move, guard)
        self.log(f"✅ 모든 {op_name} 작업이 완료되었습니다.")

    def _run_direct(
        self,
        src: CloudEndpoint,
        dst: CloudEndpoint,
        items: list[TransferItem],
        dst_dir: str,
        move: bool,
        fix_korean_filenames: bool = True,
    ) -> None:
        total = len(items)
        dst_prefix = dst_dir.strip("/")
        used_dsts: set[str] = set()
        for idx, item in enumerate(items, 1):
            if self.cancel_event.is_set():
                raise InterruptedError("사용자 취소")
            self.progress(idx - 1, total, f"직접 전송 중: {item.name}")
            if item.is_dir:
                inner_entries: list[tuple[str, str]] = []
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
                            inner_entries.append((src_rel, inner_sub))
                    except Exception:
                        pass

                if inner_needs_fix and inner_entries:
                    self.log(
                        f"✨ 폴더 '{item.name}' 내부에 깨진/NFD 파일명이 있어 파일 단위로 보정 전송합니다 ({len(inner_entries)}개)."
                    )
                    for f_idx, (src_rel, sub) in enumerate(inner_entries, 1):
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
                    self.log(f"  ✓ 폴더 보정 전송 완료: {item.name}")
                    self.progress(idx, total, f"완료: {item.name}")
                    continue

                dst_rel = self._resolve_repaired_dst(
                    dst_prefix, item.name, fix_korean_filenames, used_dsts
                )
                src_full = join_fs_path(src.fs, item.rel_path)
                dst_full = join_fs_path(dst.fs, dst_rel)
                jobid = (
                    self.rclone.move_dir(src_full, dst_full)
                    if move
                    else self.rclone.copy_dir(src_full, dst_full)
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
            self.log(f"  ✓ 완료: {item.name}")
            self.progress(idx, total, f"완료: {item.name}")

    def _make_next_batch(
        self, queue: list[FileTask], guard: DiskGuardConfig, disk_multiplier: int
    ) -> tuple[list[FileTask], Optional[FileTask]]:
        free_bytes = macos_bridge.get_free_disk_bytes()
        reserve_bytes = int(guard.reserve_gb * GB)
        avail_buffer = max(0, free_bytes - reserve_bytes) // disk_multiplier
        batch_limit = min(int(guard.batch_gb * GB), avail_buffer)

        self.log(
            f"💾 SSD 여유: {free_bytes / GB:.2f} GB | "
            f"실효 배치 한도(x{disk_multiplier}): {batch_limit / GB:.2f} GB"
        )

        if not queue:
            return [], None

        if queue[0].size > avail_buffer:
            return [], queue.pop(0)

        batch: list[FileTask] = []
        acc = 0
        while queue:
            nxt = queue[0]
            if batch and (acc + nxt.size > batch_limit):
                break
            batch.append(queue.pop(0))
            acc += nxt.size
            if acc >= batch_limit:
                break
        return batch, None

    def _try_evict(self, path: Path, provider: str) -> None:
        ok, err = macos_bridge.evict_local_copy(path)
        if ok:
            self.log(f"  🧹 캐시 비우기(Evict) 완료: {path.name}")
        elif provider in ("onedrive", "gdrive"):
            self.log(
                f"  ℹ️ [{path.name}] 서드파티 클라우드는 macOS 정책상 자동 Evict가 제한됩니다 "
                "(필요 시 Finder에서 '공간 확보' 클릭)"
            )
        else:
            self.log(f"  ℹ️ Evict 생략({path.name}): {err}")

    def _run_bridged(
        self,
        src: CloudEndpoint,
        dst: CloudEndpoint,
        tasks: list[FileTask],
        move: bool,
        guard: DiskGuardConfig,
    ) -> None:
        queue = list(tasks)
        total = len(tasks)
        done = 0
        disk_multiplier = 2 if (src.is_local_bridge and dst.is_local_bridge) else 1
        remotes = self._available_remotes()

        while queue:
            if self.cancel_event.is_set():
                raise InterruptedError("사용자 취소")

            batch, oversized = self._make_next_batch(queue, guard, disk_multiplier)

            if oversized is not None:
                fb_src = self._resolve_fallback_fs(src, remotes, guard)
                fb_dst = self._resolve_fallback_fs(dst, remotes, guard)
                if fb_src and fb_dst:
                    self.log(
                        f"⚠️ [{oversized.src_rel}] ({oversized.size / GB:.2f} GB) SSD 버퍼 초과 "
                        f"→ Mode A({fb_src} → {fb_dst}) 자동 우회"
                    )
                    jobid = (
                        self.rclone.move_file(fb_src, oversized.src_rel, fb_dst, oversized.dst_rel)
                        if move
                        else self.rclone.copy_file(fb_src, oversized.src_rel, fb_dst, oversized.dst_rel)
                    )
                    self._wait_job(jobid)
                    done += 1
                    self.progress(done, total, f"Mode A 우회 완료: {Path(oversized.src_rel).name}")
                    continue

                raise RuntimeError(
                    f"파일 '{oversized.src_rel}'({oversized.size / GB:.2f} GB)이 남은 SSD 안전 버퍼를 초과하며, "
                    "우회할 Mode A(Rclone API) 리모트가 없습니다. SSD 여유 공간을 확보하거나 "
                    "'SSD 최소 여유' 설정을 조정해 주세요."
                )

            self.log(f"📦 배치 시작: {len(batch)}개 파일 ({sum(t.size for t in batch) / GB:.2f} GB)")

            if src.is_local_bridge and not dst.is_local_bridge:
                assert src.local_root is not None
                for task in batch:
                    src_local = _safe_local_path(src.local_root, task.src_rel)
                    was_local = macos_bridge.is_downloaded_locally(src_local)

                    self.progress(done, total, f"업로드 중: {src_local.name}")
                    jobid = (
                        self.rclone.move_file(src.fs, task.src_rel, dst.fs, task.dst_rel)
                        if move
                        else self.rclone.copy_file(src.fs, task.src_rel, dst.fs, task.dst_rel)
                    )
                    self._wait_job(jobid)

                    if (not move) and (not was_local or guard.force_evict_after_read):
                        self._try_evict(src_local, src.provider)

                    done += 1
                    self.progress(done, total, f"완료: {src_local.name}")
                time.sleep(0.5)
                continue

            assert dst.local_root is not None
            written_records: list[tuple[FileTask, Path, Optional[Path], bool]] = []

            for task in batch:
                src_local = (
                    _safe_local_path(src.local_root, task.src_rel)
                    if (src.is_local_bridge and src.local_root)
                    else None
                )
                was_src_local = macos_bridge.is_downloaded_locally(src_local) if src_local else True

                dst_local = _safe_local_path(dst.local_root, task.dst_rel)
                dst_local.parent.mkdir(parents=True, exist_ok=True)

                self.progress(done, total, f"로컬 브리지 수신 중: {dst_local.name}")
                jobid = self.rclone.copy_file(src.fs, task.src_rel, dst.fs, task.dst_rel)
                self._wait_job(jobid)

                if src_local and (not move) and (not was_src_local or guard.force_evict_after_read):
                    self._try_evict(src_local, src.provider)

                written_records.append((task, dst_local, src_local, was_src_local))

            self.log(f"🔒 Sync Gate: [{dst.label}] 클라우드 서버 업로드 완료 대기 중...")
            for task, dst_local, src_local, _ in written_records:
                self.progress(done, total, f"클라우드 업로드 확인 중: {dst_local.name}")
                result = macos_bridge.wait_until_uploaded(
                    dst_local, self.cancel_event, log_cb=self.log
                )
                if result == "cancelled":
                    raise InterruptedError("사용자 취소")
                if result == "timeout":
                    raise RuntimeError(f"클라우드 업로드 확인 시간 초과: {dst_local.name}")

                if result == "uploaded":
                    if move:
                        self.rclone.delete_file(src.fs, task.src_rel)
                        self.log(f"  🗑️ 업로드 확인 후 원본 삭제 완료: {task.src_rel}")
                    self._try_evict(dst_local, dst.provider)
                else:
                    self.log(
                        f"  ⚠️ [{dst_local.name}] 자동 업로드 상태 조회 미지원 — "
                        "백그라운드 동기화는 진행 중이며, 안전을 위해 Evict 및 이동 원본 삭제는 건너뜁니다."
                    )

                done += 1
                self.progress(done, total, f"완료: {dst_local.name}")

            time.sleep(1.5)
