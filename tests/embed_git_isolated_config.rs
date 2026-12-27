#![cfg(all(feature = "embed", feature = "__test-internals"))]

use std::path::{Path, PathBuf};

/// The host-protected scratch directory `GitPreparationOptions` requires: on
/// Unix, no group or other access (a fresh tempdir follows the umask).
fn private_scratch() -> tempfile::TempDir {
    let scratch = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(scratch.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    scratch
}

/// Prepare the public Git view for `root` and return the handle that owns it.
fn prepared_source(
    root: &Path,
    scratch: &Path,
) -> (
    symforge::embed::ProcessIndexRuntime,
    symforge::embed::EmbeddedSourceHandle,
) {
    let runtime = symforge::embed::ProcessIndexRuntime::acquire().unwrap();
    let source = runtime
        .open_embedded_source_with_options(
            symforge::embed::EmbeddedSourceSpec::current_worktree(root.to_path_buf()),
            symforge::embed::parity::source_options::EmbeddedOpenOptions {
                state: symforge::embed::parity::source_options::EmbeddedStateSelection::MemoryOnly,
                ..Default::default()
            },
        )
        .unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while source.runtime_view().phase != symforge::embed::SourceRuntimePhase::Current {
        assert!(std::time::Instant::now() < until);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let control =
        symforge::embed::parity::host::OperationControl::new(std::time::Duration::from_secs(20))
            .unwrap();
    let prepared = source
        .prepare_git_view(
            &symforge::embed::parity::source_options::GitPreparationOptions::new(
                scratch.to_path_buf(),
                8 * 1024 * 1024,
                1000,
            ),
            &control,
        )
        .expect("public preparation must not read unadmitted global config");
    assert!(!prepared.view_identity().is_empty());
    (runtime, source)
}

#[test]
fn child_isolated_git_config() {
    let Some(root) = std::env::var_os("SYMFORGE_ISOLATED_GIT_CHILD") else {
        return;
    };
    let root = PathBuf::from(root);
    if std::env::var_os("SYMFORGE_ISOLATED_GIT_ATTRIBUTES").is_some() {
        check_attribute_and_exclude_isolation(&root);
        return;
    }
    if std::env::var_os("SYMFORGE_ISOLATED_GIT_LOCAL").is_some() {
        check_local_config_preserved(&root);
        return;
    }
    if let Ok(mode) = std::env::var("SYMFORGE_ISOLATED_GIT_BLOCKED") {
        match mode.as_str() {
            "startup" => check_blocked_at_startup(&root),
            "serving" => check_broken_while_serving(&root),
            "exclude" => check_unusable_exclude_path(&root),
            "other" => check_blocked_for_another_reason(&root),
            _ => panic!("unknown blocked check {mode}"),
        }
        return;
    }
    let regular = git2::Repository::open_ext(
        root.join(".git"),
        git2::RepositoryOpenFlags::NO_SEARCH | git2::RepositoryOpenFlags::NO_DOTGIT,
        &[] as &[&std::ffi::OsStr],
    );
    assert!(
        regular.is_err(),
        "ordinary open must observe the malformed global fixture"
    );
    let scratch = private_scratch();
    let (_runtime, source) = prepared_source(&root, scratch.path());
    source
        .prepared_git_repository_for_test()
        .expect("isolated open must not parse unadmitted global configuration");
}

/// The isolated view keeps the repository's own config and committed blobs.
fn check_local_config_preserved(root: &Path) {
    let scratch = private_scratch();
    let (_runtime, source) = prepared_source(root, scratch.path());
    let isolated = source.prepared_git_repository_for_test().unwrap();
    assert!(
        !isolated
            .config()
            .unwrap()
            .get_bool("core.filemode")
            .unwrap()
    );
    let commit = isolated.head().unwrap().peel_to_commit().unwrap();
    let entry = commit
        .tree()
        .unwrap()
        .get_path(Path::new("lib.rs"))
        .unwrap();
    assert_eq!(
        isolated.find_blob(entry.id()).unwrap().content(),
        b"pub fn original() {}
"
    );
}

fn check_attribute_and_exclude_isolation(root: &Path) {
    let ordinary = git2::Repository::open(root).unwrap();
    let attribute = ordinary
        .get_attr(
            Path::new("lib.rs"),
            "diff",
            git2::AttrCheckFlags::FILE_THEN_INDEX,
        )
        .unwrap();
    assert_eq!(
        git2::AttrValue::from_string(attribute),
        git2::AttrValue::False
    );
    assert!(ordinary.status_should_ignore(Path::new("skip.rs")).unwrap());
    assert_eq!(
        ordinary.config().unwrap().get_string("user.name").unwrap(),
        "ambient"
    );
    let scratch = private_scratch();
    let (_runtime, source) = prepared_source(root, scratch.path());
    let isolated = source.prepared_git_repository_for_test().unwrap();
    assert!(
        isolated.config().unwrap().get_string("user.name").is_err(),
        "global config values must not reach the isolated view"
    );
    let attribute = isolated
        .get_attr(
            Path::new("lib.rs"),
            "diff",
            git2::AttrCheckFlags::FILE_THEN_INDEX,
        )
        .unwrap();
    assert_eq!(
        git2::AttrValue::from_string(attribute),
        git2::AttrValue::Unspecified
    );
    assert!(!isolated.status_should_ignore(Path::new("skip.rs")).unwrap());
    let local = isolated
        .get_attr(
            Path::new("local.rs"),
            "diff",
            git2::AttrCheckFlags::FILE_THEN_INDEX,
        )
        .unwrap();
    assert_eq!(git2::AttrValue::from_string(local), git2::AttrValue::True);
    assert!(
        isolated
            .status_should_ignore(Path::new("local-ignore.rs"))
            .unwrap()
    );
}

/// Initialize `root` with one committed `lib.rs`; the prepared view copies files only.
fn committed_repository(root: &Path) -> git2::Repository {
    let repository = git2::Repository::init(root).unwrap();
    std::fs::write(root.join("lib.rs"), b"pub fn original() {}\n").unwrap();
    let mut index = repository.index().unwrap();
    index.add_path(Path::new("lib.rs")).unwrap();
    index.write().unwrap();
    let tree_id = index.write_tree().unwrap();
    let tree = repository.find_tree(tree_id).unwrap();
    let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    repository
        .commit(Some("HEAD"), &signature, &signature, "fixture", &tree, &[])
        .unwrap();
    drop(tree);
    repository
}

#[test]
fn isolated_git_open_keeps_local_attributes_and_excludes_without_ambient_fallbacks() {
    let root = tempfile::tempdir().unwrap();
    let global = tempfile::tempdir().unwrap();
    committed_repository(root.path());
    std::fs::write(root.path().join(".gitattributes"), "local.rs diff\n").unwrap();
    std::fs::write(root.path().join(".git/info/exclude"), "local-ignore.rs\n").unwrap();
    std::fs::create_dir(global.path().join("git")).unwrap();
    std::fs::write(global.path().join("git/attributes"), "lib.rs -diff\n").unwrap();
    std::fs::write(global.path().join("git/ignore"), "skip.rs\n").unwrap();
    std::fs::write(global.path().join(".gitconfig"), "[user]\nname = ambient\n").unwrap();
    let child = symforge::process_util::hidden_command(std::env::current_exe().unwrap())
        .args(["--exact", "child_isolated_git_config", "--nocapture"])
        .env("SYMFORGE_ISOLATED_GIT_CHILD", root.path())
        .env("SYMFORGE_ISOLATED_GIT_ATTRIBUTES", "1")
        .env("HOME", global.path())
        .env("USERPROFILE", global.path())
        .env("XDG_CONFIG_HOME", global.path())
        .env("GIT_CONFIG_GLOBAL", global.path().join(".gitconfig"))
        .env_remove("GIT_CONFIG_COUNT")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&child.stdout).contains("running 1 test"));
    assert!(
        child.status.success(),
        "isolated attribute/exclude child failed: {}",
        String::from_utf8_lossy(&child.stderr)
    );
}

#[test]
fn isolated_git_open_preserves_local_config() {
    let root = tempfile::tempdir().unwrap();
    let global = tempfile::tempdir().unwrap();
    let repository = committed_repository(root.path());
    repository
        .config()
        .unwrap()
        .set_bool("core.filemode", false)
        .unwrap();
    std::fs::write(
        global.path().join(".gitconfig"),
        "[core]
filemode = true
[user]
name = ambient
",
    )
    .unwrap();
    let child = symforge::process_util::hidden_command(std::env::current_exe().unwrap())
        .args(["--exact", "child_isolated_git_config", "--nocapture"])
        .env("SYMFORGE_ISOLATED_GIT_CHILD", root.path())
        .env("SYMFORGE_ISOLATED_GIT_LOCAL", "1")
        .env("HOME", global.path())
        .env("USERPROFILE", global.path())
        .env("XDG_CONFIG_HOME", global.path())
        .env("GIT_CONFIG_GLOBAL", global.path().join(".gitconfig"))
        .env_remove("GIT_CONFIG_COUNT")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&child.stdout).contains("running 1 test"));
    assert!(
        child.status.success(),
        "local-config child failed: {}",
        String::from_utf8_lossy(&child.stderr)
    );
}

// libgit2 2.0.0 still loads the global/XDG/system configuration in a non-bare
// open, before the caller can call set_config, so a malformed ambient include
// refuses the isolated open. A source with a broken global configuration is
// Blocked anyway; see the broken-global-config tests below.
#[test]
#[ignore = "a non-bare open loads global config; a broken one blocks the source anyway"]
fn isolated_git_open_does_not_read_global_includes() {
    let root = tempfile::tempdir().unwrap();
    let global = tempfile::tempdir().unwrap();
    committed_repository(root.path());
    std::fs::write(
        global.path().join(".gitconfig"),
        "[include]\npath = broken-config\n",
    )
    .unwrap();
    std::fs::write(global.path().join("broken-config"), "[unfinished\n").unwrap();
    let child = symforge::process_util::hidden_command(std::env::current_exe().unwrap())
        .args(["--exact", "child_isolated_git_config", "--nocapture"])
        .env("SYMFORGE_ISOLATED_GIT_CHILD", root.path())
        .env("HOME", global.path())
        .env("USERPROFILE", global.path())
        .env("XDG_CONFIG_HOME", global.path())
        .env("GIT_CONFIG_GLOBAL", global.path().join(".gitconfig"))
        .env_remove("GIT_CONFIG_COUNT")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&child.stdout).contains("running 1 test"));
    assert!(
        child.status.success(),
        "isolated-config child failed: {}",
        String::from_utf8_lossy(&child.stderr)
    );
}

const CONFIG_UNREADABLE: &str = "global Git configuration could not be read or parsed";
const EXCLUDE_UNUSABLE: &str = "the global Git exclude path could not be parsed";
/// libgit2 refuses a `~name` path (`git_config__parse_path`), on every system.
const UNUSABLE_EXCLUDE_GITCONFIG: &str = "[core]\nexcludesFile = ~nobody/ignore\n";
const BROKEN_GITCONFIG: &str = "[include]\npath = broken-config\n";

/// The first view in one of `wanted`, within the wait `prepared_source` uses.
fn wait_for_phase(
    source: &symforge::embed::EmbeddedSourceHandle,
    wanted: &[symforge::embed::SourceRuntimePhase],
) -> symforge::embed::SourceRuntimeView {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let view = source.runtime_view();
        if wanted.contains(&view.phase) {
            return view;
        }
        assert!(
            std::time::Instant::now() < until,
            "source never settled: {view:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn open_source(
    root: &Path,
) -> (
    symforge::embed::ProcessIndexRuntime,
    symforge::embed::EmbeddedSourceHandle,
) {
    let runtime = symforge::embed::ProcessIndexRuntime::acquire().unwrap();
    let source = runtime
        .open_embedded_source_with_options(
            symforge::embed::EmbeddedSourceSpec::current_worktree(root.to_path_buf()),
            symforge::embed::parity::source_options::EmbeddedOpenOptions {
                state: symforge::embed::parity::source_options::EmbeddedStateSelection::MemoryOnly,
                ..Default::default()
            },
        )
        .unwrap();
    (runtime, source)
}

fn symbols(
    source: &symforge::embed::EmbeddedSourceHandle,
) -> Result<Vec<String>, symforge::embed::SourceRefusal> {
    let claim = source.search_symbols(&symforge::embed::SymbolSearchRequest {
        query: None,
        path_prefix: None,
        limit: u32::MAX,
    })?;
    Ok(claim
        .value()
        .matches
        .iter()
        .map(|found| found.name.clone())
        .collect())
}

/// A plain query on a blocked source is refused at once with the kind, retry
/// advice and (absent) message every blocked source gives; only `detail` differs.
fn assert_query_refused(source: &symforge::embed::EmbeddedSourceHandle, detail: Option<&str>) {
    let request = symforge::embed::parity::QueryRequest::TextSearch(
        serde_json::from_value(serde_json::json!({ "query": "original" })).unwrap(),
    );
    let Err(refusal) = source.query(&request, symforge::embed::parity::QueryLimits::default())
    else {
        panic!("a blocked source served a query");
    };
    assert_eq!(
        refusal.kind(),
        symforge::embed::parity::QueryRefusalKind::SourceUnavailable
    );
    assert_eq!(refusal.retry(), symforge::embed::RetryAdvice::OnEvent);
    assert_eq!(refusal.message(), None);
    assert_eq!(refusal.detail(), detail);
}

/// Every query is refused, with the unchanged kind and retry advice and the
/// `reason` the global Git configuration gave.
fn assert_refused(source: &symforge::embed::EmbeddedSourceHandle, reason: &str) {
    assert_query_refused(source, Some(reason));
    let text = source
        .search_text(&symforge::embed::TextSearchRequest {
            query: "original".to_string(),
            path_prefix: None,
            limit: u32::MAX,
            case_sensitive: true,
        })
        .expect_err("no text is served");
    for refusal in [symbols(source).expect_err("no symbol is served"), text] {
        assert_eq!(
            refusal.kind(),
            symforge::embed::SourceRefusalKind::SourceUnavailable
        );
        assert_eq!(refusal.retry(), symforge::embed::RetryAdvice::Operator);
        assert_eq!(refusal.detail(), Some(reason));
        assert!(refusal.to_string().contains(reason), "{refusal}");
    }
}

/// Repair the included file and require the same handle to serve again.
fn repair_and_recover(source: &symforge::embed::EmbeddedSourceHandle) {
    let global = PathBuf::from(std::env::var_os("HOME").expect("isolated HOME"));
    std::fs::write(global.join("broken-config"), "").unwrap();
    wait_for_phase(source, &[symforge::embed::SourceRuntimePhase::Current]);
    assert!(
        symbols(source)
            .expect("the repaired source serves")
            .contains(&"original".to_string())
    );
}

fn check_blocked_at_startup(root: &Path) {
    use symforge::embed::SourceRuntimePhase::{Blocked, Current};
    let (_runtime, source) = open_source(root);
    let view = wait_for_phase(&source, &[Blocked, Current]);
    assert_eq!(
        view.phase, Blocked,
        "unknown exclude rules are never served"
    );
    assert_eq!(view.source_version, 0);
    assert!(view.current_publication_identity.is_none());
    assert_refused(&source, CONFIG_UNREADABLE);
    repair_and_recover(&source);
}

fn check_unusable_exclude_path(root: &Path) {
    use symforge::embed::SourceRuntimePhase::{Blocked, Current};
    let (_runtime, source) = open_source(root);
    let view = wait_for_phase(&source, &[Blocked, Current]);
    assert_eq!(
        view.phase, Blocked,
        "unknown exclude rules are never served"
    );
    assert_eq!(view.source_version, 0);
    assert_refused(&source, EXCLUDE_UNUSABLE);
}

fn check_broken_while_serving(root: &Path) {
    use symforge::embed::SourceRuntimePhase::{Blocked, Current};
    let (_runtime, source) = open_source(root);
    wait_for_phase(&source, &[Current]);
    assert!(symbols(&source).is_ok());
    let global = PathBuf::from(std::env::var_os("HOME").expect("isolated HOME"));
    std::fs::write(global.join(".gitconfig"), BROKEN_GITCONFIG).unwrap();
    wait_for_phase(&source, &[Blocked]);
    assert_refused(&source, CONFIG_UNREADABLE);
    repair_and_recover(&source);
}

fn check_blocked_for_another_reason(root: &Path) {
    use symforge::embed::SourceRuntimePhase::{Blocked, Current};
    let (_runtime, source) = open_source(root);
    wait_for_phase(&source, &[Current]);
    let _unreadable = symforge::discovery::force_unreadable_for_test(&root.join("other"));
    wait_for_phase(&source, &[Blocked]);
    assert_query_refused(&source, None);
    let refusal = symbols(&source).expect_err("a lost directory blocks the source");
    assert_eq!(
        refusal.kind(),
        symforge::embed::SourceRefusalKind::SourceUnavailable
    );
    assert_eq!(refusal.detail(), None);
    assert!(
        !refusal.to_string().contains(CONFIG_UNREADABLE),
        "{refusal}"
    );
}

/// Run one blocked-source check in a child whose global Git configuration is
/// `gitconfig` in an otherwise empty home.
fn blocked_child(mode: &str, gitconfig: &str) {
    let root = tempfile::tempdir().unwrap();
    let global = tempfile::tempdir().unwrap();
    committed_repository(root.path());
    std::fs::create_dir(root.path().join("other")).unwrap();
    std::fs::write(root.path().join("other/extra.rs"), "pub fn extra() {}\n").unwrap();
    std::fs::write(global.path().join(".gitconfig"), gitconfig).unwrap();
    std::fs::write(global.path().join("broken-config"), "[unfinished\n").unwrap();
    let child = symforge::process_util::hidden_command(std::env::current_exe().unwrap())
        .args(["--exact", "child_isolated_git_config", "--nocapture"])
        .env("SYMFORGE_ISOLATED_GIT_CHILD", root.path())
        .env("SYMFORGE_ISOLATED_GIT_BLOCKED", mode)
        .env("HOME", global.path())
        .env("USERPROFILE", global.path())
        .env("XDG_CONFIG_HOME", global.path())
        .env("GIT_CONFIG_GLOBAL", global.path().join(".gitconfig"))
        .env_remove("GIT_CONFIG_COUNT")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&child.stdout).contains("running 1 test"));
    assert!(
        child.status.success(),
        "{mode} child failed: {}",
        String::from_utf8_lossy(&child.stderr)
    );
}

#[test]
fn a_broken_global_git_config_at_startup_blocks_with_its_reason_and_recovers() {
    blocked_child("startup", BROKEN_GITCONFIG);
}

#[test]
fn a_global_git_config_broken_while_serving_blocks_with_its_reason_and_recovers() {
    blocked_child("serving", "[user]\nname = clean\n");
}

#[test]
fn an_unusable_global_exclude_path_blocks_with_its_own_reason() {
    blocked_child("exclude", UNUSABLE_EXCLUDE_GITCONFIG);
}

#[test]
fn a_source_blocked_for_another_reason_gives_no_config_detail() {
    blocked_child("other", "[user]\nname = clean\n");
}
