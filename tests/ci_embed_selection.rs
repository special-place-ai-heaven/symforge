//! The `server-embed-parity` CI job runs the integration tests that need the
//! `embed` feature by name. A new test file gated on `embed` must be selected
//! there, or no CI job ever runs it; a selected name must still exist.

use std::fs;
use std::path::Path;

const STEP_PREFIX: &str = "run: cargo test --features embed,__test-internals --test ";

/// The `--test` selectors of the embed integration step in ci.yml.
fn ci_selectors(workflow: &str) -> Vec<String> {
    let lines: Vec<&str> = workflow
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with(STEP_PREFIX))
        .collect();
    assert_eq!(
        lines.len(),
        1,
        "exactly one embed integration step: {lines:?}"
    );
    let command = lines[0]
        .strip_prefix("run: ")
        .unwrap()
        .split(" -- ")
        .next()
        .unwrap();
    let words: Vec<&str> = command.split(' ').collect();
    words
        .windows(2)
        .filter(|pair| pair[0] == "--test")
        .map(|pair| pair[1].trim_matches('\'').to_owned())
        .collect()
}

fn selected(selectors: &[String], stem: &str) -> bool {
    selectors
        .iter()
        .any(|selector| match selector.strip_suffix('*') {
            Some(prefix) => stem.starts_with(prefix),
            None => stem == selector,
        })
}

/// True when a `cfg`/`cfg_attr` attribute (not a comment) names `feature = "embed"`.
fn gated_on_embed(source: &str) -> bool {
    source.lines().any(|line| {
        let line = line.trim_start();
        !line.starts_with("//")
            && (line.contains("cfg(") || line.contains("cfg_attr("))
            && line.contains("feature = \"embed\"")
    })
}

#[test]
fn ci_embed_step_selects_every_embed_gated_integration_test() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    // Pool isolation for one checkout-open test. The 30s join budget is not
    // re-checked here; this fails if that override or profile.default retries
    // leaves the file.
    let nextest =
        fs::read_to_string(root.join(".config/nextest.toml")).expect(".config/nextest.toml");
    let wanted_filter = "binary(codemode_checkout_open_wait) and test(=cancellation_wakes_wait_promptly_and_background_open_is_reused)";
    let mut section = "";
    let mut retries_line = None;
    let mut override_filter = None;
    let mut override_threads = None;
    let mut isolated = false;
    let finish_override =
        |filter: &mut Option<String>, threads: &mut Option<String>, isolated: &mut bool| {
            if filter.as_deref() == Some(wanted_filter)
                && threads.as_deref() == Some("num-test-threads")
            {
                *isolated = true;
            }
            *filter = None;
            *threads = None;
        };
    for line in nextest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            if section == "override" {
                finish_override(&mut override_filter, &mut override_threads, &mut isolated);
            }
            section = match trimmed {
                "[profile.default]" => "profile",
                "[[profile.default.overrides]]" => "override",
                _ => "other",
            };
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if section == "profile" && trimmed.starts_with("retries") {
            assert!(
                retries_line.is_none(),
                "profile.default retries set more than once: {trimmed}"
            );
            retries_line = Some(trimmed.to_string());
        }
        if section == "override" {
            if let Some(value) = trimmed.strip_prefix("filter").map(str::trim) {
                let value = value
                    .strip_prefix('=')
                    .unwrap_or("")
                    .trim()
                    .trim_matches('"');
                override_filter = Some(value.to_string());
            } else if let Some(value) = trimmed.strip_prefix("threads-required").map(str::trim) {
                let value = value
                    .strip_prefix('=')
                    .unwrap_or("")
                    .trim()
                    .trim_matches('"');
                override_threads = Some(value.to_string());
            }
        }
    }
    if section == "override" {
        finish_override(&mut override_filter, &mut override_threads, &mut isolated);
    }
    assert!(
        isolated,
        "missing profile.default override filter = \"{wanted_filter}\" with threads-required = \"num-test-threads\" (retries line was {retries_line:?})"
    );
    assert_eq!(
        retries_line.as_deref(),
        Some("retries = 1"),
        "[profile.default] retries = 1 changed"
    );
    let workflow = fs::read_to_string(root.join(".github/workflows/ci.yml")).unwrap();
    let selectors = ci_selectors(&workflow);
    let mut stems = Vec::new();
    let mut missing = Vec::new();
    for entry in fs::read_dir(root.join("tests")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        if gated_on_embed(&fs::read_to_string(&path).unwrap()) && !selected(&selectors, &stem) {
            missing.push(stem.clone());
        }
        stems.push(stem);
    }
    missing.sort();
    assert!(
        missing.is_empty(),
        "embed-gated integration tests the CI embed step does not select: {missing:?}"
    );
    let stale: Vec<&String> = selectors
        .iter()
        .filter(|selector| {
            !stems
                .iter()
                .any(|stem| selected(&[(*selector).clone()], stem))
        })
        .collect();
    assert!(
        stale.is_empty(),
        "CI embed step selects no test file: {stale:?}"
    );
}
