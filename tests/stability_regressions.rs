#![cfg(feature = "server")]

use std::fs;
use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::json;
use symforge::domain::ReferenceKind;
use symforge::live_index::LiveIndex;
use symforge::live_index::search::{search_symbols, search_text};
use symforge::process_util::hidden_command;
use symforge::protocol::SymForgeServer;
use symforge::watcher::WatcherInfo;
use tempfile::TempDir;

fn write_file(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().expect("fixture parent")).expect("create parent");
    fs::write(path, content).expect("write fixture");
}

fn run_git(cwd: &Path, args: &[&str]) {
    let output = hidden_command("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("git {args:?} spawn failed: {error}"));
    assert!(
        output.status.success(),
        "git {args:?} failed in {}:\n{}",
        cwd.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_committed_repo(root: &Path) {
    run_git(root, &["init", "-b", "main"]);
    run_git(root, &["config", "user.email", "test@example.com"]);
    run_git(root, &["config", "user.name", "symforge-regression-test"]);
    run_git(root, &["add", "-A"]);
    run_git(root, &["commit", "-m", "fixture"]);
}

fn add_linked_worktree(root: &Path, destination: &Path) {
    fs::create_dir_all(destination.parent().expect("worktree parent"))
        .expect("create worktree parent");
    run_git(
        root,
        &[
            "worktree",
            "add",
            "-b",
            "regression/nested",
            destination.to_str().expect("UTF-8 worktree path"),
        ],
    );
}

#[tokio::test]
async fn python_find_references_includes_executor_callback_and_excludes_same_named_parameter() {
    let fixture = TempDir::new().expect("temporary fixture");
    let root = fixture.path();
    write_file(root, "__init__.py", "");
    write_file(root, "core/__init__.py", "");
    write_file(
        root,
        "core/profiles.py",
        "def list_for_api():\n    return []\n",
    );
    write_file(
        root,
        "core/ollama.py",
        "def list_models(host):\n    return []\n",
    );
    write_file(
        root,
        "escape.py",
        "from ..core.profiles import list_for_api\n",
    );
    write_file(
        root,
        "server.py",
        "class PromptServer:\n    instance = None\n",
    );
    write_file(
        root,
        "routes.py",
        r#"# Profile HTTP API for the frontend toolbar.

import asyncio

from aiohttp import web
from server import PromptServer

from .core.ollama import list_models
from .core.profiles import list_for_api, load, save

routes = PromptServer.instance.routes
_PREFIX = "/ollama_ideogram4"


@routes.post(_PREFIX + "/ollama/models")
async def api_ollama_models(request):
    try:
        data = await request.json()
    except Exception:
        data = {}
    host = (data.get("host") or "").strip()
    try:
        loop = asyncio.get_running_loop()
        result = await loop.run_in_executor(None, lambda: list_models(host))
        return web.json_response(result)
    except Exception as e:
        return web.json_response({"error": str(e)}, status=400)


@routes.get(_PREFIX + "/profiles")
async def api_list(_request):
    try:
        loop = asyncio.get_running_loop()
        profiles = await loop.run_in_executor(None, list_for_api)
        return web.json_response({"profiles": profiles})
    except Exception as e:
        return web.json_response({"error": str(e)}, status=400)
"#,
    );
    write_file(
        root,
        "unrelated.py",
        "def unrelated(list_for_api):\n    return consume(list_for_api)\n",
    );

    let shared = LiveIndex::load(root).expect("load Python fixture");
    let server = SymForgeServer::new(
        shared,
        "python-callback-regression".to_string(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        Some(root.to_path_buf()),
        None,
    );
    let output = server
        .dispatch_tool_for_tests(
            "find_references",
            json!({
                "name": "list_for_api",
                "path": "core/profiles.py",
                "compact": true
            }),
        )
        .await;

    assert!(
        output.contains("routes.py:9"),
        "missing import reference:\n{output}"
    );
    assert!(
        !output.contains("unrelated.py:"),
        "same-named unrelated parameter must not be attributed:\n{output}"
    );
    assert!(
        !output.contains("escape.py:"),
        "relative import climbing above the index root must not resolve:\n{output}"
    );
    assert!(
        output.contains("routes.py:34"),
        "missing executor callback:\n{output}"
    );
}
#[test]
fn default_root_excludes_nested_linked_worktree_but_explicit_root_indexes_it() {
    let fixture = TempDir::new().expect("temporary fixture");
    let root = fixture.path().join("main");
    fs::create_dir_all(&root).expect("create main root");
    write_file(
        &root,
        "src/nested/ordinary.rs",
        concat!(
            "pub fn ordinary_nested_target() {}\n",
            "pub fn ordinary_nested_caller() { ordinary_nested_target(); }\n",
            "const ORDINARY_NESTED_TEXT_MARKER: &str = \"ordinary\";\n",
            "const ORDINARY_NESTED_REGEX_MARKER_7: &str = \"ordinary\";\n",
        ),
    );
    init_committed_repo(&root);

    let linked_root = root.join("nested-checkout");
    add_linked_worktree(&root, &linked_root);
    write_file(
        &linked_root,
        "src/linked_only.rs",
        concat!(
            "pub fn linked_worktree_only_target() {}\n",
            "pub fn linked_worktree_only_caller() { linked_worktree_only_target(); }\n",
            "const LINKED_WORKTREE_TEXT_MARKER: &str = \"linked\";\n",
            "const LINKED_WORKTREE_REGEX_MARKER_9: &str = \"linked\";\n",
        ),
    );

    let parent_index = LiveIndex::load(&root).expect("load parent checkout");
    let parent = parent_index.read();

    let normal_symbols = search_symbols(&parent, "ordinary_nested_target", None, 20);
    assert!(
        normal_symbols
            .hits
            .iter()
            .any(|hit| hit.path == "src/nested/ordinary.rs"),
        "ordinary nested source must stay visible: {:?}",
        normal_symbols.hits
    );
    let linked_symbols = search_symbols(&parent, "linked_worktree_only_target", None, 20);
    assert!(
        linked_symbols.hits.is_empty(),
        "default root must not index linked worktree symbols: {:?}",
        linked_symbols.hits
    );

    assert_eq!(
        parent
            .find_references_for_name("ordinary_nested_target", Some(ReferenceKind::Call), false)
            .len(),
        1,
        "references in ordinary nested source must remain visible"
    );
    assert!(
        parent
            .find_references_for_name(
                "linked_worktree_only_target",
                Some(ReferenceKind::Call),
                false
            )
            .is_empty(),
        "default root must not index linked worktree references"
    );

    let ordinary_text = search_text(&parent, Some("ORDINARY_NESTED_TEXT_MARKER"), None, false)
        .expect("search ordinary nested text");
    assert!(ordinary_text.total_matches > 0);
    let linked_text = search_text(&parent, Some("LINKED_WORKTREE_TEXT_MARKER"), None, false)
        .expect("search linked worktree text");
    assert_eq!(linked_text.total_matches, 0);

    let ordinary_regex = search_text(
        &parent,
        Some(r"ORDINARY_NESTED_REGEX_MARKER_[0-9]+"),
        None,
        true,
    )
    .expect("regex search ordinary nested source");
    assert!(ordinary_regex.total_matches > 0);
    let linked_regex = search_text(
        &parent,
        Some(r"LINKED_WORKTREE_REGEX_MARKER_[0-9]+"),
        None,
        true,
    )
    .expect("regex search linked worktree");
    assert_eq!(linked_regex.total_matches, 0);

    drop(parent);
    drop(parent_index);
    let warm_parent_index = LiveIndex::load(&root).expect("reload parent snapshot");
    let warm_parent = warm_parent_index.read();
    assert!(
        search_symbols(&warm_parent, "linked_worktree_only_target", None, 20)
            .hits
            .is_empty(),
        "warm parent load must not restore nested worktree symbols"
    );
    assert!(
        warm_parent
            .find_references_for_name(
                "linked_worktree_only_target",
                Some(ReferenceKind::Call),
                false
            )
            .is_empty(),
        "warm parent load must not restore nested worktree references"
    );
    assert_eq!(
        search_text(
            &warm_parent,
            Some("LINKED_WORKTREE_TEXT_MARKER"),
            None,
            false
        )
        .expect("warm text search")
        .total_matches,
        0
    );
    assert_eq!(
        search_text(
            &warm_parent,
            Some(r"LINKED_WORKTREE_REGEX_MARKER_[0-9]+"),
            None,
            true,
        )
        .expect("warm regex search")
        .total_matches,
        0
    );
    assert!(
        search_symbols(&warm_parent, "ordinary_nested_target", None, 20)
            .hits
            .iter()
            .any(|hit| hit.path == "src/nested/ordinary.rs"),
        "warm parent load must keep ordinary nested source visible"
    );
    drop(warm_parent);
    drop(warm_parent_index);

    let explicit_index = LiveIndex::load(&linked_root).expect("load selected worktree");
    let explicit = explicit_index.read();
    assert!(
        search_symbols(&explicit, "linked_worktree_only_target", None, 20)
            .hits
            .iter()
            .any(|hit| hit.path == "src/linked_only.rs"),
        "explicitly selected worktree must be indexed"
    );
    assert_eq!(
        explicit
            .find_references_for_name(
                "linked_worktree_only_target",
                Some(ReferenceKind::Call),
                false
            )
            .len(),
        1
    );
    assert!(
        search_text(&explicit, Some("LINKED_WORKTREE_TEXT_MARKER"), None, false)
            .expect("search selected worktree")
            .total_matches
            > 0
    );
}
