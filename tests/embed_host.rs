#![cfg(feature = "embed")]

use std::fs;
use std::time::{Duration, Instant};

use symforge::embed::ProcessIndexRuntime;
use symforge::embed::parity::host::{
    HostCheckpointOutcome, HostHealth, HostLimits, HostPhase, HostPromptRequest, HostRefusalKind,
    HostRequest, HostResourceContent, HostResourceRequest, HostResponse, HostRights, HostRoom,
    HostRoomConfig, HostRoomGrant, HostRuntimeOwner, OperationControl, OperationStop,
};
use symforge::embed::parity::read::FileContentRequest;
use symforge::embed::parity::{
    QueryLimits, QueryOperationKind, QueryOutput, QueryRefusalKind, QueryRequest,
};

fn fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    git2::Repository::init(root.path()).unwrap();
    fs::create_dir(root.path().join("src")).unwrap();
    fs::write(
        root.path().join("src/lib.rs"),
        b"pub fn answer() -> u32 { 42 }\r\n",
    )
    .unwrap();
    root
}

fn open_room(
    root: &std::path::Path,
    room_id: &str,
    rights: HostRights,
    limits: HostLimits,
) -> HostRoom {
    let grant = HostRoomGrant::new(
        room_id.to_owned(),
        root.to_path_buf(),
        format!("{room_id}-guest-source"),
        rights,
    )
    .unwrap();
    let room = HostRoom::open(
        ProcessIndexRuntime::acquire().unwrap(),
        grant,
        HostRoomConfig {
            room_id: room_id.to_owned(),
            limits,
        },
    )
    .unwrap();
    let control = room.control().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let HostResponse::Status(status) = room.dispatch(&HostRequest::Status, &control).unwrap()
        else {
            unreachable!()
        };
        if status.phase == HostPhase::Current {
            return room;
        }
        assert!(Instant::now() < deadline, "source failed to publish");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn wire_dispatch_is_source_bound_and_refuses_untrusted_lifecycle_requests() {
    let root = fixture();
    let room = open_room(
        root.path(),
        "room-a",
        HostRights::read_only(),
        HostLimits::default(),
    );
    let control = room.control().unwrap();
    let wire = serde_json::to_vec(&HostRequest::Health).unwrap();
    let response = room.dispatch_wire(&wire, &control).unwrap();
    let HostResponse::Health(HostHealth { status, current }) =
        serde_json::from_slice(&response).unwrap()
    else {
        panic!("health response")
    };
    assert_eq!(status.room_id, "room-a");
    let proof = current.expect("current source proof").proof;
    assert_eq!(
        status.source_capture_publication_identity.as_deref(),
        Some(proof.source_capture_publication_identity.as_str())
    );
    assert!(!proof.source_identity_digest.is_empty());
    assert!(!proof.manifest_digest.is_empty());
    assert_eq!(status.engine.engine, "SymForge");
    assert_eq!(
        status.engine.api_version,
        symforge::embed::parity::API_VERSION
    );
    assert!(!status.engine.instance_identity.is_empty());

    let HostResponse::Query(query) = room
        .dispatch(
            &HostRequest::Query {
                request: QueryRequest::File {
                    path: "src/lib.rs".into(),
                    start_line: None,
                    end_line: None,
                },
                limits: QueryLimits {
                    max_results: 10_000,
                    max_bytes: 1_048_576,
                },
            },
            &control,
        )
        .unwrap()
    else {
        panic!("query response")
    };
    assert_eq!(query.semantic_operation, QueryOperationKind::File);
    assert_eq!(
        query.semantic_operation_schema_version,
        symforge::embed::parity::API_VERSION
    );
    assert_eq!(query.source_capture_kind, "IndexCensus");
    assert!(!query.canonical_argument_hash.is_empty());
    assert!(!query.source_capture_canonical_argument_hash.is_empty());
    assert!(!query.provenance.identity.is_empty());
    assert!(!query.provenance.authorities.is_empty());
    assert!(!query.producing_runtime_identity.is_empty());
    assert!(!query.source_capture_runtime_identity.is_empty());
    assert_eq!(
        query.source_capture_publication_identity,
        proof.source_capture_publication_identity
    );
    assert_ne!(
        query.publication_identity,
        proof.source_capture_publication_identity
    );
    assert_eq!(query.publication_generation, proof.publication_generation);
    assert_eq!(query.content_generation, proof.content_generation);
    assert_eq!(
        query.effective_limits.max_results,
        room.limits().max_query_results
    );
    assert_eq!(
        query.effective_limits.max_bytes,
        room.limits().max_query_bytes
    );
    let refusal = room
        .dispatch(
            &HostRequest::Query {
                request: QueryRequest::File {
                    path: "src/missing.rs".into(),
                    start_line: None,
                    end_line: None,
                },
                limits: QueryLimits::default(),
            },
            &control,
        )
        .unwrap_err();
    assert_eq!(
        refusal.query_kind,
        Some(symforge::embed::parity::QueryRefusalKind::NotFound)
    );
    assert_eq!(refusal.semantic_operation, Some(QueryOperationKind::File));
    assert!(!refusal.operation_identity.unwrap().is_empty());
    let HostResponse::Catalog(catalog) = room.dispatch(&HostRequest::Catalog, &control).unwrap()
    else {
        panic!("catalog response")
    };
    assert!(catalog.query_operations.contains(&"File".to_owned()));
    // MCP lists `file-content` under `resources/templates/list`, not
    // `resources/list` (`resource_template_definitions` in
    // src/protocol/resources.rs); the host catalog mirrors that split.
    assert!(
        catalog
            .resource_templates
            .iter()
            .any(|template| template.name == "file-content")
    );
    assert!(
        !catalog
            .resources
            .iter()
            .any(|resource| resource.name == "file-content")
    );
    assert_eq!(catalog.prompts.len(), 8);
    let admin = catalog
        .prompts
        .iter()
        .find(|prompt| prompt.name == "symforge-admin")
        .unwrap();
    assert!(admin.requires_dashboard_observation);
    assert!(!admin.dashboard_observation_available);
    let HostResponse::Resource(resource) = room
        .dispatch(
            &HostRequest::Resource(HostResourceRequest::FileContent {
                path: "src/lib.rs".into(),
                start_line: None,
                end_line: None,
            }),
            &control,
        )
        .unwrap()
    else {
        panic!("file resource")
    };
    assert_eq!(resource.uri, "symforge://file/content");
    assert!(matches!(resource.content, HostResourceContent::Query(_)));
    let HostResponse::Prompt(prompt) = room
        .dispatch(
            &HostRequest::Prompt(HostPromptRequest::Review {
                path: Some("src/lib.rs".into()),
                focus: None,
            }),
            &control,
        )
        .unwrap()
    else {
        panic!("review prompt")
    };
    assert_eq!(prompt.name, "symforge-review");
    assert!(
        prompt
            .messages
            .iter()
            .any(|message| message.resource_uri.as_deref() == Some("symforge://repo/health"))
    );

    let checkpoint = HostRequest::Checkpoint {
        verify_after_write: true,
        export_artifact: false,
    };
    assert_eq!(
        room.dispatch(&checkpoint, &control).unwrap_err().kind,
        HostRefusalKind::Denied
    );
    assert_eq!(
        room.dispatch(&HostRequest::Refresh, &control)
            .unwrap_err()
            .kind,
        HostRefusalKind::Denied
    );
    assert_eq!(
        room.dispatch_wire(
            &vec![b' '; room.limits().max_request_bytes as usize + 1],
            &control
        )
        .unwrap_err()
        .kind,
        HostRefusalKind::RequestTooLarge
    );
    assert_eq!(
        room.dispatch_wire(br#"{"root":"other","request":"Health"}"#, &control)
            .unwrap_err()
            .kind,
        HostRefusalKind::InvalidRequest
    );
    let unknown = serde_json::json!({"Resource": {"FileContent": {
        "path": "src/lib.rs", "start_line": null, "end_line": null,
        "unrecognized_option": true
    }}});
    assert_eq!(
        room.dispatch_wire(&serde_json::to_vec(&unknown).unwrap(), &control)
            .unwrap_err()
            .kind,
        HostRefusalKind::InvalidRequest
    );
}

#[test]
fn escaped_utf8_query_obeys_exact_serialized_frame_cap() {
    let root = fixture();
    let escaped = "\\\"\t🙂".repeat(1_000);
    fs::write(root.path().join("src/escaped.txt"), escaped.as_bytes())
        .expect("write escaped UTF-8 fixture");
    let limits = HostLimits {
        max_response_bytes: 4_096,
        max_query_bytes: 32_768,
        ..HostLimits::default()
    };
    let room = open_room(
        root.path(),
        "room-frame-limit",
        HostRights::read_only(),
        limits,
    );
    let control = room.control().expect("room control");
    let request = HostRequest::Query {
        request: QueryRequest::File {
            path: "src/escaped.txt".into(),
            start_line: None,
            end_line: None,
        },
        limits: QueryLimits {
            max_results: 10,
            max_bytes: 32_768,
        },
    };
    assert!(escaped.len() > 4_096);
    let refusal = room
        .dispatch_wire(
            &serde_json::to_vec(&request).expect("wire request"),
            &control,
        )
        .expect_err("complete escaped response must exceed frame cap");
    assert_eq!(refusal.kind, HostRefusalKind::ResponseTooLarge);
}

#[test]
fn room_session_retrieval_is_isolated_and_reset_expires_handles() {
    let root = fixture();
    let owner = HostRuntimeOwner::new(ProcessIndexRuntime::acquire().unwrap());
    let open = |room_id: &str, scope: &str| {
        HostRoom::open_in_runtime(
            &owner,
            HostRoomGrant::new(
                room_id.to_owned(),
                root.path().to_path_buf(),
                scope.to_owned(),
                HostRights::read_only(),
            )
            .unwrap(),
            HostRoomConfig {
                room_id: room_id.to_owned(),
                limits: HostLimits::default(),
            },
        )
    };
    let room_a = open("room-session-a", "same-admitted-source").unwrap();
    let room_b = open("room-session-b", "same-admitted-source").unwrap();
    assert_eq!(
        open("room-session-foreign-scope", "different-source-scope")
            .err()
            .unwrap()
            .kind,
        HostRefusalKind::Denied
    );
    let control_a = room_a.control().expect("room control");
    let control_b = room_b.control().expect("room control");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let HostResponse::Status(status) =
            room_a.dispatch(&HostRequest::Status, &control_a).unwrap()
        else {
            panic!("status response")
        };
        if status.phase == HostPhase::Current {
            break;
        }
        assert!(Instant::now() < deadline, "shared source failed to publish");
        std::thread::sleep(Duration::from_millis(10));
    }
    let file = HostRequest::Query {
        request: QueryRequest::File {
            path: "src/lib.rs".into(),
            start_line: None,
            end_line: None,
        },
        limits: QueryLimits::default(),
    };
    let HostResponse::Query(first) = room_a.dispatch(&file, &control_a).expect("served query")
    else {
        panic!("query reply");
    };
    let handle = first.retrieval_handle.expect("session retrieval handle");
    let retrieve = HostRequest::Query {
        request: QueryRequest::Retrieve {
            handle: handle.clone(),
            offset: 0,
        },
        limits: QueryLimits::default(),
    };
    let HostResponse::Query(cached) = room_a
        .dispatch(&retrieve, &control_a)
        .expect("same-room retrieve")
    else {
        panic!("retrieve reply");
    };
    assert!(matches!(cached.output, QueryOutput::RetrievedOutput(_)));
    let foreign = room_b
        .dispatch(&retrieve, &control_b)
        .expect_err("other room cannot retrieve");
    assert!(matches!(
        foreign.query_kind,
        Some(QueryRefusalKind::StaleHandle | QueryRefusalKind::ForeignSession)
    ));
    room_a.reset_query_session().expect("trusted host reset");
    let stale = room_a
        .dispatch(&retrieve, &control_a)
        .expect_err("reset must expire old handle");
    assert_eq!(stale.query_kind, Some(QueryRefusalKind::StaleHandle));
    room_a.close(&control_a).unwrap();
    assert_eq!(
        room_a.dispatch(&file, &control_a).unwrap_err().kind,
        HostRefusalKind::SourceUnavailable
    );
    assert!(matches!(
        room_b.dispatch(&file, &control_b).unwrap(),
        HostResponse::Query(_)
    ));
    room_b.close(&control_b).unwrap();
    assert_eq!(owner.shutdown(&control_b).unwrap().closed_sources, 0);
}

#[test]
fn file_with_a_secret_value_is_served_masked() {
    let root = tempfile::tempdir().unwrap();
    git2::Repository::init(root.path()).unwrap();
    let synthetic = ["S3", "cret", "Value", "9xAb"].concat();
    fs::write(
        root.path().join("config.json"),
        format!("{{\n  \"password\": \"{synthetic}\"\n}}\n"),
    )
    .unwrap();
    let room = open_room(
        root.path(),
        "room-withheld",
        HostRights::read_only(),
        HostLimits::default(),
    );
    let served = room
        .dispatch(
            &HostRequest::Query {
                request: QueryRequest::FileContent(FileContentRequest {
                    path: "config.json".into(),
                    ..Default::default()
                }),
                limits: QueryLimits::default(),
            },
            &room.control().unwrap(),
        )
        .expect("a file with a secret value is served masked");
    let served = serde_json::to_string(&served).unwrap();
    assert!(!served.contains(&synthetic), "{served}");
    assert!(served.contains("password"), "{served}");
}

#[test]
fn checkpoint_returns_verified_current_proof_and_close_is_broker_controlled() {
    let root = fixture();
    let room = open_room(
        root.path(),
        "room-checkpoint",
        HostRights {
            query: true,
            refresh: true,
            checkpoint: true,
            export_artifact: false,
            ..HostRights::read_only()
        },
        HostLimits::default(),
    );
    let control = room.control().unwrap();
    let HostResponse::Checkpoint(receipt) = room
        .dispatch(
            &HostRequest::Checkpoint {
                verify_after_write: true,
                export_artifact: false,
            },
            &control,
        )
        .unwrap()
    else {
        panic!("checkpoint response")
    };
    assert_eq!(receipt.outcome, HostCheckpointOutcome::WrittenCurrent);
    assert_eq!(receipt.written_files, 1);
    let proof = receipt.proof.expect("checkpoint source proof");
    let HostResponse::Health(health) = room.dispatch(&HostRequest::Health, &control).unwrap()
    else {
        panic!("health response")
    };
    assert_eq!(
        health
            .current
            .unwrap()
            .proof
            .source_capture_publication_identity,
        proof.source_capture_publication_identity
    );
    assert!(!room.close(&control).unwrap().already_terminal);
    assert!(room.close(&control).unwrap().already_terminal);
    assert_eq!(room.shutdown(&control).unwrap().closed_sources, 0);
}

#[test]
fn checkpoint_reopen_uses_snapshot_restore_before_background_verification() {
    let root = fixture();
    let room = open_room(
        root.path(),
        "warm-first",
        HostRights {
            checkpoint: true,
            ..HostRights::read_only()
        },
        HostLimits::default(),
    );
    let control = room.control().unwrap();
    let HostResponse::Checkpoint(receipt) = room
        .dispatch(
            &HostRequest::Checkpoint {
                verify_after_write: true,
                export_artifact: false,
            },
            &control,
        )
        .unwrap()
    else {
        panic!("checkpoint response");
    };
    assert_eq!(receipt.outcome, HostCheckpointOutcome::WrittenCurrent);
    room.close(&control).unwrap();
    room.shutdown(&control).unwrap();
    drop(room);

    let reopened = open_room(
        root.path(),
        "warm-second",
        HostRights::read_only(),
        HostLimits::default(),
    );
    let HostResponse::Health(health) = reopened
        .dispatch(&HostRequest::Health, &reopened.control().unwrap())
        .unwrap()
    else {
        panic!("health response");
    };
    let current = health.current.expect("reopened current source proof");
    assert_eq!(current.load_source, "snapshot_restore");
    assert_eq!(current.files, 1);
    assert_eq!(current.parsed, 1);
}

#[test]
fn room_grant_and_resource_policy_are_checked_before_open_or_write() {
    let root = fixture();
    let grant = HostRoomGrant::new(
        "room-a".into(),
        root.path().to_path_buf(),
        "guest-source".into(),
        HostRights::read_only(),
    )
    .unwrap();
    let mismatch = HostRoom::open(
        ProcessIndexRuntime::acquire().unwrap(),
        grant,
        HostRoomConfig {
            room_id: "room-b".into(),
            limits: HostLimits::default(),
        },
    );
    assert_eq!(mismatch.err().unwrap().kind, HostRefusalKind::Denied);

    let limits = HostLimits {
        max_indexed_bytes: 1,
        ..HostLimits::default()
    };
    let room = open_room(
        root.path(),
        "room-a",
        HostRights {
            query: true,
            refresh: false,
            checkpoint: true,
            export_artifact: false,
            ..HostRights::read_only()
        },
        limits,
    );
    let control = room.control().unwrap();
    assert_eq!(
        room.dispatch(
            &HostRequest::Checkpoint {
                verify_after_write: true,
                export_artifact: false
            },
            &control,
        )
        .unwrap_err()
        .kind,
        HostRefusalKind::ResourceLimit
    );
}

#[test]
fn cancellation_and_host_deadline_stop_before_dispatch() {
    let root = fixture();
    let room = open_room(
        root.path(),
        "room-cancel",
        HostRights::read_only(),
        HostLimits::default(),
    );
    let cancelled = room.control().unwrap();
    cancelled.cancel();
    assert_eq!(cancelled.check(), Err(OperationStop::Cancelled));
    assert_eq!(
        room.dispatch(&HostRequest::Status, &cancelled)
            .unwrap_err()
            .kind,
        HostRefusalKind::Cancelled
    );

    let expired = OperationControl::new(Duration::from_nanos(1)).unwrap();
    std::thread::sleep(Duration::from_millis(1));
    assert_eq!(
        room.dispatch(&HostRequest::Status, &expired)
            .unwrap_err()
            .kind,
        HostRefusalKind::DeadlineExceeded
    );
}

#[test]
fn shared_runtime_serves_separate_rooms_and_only_owner_can_shutdown() {
    let first_root = fixture();
    let second_root = fixture();
    let owner = HostRuntimeOwner::new(ProcessIndexRuntime::acquire().unwrap());
    let open = |root: &std::path::Path, room_id: &str| {
        HostRoom::open_in_runtime(
            &owner,
            HostRoomGrant::new(
                room_id.to_owned(),
                root.to_path_buf(),
                format!("{room_id}-guest-source"),
                HostRights::read_only(),
            )
            .unwrap(),
            HostRoomConfig {
                room_id: room_id.to_owned(),
                limits: HostLimits::default(),
            },
        )
        .unwrap()
    };
    let first = open(first_root.path(), "first");
    let second = open(second_root.path(), "second");
    assert_eq!(
        first.engine_identity().instance_identity,
        second.engine_identity().instance_identity
    );
    let control = OperationControl::new(Duration::from_secs(20)).unwrap();
    for room in [&first, &second] {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let HostResponse::Status(status) =
                room.dispatch(&HostRequest::Status, &control).unwrap()
            else {
                panic!("status response")
            };
            if status.phase == HostPhase::Current {
                break;
            }
            assert!(Instant::now() < deadline, "source failed to publish");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert_eq!(
        first.shutdown(&control).unwrap_err().kind,
        HostRefusalKind::Denied
    );
    first.close(&control).unwrap();
    let HostResponse::Status(second_status) =
        second.dispatch(&HostRequest::Status, &control).unwrap()
    else {
        panic!("second room status response")
    };
    assert_eq!(second_status.phase, HostPhase::Current);
    assert_eq!(owner.shutdown(&control).unwrap().closed_sources, 1);
    assert_eq!(
        HostRoom::open_in_runtime(
            &owner,
            HostRoomGrant::new(
                "third".into(),
                first_root.path().to_path_buf(),
                "third-guest-source".into(),
                HostRights::read_only(),
            )
            .unwrap(),
            HostRoomConfig {
                room_id: "third".into(),
                limits: HostLimits::default(),
            },
        )
        .err()
        .unwrap()
        .kind,
        HostRefusalKind::Denied
    );
}

/// Fixture for the deferred knowledge bridge restore regression: one Rust
/// source file plus enough Markdown documents (8 sections x 2 links each) that
/// the bridge takes hundreds of milliseconds and reliably publishes after the
/// snapshot-restore host phase turns Current.
fn bridge_fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    git2::Repository::init(root.path()).unwrap();
    fs::create_dir(root.path().join("src")).unwrap();
    fs::write(
        root.path().join("src/lib.rs"),
        b"pub fn answer() -> u32 { 42 }\r\n",
    )
    .unwrap();
    fs::create_dir(root.path().join("docs")).unwrap();
    for doc in 0..200 {
        let mut text = format!("# Doc {doc}\n\n");
        for section in 0..8 {
            text.push_str(&format!("## Section {doc}-{section}\n\n"));
            for link in 0..2 {
                text.push_str(&format!(
                    "See [lib](../src/lib.rs) and `answer` and `src/lib.rs` item {link}.\n"
                ));
            }
            text.push('\n');
        }
        fs::write(root.path().join(format!("docs/doc_{doc:04}.md")), text).unwrap();
    }
    root
}

/// Compatibility shim for the baseline checkout, which predates the new
/// `HostRoom` test-only generation helpers. When those inherent helpers exist
/// on the fixed crate they take precedence over these trait methods; on the
/// baseline the fallback reads the public Health proof and observes the
/// failure when the deferred bridge publication makes the source unavailable.
#[allow(dead_code)]
trait HostRoomPublicationFallback {
    fn publication_generations_for_test(&self) -> Option<(u64, u64, u64)>;
    fn wait_until_knowledge_bridge_published_for_test(
        &self,
        timeout: Duration,
    ) -> Option<(u64, u64, u64)>;
}

impl HostRoomPublicationFallback for HostRoom {
    fn publication_generations_for_test(&self) -> Option<(u64, u64, u64)> {
        let control = self.control().ok()?;
        let Ok(HostResponse::Health(health)) = self.dispatch(&HostRequest::Health, &control) else {
            return None;
        };
        let proof = health.current?.proof;
        Some((proof.publication_generation, proof.content_generation, 0))
    }

    fn wait_until_knowledge_bridge_published_for_test(
        &self,
        timeout: Duration,
    ) -> Option<(u64, u64, u64)> {
        let started = Instant::now();
        let initial = self.publication_generations_for_test()?;
        loop {
            let control = self.control().ok()?;
            let Ok(HostResponse::Health(health)) = self.dispatch(&HostRequest::Health, &control)
            else {
                return None;
            };
            let Some(current) = health.current else {
                panic!(
                    "source became unavailable after deferred knowledge bridge publication: Host Health current is None while phase is {:?}",
                    health.status.phase
                );
            };
            let proof = current.proof;
            let now = (proof.publication_generation, proof.content_generation, 0u64);
            if now.0 > initial.0 || now.1 != initial.1 {
                return Some(now);
            }
            if started.elapsed() >= timeout {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

#[test]
fn reopened_snapshot_stays_current_after_deferred_knowledge_bridge_publishes() {
    let root = bridge_fixture();
    let room = open_room(
        root.path(),
        "warm-first",
        HostRights {
            refresh: true,
            checkpoint: true,
            ..HostRights::read_only()
        },
        HostLimits::default(),
    );
    let control = room.control().unwrap();
    let HostResponse::Checkpoint(receipt) = room
        .dispatch(
            &HostRequest::Checkpoint {
                verify_after_write: true,
                export_artifact: false,
            },
            &control,
        )
        .unwrap()
    else {
        panic!("checkpoint response");
    };
    assert_eq!(receipt.outcome, HostCheckpointOutcome::WrittenCurrent);
    room.close(&control).unwrap();
    room.shutdown(&control).unwrap();
    drop(room);

    let reopened = open_room(
        root.path(),
        "warm-second",
        HostRights {
            refresh: true,
            ..HostRights::read_only()
        },
        HostLimits::default(),
    );
    let control = reopened.control().unwrap();
    let HostResponse::Status(status_before) =
        reopened.dispatch(&HostRequest::Status, &control).unwrap()
    else {
        panic!("status response");
    };
    assert_eq!(status_before.phase, HostPhase::Current);
    assert!(
        status_before.source_capture_publication_identity.is_some(),
        "reopened snapshot must publish a Current identity before the bridge fills"
    );

    let before = reopened
        .publication_generations_for_test()
        .expect("reopened source must expose publication generations");
    let after = reopened
        .wait_until_knowledge_bridge_published_for_test(Duration::from_secs(10))
        .expect("source must remain queryable after deferred knowledge bridge publication");
    assert!(
        after.0 > before.0,
        "deferred knowledge bridge must advance publication generation: before={before:?} after={after:?}"
    );
    assert_eq!(
        after.1, before.1,
        "bridge-only publication must keep the content generation: before={before:?} after={after:?}"
    );
    assert_eq!(
        after.2, before.2,
        "bridge-only publication must keep the project generation: before={before:?} after={after:?}"
    );

    let HostResponse::Health(health) = reopened.dispatch(&HostRequest::Health, &control).unwrap()
    else {
        panic!("health response");
    };
    let current = health
        .current
        .expect("Host Health must keep a Current source proof after the deferred bridge publishes");
    assert_eq!(health.status.phase, HostPhase::Current);
    assert_eq!(
        current.proof.publication_generation, after.0,
        "Health proof must report the published bridge generation"
    );
    assert_eq!(
        current.proof.content_generation, after.1,
        "Health proof must keep the source content generation"
    );
    let HostResponse::Status(status_after) =
        reopened.dispatch(&HostRequest::Status, &control).unwrap()
    else {
        panic!("status response");
    };
    assert_eq!(
        status_after.source_capture_publication_identity.as_deref(),
        Some(current.proof.source_capture_publication_identity.as_str()),
        "Status identity must match the Health proof after the bridge publishes"
    );

    let file_request = HostRequest::Query {
        request: QueryRequest::File {
            path: "src/lib.rs".into(),
            start_line: None,
            end_line: None,
        },
        limits: QueryLimits::default(),
    };
    let HostResponse::Query(file_reply) = reopened.dispatch(&file_request, &control).unwrap()
    else {
        panic!("file query response");
    };
    assert_eq!(file_reply.publication_generation, after.0);
    assert_eq!(file_reply.content_generation, after.1);
    assert_eq!(
        file_reply.source_capture_publication_identity,
        current.proof.source_capture_publication_identity,
        "File query must be served from the post-bridge Current publication"
    );

    // Control: a real content edit is not a bridge-only publication. After an
    // explicit refresh it advances the content generation and serves the new
    // source bytes through the same Host room.
    // The disk poll stays parked, so the refresh is the only reload. Otherwise
    // the poll can publish the edit first and the refresh then takes the source
    // out of Current again, between the Health proof and the reads below.
    let _parked = reopened.hold_observer_for_test();
    let new_source = b"pub fn after_reopen_edit() -> u32 { 99 }\r\n";
    fs::write(root.path().join("src/lib.rs"), new_source).unwrap();
    let HostResponse::Refresh(_) = reopened.dispatch(&HostRequest::Refresh, &control).unwrap()
    else {
        panic!("refresh response");
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    let refreshed_proof = loop {
        let HostResponse::Health(refreshed_health) =
            reopened.dispatch(&HostRequest::Health, &control).unwrap()
        else {
            panic!("health response");
        };
        if let Some(current) = refreshed_health.current
            && current.proof.publication_generation > after.0
            && current.proof.content_generation > after.1
        {
            break current.proof;
        }
        assert!(
            Instant::now() < deadline,
            "real content edit refresh did not publish a new source generation"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_ne!(
        refreshed_proof.source_capture_publication_identity,
        current.proof.source_capture_publication_identity,
        "real content refresh must publish a new source-capture identity"
    );
    let HostResponse::Status(refreshed_status) =
        reopened.dispatch(&HostRequest::Status, &control).unwrap()
    else {
        panic!("status response");
    };
    assert_eq!(
        refreshed_status
            .source_capture_publication_identity
            .as_deref(),
        Some(refreshed_proof.source_capture_publication_identity.as_str())
    );
    let HostResponse::Query(refreshed_reply) = reopened
        .dispatch(
            &HostRequest::Query {
                request: QueryRequest::FileContent(FileContentRequest {
                    path: "src/lib.rs".into(),
                    ..Default::default()
                }),
                limits: QueryLimits::default(),
            },
            &control,
        )
        .unwrap()
    else {
        panic!("file content response");
    };
    assert_eq!(
        refreshed_reply.content_generation, refreshed_proof.content_generation,
        "File content query must serve the refreshed content generation"
    );
    let QueryOutput::FileContent(read) = refreshed_reply.output else {
        panic!("file content output");
    };
    assert!(
        read.rendered.contains("after_reopen_edit"),
        "refreshed read must serve the new source bytes: {:?}",
        read.rendered
    );
    assert!(
        !read.rendered.contains("fn answer"),
        "refreshed read must not serve the old source bytes: {:?}",
        read.rendered
    );
}
