"""Exercise execution/ensure_musl_tools.sh against a local HTTP fixture server.

The script's download fallback must try the configured source list, retry
transient failures (connection closes or checksum mismatches), reject bad
tarballs, stay bounded on permanent failures, use verified cache entries with
zero network, and repair a damaged cache only after a checksum-verified
download. A synthetic musl tarball with runnable configure/make stubs keeps the
test offline and fast.
"""

from __future__ import annotations

import hashlib
import http.server
import io
import os
import shlex
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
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
        if action == "sleep":
            time.sleep(float(body.decode("ascii") or "1"))
            action, body = 503, b"delayed failure"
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

    @property
    def fallback_url(self) -> str:
        return f"http://127.0.0.1:{self.server.server_port}/fallback/musl-1.2.6.orig.tar.gz"

    @property
    def cache_dir(self) -> Path:
        return self.root / "musl-cache"

    @property
    def cached_tarball(self) -> Path:
        return self.cache_dir / "musl-1.2.6.tar.gz"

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

    def run_script(
        self,
        *,
        attempts: int = 3,
        retry_delay: int = 0,
        with_musl_gcc: bool = False,
        fallback_url: str | None = None,
        urls: str | None = None,
        cache_dir: Path | None = None,
        attempt_timeout: int = 10,
        total_timeout: int = 60,
    ):
        env = dict(os.environ)
        env.pop("GITHUB_PATH", None)
        for key in (
            "MUSL_TARBALL_URLS",
            "MUSL_TARBALL_FALLBACK_URL",
            "MUSL_CACHE_DIR",
            "MUSL_ATTEMPT_TIMEOUT_SECS",
            "MUSL_DOWNLOAD_TOTAL_TIMEOUT_SECS",
        ):
            env.pop(key, None)
        env["HOME"] = self.home.as_posix()
        env["TMPDIR"] = self.root.as_posix()
        env["PATH"] = self._build_path(with_musl_gcc=with_musl_gcc)
        env["MUSL_TARBALL_URL"] = self.url
        if urls is not None:
            env["MUSL_TARBALL_URLS"] = urls
        if fallback_url is not None:
            env["MUSL_TARBALL_FALLBACK_URL"] = fallback_url
        cache_path = cache_dir or self.cache_dir
        cache_env = cache_path.as_posix()
        if os.name == "nt":
            # Git-for-Windows tar treats a drive-letter archive path (C:/...)
            # as a remote host; pass a relative path to the script under test.
            cache_env = Path(os.path.relpath(cache_path, WORKTREE)).as_posix()
        env["MUSL_CACHE_DIR"] = cache_env
        env["MUSL_ATTEMPT_TIMEOUT_SECS"] = str(attempt_timeout)
        env["MUSL_DOWNLOAD_TOTAL_TIMEOUT_SECS"] = str(total_timeout)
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

    def test_first_source_down_falls_back_to_second_source(self):
        self.server.responses = [("close", b""), (200, self.tarball)]
        self.server.default_response = ("close", b"")
        result = self.run_script(attempts=3, fallback_url=self.fallback_url)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            self.server.requests,
            ["/musl-1.2.6.tar.gz", "/fallback/musl-1.2.6.orig.tar.gz"],
        )
        self.assertIn("trying source 1/2", result.stderr)
        self.assertIn("falling back to next source", result.stderr)
        self.assertIn("trying source 2/2", result.stderr)
        self.assertTrue(self.installed.is_file(), result.stderr)
        self.assertEqual(self.cached_tarball.read_bytes(), self.tarball)

    def test_both_sources_down_is_bounded_and_names_all_sources(self):
        self.server.default_response = ("close", b"")
        started = time.monotonic()
        result = self.run_script(attempts=2, fallback_url=self.fallback_url)
        elapsed = time.monotonic() - started
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(
            self.server.requests,
            [
                "/musl-1.2.6.tar.gz",
                "/fallback/musl-1.2.6.orig.tar.gz",
                "/musl-1.2.6.tar.gz",
                "/fallback/musl-1.2.6.orig.tar.gz",
            ],
        )
        self.assertIn("failed to download musl 1.2.6 after 2 attempts", result.stderr)
        self.assertIn("tried 2 source(s)", result.stderr)
        self.assertIn(self.url, result.stderr)
        self.assertIn(self.fallback_url, result.stderr)
        self.assertFalse(self.installed.exists())
        self.assertFalse(self.cached_tarball.exists())
        self.assertLess(elapsed, 15.0, "permanent failure was not bounded")

    def test_total_download_budget_bounds_slow_sources(self):
        real_curl = shutil.which("curl", path=os.environ.get("PATH", ""))
        self.assertIsNotNone(real_curl, "curl must be available on PATH")
        curl_log = self.root / "curl_args.log"
        write_executable(
            self.bin_dir / "curl",
            (
                "#!/bin/bash\n"
                f"printf '%s\\n' \"$*\" >> {shlex.quote(curl_log.as_posix())}\n"
                f"exec {shlex.quote(Path(real_curl).as_posix())} \"$@\"\n"
            ).encode("utf-8"),
        )
        self.server.default_response = ("sleep", b"5")
        result = self.run_script(
            attempts=3,
            fallback_url=self.fallback_url,
            total_timeout=1,
            attempt_timeout=5,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("total download budget of 1s exceeded", result.stderr)
        self.assertIn("failed to download musl 1.2.6", result.stderr)
        self.assertIn("tried 2 source(s)", result.stderr)
        self.assertIn("curl exited 28", result.stderr)
        invocations = [
            line for line in curl_log.read_text(encoding="utf-8").splitlines() if line.strip()
        ]
        self.assertGreaterEqual(len(invocations), 1)
        self.assertLessEqual(
            len(invocations),
            2,
            f"total download budget allowed too many curl invocations: {invocations}",
        )
        for args in invocations:
            self.assertIn("--max-time 1", args, "curl --max-time was not clamped to remaining budget")
            self.assertIn(
                "--connect-timeout 1",
                args,
                "curl --connect-timeout was not clamped to remaining budget",
            )
        self.assertGreaterEqual(len(self.server.requests), 1)
        self.assertLessEqual(len(self.server.requests), len(invocations))
        self.assertFalse(self.installed.exists())
        self.assertFalse(self.cached_tarball.exists())

    def test_valid_cache_hit_uses_zero_network_requests(self):
        self.cache_dir.mkdir(parents=True)
        self.cached_tarball.write_bytes(self.tarball)
        result = self.run_script(fallback_url=self.fallback_url)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.server.requests, [])
        self.assertIn("cache hit", result.stderr)
        self.assertTrue(self.installed.is_file(), result.stderr)
        self.assertEqual(self.cached_tarball.read_bytes(), self.tarball)

    def test_damaged_cache_entry_is_rejected_and_repaired(self):
        self.cache_dir.mkdir(parents=True)
        self.cached_tarball.write_bytes(b"damaged cached tarball")
        self.server.default_response = (200, self.tarball)
        result = self.run_script(fallback_url=self.fallback_url)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.server.requests, ["/musl-1.2.6.tar.gz"])
        self.assertIn("cached tarball", result.stderr)
        self.assertIn("failed SHA-256 verification", result.stderr)
        self.assertIn("rejecting and removing", result.stderr)
        self.assertEqual(self.cached_tarball.read_bytes(), self.tarball)
        self.assertEqual(
            hashlib.sha256(self.cached_tarball.read_bytes()).hexdigest(), self.sha256
        )
        self.assertTrue(self.installed.is_file(), result.stderr)

    def test_cache_temp_is_not_cached_until_checksum_passes(self):
        self.server.default_response = (200, b"corrupt download")
        failed = self.run_script(attempts=2, fallback_url=self.fallback_url)
        self.assertNotEqual(failed.returncode, 0)
        self.assertEqual(len(self.server.requests), 4)
        self.assertIn("checksum mismatch for musl-1.2.6.tar.gz", failed.stderr)
        self.assertFalse(self.cached_tarball.exists())
        leftovers = (
            [path for path in self.cache_dir.rglob("*") if path.is_file()]
            if self.cache_dir.exists()
            else []
        )
        self.assertEqual(leftovers, [], "failed checksum left cache artefacts")
        self.assertFalse(self.installed.exists())

        self.server.default_response = (200, self.tarball)
        repaired = self.run_script(attempts=2, fallback_url=self.fallback_url)
        self.assertEqual(repaired.returncode, 0, repaired.stderr)
        self.assertEqual(self.cached_tarball.read_bytes(), self.tarball)
        self.assertTrue(self.installed.is_file(), repaired.stderr)

    def test_cache_is_repaired_only_from_verified_fallback_source(self):
        self.cache_dir.mkdir(parents=True)
        self.cached_tarball.write_bytes(b"damaged cached tarball")
        self.server.responses = [(200, b"corrupt primary"), (200, self.tarball)]
        self.server.default_response = ("close", b"")
        result = self.run_script(attempts=3, fallback_url=self.fallback_url)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            self.server.requests,
            ["/musl-1.2.6.tar.gz", "/fallback/musl-1.2.6.orig.tar.gz"],
        )
        self.assertIn("checksum mismatch", result.stderr)
        self.assertIn("falling back to next source", result.stderr)
        self.assertEqual(self.cached_tarball.read_bytes(), self.tarball)
        self.assertTrue(self.installed.is_file(), result.stderr)

    def test_existing_musl_gcc_short_circuits_without_network(self):
        result = self.run_script(with_musl_gcc=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.server.requests, [])

    def test_default_source_urls_order_debian_alpine_buildroot_then_libc_org(self):
        source = SCRIPT.read_text(encoding="utf-8")
        expected = [
            'urls+=("https://deb.debian.org/debian/pool/main/m/musl/musl_${version}.orig.tar.gz")',
            'urls+=("https://distfiles.alpinelinux.org/distfiles/edge/musl-${version}.tar.gz")',
            'urls+=("https://sources.buildroot.net/musl/musl-${version}.tar.gz")',
            'urls+=("https://musl.libc.org/releases/musl-${version}.tar.gz")',
        ]
        lines = [line.strip() for line in source.splitlines()]
        positions = [lines.index(line) for line in expected]
        self.assertEqual(positions, sorted(positions), "default source list order changed")
        self.assertNotIn(
            'urls+=("https://deb.debian.org/debian/pool/main/m/musl/musl-${version}.orig.tar.gz")',
            source,
            "Debian fallback must use the verified underscore filename",
        )


if __name__ == "__main__":
    unittest.main()
