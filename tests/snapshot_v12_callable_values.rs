#![cfg(feature = "server")]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use symforge::domain::{ReferenceKind, StatePlacement};
use symforge::live_index::LiveIndex;
use symforge::live_index::index_lifecycle::activation::project_source_authority;
use symforge::live_index::persist::{self, IndexSnapshot};
use symforge::live_index::single_file::{ReindexResult, update_file_from_disk};
use symforge::live_index::store::{
    IndexLoadSource, SharedIndex, SharedIndexHandle, SnapshotVerifyState,
};
use symforge::watcher::{WatcherInfo, WatcherState, run_watcher};
use tempfile::TempDir;

const FIXTURE: &[(&str, &str)] = &[
    (
        "src/util.ts",
        r#"/** Builds a stable id. */
export function makeId(prefix: string): string {
    return prefix + "-1";
}

/** Trims a label. */
export const formatLabel = (value: string): string => value.trim();
export const handlers = [makeId];
"#,
    ),
    (
        "src/handlers.ts",
        r#"import { formatLabel, makeId } from "./util";

export function wire(register: (fn: unknown) => void): void {
    register(formatLabel);
    register(makeId);
}
export const handlers = [formatLabel, makeId];
"#,
    ),
    (
        "src/widgets.tsx",
        r#"/** Renders a labelled panel. */
export function Panel(props: { label: string }) {
    return <div className="panel">{props.label}</div>;
}
"#,
    ),
    (
        "src/view.tsx",
        r#"import { Panel } from "./widgets";

export function View() {
    return <Panel label="hello" />;
}
"#,
    ),
    (
        "src/worker.js",
        r#"class Worker {
    handle() {}
    stable() {}
    bind(fn) {
        this["h\u0061ndle"] = fn;
        install(this.handle);
        install(this.stable);
        const handlers = [this.stable];
    }
}

function install(callback) {
    callback();
}

export { Worker, install };
"#,
    ),
    (
        "pkg/provider.py",
        "def callback(): pass\nhandlers = [callback]\n",
    ),
    (
        "pkg/consumer.py",
        "from .provider import callback\nhandlers = [callback]\n",
    ),
];

const DIFFERENTIAL_RULES: &[&[&str]] = &[
    &["gen/"],
    &["*.gen.ts"],
    &["/project/a/"],
    &["project/b/"],
    &["/project/*.tmp.ts"],
    &["project/**/deep.ts"],
    &["**/any.ts"],
    &["/**/x/"],
    &["pro*/c/"],
    &["/other/d/"],
    &["/project/"],
    &["/*"],
    &["/*/src/"],
    &["project/**"],
    &["project/k*/", "!project/keep/"],
    &["/project/e.ts"],
    &["/project/e"],
    &["a?c/"],
    &["[ab]/"],
    &["\\#hash.ts"],
    &["\\!bang.ts"],
    &["sp.ts   "],
    &["sp2.ts\\ "],
    &["**/"],
    &["project/*/"],
    &["/project/**/z.ts"],
    &["deep/nested/"],
    &["PROJECT/case/"],
];

const DIFFERENTIAL_NAMES: &[&str] = &[
    "gen/f.ts",
    "a/f.ts",
    "b/f.ts",
    "c/f.ts",
    "d/f.ts",
    "e/f.ts",
    "x/f.ts",
    "abc/f.ts",
    "keep/f.ts",
    "kx/f.ts",
    "case/f.ts",
    "deep/nested/f.ts",
    "one.gen.ts",
    "one.tmp.ts",
    "any.ts",
    "deep.ts",
    "z.ts",
    "e.ts",
    "#hash.ts",
    "!bang.ts",
    "sp.ts",
    "sp2.ts",
    "plain.ts",
];

const UTIL: &str = "src/util.ts";

fn fixture() -> (TempDir, StatePlacement) {
    let dir = tempfile::tempdir().unwrap();
    for (name, content) in FIXTURE {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    let binding = match symforge::discovery::resolve_root_candidate(
        dir.path(),
        symforge::domain::RootCandidateSource::LaunchCwd,
        symforge::domain::RootRequestMode::Automatic,
    ) {
        symforge::domain::RootResolution::Bound(binding) => binding,
        resolution => panic!("fixture root should bind: {resolution:?}"),
    };
    let placement = symforge::discovery::resolve_state_placement(&binding);
    (dir, placement)
}

async fn checkpoint_and_restore(root: &Path, placement: &StatePlacement) -> SharedIndex {
    let fresh = LiveIndex::load(root).unwrap();
    persist::checkpoint_shared_index(&fresh, root, placement).expect("checkpoint");
    restore_checkpoint(root, placement).await
}

async fn checkpoint_restored_and_restore(
    root: &Path,
    placement: &StatePlacement,
    shared: &SharedIndex,
) -> SharedIndex {
    persist::checkpoint_shared_index(shared, root, placement).expect("checkpoint restored index");
    restore_checkpoint(root, placement).await
}

async fn restore_checkpoint(root: &Path, placement: &StatePlacement) -> SharedIndex {
    let snapshot = persist::load_snapshot(root, placement).expect("current snapshot restores");
    let mtimes = snapshot
        .files
        .iter()
        .map(|(path, file)| (path.clone(), file.mtime_secs))
        .collect();
    let restored = SharedIndexHandle::shared(persist::snapshot_to_live_index(snapshot, root));
    persist::background_verify(
        Arc::clone(&restored),
        root.to_path_buf(),
        mtimes,
        project_source_authority(root).active_observer(),
    )
    .await;
    {
        let index = restored.read();
        assert_eq!(index.load_source(), IndexLoadSource::SnapshotRestore);
        assert_eq!(
            index.snapshot_verify_state(),
            SnapshotVerifyState::completed_without_mismatches()
        );
    }
    restored
}

type Site = (
    String,
    (u32, u32),
    (u32, u32),
    ReferenceKind,
    Option<String>,
);

fn sites(hits: Vec<(&str, &symforge::domain::ReferenceRecord)>) -> Vec<Site> {
    let mut sites: Vec<Site> = hits
        .into_iter()
        .map(|(path, r)| {
            (
                path.to_owned(),
                r.byte_range,
                r.line_range,
                r.kind,
                r.qualified_name.clone(),
            )
        })
        .collect();
    sites.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
    sites
}

fn exact(index: &LiveIndex, path: &str, name: &str) -> Vec<Site> {
    sites(
        index
            .find_exact_references_for_symbol(path, name, None, None, None)
            .unwrap_or_else(|error| panic!("{path} {name}: {error}")),
    )
}

type SymbolRange = (
    String,
    String,
    (u32, u32),
    (u32, u32),
    Option<(u32, u32)>,
    Option<(u32, u32)>,
);

#[derive(Debug, PartialEq)]
struct Answers {
    jsx: Vec<Site>,
    exact: Vec<(&'static str, &'static str, Vec<Site>)>,
    dependents: Vec<Site>,
    symbols: Vec<SymbolRange>,
}

fn answers(index: &LiveIndex) -> Answers {
    let mut symbols = Vec::new();
    for (path, _) in FIXTURE {
        for s in &index.get_file(path).unwrap().symbols {
            symbols.push((
                path.to_string(),
                s.name.clone(),
                s.line_range,
                s.byte_range,
                s.item_byte_range,
                s.doc_byte_range,
            ));
        }
    }
    Answers {
        jsx: sites(index.find_references_for_name("Panel", Some(ReferenceKind::Call), false)),
        exact: [
            (UTIL, "makeId"),
            (UTIL, "formatLabel"),
            ("src/widgets.tsx", "Panel"),
            ("src/worker.js", "handle"),
            ("src/worker.js", "stable"),
            ("pkg/provider.py", "callback"),
        ]
        .into_iter()
        .map(|(path, name)| (path, name, exact(index, path, name)))
        .collect(),
        dependents: sites(index.find_dependents_for_file(UTIL)),
        symbols,
    }
}

fn value_use_from(sites: &[Site], path: &str, line: u32) -> bool {
    sites
        .iter()
        .any(|s| s.0 == path && s.2.0 == line && s.3 == ReferenceKind::ValueUse)
}

#[test]
fn prior_callback_snapshots_are_preserved_and_never_restored() {
    let (dir, placement) = fixture();
    let fresh = LiveIndex::load(dir.path()).unwrap();
    persist::checkpoint_shared_index(&fresh, dir.path(), &placement).expect("checkpoint");
    let snapshot_path = dir.path().join(".symforge").join("index.bin");
    let current = fs::read(&snapshot_path).unwrap();
    let decode = || -> IndexSnapshot {
        postcard::from_bytes(&current[..current.len() - 32]).expect("current payload decodes")
    };
    assert_eq!(decode().version, 14);
    let labelled = |version: u32| {
        let mut snapshot = decode();
        snapshot.version = version;
        let mut bytes = postcard::to_stdvec(&snapshot).unwrap();
        use sha2::Digest;
        let checksum = sha2::Sha256::digest(&bytes);
        bytes.extend_from_slice(&checksum);
        bytes
    };

    let current_label = labelled(14);
    fs::write(&snapshot_path, &current_label).unwrap();
    let restored = persist::load_snapshot(dir.path(), &placement)
        .expect("the same payload labelled 14 restores");
    assert_eq!(restored.files.len(), FIXTURE.len());

    for version in [11, 12, 13] {
        let prior_label = labelled(version);
        fs::write(&snapshot_path, &prior_label).unwrap();
        assert!(
            persist::load_snapshot(dir.path(), &placement).is_none(),
            "a format-{version} snapshot must not restore under format 14"
        );
        assert_eq!(
            fs::read(&snapshot_path).ok().as_deref(),
            Some(prior_label.as_slice()),
            "the format-{version} original stays in place for rollback"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restored_snapshot_answers_like_a_fresh_parse() {
    let (dir, placement) = fixture();
    let fresh = LiveIndex::load(dir.path()).unwrap();
    let expected = answers(&fresh.read());
    let restored = checkpoint_and_restore(dir.path(), &placement).await;
    let actual = answers(&restored.read());
    assert_eq!(actual, expected);

    assert!(
        value_use_from(&expected.exact[0].2, "src/handlers.ts", 4),
        "{expected:?}"
    );
    assert!(
        value_use_from(&expected.exact[1].2, "src/handlers.ts", 3),
        "{expected:?}"
    );
    assert!(
        expected
            .jsx
            .iter()
            .any(|s| s.0 == "src/view.tsx" && s.2.0 == 3),
        "{expected:?}"
    );
    assert!(
        expected.exact[3].2.is_empty(),
        "rebound method stays blocked: {expected:?}"
    );
    assert!(
        value_use_from(&expected.exact[4].2, "src/worker.js", 6),
        "{expected:?}"
    );
    for (query, path, line) in [
        (0, "src/handlers.ts", 6),
        (1, "src/handlers.ts", 6),
        (4, "src/worker.js", 7),
        (5, "pkg/provider.py", 1),
        (5, "pkg/consumer.py", 1),
    ] {
        assert!(
            value_use_from(&expected.exact[query].2, path, line),
            "{expected:?}"
        );
    }
    assert!(
        expected.dependents.iter().any(|s| s.0 == "src/handlers.ts"),
        "{expected:?}"
    );
    let util = fresh.read().get_file(UTIL).unwrap().content.clone();
    let item = |name: &str| {
        let symbol = expected
            .symbols
            .iter()
            .find(|s| s.0 == UTIL && s.1 == name)
            .unwrap();
        let (start, end) = symbol.4.unwrap();
        String::from_utf8(util[start as usize..end as usize].to_vec()).unwrap()
    };
    assert!(item("makeId").starts_with("/** Builds a stable id. */\nexport function makeId"));
    assert!(item("formatLabel").starts_with("/** Trims a label. */\nexport const formatLabel"));
}

fn imported_value_use(shared: &SharedIndex) -> bool {
    value_use_from(&exact(&shared.read(), UTIL, "makeId"), "src/handlers.ts", 4)
}

const UNEXPORTED_UTIL: &str = "/** Builds a stable id. */\nfunction makeId(prefix: string): string {\n    return prefix + \"-1\";\n}\n\n/** Trims a label. */\nexport const formatLabel = (value: string): string => value.trim();\n";

fn assert_exporter_edit_reaches_importer(dir: &Path, shared: &SharedIndex) {
    let original = fs::read_to_string(dir.join(UTIL)).unwrap();
    let importer = shared
        .read()
        .get_file("src/handlers.ts")
        .unwrap()
        .content_hash
        .clone();
    assert!(imported_value_use(shared));
    fs::write(dir.join(UTIL), UNEXPORTED_UTIL).unwrap();
    assert_eq!(
        update_file_from_disk(shared, dir, UTIL),
        ReindexResult::Reindexed
    );
    assert!(
        !imported_value_use(shared),
        "unexported function is still an exact import target"
    );
    fs::write(dir.join(UTIL), &original).unwrap();
    assert_eq!(
        update_file_from_disk(shared, dir, UTIL),
        ReindexResult::Reindexed
    );
    assert!(
        imported_value_use(shared),
        "re-exported function lost its importer"
    );
    assert_eq!(
        shared
            .read()
            .get_file("src/handlers.ts")
            .unwrap()
            .content_hash,
        importer
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exporter_edit_updates_importer_answers_in_fresh_and_restored_indexes() {
    let (dir, placement) = fixture();
    let fresh = LiveIndex::load(dir.path()).unwrap();
    assert_exporter_edit_reaches_importer(dir.path(), &fresh);
    let restored = checkpoint_and_restore(dir.path(), &placement).await;
    assert_exporter_edit_reaches_importer(dir.path(), &restored);
}

async fn wait_until(shared: &SharedIndex, expected: bool) -> bool {
    tokio::time::timeout(Duration::from_secs(10), async {
        while imported_value_use(shared) != expected {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .is_ok()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_watcher_carries_an_exporter_edit_to_a_restored_importer() {
    let (dir, placement) = fixture();
    let shared = checkpoint_and_restore(dir.path(), &placement).await;
    assert!(imported_value_use(&shared));
    let info = Arc::new(Mutex::new(WatcherInfo::default()));
    let watcher = tokio::spawn(run_watcher(
        dir.path().to_path_buf(),
        Arc::clone(&shared),
        Arc::clone(&info),
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while info.lock().state != WatcherState::Active {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("watcher becomes active");

    fs::write(dir.path().join(UTIL), UNEXPORTED_UTIL).unwrap();
    assert!(
        wait_until(&shared, false).await,
        "watcher left a stale exact import"
    );
    fs::write(dir.path().join(UTIL), FIXTURE[0].1).unwrap();
    assert!(
        wait_until(&shared, true).await,
        "watcher did not restore the exact import"
    );
    watcher.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_indexes_the_same_files_as_a_cold_load_under_git_info_exclude() {
    let (dir, placement) = fixture();
    let init = symforge::process_util::hidden_command("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .output()
        .expect("git init");
    assert!(init.status.success(), "git init failed");
    fs::write(dir.path().join(".git/info/exclude"), "hidden/\n").unwrap();
    fs::write(dir.path().join(".gitignore"), "built/\n").unwrap();
    fs::create_dir_all(dir.path().join("hidden")).unwrap();
    fs::create_dir_all(dir.path().join("built")).unwrap();
    fs::write(
        dir.path().join("hidden/b.ts"),
        "export function hidden() {}\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("built/b.ts"),
        "export function built() {}\n",
    )
    .unwrap();
    let paths = |shared: &SharedIndex| {
        let mut paths: Vec<String> = shared
            .read()
            .all_files()
            .map(|(path, _)| path.clone())
            .collect();
        paths.sort();
        paths
    };
    let cold = paths(&LiveIndex::load(dir.path()).unwrap());
    assert!(
        !cold.iter().any(|path| path.starts_with("hidden/")),
        "{cold:?}"
    );
    assert!(
        !cold.iter().any(|path| path.starts_with("built/")),
        "{cold:?}"
    );
    let first_restore = checkpoint_and_restore(dir.path(), &placement).await;
    assert_eq!(paths(&first_restore), cold);
    let second_restore =
        checkpoint_restored_and_restore(dir.path(), &placement, &first_restore).await;
    assert_eq!(paths(&second_restore), cold);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_watcher_skips_files_created_under_a_git_info_exclude_directory() {
    let (dir, _placement) = fixture();
    let init = symforge::process_util::hidden_command("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .output()
        .expect("git init");
    assert!(init.status.success(), "git init failed");
    fs::write(dir.path().join(".git/info/exclude"), "hidden/\n").unwrap();
    fs::create_dir_all(dir.path().join("hidden")).unwrap();
    let shared = LiveIndex::load(dir.path()).unwrap();
    let info = Arc::new(Mutex::new(WatcherInfo::default()));
    let watcher = tokio::spawn(run_watcher(
        dir.path().to_path_buf(),
        Arc::clone(&shared),
        Arc::clone(&info),
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while info.lock().state != WatcherState::Active {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("watcher becomes active");
    fs::write(
        dir.path().join("hidden/late.ts"),
        "export function late() {}\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/late.ts"),
        "export function visible() {}\n",
    )
    .unwrap();
    let indexed = tokio::time::timeout(Duration::from_secs(10), async {
        while shared
            .read()
            .all_files()
            .all(|(path, _)| path != "src/late.ts")
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        indexed.is_ok(),
        "the visible control file was never indexed"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        shared
            .read()
            .all_files()
            .all(|(path, _)| path != "hidden/late.ts"),
        "a file under an info/exclude directory was indexed"
    );
    watcher.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_watcher_on_a_restored_index_skips_ignored_directories() {
    let (dir, placement) = fixture();
    let init = symforge::process_util::hidden_command("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .output()
        .expect("git init");
    assert!(init.status.success(), "git init failed");
    fs::write(dir.path().join(".git/info/exclude"), "hidden/\n").unwrap();
    fs::write(dir.path().join(".gitignore"), "built/\n").unwrap();
    fs::create_dir_all(dir.path().join("hidden")).unwrap();
    fs::create_dir_all(dir.path().join("built")).unwrap();
    let shared = checkpoint_and_restore(dir.path(), &placement).await;
    let info = Arc::new(Mutex::new(WatcherInfo::default()));
    let watcher = tokio::spawn(run_watcher(
        dir.path().to_path_buf(),
        Arc::clone(&shared),
        Arc::clone(&info),
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while info.lock().state != WatcherState::Active {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("watcher becomes active");
    fs::write(
        dir.path().join("hidden/late.ts"),
        "export function late() {}\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("built/late.ts"),
        "export function built() {}\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("src/late.ts"),
        "export function visible() {}\n",
    )
    .unwrap();
    let indexed = tokio::time::timeout(Duration::from_secs(10), async {
        while shared
            .read()
            .all_files()
            .all(|(path, _)| path != "src/late.ts")
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        indexed.is_ok(),
        "the visible control file was never indexed"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    let leaked: Vec<String> = shared
        .read()
        .all_files()
        .map(|(path, _)| path.clone())
        .filter(|path| path.starts_with("hidden/") || path.starts_with("built/"))
        .collect();
    assert!(
        leaked.is_empty(),
        "ignored files were indexed after a restore: {leaked:?}"
    );
    watcher.abort();
}

fn git(dir: &Path, args: &[&str]) {
    let out = symforge::process_util::hidden_command("git")
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn placement_for(root: &Path) -> StatePlacement {
    match symforge::discovery::resolve_root_candidate(
        root,
        symforge::domain::RootCandidateSource::LaunchCwd,
        symforge::domain::RootRequestMode::Automatic,
    ) {
        symforge::domain::RootResolution::Bound(binding) => {
            symforge::discovery::resolve_state_placement(&binding)
        }
        resolution => panic!("fixture root should bind: {resolution:?}"),
    }
}

fn write_fixture(root: &Path, extra: &[(&str, &str)]) {
    for (name, content) in FIXTURE.iter().chain(extra) {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

fn file_set(shared: &SharedIndex) -> Vec<String> {
    let mut paths: Vec<String> = shared
        .read()
        .all_files()
        .map(|(path, _)| path.clone())
        .collect();
    paths.sort();
    paths
}

fn root_below_the_repository_top() -> (TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let root = repo.join("project");
    fs::create_dir_all(&root).unwrap();
    git(&repo, &["init", "-q"]);
    fs::write(
        repo.join(".gitignore"),
        "parentrule/\n/project/anchored/\n/elsewhere/\n",
    )
    .unwrap();
    fs::write(repo.join(".git/info/exclude"), "excluded/\n").unwrap();
    write_fixture(
        &root,
        &[
            ("parentrule/b.ts", "export function parent() {}\n"),
            ("excluded/c.ts", "export function excluded() {}\n"),
            ("anchored/d.ts", "export function anchored() {}\n"),
            ("elsewhere/e.ts", "export function elsewhere() {}\n"),
        ],
    );
    (tmp, root)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_linked_worktree_with_a_relative_gitdir_restore_honours_common_excludes() {
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path().join("main");
    fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q"]);
    fs::write(main.join("README.md"), "main\n").unwrap();
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-qm", "init"]);
    let worktree = tmp.path().join("linked");
    let relative_worktree = symforge::process_util::hidden_command("git")
        .args(["worktree", "add", "--relative-paths", "-q"])
        .arg(&worktree)
        .current_dir(&main)
        .output()
        .unwrap();
    if !relative_worktree.status.success() {
        let error = String::from_utf8_lossy(&relative_worktree.stderr);
        assert!(
            error.contains("unknown option") && error.contains("relative-paths"),
            "{error}"
        );
        git(
            &main,
            &["worktree", "add", "-q", worktree.to_str().unwrap()],
        );
        // Git <2.48 needs equivalent pointers; open the existing hidden Windows file.
        let mut marker = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(worktree.join(".git"))
            .unwrap();
        std::io::Write::write_all(&mut marker, b"gitdir: ../main/.git/worktrees/linked\n").unwrap();
    }
    assert!(
        worktree.join(".git").is_file(),
        "a linked worktree has a .git file"
    );
    let pointer = fs::read_to_string(worktree.join(".git")).unwrap();
    assert!(pointer.starts_with("gitdir: ../"), "{pointer}");
    fs::write(main.join(".git/info/exclude"), "hidden/\npayload/*\n").unwrap();
    fs::write(
        worktree.join(".gitignore"),
        "!/payload/kept.ts\n!hidden/keep.ts\n",
    )
    .unwrap();
    fs::write(worktree.join(".ignore"), "!/payload/dot.ts\n").unwrap();
    write_fixture(
        &worktree,
        &[
            ("hidden/b.ts", "export function hidden() {}\n"),
            ("hidden/keep.ts", "export function pruned() {}\n"),
            ("payload/kept.ts", "export function kept() {}\n"),
            ("payload/dot.ts", "export function dot() {}\n"),
            ("payload/drop.ts", "export function drop() {}\n"),
        ],
    );

    let cold = file_set(&LiveIndex::load(&worktree).unwrap());
    assert!(
        !cold.iter().any(|path| path.starts_with("hidden/")),
        "{cold:?}"
    );
    assert!(cold.contains(&"payload/kept.ts".to_string()), "{cold:?}");
    assert!(cold.contains(&"payload/dot.ts".to_string()), "{cold:?}");
    assert!(!cold.contains(&"payload/drop.ts".to_string()), "{cold:?}");
    let placement = placement_for(&worktree);
    let first_restore = checkpoint_and_restore(&worktree, &placement).await;
    assert_eq!(file_set(&first_restore), cold);
    let second_restore =
        checkpoint_restored_and_restore(&worktree, &placement, &first_restore).await;
    assert_eq!(file_set(&second_restore), cold);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_root_below_the_repository_top_restores_the_cold_file_set() {
    let (_tmp, root) = root_below_the_repository_top();
    let cold = file_set(&LiveIndex::load(&root).unwrap());
    for ignored in ["parentrule/", "excluded/", "anchored/"] {
        assert!(
            !cold.iter().any(|path| path.starts_with(ignored)),
            "{ignored} {cold:?}"
        );
    }
    assert!(cold.iter().any(|path| path == "elsewhere/e.ts"), "{cold:?}");
    let placement = placement_for(&root);
    let first_restore = checkpoint_and_restore(&root, &placement).await;
    assert_eq!(file_set(&first_restore), cold);
    let second_restore = checkpoint_restored_and_restore(&root, &placement, &first_restore).await;
    assert_eq!(file_set(&second_restore), cold);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_watcher_on_a_restored_root_below_the_repository_top_skips_enclosing_rules() {
    let (_tmp, root) = root_below_the_repository_top();
    let placement = placement_for(&root);
    let first_restore = checkpoint_and_restore(&root, &placement).await;
    let shared = checkpoint_restored_and_restore(&root, &placement, &first_restore).await;
    let info = Arc::new(Mutex::new(WatcherInfo::default()));
    let watcher = tokio::spawn(run_watcher(
        root.clone(),
        Arc::clone(&shared),
        Arc::clone(&info),
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while info.lock().state != WatcherState::Active {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("watcher becomes active");
    for dir in ["parentrule", "excluded", "anchored"] {
        fs::write(
            root.join(dir).join("late.ts"),
            "export function late() {}\n",
        )
        .unwrap();
    }
    fs::write(root.join("src/late.ts"), "export function visible() {}\n").unwrap();
    let indexed = tokio::time::timeout(Duration::from_secs(10), async {
        while shared
            .read()
            .all_files()
            .all(|(path, _)| path != "src/late.ts")
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        indexed.is_ok(),
        "the tracked control file was never indexed"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    let leaked: Vec<String> = shared
        .read()
        .all_files()
        .map(|(path, _)| path.clone())
        .filter(|path| path.ends_with("/late.ts") && !path.starts_with("src/"))
        .collect();
    assert!(
        leaked.is_empty(),
        "ignored files were indexed after a restore: {leaked:?}"
    );
    watcher.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subroot_ignore_reinclude_restores_the_cold_file_set_twice() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let root = repo.join("project");
    fs::create_dir_all(&root).unwrap();
    git(&repo, &["init", "-q"]);
    fs::write(repo.join(".gitignore"), "built/\nhidden/\n").unwrap();
    fs::write(root.join(".gitignore"), "!built/\n").unwrap();
    write_fixture(
        &root,
        &[
            ("built/x.ts", "export function built() {}\n"),
            ("hidden/x.ts", "export function hidden() {}\n"),
        ],
    );

    let cold = file_set(&LiveIndex::load(&root).unwrap());
    assert!(cold.iter().any(|path| path == "built/x.ts"), "{cold:?}");
    assert!(
        !cold.iter().any(|path| path.starts_with("hidden/")),
        "{cold:?}"
    );
    let first_restore = checkpoint_and_restore(&root, &placement_for(&root)).await;
    assert_eq!(file_set(&first_restore), cold);
    let second_restore =
        checkpoint_restored_and_restore(&root, &placement_for(&root), &first_restore).await;
    assert_eq!(file_set(&second_restore), cold);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_non_git_root_keeps_dot_gitignore_files_after_two_restores() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".gitignore"), "built/\n").unwrap();
    write_fixture(&root, &[("built/x.ts", "export function built() {}\n")]);

    let cold = file_set(&LiveIndex::load(&root).unwrap());
    assert!(cold.iter().any(|path| path == "built/x.ts"), "{cold:?}");
    let first_restore = checkpoint_and_restore(&root, &placement_for(&root)).await;
    assert_eq!(file_set(&first_restore), cold);
    let second_restore =
        checkpoint_restored_and_restore(&root, &placement_for(&root), &first_restore).await;
    assert_eq!(file_set(&second_restore), cold);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parent_rules_restore_exactly_the_cold_file_set() {
    let mut failures = Vec::new();
    for rule in DIFFERENTIAL_RULES {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let root = repo.join("project");
        fs::create_dir_all(&root).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join(".gitignore"), format!("{}\n", rule.join("\n"))).unwrap();
        for name in DIFFERENTIAL_NAMES {
            for base in ["", "m/n/"] {
                let path = root.join(format!("{base}{name}"));
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, "export function f() {}\n").unwrap();
            }
        }
        let cold = file_set(&LiveIndex::load(&root).unwrap());
        let placement = placement_for(&root);
        let first_restore = checkpoint_and_restore(&root, &placement).await;
        for (cycle, restored) in [
            ("first", file_set(&first_restore)),
            (
                "second",
                file_set(&checkpoint_restored_and_restore(&root, &placement, &first_restore).await),
            ),
        ] {
            if restored != cold {
                let missing: Vec<_> = cold
                    .iter()
                    .filter(|path| !restored.contains(path))
                    .collect();
                let extra: Vec<_> = restored
                    .iter()
                    .filter(|path| !cold.contains(path))
                    .collect();
                failures.push(format!(
                    "{rule:?} ({cycle} restore): misses {missing:?}, adds {extra:?}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_separate_git_dir_restore_honours_its_own_info_exclude() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let git_dir = tmp.path().join("gitdir");
    let out = symforge::process_util::hidden_command("git")
        .arg("init")
        .arg("-q")
        .arg("--separate-git-dir")
        .arg(&git_dir)
        .arg(&root)
        .output()
        .expect("git init");
    assert!(out.status.success(), "git init --separate-git-dir failed");
    fs::write(git_dir.join("info/exclude"), "hidden/\n").unwrap();
    write_fixture(&root, &[("hidden/b.ts", "export function hidden() {}\n")]);
    let cold = file_set(&LiveIndex::load(&root).unwrap());
    assert!(
        !cold.iter().any(|path| path.starts_with("hidden/")),
        "{cold:?}"
    );
    let restored = checkpoint_and_restore(&root, &placement_for(&root)).await;
    assert_eq!(file_set(&restored), cold);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bare_relative_commondir_resolves_from_the_administrative_directory() {
    for (directory_marker, common_exclude, nested) in [
        (false, true, false),
        (true, true, false),
        (false, false, false),
        (true, false, false),
        (false, true, true),
        (true, true, true),
        (false, false, true),
        (true, false, true),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("workspace");
        fs::create_dir_all(&outer).unwrap();
        let root = if nested {
            git(&outer, &["init", "-q"]);
            outer.join("libs/repo")
        } else {
            outer.clone()
        };
        let admin = if directory_marker {
            root.join(".git")
        } else {
            tmp.path().join("admin")
        };
        init_common_directory_repository(&root, &admin, directory_marker);
        fs::create_dir_all(admin.join("info")).unwrap();
        fs::write(admin.join("info/exclude"), "healthy/\n").unwrap();
        fs::write(admin.join("common/info/exclude"), "omitted.ts\n").unwrap();
        if !common_exclude {
            fs::remove_file(admin.join("common/info/exclude")).unwrap();
        }
        write_fixture(
            &root,
            &[
                ("omitted.ts", "export function omitted() {}\n"),
                ("healthy/control.ts", "export function control() {}\n"),
            ],
        );
        let omitted = if nested {
            "libs/repo/omitted.ts"
        } else {
            "omitted.ts"
        };
        let control = if nested {
            "libs/repo/healthy/control.ts"
        } else {
            "healthy/control.ts"
        };
        let cold = file_set(&LiveIndex::load(&outer).unwrap());
        assert_eq!(
            cold.contains(&omitted.to_string()),
            !common_exclude,
            "directory_marker={directory_marker}, common_exclude={common_exclude}, nested={nested}: {cold:?}"
        );
        assert!(
            cold.contains(&control.to_string()),
            "directory_marker={directory_marker}, common_exclude={common_exclude}, nested={nested}: {cold:?}"
        );
        let restored = checkpoint_and_restore(&outer, &placement_for(&outer)).await;
        let restored = file_set(&restored);
        assert_eq!(
            restored, cold,
            "directory_marker={directory_marker}, common_exclude={common_exclude}, nested={nested}"
        );
        assert_eq!(restored.contains(&omitted.to_string()), !common_exclude);
        assert!(restored.contains(&control.to_string()));
        assert_watcher_refreshes_file(
            &outer,
            control,
            b"export function control() {}\nexport function edited() {}\n",
        )
        .await;
    }
}

fn init_common_directory_repository(root: &Path, admin: &Path, directory_marker: bool) {
    fs::create_dir_all(root).unwrap();
    git(
        root,
        &[
            "init",
            "--bare",
            "-q",
            admin.join("common").to_str().unwrap(),
        ],
    );
    git(&admin.join("common"), &["config", "core.bare", "false"]);
    fs::copy(admin.join("common/HEAD"), admin.join("HEAD")).unwrap();
    fs::write(admin.join("commondir"), "common\n").unwrap();
    if !directory_marker {
        fs::write(root.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn global_rules_are_anchored_to_each_owning_repository_across_lanes() {
    const CHILD: &str = "SYMFORGE_TEST_GLOBAL_RULE_ANCHORS";
    if std::env::var_os(CHILD).is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let global = tmp.path().join("global-ignore");
        fs::write(&global, "/payload.ts\n/src/blocked.ts\nglobal.ts\n/src/info_keep.ts\n/src/gitignore_keep.ts\n/src/ignore_keep.ts\n").unwrap();
        let config = tmp.path().join("gitconfig");
        fs::write(
            &config,
            format!(
                "[core]\n excludesFile = \"{}\"\n",
                global.to_string_lossy().replace('\\', "/")
            ),
        )
        .unwrap();
        let cwd = tmp.path().join("unrelated-cwd");
        fs::create_dir(&cwd).unwrap();
        let output = symforge::process_util::hidden_command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "global_rules_are_anchored_to_each_owning_repository_across_lanes",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("GIT_CONFIG_GLOBAL", &config)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    for layout in 0..3 {
        for scope in 0..3 {
            let tmp = tempfile::tempdir().unwrap();
            let outer = tmp.path().join("workspace");
            fs::create_dir(&outer).unwrap();
            let owner = if scope == 2 {
                git(&outer, &["init", "-q"]);
                outer.join("nested")
            } else {
                outer.clone()
            };
            let exclude = if layout == 0 {
                fs::create_dir_all(&owner).unwrap();
                git(&owner, &["init", "-q"]);
                owner.join(".git/info/exclude")
            } else {
                let admin = if layout == 1 {
                    owner.join(".git")
                } else {
                    tmp.path().join("admin")
                };
                init_common_directory_repository(&owner, &admin, layout == 1);
                admin.join("common/info/exclude")
            };
            fs::write(exclude, "!/src/info_keep.ts\n").unwrap();
            fs::write(owner.join(".gitignore"), "!/src/gitignore_keep.ts\n").unwrap();
            fs::write(owner.join(".ignore"), "!/src/ignore_keep.ts\n").unwrap();
            const OMITTED: &[&str] = &["payload.ts", "src/blocked.ts", "src/deep/global.ts"];
            const INCLUDED: &[&str] = &[
                "src/payload.ts",
                "src/deeper/blocked.ts",
                "src/info_keep.ts",
                "src/gitignore_keep.ts",
                "src/ignore_keep.ts",
                "src/visible.ts",
            ];
            for relative in OMITTED.iter().chain(INCLUDED) {
                let path = owner.join(relative);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, "export function old() {}\n").unwrap();
            }
            for (paths, expected) in [(OMITTED, 0), (INCLUDED, 1)] {
                for path in paths {
                    // Git does not read .ignore; its override is asserted below.
                    let expected = if *path == "src/ignore_keep.ts" {
                        0
                    } else {
                        expected
                    };
                    let output = symforge::process_util::hidden_command("git")
                        .args(["check-ignore", "-q", path])
                        .current_dir(&owner)
                        .output()
                        .unwrap();
                    assert_eq!(
                        output.status.code(),
                        Some(expected),
                        "Git oracle: layout={layout}, scope={scope}, path={path}"
                    );
                }
            }
            let index_root = if scope == 1 {
                owner.join("src")
            } else {
                outer.clone()
            };
            let relative = |path: &str| {
                owner
                    .join(path)
                    .strip_prefix(&index_root)
                    .ok()
                    .map(|path| path.to_string_lossy().replace('\\', "/"))
            };
            let cold = file_set(&LiveIndex::load(&index_root).unwrap());
            for path in OMITTED.iter().filter_map(|path| relative(path)) {
                assert!(
                    !cold.contains(&path),
                    "layout={layout}, scope={scope}, omitted={path}: {cold:?}"
                );
            }
            for path in INCLUDED.iter().filter_map(|path| relative(path)) {
                assert!(
                    cold.contains(&path),
                    "layout={layout}, scope={scope}, included={path}: {cold:?}"
                );
            }
            let restored = checkpoint_and_restore(&index_root, &placement_for(&index_root)).await;
            assert_eq!(file_set(&restored), cold, "layout={layout}, scope={scope}");

            let shared = LiveIndex::load(&index_root).unwrap();
            let info = Arc::new(Mutex::new(WatcherInfo::default()));
            let watcher = tokio::spawn(run_watcher(
                index_root.clone(),
                Arc::clone(&shared),
                Arc::clone(&info),
            ));
            wait_for(|| info.lock().state == WatcherState::Active).await;
            for path in OMITTED {
                fs::write(owner.join(path), "export function hidden_new() {}\n").unwrap();
            }
            const VISIBLE_EDIT: &str = "export function visible_new() {}\n";
            for path in INCLUDED {
                fs::write(owner.join(path), VISIBLE_EDIT).unwrap();
            }
            wait_for(|| {
                INCLUDED
                    .iter()
                    .filter_map(|path| relative(path))
                    .all(|path| {
                        shared
                            .read()
                            .get_file(&path)
                            .is_some_and(|file| file.content.as_slice() == VISIBLE_EDIT.as_bytes())
                    })
            })
            .await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            watcher.abort();
            for path in OMITTED.iter().filter_map(|path| relative(path)) {
                assert!(
                    shared.read().get_file(&path).is_none(),
                    "layout={layout}, scope={scope}, watcher admitted={path}"
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outer_ignored_ancestors_block_watcher_admission_at_every_repository_boundary() {
    for (directory_marker, nested_owner) in
        [(false, false), (true, false), (false, true), (true, true)]
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("workspace");
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q"]);
        let owner = if nested_owner {
            let owner = root.join("middle");
            let admin = owner.join(".git");
            init_common_directory_repository(&owner, &admin, true);
            owner
        } else {
            root.clone()
        };
        fs::write(owner.join(".ignore"), "hidden/\n").unwrap();
        let nested = owner.join("hidden/repo");
        let admin = if directory_marker {
            nested.join(".git")
        } else {
            tmp.path().join("admin")
        };
        init_common_directory_repository(&nested, &admin, directory_marker);
        write_fixture(
            &nested,
            &[("saved.ts", "export function hidden_old() {}\n")],
        );
        write_fixture(
            &root,
            &[("visible.ts", "export function visible_old() {}\n")],
        );
        let hidden = nested
            .join("saved.ts")
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let cold = file_set(&LiveIndex::load(&root).unwrap());
        assert!(!cold.contains(&hidden));
        assert!(cold.contains(&"visible.ts".to_string()));
        let restored = checkpoint_and_restore(&root, &placement_for(&root)).await;
        assert_eq!(file_set(&restored), cold);

        let shared = LiveIndex::load(&root).unwrap();
        let info = Arc::new(Mutex::new(WatcherInfo::default()));
        let watcher = tokio::spawn(run_watcher(
            root.clone(),
            Arc::clone(&shared),
            Arc::clone(&info),
        ));
        wait_for(|| info.lock().state == WatcherState::Active).await;
        fs::write(nested.join("saved.ts"), "export function hidden_new() {}\n").unwrap();
        const VISIBLE_EDIT: &str = "export function visible_new() {}\n";
        fs::write(root.join("visible.ts"), VISIBLE_EDIT).unwrap();
        wait_for(|| {
            shared
                .read()
                .get_file("visible.ts")
                .is_some_and(|file| file.content.as_slice() == VISIBLE_EDIT.as_bytes())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        watcher.abort();
        assert!(
            shared.read().get_file(&hidden).is_none(),
            "directory_marker={directory_marker}, nested_owner={nested_owner}"
        );
        assert!(
            !shared
                .scout_plan()
                .unwrap()
                .entries
                .iter()
                .any(|entry| entry.path.normalized_utf8.as_deref() == Some(hidden.as_str()))
        );
    }
}

const NESTED_GEN: &str = "libs/foo/build/gen.ts";

fn nested_repository_fixture() -> (TempDir, std::path::PathBuf, StatePlacement) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(root.join("libs/foo/build")).unwrap();
    git(&root, &["init", "-q"]);
    git(&root.join("libs/foo"), &["init", "-q"]);
    fs::write(root.join(".gitignore"), "build/\n").unwrap();
    write_fixture(&root, &[(NESTED_GEN, "export function gen() {}\n")]);
    let placement = placement_for(&root);
    (tmp, root, placement)
}

fn nested_content(shared: &SharedIndex) -> Option<Vec<u8>> {
    shared
        .read()
        .get_file(NESTED_GEN)
        .map(|file| file.content.clone())
}

const NESTED_EDIT: &str = "export function gen() {}\nexport function edited() {}\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_watcher_updates_a_file_inside_a_nested_repository_that_outer_rules_name() {
    let (_tmp, root, _placement) = nested_repository_fixture();
    assert_watcher_refreshes_reincluded_file(&root).await;
}

async fn assert_watcher_refreshes_reincluded_file(root: &Path) {
    assert_watcher_refreshes_file(root, NESTED_GEN, NESTED_EDIT.as_bytes()).await;
}

async fn assert_watcher_refreshes_file(root: &Path, relative: &str, edited: &[u8]) {
    let shared = LiveIndex::load(root).unwrap();
    let content = || {
        shared
            .read()
            .get_file(relative)
            .map(|file| file.content.clone())
    };
    assert!(content().is_some(), "the cold load indexes {relative}");
    let info = Arc::new(Mutex::new(WatcherInfo::default()));
    let watcher = tokio::spawn(run_watcher(
        root.to_path_buf(),
        Arc::clone(&shared),
        Arc::clone(&info),
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while info.lock().state != WatcherState::Active {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("watcher becomes active");
    fs::write(root.join(relative), edited).unwrap();
    let updated = tokio::time::timeout(Duration::from_secs(10), async {
        while content().as_deref() != Some(edited) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    watcher.abort();
    assert!(
        updated.is_ok(),
        "the index still serves {:?}",
        content().map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    );
}

fn dotignore_fixture() -> (TempDir, std::path::PathBuf, StatePlacement) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    fs::write(root.join(".gitignore"), "build/\n").unwrap();
    fs::write(root.join(".ignore"), "!libs/foo/build/\n").unwrap();
    write_fixture(&root, &[(NESTED_GEN, "export function gen() {}\n")]);
    let placement = placement_for(&root);
    (tmp, root, placement)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_watcher_refreshes_a_dotignore_reincluded_file() {
    let (_tmp, root, _placement) = dotignore_fixture();
    assert_watcher_refreshes_reincluded_file(&root).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_nested_repository_keeps_files_the_outer_rules_would_ignore_after_a_restore() {
    let (_tmp, root, placement) = nested_repository_fixture();
    let cold = file_set(&LiveIndex::load(&root).unwrap());
    assert!(cold.contains(&NESTED_GEN.to_string()));
    let restored = checkpoint_and_restore(&root, &placement).await;
    assert_eq!(file_set(&restored), cold);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dotignore_reinclude_survives_a_restore() {
    let (_tmp, root, placement) = dotignore_fixture();
    let cold = file_set(&LiveIndex::load(&root).unwrap());
    assert!(cold.contains(&NESTED_GEN.to_string()));
    let restored = checkpoint_and_restore(&root, &placement).await;
    assert_eq!(file_set(&restored), cold);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rule_only_changes_reconcile_untouched_files_and_refresh_the_watcher_cache() {
    let (_tmp, root, _placement) = dotignore_fixture();
    let shared = LiveIndex::load(&root).unwrap();
    assert!(nested_content(&shared).is_some());
    let info = Arc::new(Mutex::new(WatcherInfo::default()));
    let watcher = tokio::spawn(run_watcher(root.clone(), shared.clone(), info.clone()));
    wait_for(|| info.lock().state == WatcherState::Active).await;
    fs::write(root.join(".ignore"), "").unwrap();
    wait_for_removal(&shared, &info).await;
    git(&root.join("libs/foo"), &["init", "-q"]);
    wait_for(|| nested_content(&shared).is_some()).await;
    fs::remove_dir_all(root.join("libs/foo/.git")).unwrap();
    wait_for(|| nested_content(&shared).is_none()).await;
    fs::write(root.join(".ignore"), "!libs/foo/build/\n").unwrap();
    wait_for(|| nested_content(&shared).is_some()).await;
    fs::write(root.join(NESTED_GEN), NESTED_EDIT).unwrap();
    wait_for(|| nested_content(&shared).as_deref() == Some(NESTED_EDIT.as_bytes())).await;
    watcher.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn info_exclude_changes_reconcile_untouched_files_and_later_edits() {
    let (_tmp, root, _placement) = dotignore_fixture();
    fs::write(root.join(".ignore"), "").unwrap();
    fs::write(root.join(".gitignore"), "").unwrap();
    let shared = LiveIndex::load(&root).unwrap();
    assert!(nested_content(&shared).is_some());
    let info = Arc::new(Mutex::new(WatcherInfo::default()));
    let watcher = tokio::spawn(run_watcher(root.clone(), shared.clone(), info.clone()));
    wait_for(|| info.lock().state == WatcherState::Active).await;
    fs::write(root.join(".git/info/exclude"), "build/\n").unwrap();
    wait_for_removal(&shared, &info).await;
    fs::write(root.join(".git/info/exclude"), "").unwrap();
    wait_for(|| nested_content(&shared).is_some()).await;
    fs::write(root.join(NESTED_GEN), NESTED_EDIT).unwrap();
    wait_for(|| nested_content(&shared).as_deref() == Some(NESTED_EDIT.as_bytes())).await;
    fs::write(root.join(".git/info/exclude"), "build/\n").unwrap();
    wait_for(|| nested_content(&shared).is_none()).await;
    fs::write(root.join(NESTED_GEN), "export function blocked() {}\n").unwrap();
    fs::write(root.join("control.ts"), NESTED_EDIT).unwrap();
    wait_for(|| shared.read().get_file("control.ts").is_some()).await;
    assert!(nested_content(&shared).is_none());
    watcher.abort();
}

#[track_caller]
fn wait_for(predicate: impl Fn() -> bool) -> impl std::future::Future<Output = ()> {
    let caller = std::panic::Location::caller();
    async move {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !predicate() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("watcher reconciles the current rules at {caller}"));
    }
}

async fn wait_for_removal(shared: &SharedIndex, info: &Arc<Mutex<WatcherInfo>>) {
    let removed = tokio::time::timeout(Duration::from_secs(10), async {
        while nested_content(shared).is_some() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        removed.is_ok(),
        "watcher {:?}, plan {:?}",
        info.lock().state,
        shared.scout_plan().map(|plan| (
            plan.coverage,
            plan.entries
                .iter()
                .map(|entry| entry.path.normalized_utf8.clone())
                .collect::<Vec<_>>(),
            plan.issues.clone()
        ))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incomplete_higher_priority_rules_do_not_evict_a_saved_row() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    write_fixture(
        &root,
        &[("payload/saved.ts", "export function saved() {}\n")],
    );
    let placement = placement_for(&root);
    let fresh = LiveIndex::load(&root).unwrap();
    persist::checkpoint_shared_index(&fresh, &root, &placement).unwrap();
    drop(fresh);
    fs::write(root.join(".gitignore"), "payload/\n").unwrap();
    fs::write(root.join(".ignore"), [0xff, 0xfe]).unwrap();
    let snapshot = persist::load_snapshot(&root, &placement).unwrap();
    let mtimes = snapshot
        .files
        .iter()
        .map(|(path, file)| (path.clone(), file.mtime_secs))
        .collect();
    let restored = SharedIndexHandle::shared(persist::snapshot_to_live_index(snapshot, &root));
    persist::background_verify(
        restored.clone(),
        root.clone(),
        mtimes,
        project_source_authority(&root).active_observer(),
    )
    .await;
    assert!(file_set(&restored).contains(&"payload/saved.ts".to_string()));
    assert_ne!(
        restored.read().snapshot_verify_state(),
        SnapshotVerifyState::completed_without_mismatches()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_drops_an_unchanged_file_excluded_by_new_ancestor_rules() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let root = repo.join("project");
    fs::create_dir_all(&root).unwrap();
    git(&repo, &["init", "-q"]);
    write_fixture(&root, &[("payload/old.ts", "export function old() {}\n")]);
    let placement = placement_for(&root);
    let fresh = LiveIndex::load(&root).unwrap();
    assert!(file_set(&fresh).contains(&"payload/old.ts".to_string()));
    persist::checkpoint_shared_index(&fresh, &root, &placement).unwrap();
    drop(fresh);
    fs::write(repo.join(".gitignore"), "/project/payload/\n").unwrap();
    let snapshot = persist::load_snapshot(&root, &placement).unwrap();
    let mtimes = snapshot
        .files
        .iter()
        .map(|(path, file)| (path.clone(), file.mtime_secs))
        .collect();
    let restored = SharedIndexHandle::shared(persist::snapshot_to_live_index(snapshot, &root));
    persist::background_verify(
        Arc::clone(&restored),
        root.clone(),
        mtimes,
        project_source_authority(&root).active_observer(),
    )
    .await;
    let cold = file_set(&LiveIndex::load(&root).unwrap());
    assert!(!cold.contains(&"payload/old.ts".to_string()));
    assert_eq!(file_set(&restored), cold);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_refreshes_a_file_inside_a_nested_repository_edited_while_down() {
    let (_tmp, root, placement) = nested_repository_fixture();
    assert_restore_refreshes_reincluded_file(&root, &placement).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_refreshes_a_dotignore_reincluded_file_edited_while_down() {
    let (_tmp, root, placement) = dotignore_fixture();
    assert_restore_refreshes_reincluded_file(&root, &placement).await;
}

async fn assert_restore_refreshes_reincluded_file(root: &Path, placement: &StatePlacement) {
    let fresh = LiveIndex::load(root).unwrap();
    assert!(nested_content(&fresh).is_some());
    persist::checkpoint_shared_index(&fresh, root, placement).expect("checkpoint");
    drop(fresh);
    fs::write(root.join(NESTED_GEN), NESTED_EDIT).unwrap();
    let snapshot = persist::load_snapshot(root, placement).expect("snapshot restores");
    let mtimes = snapshot
        .files
        .iter()
        .map(|(path, file)| (path.clone(), file.mtime_secs))
        .collect();
    let restored = SharedIndexHandle::shared(persist::snapshot_to_live_index(snapshot, root));
    persist::background_verify(
        Arc::clone(&restored),
        root.to_path_buf(),
        mtimes,
        project_source_authority(root).active_observer(),
    )
    .await;
    assert_eq!(
        nested_content(&restored).as_deref(),
        Some(NESTED_EDIT.as_bytes()),
        "the restored index must hold the edited file"
    );
}
