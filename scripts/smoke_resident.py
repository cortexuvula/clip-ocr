"""Non-capturing packaged resident smoke test (macOS, Linux, Windows).

Never requests a screen capture or reads screen/clipboard contents.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time

APP_ID = "ca.clipocr.desktop"
REPO_ROOT = Path(__file__).resolve().parent.parent


def default_data_dir() -> Path:
    """Return the platform application data directory matching dirs::data_local_dir()."""
    if sys.platform == "darwin":
        return Path.home() / "Library" / "Application Support" / APP_ID
    if sys.platform == "win32":
        local_app_data = os.environ.get("LOCALAPPDATA")
        base = Path(local_app_data) if local_app_data else (Path.home() / "AppData" / "Local")
        return base / APP_ID
    xdg = os.environ.get("XDG_DATA_HOME", "")
    base = Path(xdg) if (xdg and os.path.isabs(xdg)) else (Path.home() / ".local" / "share")
    return base / APP_ID


def candidate_binaries() -> list[Path]:
    """Candidate executable paths in preference order for the current OS."""
    if sys.platform == "darwin":
        return [
            REPO_ROOT / "target" / "universal-apple-darwin" / "release" / "bundle" / "macos" / "ClipOCR.app" / "Contents" / "MacOS" / "clipocr",
            REPO_ROOT / "target" / "release" / "bundle" / "macos" / "ClipOCR.app" / "Contents" / "MacOS" / "clipocr",
            REPO_ROOT / "target" / "universal-apple-darwin" / "debug" / "bundle" / "macos" / "ClipOCR.app" / "Contents" / "MacOS" / "clipocr",
            REPO_ROOT / "target" / "debug" / "bundle" / "macos" / "ClipOCR.app" / "Contents" / "MacOS" / "clipocr",
            REPO_ROOT / "target" / "release" / "clipocr",
            REPO_ROOT / "target" / "debug" / "clipocr",
            Path("/Applications/ClipOCR.app/Contents/MacOS/clipocr"),
        ]
    if sys.platform == "win32":
        return [
            REPO_ROOT / "target" / "release" / "clipocr.exe",
            REPO_ROOT / "target" / "debug" / "clipocr.exe",
        ]
    return [
        REPO_ROOT / "target" / "release" / "clipocr",
        REPO_ROOT / "target" / "debug" / "clipocr",
        Path.home() / ".local" / "bin" / "clipocr",
    ]


def resolve_executable(target: str | None) -> Path:
    """Resolve a user-supplied bundle/binary path or auto-detect the platform binary."""
    if target is None:
        for candidate in candidate_binaries():
            if candidate.is_file():
                return candidate.resolve()
        searched = ", ".join(str(p) for p in candidate_binaries())
        raise FileNotFoundError(
            f"Could not auto-detect ClipOCR binary; pass a path explicitly. Checked: {searched}"
        )

    path = Path(target).resolve()
    if path.is_dir():
        macos_bin = path / "Contents" / "MacOS" / "clipocr"
        if macos_bin.is_file():
            return macos_bin
        names = ("clipocr.exe", "clipocr") if sys.platform == "win32" else ("clipocr",)
        for name in names:
            candidate = path / name
            if candidate.is_file():
                return candidate
        raise FileNotFoundError(f"No clipocr executable found inside directory: {path}")

    if path.is_file():
        return path
    raise FileNotFoundError(f"Target path does not exist: {path}")


def check_cli_contract(exe: Path, debug_build: bool) -> None:
    checks: list[tuple[list[str], int]] = [
        (["--help"], 0),
        (["--capture-ocr", "--engine=remote"], 6),
    ]
    if not debug_build:
        checks.insert(1, (["--capture-ocr-selftest"], 6))

    for args, expected in checks:
        result = subprocess.run(
            [str(exe), *args],
            capture_output=True,
            timeout=10,
            check=False,
        )
        assert result.returncode == expected, (args, result.returncode, expected)
    if debug_build:
        print("CLI help and extra-argument rejection (--debug-build): PASS")
    else:
        print("Release CLI help, dev-only flag rejection, and extra-argument rejection: PASS")


def _list_windows_clipocr_pipes() -> set[str]:
    try:
        entries = os.listdir(r"\\.\pipe")
    except OSError:
        return set()
    return {name for name in entries if name.lower().startswith("clipocr-")}


def _windows_lock_held(lock_path: Path) -> bool:
    """Return True if another process holds an exclusive lock on instance.lock."""
    if not lock_path.exists():
        return False
    import ctypes
    from ctypes import wintypes

    GENERIC_WRITE = 0x40000000
    FILE_SHARE_READ = 0x00000001
    FILE_SHARE_WRITE = 0x00000002
    OPEN_EXISTING = 3
    INVALID_HANDLE_VALUE = wintypes.HANDLE(-1).value
    LOCKFILE_FAIL_IMMEDIATELY = 0x00000001
    LOCKFILE_EXCLUSIVE_LOCK = 0x00000002

    class OVERLAPPED(ctypes.Structure):
        _fields_ = [
            ("Internal", ctypes.c_void_p),
            ("InternalHigh", ctypes.c_void_p),
            ("Offset", wintypes.DWORD),
            ("OffsetHigh", wintypes.DWORD),
            ("hEvent", wintypes.HANDLE),
        ]

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateFileW.argtypes = [
        wintypes.LPCWSTR,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.LPVOID,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.HANDLE,
    ]
    kernel32.CreateFileW.restype = wintypes.HANDLE
    kernel32.LockFileEx.argtypes = [
        wintypes.HANDLE,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.DWORD,
        ctypes.POINTER(OVERLAPPED),
    ]
    kernel32.LockFileEx.restype = wintypes.BOOL
    kernel32.UnlockFileEx.argtypes = [
        wintypes.HANDLE,
        wintypes.DWORD,
        wintypes.DWORD,
        wintypes.DWORD,
        ctypes.POINTER(OVERLAPPED),
    ]
    kernel32.UnlockFileEx.restype = wintypes.BOOL
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    kernel32.CloseHandle.restype = wintypes.BOOL

    handle = kernel32.CreateFileW(
        str(lock_path),
        GENERIC_WRITE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        None,
        OPEN_EXISTING,
        0,
        None,
    )
    if handle in (None, 0, INVALID_HANDLE_VALUE):
        return False
    try:
        overlapped = OVERLAPPED()
        locked = kernel32.LockFileEx(
            handle,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            ctypes.byref(overlapped),
        )
        if locked:
            kernel32.UnlockFileEx(handle, 0, 1, 0, ctypes.byref(overlapped))
            return False
        return True
    finally:
        kernel32.CloseHandle(handle)


def _windows_exchange_invalid_pipe(pipe_name: str, timeout: float = 5.0) -> dict:
    """Send an invalid request to a Windows named pipe and return the JSON reply."""
    pipe_path = rf"\\.\pipe\{pipe_name}"
    result: dict[str, object] = {}
    error: list[BaseException] = []

    def worker() -> None:
        try:
            with open(pipe_path, "r+b", buffering=0) as pipe:
                pipe.write(b"--quit\n")  # Intentionally invalid; NEVER captures or quits.
                buf = bytearray()
                while len(buf) < 4096:
                    chunk = pipe.read(4096)
                    if not chunk:
                        break
                    buf.extend(chunk)
                    if b"\n" in buf:
                        break
                result["payload"] = json.loads(bytes(buf))
        except BaseException as exc:
            error.append(exc)

    thread = threading.Thread(target=worker, daemon=True)
    thread.start()
    thread.join(timeout=timeout)
    if thread.is_alive():
        raise TimeoutError(f"Timed out waiting for Windows named pipe reply on {pipe_path}")
    if error:
        raise error[0]
    assert isinstance(result.get("payload"), dict), result
    return result["payload"]


def _config_enables_update_checks(root: Path) -> bool:
    """Return True if an existing config.toml explicitly sets update_checks = true."""
    cfg_path = root / "config.toml"
    if not cfg_path.is_file():
        return False
    try:
        for line in cfg_path.read_text(encoding="utf-8", errors="ignore").splitlines():
            stripped = line.split("#", 1)[0].strip()
            if stripped.startswith("update_checks") and "=" in stripped:
                return stripped.split("=", 1)[1].strip().lower() == "true"
    except OSError:
        return False
    return False


def smoke_unix(exe: Path, root: Path, timeout: float) -> None:
    address = root / "cli.sock"
    cadence_path = root / "update-cadence.toml"
    cadence_existed = cadence_path.exists()
    expect_no_cadence = not cadence_existed and not _config_enables_update_checks(root)

    probe = socket.socket(socket.AF_UNIX)
    try:
        probe.connect(str(address))
    except OSError:
        pass
    else:
        raise RuntimeError("An existing resident is running; quit it before this smoke test")
    finally:
        probe.close()

    stderr_log = tempfile.TemporaryFile(mode="w+b")

    def read_stderr_tail() -> str:
        try:
            stderr_log.flush()
            stderr_log.seek(0)
            data = stderr_log.read(8192).decode("utf-8", errors="replace").strip()
            return f" (stderr: {data!r})" if data else ""
        except OSError:
            return ""

    process = subprocess.Popen(
        [str(exe)],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=stderr_log,
    )
    try:
        deadline = time.monotonic() + timeout
        while True:
            rc = process.poll()
            assert rc is None, f"Packaged app exited before ready (rc={rc}){read_stderr_tail()}"
            connection = socket.socket(socket.AF_UNIX)
            try:
                connection.connect(str(address))
                break
            except OSError:
                connection.close()
                assert time.monotonic() < deadline, f"Resident readiness timeout{read_stderr_tail()}"
                time.sleep(0.05)

        with connection:
            connection.settimeout(5)
            connection.sendall(b"--quit\n")  # Intentionally invalid; NEVER captures or quits.
            connection.shutdown(socket.SHUT_WR)
            result = bytearray()
            while chunk := connection.recv(4096):
                result.extend(chunk)
            out = json.loads(result)
            assert out["status"] == "failed" and out["reason"] == "unavailable", out
            assert "text" not in out, out

        assert process.poll() is None
        allowed_modes = {0o700} if sys.platform == "darwin" else {0o700, 0o2700}
        for path in (root, root / "capture-tmp"):
            metadata = path.lstat()
            assert not stat.S_ISLNK(metadata.st_mode) and stat.S_ISDIR(metadata.st_mode), path
            assert metadata.st_uid == os.geteuid(), path
            assert (metadata.st_mode & 0o7777) in allowed_modes, (path, oct(metadata.st_mode))
        assert not list((root / "capture-tmp").iterdir())

        duplicate = subprocess.run(
            [str(exe)],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=10,
            check=False,
        )
        assert duplicate.returncode == 0, "Duplicate GUI launch should delegate and exit"
        assert process.poll() is None
        if expect_no_cadence:
            assert not cadence_path.exists(), (
                f"Default-off resident unexpectedly created {cadence_path}"
            )
        print(
            "Packaged tray/plugin startup, private socket rejection, 0700 storage, "
            "empty capture directory, default-off update idle, duplicate-instance handling: PASS"
        )
    finally:
        # This smoke never requests a capture. Terminate ONLY the child it launched.
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)
        stderr_log.close()


def smoke_windows(exe: Path, root: Path, timeout: float) -> None:
    lock_path = root / "instance.lock"
    cadence_path = root / "update-cadence.toml"
    cadence_existed = cadence_path.exists()
    expect_no_cadence = not cadence_existed and not _config_enables_update_checks(root)
    if _windows_lock_held(lock_path):
        raise RuntimeError("An existing resident is running; quit it before this smoke test")

    pipes_before = _list_windows_clipocr_pipes()
    process = subprocess.Popen(
        [str(exe)],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        deadline = time.monotonic() + timeout
        pipe_name: str | None = None
        while True:
            assert process.poll() is None, "Packaged app exited before ready"
            new_pipes = sorted(_list_windows_clipocr_pipes() - pipes_before)
            if new_pipes and _windows_lock_held(lock_path):
                pipe_name = new_pipes[0]
                break
            assert time.monotonic() < deadline, "Resident readiness timeout"
            time.sleep(0.05)

        out = _windows_exchange_invalid_pipe(pipe_name, timeout=5.0)
        assert out["status"] == "failed" and out["reason"] == "unavailable", out
        assert "text" not in out, out
        assert process.poll() is None

        assert root.is_dir() and not root.is_symlink(), root

        duplicate = subprocess.run(
            [str(exe)],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=10,
            check=False,
        )
        assert duplicate.returncode == 0, "Duplicate GUI launch should delegate and exit"
        assert process.poll() is None
        if expect_no_cadence:
            assert not cadence_path.exists(), (
                f"Default-off resident unexpectedly created {cadence_path}"
            )
        print(
            "Packaged tray/plugin startup, named-pipe rejection, private data directory, "
            "default-off update idle, duplicate-instance handling: PASS"
        )
    finally:
        # This smoke never requests a capture. Terminate ONLY the child it launched.
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Non-capturing resident smoke test for ClipOCR (macOS, Linux, Windows)."
    )
    parser.add_argument(
        "target",
        nargs="?",
        default=None,
        help=(
            "Path to ClipOCR.app (macOS), clipocr / clipocr.exe binary, or directory containing it. "
            "Auto-detected from target/{release,debug} when omitted."
        ),
    )
    parser.add_argument(
        "--data-dir",
        type=Path,
        default=None,
        help="Override the auto-detected platform application data directory.",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=15.0,
        help="Resident startup readiness timeout in seconds (default: 15).",
    )
    parser.add_argument(
        "--debug-build",
        action="store_true",
        help="Skip the release-only --capture-ocr-selftest rejection check.",
    )
    return parser.parse_args(argv)


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    exe = resolve_executable(args.target)
    root = (args.data_dir or default_data_dir()).resolve()

    check_cli_contract(exe, debug_build=args.debug_build)
    if sys.platform == "win32":
        smoke_windows(exe, root, timeout=args.timeout)
    else:
        smoke_unix(exe, root, timeout=args.timeout)
    print("Smoke-owned resident stopped; no screenshots or clipboard contents were accessed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
