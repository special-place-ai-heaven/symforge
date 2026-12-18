//! #1057: the index size probe must ask whenever its 4,000-entry inspection
//! limit ends the walk, regardless of where a skipped folder (`.git`) is
//! visited. Below both limits it must not ask.
#![cfg(feature = "server")]

#[path = "support/confirmation_stdio.rs"]
mod confirmation_stdio;
#[path = "support/stel_surface_env.rs"]
mod stel_surface_env;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::json;
use symforge::live_index::LiveIndex;
use symforge::protocol::SymForgeServer;
use symforge::watcher::WatcherInfo;
use tempfile::TempDir;

use confirmation_stdio::{
    Mode, StdioClient, form_capabilities, input_required_parts, is_error, result_text,
};

/// Build a fixture with exactly `inspectable_entries` non-root entries other
/// than the skipped `.git` directory: two directories (one wrapper for `.git`
/// and one bulk directory holding empty folders and one source file).
///
/// Names and creation order make the skipped `.git` visit deterministic on
/// both Windows (sorted directory names) and Linux (creation order):
/// - skipped first: root `a_git/` (containing `.git`) then `b_bulk/`
/// - skipped last:  root `a_bulk/` then `z_git/` (containing `.git`)
fn probe_fixture(inspectable_entries: usize, skipped_last: bool) -> (TempDir, PathBuf) {
    assert!(inspectable_entries >= 3);
    let tmp = TempDir::new().expect("temp probe fixture");
    let root = tmp.path().to_path_buf();
    let (bulk, git_parent) = if skipped_last {
        (root.join("a_bulk"), root.join("z_git"))
    } else {
        (root.join("b_bulk"), root.join("a_git"))
    };
    if skipped_last {
        std::fs::create_dir_all(&bulk).expect("create bulk directory");
        std::fs::create_dir_all(git_parent.join(".git")).expect("create skipped .git directory");
    } else {
        std::fs::create_dir_all(git_parent.join(".git")).expect("create skipped .git directory");
        std::fs::create_dir_all(&bulk).expect("create bulk directory");
    }
    std::fs::write(bulk.join("marker.rs"), "pub fn probe_marker() {}\n")
        .expect("write marker file");
    // 2 wrapper/bulk directories + 1 marker file + folder children = total.
    let child_dirs = inspectable_entries - 3;
    for index in 0..child_dirs {
        std::fs::create_dir(bulk.join(format!("entry_{index:05}"))).expect("create fixture folder");
    }
    (tmp, root)
}

fn standalone_server(root: Option<PathBuf>) -> SymForgeServer {
    SymForgeServer::new(
        LiveIndex::empty(),
        "probe-limit-test".to_owned(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        root,
        None,
    )
    .with_stdio_transport_lane()
}

async fn ask_modern(root: &Path) -> (Option<(String, String)>, serde_json::Value, StdioClient) {
    let server = standalone_server(None);
    let mut client =
        StdioClient::connect(server, Mode::Modern, form_capabilities(), "decline", None).await;
    let result = client
        .call_tool(
            "index_folder",
            json!({"path": root.display().to_string()}),
            None,
        )
        .await;
    let prompt = input_required_parts(&result);
    (prompt, result, client)
}

#[tokio::test]
async fn index_size_probe_asks_at_limit_for_skipped_git_first_and_last_and_not_below() {
    let _serialize = stel_surface_env::COMPACT_ENV_LOCK.lock().await;
    let _surface = stel_surface_env::set_symforge_surface("full");
    let _tools = stel_surface_env::EnvVarGuard::unset("SYMFORGE_TOOLS");
    let _output = stel_surface_env::EnvVarGuard::unset("SYMFORGE_CODE_OUTPUT");
    let mut failures = Vec::new();

    // At the 4,000-entry inspection limit and one over it: a skipped `.git`
    // visited before the limit and one positioned after the walk order must
    // both ask for confirmation. On 13.1.7 the skipped-last cases return no
    // question because the root consumed a `take` slot without incrementing
    // the probe count.
    for entries in [4_000usize, 4_001usize] {
        for skipped_last in [false, true] {
            let label = format!(
                "{entries} entries, .git {}",
                if skipped_last { "last" } else { "first" }
            );

            if entries == 4_001 && skipped_last {
                // Exercise the same regression fixture on the legacy live-prompt
                // path too, with its own clean fixture so the two protocol runs
                // cannot observe each other's project state.
                let (_legacy_tmp, legacy_root) = probe_fixture(entries, skipped_last);
                let server = standalone_server(None);
                let mut client = StdioClient::connect(
                    server,
                    Mode::Legacy,
                    form_capabilities(),
                    "decline",
                    None,
                )
                .await;
                let result = client
                    .call_tool(
                        "index_folder",
                        json!({"path": legacy_root.display().to_string()}),
                        None,
                    )
                    .await;
                let prompts = client.legacy_prompt_messages();
                if prompts.len() != 1 {
                    failures.push(format!(
                        "legacy {label}: expected one inspection-limit prompt, got {prompts:?}, result={}",
                        result_text(&result)
                    ));
                } else {
                    if !prompts[0].to_ascii_lowercase().contains("inspection limit") {
                        failures.push(format!(
                            "legacy {label}: prompt must give the inspection-limit reason: {:?}",
                            prompts[0]
                        ));
                    }
                    if !(is_error(&result)
                        && result_text(&result).contains("Confirmation was declined"))
                    {
                        failures.push(format!(
                            "legacy {label}: decline must refuse without indexing: {}",
                            result_text(&result)
                        ));
                    }
                    if legacy_root.join(".symforge").exists() {
                        failures.push(format!(
                            "legacy {label}: declined prompt must not create .symforge"
                        ));
                    }
                }
                client.close().await;
            }

            let (_tmp, root) = probe_fixture(entries, skipped_last);
            let (prompt, result, client) = ask_modern(&root).await;
            match prompt {
                Some((_state, message)) => {
                    if !message.to_ascii_lowercase().contains("inspection limit") {
                        failures.push(format!(
                            "modern {label}: prompt must give the inspection-limit reason: {message:?}"
                        ));
                    }
                    if root.join(".symforge").exists() {
                        failures.push(format!(
                            "modern {label}: issued prompt must not index or write project state"
                        ));
                    }
                }
                None => failures.push(format!(
                    "modern {label}: expected input_required inspection-limit prompt, got resultType={} text={}",
                    result["resultType"],
                    result_text(&result)
                )),
            }
            client.close().await;
        }
    }

    // Below the 4,000-entry limit and below the 1,000-file limit: no question
    // in either order, and the folder is added.
    for skipped_last in [false, true] {
        let (_tmp, root) = probe_fixture(3_999, skipped_last);
        let label = format!(
            "below limits, .git {}",
            if skipped_last { "last" } else { "first" }
        );
        let (prompt, result, client) = ask_modern(&root).await;
        if prompt.is_some() {
            failures.push(format!(
                "{label}: expected no confirmation question, got {prompt:?}"
            ));
        }
        if is_error(&result) {
            failures.push(format!(
                "{label}: below-limit index must succeed without a question: {}",
                result_text(&result)
            ));
        }
        if result_text(&result)
            .to_ascii_lowercase()
            .contains("inspection limit")
        {
            failures.push(format!(
                "{label}: below-limit result must not mention inspection limit: {}",
                result_text(&result)
            ));
        }
        client.close().await;
    }

    assert!(
        failures.is_empty(),
        "index size probe limit failures ({}):\n{}",
        failures.len(),
        failures.join("\n---\n")
    );
}
