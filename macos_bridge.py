import os
import shutil
import subprocess
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Literal, Optional

from Foundation import (
    NSFileManager,
    NSURL,
    NSURLUbiquitousItemDownloadingStatusCurrent,
    NSURLUbiquitousItemDownloadingStatusKey,
    NSURLUbiquitousItemIsUploadedKey,
    NSURLUbiquitousItemIsUploadingKey,
)

ICLOUD_DRIVE_ROOT = Path.home() / "Library" / "Mobile Documents" / "com~apple~CloudDocs"
CLOUD_STORAGE_ROOT = Path.home() / "Library" / "CloudStorage"
SF_DATALESS = 0x40000000  # macOS APFS 클라우드 전용(dataless) 파일 플래그


@dataclass
class LocalBridgeInfo:
    provider: Literal["gdrive", "onedrive", "icloud"]
    name: str
    root: Path


def discover_local_bridges() -> dict[str, list[LocalBridgeInfo]]:
    """macOS에 마운트된 iCloud, Google Drive, OneDrive 로컬 브리지 경로를 자동 탐색합니다."""
    found: dict[str, list[LocalBridgeInfo]] = {
        "gdrive": [],
        "onedrive": [],
        "icloud": [],
    }

    if ICLOUD_DRIVE_ROOT.exists() and ICLOUD_DRIVE_ROOT.is_dir():
        found["icloud"].append(
            LocalBridgeInfo(provider="icloud", name="iCloud Drive", root=ICLOUD_DRIVE_ROOT)
        )

    if CLOUD_STORAGE_ROOT.exists() and CLOUD_STORAGE_ROOT.is_dir():
        for entry in sorted(CLOUD_STORAGE_ROOT.iterdir(), key=lambda p: p.name.lower()):
            if not entry.is_dir():
                continue
            low = entry.name.lower()
            if low.startswith("googledrive"):
                found["gdrive"].append(
                    LocalBridgeInfo(provider="gdrive", name=entry.name, root=entry)
                )
            elif low.startswith("onedrive"):
                found["onedrive"].append(
                    LocalBridgeInfo(provider="onedrive", name=entry.name, root=entry)
                )

    return found


def get_disk_space_bytes(path: Optional[Path] = None) -> tuple[int, int]:
    """(free_bytes, total_bytes) 튜플을 반환합니다."""
    target = path if (path and path.exists()) else Path.home()
    usage = shutil.disk_usage(target)
    return usage.free, usage.total


def get_free_disk_bytes(path: Optional[Path] = None) -> int:
    return get_disk_space_bytes(path)[0]


def _to_nsurl(path: Path) -> NSURL:
    return NSURL.fileURLWithPath_(str(path))


def is_downloaded_locally(path: Path) -> bool:
    """파일을 다운로드(Hydration)시키지 않고 로컬 SSD에 실물이 있는지 확인합니다."""
    if not path.exists():
        return False
    try:
        st = os.lstat(path)
        if getattr(st, "st_flags", 0) & SF_DATALESS:
            return False
    except OSError:
        pass

    url = _to_nsurl(path)
    ok, value, _ = url.getResourceValue_forKey_error_(
        None, NSURLUbiquitousItemDownloadingStatusKey, None
    )
    if ok and value is not None:
        return str(value) == str(NSURLUbiquitousItemDownloadingStatusCurrent)
    return True


def check_upload_state(path: Path) -> Literal["uploaded", "uploading", "pending", "unsupported"]:
    """File Provider(iCloud / OneDrive / Google Drive)의 클라우드 업로드 상태를 조회합니다."""
    if not path.exists():
        return "unsupported"
    url = _to_nsurl(path)
    ok_up, is_up, _ = url.getResourceValue_forKey_error_(
        None, NSURLUbiquitousItemIsUploadedKey, None
    )
    ok_ing, is_ing, _ = url.getResourceValue_forKey_error_(
        None, NSURLUbiquitousItemIsUploadingKey, None
    )

    if (not ok_up or is_up is None) and (not ok_ing or is_ing is None):
        return "unsupported"
    if ok_ing and bool(is_ing):
        return "uploading"
    if ok_up and bool(is_up):
        return "uploaded"
    return "pending"


def wait_until_uploaded(
    path: Path,
    cancel_event: threading.Event,
    timeout_sec: float = 3600.0,
    log_cb: Optional[Callable[[str], None]] = None,
) -> Literal["uploaded", "unsupported", "cancelled", "timeout"]:
    """Sync Gate: 로컬 브리지에 쓴 파일이 클라우드 서버로 올라갈 때까지 대기합니다."""
    start = time.time()
    last_log = 0.0
    unsupported_streak = 0

    while not cancel_event.is_set():
        state = check_upload_state(path)
        if state == "uploaded":
            return "uploaded"

        if state == "unsupported":
            unsupported_streak += 1
            if unsupported_streak >= 3:
                return "unsupported"
        else:
            unsupported_streak = 0

        elapsed = time.time() - start
        if elapsed > timeout_sec:
            if log_cb:
                log_cb(f"  ⚠️ 업로드 대기 시간 초과: {path.name}")
            return "timeout"

        if log_cb and (elapsed - last_log >= 10.0):
            log_cb(f"  ⏳ 클라우드 동기화 업로드 대기 중... ({path.name}, {int(elapsed)}초 경과)")
            last_log = elapsed
        time.sleep(1.5)

    return "cancelled"


def _is_inside_authorized_bridge(path: Path, allow_cs_root: bool = False) -> Optional[Path]:
    if path.is_symlink() or not path.exists():
        return None
    resolved = path.resolve()
    icloud_real = ICLOUD_DRIVE_ROOT.resolve()
    cs_real = CLOUD_STORAGE_ROOT.resolve()
    try:
        resolved.relative_to(icloud_real)
        return resolved
    except ValueError:
        pass
    try:
        rel = resolved.relative_to(cs_real)
        if allow_cs_root or str(rel) != ".":
            return resolved
    except ValueError:
        pass
    return None


def evict_local_copy(path: Path) -> tuple[bool, str]:
    """클라우드 원본을 유지한 채 로컬 캐시만 비웁니다."""
    safe = _is_inside_authorized_bridge(path, allow_cs_root=False)
    if safe is None:
        return False, "허용된 클라우드 로컬 브리지 경로가 아니거나 심볼릭 링크입니다."
    fm = NSFileManager.defaultManager()
    ok, err = fm.evictUbiquitousItemAtURL_error_(_to_nsurl(safe), None)
    return bool(ok), str(err) if err else ""


def open_in_finder(path: Path) -> None:
    safe = _is_inside_authorized_bridge(path, allow_cs_root=True)
    if safe is not None and safe.is_dir():
        subprocess.Popen(["/usr/bin/open", "-a", "Finder", "--", str(safe)])
