//! team artifact export/import — Program 015 S1a (C-S1A-005).
//!
//! contracts/team-artifact.md (frozen 2026-06-30). Exercises the public
//! `persist::export_artifact` / `persist::load_snapshot` surface end to end,
//! mirroring acceptance criteria A-US2-01..04 (acceptance-matrix.md).

use std::fs;
use std::path::Path;

use symforge::live_index::LiveIndex;
use symforge::live_index::persist;

fn bound_state(
    root: &Path,
) -> (
    symforge::domain::RootBinding,
    symforge::domain::StatePlacement,
) {
    let binding = match symforge::discovery::resolve_root_candidate(
        root,
        symforge::domain::RootCandidateSource::LaunchCwd,
        symforge::domain::RootRequestMode::Automatic,
    ) {
        symforge::domain::RootResolution::Bound(binding) => binding,
        resolution => panic!("fixture root should bind: {resolution:?}"),
    };
    let placement = symforge::discovery::resolve_state_placement(&binding);
    (binding, placement)
}

fn write_fixture(root: &Path) {
    fs::create_dir_all(root.join("src")).expect("mkdir src");
    fs::write(
        root.join("src/lib.rs"),
        b"pub fn core() -> u32 { 1 }\n" as &[u8],
    )
    .expect("write src/lib.rs");
    fs::write(
        root.join("src/a.rs"),
        b"use crate::core;\npub fn call_a() -> u32 { core() }\n" as &[u8],
    )
    .expect("write src/a.rs");
}

#[test]
fn team_artifact_zstd_round_trip_preserves_content_hash() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write_fixture(root);
    let (binding, placement) = bound_state(root);

    let shared = LiveIndex::load(root).expect("load index");
    let before_hashes: Vec<(String, String)> = {
        let index = shared.read();
        index
            .all_files()
            .map(|(path, file)| (path.clone(), file.content_hash.clone()))
            .collect()
    };
    assert!(!before_hashes.is_empty(), "fixture should index some files");

    let report = {
        let index = shared.read();
        persist::export_artifact(
            &index,
            &binding.canonical_root,
            binding.access_mode,
            &placement,
            &symforge::domain::CapabilityStatus::Available,
        )
        .expect("export artifact")
    };
    assert_eq!(report.files, before_hashes.len());

    // A-US2-01: export produces the Best-tier artifact on disk.
    let artifact_path = root.join(".symforge").join(persist::ARTIFACT_FILENAME);
    let metadata_path = root
        .join(".symforge")
        .join(persist::ARTIFACT_METADATA_FILENAME);
    assert!(
        artifact_path.exists(),
        ".symforge/index.bin.zst should exist"
    );
    assert!(
        metadata_path.exists(),
        ".symforge/artifact.json should exist"
    );

    // A-US2-04: .gitattributes carries the merge=ours hint.
    let gitattributes =
        fs::read_to_string(root.join(".gitattributes")).expect("read .gitattributes");
    assert!(
        gitattributes
            .lines()
            .any(|line| line.trim() == "*.zst merge=ours"),
        "expected *.zst merge=ours hint, got: {gitattributes:?}"
    );

    // A-US2-02: cold load with only the .zst present (no index.bin) imports
    // the artifact and every per-file content_hash matches.
    assert!(
        !root.join(".symforge").join("index.bin").exists(),
        "this scenario must have no plain index.bin — only the .zst artifact"
    );
    let imported =
        persist::load_snapshot(root, &placement).expect("load_snapshot should import the artifact");
    assert_eq!(imported.files.len(), before_hashes.len());
    for (path, expected_hash) in &before_hashes {
        let imported_file = imported
            .files
            .get(path)
            .unwrap_or_else(|| panic!("imported snapshot missing {path}"));
        assert_eq!(
            &imported_file.content_hash, expected_hash,
            "content_hash mismatch for {path}"
        );
    }
}

#[test]
fn team_artifact_corrupt_quarantines_without_partial_serve() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write_fixture(root);
    let (binding, placement) = bound_state(root);

    let shared = LiveIndex::load(root).expect("load index");
    {
        let index = shared.read();
        persist::export_artifact(
            &index,
            &binding.canonical_root,
            binding.access_mode,
            &placement,
            &symforge::domain::CapabilityStatus::Available,
        )
        .expect("export artifact");
    }

    // Corrupt the exported artifact in place (simulates a bad transfer/merge).
    let artifact_path = root.join(".symforge").join(persist::ARTIFACT_FILENAME);
    let good = fs::read(&artifact_path).expect("read good artifact");
    fs::write(&artifact_path, &good[..good.len() / 2]).expect("write truncated artifact");

    // A-US2-03: corrupt import falls back to a full rebuild (None), never a
    // partially-loaded index.
    let result = persist::load_snapshot(root, &placement);
    assert!(
        result.is_none(),
        "corrupt artifact must fall back to a full re-index, not partial-serve"
    );
    assert!(
        !artifact_path.exists(),
        "corrupt artifact should be removed from the active path after quarantine"
    );

    let quarantine_dir = root.join(".symforge/quarantine/artifacts");
    let quarantined: Vec<_> = fs::read_dir(&quarantine_dir)
        .expect("quarantine dir should exist")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("zst"))
        .collect();
    assert_eq!(
        quarantined.len(),
        1,
        "corrupt artifact should be quarantined under .symforge/quarantine/artifacts/"
    );
}

#[test]
fn team_artifact_export_names_oversized_files_and_preserves_masked_content() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write_fixture(root);
    for i in 0..12 {
        fs::File::create(root.join(format!("src/large_{i:02}.rs")))
            .expect("create oversized fixture")
            .set_len(4 * 1024 * 1024 + 1)
            .expect("size oversized fixture");
    }
    let canary = "synthetic-canary-data";
    let source = format!(
        "/*\n-----BEGIN {kind} KEY-----\n{canary}\n-----END {kind} KEY-----\n*/\npub fn usable() {{}}\n",
        kind = "PRIVATE"
    );
    fs::write(root.join("src/masked.rs"), &source).expect("write source fixture");
    let env = format!("NAME={canary}\n");
    fs::write(root.join(".env"), &env).expect("write env fixture");
    let (binding, placement) = bound_state(root);

    let shared = LiveIndex::load(root).expect("load index");
    let report = {
        let index = shared.read();
        persist::export_artifact(
            &index,
            &binding.canonical_root,
            binding.access_mode,
            &placement,
            &symforge::domain::CapabilityStatus::Available,
        )
        .expect("export artifact")
    };

    assert_eq!(report.files, 4);
    assert_eq!(report.withheld_files, 12);
    let listed: Vec<&str> = report
        .withheld_listed
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    let expected: Vec<String> = (0..10).map(|i| format!("src/large_{i:02}.rs")).collect();
    assert_eq!(listed, expected);
    assert!(
        report
            .withheld_listed
            .iter()
            .all(|entry| { entry.reason.as_str() == "oversized" && entry.rule_ids.is_empty() })
    );

    let receipt = report.receipt_line();
    for phrase in [
        "Withheld files: 12",
        "src/large_00.rs [oversized]",
        "src/large_09.rs [oversized]",
        "2 more not listed",
    ] {
        assert!(
            receipt.contains(phrase),
            "receipt lacks {phrase:?}: {receipt}"
        );
    }
    assert!(!receipt.contains("src/large_10.rs"), "{receipt}");
    let (_, withheld) = receipt
        .split_once("Withheld files:")
        .unwrap_or_else(|| panic!("receipt names withheld files: {receipt}"));
    assert!(
        !withheld.contains("src/masked.rs")
            && !withheld.contains(".env")
            && !withheld.contains(canary)
            && !withheld
                .as_bytes()
                .windows(2)
                .any(|pair| pair[0] == b':' && pair[1].is_ascii_digit()),
        "{receipt}"
    );

    let metadata_text = fs::read_to_string(
        root.join(".symforge")
            .join(persist::ARTIFACT_METADATA_FILENAME),
    )
    .expect("read artifact metadata");
    let metadata: serde_json::Value =
        serde_json::from_str(&metadata_text).expect("artifact metadata json");
    assert_eq!(metadata["files"], 4);
    assert_eq!(metadata["withheld_files"], 12, "{metadata_text}");
    for leak in [
        "src/large",
        "src/masked",
        ".env",
        "secret.",
        "path.",
        "line",
        canary,
    ] {
        assert!(
            !metadata_text.contains(leak),
            "metadata must carry the count only, found {leak:?}: {metadata_text}"
        );
    }

    let artifact = fs::File::open(&report.path).expect("open exported artifact");
    let raw = zstd::stream::decode_all(artifact).expect("decompress exported artifact");
    assert!(
        !raw.windows(canary.len())
            .any(|bytes| bytes == canary.as_bytes())
    );
    let imported = persist::load_snapshot(root, &placement).expect("import team artifact");
    assert_eq!(imported.files.len(), report.files);
    let mask = "*".repeat(canary.len());
    for (path, expected) in [("src/masked.rs", source), (".env", env)] {
        let content = &imported
            .files
            .get(path)
            .expect("masked file exported")
            .content;
        assert_eq!(content, expected.replace(canary, &mask).as_bytes());
    }
}

#[test]
fn team_artifact_export_reports_zero_withheld_files_plainly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write_fixture(root);
    let (binding, placement) = bound_state(root);
    let shared = LiveIndex::load(root).expect("load index");
    let report = {
        let index = shared.read();
        persist::export_artifact(
            &index,
            &binding.canonical_root,
            binding.access_mode,
            &placement,
            &symforge::domain::CapabilityStatus::Available,
        )
        .expect("export artifact")
    };
    assert_eq!(report.withheld_files, 0);
    assert!(report.withheld_listed.is_empty());
    assert!(
        report.receipt_line().ends_with("Withheld files: 0"),
        "{}",
        report.receipt_line()
    );
}
