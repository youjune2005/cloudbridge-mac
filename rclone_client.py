import os
import secrets
import shutil
import socket
import subprocess
import time
from typing import Any, Optional

import httpx


def _find_rclone() -> str:
    found = shutil.which("rclone")
    if found:
        return found
    for candidate in ("/opt/homebrew/bin/rclone", "/usr/local/bin/rclone"):
        if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
            return candidate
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
        return httpx.Client(
            base_url=self.base_url,
            auth=(self.user, self.password),
            timeout=60.0,
        )

    def start(self) -> None:
        cmd = [
            self.rclone_bin,
            "rcd",
            "--rc-addr",
            f"127.0.0.1:{self.port}",
            "--rc-user",
            self.user,
            "--rc-pass",
            self.password,
            "--transfers",
            "4",
        ]
        self._proc = subprocess.Popen(
            cmd,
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
