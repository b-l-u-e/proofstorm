//! Installed GUI lifecycle. The GUI is a viewer any browser can open; its
//! project onboarding actions work only in a browser on this machine.
pub(crate) mod connections;
mod folder;
mod server;
mod state;
#[cfg(test)]
mod tests;
pub(crate) mod transport;

use crate::installation::Installation;
use crate::report::Report::{self, Detail};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
pub(crate) use server::Session;
use state::{RECORD, Record};
use std::os::unix::fs::FileExt;
use std::os::unix::process::CommandExt;
use std::{
    io::{Read, Seek},
    net::SocketAddr,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .build()?)
}

async fn health(record: &Record) -> Result<bool> {
    if record.port == 0 || record.pid == 0 {
        return Ok(false);
    }
    let response = client()?
        .get(format!("{}/v1/gui/health", record.url()))
        .bearer_auth(&record.token)
        .send()
        .await?;
    Ok(response.status().is_success() && response.json::<Value>().await? == record.health())
}

pub async fn open(
    home: &Path,
    project: &Path,
    allow_development: bool,
    no_open: bool,
    progress: &dyn Fn(Report),
) -> Result<Value> {
    open_inner(
        home,
        Some(project),
        allow_development,
        no_open,
        None,
        progress,
    )
    .await
}

/// Start the GUI without a browser. `listen` moves it to another address,
/// kept for later starts.
pub async fn start_service(
    home: &Path,
    allow_development: bool,
    listen: Option<SocketAddr>,
    progress: &dyn Fn(Report),
) -> Result<Value> {
    open_inner(home, None, allow_development, true, listen, progress).await
}

async fn open_inner(
    home: &Path,
    project: Option<&Path>,
    allow_development: bool,
    no_open: bool,
    listen: Option<SocketAddr>,
    progress: &dyn Fn(Report),
) -> Result<Value> {
    progress(Detail("Checking Proofstorm files"));
    let verified = crate::artifacts::Verified::load(home, allow_development)?;
    let installation = &verified.installation;
    let _installation = Installation::lock(&installation.home)?;
    crate::bootstrap::lifecycle::ensure_available(&installation.home)?;
    let project = project
        .map(|project| {
            progress(Detail("Checking project folder"));
            let project = project
                .canonicalize()
                .context("project folder does not exist")?;
            ensure!(project.is_dir(), "project must be a directory");
            Ok::<_, anyhow::Error>(project)
        })
        .transpose()?;
    progress(Detail("Checking existing GUI"));
    let _control = state::lease(&installation.home, "gui-control-lock.sqlite3")?;
    let (record, reused) = match listen {
        Some(listen) => move_service(&verified, listen, progress).await?,
        None => ensure_service(&verified, progress).await?,
    };
    let link = if no_open {
        project
            .as_deref()
            .map(|p| project_url(&record, p))
            .transpose()?
    } else {
        None
    };
    progress(Detail(if no_open {
        "GUI is ready"
    } else if !reused {
        "Opening default browser"
    } else {
        "Focusing existing browser tab"
    }));
    let browser = if no_open {
        "not_requested"
    } else if reused
        && activate(
            &record,
            project.as_deref().context("project folder missing")?,
        )
        .await
        .unwrap_or(false)
    {
        "existing_tab_focused"
    } else {
        progress(Detail("Opening default browser"));
        let url = project_url(
            &record,
            project.as_deref().context("project folder missing")?,
        )?;
        // Delegate to the desktop's default URL handler, never a specific browser.
        let opener = if cfg!(target_os = "macos") {
            "/usr/bin/open"
        } else {
            "xdg-open"
        };
        let status = Command::new(opener)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .with_context(|| {
                format!(
                    "browser unavailable; GUI is running. Use {} gui link to open it in another browser",
                    crate::command_name()
                )
            })?;
        ensure!(
            status.success(),
            "browser could not be opened; GUI is running. Use {} gui link to open it in another browser",
            crate::command_name()
        );
        "opened_default_browser"
    };
    Ok(
        json!({"url":link.as_deref().unwrap_or(&record.url()),"link":link.is_some(),"listen":record.listen(),"reused_server":reused,"browser":browser,"project":project,
        "attached":false,"tab_focus":"best_effort","note":format!("Stop the GUI: {} gui stop. Cells keep running.", crate::command_name())}),
    )
}

/// The GUI's local URL; the fragment names the project for the launcher and
/// never reaches the server.
fn project_url(record: &Record, project: &Path) -> Result<String> {
    let fragment =
        serde_urlencoded::to_string([("project", project.to_str().context("non-UTF-8 project")?)])?;
    Ok(format!("{}/#{fragment}", record.url()))
}

/// Start the GUI on a newly chosen address. The choice is kept only once the
/// GUI listens there; otherwise the earlier choice comes back, and so does a
/// GUI that was running. Caller holds the installation and GUI control locks.
async fn move_service(
    verified: &crate::artifacts::Verified,
    listen: SocketAddr,
    progress: &dyn Fn(Report),
) -> Result<(Record, bool)> {
    let home = &verified.installation.home;
    // A broken settings file is replaced either way.
    let earlier = state::chosen_listen(home).ok().flatten();
    let running = state::record(home, &verified.installation.id)?.is_some_and(|r| r.port != 0);
    state::choose_listen(home, Some(listen))?;
    let error = match ensure_service(verified, progress).await {
        Ok(started) => return Ok(started),
        Err(error) => error,
    };
    state::choose_listen(home, earlier)?;
    let kept = earlier.map_or_else(
        || "its earlier address".into(),
        |earlier| earlier.to_string(),
    );
    if running {
        progress(Detail("Restarting GUI on its earlier address"));
        if ensure_service(verified, progress).await.is_err() {
            return Err(error.context(format!(
                "the GUI couldn't move to {listen}, and didn't restart on {kept}; run {} gui start",
                crate::command_name()
            )));
        }
    }
    Err(error.context(format!(
        "the GUI couldn't move to {listen}, so it keeps {kept}"
    )))
}

// Caller holds installation and GUI control locks throughout replacement.
// A running GUI moves when the user chose another address for it.
async fn ensure_service(
    verified: &crate::artifacts::Verified,
    progress: &dyn Fn(Report),
) -> Result<(Record, bool)> {
    let home = &verified.installation.home;
    let chosen = state::chosen_listen(home)?;
    if let Some(record) = state::record(home, &verified.installation.id)?.filter(|r| r.port != 0)
        && health(&record).await.unwrap_or(false)
    {
        let current = record.executable == verified.executable
            && record.build_sha256.as_deref() == Some(&verified.executable_sha256);
        let moved = chosen.is_some_and(|chosen| chosen != record.listen());
        if current && !moved {
            progress(Detail("Reusing running GUI"));
            return Ok((record, true));
        }
        progress(Detail(if moved {
            "Restarting GUI on the new address"
        } else {
            "Restarting GUI with the current build"
        }));
        stop_record(home, &record).await?;
    }
    Ok((start(verified, progress).await?, false))
}

async fn start(verified: &crate::artifacts::Verified, progress: &dyn Fn(Report)) -> Result<Record> {
    let bin = crate::command_name();
    let installation = &verified.installation;
    progress(Detail("Starting GUI server"));
    // A held lifetime lease prevents replacing an unresponsive but live GUI.
    let lifetime = state::lease(&installation.home, "gui-runtime-lock.sqlite3")
        .context("GUI is running but not responding; no process was stopped or replaced")?;
    let record = Record {
        format_version: 1,
        installation_id: installation.id.clone(),
        instance: state::random::<16>()?,
        token: state::random::<32>()?,
        executable: verified.executable.clone(),
        build_sha256: Some(verified.executable_sha256.clone()),
        pid: 0,
        address: std::net::Ipv4Addr::LOCALHOST.into(),
        port: 0,
    };
    state::save(&installation.home.join(RECORD), &record)?;
    drop(lifetime);
    let mut command = tokio::process::Command::new(&verified.executable);
    command.as_std_mut().process_group(0);
    command.current_dir(&installation.home);
    command
        .arg("--home")
        .arg(&installation.home)
        .args(["internal", "gui-serve"])
        .arg("--instance")
        .arg(&record.instance);
    if verified.allow_development {
        command.arg("--allow-development");
    }
    // Never carry developer runtime overrides into the installed GUI process.
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("PROOFSTORM_") {
            command.env_remove(key);
        }
    }
    // Forward only the validated display name after clearing runtime overrides.
    command.env("PROOFSTORM_CLI_NAME", bin);
    let mut startup_errors = tempfile::tempfile()?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(startup_errors.try_clone()?);
    let mut child = command.spawn().context("start installed GUI")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let mut last_progress = None;
    loop {
        // Positional reads leave the child's stderr write offset untouched. Only
        // allowlisted status lines are displayed; error details stay private until failure.
        let mut bytes = [0_u8; 8192];
        let count = startup_errors.read_at(&mut bytes, 0)?;
        if let Some(label) = startup_progress(&bytes[..count])
            && last_progress != Some(label)
        {
            progress(Detail(label));
            last_progress = Some(label);
        }
        if child.try_wait()?.is_some() {
            startup_errors.rewind()?;
            let mut details = String::new();
            startup_errors.take(8192).read_to_string(&mut details)?;
            anyhow::bail!(
                "GUI startup failed: {}. Run {bin} doctor, then retry {bin} gui",
                startup_failure(&details)
            );
        }
        if let Some(ready) = state::record(&installation.home, &installation.id)? {
            ensure!(
                ready.instance == record.instance,
                "GUI owner changed during startup"
            );
            if health(&ready).await.unwrap_or(false) {
                return Ok(ready);
            }
        }
        if tokio::time::Instant::now() > deadline {
            // This handle refers to our own startup child, never a recorded/recycled PID.
            let _ = child.kill().await;
            let _ = child.wait().await;
            anyhow::bail!("GUI startup timed out; run {bin} doctor, then retry {bin} gui");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn activate(record: &Record, project: &Path) -> Result<bool> {
    let response = client()?
        .post(format!("{}/v1/gui/activate", record.url()))
        .bearer_auth(&record.token)
        .json(&json!({"project":project}))
        .send()
        .await?;
    Ok(response.status().is_success() && response.json::<Value>().await?["focused"] == true)
}

/// Inspection never creates a lock file or removes a stale owner record.
pub async fn status(home: &Path) -> Result<Value> {
    let installation = Installation::load(home)?;
    let Some(record) = state::record(home, &installation.id)? else {
        return Ok(json!({"state":"stopped","url":null,"listen":null}));
    };
    let healthy = health(&record).await.unwrap_or(false);
    let started = record.port != 0;
    Ok(json!({"state":if healthy {"running"} else {"unresponsive"},
        "url":started.then(|| record.url()),"listen":started.then(|| record.listen())}))
}

pub async fn stop(home: &Path) -> Result<Value> {
    let installation = Installation::load(home)?;
    let _control = state::lease(&installation.home, "gui-control-lock.sqlite3")?;
    let Some(record) = state::record(&installation.home, &installation.id)? else {
        return Ok(json!({"stopped":false,"cells_stopped":false,"reason":"not_running"}));
    };
    stop_record(&installation.home, &record).await
}

async fn stop_record(home: &Path, record: &Record) -> Result<Value> {
    if !health(record).await.unwrap_or(false) {
        let _lifetime = state::lease(home, "gui-runtime-lock.sqlite3")
            .context("GUI ownership could not be verified; no process was stopped")?;
        state::remove_owned(home, record)?;
        return Ok(json!({"stopped":false,"cells_stopped":false,"stale_record_removed":true}));
    }
    let response = client()?
        .post(format!("{}/v1/gui/stop", record.url()))
        .bearer_auth(&record.token)
        .send()
        .await;
    if let Ok(response) = response {
        ensure!(
            response.status().is_success(),
            "GUI is busy; retry stop after the attachment finishes"
        );
    }
    // The owned server can exit before its final HTTP response is flushed.
    // Confirm that its lifetime lease was released even if the connection closed.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(_lifetime) = state::lease(home, "gui-runtime-lock.sqlite3") {
            state::remove_owned(home, record)?;
            return Ok(json!({"stopped":true,"cells_stopped":false}));
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "GUI shutdown could not be confirmed; no PID was killed"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub async fn serve(home: &Path, instance: &str, allow_development: bool) -> Result<()> {
    server::serve(home, instance, allow_development).await
}

const STARTUP_LABELS: &[&str] = &[
    "Verifying GUI server files",
    "Checking controller compatibility",
    "Checking runtime ownership",
    "Checking controller health",
    "Starting local GUI service",
];

const STARTUP_MARK: &str = "proofstorm-gui-startup:";

fn report_startup(label: &str) {
    if STARTUP_LABELS.contains(&label) {
        eprintln!("{STARTUP_MARK}{label}");
    }
}

/// What a failed worker said, without the status lines already shown as progress.
fn startup_failure(stderr: &str) -> String {
    stderr
        .lines()
        .filter(|line| !line.starts_with(STARTUP_MARK))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .trim_start_matches("Error: ")
        .to_owned()
}

fn startup_progress(bytes: &[u8]) -> Option<&'static str> {
    std::str::from_utf8(bytes)
        .ok()?
        .split_inclusive('\n')
        .filter_map(|line| line.strip_suffix('\n')?.strip_prefix(STARTUP_MARK))
        .filter_map(|label| {
            STARTUP_LABELS
                .iter()
                .copied()
                .find(|allowed| *allowed == label)
        })
        .next_back()
}
