import os
import secrets
import shutil
import socket
import subprocess
import time
from dataclasses import dataclass
from typing import Any, Optional

import httpx


@dataclass
class FileStat:
    size: int
    is_dir: bool
    hash_value: Optional[str] = None
    mod_time: str = ""


def negotiate_common_hash(src_hashes: list[str], dst_hashes: list[str]) -> Optional[str]:
    """두 엔드포인트가 공통으로 지원하는 최적 해시 알고리즘을 우선순위대로 협상합니다."""
    src_set = {h.lower() for h in src_hashes}
    dst_set = {h.lower() for h in dst_hashes}
    for algo in ("sha256", "md5", "sha1", "quickxor"):
        if algo in src_set and algo in dst_set:
            return algo
    return None


def _find_rclone() -> str:
    # S-06: PATH 하이재킹 방어를 위해 신뢰된 고정 설치 경로 우선 탐색
    for candidate in ("/opt/homebrew/bin/rclone", "/usr/local/bin/rclone"):
        if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
            return candidate
    found = shutil.which("rclone")
    if found and os.path.isabs(found) and not found.startswith(("/tmp/", "/private/tmp/")):
        return found
    raise FileNotFoundError(
        "rclone 실행 파일을 찾을 수 없습니다. 'brew install rclone'으로 설치해 주세요."
    )


def _find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def join_fs_path(fs: str, subpath: str) -> str:
    subpath = subpath.strip("/")
    if not subpath:
        return fs
    if fs.endswith(":"):
        return f"{fs}{subpath}"
    return f"{fs.rstrip('/')}/{subpath}"


class RcloneClient:
    def __init__(self) -> None:
        self.rclone_bin = _find_rclone()
        self.port = _find_free_port()
        self.user = "cb_" + secrets.token_hex(4)
        self.password = secrets.token_urlsafe(16)
        self.base_url = f"http://127.0.0.1:{self.port}"
        self._proc: Optional[subprocess.Popen] = None
        self._http = self._create_http_client()

    def _create_http_client(self) -> httpx.Client:
        # S-12: 로컬 루프백(127.0.0.1) 통신이 환경 프록시(HTTP_PROXY 등)로 유출되지 않도록 trust_env=False 적용
        return httpx.Client(
            base_url=self.base_url,
            auth=(self.user, self.password),
            timeout=60.0,
            trust_env=False,
        )

    def start(self) -> None:
        # S-01: 자격증명을 CLI 인자 대신 환경변수로 전달해 ps 노출 차단
        cmd = [
            self.rclone_bin,
            "rcd",
            "--rc-addr",
            f"127.0.0.1:{self.port}",
            "--transfers",
            "4",
        ]
        env = os.environ.copy()
        env["RCLONE_RC_USER"] = self.user
        env["RCLONE_RC_PASS"] = self.password
        self._proc = subprocess.Popen(
            cmd,
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        deadline = time.time() + 10.0
        while time.time() < deadline:
            try:
                res = self._http.post("/rc/noop", json={})
                if res.status_code == 200:
                    return
            except httpx.RequestError:
                time.sleep(0.2)
        self.shutdown()
        raise RuntimeError("rclone rcd 데몬 시작에 실패했습니다.")

    def shutdown(self) -> None:
        try:
            self._http.post("/core/quit", json={}, timeout=2.0)
        except Exception:
            pass
        self._http.close()
        if self._proc and self._proc.poll() is None:
            self._proc.terminate()
            try:
                self._proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self._proc.kill()
        self._proc = None

    def restart(self) -> None:
        """rclone rcd 데몬을 새 설정으로 안전하게 재기동합니다."""
        self.shutdown()
        self.port = _find_free_port()
        self.base_url = f"http://127.0.0.1:{self.port}"
        self._http = self._create_http_client()
        self.start()

    def reload_config(self) -> None:
        """외부 rclone config 변경을 rclone rcd에 즉시 반영합니다."""
        try:
            cfg_path = self.config_path()
            if cfg_path:
                self.call("/config/setpath", {"path": cfg_path})
            self.call("/fscache/clear")
        except Exception:
            pass
        self.restart()

    def config_path(self) -> str:
        try:
            data = self.call("/config/paths")
            return str(data.get("config", ""))
        except Exception:
            return ""

    def call(self, endpoint: str, payload: Optional[dict[str, Any]] = None) -> dict[str, Any]:
        res = self._http.post(endpoint, json=payload or {})
        if res.status_code >= 400:
            try:
                err_msg = res.json().get("error", res.text)
            except Exception:
                err_msg = res.text
            for pat in ("password=", "client_secret=", "RCLONE_RC_PASS="):
                if pat in err_msg:
                    err_msg = err_msg.split(pat, 1)[0] + pat + "[REDACTED]"
            raise RuntimeError(f"Rclone API 오류 ({endpoint}): {err_msg}")
        return res.json() if res.text.strip() else {}

    def list_remotes(self) -> list[str]:
        data = self.call("/config/listremotes")
        return data.get("remotes", [])

    def list_dir(self, fs: str, remote: str = "", recurse: bool = False) -> list[dict[str, Any]]:
        payload: dict[str, Any] = {"fs": fs, "remote": remote.strip("/")}
        if recurse:
            payload["opt"] = {"recurse": True, "filesOnly": True}
        data = self.call("/operations/list", payload)
        return data.get("list") or []

    def list_dir_recursive_all(self, fs: str, remote: str = "") -> list[dict[str, Any]]:
        data = self.call(
            "/operations/list",
            {"fs": fs, "remote": remote.strip("/"), "opt": {"recurse": True}},
        )
        return data.get("list") or []

    def mkdir(self, fs: str, remote: str) -> None:
        self.call("/operations/mkdir", {"fs": fs, "remote": remote.strip("/")})

    def stat_any(self, fs: str, remote: str) -> Optional[FileStat]:
        data = self.call("/operations/stat", {"fs": fs, "remote": remote.strip("/")})
        item = data.get("item")
        if not isinstance(item, dict):
            return None
        return FileStat(
            size=int(item.get("Size", -1)),
            is_dir=bool(item.get("IsDir", False)),
            hash_value=None,
            mod_time=str(item.get("ModTime", "")),
        )

    def copy_file(self, src_fs: str, src_remote: str, dst_fs: str, dst_remote: str) -> int:
        data = self.call(
            "/operations/copyfile",
            {
                "srcFs": src_fs,
                "srcRemote": src_remote.strip("/"),
                "dstFs": dst_fs,
                "dstRemote": dst_remote.strip("/"),
                "_async": True,
            },
        )
        return int(data["jobid"])

    def move_file(self, src_fs: str, src_remote: str, dst_fs: str, dst_remote: str) -> int:
        data = self.call(
            "/operations/movefile",
            {
                "srcFs": src_fs,
                "srcRemote": src_remote.strip("/"),
                "dstFs": dst_fs,
                "dstRemote": dst_remote.strip("/"),
                "_async": True,
            },
        )
        return int(data["jobid"])

    def delete_file(self, fs: str, remote: str) -> None:
        self.call("/operations/deletefile", {"fs": fs, "remote": remote.strip("/")})

    def rmdirs(self, fs: str, remote: str = "", leave_root: bool = False) -> None:
        self.call(
            "/operations/rmdirs",
            {"fs": fs, "remote": remote.strip("/"), "leaveRoot": leave_root},
        )

    def fs_hashes(self, fs: str) -> list[str]:
        try:
            data = self.call("/operations/fsinfo", {"fs": fs})
        except Exception:
            return []
        hashes = data.get("Hashes") or []
        return [str(h).lower() for h in hashes if isinstance(h, str)]

    def stat_file(
        self, fs: str, remote: str, hash_type: Optional[str] = None
    ) -> Optional[FileStat]:
        opt: dict[str, Any] = {"filesOnly": True}
        if hash_type:
            opt["showHash"] = True
            opt["hashTypes"] = [hash_type]
        data = self.call(
            "/operations/stat",
            {"fs": fs, "remote": remote.strip("/"), "opt": opt},
        )
        item = data.get("item")
        if not isinstance(item, dict):
            return None
        size = int(item.get("Size", -1))
        is_dir = bool(item.get("IsDir", False))
        mod_time = str(item.get("ModTime", ""))
        hash_value: Optional[str] = None
        if hash_type:
            hashes = item.get("Hashes") or {}
            if isinstance(hashes, dict):
                for k, v in hashes.items():
                    if str(k).lower() == hash_type.lower() and isinstance(v, str) and v:
                        hash_value = v
                        break
        return FileStat(size=size, is_dir=is_dir, hash_value=hash_value, mod_time=mod_time)

    def copy_dir(self, src_fs_full: str, dst_fs_full: str) -> int:
        data = self.call(
            "/sync/copy",
            {"srcFs": src_fs_full, "dstFs": dst_fs_full, "_async": True},
        )
        return int(data["jobid"])

    def move_dir(self, src_fs_full: str, dst_fs_full: str) -> int:
        data = self.call(
            "/sync/move",
            {"srcFs": src_fs_full, "dstFs": dst_fs_full, "deleteEmptySrcDirs": True, "_async": True},
        )
        return int(data["jobid"])

    def job_status(self, jobid: int) -> dict[str, Any]:
        return self.call("/job/status", {"jobid": jobid})

    def stop_job(self, jobid: int) -> None:
        try:
            self.call("/job/stop", {"jobid": jobid})
        except Exception:
            pass

    def stats(self) -> dict[str, Any]:
        return self.call("/core/stats")

    def config_create(
        self,
        name: str,
        remote_type: str,
        parameters: dict[str, Any],
        opt: Optional[dict[str, Any]] = None,
    ) -> dict[str, Any]:
        return self.call(
            "/config/create",
            {
                "name": name,
                "type": remote_type,
                "parameters": parameters,
                "opt": opt or {},
            },
        )

    def config_update(
        self,
        name: str,
        parameters: dict[str, Any],
        opt: Optional[dict[str, Any]] = None,
    ) -> dict[str, Any]:
        return self.call(
            "/config/update",
            {
                "name": name,
                "parameters": parameters,
                "opt": opt or {},
            },
        )
