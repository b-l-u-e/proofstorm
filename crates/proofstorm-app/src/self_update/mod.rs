//! Explicit managed file updates. Runtime refresh is a separate user action.
mod download;
mod managed;
mod process;
mod schema;

use crate::report::Report::{self, Detail, Done, Plan, Step};
use anyhow::{Context, Result, ensure};
use download::Download;
use managed::Managed;
use process::Cancellation;
use serde::Serialize;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

#[derive(Debug, Serialize)]
pub struct Fault {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct FollowUp {
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent observations in the public result schema"
)]
pub struct UpdateResult {
    pub schema_version: u32,
    pub status: String,
    pub previous_version: Option<String>,
    pub available_version: Option<String>,
    pub installed_version: Option<String>,
    pub channel: Option<String>,
    pub platform: Option<String>,
    pub installation_prefix: Option<PathBuf>,
    pub selected_release_id: Option<u64>,
    pub activation_changed: bool,
    pub activation_observed: bool,
    pub verification_passed: bool,
    pub runtime_refreshed: bool,
    pub required_actions: Vec<FollowUp>,
    pub error: Option<Fault>,
}
impl Default for UpdateResult {
    fn default() -> Self {
        Self {
            schema_version: 1,
            status: "failed".into(),
            previous_version: None,
            available_version: None,
            installed_version: None,
            channel: None,
            platform: None,
            installation_prefix: None,
            selected_release_id: None,
            activation_changed: false,
            activation_observed: false,
            verification_passed: false,
            runtime_refreshed: false,
            required_actions: vec![],
            error: None,
        }
    }
}
impl UpdateResult {
    #[must_use]
    pub fn success(&self) -> bool {
        self.error.is_none() && self.status != "failed" && self.status != "activated_with_error"
    }
}

pub async fn run(check: bool, home: Option<&Path>, progress: &dyn Fn(Report)) -> UpdateResult {
    let mut result = UpdateResult::default();
    let outcome = async {
        let installation =
            Managed::resolve(&std::env::current_exe()?, &crate::release::describe())?;
        let http = download::Http::new()?;
        let mut cancel = Cancellation::new()?;
        execute(
            &installation,
            &http,
            check,
            home,
            progress,
            &mut cancel,
            &mut result,
        )
        .await
    }
    .await;
    if let Err(error) = outcome
        && result.error.is_none()
    {
        result.error = Some(Fault {
            code: "update_unavailable".into(),
            message: format!("{error:#}"),
        });
    }
    result
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one update transaction retains selection, activation and outcome across failures"
)]
async fn execute(
    installation: &Managed,
    http: &impl Download,
    check: bool,
    home: Option<&Path>,
    progress: &dyn Fn(Report),
    cancel: &mut Cancellation,
    result: &mut UpdateResult,
) -> Result<()> {
    result.previous_version = Some(installation.version.clone());
    result.installed_version = Some(installation.version.clone());
    result.channel = Some(installation.channel.clone());
    result.installation_prefix = Some(installation.prefix.clone());
    result.platform = Some(schema::platform()?.into());
    let mut stage = "release_discovery_failed";
    let work = async {
        progress(Detail("Checking official release"));
        let bytes = http.metadata(cancel).await?;
        stage = "invalid_release_metadata";
        let release: schema::Release = serde_json::from_slice(&bytes)?;
        let platform = release.selected(schema::platform()?, &installation.channel)?;
        result.available_version = Some(release.version.clone());
        result.selected_release_id = Some(release.release_id);
        let ordering = semver::Version::parse(&installation.version)?.cmp_precedence(&semver::Version::parse(&release.version)?);
        let (active_id, active) = installation.active()?;
        result.activation_observed = true;
        result.activation_changed = active_id != installation.id;
        let active_info = managed::json(&active.join("release-info.json"), 2 * 1024 * 1024)?;
        result.installed_version = active_info["version"].as_str().map(str::to_owned);
        let refused = store_refused(installation, home, result.activation_changed).await;
        result.required_actions = follow_ups(installation, home, &active_info, result.activation_changed, refused);
        ensure!(active == installation.bundle, "active installation changed; retry from its current launcher");
        if check {
            result.status = match ordering { std::cmp::Ordering::Less => "update_available", std::cmp::Ordering::Equal => "up_to_date", std::cmp::Ordering::Greater => "installed_newer" }.into();
            return Ok(());
        }
        stage = "installation_verification_failed";
        if !ordering.is_lt() {
            match installation.verify(&active).await {
                Ok(_) => {
                    ensure!(installation.active()?.0 == installation.id, "activation changed during verification; retry");
                    result.verification_passed = true;
                    result.status = if ordering.is_eq() { "up_to_date" } else { "installed_newer" }.into();
                    return Ok(());
                }
                Err(error) if ordering.is_gt() => anyhow::bail!("installed files need repair but the feed is older; use the official installer with --version {} --prefix {}: {error:#}", installation.version, installation.prefix.display()),
                Err(_) => { progress(Detail("Repairing current installation")); }
            }
        }
        stage = "release_download_failed";
        progress(Plan(&["Download", "Checksums", "Install", "Final check"]));
        progress(Step("Download"));
        let scratch = tempfile::tempdir()?;
        // Fetch through one restricted HTTPS client. The existing installer still
        // owns archive verification, extraction and activation.
        for asset in [&release.installer, &platform.archive, &platform.checksum] {
            progress(Detail(if asset.name == "install.sh" { "Downloading verified installer" } else { "Downloading release files" }));
            http.asset(asset, &scratch.path().join(&asset.name), cancel).await?;
        }
        let bytes: u64 = [&release.installer, &platform.archive, &platform.checksum].iter().map(|asset| asset.bytes).sum();
        progress(Done(&format!("{} · {} MB", release.version, bytes.div_ceil(1_000_000))));
        progress(Step("Checksums"));
        progress(Detail("Verifying downloaded release"));
        for asset in [&release.installer, &platform.archive, &platform.checksum] {
            let path = scratch.path().join(&asset.name);
            ensure!(std::fs::metadata(&path)?.len() == asset.bytes && crate::artifacts::hash(&path)? == asset.sha256, "download differs from captured release metadata");
        }
        progress(Done("match the release"));
        stage = "installation_failed";
        progress(Step("Install"));
        progress(Detail("Installing release files"));
        let mut command = Command::new("/bin/sh");
        command.arg(scratch.path().join("install.sh"))
            .arg("--prefix").arg(&installation.prefix)
            .arg("--version").arg(&release.version)
            .arg("--archive").arg(&platform.archive.name)
            .arg("--artifact-dir").arg(scratch.path())
            .arg("--expected-sha256").arg(&platform.archive.sha256)
            .arg("--expected-bytes").arg(platform.archive.bytes.to_string())
            .arg("--expected-current").arg(&installation.id)
            .arg("--report-json");
        result.activation_observed = false;
        result.installed_version = None;
        result.required_actions.clear();
        let installed = process::run(command, Duration::from_secs(300), Some(cancel)).await;
        // Inspect even after interruption or a late installer failure.
        progress(Step("Final check"));
        progress(Detail("Verifying installed release"));
        let pointer = std::fs::read_link(installation.root.join("current"))?;
        result.activation_changed = pointer != PathBuf::from("versions").join(&installation.id);
        let (active_id, active) = installation.active()?;
        result.activation_observed = true;
        result.activation_changed = active_id != installation.id;
        let info = managed::json(&active.join("release-info.json"), 2 * 1024 * 1024)?;
        result.installed_version = info["version"].as_str().map(str::to_owned);
        let refused = store_refused(installation, home, result.activation_changed).await;
        result.required_actions = follow_ups(installation, home, &info, result.activation_changed, refused);
        let verification = installation.verify(&active).await;
        result.verification_passed = verification.is_ok();
        let installed = installed?;
        ensure!(installed.success, "installer {}: {} {}", installed.failure.unwrap_or("failed"), installed.stderr, installed.stdout);
        let receipt: Value = serde_json::from_str(&installed.stdout).context("installer returned an invalid receipt")?;
        ensure!(receipt["installed"] == true && receipt["bundle_id"] == active_id && receipt["version"] == release.version && receipt["prefix"] == serde_json::json!(installation.prefix), "installer receipt differs from selected installation");
        stage = "installation_verification_failed";
        verification?;
        ensure!(info["version"] == release.version && info["target"] == crate::platform::target(), "activated release differs from selected release");
        ensure!(installation.active()?.0 == active_id, "another activation occurred during verification; retry");
        result.status = "updated".into();
        Ok(())
    }.await;
    if let Err(error) = work {
        result.status = if result.activation_changed {
            "activated_with_error"
        } else {
            "failed"
        }
        .into();
        result.error = Some(Fault {
            code: stage.into(),
            message: format!("{error:#}"),
        });
    }
    Ok(())
}

/// Whether the active release can't read the saved cells. Only that release
/// knows its own store format, so it decides (PS-72): this one directly when
/// it is still active, otherwise the new one's doctor. No clear answer, as
/// from a release older than this check, refuses nothing.
async fn store_refused(installation: &Managed, home: Option<&Path>, changed: bool) -> bool {
    let Some(home) = set_up_home(installation, home) else {
        return false;
    };
    let home = home.as_path();
    if !changed {
        return matches!(
            proofstorm_store::Store::check(home.join(crate::installation::DATABASE)),
            Err(proofstorm_store::StoreError::EarlierRelease)
        );
    }
    let doctor = advice_command(installation, home, &["--json", "doctor"]);
    let mut command = Command::new(&doctor[0]);
    command.args(&doctor[1..]);
    // Doctor exits nonzero whenever a check fails; only the report matters.
    let Ok(output) = process::run(command, Duration::from_secs(60), None).await else {
        return false;
    };
    serde_json::Deserializer::from_str(&output.stdout)
        .into_iter::<Value>()
        .next()
        .and_then(Result::ok)
        .is_some_and(|report| {
            report["checks"].as_array().is_some_and(|checks| {
                // Only the earlier-release refusal, never an unreadable file.
                checks.iter().any(|check| {
                    check["name"] == "store"
                        && check["ok"] == false
                        && check["message"]
                            .as_str()
                            .is_some_and(|message| message.contains(crate::bootstrap::RECREATE))
                })
            })
        })
}

/// The home update gives advice for: the one named, or the managed
/// installation's own, once setup has created it.
fn set_up_home(installation: &Managed, home: Option<&Path>) -> Option<PathBuf> {
    let home = home.map_or_else(|| installation.root.join("state"), Path::to_path_buf);
    home.join(crate::installation::MANIFEST)
        .exists()
        .then_some(home)
}

fn follow_ups(
    installation: &Managed,
    home: Option<&Path>,
    info: &Value,
    changed: bool,
    store_refused: bool,
) -> Vec<FollowUp> {
    let Some(home) = set_up_home(installation, home) else {
        return Vec::new();
    };
    let home = home.as_path();
    let mut actions = Vec::new();
    let Ok(state) = crate::installation::Installation::load(home) else {
        return vec![FollowUp {
            message:
                "Runtime state could not be inspected; run doctor for this home before using it."
                    .into(),
            command: Some(advice_command(installation, home, &["doctor"])),
        }];
    };
    // Advice must still name this installation when run from another directory.
    let home = &state.home;
    let deployed = managed::json(&home.join("deployment-inputs.json"), 65536).ok();
    let refresh = deployed.as_ref().is_none_or(|d| {
        d["installation_id"] != state.id || d["image"] != info["controller"]["image"]
    });
    let gui = managed::json(&home.join("gui-process.json"), 65536).ok();
    let old_gui = gui.as_ref().is_some_and(|g| {
        g["installation_id"] == state.id
            && g["executable"]
                != serde_json::json!(
                    installation
                        .root
                        .join("current/bin/proofstorm")
                        .canonicalize()
                        .unwrap_or_default()
                )
    });
    if refresh || changed {
        actions.push(FollowUp { message: "Disconnect existing Proofstorm MCP sessions before refreshing the runtime; reconnect them afterwards. Run agent configure again if the attachment requires reconfiguration.".into(), command: None });
    }
    if gui.is_some() && (refresh || old_gui) {
        actions.push(FollowUp {
            message: "Stop the recorded GUI before runtime refresh.".into(),
            command: Some(advice_command(installation, home, &["gui", "stop"])),
        });
    }
    // A k3s pin change cannot reuse the existing cluster; plain setup would refuse.
    let k3s = info["tools"]
        .as_str()
        .and_then(|tools| {
            tools
                .lines()
                .find_map(|line| line.strip_prefix("K3S_VERSION="))
        })
        .map(crate::installation::k3s_image)
        .zip(crate::installation::saved_k3s_image(home))
        .filter(|(release, saved)| release != saved);
    if let Some((release, saved)) = k3s {
        actions.push(FollowUp {
            message: format!(
                "This release runs Kubernetes from {release}; this installation's cluster uses {saved}. Kubernetes cannot be upgraded in place: recreate the installation, which deletes all cells, then reconnect coding agents."
            ),
            command: Some(advice_command(installation, home, &["setup", "--recreate"])),
        });
    } else if store_refused {
        actions.push(FollowUp {
            message: "This release can't read the cells the previous release saved, and cell data isn't migrated during alpha: recreate the installation, which deletes all cells, then reconnect coding agents.".into(),
            command: Some(advice_command(installation, home, &["setup", "--recreate"])),
        });
    } else if refresh {
        // Setup refuses a stopped runtime, so name start first (PS-60). This is
        // the same check setup itself makes.
        if crate::bootstrap::lifecycle::ensure_available(home).is_err() {
            actions.push(FollowUp {
                message: "The runtime is stopped. Start it first; setup refuses a stopped runtime."
                    .into(),
                command: Some(advice_command(installation, home, &["start"])),
            });
        }
        actions.push(FollowUp {
            message: "Refresh the controller and tools; installed files were updated separately."
                .into(),
            command: Some(advice_command(installation, home, &["setup"])),
        });
    }
    if gui.is_some() && (refresh || old_gui) {
        actions.push(FollowUp {
            message: "Start the GUI from the active release.".into(),
            command: Some(advice_command(installation, home, &["gui"])),
        });
    }
    actions
}

fn advice_command(installation: &Managed, home: &Path, args: &[&str]) -> Vec<String> {
    let mut command = vec![
        installation
            .prefix
            .join("bin/proofstorm")
            .display()
            .to_string(),
        "--home".into(),
        home.display().to_string(),
    ];
    command.extend(args.iter().map(|s| (*s).to_owned()));
    command
}

#[cfg(test)]
mod tests;
