from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import ast
import hashlib
import json
import os
import queue
import re
import shutil
import subprocess
import tempfile
import threading
import time
from pathlib import Path
from typing import Any

CREATE_NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)


def hidden_run(argv: list[str], cwd: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        argv,
        cwd=cwd,
        creationflags=CREATE_NO_WINDOW,
        check=False,
        text=True,
        encoding="utf-8",
        errors="replace",
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=60,
    )


def init_repo(root: Path, multiplier: int) -> None:
    root.mkdir(parents=True)
    (root / "units.py").write_text(
        f"def scale(n):\n    return n * {multiplier}\n",
        encoding="utf-8",
        newline="\n",
    )
    (root / "src").mkdir()
    (root / "src" / "shared.rs").write_text(
        "pub fn linked_entry() {}\n", encoding="utf-8", newline="\n"
    )
    (root / "src" / "shared.py").write_text(
        "def linked_python_entry():\n    return 1\n", encoding="utf-8", newline="\n"
    )
    (root / "src" / "parent.rs").write_text(
        "fn parent_before() {}\n", encoding="utf-8", newline="\n"
    )
    (root / "documented.rs").write_text(
        "/// Size documentation.\npub fn documented() -> u32 {\n    1\n}\n",
        encoding="utf-8",
        newline="\n",
    )
    for args in (
        ["git", "init", "-q"],
        ["git", "add", "units.py", "documented.rs", "src/shared.rs", "src/shared.py", "src/parent.rs"],
        [
            "git",
            "-c",
            "user.name=regression",
            "-c",
            "user.email=regression@example.invalid",
            "commit",
            "-m",
            "fixture",
            "-q",
        ],
    ):
        result = hidden_run(args, root)
        if result.returncode:
            raise RuntimeError(f"{args[1]} failed in disposable fixture: {result.stderr.strip()}")
    nested = root / "nested-checkout" / "src"
    nested.mkdir(parents=True)
    shutil.copyfile(root / "src" / "shared.rs", nested / "shared.rs")
    shutil.copyfile(root / "src" / "shared.py", nested / "shared.py")


class StdioClient:
    def __init__(self, binary: Path, cwd: Path, home: Path):
        env = os.environ.copy()
        env["SYMFORGE_HOME"] = str(home)
        env["SYMFORGE_WORKSPACE_ROOT"] = str(cwd)
        env["SYMFORGE_SURFACE"] = "code"
        env["SYMFORGE_DAEMON_IDLE_SHUTDOWN_SECS"] = "5"
        self.process = subprocess.Popen(
            [str(binary)],
            cwd=cwd,
            creationflags=CREATE_NO_WINDOW,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            encoding="utf-8",
            errors="replace",
            bufsize=1,
        )
        self.messages: queue.Queue[dict[str, Any] | None] = queue.Queue()

        def pump_stdout() -> None:
            assert self.process.stdout is not None
            for line in self.process.stdout:
                try:
                    self.messages.put(json.loads(line))
                except json.JSONDecodeError:
                    continue
            self.messages.put(None)

        threading.Thread(target=pump_stdout, daemon=True).start()
        self.next_id = 0
        self.rpc(
            "initialize",
            {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "symforge-stability-regression", "version": "1"},
            },
        )
        self.notify("notifications/initialized")

    def send(self, payload: dict[str, Any]) -> None:
        assert self.process.stdin is not None
        self.process.stdin.write(json.dumps({"jsonrpc": "2.0", **payload}) + "\n")
        self.process.stdin.flush()

    def notify(self, method: str) -> None:
        self.send({"method": method})

    def rpc(self, method: str, params: dict[str, Any]) -> dict[str, Any]:
        self.next_id += 1
        request_id = self.next_id
        self.send({"id": request_id, "method": method, "params": params})
        while True:
            message = self.messages.get(timeout=70)
            if message is None:
                raise RuntimeError(f"server exited during {method}")
            if message.get("id") == request_id:
                if "error" in message:
                    raise RuntimeError(f"{method} returned JSON-RPC error: {message['error']}")
                return message.get("result", {})

    def tool(self, name: str, arguments: dict[str, Any]) -> dict[str, Any]:
        return self.rpc("tools/call", {"name": name, "arguments": arguments})

    @staticmethod
    def text(result: dict[str, Any]) -> str:
        return "\n".join(
            item.get("text", "")
            for item in result.get("content", [])
            if isinstance(item, dict)
        )

    def code(self, script: str, project: str | None = None) -> str:
        arguments: dict[str, Any] = {"code": script}
        if project is not None:
            arguments["project"] = project
        return self.text(self.tool("code_execute", arguments))

    def close(self) -> None:
        if self.process.stdin:
            self.process.stdin.close()
        try:
            self.process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.process.terminate()
            self.process.wait(timeout=5)


def symbol_source(client: StdioClient, project: str | None) -> str:
    output = client.code(
        "repr(get_symbol(path='units.py', name='scale')[0]['source'])",
        project=project,
    )
    return ast.literal_eval(output.splitlines()[0])


def symbol_source_at(
    client: StdioClient, project: str | None, path: str, name: str
) -> str | None:
    output = client.code(
        f"repr(get_symbol(path={path!r}, name={name!r})[0]['source'])",
        project=project,
    )
    try:
        return ast.literal_eval(output.splitlines()[0])
    except (IndexError, SyntaxError, ValueError):
        return None


def replace_documented(
    client: StdioClient,
    project: str | None,
    body: str,
    if_match: str,
) -> dict[str, Any]:
    arguments = {
        "op": "replace",
        "path": "documented.rs",
        "symbol": "documented",
        "body": body,
        "if_match": if_match,
        "apply": True,
    }
    if project is not None:
        arguments["project"] = project
    return client.tool("symforge_edit", arguments)


def exercise_documented(client: StdioClient, root: Path, label: str, project: str | None) -> dict[str, str]:
    path = root / "documented.rs"
    initial = symbol_source_at(client, project, "documented.rs", "documented")
    if initial is None or "/// Size documentation." not in initial:
        raise AssertionError(f"{label}: get_symbol did not display Rust docs: {initial!r}")

    raw = lambda value: f"pub fn documented() -> u32 {{\n    {value}\n}}"
    expected = "/// Size documentation.\n" + raw(2) + "\n"
    facade_displayed = replace_documented(client, project, raw(2), initial)
    if is_refusal(facade_displayed) or "Write semantics:" not in StdioClient.text(facade_displayed):
        raise AssertionError(f"{label}: displayed facade guard failed: {StdioClient.text(facade_displayed)}")
    if path.read_bytes() != expected.encode("utf-8"):
        raise AssertionError(f"{label}: displayed facade replacement duplicated or lost docs")

    raw_guard = replace_documented(client, project, raw(3), raw(2))
    expected = "/// Size documentation.\n" + raw(3) + "\n"
    if is_refusal(raw_guard) or path.read_bytes() != expected.encode("utf-8"):
        raise AssertionError(f"{label}: raw facade guard failed: {StdioClient.text(raw_guard)}")

    facade_raw = replace_documented(client, project, raw(4), raw(3))
    expected = "/// Size documentation.\n" + raw(4) + "\n"
    if is_refusal(facade_raw) or path.read_bytes() != expected.encode("utf-8"):
        raise AssertionError(f"{label}: facade raw guard failed: {StdioClient.text(facade_raw)}")

    current_displayed = symbol_source_at(client, project, "documented.rs", "documented")
    if current_displayed is None:
        raise AssertionError(f"{label}: updated documented symbol disappeared")
    displayed_guard = replace_documented(client, project, raw(5), current_displayed)
    expected = "/// Size documentation.\n" + raw(5) + "\n"
    if is_refusal(displayed_guard) or path.read_bytes() != expected.encode("utf-8"):
        raise AssertionError(f"{label}: displayed facade guard failed: {StdioClient.text(displayed_guard)}")

    post_edit_displayed = symbol_source_at(client, project, "documented.rs", "documented")
    if post_edit_displayed != expected.removesuffix("\n"):
        raise AssertionError(
            f"{label}: get_symbol did not publish the last accepted edit: {post_edit_displayed!r}"
        )

    path.write_text("/// Updated documentation.\n" + raw(5) + "\n", encoding="utf-8", newline="\n")
    deadline = time.monotonic() + 15
    updated_displayed = None
    while time.monotonic() < deadline:
        updated_displayed = symbol_source_at(client, project, "documented.rs", "documented")
        if updated_displayed is not None and "/// Updated documentation." in updated_displayed:
            break
        time.sleep(0.1)
    if updated_displayed is None or "/// Updated documentation." not in updated_displayed:
        raise AssertionError(f"{label}: watcher did not publish docs-only update: {updated_displayed!r}")
    if updated_displayed.split("\n", 1)[1] != post_edit_displayed.split("\n", 1)[1]:
        raise AssertionError(f"{label}: docs-only update changed the raw function body")

    before_stale = path.read_bytes()
    stale = replace_documented(client, project, raw(6), post_edit_displayed)
    if not is_refusal(stale):
        raise AssertionError(f"{label}: stale displayed guard was accepted: {StdioClient.text(stale)}")
    if path.read_bytes() != before_stale:
        raise AssertionError(f"{label}: stale displayed guard overwrote newer docs")
    return {"current_raw_and_displayed": "accepted", "stale_docs_only_guard": "refused_without_write"}


def exercise_worktree_root(
    client: StdioClient, root: Path, label: str, project: str | None
) -> dict[str, str]:
    nested = root / "nested-checkout"
    rust_path = "nested-checkout/src/shared.rs"
    python_path = "nested-checkout/src/shared.py"
    if symbol_source_at(client, project, rust_path, "linked_entry") is None:
        raise AssertionError(f"{label}: ordinary nested Rust source was not indexed before conversion")
    if symbol_source_at(client, project, python_path, "linked_python_entry") is None:
        raise AssertionError(f"{label}: ordinary nested Python source was not indexed before conversion")

    moved = root / "ordinary-folder-moved"
    nested.rename(moved)
    result = hidden_run(
        ["git", "worktree", "add", "-b", f"regression/converted-{label}", str(nested)],
        root,
    )
    if result.returncode:
        raise RuntimeError(f"{label}: git worktree add failed: {result.stderr.strip()}")
    shutil.rmtree(moved)
    if not (nested / "src" / "shared.rs").is_file():
        raise AssertionError(f"{label}: Rust source disappeared during worktree conversion")

    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if (
            symbol_source_at(client, project, rust_path, "linked_entry") is None
            and symbol_source_at(client, project, python_path, "linked_python_entry") is None
        ):
            break
        time.sleep(0.1)
    if symbol_source_at(client, project, rust_path, "linked_entry") is not None:
        raise AssertionError(f"{label}: parent watcher kept nested worktree Rust source searchable")
    if symbol_source_at(client, project, python_path, "linked_python_entry") is not None:
        raise AssertionError(f"{label}: parent watcher kept nested worktree Python source searchable")

    (root / "src" / "parent.rs").write_text("fn parent_after() {}\n", encoding="utf-8", newline="\n")
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if symbol_source_at(client, project, "src/parent.rs", "parent_after") is not None:
            break
        time.sleep(0.1)
    if symbol_source_at(client, project, "src/parent.rs", "parent_after") is None:
        raise AssertionError(f"{label}: ordinary parent watcher update stopped working")

    if symbol_source_at(client, project, rust_path, "linked_entry") is not None:
        raise AssertionError(f"{label}: parent index reintroduced linked worktree source")
    linked_project = open_project(client, nested)
    if symbol_source_at(client, linked_project, "src/shared.rs", "linked_entry") is None:
        raise AssertionError(f"{label}: explicitly opened worktree Rust source was not indexed")
    if symbol_source_at(client, linked_project, "src/shared.py", "linked_python_entry") is None:
        raise AssertionError(f"{label}: explicitly opened worktree Python source was not indexed")
    return {"parent_evicted": "true", "ordinary_updates": "true", "explicit_worktree": "true"}


def disk_bytes(root: Path) -> bytes:
    return (root / "units.py").read_bytes()


def candidate_body(source: str, old_multiplier: int, new_multiplier: int) -> str:
    body = source.replace(f"* {old_multiplier}", f"* {new_multiplier}")
    if body == source:
        raise AssertionError(
            f"fixture source did not contain expected multiplier {old_multiplier}"
        )
    return body


def edit(
    client: StdioClient,
    project: str | None,
    body: str,
    if_match: str,
    apply: bool,
) -> dict[str, Any]:
    arguments: dict[str, Any] = {
        "op": "replace",
        "path": "units.py",
        "symbol": "scale",
        "body": body,
        "if_match": if_match,
        "apply": apply,
    }
    if project is not None:
        arguments["project"] = project
    return client.tool("symforge_edit", arguments)


def is_refusal(result: dict[str, Any]) -> bool:
    text = StdioClient.text(result).casefold()
    return bool(result.get("isError")) or any(
        word in text
        for word in ("mismatch", "stale", "conflict", "does not match", "refused", "precondition")
    )


def open_project(client: StdioClient, root: Path) -> str:
    output = client.code(f"index_folder(path={str(root)!r}, add=True)")
    match = re.search(r"project_id=(\S+)", output)
    if not match:
        raise RuntimeError(f"checkout was not explicitly opened: {output}")
    return match.group(1)


def concurrent_guard_race(
    binary: Path,
    server_cwd: Path,
    home: Path,
    target_root: Path,
    label: str,
    explicit_project: bool,
) -> dict[str, str]:
    clients: list[StdioClient] = []
    try:
        clients.append(StdioClient(binary, server_cwd, home))
        clients.append(StdioClient(binary, server_cwd, home))
        projects = [
            open_project(client, target_root) if explicit_project else None
            for client in clients
        ]
        if explicit_project and projects[0] != projects[1]:
            raise AssertionError(f"{label}: clients selected different project IDs")

        original = symbol_source(clients[0], projects[0])
        if symbol_source(clients[1], projects[1]) != original:
            raise AssertionError(f"{label}: concurrent clients read different source")
        multiplier_match = re.search(r"\*\s*(\d+)", original)
        if not multiplier_match:
            raise AssertionError(f"{label}: source has no numeric multiplier")
        current_multiplier = int(multiplier_match.group(1))
        first_body = candidate_body(original, current_multiplier, 11)
        second_body = candidate_body(original, current_multiplier, 13)

        def apply(client: StdioClient, project: str | None, body: str) -> dict[str, Any]:
            return edit(client, project, body, original, apply=True)

        with ThreadPoolExecutor(max_workers=2) as pool:
            futures = [
                pool.submit(apply, clients[index], projects[index], body)
                for index, body in enumerate((first_body, second_body))
            ]
            responses = [future.result(timeout=90) for future in futures]

        rejected = [is_refusal(response) for response in responses]
        if sum(not result for result in rejected) != 1:
            raise AssertionError(
                f"{label}: expected exactly one concurrent guarded write to win; "
                f"refused={rejected}, results={[StdioClient.text(item) for item in responses]}"
            )
        final_source = symbol_source(clients[0], projects[0])
        if final_source.rstrip("\r\n") not in (
            first_body.rstrip("\r\n"),
            second_body.rstrip("\r\n"),
        ):
            raise AssertionError(f"{label}: final symbol does not match either guarded writer")
        if disk_bytes(target_root).decode("utf-8").rstrip("\r\n") != final_source.rstrip("\r\n"):
            raise AssertionError(f"{label}: final disk bytes differ from the winning symbol")
        return {
            "winner": "first" if final_source.rstrip("\r\n") == first_body.rstrip("\r\n") else "second",
            "loser_refused": "true",
        }
    finally:
        for client in clients:
            client.close()

def exercise_root(
    client: StdioClient,
    root: Path,
    label: str,
    initial_multiplier: int,
    project: str | None,
) -> dict[str, str]:
    original = symbol_source(client, project)
    before_bytes = disk_bytes(root)
    if before_bytes.decode("utf-8").rstrip("\r\n") != original.rstrip("\r\n"):
        raise AssertionError(f"{label}: initial disk/index mismatch")

    preview_body = candidate_body(original, initial_multiplier, 5)
    preview = edit(client, project, preview_body, original, apply=False)
    preview_text = client.text(preview)
    if "[DRY RUN]" not in preview_text:
        raise AssertionError(f"{label}: preview was not a dry run: {preview_text}")
    if disk_bytes(root) != before_bytes:
        raise AssertionError(f"{label}: preview changed raw disk bytes")
    if symbol_source(client, project) != original:
        raise AssertionError(f"{label}: preview changed get_symbol")

    fresh_body = candidate_body(original, initial_multiplier, 5)
    fresh = edit(client, project, fresh_body, original, apply=True)
    first_bytes = disk_bytes(root)
    first_source = symbol_source(client, project)
    if first_source.rstrip("\r\n") != fresh_body.rstrip("\r\n"):
        raise AssertionError(f"{label}: matching if_match did not update get_symbol: {client.text(fresh)}")
    if first_bytes.decode("utf-8").rstrip("\r\n") != fresh_body.rstrip("\r\n"):
        raise AssertionError(f"{label}: matching if_match wrote unexpected bytes")

    stale_body = candidate_body(original, initial_multiplier, 7)
    if stale_body == fresh_body:
        raise AssertionError(f"{label}: stale candidate did not differ from fresh candidate")
    stale = edit(client, project, stale_body, original, apply=True)
    refused = is_refusal(stale)
    if not refused:
        raise AssertionError(f"{label}: stale guard did not report refusal: {client.text(stale)}")
    if disk_bytes(root) != first_bytes:
        raise AssertionError(f"{label}: stale if_match overwrote raw disk bytes")
    if symbol_source(client, project) != first_source:
        raise AssertionError(f"{label}: stale if_match changed get_symbol")

    second_body = candidate_body(first_source, 5, 9)
    current = edit(client, project, second_body, first_source, apply=True)
    if disk_bytes(root).decode("utf-8").rstrip("\r\n") != second_body.rstrip("\r\n"):
        raise AssertionError(f"{label}: current if_match did not write expected bytes: {client.text(current)}")
    if symbol_source(client, project).rstrip("\r\n") != second_body.rstrip("\r\n"):
        raise AssertionError(f"{label}: current if_match not visible through get_symbol")
    return {
        "preview": preview_text,
        "stale": client.text(stale),
        "final": second_body,
    }


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Exercise symforge_edit if_match through real MCP stdio on an explicit candidate binary."
    )
    parser.add_argument("--binary", required=True, type=Path, help="exact candidate symforge executable")
    parser.add_argument("--checkout", required=True, type=Path, help="checkout used to build the candidate")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    checkout = args.checkout.resolve(strict=True)
    revision_result = hidden_run(["git", "rev-parse", "HEAD"], checkout)
    if revision_result.returncode:
        raise RuntimeError(f"cannot identify checkout revision: {revision_result.stderr.strip()}")
    revision = revision_result.stdout.strip()
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()

    failures: dict[str, str] = {}
    results: dict[str, Any] = {}
    with tempfile.TemporaryDirectory(prefix="symforge-if-match-stdio-") as scratch:
        temp = Path(scratch)
        primary = temp / "primary"
        secondary = temp / "secondary"
        home = temp / "isolated-home"
        home.mkdir()
        init_repo(primary, 2)
        init_repo(secondary, 3)

        daemon_env = os.environ.copy()
        daemon_env["SYMFORGE_HOME"] = str(home)
        daemon_env["SYMFORGE_WORKSPACE_ROOT"] = str(primary)
        daemon_env["SYMFORGE_SURFACE"] = "code"
        daemon_env["SYMFORGE_DAEMON_IDLE_SHUTDOWN_SECS"] = "5"
        daemon = subprocess.Popen(
            [str(binary), "daemon"],
            cwd=primary,
            creationflags=CREATE_NO_WINDOW,
            env=daemon_env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        time.sleep(1)
        if daemon.poll() is not None:
            raise RuntimeError("isolated candidate daemon exited before stdio test")
        client: StdioClient | None = None
        try:
            client = StdioClient(binary, primary, home)
            try:
                results["primary"] = exercise_root(client, primary, "primary", 2, None)
            except Exception as error:
                failures["primary"] = f"{type(error).__name__}: {error}"
            try:
                results["primary_documented"] = exercise_documented(client, primary, "primary", None)
            except Exception as error:
                failures["primary_documented"] = f"{type(error).__name__}: {error}"
            try:
                results["primary_worktree"] = exercise_worktree_root(client, primary, "primary", None)
            except Exception as error:
                failures["primary_worktree"] = f"{type(error).__name__}: {error}"
            try:
                results["primary_concurrent"] = concurrent_guard_race(
                    binary, primary, home, primary, "primary", False
                )
            except Exception as error:
                failures["primary_concurrent"] = f"{type(error).__name__}: {error}"

            primary_after_primary = disk_bytes(primary)
            try:
                primary_source_before_secondary = symbol_source(client, None)
            except Exception as error:
                failures["primary_read_before_secondary"] = f"{type(error).__name__}: {error}"
                primary_source_before_secondary = None

            secondary_project: str | None = None
            try:
                secondary_project = open_project(client, secondary)
                results["secondary_documented"] = exercise_documented(
                    client, secondary, "secondary", secondary_project
                )
                results["secondary_worktree"] = exercise_worktree_root(
                    client, secondary, "secondary", secondary_project
                )
                results["secondary"] = exercise_root(
                    client, secondary, "secondary", 3, secondary_project
                )
            except Exception as error:
                failures["secondary"] = f"{type(error).__name__}: {error}"
            try:
                results["secondary_concurrent"] = concurrent_guard_race(
                    binary, primary, home, secondary, "secondary", True
                )
            except Exception as error:
                failures["secondary_concurrent"] = f"{type(error).__name__}: {error}"

            if disk_bytes(primary) != primary_after_primary:
                failures["checkout_isolation_disk"] = "secondary actions changed primary bytes"
            if primary_source_before_secondary is not None:
                try:
                    if symbol_source(client, None) != primary_source_before_secondary:
                        failures["checkout_isolation_index"] = "secondary actions changed primary get_symbol"
                except Exception as error:
                    failures["checkout_isolation_index"] = f"{type(error).__name__}: {error}"
        finally:
            if client is not None:
                client.close()
            if daemon.poll() is None:
                daemon.terminate()
                daemon.wait(timeout=5)

    report = {
        "revision": revision,
        "binary": str(binary),
        "sha256": digest,
        "candidate_daemon": str(binary),
        "stdio": "verified",
        "isolated_home": True,
        "results": results,
        "failures": failures,
    }
    print(json.dumps(report, indent=2))
    if failures:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
