use super::*;
use std::fs;

#[test]
fn deployment_refuses_retired_actions_before_replacing_runtime_schemas() {
    let mut resources = json!({"items":[{"metadata":{"name":"old-action"},"spec":{
        "cellName":"cell", "workspaceId":"workspace", "instanceId":"instance",
        "instanceKey":"key",
        "principalId":"actor", "sequence":1, "operationId":"operation",
        "requestDigest":"digest", "capability":"component.exec_live", "acceptedAtUnix":0,
        "action":{"kind":"component_exec_live","parameters":{"component":"chain","script":"true","timeoutSeconds":10}}
    }}]});
    assert!(
        validate_existing_specs::<proofstorm_kube::ProofstormCellActionSpec>(&resources).is_ok()
    );
    for kind in [
        "channel_open",
        "wallet_balance",
        "wallet_initialize",
        "wallet_fund",
        "wallet_round_trip",
        "wallet_quote_claim",
        "wallet_melt_quote_refresh",
        "wallet_invoice",
        "wallet_pay",
        "conservation_oracle",
    ] {
        resources["items"][0]["spec"]["action"] = json!({"kind":kind,"parameters":{}});
        let error =
            validate_existing_specs::<proofstorm_kube::ProofstormCellActionSpec>(&resources)
                .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("old-action") && message.contains("storm setup --recreate"));
        assert!(message.contains(&format!("unknown variant `{kind}`")));
    }
    assert!(
        validate_existing_specs::<proofstorm_kube::ProofstormCellActionSpec>(&json!({"items":[]}))
            .is_ok()
    );
}

#[test]
fn setup_and_doctor_share_one_read_only_store_check() {
    let home = tempfile::tempdir().unwrap();
    let database = home.path().join(crate::installation::DATABASE);
    assert!(!store_readable(home.path()).unwrap());
    assert!(!database.exists(), "checking must not create the store");
    drop(proofstorm_store::Store::open(&database).unwrap());
    assert!(store_readable(home.path()).unwrap());
    // An alpha.18 store: actions still belong to runs and sessions.
    let db = rusqlite::Connection::open(&database).unwrap();
    db.execute("ALTER TABLE actions ADD COLUMN experiment_id TEXT", [])
        .unwrap();
    drop(db);
    let refused = store_readable(home.path()).unwrap_err();
    assert!(
        refused.is::<EarlierCells>(),
        "doctor marks it {EARLIER_RELEASE}"
    );
    let message = format!("{refused:#}");
    assert!(
        message.contains("earlier release")
            && message.contains("setup --recreate")
            && message.contains("deletes all cells"),
        "{message}"
    );
    let report = doctor(home.path());
    let store = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "store")
        .unwrap();
    assert_eq!(store["ok"], false);
    assert_eq!(store["message"], message);
    assert_eq!(report["ok"], false);
}

#[test]
fn deployment_refuses_cells_that_carry_their_spec_inline() {
    // Cells from before revisions moved out of the cell carry `cell` and `lock`.
    let mut resources = json!({"items":[{"metadata":{"name":"old-cell"},"spec":{
        "workspaceId":"workspace", "instanceId":"instance", "instanceKey":"key",
        "revisionDigest":"sha256:revision"
    }}]});
    assert!(validate_existing_specs::<proofstorm_kube::ProofstormCellSpec>(&resources).is_ok());
    resources["items"][0]["spec"]["lock"] = json!({});
    resources["items"][0]["spec"]["cell"] = json!({});
    let message = format!(
        "{:#}",
        validate_existing_specs::<proofstorm_kube::ProofstormCellSpec>(&resources).unwrap_err()
    );
    assert!(message.contains("old-cell") && message.contains("storm setup --recreate"));
}

fn sample_lock() -> proofstorm_core::ResolvedLock {
    let spec = serde_json::from_str::<proofstorm_core::CellSpec>(include_str!(
        "../../../../examples/developer-cell.json"
    ))
    .unwrap();
    let catalog = proofstorm_core::default_catalog();
    let effective = proofstorm_core::resolve_effective_cell(&spec, catalog).unwrap();
    proofstorm_core::resolve_lock(&effective, catalog).unwrap()
}

fn fixture_installation(home: &Path) -> Installation {
    Installation {
        format_version: 1,
        id: "d".repeat(32),
        home: home.into(),
        api_port: 42101,
        registry_port: 42102,
    }
}

#[test]
fn on_demand_selects_only_locked_components_and_probe() {
    let home = tempfile::tempdir().unwrap();
    let installation = fixture_installation(home.path());
    let mut lock = sample_lock();
    lock.entries.push(lock.entries[0].clone());
    let selected = selected_images(&installation, &lock).unwrap();
    assert_eq!(selected.len(), 3);
    assert!(selected.contains(proofstorm_kube::images::PROBE_IMAGE));
    assert!(!selected.contains(proofstorm_kube::images::BUILDKIT_IMAGE));
    assert!(!selected.contains(proofstorm_kube::images::GIT_IMAGE));
    assert!(selected.len() < images().len());
    for entry in &lock.entries {
        assert!(selected.contains(&entry.image));
    }
    assert!(fs::read_dir(home.path()).unwrap().next().is_none());
}

#[test]
fn published_bark_images_are_downloadable_on_demand_and_prefetched() {
    use proofstorm_core::{
        CatalogPlatform, catalog_for_platform, distributed_catalog_for_platform,
    };

    let home = tempfile::tempdir().unwrap();
    let installation = fixture_installation(home.path());
    let cell = serde_json::from_str(include_str!(
        "../../../proofstorm-core/tests/fixtures/bark-topology.json"
    ))
    .unwrap();
    for platform in [CatalogPlatform::LinuxArm64, CatalogPlatform::LinuxAmd64] {
        let runtime = catalog_for_platform(platform);
        let distributed = distributed_catalog_for_platform(platform);
        let admitted = catalog_images(&runtime);
        let prefetch = prefetch_images(&distributed);
        assert!(prefetch.is_subset(&admitted));
        // Deprecated entries remain admitted for saved locks but are never prefetched.
        for entry in &distributed.entries {
            assert!(admitted.contains(&entry.image));
            if entry.support_lifecycle != proofstorm_core::SupportLifecycle::Deprecated {
                assert!(prefetch.contains(&entry.image));
            } else if !distributed.entries.iter().any(|other| {
                other.image == entry.image
                    && other.support_lifecycle != proofstorm_core::SupportLifecycle::Deprecated
            }) {
                assert!(!prefetch.contains(&entry.image));
            }
        }
        for image in &prefetch {
            assert_eq!(
                download_source(image, &runtime, &distributed).unwrap(),
                source(image).unwrap()
            );
        }
        let lock = proofstorm_core::resolve_lock(&cell, &runtime).unwrap();
        let selected = selected_catalog_images(&installation, &lock, &runtime).unwrap();
        for id in ["cdk-bark-processor", "bark-server", "cln-hold"] {
            let image = &runtime
                .entries
                .iter()
                .find(|entry| entry.id == id)
                .unwrap()
                .image;
            assert!(selected.contains(image));
            assert!(prefetch.contains(image));
            assert!(
                download_source(image, &runtime, &distributed)
                    .unwrap()
                    .starts_with(&format!("ghcr.io/osygy/proofstorm/{id}@sha256:"))
            );
        }
    }
    assert!(fs::read_dir(home.path()).unwrap().next().is_none());
}

#[test]
fn undistributed_preview_pins_still_require_explicit_seeding() {
    let distributed = proofstorm_core::distributed_catalog();
    let mut runtime = distributed.clone();
    let image = format!(
        "proofstorm-registry.localhost:5000/bark-server@sha256:{}",
        "a".repeat(64)
    );
    runtime
        .entries
        .iter_mut()
        .find(|entry| entry.id == "bark-server")
        .unwrap()
        .image
        .clone_from(&image);
    let error = download_source(&image, &runtime, distributed)
        .unwrap_err()
        .to_string();
    assert!(error.contains("local preview") && error.contains("seed its exact pinned manifest"));
}

#[test]
fn pinned_custom_runtime_is_admitted_only_for_workspace_components() {
    let home = tempfile::tempdir().unwrap();
    let installation = fixture_installation(home.path());
    let mut lock = sample_lock();
    lock.entries[0].image = format!("ghcr.io/example/workspace@sha256:{}", "a".repeat(64));
    assert!(selected_images(&installation, &lock).is_err());
    lock.entries[0].catalog_id = "workspace".into();
    assert!(
        selected_images(&installation, &lock)
            .unwrap()
            .contains(&lock.entries[0].image)
    );
    lock.entries[0].image = "ghcr.io/example/workspace:latest".into();
    assert!(selected_images(&installation, &lock).is_err());
}

#[tokio::test]
async fn unshipped_or_mutable_images_fail_before_home_or_docker_access() {
    let home = tempfile::tempdir().unwrap();
    let installation = fixture_installation(&home.path().join("must-not-exist"));
    for image in [
        "example.org/untrusted@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "proofstorm-registry.localhost:5000/bitcoin-core:latest",
        "proofstorm-registry.localhost:5000/candidates/unowned@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ] {
        let mut lock = sample_lock();
        lock.entries[0].image = image.into();
        assert!(prepare_images(installation.clone(), lock).await.is_err());
        assert!(!installation.home.exists());
    }
}

#[test]
fn renamed_mint_repositories_preserve_saved_locks_only_for_shipped_digests() {
    let home = tempfile::tempdir().unwrap();
    let installation = fixture_installation(home.path());
    for (current, previous) in [
        ("cdk-mint", "cdk-ldk-mint-management"),
        ("nutshell-mint", "nutshell-mint-management"),
    ] {
        let current_prefix = format!("proofstorm-registry.localhost:5000/{current}@");
        let current_image = images()
            .into_iter()
            .find(|image| image.starts_with(&current_prefix))
            .unwrap();
        let previous_image = current_image.replacen(current, previous, 1);
        let mut lock = sample_lock();
        lock.entries[0].image.clone_from(&previous_image);
        let selected = selected_images(&installation, &lock).unwrap();
        assert!(selected.contains(&previous_image));
        assert!(!images().contains(&previous_image));
        assert_eq!(
            source(&previous_image).unwrap(),
            previous_image.replace(
                "proofstorm-registry.localhost:5000",
                "ghcr.io/osygy/proofstorm"
            )
        );

        lock.entries[0].image = format!(
            "proofstorm-registry.localhost:5000/{previous}@sha256:{}",
            "a".repeat(64)
        );
        assert!(selected_images(&installation, &lock).is_err());
        lock.entries[0].image = previous_image.replace(
            "proofstorm-registry.localhost:5000",
            "another-registry:5000",
        );
        assert!(selected_images(&installation, &lock).is_err());
    }
    assert!(fs::read_dir(home.path()).unwrap().next().is_none());
}

#[test]
fn probe_and_saved_workspace_locks_download_the_mirrored_busybox_pin() {
    let home = tempfile::tempdir().unwrap();
    let installation = fixture_installation(home.path());
    let mut lock = sample_lock();
    let image = proofstorm_kube::images::PROBE_IMAGE;
    lock.entries[0].catalog_id = "workspace".into();
    lock.entries[0].image = image.into();
    let selected = selected_images(&installation, &lock).unwrap();
    assert!(selected.contains(image));
    let public = source(image).unwrap();
    // Third-party pins download from Proofstorm's GHCR mirror, not Docker Hub.
    assert!(public.starts_with(&format!("{}@sha256:", proofstorm_core::UPSTREAM_MIRROR)));
    assert!(
        proofstorm_core::upstream_origin(image)
            .unwrap()
            .starts_with("docker.io/library/busybox@sha256:")
    );
    assert_eq!(
        image.split_once('@').unwrap().1,
        public.split_once('@').unwrap().1
    );
    assert!(fs::read_dir(home.path()).unwrap().next().is_none());
}

#[test]
fn public_sources_preserve_every_shipped_digest() {
    for image in images() {
        let public = source(&image).unwrap();
        assert!(!public.contains("proofstorm-registry.localhost"));
        assert_eq!(
            image.split_once('@').unwrap().1,
            public.split_once('@').unwrap().1
        );
    }
    assert!(source("example.org/image:latest").is_err());
    assert!(source("example.org/image@sha256:bad").is_err());
}

#[test]
fn candidate_images_stay_in_the_owning_registry_for_legacy_and_current_locks() {
    let home = tempfile::tempdir().unwrap();
    let installation = fixture_installation(home.path());
    let mut lock = sample_lock();
    lock.entries[0].source = Some(proofstorm_core::CandidateSource {
        candidate_id: "test".into(),
        pull_request_url: "https://github.com/cashubtc/cdk/pull/1".into(),
        repository: "https://github.com/cashubtc/cdk.git".into(),
        commit_sha: "a".repeat(40),
        provenance: None,
    });
    for registry in [
        "proofstorm-registry.localhost".to_owned(),
        installation.registry_name(),
    ] {
        for path in ["candidates", "proofstorm-candidates"] {
            lock.entries[0].image = format!("{registry}:5000/{path}/cdk@sha256:{}", "b".repeat(64));
            assert!(
                selected_images(&installation, &lock)
                    .unwrap()
                    .contains(&lock.entries[0].image)
            );
        }
    }
    lock.entries[0].image = format!(
        "another-installation:5000/candidates/cdk@sha256:{}",
        "b".repeat(64)
    );
    assert!(selected_images(&installation, &lock).is_err());
    lock.entries[0].image = "proofstorm-registry.localhost:5000/candidates/cdk:latest".into();
    assert!(selected_images(&installation, &lock).is_err());
    assert!(fs::read_dir(home.path()).unwrap().next().is_none());
}

#[test]
fn bootstrap_pins_are_complete_and_immutable() {
    let pins = tools::pins().unwrap();
    assert_eq!(pins.len(), 3);
    assert!(
        pins.iter()
            .all(|pin| pin.url.starts_with("https://") && digest(&pin.sha256))
    );
}

#[test]
fn published_controller_requires_the_compiled_version_and_contract() {
    let mut info = serde_json::json!({"image":format!("ghcr.io/osygy/proofstorm/proofstormd@sha256:{}","a".repeat(64)),"metadata":{"version":env!("CARGO_PKG_VERSION"),"runtime_contract_sha256":crate::release::runtime_contract_sha256()}});
    validate_controller(&info).unwrap();
    info["metadata"]["version"] = serde_json::json!("stale");
    assert!(validate_controller(&info).is_err());
    info["metadata"]["version"] = serde_json::json!(env!("CARGO_PKG_VERSION"));
    info["metadata"]["runtime_contract_sha256"] = serde_json::json!("stale");
    assert!(validate_controller(&info).is_err());
    let embedded = crate::release::controller();
    assert_eq!(controller().is_ok(), validate_controller(&embedded).is_ok());
}

#[test]
fn failed_stage_is_recorded_without_sensitive_error_and_can_be_retried() {
    let home = tempfile::tempdir().unwrap();
    assert!(
        stage(home.path(), "images", || anyhow::bail!(
            "private failure details"
        ))
        .is_err()
    );
    let progress = home.path().join("setup-progress.json");
    let receipt = fs::read_to_string(&progress).unwrap();
    assert!(receipt.contains("failed"));
    assert!(!receipt.contains("private failure details"));
    stage(home.path(), "images", || Ok(())).unwrap();
    assert!(fs::read_to_string(progress).unwrap().contains("complete"));
}

#[test]
fn changed_private_kubeconfig_is_refused_before_any_cluster_call() {
    let home = tempfile::tempdir().unwrap();
    let installation = Installation {
        format_version: 1,
        id: "a".repeat(32),
        home: home.path().canonicalize().unwrap(),
        api_port: 42101,
        registry_port: 42102,
    };
    let config = installation.kubeconfig();
    fs::write(&config, "private fixture").unwrap();
    process::save(
        &home.path().join("runtime-owner.json"),
        &serde_json::to_vec(&json!({
            "installation_id":installation.id,"kubeconfig_sha256":tools::hash(&config).unwrap()
        }))
        .unwrap(),
    )
    .unwrap();
    cluster::verify_kubeconfig(&installation).unwrap();
    fs::write(&config, "foreign context").unwrap();
    assert!(cluster::verify_kubeconfig(&installation).is_err());
    assert!(kube(&installation, &["get", "namespaces"]).is_err());
}

#[test]
fn damaged_helpers_fail_without_adoption_or_download() {
    let home = tempfile::tempdir().unwrap();
    let pin = tools::pins().unwrap().remove(0);
    fs::create_dir(home.path().join("tools")).unwrap();
    let file = tools::path(home.path(), &pin);
    fs::write(&file, "unrelated executable").unwrap();
    assert!(tools::install(home.path(), &pin).is_err());
    assert_eq!(fs::read_to_string(file).unwrap(), "unrelated executable");
}

#[test]
fn state_writes_refuse_symlinks() {
    let home = tempfile::tempdir().unwrap();
    let foreign = home.path().join("foreign");
    fs::write(&foreign, "keep").unwrap();
    let link = home.path().join("setup-progress.json");
    std::os::unix::fs::symlink(&foreign, &link).unwrap();
    assert!(process::save(&link, b"replace").is_err());
    assert_eq!(fs::read_to_string(foreign).unwrap(), "keep");
}

#[test]
fn retry_does_not_regrant_revoked_permissions() {
    let home = tempfile::tempdir().unwrap();
    let installation = Installation {
        format_version: 1,
        id: "b".repeat(32),
        home: home.path().canonicalize().unwrap(),
        api_port: 42103,
        registry_port: 42104,
    };
    initialize_permissions(&installation).unwrap();
    let store = proofstorm_store::Store::open(installation.database()).unwrap();
    let workspace = crate::config::DEFAULT_WORKSPACE;
    store
        .authorize(
            workspace,
            "developer",
            proofstorm_core::Capability::CellCreate,
        )
        .unwrap();
    store
        .revoke(
            workspace,
            "developer",
            proofstorm_core::Capability::CellCreate,
        )
        .unwrap();
    initialize_permissions(&installation).unwrap();
    assert!(
        store
            .authorize(
                workspace,
                "developer",
                proofstorm_core::Capability::CellCreate
            )
            .is_err()
    );
}

#[test]
fn commands_have_a_deadline_and_do_not_print_private_output() {
    let home = tempfile::tempdir().unwrap();
    assert!(process::run(home.path(), Path::new("sh"), &["-c", "exec sleep 2"], 0).is_err());
    let error = process::run(
        home.path(),
        Path::new("sh"),
        &["-c", "echo private-secret >&2; exit 1"],
        2,
    )
    .unwrap_err();
    assert!(!error.to_string().contains("private-secret"));
}
