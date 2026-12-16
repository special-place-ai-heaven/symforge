"""Exercise execution/ensure_musl_tools.sh against a local HTTP fixture server.

The script's download fallback must retry transient failures (connection closes
or checksum mismatches), reject bad tarballs, and stay bounded on permanent
failures. A synthetic musl tarball with runnable configure/make stubs keeps the
test offline and fast.
"""

from __future__ import annotations

import hashlib
import http.server
import io
import os
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest
from pathlib import Path

WORKTREE = Path(__file__).resolve().parent.parent
SCRIPT = WORKTREE / "execution" / "ensure_musl_tools.sh"


def find_bash() -> str:
    if os.name == "nt":
        for candidate in (
            Path(os.environ.get("ProgramFiles", r"C:\Program Files")) / "Git" / "usr" / "bin" / "bash.exe",
            Path(os.environ.get("ProgramFiles", r"C:\Program Files")) / "Git" / "bin" / "bash.exe",
        ):
            if candidate.is_file():
                return str(candidate)
    return shutil.which("bash") or "bash"


BASH = find_bash()

CONFIGURE = b"""#!/bin/bash
set -euo pipefail
prefix=""
for arg in "$@"; do
  case "$arg" in
    --prefix=*) prefix="${arg#--prefix=}" ;;
  esac
done
test -n "$prefix"
mkdir -p "$prefix/bin"
cat > "$prefix/bin/musl-gcc" <<'MUSL_GCC_EOF'
#!/bin/bash
exit 0
MUSL_GCC_EOF
chmod +x "$prefix/bin/musl-gcc"
"""
MAKEFILE = b"all:\n\t@true\ninstall:\n\t@true\n"


def fixture_tarball() -> tuple[bytes, str]:
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as archive:
        directory = tarfile.TarInfo("musl-1.2.6")
        directory.type = tarfile.DIRTYPE
        directory.mode = 0o755
        directory.mtime = 0
        archive.addfile(directory)
        for name, data, mode in (
            ("musl-1.2.6/configure", CONFIGURE, 0o755),
            ("musl-1.2.6/Makefile", MAKEFILE, 0o644),
        ):
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mode = mode
            info.mtime = 0
            archive.addfile(info, io.BytesIO(data))
    data = buffer.getvalue()
    return data, hashlib.sha256(data).hexdigest()


class QuietServer(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        pass


class FixtureHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        server = self.server
        server.requests.append(self.path)
        action, body = server.responses.pop(0) if server.responses else server.default_response
        if action == "close":
            try:
                self.connection.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            try:
                self.connection.close()
            except OSError:
                pass
            return
        self.send_response(action)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format, *args):
        pass


def write_executable(path: Path, content: bytes) -> None:
    path.write_bytes(content)
    path.chmod(0o755)


class EnsureMuslTools(unittest.TestCase):
    def setUp(self):
        self.tarball, self.sha256 = fixture_tarball()
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.home = self.root / "home"
        self.home.mkdir()
        self.bin_dir = self.root / "bin"
        self.bin_dir.mkdir()
        write_executable(self.bin_dir / "sudo", b"#!/bin/bash\nexit 1\n")
        write_executable(self.bin_dir / "apt-get", b"#!/bin/bash\nexit 1\n")
        write_executable(self.bin_dir / "make", b"#!/bin/bash\nexit 0\n")
        self.server = QuietServer(("127.0.0.1", 0), FixtureHandler)
        self.server.requests = []
        self.server.responses = []
        self.server.default_response = ("close", b"")
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.server.server_port}/musl-1.2.6.tar.gz"

    def _build_path(self, *, with_musl_gcc: bool = False) -> str:
        if with_musl_gcc:
            write_executable(self.bin_dir / "musl-gcc", b"#!/bin/bash\nexit 0\n")
        entries = [entry for entry in os.environ.get("PATH", "").split(os.pathsep) if entry]
        kept = []
        removed = []
        for entry in entries:
            if any((Path(entry) / name).exists() for name in ("musl-gcc", "musl-gcc.exe")):
                removed.append(entry)
            else:
                kept.append(entry)
        if removed:
            for command in ("id", "mkdir", "mktemp", "curl", "sha256sum", "awk", "sleep", "tar", "gzip", "rm", "chmod", "nproc"):
                found = shutil.which(command, path=os.environ.get("PATH", ""))
                if found and any(Path(found).parent == Path(entry) for entry in removed):
                    target = self.bin_dir / command
                    if not target.exists():
                        try:
                            target.symlink_to(Path(found))
                        except OSError:
                            write_executable(target, f'#!/bin/bash\nexec "{found}" "$@"\n'.encode())
        prefix = [str(self.bin_dir)]
        if os.name == "nt":
            bash_path = Path(BASH)
            git_root = bash_path.parents[2]
            for tool_dir in (bash_path.parent, git_root / "mingw64" / "bin"):
                if tool_dir.is_dir():
                    prefix.append(str(tool_dir))
        return os.pathsep.join([*prefix, *kept])

    def run_script(self, *, attempts: int = 3, retry_delay: int = 0, with_musl_gcc: bool = False):
        env = dict(os.environ)
        env.pop("GITHUB_PATH", None)
        env["HOME"] = self.home.as_posix()
        env["TMPDIR"] = self.root.as_posix()
        env["PATH"] = self._build_path(with_musl_gcc=with_musl_gcc)
        env["MUSL_TARBALL_URL"] = self.url
        env["MUSL_TARBALL_SHA256"] = self.sha256
        env["MUSL_DOWNLOAD_ATTEMPTS"] = str(attempts)
        env["MUSL_RETRY_DELAY"] = str(retry_delay)
        return subprocess.run(
            [BASH, "execution/ensure_musl_tools.sh"],
            cwd=str(WORKTREE),
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=60,
        )

    @property
    def installed(self) -> Path:
        return self.home / ".local" / "musl-native" / "bin" / "musl-gcc"

    def test_transient_download_failure_recovers_after_retry_and_checksum(self):
        self.server.responses = [("close", b""), (200, self.tarball)]
        self.server.default_response = (200, self.tarball)
        result = self.run_script(attempts=3)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.server.requests), 2)
        self.assertIn("download attempt 1/3 failed (curl exited", result.stderr)
        self.assertIn("retrying in 0s", result.stderr)
        self.assertTrue(self.installed.is_file(), result.stderr)

    def test_transient_checksum_mismatch_recovers_on_retry(self):
        self.server.responses = [(200, b"corrupt first download"), (200, self.tarball)]
        self.server.default_response = (200, self.tarball)
        result = self.run_script(attempts=3)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.server.requests), 2)
        self.assertIn("checksum mismatch", result.stderr)
        self.assertTrue(self.installed.is_file(), result.stderr)

    def test_permanent_download_failure_is_bounded_and_clear(self):
        self.server.default_response = ("close", b"")
        result = self.run_script(attempts=3)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(len(self.server.requests), 3)
        self.assertIn("failed to download musl 1.2.6 after 3 attempts", result.stderr)
        self.assertIn("curl exited", result.stderr)
        self.assertFalse(self.installed.exists())

    def test_checksum_mismatch_is_rejected_after_bounded_retries(self):
        self.server.default_response = (200, b"not the pinned tarball")
        result = self.run_script(attempts=3)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(len(self.server.requests), 3)
        self.assertIn("checksum mismatch for musl-1.2.6.tar.gz", result.stderr)
        self.assertIn("failed to download musl 1.2.6 after 3 attempts", result.stderr)
        self.assertFalse(self.installed.exists())
        self.assertFalse((self.home / ".local" / "musl-native").exists())

    def test_existing_musl_gcc_short_circuits_without_network(self):
        result = self.run_script(with_musl_gcc=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.server.requests, [])


if __name__ == "__main__":
    unittest.main()
