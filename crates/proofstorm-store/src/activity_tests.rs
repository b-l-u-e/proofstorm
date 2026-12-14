use super::*;
use proofstorm_core::{CellSpec, PublishedRevision};
use serde_json::json;
fn seed(store: &Store) {
    store
        .put_workspace(&Workspace {
            id: "workspace".into(),
            name: "workspace".into(),
        })
        .unwrap();
    for principal in ["sender", "receiver", "stranger"] {
        store.put_principal(principal).unwrap();
        for capability in [
            Capability::CellOperate,
            Capability::CellClose,
            Capability::ComponentExecLive,
            Capability::ArtifactRead,
            Capability::ActivityRead,
            Capability::ActionCancel,
        ] {
            store.grant("workspace", principal, capability).unwrap();
        }
    }
    let cell: CellSpec = serde_json::from_value(json!({"api_version":proofstorm_core::API_VERSION,"name":"cell","links":[],
            "components":[
                {"id":"wallet-a","kind":"wallet","implementation":"cocod-wallet","config_version":"test","control":"cell","config":{}},
                {"id":"wallet-b","kind":"wallet","implementation":"cdk-cli-wallet","config_version":"test","control":"cell","config":{}},
                {"id":"mint","kind":"mint","implementation":"cdk-mint","config_version":"test","control":"cell","config":{}}
            ]})).unwrap();
    let revision = PublishedRevision {
        workspace_id: "workspace".into(),
        digest: "revision".into(),
        cell,
        lock: proofstorm_core::ResolvedLock {
            api_version: proofstorm_core::API_VERSION.into(),
            digest: "lock".into(),
            entries: vec![],
        },
    };
    let db = store.lock().unwrap();
    db.execute(
        "INSERT INTO revisions VALUES('revision','workspace','draft',1,?1)",
        [serde_json::to_string(&revision).unwrap()],
    )
    .unwrap();
    db.execute("INSERT INTO instances VALUES('workspace','instance','revision','lock','instance-key','cell')",[]).unwrap();
    drop(db);
}

fn submit(store: &Store, actor: &str, id: &str) -> CellOperation {
    try_submit(store, actor, id).unwrap()
}

fn try_submit(store: &Store, actor: &str, id: &str) -> Result<CellOperation, StoreError> {
    store.create_operation(
        "workspace",
        actor,
        "instance",
        id,
        OperationKind::Whisper,
        &json!({"action":{"method":"list"}}),
        id,
        Capability::ComponentExecLive,
    )
}

#[test]
fn whisper_records_are_readable_only_by_the_agent_that_made_them() {
    let store = Store::memory().unwrap();
    seed(&store);
    submit(&store, "sender", "peek");
    // A raw peek's answer carries the value itself.
    store
        .record_operation_result(
            "workspace",
            "peek",
            OperationPhase::Succeeded,
            json!({"whisper": {"name": "tok", "value": "cashuBsecret-canary"}}),
        )
        .unwrap();
    let own = store.operation("workspace", "sender", "peek").unwrap();
    assert!(
        serde_json::to_string(&own)
            .unwrap()
            .contains("secret-canary"),
        "the agent that peeked reads its own answer"
    );
    match store.operation("workspace", "receiver", "peek") {
        Err(StoreError::NotFound { .. }) => {}
        other => panic!("another agent read a whisper record: {other:?}"),
    }
    // Activity still shows that it happened, by whom and when, but not what.
    let activity = |principal: &str| {
        store
            .instance_activity("workspace", principal, "instance", "", 10)
            .unwrap()
            .0
    };
    let seen = activity("receiver");
    assert_eq!(seen.len(), 1);
    assert_eq!(
        (seen[0].principal_id.as_str(), seen[0].kind, seen[0].phase),
        ("sender", OperationKind::Whisper, OperationPhase::Succeeded)
    );
    assert!(
        seen[0].artifact.is_none() && seen[0].request == json!({}),
        "another agent's whisper request and answer are withheld: {:?}",
        seen[0]
    );
    let mine = activity("sender");
    assert!(
        serde_json::to_string(&mine)
            .unwrap()
            .contains("secret-canary")
    );
    assert_eq!(mine[0].request, json!({"action":{"method":"list"}}));
}

#[test]
fn agents_count_each_principal_in_one_cell_and_page_by_principal() {
    let store = Store::memory().unwrap();
    seed(&store);
    submit(&store, "sender", "one");
    submit(&store, "receiver", "two");
    submit(&store, "sender", "three");
    let (first, next) = store
        .agents("workspace", "stranger", "instance", "", 1)
        .unwrap();
    assert_eq!(
        (first[0].principal_id.as_str(), first[0].action_count),
        ("receiver", 1)
    );
    assert_eq!(next.as_deref(), Some("receiver"));
    let (rest, done) = store
        .agents("workspace", "stranger", "instance", "receiver", 1)
        .unwrap();
    assert_eq!(
        (rest[0].principal_id.as_str(), rest[0].action_count),
        ("sender", 2)
    );
    assert!(rest[0].first_action_at_unix <= rest[0].last_action_at_unix);
    assert!(done.is_none());
    store.replace_grants("workspace", "stranger", []).unwrap();
    assert!(
        store
            .agents("workspace", "stranger", "instance", "", 1)
            .is_err()
    );
}

#[test]
fn an_action_is_refused_without_permission_and_a_retry_returns_the_first_record() {
    let store = Store::memory().unwrap();
    seed(&store);
    store.replace_grants("workspace", "stranger", []).unwrap();
    assert!(try_submit(&store, "stranger", "denied").is_err());
    let first = submit(&store, "sender", "once");
    assert_eq!(submit(&store, "sender", "once"), first);
    let second = submit(&store, "receiver", "twice");
    assert_eq!(second.sequence, first.sequence + 1);
}

#[test]
fn a_store_from_an_earlier_release_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("earlier.db");
    // A missing store is fine, and checking never creates one.
    assert!(!Store::check(&path).unwrap());
    assert!(!path.exists());
    drop(Store::open(&path).unwrap());
    assert!(Store::check(&path).unwrap());
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute("ALTER TABLE actions ADD COLUMN experiment_id TEXT", [])
        .unwrap();
    drop(db);
    let before = std::fs::read(&path).unwrap();
    assert!(matches!(
        Store::check(&path),
        Err(StoreError::EarlierRelease)
    ));
    // The check is read-only: setup and doctor ask it before changing anything.
    assert_eq!(std::fs::read(&path).unwrap(), before);
    match Store::open(&path) {
        Err(StoreError::EarlierRelease) => {}
        Err(other) => panic!("expected the earlier-release refusal, got {other}"),
        Ok(_) => panic!("expected the earlier-release refusal, got a store"),
    }
}

#[test]
fn closing_and_recreation_preserve_the_cell_incarnation_boundary() {
    let store = Store::memory().unwrap();
    seed(&store);
    let op = submit(&store, "sender", "first-incarnation");
    store
        .begin_instance_close("workspace", "sender", "instance")
        .unwrap();
    assert!(
        try_submit(&store, "receiver", "while-closing")
            .unwrap_err()
            .to_string()
            .contains("closing")
    );
    let instance = store.instance_unchecked("workspace", "instance").unwrap();
    let _guard = store.try_lifecycle_guard().unwrap().unwrap();
    store.purge_cell(&instance).unwrap();
    assert!(store.operation_unchecked("workspace", &op.id).is_err());
    seed(&store);
    store
        .lock()
        .unwrap()
        .execute(
            "UPDATE instances SET instance_key='replacement-key' WHERE id='instance'",
            [],
        )
        .unwrap();
    let replacement = submit(&store, "sender", "replacement");
    assert_eq!(
        replacement.sequence, 1,
        "a new incarnation starts its own sequence"
    );
}

#[test]
fn admission_reads_the_last_sequence_from_an_index() {
    let store = Store::memory().unwrap();
    let plan: String = store
        .lock()
        .unwrap()
        .query_row(
            &format!("EXPLAIN QUERY PLAN {LAST_SEQUENCE}"),
            params!["workspace", "instance"],
            |row| row.get(3),
        )
        .unwrap();
    assert!(
        plan.contains("COVERING INDEX actions_by_instance_sequence"),
        "{plan}"
    );
}

#[test]
fn a_cell_export_stops_before_unfinished_work_and_repeats_byte_for_byte() {
    let store = Store::memory().unwrap();
    seed(&store);
    store
        .grant("workspace", "sender", Capability::CellStatus)
        .unwrap();
    let finish = |id: &str, body: &str| {
        store
            .record_operation_result(
                "workspace",
                id,
                OperationPhase::Succeeded,
                json!({"out": body}),
            )
            .unwrap();
    };
    submit(&store, "sender", "one");
    submit(&store, "receiver", "two");
    submit(&store, "sender", "three");
    finish("one", "first-output");
    finish("three", "third-output");

    // "two" is still pending, so the export stops before it, even though
    // "three" after it has finished.
    let export = store
        .cell_export("workspace", "sender", "instance")
        .unwrap();
    let content = &export.bundle.content;
    assert_eq!(content.through_sequence, 1);
    assert_eq!(
        content
            .activity
            .iter()
            .map(|a| a.id.as_str())
            .collect::<Vec<_>>(),
        ["one"]
    );
    assert_eq!(export.still_running, ["two"]);

    // Admitting more work changes nothing until something finishes.
    submit(&store, "receiver", "four");
    let again = store
        .cell_export("workspace", "sender", "instance")
        .unwrap();
    assert_eq!(again.bundle, export.bundle);
    assert_eq!(again.still_running, ["two", "four"]);

    finish("two", "second-output");
    finish("four", "fourth-output");
    let complete = store
        .cell_export("workspace", "sender", "instance")
        .unwrap();
    let content = &complete.bundle.content;
    assert!(complete.still_running.is_empty());
    assert_eq!(content.through_sequence, 4);
    assert_eq!(
        content
            .activity
            .iter()
            .map(|a| (a.id.as_str(), a.principal_id.as_str()))
            .collect::<Vec<_>>(),
        [
            ("one", "sender"),
            ("two", "receiver"),
            ("three", "sender"),
            ("four", "receiver")
        ]
    );
    assert_eq!(content.artifacts.len(), 4, "every result is in the file");
    assert_eq!(
        content
            .revisions
            .iter()
            .map(|r| r.digest.as_str())
            .collect::<Vec<_>>(),
        ["revision"]
    );
    assert_eq!(content.cell.instance_id, "instance");
    // The operator's view keeps author-only records whole, whoever exports,
    // but never runtime-only fields.
    let encoded = serde_json::to_string(&complete.bundle).unwrap();
    assert!(encoded.contains("second-output") && encoded.contains("\"method\":\"list\""));
    assert!(!encoded.contains("instance-key") && !encoded.contains("resource_name"));
    assert_eq!(
        complete.bundle.digest,
        proofstorm_core::digest_json(&complete.bundle.content)
    );
}

fn record_local(
    store: &Store,
    actor: &str,
    id: &str,
    result: &serde_json::Value,
) -> Result<CellOperation, StoreError> {
    store.record_local_action(
        "workspace",
        actor,
        &LocalAction {
            instance_id: "instance",
            id,
            kind: OperationKind::Whisper,
            capability: Capability::ComponentExecLive,
            request: &json!({"action":{"method":"note"}}),
            result,
        },
    )
}

#[test]
fn a_local_action_is_admitted_in_sequence_already_finished_and_retries_return_the_first_record() {
    let store = Store::memory().unwrap();
    seed(&store);
    store
        .grant("workspace", "sender", Capability::CellStatus)
        .unwrap();
    submit(&store, "sender", "remote");
    let local = record_local(&store, "receiver", "local", &json!({"note": "first"})).unwrap();
    assert_eq!(local.sequence, 2, "next sequence after the pending action");
    assert_eq!(local.phase, OperationPhase::Succeeded);
    assert_eq!(local.principal_id, "receiver");
    assert_eq!(local.revision_digest, "revision");
    assert_eq!(local.completed_at_unix, Some(local.accepted_at_unix));
    assert_eq!(
        local.artifact.as_ref().unwrap().content,
        json!({"note": "first"})
    );
    assert_eq!(
        store.operation_unchecked("workspace", "local").unwrap(),
        local,
        "the stored record matches the returned one"
    );
    assert_eq!(
        store
            .active_operations("workspace", "instance")
            .unwrap()
            .iter()
            .map(|operation| operation.id.as_str())
            .collect::<Vec<_>>(),
        ["remote"],
        "a local action is never in flight"
    );

    // An exact retry returns the first record, even with a newer result.
    assert_eq!(
        record_local(&store, "receiver", "local", &json!({"note": "second"})).unwrap(),
        local
    );
    // The same ID with another request, or from another agent, is a conflict.
    assert!(matches!(
        store.record_local_action(
            "workspace",
            "receiver",
            &LocalAction {
                instance_id: "instance",
                id: "local",
                kind: OperationKind::Whisper,
                capability: Capability::ComponentExecLive,
                request: &json!({"action":{"method":"other"}}),
                result: &json!({}),
            },
        ),
        Err(StoreError::IdempotencyConflict { .. })
    ));
    assert!(matches!(
        record_local(&store, "sender", "local", &json!({})),
        Err(StoreError::Conflict { .. })
    ));

    // It is exported in sequence once the actions before it finish.
    let early = store
        .cell_export("workspace", "sender", "instance")
        .unwrap();
    assert!(early.bundle.content.activity.is_empty());
    assert_eq!(early.still_running, ["remote"]);
    store
        .record_operation_result("workspace", "remote", OperationPhase::Succeeded, json!({}))
        .unwrap();
    let export = store
        .cell_export("workspace", "sender", "instance")
        .unwrap();
    assert_eq!(
        export
            .bundle
            .content
            .activity
            .iter()
            .map(|action| action.id.as_str())
            .collect::<Vec<_>>(),
        ["remote", "local"]
    );
    assert_eq!(
        export.bundle.content.artifacts[1].artifact,
        local.artifact.unwrap()
    );
}

#[test]
fn a_local_action_is_refused_without_permission_over_the_limit_or_in_a_closing_cell() {
    let store = Store::memory().unwrap();
    seed(&store);
    store
        .revoke("workspace", "stranger", Capability::ComponentExecLive)
        .unwrap();
    assert!(matches!(
        record_local(&store, "stranger", "denied", &json!({})),
        Err(StoreError::AccessDenied { .. })
    ));
    let oversized = json!({"body": "x".repeat(MAX_ARTIFACT_BYTES)});
    assert!(matches!(
        record_local(&store, "sender", "oversized", &oversized),
        Err(StoreError::ArtifactTooLarge { .. })
    ));
    assert!(matches!(
        record_local(&store, "sender", "bad id!", &json!({})),
        Err(StoreError::Validation(_))
    ));
    store
        .begin_instance_close("workspace", "sender", "instance")
        .unwrap();
    assert!(record_local(&store, "sender", "late", &json!({})).is_err());
    assert!(matches!(
        store.operation_unchecked("workspace", "late"),
        Err(StoreError::NotFound { .. })
    ));
    assert!(matches!(
        store.operation_unchecked("workspace", "oversized"),
        Err(StoreError::NotFound { .. })
    ));
}
