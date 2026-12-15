//! Installed runtime orchestration. Never selects the contributor context.
mod cluster;
mod controller_state;
pub mod lifecycle;
mod local_controller;
mod process;
mod progress;
mod registry;
pub mod teardown;
mod tools;

use crate::installation::Installation;
use crate::report::Report::{self, Detail, Done, Plan, Step};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn controller() -> Result<Value> {
    let value = crate::release::controller();
    validate_controller(&value)?;
    Ok(value)
}

fn validate_controller(value: &Value) -> Result<()> {
    let image = value["image"].as_str().with_context(|| {
        format!(
            "this build has no published controller for {}; install a matching bundle",
            crate::platform::container_platform().unwrap_or_default()
        )
    })?;
    ensure!(
        image
            .strip_prefix("ghcr.io/osygy/proofstorm/proofstormd@sha256:")
            .is_some_and(digest),
        "controller must be pinned to the confirmed registry"
    );
    ensure!(
        value["metadata"]["runtime_contract_sha256"] == crate::release::runtime_contract_sha256()
            && value["metadata"]["version"] == env!("CARGO_PKG_VERSION"),
        "controller/client compatibility mismatch; install a matching bundle"
    );
    Ok(())
}

fn selected_controller(home: &Path) -> Result<Value> {
    if let Some((_, sha)) = crate::artifacts::controller_source(home)? {
        local_controller::current(&Installation::load(home)?, &sha)
    } else {
        controller()
    }
}

fn controller_metadata(home: &Path, image: &str) -> Result<Value> {
    Ok(serde_json::from_str(&docker(
        home,
        &[
            "run",
            "--rm",
            "--network",
            "none",
            "--read-only",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--memory",
            "128m",
            "--cpus",
            "1",
            image,
            "--release-info",
        ],
        30,
    )?)?)
}

fn images() -> BTreeSet<String> {
    prefetch_images(proofstorm_core::distributed_catalog())
}

/// Images `setup --prefetch-all` downloads: everything a new cell can select.
/// Deprecated entries stay admitted for existing locks and download on demand.
fn prefetch_images(catalog: &proofstorm_core::CatalogResponse) -> BTreeSet<String> {
    let mut images: BTreeSet<_> = catalog
        .entries
        .iter()
        .filter(|entry| entry.support_lifecycle != proofstorm_core::SupportLifecycle::Deprecated)
        .map(|entry| entry.image.clone())
        .collect();
    images.extend(
        proofstorm_kube::images::HELPER_IMAGES
            .iter()
            .map(ToString::to_string),
    );
    images
}

fn catalog_images(catalog: &proofstorm_core::CatalogResponse) -> BTreeSet<String> {
    let mut images: BTreeSet<_> = catalog
        .entries
        .iter()
        .map(|entry| entry.image.clone())
        .collect();
    images.extend(
        proofstorm_kube::images::HELPER_IMAGES
            .iter()
            .map(ToString::to_string),
    );
    images
}

fn source(image: &str) -> Result<String> {
    proofstorm_core::catalog_image_source(image).map_err(anyhow::Error::msg)
}

fn download_source(
    image: &str,
    runtime: &proofstorm_core::CatalogResponse,
    distributed: &proofstorm_core::CatalogResponse,
) -> Result<String> {
    ensure!(
        !runtime.entries.iter().any(|entry| entry.image == image)
            || distributed.entries.iter().any(|entry| entry.image == image),
        "local preview image {image} is missing from this installation's registry; seed its exact pinned manifest before creating the cell"
    );
    source(image)
}

fn tool(home: &Path, name: &str) -> Result<PathBuf> {
    tools::verified(
        home,
        &tools::pins()?
            .into_iter()
            .find(|tool| tool.name == name)
            .context("unknown helper")?,
    )
}

/// Resolve the installation's checksum-verified helper, with no PATH fallback.
pub fn installed_tool(installation: &Installation, name: &str) -> Result<PathBuf> {
    tool(&installation.home, name)
}

/// Passive ownership check used by installation-aware test clients.
pub fn verify_runtime_identity(installation: &Installation) -> Result<()> {
    ensure!(
        !installation.home.join(teardown::RETIRED).exists(),
        "installation runtime is retired"
    );
    cluster::owned(installation)?;
    cluster::verify_kubeconfig(installation)
}

fn docker(home: &Path, args: &[&str], seconds: u64) -> Result<String> {
    process::run(home, Path::new("docker"), args, seconds)
}

fn kube(installation: &Installation, args: &[&str]) -> Result<String> {
    cluster::verify_kubeconfig(installation)?;
    let config = installation.kubeconfig();
    let context = installation.context();
    let mut all = vec![
        "--kubeconfig",
        config.to_str().context("non-UTF-8 home")?,
        "--context",
        &context,
        "--request-timeout=30s",
    ];
    all.extend(args);
    process::run_list(
        &installation.home,
        &tool(&installation.home, "kubectl")?,
        &all,
        150,
    )
}

fn preflight(home: &Path) -> Result<Value> {
    let platform = crate::platform::container_platform()?;
    let info: Value =
        serde_json::from_str(&docker(home, &["info", "--format", "{{json .}}"], 20)?)?;
    ensure!(
        crate::platform::docker_matches(
            crate::platform::target(),
            info["OSType"].as_str().unwrap_or_default(),
            info["Architecture"].as_str().unwrap_or_default()
        ),
        "Docker must run {platform} containers for this installation"
    );
    let buildx = docker(home, &["buildx", "version"], 15)?;
    docker(home, &["buildx", "imagetools", "create", "--help"], 15).and_then(|help| {
        ensure!(
            help.contains("--prefer-index"),
            "Docker buildx lacks digest-preserving copy support"
        );
        Ok(())
    })?;
    let ancestor = home
        .ancestors()
        .find(|path| path.exists())
        .context("no existing installation parent")?;
    let disk = process::run(
        home,
        Path::new("df"),
        &["-Pk", ancestor.to_str().context("non-UTF-8 home")?],
        10,
    )?;
    ensure!(
        info["MemTotal"].as_u64().is_some_and(|n| n > 0),
        "cannot determine Docker memory allocation"
    );
    Ok(
        json!({"docker_memory_bytes":info["MemTotal"],"docker_cpus":info["NCPU"],"buildx":buildx.trim(),"disk":disk.trim(),
        "resource_note":"Observed capacity only; minimum cell requirements have not yet been measured."}),
    )
}

/// What Docker gives the runtime, such as "16 CPUs · 31 GiB memory".
fn capacity_summary(capacity: &Value) -> String {
    #[allow(
        clippy::cast_precision_loss,
        reason = "a rounded GiB figure for display"
    )]
    let gib = capacity["docker_memory_bytes"].as_u64().unwrap_or(0) as f64 / f64::from(1 << 30);
    format!(
        "{} CPUs · {gib:.0} GiB memory",
        capacity["docker_cpus"].as_u64().unwrap_or(0)
    )
}

/// Read-only checks, including before an installation exists. No grants or state writes.
pub fn check_installed_runtime(installation: &Installation) -> Result<()> {
    lifecycle::ensure_available(&installation.home)?;
    let controller = selected_controller(&installation.home)?;
    cluster::owned(installation)?;
    healthy(installation, &controller)
}

/// Refuse a different managed release before opening its shared database.
/// This is a passive version gate; live runtime checks still establish readiness.
pub fn check_deployed_release(installation: &Installation) -> Result<()> {
    let executable = std::env::current_exe()?.canonicalize()?;
    let bundle = executable.parent().and_then(Path::parent);
    // Unpackaged development/manual clients keep their existing configuration
    // rules. Installed clients (including retained older bundles) are gated.
    if bundle
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .is_none_or(|name| name != "versions")
    {
        return Ok(());
    }
    check_deployed_image(installation, &crate::release::describe())
}

fn check_deployed_image(installation: &Installation, info: &Value) -> Result<()> {
    // Development checkouts use their existing source/build coherence checks.
    if installation.home.join("checkout-artifacts.json").exists()
        || info["controller"]["image"].is_null()
    {
        return Ok(());
    }
    let bytes = std::fs::read(installation.home.join("deployment-inputs.json"))
        .context("runtime compatibility is unknown; disconnect old MCP sessions, stop the GUI, and run setup before reconnecting")?;
    let deployed: Value = serde_json::from_slice(&bytes)?;
    ensure!(
        deployed["installation_id"] == installation.id
            && deployed["image"] == info["controller"]["image"],
        "installed client differs from the deployed runtime; disconnect old MCP sessions, stop the GUI, and run setup before reconnecting"
    );
    Ok(())
}

/// Startup consumes a verified artifact snapshot; runtime ownership/health remain live checks.
pub(crate) fn check_verified_runtime(
    verified: &crate::artifacts::Verified,
    progress: &dyn Fn(Report),
) -> Result<()> {
    let installation = &verified.installation;
    lifecycle::ensure_available(&installation.home)?;
    progress(Detail("Checking controller compatibility"));
    let controller = match &verified.controller_sha256 {
        Some(sha) => local_controller::current(installation, sha)?,
        None => controller()?,
    };
    progress(Detail("Checking runtime ownership"));
    cluster::owned(installation)?;
    progress(Detail("Checking controller health"));
    healthy(installation, &controller)
}

/// Cells an earlier release saved, which this release can't read.
#[derive(Debug, thiserror::Error)]
#[error(
    "the saved cells are from an earlier release, and this release can't read them; run {0} setup --recreate, which deletes all cells"
)]
pub struct EarlierCells(&'static str);

/// Doctor's code for [`EarlierCells`]. An update reads it from the next
/// release's doctor, so it never changes; the wording may.
pub const EARLIER_RELEASE: &str = "earlier_release";

/// Whether this release can read the cells saved in `home`, and whether a
/// store exists yet. Setup and doctor share it, and update reads doctor's
/// answer (PS-72, PS-73); it never creates or changes the store.
pub fn store_readable(home: &Path) -> Result<bool> {
    match proofstorm_store::Store::check(home.join(crate::installation::DATABASE)) {
        Err(proofstorm_store::StoreError::EarlierRelease) => {
            Err(EarlierCells(crate::command_name()).into())
        }
        exists => Ok(exists?),
    }
}

/// Read-only checks, including before an installation exists. No grants or state writes.
#[must_use]
pub fn doctor(home: &Path) -> Value {
    let mut checks = Vec::new();
    let mut check = |name: &str, result: Result<Value>| match result {
        Ok(details) => checks.push(json!({"name":name,"ok":true,"details":details})),
        // The chain keeps what happened apart from why, for people; a code
        // is for programs.
        Err(error) => {
            let mut failed = json!({"name":name,"ok":false,"message":format!("{error:#}"),
                "chain":error.chain().map(ToString::to_string).collect::<Vec<_>>()});
            if error.is::<EarlierCells>() {
                failed["code"] = EARLIER_RELEASE.into();
            }
            checks.push(failed);
        }
    };
    check("docker", preflight(home));
    check("controller_compatibility", selected_controller(home));
    check(
        "tools",
        (|| {
            for pin in tools::pins()? {
                tools::verified(home, &pin).with_context(|| {
                    format!(
                        "{} is missing or changed; run {} setup",
                        pin.name,
                        crate::command_name()
                    )
                })?;
            }
            Ok(json!({"checksums_verified":true}))
        })(),
    );
    check(
        "store",
        store_readable(home).map(|exists| json!({"exists":exists})),
    );
    check(
        "runtime",
        (|| {
            let installation = Installation::load(home)?;
            if let Some(stopped) = lifecycle::doctor(&installation)? {
                return Ok(stopped);
            }
            cluster::owned(&installation)?;
            healthy(&installation, &selected_controller(home)?)?;
            Ok(json!({"cluster":installation.cluster_name(),"controller_ready":true}))
        })(),
    );
    json!({"ok":checks.iter().all(|c| c["ok"] == true),"checks":checks,
        "mcp_server":"not checked","harness":"not checked","image_pulls":"not checked by read-only doctor; cell creation verifies selected pulls (setup --prefetch-all verifies the distributable catalog)"})
}

/// Setup is explicit, serialized per home, and reconciles each stage on retry.
pub fn setup(
    home: &Path,
    bundle: &Path,
    allow_development: bool,
    prepare_only: bool,
    prefetch_all: bool,
) -> Result<Value> {
    setup_with_progress(
        home,
        bundle,
        allow_development,
        prepare_only,
        prefetch_all,
        &crate::report::log,
    )
}

/// Setup with caller-owned progress; callbacks never change runtime behavior.
pub fn setup_with_progress(
    home: &Path,
    bundle: &Path,
    allow_development: bool,
    prepare_only: bool,
    prefetch_all: bool,
    progress: &dyn Fn(Report),
) -> Result<Value> {
    ensure!(
        home.is_absolute() && !home.as_os_str().is_empty(),
        "setup requires an absolute --home"
    );
    let allow_development = crate::artifacts::verify(home, bundle, allow_development)?;
    let checkout_source = crate::artifacts::controller_source(home)?;
    let mut controller = if checkout_source.is_some() || prepare_only {
        Value::Null
    } else {
        controller()?
    };
    if checkout_source.is_none() && !prepare_only {
        ensure!(
            allow_development || controller["release_ready"] == true,
            "controller is development-only; local tests require --allow-development"
        );
    }
    // Refuse before any step, so a new controller never lands on cells this
    // release can't read (PS-73).
    store_readable(home)?;
    progress(Plan(&setup_steps(prepare_only, prefetch_all)));
    progress(Step("Docker"));
    progress(Detail("Checking Docker"));
    let capacity = preflight(home)?;
    progress(Done(&capacity_summary(&capacity)));
    let installation = Installation::initialize(home, None, None)?;
    let home = &installation.home;
    progress(Detail("Waiting for installation lock"));
    let _guard = Installation::lock(home)?;
    lifecycle::ensure_available(home)?;
    ensure!(
        !home.join(teardown::RETIRED).exists(),
        "this installation is retired; select a new home instead of reusing deleted state"
    );
    let stage = |name, action: &mut dyn FnMut() -> Result<()>| {
        report_stage(name, progress);
        stage(home, name, action)
    };
    stage("tools", &mut || {
        let mut versions = Vec::new();
        for pin in tools::pins()? {
            progress(Detail(&format!("Checking {}", pin.name)));
            tools::install(home, &pin)?;
            versions.push(format!("{} {}", pin.name, pin.version));
        }
        progress(Done(&versions.join(" · ")));
        Ok(())
    })?;
    if prepare_only {
        return Ok(
            json!({"prepared":true,"runtime_started":false,"home":home,"capacity":capacity}),
        );
    }
    stage("cluster", &mut || cluster::create(&installation, progress))?;
    stage("controller", &mut || {
        if let Some((source, sha)) = &checkout_source {
            controller = local_controller::prepare(&installation, source, sha, progress)?;
        } else {
            let image = controller["image"]
                .as_str()
                .context("controller image missing")?;
            progress(Detail("Downloading controller image"));
            docker(
                home,
                &[
                    "pull",
                    "--platform",
                    &crate::platform::container_platform()?,
                    image,
                ],
                300,
            )?;
            progress(Detail("Verifying controller image"));
            ensure!(
                controller_metadata(home, image)? == controller["metadata"],
                "downloaded controller metadata mismatch"
            );
            progress(Done("image verified"));
        }
        Ok(())
    })?;
    if prefetch_all {
        stage("images", &mut || {
            mirror_with_progress(&installation, images(), progress)
        })?;
    }
    stage("deployment", &mut || {
        deploy(&installation, bundle, &controller, progress)
    })?;
    stage("health", &mut || healthy(&installation, &controller))?;
    progress(Done("controller ready"));
    stage("permissions", &mut || initialize_permissions(&installation))?;
    Ok(
        json!({"ready":true,"home":home,"cluster":installation.cluster_name(),"capacity":capacity,
        "permissions_initialized":true,"image_policy":if prefetch_all {"prefetch_all"} else {"on_demand"},
        "next":format!("Open the GUI: {} gui", crate::command_name())}),
    )
}

/// The steps setup reports, in order.
fn setup_steps(prepare_only: bool, prefetch_all: bool) -> Vec<&'static str> {
    let mut steps = vec!["Docker", "Tools"];
    if !prepare_only {
        steps.extend(["Local runtime", "Controller"]);
        if prefetch_all {
            steps.push("Catalog images");
        }
        steps.extend(["Configuration", "Health check"]);
    }
    steps
}

/// Each setup stage is a step, except permissions, the end of the health check.
fn report_stage(name: &str, progress: &dyn Fn(Report)) {
    let (step, detail) = match name {
        "tools" => (Some("Tools"), "Preparing tools"),
        "cluster" => (Some("Local runtime"), "Preparing local runtime"),
        "controller" => (Some("Controller"), "Preparing controller"),
        "images" => (Some("Catalog images"), "Downloading catalog images"),
        "deployment" => (Some("Configuration"), "Applying runtime configuration"),
        "health" => (Some("Health check"), "Checking runtime health"),
        _ => (None, "Checking permissions"),
    };
    if let Some(step) = step {
        progress(Step(step));
    }
    progress(Detail(detail));
}

fn initialize_permissions(installation: &Installation) -> Result<()> {
    let database = installation.database();
    if let Ok(metadata) = std::fs::symlink_metadata(&database) {
        ensure!(
            metadata.is_file(),
            "refusing linked or foreign database path"
        );
        return Ok(()); // Never replace or silently regrant an existing principal.
    }
    let file = tempfile::NamedTempFile::new_in(&installation.home)?;
    {
        let store = proofstorm_store::Store::open(file.path())?;
        crate::developer::configure(&store, crate::config::DEFAULT_WORKSPACE, "developer")?;
    } // Last SQLite connection closes/checkpoints before activating the file.
    file.persist_noclobber(database)?;
    Ok(())
}

fn stage(home: &Path, name: &str, action: impl FnOnce() -> Result<()>) -> Result<()> {
    let path = home.join("setup-progress.json");
    process::save(
        &path,
        &serde_json::to_vec(&json!({"stage":name,"status":"running"}))?,
    )?;
    let result = action();
    process::save(
        &path,
        &serde_json::to_vec(
            &json!({"stage":name,"status":if result.is_ok() {"complete"} else {"failed"}}),
        )?,
    )?;
    result.with_context(|| format!("setup stage {name} failed; rerun the same setup command to retry (no resources were deleted)"))
}

/// Prefetch only a declared cell's pinned images into an owned runtime, without
/// publishing the cell or changing application state. Benchmark setup uses this
/// before starting its timer; ordinary reads never start downloads.
///
/// # Errors
/// Returns an error for invalid cells, changed ownership, or failed image checks.
pub fn prefetch_cell_images(
    installation: &Installation,
    cell: &proofstorm_core::CellSpec,
) -> Result<BTreeSet<String>> {
    let lock = proofstorm_core::resolve_lock(cell, proofstorm_core::default_catalog())
        .map_err(anyhow::Error::msg)?;
    let selected = selected_images(installation, &lock)?;
    let _guard = Installation::lock(&installation.home)?;
    ensure!(
        Installation::load(&installation.home)? == *installation,
        "installation identity changed"
    );
    lifecycle::ensure_available(&installation.home)?;
    mirror_with_progress(installation, selected.clone(), &crate::report::log)?;
    Ok(selected)
}

/// Only explicit, authorized cell mutations call this. Reads never start downloads.
/// How long preparing an edit's images waits for another installation operation.
/// Concurrent cells queue behind one another's image pulls, which take minutes on
/// a fresh runtime; the later pull then finds its images present (PS-50).
const IMAGE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_mins(20);

pub(crate) async fn prepare_images(
    installation: Installation,
    lock: proofstorm_core::ResolvedLock,
) -> Result<()> {
    let selected = selected_images(&installation, &lock)?;
    tokio::task::spawn_blocking(move || {
        // Another agent's image mirror or a prefetch often holds the lock
        // briefly; an accepted edit waits for it rather than stalling.
        let _guard = Installation::lock_within(&installation.home, IMAGE_LOCK_WAIT)?;
        ensure!(
            Installation::load(&installation.home)? == installation,
            "installation identity changed"
        );
        mirror(&installation, selected)
    })
    .await?
}

fn selected_images(
    installation: &Installation,
    lock: &proofstorm_core::ResolvedLock,
) -> Result<BTreeSet<String>> {
    selected_catalog_images(installation, lock, proofstorm_core::default_catalog())
}

fn selected_catalog_images(
    installation: &Installation,
    lock: &proofstorm_core::ResolvedLock,
    catalog: &proofstorm_core::CatalogResponse,
) -> Result<BTreeSet<String>> {
    // Runtime admission also includes local previews. Their manifests must already
    // be seeded in this installation; mirroring never invents a public source.
    let shipped = catalog_images(catalog);
    let candidate_prefixes = [
        "proofstorm-registry.localhost:5000/candidates/".to_owned(),
        format!("{}:5000/candidates/", installation.registry_name()),
        "proofstorm-registry.localhost:5000/proofstorm-candidates/".to_owned(),
        format!(
            "{}:5000/proofstorm-candidates/",
            installation.registry_name()
        ),
    ];
    let mut selected = BTreeSet::from([proofstorm_kube::images::PROBE_IMAGE.to_owned()]);
    for entry in &lock.entries {
        // A stored lock may also select a candidate built into this private registry.
        // Never attempt to fetch candidate names from the public publisher namespace.
        ensure!(
            is_shipped_image(&entry.image, &shipped)
                || (entry.catalog_id == "workspace"
                    && proofstorm_core::workspace::is_runtime_image(&entry.image))
                || (entry.source.is_some()
                    && candidate_prefixes
                        .iter()
                        .any(|p| entry.image.starts_with(p))),
            "cell image is neither shipped, a pinned workspace runtime nor an installation-local candidate"
        );
        source(&entry.image)?; // Require an immutable digest for every image.
        selected.insert(entry.image.clone());
    }
    Ok(selected)
}

fn is_shipped_image(image: &str, shipped: &BTreeSet<String>) -> bool {
    if shipped.contains(image) {
        return true;
    }
    // Saved locks retain the repository name used when they were published.
    // Accept a renamed repository only when its exact digest is still shipped.
    let Some((repository, digest)) = image.split_once('@') else {
        return false;
    };
    let current = match repository {
        "proofstorm-registry.localhost:5000/cdk-ldk-mint-management" => "cdk-mint",
        "proofstorm-registry.localhost:5000/nutshell-mint-management" => "nutshell-mint",
        _ => return false,
    };
    shipped.contains(&format!(
        "proofstorm-registry.localhost:5000/{current}@{digest}"
    ))
}

fn mirror(installation: &Installation, selected: BTreeSet<String>) -> Result<()> {
    mirror_with_progress(installation, selected, &|_| {})
}

fn mirror_with_progress(
    installation: &Installation,
    selected: BTreeSet<String>,
    progress: &dyn Fn(Report),
) -> Result<()> {
    cluster::owned(installation)?;
    cluster::verify_kubeconfig(installation)?;
    // Catalog sources are public and the owned loopback registry is anonymous.
    // Never consult the user's credential helper for either end of the copy.
    let registry = registry::Registry::new(installation)?;
    let total = selected.len();
    for (index, image) in selected.into_iter().enumerate() {
        progress(Detail(&format!(
            "Checking catalog image {} of {total}",
            index + 1
        )));
        if let Some(local) = image
            .strip_prefix("proofstorm-registry.localhost:5000/")
            .filter(|local| {
                !local.starts_with("candidates/") && !local.starts_with("proofstorm-candidates/")
            })
        {
            let (repository, sha) = local
                .split_once("@sha256:")
                .context("unpinned catalog image")?;
            let destination = format!("{}/{repository}@sha256:{sha}", installation.host_registry());
            if registry
                .run(
                    &installation.home,
                    &["buildx", "imagetools", "inspect", &destination],
                    30,
                )
                .is_err()
            {
                let tag = format!(
                    "{}/{repository}:catalog-{sha}",
                    installation.host_registry()
                );
                let source = download_source(
                    &image,
                    proofstorm_core::default_catalog(),
                    proofstorm_core::distributed_catalog(),
                )?;
                registry
                    .image_preparation(
                        &installation.home,
                        &[
                            "buildx",
                            "imagetools",
                            "create",
                            "--prefer-index=false",
                            "--tag",
                            &tag,
                            &source,
                        ],
                        900,
                    )
                    .with_context(|| {
                        format!("could not copy {source} into the runtime registry")
                    })?;
            }
            let manifest: Value = serde_json::from_str(&registry.image_preparation(
                &installation.home,
                &[
                    "buildx",
                    "imagetools",
                    "inspect",
                    &destination,
                    "--format",
                    "{{json .Manifest}}",
                ],
                30,
            )?)?;
            ensure!(
                manifest["digest"] == format!("sha256:{sha}"),
                "mirror changed the catalog digest"
            );
        }
        for node in cluster::nodes(installation)? {
            cluster::owned(installation)?;
            registry
                .image_preparation(
                    &installation.home,
                    &["exec", &node, "crictl", "--timeout=120s", "pull", &image],
                    150,
                )
                .with_context(|| format!("could not pull {image} onto {node}"))?;
        }
    }
    Ok(())
}

fn deploy(
    installation: &Installation,
    bundle: &Path,
    controller: &Value,
    progress: &dyn Fn(Report),
) -> Result<()> {
    progress(Detail("Checking existing runtime configuration"));
    cluster::owned(installation)?;
    // Check existing objects before applying schemas or touching the controller.
    let crds: Value = serde_json::from_str(&kube(installation, &["get", "crds", "-o", "json"])?)?;
    for (resource, validate) in [
        (
            "proofstormcells",
            validate_existing_specs::<proofstorm_kube::ProofstormCellSpec>
                as fn(&Value) -> Result<()>,
        ),
        (
            "proofstormcellactions",
            validate_existing_specs::<proofstorm_kube::ProofstormCellActionSpec>,
        ),
    ] {
        if crds["items"]
            .as_array()
            .context("CRD list missing")?
            .iter()
            .any(|item| item["metadata"]["name"] == format!("{resource}.proofstorm.dev"))
        {
            let existing: Value =
                serde_json::from_str(&kube(installation, &["get", resource, "-A", "-o", "json"])?)?;
            validate(&existing)?;
        }
    }
    progress(Detail("Applying cell resource schemas"));
    kube(
        installation,
        &[
            "apply",
            "--server-side",
            "--field-manager=proofstorm-installed",
            "-f",
            bundle.join("chart/crds").to_str().context("chart path")?,
        ],
    )?;
    let image = controller["image"].as_str().context("controller image")?;
    let (repository, digest) = image.split_once('@').context("controller digest")?;
    let expected = format!("{repository}@{digest}");
    // The user's runtime settings; a change re-runs Helm and restarts the controller once.
    let settings = crate::runtime_settings::load(&installation.home)?;
    let settings_args = crate::runtime_settings::helm_args(&settings);
    let inputs = json!({"installation_id":installation.id, "image":expected,
        "chart_sha256":crate::artifacts::tree_sha256(&bundle.join("chart"))?,
        "settings":settings_args});
    let receipt = installation.home.join("deployment-inputs.json");
    let same_inputs = std::fs::symlink_metadata(&receipt).is_ok_and(|meta| meta.is_file())
        && std::fs::read(&receipt)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .as_ref()
            == Some(&inputs);
    // Skip Helm entirely on a healthy, identical deployment: no restarts/revisions.
    if same_inputs && healthy(installation, controller).is_ok() {
        progress(Done("controller reused"));
        return Ok(());
    }
    progress(Detail("Deploying the controller"));
    let chart = bundle.join("chart");
    let kubeconfig = installation.kubeconfig();
    let context = installation.context();
    let repository = format!("image.repository={repository}");
    let digest = format!("image.digest={digest}");
    let mut args = vec![
        "upgrade",
        "--install",
        "proofstorm",
        chart.to_str().context("chart path")?,
        "--kubeconfig",
        kubeconfig.to_str().context("kubeconfig path")?,
        "--kube-context",
        &context,
        "--namespace",
        "proofstorm-system",
        "--create-namespace",
        "--skip-crds",
        "--set-string",
        &repository,
        "--set-string",
        &digest,
    ];
    args.extend(settings_args.iter().map(String::as_str));
    // No --wait: Helm's wait is a fixed deadline with a rollback (PS-68). Apply,
    // then follow the controller's progress ourselves.
    process::controller_deploy(
        &installation.home,
        &tool(&installation.home, "helm")?,
        &args,
    )?;
    ensure!(!expected.is_empty(), "missing deployment image");
    wait_for_controller(installation, controller, progress)?;
    healthy(installation, controller)?;
    process::save(&receipt, &serde_json::to_vec(&inputs)?)?;
    progress(Done("controller deployed"));
    Ok(())
}

fn validate_existing_specs<T: serde::de::DeserializeOwned>(resources: &Value) -> Result<()> {
    for resource in resources["items"]
        .as_array()
        .context("resource list missing")?
    {
        serde_json::from_value::<T>(resource["spec"].clone()).with_context(|| {
            format!(
                "existing runtime resource {} is from an earlier release and can't be migrated, so setup changed nothing. Run storm setup --recreate to replace the runtime, which deletes all cells",
                resource["metadata"]["name"]
            )
        })?;
    }
    Ok(())
}

fn healthy(installation: &Installation, controller: &Value) -> Result<()> {
    let state = controller_state::controller_state(installation, controller)?;
    if let Some(definite) = state.definite {
        bail!(definite);
    }
    ensure!(
        state.ready,
        "controller is not ready ({}); inspect the isolated runtime or retry setup",
        state.detail
    );
    Ok(())
}

/// How long setup waits for the controller with nothing moving (PS-69).
const SETUP_STALL: std::time::Duration = std::time::Duration::from_mins(5);

/// Wait for the controller Helm just applied, by progress (PS-69): fail at once
/// on a definite error, keep waiting while it advances, give up after a stall.
/// Helm's own timed wait rolled back a controller whose volume was a second
/// from binding on a slow cluster boot (PS-68).
fn wait_for_controller(
    installation: &Installation,
    controller: &Value,
    progress: &dyn Fn(Report),
) -> Result<()> {
    let mut tracker = progress::Progress::new(SETUP_STALL);
    let mut last = String::from("the controller hasn't been read yet");
    loop {
        let now = std::time::Instant::now();
        match controller_state::controller_state(installation, controller) {
            Ok(state) => {
                if state.ready {
                    return Ok(());
                }
                if let Some(definite) = state.definite {
                    bail!("controller can't start: {definite}");
                }
                tracker.observe(now, state.position);
                if state.detail != last {
                    progress(Detail(&format!("Waiting for controller: {}", state.detail)));
                    last = state.detail;
                }
            }
            // An unreadable API is no progress, not a failure, until the window ends.
            Err(error) => last = format!("the Kubernetes API couldn't be read: {error:#}"),
        }
        ensure!(
            !tracker.stalled(now),
            "controller made no progress for {} s: {last}; retry setup",
            tracker.window().as_secs()
        );
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod update_compatibility_tests {
    use super::*;
    #[test]
    fn deployed_version_gate_is_passive_and_refuses_missing_or_mismatched_evidence() {
        let root = tempfile::tempdir().unwrap();
        let installation = Installation::initialize(root.path(), None, None).unwrap();
        let info = json!({"controller":{"image":"ghcr.io/example/controller@sha256:new"}});
        let sentinel = b"shared state must not be opened";
        std::fs::write(installation.database(), sentinel).unwrap();
        assert!(check_deployed_image(&installation, &info).is_err());
        for image in [
            "ghcr.io/example/controller@sha256:old",
            "ghcr.io/example/controller@sha256:new",
        ] {
            std::fs::write(
                root.path().join("deployment-inputs.json"),
                serde_json::to_vec(&json!({"installation_id":installation.id,"image":image}))
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                check_deployed_image(&installation, &info).is_ok(),
                image.ends_with(":new")
            );
            assert_eq!(std::fs::read(installation.database()).unwrap(), sentinel);
        }
    }
}
